// 维护运行的备份写入器。独占目录内先保存原件，整批校验并发布清单后才可恢复。

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MANIFEST: &str = "manifest.json";
const INCOMPLETE: &str = ".incomplete";
const FORMAT: &str = ".avalon-backup-v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupFile {
    pub relative: PathBuf,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u32,
    run_id: String,
    files: Vec<BackupFile>,
}

pub struct VerifiedBackup {
    pub files: Vec<BackupFile>,
    /// 旧无清单备份只保证当前结构可读，不宣称其历史字节完整性。
    pub manifested: bool,
}

/// 旧渠道原件仍按原路径校验，恢复时只允许写回同一会话的独立归档。
/// 仅调整状态，保留所有原始消息和扩展字段，不重新启用旧渠道槽位。
impl VerifiedBackup {
    pub(super) fn archive_targets(&mut self, source: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
        let mut archived = BTreeMap::new();
        let mut targets = std::collections::BTreeSet::new();
        for file in &mut self.files {
            let path = &file.relative;
            if self.manifested
                && path.parent() == Some(Path::new("memory/session/current"))
                && matches!(
                    path.file_name().and_then(|n| n.to_str()),
                    Some("app.json" | "feishu.json" | "qq.json")
                )
            {
                let bytes = fs::read(source.join(path))?;
                anyhow::ensure!(
                    format!("{:x}", Sha256::digest(&bytes)) == file.sha256,
                    "旧会话备份内容已变化"
                );
                let mut value: serde_json::Value = serde_json::from_slice(&bytes)?;
                let id = value["id"].as_str().context("旧会话缺少身份")?;
                anyhow::ensure!(crate::session::artifact::is_safe_id(id), "旧会话身份非法");
                let target = Path::new("memory/session/history")
                    .join(id)
                    .join("index.json");
                value["status"] = serde_json::json!(crate::session::SessionStatus::Archived);
                archived.insert(target.clone(), serde_json::to_vec_pretty(&value)?);
                file.relative = target;
            }
            anyhow::ensure!(
                targets.insert(file.relative.clone()),
                "备份存在重复的归档目标"
            );
        }
        Ok(archived)
    }
}

pub struct BackupWriter {
    root: PathBuf,
    data_root: PathBuf,
    entries: BTreeMap<PathBuf, BackupFile>,
    reserved: bool,
    published: bool,
    failed: bool,
}

