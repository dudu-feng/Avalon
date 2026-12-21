// 单操作 write-ahead journal。journal 持久化后才替换正文，索引是提交点。
// 当前索引等于 old -> 回滚；等于 new -> 补完；都不等 -> 保留副本并报错。
// journal 内含两份完整索引和正文，直到恢复完成才删除，不猜测或覆盖外部修改。

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use chrono::DateTime;
use serde::{Deserialize, Serialize};

use super::{check_nonempty, DiaryEntry};

const INDEX_FILE: &str = "registry.json";
const JOURNAL_FILE: &str = "operation.json";
static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Index {
    pub version: u32,
    pub entries: Vec<DiaryEntry>,
}

impl Index {
    fn validate(&self) -> Result<()> {
        if self.version != 1 {
            bail!("不支持的日记索引版本");
        }
        let mut ids = HashSet::new();
        for entry in &self.entries {
            validate_id(&entry.id)?;
            if !ids.insert(&entry.id) {
                bail!("日记索引包含重复 ID");
            }
            check_nonempty("title", &entry.title)?;
            if entry.revision == 0 {
                bail!("日记索引版本号必须大于 0");
            }
            for value in [
                entry.created_at.as_deref(),
                Some(entry.updated_at.as_str()),
                entry.imported_at.as_deref(),
            ]
            .into_iter()
            .flatten()
            {
                let time = DateTime::parse_from_rfc3339(value)
                    .map_err(|_| anyhow!("日记索引包含无效 RFC3339 时间"))?;
                if time.offset().local_minus_utc() != 0 {
                    bail!("日记索引时间必须为 UTC");
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Operation {
    Create,
    Import,
    Update,
    Delete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Journal {
    pub version: u32,
    pub operation_id: String,
    pub operation: Operation,
    pub id: String,
    pub old_index: Index,
    pub new_index: Index,
    pub old_content: Option<String>,
    pub new_content: Option<String>,
}

impl Journal {
    pub fn new(
        operation: Operation,
        id: String,
        old_index: Index,
        new_index: Index,
        old_content: Option<String>,
        new_content: Option<String>,
    ) -> Self {
        Self {
            version: 1,
            operation_id: unique_token(),
            operation,
            id,
            old_index,
            new_index,
            old_content,
            new_content,
        }
    }

    fn old_entry(&self) -> Option<&DiaryEntry> {
        self.old_index
            .entries
            .iter()
            .find(|entry| entry.id == self.id)
    }

    fn new_entry(&self) -> Option<&DiaryEntry> {
        self.new_index
            .entries
            .iter()
            .find(|entry| entry.id == self.id)
    }

    fn trash_dir(&self, dir: &Path) -> PathBuf {
        // 仅 delete 调用，旧条目已由 validate 验证存在。
        dir.join("trash").join(format!(
            "{}-r{}-{}",
            self.id,
            self.old_entry().unwrap().revision,
            self.operation_id
        ))
    }

    fn validate(&self) -> Result<()> {
        if self.version != 1 || !safe_token(&self.operation_id) {
            bail!("无效日记操作记录");
        }
        validate_id(&self.id)?;
        self.old_index.validate()?;
        self.new_index.validate()?;
        let old = self.old_entry();
        let new = self.new_entry();
        let mut expected = self.old_index.clone();
        match self.operation {
            Operation::Create | Operation::Import => {
                let entry = new.context("日记新建记录缺少新条目")?;
                let valid_origin = if matches!(self.operation, Operation::Import) {
                    entry.created_at.is_none()
                        && entry.source_soul_id.as_deref().is_some_and(safe_token)
                        && entry.imported_at.as_deref() == Some(entry.updated_at.as_str())
                } else {
                    entry.created_at.is_some()
                };
                if old.is_some()
                    || self.old_content.is_some()
                    || entry.revision != 1
                    || !valid_origin
                {
                    bail!("无效日记新建记录");
                }
                check_nonempty(
                    "content",
                    self.new_content
                        .as_deref()
                        .context("日记新建记录缺少正文")?,
                )?;
                expected.entries.push(entry.clone());
            }
            Operation::Update => {
                let old = old.context("日记修订记录缺少旧条目")?;
                let new = new.context("日记修订记录缺少新条目")?;
                let old_content = self
                    .old_content
                    .as_deref()
                    .context("日记修订记录缺少旧正文")?;
                let new_content = self
                    .new_content
                    .as_deref()
                    .context("日记修订记录缺少新正文")?;
                check_nonempty("content", new_content)?;
                if old.revision.checked_add(1) != Some(new.revision)
                    || old.created_at != new.created_at
                    || old.source_soul_id != new.source_soul_id
                    || old.imported_at != new.imported_at
                    || (old.title == new.title && old_content == new_content)
                {
                    bail!("无效日记修订记录");
                }
                *expected
                    .entries
                    .iter_mut()
                    .find(|entry| entry.id == self.id)
                    .unwrap() = new.clone();
            }
            Operation::Delete => {
                if old.is_none()
                    || new.is_some()
                    || self.old_content.is_none()
                    || self.new_content.is_some()
                {
                    bail!("无效日记删除记录");
                }
                expected.entries.retain(|entry| entry.id != self.id);
            }
        }
        if expected != self.new_index {
            bail!("日记操作记录包含无关索引变更");
        }
        Ok(())
    }
}

pub(crate) fn unique_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_nanos())
        .unwrap_or_default();
    format!(
        "{nanos:x}-{:x}-{:x}",
        std::process::id(),
        ID_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn safe_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

pub(super) fn validate_id(id: &str) -> Result<()> {
    if !safe_token(id)
        || !id
            .strip_prefix("diary-")
            .is_some_and(|suffix| !suffix.is_empty())
    {
        bail!("无效日记 ID");
    }
    Ok(())
}

pub(super) fn content_path(dir: &Path, id: &str) -> PathBuf {
    dir.join("entries").join(format!("{id}.md"))
}

pub(super) fn has_journal(dir: &Path) -> Result<bool> {
    Ok(dir.join(JOURNAL_FILE).try_exists()?)
}

pub(super) fn initialize(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).context("创建日记目录失败")?;
    reject_symlink(&dir.join("entries"))?;
    fs::create_dir_all(dir.join("entries")).context("创建日记正文目录失败")?;
    recover(dir)?;
    if !dir.join(INDEX_FILE).try_exists()? {
        for name in ["entries", "trash", "recovery"] {
            let path = dir.join(name);
            if path.try_exists()? && fs::read_dir(path)?.next().is_some() {
                bail!("日记索引缺失但目录中存在数据，拒绝初始化为空");
            }
        }
        atomic_write(
            &dir.join(INDEX_FILE),
            &serde_json::to_vec_pretty(&Index {
                version: 1,
                entries: Vec::new(),
            })?,
        )?;
    }
    load_index(dir)?;
    Ok(())
}

pub(super) fn load_index(dir: &Path) -> Result<Index> {
    let raw = read_optional(&dir.join(INDEX_FILE))?.context("日记索引不存在，请先初始化")?;
    let index: Index = serde_json::from_slice(&raw).context("日记索引损坏，拒绝覆盖")?;
    index.validate().context("日记索引无效，拒绝覆盖")?;
    Ok(index)
}

pub(super) fn read_content(dir: &Path, id: &str) -> Result<String> {
    validate_id(id)?;
    reject_symlink(&dir.join("entries"))?;
    let raw = read_optional(&content_path(dir, id))
        .with_context(|| format!("读取日记 '{id}' 正文失败"))?
        .ok_or_else(|| anyhow!("日记 '{id}' 正文文件缺失"))?;
    String::from_utf8(raw).with_context(|| format!("日记 '{id}' 正文不是有效 UTF-8"))
}

pub(super) fn commit(dir: &Path, journal: Journal) -> Result<()> {
    journal.validate()?;
    // 创建、修订或删除之前，完整 old/new 快照必须已写入并 sync。
    atomic_write(
        &dir.join(JOURNAL_FILE),
        &serde_json::to_vec_pretty(&journal)?,
    )?;
    (|| {
        apply_state(dir, &journal, true)?;
        atomic_write(
            &dir.join(INDEX_FILE),
            &serde_json::to_vec_pretty(&journal.new_index)?,
        )?;
        remove_file(&dir.join(JOURNAL_FILE))
    })()
    .with_context(|| format!("日记 '{}' 操作未完成，后续访问将恢复", journal.id))
}

pub(super) fn recover(dir: &Path) -> Result<()> {
    let Some(raw) = read_optional(&dir.join(JOURNAL_FILE))? else {
        return Ok(());
    };
    let journal: Journal =
        serde_json::from_slice(&raw).context("日记操作记录损坏，已保留原文件，拒绝继续写入")?;
    journal
        .validate()
        .context("日记操作记录无效，已保留原文件")?;
    let forward = match load_index(dir) {
        Ok(index) if index == journal.new_index => true,
        Ok(index) if index == journal.old_index => false,
        _ => return uncertain(dir, &journal, "索引与操作前后快照均不一致"),
    };
    apply_state(dir, &journal, forward)?;
    // 索引已经等于选定快照；只补完正文/回收目录，不覆盖已有索引。
    remove_file(&dir.join(JOURNAL_FILE))
}

fn apply_state(dir: &Path, journal: &Journal, forward: bool) -> Result<()> {
    reject_symlink(&dir.join("entries"))?;
    let target = content_path(dir, &journal.id);
    let current = read_optional(&target)?;
    if current.as_deref().is_some_and(|content| {
        Some(content) != journal.old_content.as_deref().map(str::as_bytes)
            && Some(content) != journal.new_content.as_deref().map(str::as_bytes)
    }) {
        return uncertain(dir, journal, "正文包含操作快照之外的修改");
    }
    if matches!(journal.operation, Operation::Delete) {
        check_trash(dir, journal)?;
        if forward {
            let trash = journal.trash_dir(dir);
            fs::create_dir_all(&trash).context("创建日记回收目录失败")?;
            // 先持久化目录链接，避免移除原文后回收子目录在断电中丢失。
            sync_directory(dir)?;
            sync_directory(trash.parent().unwrap())?;
            atomic_write(
                &trash.join("entry.json"),
                &serde_json::to_vec_pretty(journal.old_entry().unwrap())?,
            )?;
            atomic_write(
                &trash.join("content.md"),
                journal.old_content.as_deref().unwrap().as_bytes(),
            )?;
        }
    }
    let desired = if forward {
        &journal.new_content
    } else {
        &journal.old_content
    };
    match desired {
        Some(content) => atomic_write(&target, content.as_bytes())?,
        None => remove_file(&target)?,
    }
    if matches!(journal.operation, Operation::Delete) && !forward {
        let trash = journal.trash_dir(dir);
        if trash.try_exists()? {
            remove_file(&trash.join("entry.json"))?;
            remove_file(&trash.join("content.md"))?;
            fs::remove_dir(&trash).context("清理回滚的日记回收目录失败")?;
            sync_directory(trash.parent().unwrap())?;
        }
    }
    Ok(())
}

fn check_trash(dir: &Path, journal: &Journal) -> Result<()> {
    reject_symlink(&dir.join("trash"))?;
    let trash = journal.trash_dir(dir);
    reject_symlink(&trash)?;
    if !trash.try_exists()? {
        return Ok(());
    }
    let metadata = serde_json::to_vec_pretty(journal.old_entry().unwrap())?;
    for (name, expected) in [
        ("entry.json", metadata.as_slice()),
        (
            "content.md",
            journal.old_content.as_deref().unwrap().as_bytes(),
        ),
    ] {
        if read_optional(&trash.join(name))?
            .as_deref()
            .is_some_and(|current| current != expected)
        {
            return uncertain(dir, journal, "回收目录包含其他数据");
        }
    }
    for entry in fs::read_dir(&trash)? {
        let name = entry?.file_name();
        if name != "entry.json" && name != "content.md" {
            return uncertain(dir, journal, "回收目录包含不明文件");
        }
    }
    Ok(())
}

/// 不明状态下不覆盖任何现有数据；另外保存原始字节与完整 journal 供人工判断。
fn uncertain<T>(dir: &Path, journal: &Journal, reason: &str) -> Result<T> {
    reject_symlink(&dir.join("recovery"))?;
    let backup = dir
        .join("recovery")
        .join(format!("{}-{}", journal.operation_id, unique_token()));
    fs::create_dir_all(&backup).context("保留日记恢复副本失败；原操作记录仍在")?;
    sync_directory(dir)?;
    sync_directory(backup.parent().unwrap())?;
    for (source, name) in [
        (dir.join(INDEX_FILE), "registry.json"),
        (content_path(dir, &journal.id), "content.md"),
        (dir.join(JOURNAL_FILE), "operation.json"),
    ] {
        if let Some(raw) = read_optional(&source)? {
            atomic_write(&backup.join(name), &raw)?;
        }
    }
    bail!(
        "日记 '{}' 恢复 conflict：{reason}；已保留 recovery 副本和操作记录",
        journal.id
    )
}

pub(crate) fn reject_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => bail!("日记存储拒绝符号链接"),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    reject_symlink(path)?;
    match fs::read(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn atomic_write(path: &Path, content: &[u8]) -> Result<()> {
    let parent = path.parent().context("日记文件缺少父目录")?;
    let temporary = parent.join(format!(".diary-{}.tmp", unique_token()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        // 临时文件在目标同目录；rename 在 Windows 和 Unix 上均替换完整文件。
        fs::rename(&temporary, path)?;
        sync_directory(parent)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

pub(crate) fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => sync_directory(path.parent().context("日记文件缺少父目录")?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
pub(crate) fn sync_directory(path: &Path) -> Result<()> {
    fs::File::open(path)?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn sync_directory(_path: &Path) -> Result<()> {
    // std 不提供可移植的 Windows 目录句柄同步；文件在 rename 前已 sync_all。
    Ok(())
}
