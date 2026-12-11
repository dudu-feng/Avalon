// 文件域：旧文件根目录检测与可清理缓存统计。
//
// P1 只做检测：旧目录不自动移动（避免静默搬迁用户文件），缓存清理入口在 P3
// 接入现有 cleanup_files 的 TTL 逻辑。

use std::fs;
use std::path::Path;

use crate::maintenance::types::{CheckResult, ItemState, MaintenanceCtx};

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
                "检测到旧文件目录 {}（{files} 个文件，{}）。当前目录为 {}；维护台不会自动移动或删除旧目录。",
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