pub(super) fn valid_backup_id(run_id: &str) -> bool {
    !run_id.is_empty()
        && run_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// 时间前缀保持原有排序，随机部分跨重启；目录独占创建仍是最终裁决。
pub fn new_id(prefix: &str) -> String {
    format!(
        "{}-{prefix}-{:016x}",
        chrono::Local::now().format("%Y%m%d-%H%M%S"),
        rand::random::<u64>()
    )
}

impl BackupWriter {
    pub fn new(root: PathBuf, data_root: PathBuf) -> Self {
        Self {
            root,
            data_root,
            entries: BTreeMap::new(),
            reserved: false,
            published: false,
            failed: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.root
    }
    pub fn files(&self) -> usize {
        self.entries.len()
    }
    pub fn bytes(&self) -> u64 {
        self.entries.values().map(|file| file.bytes).sum()
    }
    pub fn is_published(&self) -> bool {
        self.published
    }

    fn reserve(&mut self) -> Result<()> {
        if self.reserved {
            return Ok(());
        }
        let parent = self.root.parent().context("备份目录缺少父目录")?;
        fs::create_dir_all(parent).context("创建备份根目录失败")?;
        fs::create_dir(&self.root)
            .with_context(|| format!("独占创建备份目录失败: {}", self.root.display()))?;
        // 先有未完成标志，故障留下的目录不能走旧版无清单兼容路径。
        let marker = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.root.join(INCOMPLETE))?;
        marker.sync_all()?;
        let format = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.root.join(FORMAT))?;
        format.sync_all()?;
        self.reserved = true;
        Ok(())
    }

    /// 服务分配目录时重名重试；直接 new 的 writer 不接管任何已有目录。
    pub fn reserve_unique(&mut self) -> Result<()> {
        for _ in 0..32 {
            match self.reserve() {
                Ok(()) => return Ok(()),
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists) =>
                {
                    self.root = self
                        .root
                        .parent()
                        .context("备份目录缺少父目录")?
                        .join(new_id("backup"));
                }
                Err(error) => return Err(error),
            }
        }
        bail!("分配独占备份目录重试次数已耗尽")
    }

    /// 仅本 writer 已经成功写入并核验的项目可以去重。
    pub fn backup(&mut self, source: &Path) -> Result<()> {
        let result = self.backup_inner(source);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn backup_inner(&mut self, source: &Path) -> Result<()> {
        let relative = source
            .strip_prefix(&self.data_root)
            .with_context(|| format!("拒绝备份数据根目录之外的文件: {}", source.display()))?
            .to_path_buf();
        safe_relative(&relative)?;
        if relative == Path::new(MANIFEST)
            || relative == Path::new(INCOMPLETE)
            || relative == Path::new(FORMAT)
        {
            bail!("备份源路径与控制文件冲突");
        }
        ensure_safe_path(&self.data_root, &relative)?;
        if let Some(file) = self.entries.get(&relative) {
            verify_file(&self.root.join(&relative), file)?;
            return Ok(());
        }
        if self.published {
            bail!("已发布的备份不能增加文件");
        }
        self.reserve()?;
        let dest = self.root.join(&relative);
        ensure_safe_path(&self.root, &relative)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let expected = fingerprint(source, relative.clone())?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .with_context(|| format!("独占写入备份失败: {}", dest.display()))?;
        let result = (|| -> Result<()> {
            let mut input = fs::File::open(source)?;
            std::io::copy(&mut input, &mut output)?;
            output.sync_all()?;
            verify_file(&dest, &expected)?;
            verify_file(source, &expected)?;
            Ok(())
        })();
        drop(output);
        if let Err(error) = result {
            let _ = fs::remove_file(&dest);
            return Err(error);
        }
        self.entries.insert(relative, expected);
        Ok(())
    }

    /// 整批备份成功后发布。改写调用方必须在第一笔业务写入之前调用。
    pub fn publish(&mut self) -> Result<()> {
        if self.failed {
            bail!("本批备份曾失败，拒绝发布不完整备份");
        }
        if self.published || self.entries.is_empty() {
            return Ok(());
        }
        let files: Vec<_> = self.entries.values().cloned().collect();
        if relative_files(&self.root)?
            != files
                .iter()
                .map(|file| file.relative.clone())
                .collect::<Vec<_>>()
        {
            bail!("备份实际文件集与本批清单不一致");
        }
        for file in &files {
            verify_file(&self.root.join(&file.relative), file)?;
        }
        let manifest = Manifest {
            version: 1,
            run_id: self
                .root
                .file_name()
                .context("备份目录缺少名称")?
                .to_string_lossy()
                .into_owned(),
            files,
        };
        let bytes = serde_json::to_vec_pretty(&manifest)?;
        atomic_write(&self.root.join(MANIFEST), &bytes)?;
        fs::remove_file(self.root.join(INCOMPLETE)).context("发布备份完成标志失败")?;
        self.published = true;
        Ok(())
    }
}

fn safe_relative(relative: &Path) -> Result<()> {
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
    {
        bail!("备份包含非法相对路径: {}", relative.display());
    }
    // Windows 的盘符、流名称、尾部点/空格不能制造别名。
    if relative.components().any(|c| {
        let name = c.as_os_str().to_string_lossy();
        name.contains(':') || name.contains('\\') || name.ends_with('.') || name.ends_with(' ')
    }) {
        bail!("备份路径包含不安全名称: {}", relative.display());
    }
    Ok(())
}

/// 不跟随现存的链接或重解析目录；中间路径必须是目录。
pub fn ensure_safe_path(root: &Path, relative: &Path) -> Result<()> {
    safe_relative(relative)?;
    let mut current = root.to_path_buf();
    let parts: Vec<_> = relative.components().collect();
    for index in 0..=parts.len() {
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || (index < parts.len() && !meta.is_dir()) {
                    bail!("路径包含链接或非目录: {}", current.display());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("检查路径失败: {}", current.display()))
            }
        }
        if let Some(part) = parts.get(index) {
            current.push(part.as_os_str());
        }
    }
    Ok(())
}

