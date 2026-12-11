// 文件域：旧文件根目录迁移与临时/缓存清理。
//
// 旧目录只复制、不删除源，且跳过目标已存在的文件，避免静默覆盖用户数据。
// 缓存清理复用 FileStore 的 TTL 逻辑，与设置页原 cleanup_files 命令一致。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{bail, Result};

use crate::file::{QUARANTINE_TTL_DAYS, TEMP_TTL_HOURS};
use crate::maintenance::backup::copy_verified;
use crate::maintenance::types::{
    CheckResult, ItemState, MaintenanceCtx, ProgressPhase, ProgressSink, StepApply,
};

pub fn legacy_root_check(ctx: &MaintenanceCtx<'_>) -> CheckResult {
    let cfg = ctx.config.get();
    if !cfg.paths.file_root.as_os_str().is_empty() {
        return CheckResult::new(
            ItemState::Ok,
            format!("已显式配置文件根目录: {}", cfg.file_root().display()),
        );
    }

    let legacy = cfg.legacy_file_root();
    let current = cfg.file_root();
    if legacy.is_dir() && legacy != current {
        let (files, bytes) = dir_usage(&legacy);
        CheckResult::new(
            ItemState::Pending,
            format!(
                "检测到旧文件目录 {}（{files} 个文件，{}）。当前目录为 {}；可在此复制到新目录，源目录不会被删除。",
                legacy.display(),
                human_bytes(bytes),
                current.display()
            ),
        )
        .with_counts(files, files, bytes)
    } else {
        CheckResult::new(ItemState::Ok, "未发现需要迁移的旧文件目录")
    }
}

/// temp / cache / quarantine 三个可清理目录的合计占用。
pub fn cache_cleanup_check(ctx: &MaintenanceCtx<'_>) -> CheckResult {
    let cfg = ctx.config.get();
    let dirs = [
        ("temp", cfg.temp_file_path()),
        ("cache", cfg.file_cache_path()),
        ("quarantine", cfg.file_quarantine_path()),
    ];
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut present = Vec::new();
    for (label, dir) in dirs {
        if !dir.is_dir() {
            continue;
        }
        let (n, b) = dir_usage(&dir);
        if n > 0 || b > 0 {
            present.push(format!("{label}: {n} 个 / {}", human_bytes(b)));
            files += n;
            bytes += b;
        }
    }

    if files == 0 && bytes == 0 {
        CheckResult::new(ItemState::Ok, "临时、缓存与隔离目录为空")
    } else {
        CheckResult::new(
            ItemState::Pending,
            format!(
                "可清理内容：{}。原始文件与隔离记录不会被删除。",
                present.join("；")
            ),
        )
        .with_counts(files, files, bytes)
    }
}

/// 把旧文件根目录复制到当前目录：目标已存在的文件跳过，源目录保持不变。
pub fn legacy_root_copy_apply(
    ctx: &MaintenanceCtx<'_>,
    sink: &ProgressSink<'_>,
) -> Result<StepApply> {
    let cfg = ctx.config.get();
    let source = cfg.legacy_file_root();
    let dest = cfg.file_root();
    if !source.is_dir() {
        bail!("未发现旧文件目录: {}", source.display());
    }
    if source == dest || dest.starts_with(&source) || source.starts_with(&dest) {
        bail!(
            "旧文件目录 {} 与当前文件目录 {} 重叠，拒绝复制",
            source.display(),
            dest.display()
        );
    }

    let (total, _) = dir_usage(&source);
    sink.emit(
        ProgressPhase::Apply,
        0,
        total,
        format!("从 {} 复制", source.display()),
    );
    let mut outcome = StepApply::default();
    copy_tree(&source, &dest, total, ctx.cancel, &mut outcome, sink);
    Ok(outcome)
}

