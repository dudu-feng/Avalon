//! 旧核心条目迁移仅由桌面显式触发。恢复按条目核对两库与备份，不整表覆盖。

use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::diary::{
    atomic_write, read_optional, reject_symlink, remove_file, sync_directory, unique_token,
    DiaryEntry, DiaryImport, DiaryRegistry,
};
use crate::soul::{EntryCategory, EntryKind, SoulEntry, SoulRegistry};

#[derive(Serialize)]
pub struct MigrationPreview {
    snapshot: String,
    entries: Vec<PreviewEntry>,
}

#[derive(Serialize)]
struct PreviewEntry {
    id: String,
    title: String,
    category: EntryCategory,
    enabled: bool,
    char_count: usize,
    recommended: bool,
    eligible: bool,
    impact: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Pending,
    Completed,
    Restoring,
    Restored,
}

#[derive(Serialize)]
pub struct BackupSummary {
    backup_id: String,
    created_at: String,
    status: Status,
    entries: Vec<BackupEntry>,
}

#[derive(Serialize)]
struct BackupEntry {
    source_soul_id: String,
    diary_id: String,
    title: String,
}

#[derive(Debug, Serialize)]
pub struct MigrationResult {
    backup_id: String,
    migrated: Vec<MigrationLink>,
}

#[derive(Debug, Serialize)]
struct MigrationLink {
    source_soul_id: String,
    diary_id: String,
}

#[derive(Serialize, Deserialize)]
struct Journal {
    version: u32,
    backup_id: String,
    created_at: String,
    status: Status,
    index_digest: String,
    items: Vec<Plan>,
}

#[derive(Serialize, Deserialize)]
struct Plan {
    source: SoulEntry,
    content_digest: String,
    target: DiaryEntry,
    reused: bool,
}

struct Source {
    entry: SoulEntry,
    content: Option<String>,
}

impl Source {
    fn eligible(&self) -> bool {
        self.entry.kind == EntryKind::User
            && !self.entry.title.trim().is_empty()
            && self
                .content
                .as_ref()
                .is_some_and(|body| !body.trim().is_empty())
    }
}

struct Snapshot {
    raw_index: Vec<u8>,
    sources: Vec<Source>,
    token: String,
}

/// 与两个注册表使用同一个启动时的数据根。备份独立于通用整文件恢复及清理。
#[derive(Clone)]
pub struct SoulDiaryMigration {
    root: PathBuf,
}

impl SoulDiaryMigration {
    pub fn new(data_root: PathBuf) -> Self {
        Self {
            root: data_root.join("maintenance").join("soul-diary-backups"),
        }
    }

    pub fn preview(&self, soul: &SoulRegistry) -> Result<MigrationPreview> {
        let _guard = soul.migration_lock()?;
        let snapshot = capture(soul)?;
        let entries = snapshot
            .sources
            .into_iter()
            .map(|source| {
                let eligible = source.eligible();
                let entry = source.entry;
                let impact = match (entry.kind, eligible, entry.enabled) {
                    (EntryKind::Seed, _, _) => "种子条目须保留在核心提示词中，不可迁移",
                    (_, false, _) => "标题或正文缺失、为空或格式无效，不可迁移",
                    (_, true, true) => "迁移后退出常驻上下文，仅按需查询日记",
                    (_, true, false) => "当前未注入，迁移不影响常驻上下文",
                };
                PreviewEntry {
                    id: entry.id,
                    title: entry.title,
                    category: entry.category,
                    enabled: entry.enabled,
                    char_count: source
                        .content
                        .as_ref()
                        .map_or(0, |body| body.chars().count()),
                    recommended: eligible && !entry.enabled,
                    eligible,
                    impact,
                }
            })
            .collect();
        Ok(MigrationPreview {
            snapshot: snapshot.token,
            entries,
        })
    }