fn fingerprint(path: &Path, relative: PathBuf) -> Result<BackupFile> {
    if !fs::symlink_metadata(path)?.is_file() {
        bail!("备份项目不是普通文件: {}", path.display());
    }
    let mut input =
        fs::File::open(path).with_context(|| format!("读取文件失败: {}", path.display()))?;
    let mut hash = Sha256::new();
    let mut bytes = 0;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
        bytes += count as u64;
    }
    Ok(BackupFile {
        relative,
        bytes,
        sha256: format!("{:x}", hash.finalize()),
    })
}

fn verify_file(path: &Path, expected: &BackupFile) -> Result<()> {
    if fingerprint(path, expected.relative.clone())? != *expected {
        bail!("文件完整性校验失败: {}", path.display());
    }
    Ok(())
}

fn exclusive_temp(target: &Path) -> Result<(PathBuf, fs::File)> {
    let parent = target.parent().context("目标文件缺少父目录")?;
    fs::create_dir_all(parent).with_context(|| format!("创建目录失败: {}", parent.display()))?;
    for _ in 0..32 {
        let path = parent.join(format!(".avalon-{:016x}.tmp", rand::random::<u64>()));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).context("独占创建同目录临时文件失败"),
        }
    }
    bail!("分配临时文件重试次数已耗尽")
}

