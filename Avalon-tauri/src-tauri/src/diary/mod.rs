// 独立日记注册表：元数据索引 + UTF-8 Markdown 正文，不参与稳定提示词组装。
// 所有写入在同一写锁内校验并提交；读取持读锁，避免正文与索引来自不同版本。
// 跨文件提交及故障恢复见 storage，目录参数为 data_root/memory/diary。

use std::path::PathBuf;
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

mod import;
mod storage;

pub(crate) use import::DiaryImport;
pub(crate) use storage::{
    atomic_write, read_optional, reject_symlink, remove_file, sync_directory, unique_token,
};
use storage::{Index, Journal, Operation};

pub const MAX_PAGE_SIZE: usize = 30;
pub const MAX_DETAIL_CHARS: usize = 6_000;
pub const MAX_EXCERPT_CHARS: usize = 120;

/// 元数据；正文路径仅由后端根据合法、已注册的 ID 推导。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiaryEntry {
    pub id: String,
    pub title: String,
    pub created_at: Option<String>,
    pub updated_at: String,
    pub revision: u64,
    pub source_soul_id: Option<String>,
    pub imported_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiaryPage {
    pub items: Vec<DiaryEntry>,
    pub page: usize,
    pub page_size: usize,
    pub total: usize,
    pub has_more: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiarySearchItem {
    #[serde(flatten)]
    pub entry: DiaryEntry,
    pub excerpt: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiarySearchPage {
    pub items: Vec<DiarySearchItem>,
    pub page: usize,
    pub page_size: usize,
    pub total: usize,
    pub has_more: bool,
    /// 时间范围内无法读取正文的条目数，不计入 total。
    pub skipped_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiaryDetail {
    #[serde(flatten)]
    pub entry: DiaryEntry,
    pub content: String,
    pub total_chars: usize,
    pub offset: usize,
    pub next_offset: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiaryMutation {
    pub entry: DiaryEntry,
    pub changed: bool,
}

/// 一个目录应由一个共享实例管理（例如 Arc<DiaryRegistry>）；锁不跨进程。
/// 同步文件扫描应由接入层放到阻塞线程执行。
pub struct DiaryRegistry {
    diary_dir: PathBuf,
    lock: RwLock<()>,
}

impl DiaryRegistry {
    pub fn new(diary_dir: PathBuf) -> Self {
        Self {
            diary_dir,
            lock: RwLock::new(()),
        }
    }

    /// 幂等初始化；优先恢复操作记录，损坏索引或不明遗留正文不会被空表覆盖。
    pub fn init(&self) -> Result<()> {
        let _guard = self.lock.write().map_err(|_| anyhow!("日记写锁不可用"))?;
        storage::initialize(&self.diary_dir)
    }

    /// 页码从 1 开始；接入层提供默认值，这里拒绝 0 并限制单页最多 30 条。
    pub fn list(
        &self,
        page: usize,
        page_size: usize,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<DiaryPage> {
        let page_size = checked_page_size(page, page_size)?;
        let range = TimeRange::parse(from, to)?;
        let _guard = self.read_guard()?;
        let entries = ordered_entries(storage::load_index(&self.diary_dir)?, &range);
        let total = entries.len();
        let start = page_start(page, page_size, total);
        let items: Vec<_> = entries.into_iter().skip(start).take(page_size).collect();
        let has_more = start.saturating_add(items.len()) < total;
        Ok(DiaryPage {
            items,
            page,
            page_size,
            total,
            has_more,
        })
    }

    /// 空白拆词 AND 匹配；英文忽略大小写，中文按子串匹配。
    /// 扫描只持读锁，使同次查询的正文和元数据一致。
    pub fn search(
        &self,
        query: &str,
        page: usize,
        page_size: usize,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<DiarySearchPage> {
        let query = query.trim();
        if query.is_empty() {
            bail!("query 不能为空，请使用日记列表");
        }
        let page_size = checked_page_size(page, page_size)?;
        let range = TimeRange::parse(from, to)?;
        let phrase = query.to_ascii_lowercase();
        let terms: Vec<_> = query
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();
        let _guard = self.read_guard()?;
        let entries = ordered_entries(storage::load_index(&self.diary_dir)?, &range);
        let mut matches = Vec::new();
        let mut skipped_count = 0;
        for (position, entry) in entries.into_iter().enumerate() {
            let content = match storage::read_content(&self.diary_dir, &entry.id) {
                Ok(content) => content,
                Err(_) => {
                    skipped_count += 1;
                    continue;
                }
            };
            let title = entry.title.to_ascii_lowercase();
            let body = content.to_ascii_lowercase();
            if !terms
                .iter()
                .all(|term| title.contains(term) || body.contains(term))
            {
                continue;
            }
            let full_title_match = title.contains(&phrase);
            let title_terms = terms
                .iter()
                .filter(|term| title.contains(term.as_str()))
                .count();
            let excerpt = excerpt(&content, &body, &terms);
            matches.push((
                full_title_match,
                title_terms,
                position,
                DiarySearchItem { entry, excerpt },
            ));
        }
        matches.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
        let total = matches.len();
        let start = page_start(page, page_size, total);
        let items: Vec<_> = matches
            .into_iter()
            .skip(start)
            .take(page_size)
            .map(|v| v.3)
            .collect();
        let has_more = start.saturating_add(items.len()) < total;
        Ok(DiarySearchPage {
            items,
            page,
            page_size,
            total,
            has_more,
            skipped_count,
        })
    }

    /// 仅供桌面完整编辑和复制；模型继续走限长的 get。
    pub fn get_full(&self, id: &str, revision: u64) -> Result<DiaryDetail> {
        let _guard = self.read_guard()?;
        let index = storage::load_index(&self.diary_dir)?;
        let entry = registered_entry(&index, id)?.clone();
        check_revision(&entry, revision)?;
        let content = storage::read_content(&self.diary_dir, id)?;
        Ok(DiaryDetail {
            entry,
            total_chars: content.chars().count(),
            content,
            offset: 0,
            next_offset: None,
        })
    }

    /// offset/limit 均为 Unicode 标量值数目；续读传 revision 防止拼接不同版本。
    pub fn get(
        &self,
        id: &str,
        offset: usize,
        limit: usize,
        revision: Option<u64>,
    ) -> Result<DiaryDetail> {
        if limit == 0 {
            bail!("limit 必须大于 0");
        }
        let _guard = self.read_guard()?;
        let index = storage::load_index(&self.diary_dir)?;
        let entry = registered_entry(&index, id)?.clone();
        if let Some(revision) = revision {
            check_revision(&entry, revision)?;
        }
        let full = storage::read_content(&self.diary_dir, id)?;
        let total_chars = full.chars().count();
        let content: String = full
            .chars()
            .skip(offset)
            .take(limit.min(MAX_DETAIL_CHARS))
            .collect();
        let end = offset.saturating_add(content.chars().count());
        Ok(DiaryDetail {
            entry,
            content,
            total_chars,
            offset,
            next_offset: (end < total_chars).then_some(end),
        })
    }

    pub fn create(&self, title: &str, content: &str) -> Result<DiaryEntry> {
        let _guard = self.write_guard()?;
        check_nonempty("title", title)?;
        check_nonempty("content", content)?;
        let old_index = storage::load_index(&self.diary_dir)?;
        let id = loop {
            let candidate = format!("diary-{}", storage::unique_token());
            if !old_index.entries.iter().any(|entry| entry.id == candidate)
                && !storage::content_path(&self.diary_dir, &candidate).try_exists()?
            {
                break candidate;
            }
        };
        let now = now_utc();
        let entry = DiaryEntry {
            id: id.clone(),
            title: title.trim().to_string(),
            created_at: Some(now.clone()),
            updated_at: now,
            revision: 1,
            source_soul_id: None,
            imported_at: None,
        };
        let mut new_index = old_index.clone();
        new_index.entries.push(entry.clone());
        storage::commit(
            &self.diary_dir,
            Journal::new(
                Operation::Create,
                id,
                old_index,
                new_index,
                None,
                Some(content.to_string()),
            ),
        )?;
        Ok(entry)
    }

    /// 追加段落；相同的末段（兼容 CRLF）不写盘、不增加版本。
    pub fn append(&self, id: &str, revision: u64, text: &str) -> Result<DiaryMutation> {
        let _guard = self.write_guard()?;
        let index = storage::load_index(&self.diary_dir)?;
        let entry = registered_entry(&index, id)?;
        check_revision(entry, revision)?;
        check_nonempty("text", text)?;
        let old_content = storage::read_content(&self.diary_dir, id)?;
        let text = text.trim();
        let normalized_old = old_content.replace("\r\n", "\n");
        let normalized_text = text.replace("\r\n", "\n");
        let tail = normalized_old.trim_end();
        if tail == normalized_text || tail.ends_with(&format!("\n\n{normalized_text}")) {
            return Ok(DiaryMutation {
                entry: entry.clone(),
                changed: false,
            });
        }
        let content = format!("{}\n\n{}", old_content.trim_end(), text);
        self.change_entry(index, id, None, old_content, content)
    }

    pub fn update(
        &self,
        id: &str,
        revision: u64,
        title: Option<&str>,
        content: Option<&str>,
    ) -> Result<DiaryMutation> {
        let _guard = self.write_guard()?;
        let index = storage::load_index(&self.diary_dir)?;
        let entry = registered_entry(&index, id)?;
        check_revision(entry, revision)?;
        if title.is_none() && content.is_none() {
            bail!("至少提供 title 或 content");
        }
        if let Some(title) = title {
            check_nonempty("title", title)?;
        }
        if let Some(content) = content {
            check_nonempty("content", content)?;
        }
        let old_content = storage::read_content(&self.diary_dir, id)?;
        let new_content = content.unwrap_or(&old_content).to_string();
        self.change_entry(index, id, title.map(str::trim), old_content, new_content)
    }

    /// 删除前保留原元数据与正文到 trash/<ID>-r<版本>-<操作ID>/。
    pub fn delete(&self, id: &str, revision: u64) -> Result<DiaryEntry> {
        let _guard = self.write_guard()?;
        let old_index = storage::load_index(&self.diary_dir)?;
        self.delete_locked(old_index, id, revision)
    }

    fn delete_locked(&self, old_index: Index, id: &str, revision: u64) -> Result<DiaryEntry> {
        let entry = registered_entry(&old_index, id)?.clone();
        check_revision(&entry, revision)?;
        let old_content = storage::read_content(&self.diary_dir, id)?;
        let mut new_index = old_index.clone();
        new_index.entries.retain(|entry| entry.id != id);
        storage::commit(
            &self.diary_dir,
            Journal::new(
                Operation::Delete,
                id.to_string(),
                old_index,
                new_index,
                Some(old_content),
                None,
            ),
        )?;
        Ok(entry)
    }

    // 调用者持有写锁，不再调用任何会加锁的公共方法。
    fn change_entry(
        &self,
        old_index: Index,
        id: &str,
        title: Option<&str>,
        old_content: String,
        content: String,
    ) -> Result<DiaryMutation> {
        let old_entry = registered_entry(&old_index, id)?;
        let title = title.unwrap_or(&old_entry.title);
        if title == old_entry.title && content == old_content {
            return Ok(DiaryMutation {
                entry: old_entry.clone(),
                changed: false,
            });
        }
        let mut entry = old_entry.clone();
        entry.title = title.to_string();
        entry.revision = entry
            .revision
            .checked_add(1)
            .context("日记版本号已达到上限")?;
        entry.updated_at = now_utc();
        let mut new_index = old_index.clone();
        *new_index
            .entries
            .iter_mut()
            .find(|entry| entry.id == id)
            .unwrap() = entry.clone();
        storage::commit(
            &self.diary_dir,
            Journal::new(
                Operation::Update,
                id.to_string(),
                old_index,
                new_index,
                Some(old_content),
                Some(content),
            ),
        )?;
        Ok(DiaryMutation {
            entry,
            changed: true,
        })
    }

    fn write_guard(&self) -> Result<RwLockWriteGuard<'_, ()>> {
        let guard = self.lock.write().map_err(|_| anyhow!("日记写锁不可用"))?;
        storage::recover(&self.diary_dir)?;
        Ok(guard)
    }

    fn read_guard(&self) -> Result<RwLockReadGuard<'_, ()>> {
        loop {
            let guard = self.lock.read().map_err(|_| anyhow!("日记读锁不可用"))?;
            if !storage::has_journal(&self.diary_dir)? {
                return Ok(guard);
            }
            drop(guard);
            // 失败的上次写入也会在读取前恢复，不能只依赖重新启动。
            drop(self.write_guard()?);
        }
    }
}

fn registered_entry<'a>(index: &'a Index, id: &str) -> Result<&'a DiaryEntry> {
    storage::validate_id(id)?;
    index
        .entries
        .iter()
        .find(|entry| entry.id == id)
        .ok_or_else(|| anyhow!("日记 '{id}' 不存在"))
}

fn check_revision(entry: &DiaryEntry, revision: u64) -> Result<()> {
    if entry.revision != revision {
        bail!(
            "conflict: 日记 '{}' 版本已变化（当前 {}，请求 {}），请重新读取",
            entry.id,
            entry.revision,
            revision
        );
    }
    Ok(())
}

fn check_nonempty(field: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        bail!("{field} 不能为空");
    }
    Ok(())
}

fn now_utc() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn parse_time(value: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|time| time.with_timezone(&Utc))
        .map_err(|_| anyhow!("时间必须为有效 RFC3339 时间"))
}