    pub fn execute(
        &self,
        (soul, diary): (&SoulRegistry, &DiaryRegistry),
        token: &str,
        selected_ids: &[String],
        confirm_enabled: bool,
        refresh: impl Fn(),
    ) -> Result<MigrationResult> {
        let _soul = soul.migration_lock()?;
        let mut diary = diary.lock_import()?;
        let snapshot = capture(soul)?;
        if token != snapshot.token {
            bail!("核心条目自预览后已变化，请重新预览迁移");
        }
        let selected: HashSet<_> = selected_ids.iter().map(String::as_str).collect();
        if selected.is_empty() || selected.len() != selected_ids.len() {
            bail!("请选择一个或多个不同的自定义条目");
        }
        let sources: Vec<_> = snapshot
            .sources
            .iter()
            .filter(|source| selected.contains(source.entry.id.as_str()))
            .collect();
        if sources.len() != selected.len() || sources.iter().any(|source| !source.eligible()) {
            bail!("只能迁移标题和正文有效的自定义条目，系统及种子条目不可迁移");
        }
        if !confirm_enabled && sources.iter().any(|source| source.entry.enabled) {
            bail!("请确认启用的条目迁移后将退出常驻上下文");
        }
        for old in self
            .journals()
            .context("无法核对已有迁移备份，未改动任何核心条目或日记")?
        {
            if matches!(old.status, Status::Pending | Status::Restoring)
                && old
                    .items
                    .iter()
                    .any(|item| selected.contains(item.source.id.as_str()))
            {
                bail!("所选条目包含未完成的操作，请先恢复备份 {}", old.backup_id);
            }
        }
        let mut items = Vec::with_capacity(sources.len());
        let mut contents = Vec::with_capacity(sources.len());
        for source in sources {
            let entry = &source.entry;
            let body = source.content.as_deref().context("迁移来源缺少正文")?;
            let mut matches = diary
                .entries()
                .iter()
                .filter(|item| item.source_soul_id.as_ref() == Some(&entry.id));
            let existing = matches.next();
            if matches.next().is_some() {
                bail!("来源 '{}' 对应多个日记，拒绝迁移", entry.id);
            }
            let target = if let Some(existing) = existing {
                if !unchanged_import(existing, entry) || diary.read(&existing.id)? != body {
                    bail!("来源 '{}' 已有内容或版本冲突的日记，未迁移", entry.id);
                }
                existing.clone()
            } else {
                let planned = diary.plan(&entry.title, &entry.id);
                diary.check_vacant(&planned.id)?;
                planned
            };
            items.push(Plan {
                source: entry.clone(),
                content_digest: digest(body.as_bytes()),
                target,
                reused: existing.is_some(),
            });
            contents.push(body);
        }
        let journal = Journal {
            version: 1,
            backup_id: format!("soul-diary-{}", unique_token()),
            created_at: Utc::now().to_rfc3339(),
            status: Status::Pending,
            index_digest: digest(&snapshot.raw_index),
            items,
        };
        self.back_up(&journal, &snapshot.raw_index, &contents)?;
        let backup_id = journal.backup_id.clone();
        self.migrate(soul, &mut diary, journal, refresh)
            .with_context(|| format!("迁移未完成，请在迁移备份中查看或恢复 {backup_id}"))
    }

