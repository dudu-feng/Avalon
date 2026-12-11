// 维护运行的备份写入器。
//
// 备份目录：data/maintenance/backups/{run_id}/，按源文件相对 data_root 的路径镜像。
// 只备份本步骤真正会改写的文件；写入前全部备份，任一失败则中止本次步骤。
// 向量索引与缓存不备份（可按会话文件重建）。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};

pub struct BackupWriter {
    root: PathBuf,
    data_root: PathBuf,
    files: usize,
    bytes: u64,
}

impl BackupWriter {
    pub fn new(root: PathBuf, data_root: PathBuf) -> Self {
        Self {
            root,
            data_root,
            files: 0,
            bytes: 0,
        }
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    pub fn files(&self) -> usize {
        self.files
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// 把源文件复制到备份目录。同一文件重复调用只复制一次。
    ///
    /// 源文件必须位于 data_root 之内：备份路径按相对路径推导，
    /// 避免 `..` 或盘符进入备份目录结构。
    pub fn backup(&mut self, source: &Path) -> Result<()> {
        let relative = source.strip_prefix(&self.data_root).with_context(|| {
            format!(
                "拒绝备份数据根目录之外的文件: {}（data_root={}）",
                source.display(),
                self.data_root.display()
            )
        })?;
        if relative.as_os_str().is_empty() {
            bail!("备份源路径为空: {}", source.display());
        }

        let metadata = fs::metadata(source)
            .with_context(|| format!("读取待备份文件失败: {}", source.display()))?;
        if !metadata.is_file() {
            bail!("待备份路径不是文件: {}", source.display());
        }

        let dest = self.root.join(relative);
        if dest.exists() {
            return Ok(());
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("创建备份目录失败: {}", parent.display()))?;
        }
        fs::copy(source, &dest)
            .with_context(|| format!("备份文件失败: {} → {}", source.display(), dest.display()))?;

        let copied =
            fs::metadata(&dest).with_context(|| format!("校验备份文件失败: {}", dest.display()))?;
        if copied.len() != metadata.len() {
            bail!(
                "备份文件大小不一致: {}（源 {} 字节，备份 {} 字节）",
                dest.display(),
                metadata.len(),
                copied.len()
            );
        }

        self.files += 1;
        self.bytes += metadata.len();
        Ok(())
    }
}

/// 复制并校验长度，避免磁盘写满时把截断文件当成成功。
pub fn copy_verified(source: &Path, target: &Path) -> Result<u64> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建目录失败: {}", parent.display()))?;
    }
    fs::copy(source, target).with_context(|| format!("复制失败: {}", source.display()))?;
    let source_len = fs::metadata(source)
        .with_context(|| format!("读取源文件信息失败: {}", source.display()))?
        .len();
    let target_len = fs::metadata(target)
        .with_context(|| format!("读取目标文件信息失败: {}", target.display()))?
        .len();
    if source_len != target_len {
        bail!("复制后长度不一致（{source_len} != {target_len}）");
    }
    Ok(target_len)
}

/// 备份目录的占用概览。
#[derive(Debug, Clone)]
pub struct BackupUsage {
    pub run_id: String,
    pub files: usize,
    pub bytes: u64,
    pub modified: Option<SystemTime>,
}

/// 列出备份根目录下的各次运行备份（按 run_id 新的在前）。
pub fn list(root: &Path) -> Vec<BackupUsage> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out: Vec<BackupUsage> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            let run_id = path.file_name()?.to_string_lossy().into_owned();
            let (files, bytes) = usage(&path);
            Some(BackupUsage {
                run_id,
                files,
                bytes,
                modified: entry.metadata().ok().and_then(|m| m.modified().ok()),
            })
        })
        .collect();
    out.sort_by(|a, b| b.run_id.cmp(&a.run_id));
    out
}