pub(super) fn atomic_write(target: &Path, bytes: &[u8]) -> Result<()> {
    let (temp, mut file) = exclusive_temp(target)?;
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        if fs::read(&temp)? != bytes {
            bail!("临时文件核验失败");
        }
        drop(file);
        fs::rename(&temp, target).context("原子发布备份清单失败")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

/// 同目录独占临时写入、sync 和内容核验后 rename；失败不预先删除目标。
#[cfg(test)]
pub fn copy_verified(source: &Path, target: &Path) -> Result<u64> {
    let expected = fingerprint(source, PathBuf::new())?;
    copy_verified_expected(source, target, &expected)
}

pub fn copy_verified_expected(source: &Path, target: &Path, expected: &BackupFile) -> Result<u64> {
    verify_file(source, expected)?;
    let (temp, mut output) = exclusive_temp(target)?;
    let result = (|| -> Result<u64> {
        let mut input = fs::File::open(source)?;
        std::io::copy(&mut input, &mut output)?;
        output.sync_all()?;
        verify_file(&temp, expected)?;
        drop(output);
        fs::rename(&temp, target).with_context(|| format!("原子替换失败: {}", target.display()))?;
        Ok(expected.bytes)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

/// 只读预检：新备份必须有已发布且匹配全部文件的清单；旧备份逐文件解析结构。
pub fn validate(root: &Path) -> Result<VerifiedBackup> {
    verify_backup(root, false)
}

/// 数据根目录内的通讯录原件路径。
pub(super) const CONTACTS_FILE: &str = "channel/contacts.json";

fn is_contact_archive(files: &[BackupFile]) -> bool {
    matches!(files, [file] if file.relative == Path::new(CONTACTS_FILE))
}

fn verify_backup(root: &Path, for_listing: bool) -> Result<VerifiedBackup> {
    if !root
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(valid_backup_id)
    {
        bail!("非法的备份标识");
    }
    if fs::symlink_metadata(root)?.file_type().is_symlink() {
        bail!("备份目录不能是链接");
    }
    if root.join(INCOMPLETE).try_exists()? {
        bail!("备份尚未完整发布");
    }
    let actual = relative_files(root)?;
    if actual.is_empty() {
        bail!("备份为空");
    }
    let manifested = root.join(MANIFEST).try_exists()?;
    if root.join(FORMAT).try_exists()? && !manifested {
        bail!("新版备份缺少完整性清单");
    }
    let files = if manifested {
        if !fs::symlink_metadata(root.join(FORMAT)).is_ok_and(|meta| meta.is_file()) {
            bail!("新版备份缺少格式归属标识");
        }
        ensure_safe_path(root, Path::new(MANIFEST))?;
        let manifest: Manifest =
            serde_json::from_slice(&fs::read(root.join(MANIFEST))?).context("备份清单损坏")?;
        if manifest.version != 1 || Some(std::ffi::OsStr::new(&manifest.run_id)) != root.file_name()
        {
            bail!("备份清单版本或归属不符");
        }
        let mut declared: Vec<_> = manifest
            .files
            .iter()
            .map(|file| file.relative.clone())
            .collect();
        for path in &declared {
            safe_relative(path)?;
        }
        declared.sort();
        if declared != actual {
            bail!("备份文件缺失、重复或有清单外文件");
        }
        manifest.files
    } else {
        actual
            .into_iter()
            .map(|relative| fingerprint(&root.join(&relative), relative))
            .collect::<Result<Vec<_>>>()?
    };
    for file in &files {
        ensure_safe_path(root, &file.relative)?;
        verify_file(&root.join(&file.relative), file)?;
        // 通讯录原件仅供查阅，必须是有完整清单的独立备份。
        if for_listing
            && manifested
            && (is_raw_original(&file.relative) || is_contact_archive(&files))
        {
            continue;
        }
        validate_structure(&file.relative, &fs::read(root.join(&file.relative))?)?;
    }
    Ok(VerifiedBackup { files, manifested })
}

fn is_raw_original(relative: &Path) -> bool {
    let parts: Vec<_> = relative.iter().map(|s| s.to_string_lossy()).collect();
    matches!(parts.as_slice(), [memory, session, history, id, raw, name]
        if memory == "memory" && session == "session" && history == "history"
            && crate::session::artifact::is_safe_id(id) && raw == "raw"
            && name.strip_suffix(".json").is_some_and(|stem| stem.parse::<usize>()
                .is_ok_and(|n| n > 0 && n.to_string() == stem)))
}

fn validate_structure(relative: &Path, bytes: &[u8]) -> Result<()> {
    use crate::session::types::{CompressedChunk, SessionData};
    let parts: Vec<_> = relative.iter().map(|s| s.to_string_lossy()).collect();
    let valid_session = matches!(parts.as_slice(), [memory, session, current, name]
        if memory == "memory" && session == "session" && current == "current" && name.ends_with(".json"))
        || matches!(parts.as_slice(), [memory, session, history, _, index]
        if memory == "memory" && session == "session" && history == "history" && index == "index.json");
    let valid_chunk = matches!(parts.as_slice(), [memory, session, history, _, chunks, name]
        if memory == "memory" && session == "session" && history == "history" && chunks == "chunks" && name.ends_with(".json"));
    if valid_session {
        let _: SessionData = serde_json::from_slice(bytes)
            .with_context(|| format!("备份会话结构非法: {}", relative.display()))?;
    } else if valid_chunk {
        let value: serde_json::Value = serde_json::from_slice(bytes)?;
        if !value.is_object() || value.get("chunk").is_none() {
            bail!("备份压缩块缺少结构字段");
        }
        let _: CompressedChunk = serde_json::from_value(value)?;
    } else {
        bail!("备份包含不支持的恢复路径: {}", relative.display());
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct BackupUsage {
    pub run_id: String,
    pub files: usize,
    pub bytes: u64,
    pub modified: Option<SystemTime>,
    contact_archive: bool,
}

/// 列表仅展示当前完整性/结构预检通过的非空备份。
pub fn list(root: &Path) -> Vec<BackupUsage> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let verified = verify_backup(&entry.path(), true).ok()?;
            Some(BackupUsage {
                run_id: entry.file_name().to_string_lossy().into_owned(),
                files: verified.files.len(),
                contact_archive: is_contact_archive(&verified.files),
                bytes: verified.files.iter().map(|file| file.bytes).sum(),
                modified: entry.metadata().ok().and_then(|m| m.modified().ok()),
            })
        })
        .collect();
    out.sort_by(|a, b| b.run_id.cmp(&a.run_id));
    out
}

/// 收集业务文件；控制文件不参与恢复。链接及枚举失败均拒绝。
pub fn relative_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    collect_files(root, Path::new(""), &mut out)?;
    out.sort();
    Ok(out)
}

fn collect_files(root: &Path, relative: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in
        fs::read_dir(root).with_context(|| format!("读取备份目录失败: {}", root.display()))?
    {
        let entry = entry.context("读取备份条目失败")?;
        let kind = entry.file_type()?;
        let rel = relative.join(entry.file_name());
        if kind.is_symlink() {
            bail!("备份包含链接: {}", rel.display());
        }
        if kind.is_dir() {
            collect_files(&entry.path(), &rel, out)?;
        } else if kind.is_file() {
            if rel != Path::new(MANIFEST)
                && rel != Path::new(INCOMPLETE)
                && rel != Path::new(FORMAT)
            {
                out.push(rel);
            }
        } else {
            bail!("备份包含非普通文件: {}", rel.display());
        }
    }
    Ok(())
}

#[derive(Debug, Default)]
pub struct PruneReport {
    pub removed: usize,
    pub errors: Vec<String>,
}

/// 数量、天数双条件；仅清理归属与完整性可确认的新备份，保留旧版及异常目录。
pub fn prune(root: &Path, keep: usize, max_age_days: i64, protect: &str) -> PruneReport {
    let cutoff = u64::try_from(max_age_days)
        .ok()
        .and_then(|days| days.checked_mul(24 * 60 * 60))
        .and_then(|secs| SystemTime::now().checked_sub(Duration::from_secs(secs)));
    let mut report = PruneReport::default();
    for (index, entry) in list(root)
        .into_iter()
        .filter(|entry| !entry.contact_archive)
        .enumerate()
    {
        if index < keep.max(1) || entry.run_id == protect {
            continue;
        }
        if !entry
            .modified
            .zip(cutoff)
            .is_some_and(|(time, cutoff)| time < cutoff)
        {
            continue;
        }
        let path = root.join(&entry.run_id);
        if !verify_backup(&path, true)
            .is_ok_and(|backup| backup.manifested && !is_contact_archive(&backup.files))
        {
            continue;
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => report.removed += 1,
            Err(e) => report
                .errors
                .push(format!("删除旧备份失败 {}: {e}", path.display())),
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "avalon_maintenance_backup_{}_{}",
            std::process::id(),
            name
        ))
    }

    #[test]
    fn copies_file_and_is_idempotent() {
        let root = temp_root("copy");
        let _ = fs::remove_dir_all(&root);
        let data = root.join("data");
        let session = data.join("memory/session/history/s_1/index.json");
        fs::create_dir_all(session.parent().unwrap()).unwrap();
        fs::write(&session, b"{\"id\":\"s_1\"}").unwrap();
        let mut writer = BackupWriter::new(root.join("backups/run-1"), data);
        writer.backup(&session).unwrap();
        assert_eq!(
            fs::read(writer.path().join("memory/session/history/s_1/index.json")).unwrap(),
            b"{\"id\":\"s_1\"}"
        );
        assert_eq!(writer.files(), 1);
        assert_eq!(writer.bytes(), 12);
        writer.backup(&session).unwrap();
        assert_eq!(writer.files(), 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn prune_removes_only_beyond_count_and_age() {
        let root = temp_root("prune");
        let _ = fs::remove_dir_all(&root);
        let data = root.join("data");
        let source = data.join("memory/session/current/main.json");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, br#"{"id":"s_1","status":"active"}"#).unwrap();
        let backups = root.join("backups");
        for name in ["a", "b", "c"] {
            let mut writer = BackupWriter::new(backups.join(name), data.clone());
            writer.backup(&source).unwrap();
            writer.publish().unwrap();
        }
        assert_eq!(prune(&backups, 1, 30, "a").removed, 0);
        let report = prune(&backups, 1, 0, "a");
        assert_eq!(report.removed, 1);
        assert!(report.errors.is_empty());
        assert!(backups.join("a").is_dir());
        assert!(backups.join("c").is_dir());
        assert!(!backups.join("b").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn relative_files_are_sorted_and_nested() {
        let root = temp_root("relative");
        fs::create_dir_all(root.join("backups/run/memory/session")).unwrap();
        fs::write(root.join("backups/run/b.txt"), b"b").unwrap();
        fs::write(root.join("backups/run/memory/session/a.json"), b"a").unwrap();
        let files = relative_files(&root.join("backups/run")).unwrap();
        assert_eq!(
            files,
            vec![
                PathBuf::from("b.txt"),
                PathBuf::from("memory/session/a.json")
            ]
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_source_outside_data_root() {
        let root = temp_root("outside");
        let data = root.join("data");
        fs::create_dir_all(&data).unwrap();
        let outside = root.join("outside.json");
        fs::write(&outside, b"x").unwrap();
        let mut writer = BackupWriter::new(root.join("backups/run-2"), data);
        assert!(writer.backup(&outside).is_err());
        assert!(!root.join("backups/run-2").exists());
        let _ = fs::remove_dir_all(root);
    }
}