    pub fn list(&self) -> Result<Vec<BackupSummary>> {
        let mut journals = self.journals()?;
        journals.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then(b.backup_id.cmp(&a.backup_id))
        });
        Ok(journals
            .into_iter()
            .map(|journal| BackupSummary {
                backup_id: journal.backup_id,
                created_at: journal.created_at,
                status: journal.status,
                entries: journal
                    .items
                    .into_iter()
                    .map(|item| BackupEntry {
                        source_soul_id: item.source.id,
                        diary_id: item.target.id,
                        title: item.source.title,
                    })
                    .collect(),
            })
            .collect())
    }

    pub fn resume(
        &self,
        (soul, diary): (&SoulRegistry, &DiaryRegistry),
        backup_id: &str,
        restore: bool,
        refresh: impl Fn(),
    ) -> Result<MigrationResult> {
        let _soul = soul.migration_lock()?;
        let mut diary = diary.lock_import()?;
        let journal = self
            .load(backup_id)?
            .context("迁移备份不存在或尚未完成创建")?;
        match (restore, journal.status) {
            (false, Status::Pending) => self.migrate(soul, &mut diary, journal, refresh),
            (true, Status::Pending | Status::Completed) | (_, Status::Restoring) => {
                self.restore(soul, &mut diary, journal, refresh)
            }
            _ => Ok(journal.result()),
        }
    }

    fn migrate(
        &self,
        soul: &SoulRegistry,
        diary: &mut DiaryImport<'_>,
        mut journal: Journal,
        refresh: impl Fn(),
    ) -> Result<MigrationResult> {
        let contents = self.verified_contents(soul, &journal)?;
        let (raw, mut core) = load_core(soul)?;
        // 整批预检。正文先在日记落盘并逐字校验，随后才移除核心索引。
        let mut copied = Vec::with_capacity(journal.items.len());
        for (item, body) in journal.items.iter().zip(&contents) {
            let source_present = check_core(soul, &core, item, body)?;
            let target_present = check_target(diary, item, body)?;
            if !target_present {
                if !source_present || item.reused {
                    bail!("迁移目标 '{}' 缺失，已保留备份，拒绝继续", item.target.id);
                }
                diary.check_vacant(&item.target.id)?;
            }
            copied.push(target_present);
        }
        for ((item, body), copied) in journal.items.iter().zip(&contents).zip(copied) {
            if !copied {
                diary.insert(&item.target, body)?;
                if !check_target(diary, item, body)? {
                    bail!("日记 '{}' 复制后校验失败", item.target.id);
                }
            }
        }
        let removed: HashSet<_> = journal
            .items
            .iter()
            .map(|item| item.source.id.as_str())
            .collect();
        let affects_prompt = core
            .iter()
            .any(|entry| entry.enabled && removed.contains(entry.id.as_str()));
        let original_len = core.len();
        core.retain(|entry| !removed.contains(entry.id.as_str()));
        if core.len() != original_len {
            replace_core(soul, &raw, &core, affects_prompt, &refresh)?;
        }
        for (item, body) in journal.items.iter().zip(&contents) {
            let path = core_body_path(soul, &item.source)?;
            if check_body(&path, body)? {
                remove_file(&path).context("清理已迁移的核心正文失败，原文已保留在日记与备份中")?;
            }
        }
        journal.status = Status::Completed;
        self.save(&journal)?;
        Ok(journal.result())
    }

    fn restore(
        &self,
        soul: &SoulRegistry,
        diary: &mut DiaryImport<'_>,
        mut journal: Journal,
        refresh: impl Fn(),
    ) -> Result<MigrationResult> {
        let contents = self.verified_contents(soul, &journal)?;
        let (raw, mut core) = load_core(soul)?;
        let mut states = Vec::with_capacity(journal.items.len());
        for (item, body) in journal.items.iter().zip(&contents) {
            let source_present = check_core(soul, &core, item, body)?;
            let target_present = check_target(diary, item, body)?;
            if !target_present && !(journal.status != Status::Completed && source_present) {
                bail!("日记 '{}' 已缺失，拒绝恢复以免撤销后续删除", item.target.id);
            }
            states.push((source_present, target_present));
        }
        // 先保存恢复意图，才能区分用户删除与中断时已移除的目标。
        if journal.status != Status::Restoring {
            journal.status = Status::Restoring;
            self.save(&journal)?;
        }
        let mut changed = false;
        let mut affects_prompt = false;
        for ((item, body), (source_present, _)) in journal.items.iter().zip(&contents).zip(&states)
        {
            if !source_present {
                let path = core_body_path(soul, &item.source)?;
                if !check_body(&path, body)? {
                    atomic_write(&path, body.as_bytes()).context("恢复核心条目正文失败")?;
                }
                if !check_body(&path, body)? {
                    bail!("核心正文恢复校验失败: {}", item.source.id);
                }
                core.push(item.source.clone());
                changed = true;
                affects_prompt |= item.source.enabled;
            }
        }
        if changed {
            core.sort_by_key(|entry| entry.order);
            replace_core(soul, &raw, &core, affects_prompt, &refresh)?;
        }
        for (item, (_, target_present)) in journal.items.iter().zip(states) {
            // 恢复只撤销本次写入，不删除迁移前已存在的日记副本。
            if target_present && !item.reused {
                diary.remove(&item.target)?;
            }
        }
        journal.status = Status::Restored;
        self.save(&journal)?;
        Ok(journal.result())
    }

    fn back_up(&self, journal: &Journal, index: &[u8], contents: &[&str]) -> Result<()> {
        let setup = || -> Result<()> {
            reject_symlink(self.root.parent().context("迁移备份目录不合法")?)?;
            reject_symlink(&self.root)?;
            fs::create_dir_all(&self.root)?;
            let dir = self.root.join(&journal.backup_id);
            fs::create_dir(&dir)?;
            let bodies = dir.join("bodies");
            fs::create_dir(&bodies)?;
            for path in self.root.ancestors().take(3) {
                sync_directory(path)?;
            }
            sync_directory(&dir)?;
            write_verified(&dir.join("registry.json"), index)?;
            for (item, body) in journal.items.iter().zip(contents) {
                write_verified(
                    &bodies.join(format!("{}.md", item.source.id)),
                    body.as_bytes(),
                )?;
            }
            // 最后发布操作记录；无记录的未完成备份不会被当成可恢复任务。
            self.save(journal)
        };
        setup().context("迁移备份失败，未改动任何核心条目或日记")
    }

    fn verified_contents(&self, soul: &SoulRegistry, journal: &Journal) -> Result<Vec<String>> {
        let dir = self.root.join(&journal.backup_id);
        let index = verified_file(&dir.join("registry.json"), &journal.index_digest)?;
        let entries: Vec<SoulEntry> =
            serde_json::from_slice(&index).context("原核心索引备份无法解析")?;
        let bodies = dir.join("bodies");
        reject_symlink(&bodies)?;
        journal
            .items
            .iter()
            .map(|item| {
                core_body_path(soul, &item.source)?;
                if !unchanged_import(&item.target, &item.source)
                    || item.source.kind != EntryKind::User
                    || !entries.contains(&item.source)
                {
                    bail!("备份中的条目与操作记录不一致");
                }
                String::from_utf8(verified_file(
                    &bodies.join(format!("{}.md", item.source.id)),
                    &item.content_digest,
                )?)
                .context("备份正文不是有效 UTF-8")
            })
            .collect()
    }

    fn journals(&self) -> Result<Vec<Journal>> {
        reject_symlink(&self.root)?;
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).context("读取迁移备份列表失败"),
        };
        let mut journals = Vec::new();
        for entry in entries {
            let entry = entry?;
            if let Some(id) = entry.file_name().to_str().filter(|id| valid_backup_id(id)) {
                if let Some(journal) = self.load(id)? {
                    journals.push(journal);
                }
            }
        }
        Ok(journals)
    }

    fn load(&self, id: &str) -> Result<Option<Journal>> {
        if !valid_backup_id(id) {
            bail!("无效迁移备份 ID");
        }
        let dir = self.root.join(id);
        reject_symlink(&self.root)?;
        reject_symlink(&dir)?;
        let Some(raw) = read_optional(&dir.join("operation.json"))? else {
            return Ok(None);
        };
        let journal: Journal =
            serde_json::from_slice(&raw).context("迁移操作记录损坏，已保留备份")?;
        let mut sources = HashSet::new();
        let mut targets = HashSet::new();
        if journal.version != 1
            || journal.backup_id != id
            || journal.items.is_empty()
            || !journal
                .items
                .iter()
                .all(|item| sources.insert(&item.source.id) && targets.insert(&item.target.id))
        {
            bail!("迁移操作记录无效，已保留备份");
        }
        Ok(Some(journal))
    }

    fn save(&self, journal: &Journal) -> Result<()> {
        let path = self.root.join(&journal.backup_id).join("operation.json");
        atomic_write(&path, &serde_json::to_vec_pretty(journal)?)
            .with_context(|| format!("写入迁移操作记录失败: {}", journal.backup_id))
    }
}