/// 递归统计备份目录内的文件数与字节数。
pub fn usage(dir: &Path) -> (usize, u64) {
    let mut files = 0usize;
    let mut bytes = 0u64;
    let Ok(entries) = fs::read_dir(dir) else {
        return (0, 0);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(t) if t.is_dir() => {
                let (n, b) = usage(&path);
                files += n;
                bytes += b;
            }
            Ok(t) if t.is_file() => {
                files += 1;
                bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
            _ => {}
        }
    }
    (files, bytes)
}

/// 收集备份目录内的相对文件路径（排序稳定），供恢复使用。
pub fn relative_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    collect_files(root, Path::new(""), &mut out)?;
    out.sort();
    Ok(out)
}

fn collect_files(root: &Path, relative: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries =
        fs::read_dir(root).with_context(|| format!("读取备份目录失败: {}", root.display()))?;
    for entry in entries {
        let entry = entry.context("读取备份条目失败")?;
        let file_type = entry.file_type().context("读取备份条目类型失败")?;
        let name = entry.file_name();
        let rel = relative.join(name);
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_files(&entry.path(), &rel, out)?;
        } else if file_type.is_file() {
            out.push(rel);
        }
    }
    Ok(())
}

/// 备份保留策略的执行结果。
#[derive(Debug, Default)]
pub struct PruneReport {
    pub removed: usize,
    pub errors: Vec<String>,
}

/// 清理旧备份：只有同时「超出保留数量」且「超过最大天数」的目录才会删除。
///
/// 采用双条件而不是任一条件，是为了避免一次批量运行后立刻清掉仍可能
/// 用于恢复的近期备份；`protect` 指定的本次运行目录永远不删。
pub fn prune(root: &Path, keep: usize, max_age_days: i64, protect: &str) -> PruneReport {
    let keep = keep.max(1);
    let cutoff = u64::try_from(max_age_days)
        .ok()
        .and_then(|days| days.checked_mul(24 * 60 * 60))
        .and_then(|secs| SystemTime::now().checked_sub(Duration::from_secs(secs)));
    let Ok(entries) = fs::read_dir(root) else {
        return PruneReport::default();
    };
    let mut dirs: Vec<(String, PathBuf, Option<SystemTime>)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            let name = path.file_name()?.to_string_lossy().into_owned();
            Some((
                name,
                path,
                entry.metadata().ok().and_then(|m| m.modified().ok()),
            ))
        })
        .collect();
    dirs.sort_by(|a, b| b.0.cmp(&a.0));

    let mut report = PruneReport::default();
    for (index, (name, path, modified)) in dirs.into_iter().enumerate() {
        if index < keep || name == protect {
            continue;
        }
        let Some(cutoff) = cutoff else {
            continue;
        };
        let old = modified.is_some_and(|time| time < cutoff);
        if !old {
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
    use std::path::Path;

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
        let data = root.join("data");
        let session = data.join("memory/session/history/s_1/index.json");
        fs::create_dir_all(session.parent().unwrap()).unwrap();
        fs::write(&session, b"{\"id\":\"s_1\"}").unwrap();

        let mut writer = BackupWriter::new(root.join("backups/run-1"), data.clone());
        writer.backup(&session).unwrap();
        let dest = root
            .join("backups/run-1")
            .join("memory/session/history/s_1/index.json");
        assert_eq!(fs::read(&dest).unwrap(), b"{\"id\":\"s_1\"}");
        assert_eq!(writer.files(), 1);
        assert_eq!(writer.bytes(), 12);

        // 重复备份同一文件不重复计数
        writer.backup(&session).unwrap();
        assert_eq!(writer.files(), 1);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn prune_removes_only_beyond_count_and_age() {
        let root = temp_root("prune");
        for name in ["a", "b", "c"] {
            fs::create_dir_all(root.join("backups").join(name)).unwrap();
        }
        let backups = root.join("backups");

        // 只超出数量但未超过天数：保留
        assert_eq!(prune(&backups, 1, 30, "a").removed, 0);

        // 同时超出数量和天数：删除 b，但保留本次运行 a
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
        assert!(!Path::new(&root.join("backups/run-2")).exists());
        let _ = fs::remove_dir_all(root);
    }
}