struct TimeRange {
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
}

impl TimeRange {
    fn parse(from: Option<&str>, to: Option<&str>) -> Result<Self> {
        let from = from.map(parse_time).transpose()?;
        let to = to.map(parse_time).transpose()?;
        if let (Some(from), Some(to)) = (from, to) {
            if from >= to {
                bail!("from 必须早于 to（创建时间范围左闭右开）");
            }
        }
        Ok(Self { from, to })
    }

    fn contains(&self, created_at: Option<DateTime<Utc>>) -> bool {
        if self.from.is_none() && self.to.is_none() {
            return true;
        }
        created_at.is_some_and(|time| {
            self.from.is_none_or(|from| time >= from) && self.to.is_none_or(|to| time < to)
        })
    }
}

fn ordered_entries(index: Index, range: &TimeRange) -> Vec<DiaryEntry> {
    // load_index 已严格验证所有日期；比较真实时间，不能按可变小数精度的字符串排序。
    let mut entries: Vec<_> = index
        .entries
        .into_iter()
        .filter_map(|entry| {
            let time = entry
                .created_at
                .as_deref()
                .map(|value| parse_time(value).expect("validated timestamp"));
            range.contains(time).then_some((time, entry))
        })
        .collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.id.cmp(&b.1.id)));
    entries.into_iter().map(|(_, entry)| entry).collect()
}

fn checked_page_size(page: usize, page_size: usize) -> Result<usize> {
    if page == 0 || page_size == 0 {
        bail!("page 和 page_size 必须大于 0");
    }
    Ok(page_size.min(MAX_PAGE_SIZE))
}

fn page_start(page: usize, page_size: usize, total: usize) -> usize {
    page.saturating_sub(1).saturating_mul(page_size).min(total)
}

fn excerpt(content: &str, lowercase: &str, terms: &[String]) -> String {
    // ASCII 大小写转换不改变 UTF-8 字节位置。
    let first_match = terms.iter().filter_map(|term| lowercase.find(term)).min();
    let start = first_match.map_or(0, |byte| content[..byte].chars().count().saturating_sub(30));
    content
        .chars()
        .skip(start)
        .take(MAX_EXCERPT_CHARS)
        .collect()
}

#[cfg(test)]
mod tests;