impl Journal {
    fn result(&self) -> MigrationResult {
        MigrationResult {
            backup_id: self.backup_id.clone(),
            migrated: self
                .items
                .iter()
                .map(|item| MigrationLink {
                    source_soul_id: item.source.id.clone(),
                    diary_id: item.target.id.clone(),
                })
                .collect(),
        }
    }
}

fn valid_backup_id(id: &str) -> bool {
    id.strip_prefix("soul-diary-").is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.len() <= 100
            && suffix.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
    })
}

fn capture(soul: &SoulRegistry) -> Result<Snapshot> {
    let (raw_index, mut entries) = load_core(soul)?;
    entries.sort_by_key(|entry| entry.order);
    let mut sources = Vec::new();
    let mut hash = Sha256::new();
    hash.update(Sha256::digest(&raw_index));
    for entry in entries
        .into_iter()
        .filter(|entry| entry.kind != EntryKind::System)
    {
        let path = core_body_path(soul, &entry)?;
        let raw = read_optional(&path).context("读取迁移预览正文失败")?;
        if entry.kind == EntryKind::User {
            hash.update([u8::from(raw.is_some())]);
            if let Some(ref raw) = raw {
                hash.update(Sha256::digest(raw));
            }
        }
        sources.push(Source {
            entry,
            content: raw.and_then(|bytes| String::from_utf8(bytes).ok()),
        });
    }
    Ok(Snapshot {
        raw_index,
        sources,
        token: format!("{:x}", hash.finalize()),
    })
}