/// 递归复制。单个文件失败记录到 errors 并继续，不删除源文件。
fn copy_tree(
    source: &Path,
    dest: &Path,
    total: usize,
    cancel: Option<&AtomicBool>,
    outcome: &mut StepApply,
    sink: &ProgressSink<'_>,
) {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        outcome.cancelled = true;
        return;
    }
    if let Err(e) = fs::create_dir_all(dest) {
        outcome
            .errors
            .push(format!("创建目录失败 {}: {e}", dest.display()));
        return;
    }

    let mut entries: Vec<PathBuf> = match fs::read_dir(source) {
        Ok(entries) => entries.flatten().map(|entry| entry.path()).collect(),
        Err(e) => {
            outcome
                .errors
                .push(format!("读取目录失败 {}: {e}", source.display()));
            return;
        }
    };
    entries.sort();

    for path in entries {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            outcome.cancelled = true;
            return;
        }
        let Ok(file_type) = fs::symlink_metadata(&path).map(|m| m.file_type()) else {
            outcome
                .errors
                .push(format!("读取文件类型失败: {}", path.display()));
            continue;
        };
        // 不跟随符号链接，避免把目标目录之外的内容复制进来
        if file_type.is_symlink() {
            outcome.skipped += 1;
            continue;
        }
        let name = path.file_name().unwrap_or_default();
        if file_type.is_dir() {
            // 空目录也要保留
            let _ = fs::create_dir_all(dest.join(name));
            copy_tree(&path, &dest.join(name), total, cancel, outcome, sink);
            if outcome.cancelled {
                return;
            }
            continue;
        }
        if !file_type.is_file() {
            outcome.skipped += 1;
            continue;
        }

        outcome.processed += 1;
        let target = dest.join(name);
        if target.exists() {
            outcome.skipped += 1;
            sink.emit(
                ProgressPhase::Apply,
                outcome.processed,
                total,
                format!("{}（已存在，跳过）", name.to_string_lossy()),
            );
            continue;
        }
        match copy_verified(&path, &target) {
            Ok(_) => outcome.changed += 1,
            Err(e) => outcome.errors.push(format!(
                "复制失败 {} -> {}: {e:#}",
                path.display(),
                target.display()
            )),
        }
        sink.emit(
            ProgressPhase::Apply,
            outcome.processed,
            total,
            name.to_string_lossy().into_owned(),
        );
    }
}

/// 清理 temp / quarantine / 视觉缓存；TTL 与设置页清理命令保持一致。
pub fn cache_cleanup_apply(ctx: &MaintenanceCtx<'_>, sink: &ProgressSink<'_>) -> Result<StepApply> {
    let cfg = ctx.config.get();
    let now = chrono::Local::now();
    sink.emit(ProgressPhase::Apply, 0, 0, "清理临时与隔离目录");
    let mut report = ctx
        .files
        .cleanup_with_ttl(now, TEMP_TTL_HOURS, QUARANTINE_TTL_DAYS)?;
    sink.emit(ProgressPhase::Apply, 0, 0, "清理视觉缓存");
    let cache = ctx.files.cleanup_cache(now, cfg.vision.cache_ttl_days)?;
    report.removed_files += cache.removed_files;
    report.removed_dirs += cache.removed_dirs;
    report.freed_bytes += cache.freed_bytes;
    sink.emit(ProgressPhase::Apply, 0, 0, "清理完成");

    Ok(StepApply {
        processed: (report.removed_files + report.removed_dirs) as usize,
        changed: report.removed_files as usize,
        skipped: 0,
        errors: Vec::new(),
        cancelled: false,
    })
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::maintenance::types::MaintenanceProgress;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "avalon_legacy_copy_{name}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn copy_tree_skips_existing_and_keeps_source() {
        let root = temp_dir("tree");
        let source = root.join("old");
        let dest = root.join("new");
        fs::create_dir_all(source.join("sub")).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(source.join("a.txt"), "new-a").unwrap();
        fs::write(source.join("sub/b.txt"), "b").unwrap();
        fs::write(dest.join("a.txt"), "old-a").unwrap();

        let noop = |_: MaintenanceProgress| {};
        let sink = ProgressSink::new("test", "files.legacy_root_copy", &noop);
        let mut outcome = StepApply::default();
        copy_tree(&source, &dest, 2, None, &mut outcome, &sink);

        assert_eq!(outcome.processed, 2);
        assert_eq!(outcome.changed, 1);
        assert_eq!(outcome.skipped, 1);
        assert!(outcome.errors.is_empty());
        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "old-a");
        assert_eq!(fs::read_to_string(dest.join("sub/b.txt")).unwrap(), "b");
        assert!(source.join("a.txt").is_file());
        let _ = fs::remove_dir_all(root);
    }
}

/// 递归统计目录下的文件数与字节数；读取失败的条目按 0 计。
fn dir_usage(dir: &Path) -> (usize, u64) {
    let mut files = 0usize;
    let mut bytes = 0u64;
    let Ok(entries) = fs::read_dir(dir) else {
        return (0, 0);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(t) if t.is_dir() => {
                let (n, b) = dir_usage(&path);
                files += n;
                bytes += b;
            }
            Ok(t) if t.is_file() => {
                files += 1;
                bytes += fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            }
            _ => {}
        }
    }
    (files, bytes)
}

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}