fn load_core(soul: &SoulRegistry) -> Result<(Vec<u8>, Vec<SoulEntry>)> {
    let raw =
        read_optional(soul.migration_index_path())?.context("核心索引不存在，拒绝迁移或恢复")?;
    let entries: Vec<SoulEntry> =
        serde_json::from_slice(&raw).context("核心索引损坏，拒绝迁移或恢复")?;
    let mut ids = HashSet::new();
    let mut paths = HashSet::new();
    if !entries
        .iter()
        .all(|entry| ids.insert(&entry.id) && paths.insert(entry.content_file.to_ascii_lowercase()))
    {
        bail!("核心索引包含重复条目或正文路径，拒绝迁移或恢复");
    }
    Ok((raw, entries))
}

fn core_body_path(soul: &SoulRegistry, entry: &SoulEntry) -> Result<PathBuf> {
    let path = soul.migration_content_path(entry)?;
    reject_symlink(path.parent().context("核心正文缺少父目录")?)?;
    Ok(path)
}

fn check_core(soul: &SoulRegistry, core: &[SoulEntry], item: &Plan, body: &str) -> Result<bool> {
    let found = core.iter().find(|entry| entry.id == item.source.id);
    if found.is_some_and(|entry| entry != &item.source)
        || core.iter().any(|entry| {
            entry.id != item.source.id
                && entry
                    .content_file
                    .eq_ignore_ascii_case(&item.source.content_file)
        })
    {
        bail!("核心条目 '{}' 已变更或路径冲突，拒绝覆盖", item.source.id);
    }
    let path = core_body_path(soul, &item.source)?;
    if !check_body(&path, body)? && found.is_some() {
        bail!("核心条目 '{}' 正文已缺失，已保留备份", item.source.id);
    }
    Ok(found.is_some())
}

fn check_body(path: &Path, body: &str) -> Result<bool> {
    match read_optional(path)? {
        None => Ok(false),
        Some(raw) if raw == body.as_bytes() => Ok(true),
        Some(_) => bail!("核心正文已变化，拒绝覆盖或移除 ({})", path.display()),
    }
}

fn unchanged_import(entry: &DiaryEntry, source: &SoulEntry) -> bool {
    entry.source_soul_id.as_ref() == Some(&source.id)
        && entry.title == source.title
        && entry.revision == 1
        && entry.created_at.is_none()
        && entry.imported_at.as_deref() == Some(entry.updated_at.as_str())
}

fn check_target(diary: &DiaryImport<'_>, item: &Plan, body: &str) -> Result<bool> {
    let mut matches = diary.entries().iter().filter(|entry| {
        entry.id == item.target.id || entry.source_soul_id.as_ref() == Some(&item.source.id)
    });
    match (matches.next(), matches.next()) {
        (None, None) => Ok(false),
        (Some(entry), None) if entry == &item.target && diary.read(&entry.id)? == body => Ok(true),
        _ => bail!(
            "迁移目标日记 '{}' 已变化或存在冲突，拒绝覆盖或移除",
            item.target.id
        ),
    }
}

fn replace_core(
    soul: &SoulRegistry,
    old: &[u8],
    new: &[SoulEntry],
    affects_prompt: bool,
    refresh: impl Fn(),
) -> Result<()> {
    let path = soul.migration_index_path();
    if read_optional(path)?.as_deref() != Some(old) {
        bail!("核心索引已变化，拒绝覆盖");
    }
    let bytes = serde_json::to_vec_pretty(new)?;
    let result = atomic_write(path, &bytes);
    // rename 成功后即可能读到新索引，即使之后的目录同步报错也要刷新。
    if affects_prompt
        && (result.is_ok() || read_optional(path).ok().flatten().as_deref() == Some(&bytes))
    {
        refresh();
    }
    result.context("替换核心索引失败，已保留迁移备份")
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn write_verified(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_write(path, bytes)?;
    if read_optional(path)?.as_deref() != Some(bytes) {
        bail!("迁移备份写后校验失败");
    }
    Ok(())
}

fn verified_file(path: &Path, expected: &str) -> Result<Vec<u8>> {
    let raw = read_optional(path)?.context("迁移备份文件缺失")?;
    if digest(&raw) != expected {
        bail!("迁移备份文件校验失败，拒绝继续");
    }
    Ok(raw)
}

#[cfg(test)]
mod tests;
