// 会话域：启动迁移状态与压缩块结构检测。
//
// 启动迁移本身仍在 session/store/migration.rs；维护台读取同一个 marker，
// 避免出现「启动已完成、UI 仍显示待处理」的分裂状态。

use std::fs;

use crate::maintenance::scan::scan_sessions;
use crate::maintenance::types::{CheckResult, ItemState, MaintenanceCtx};
use crate::session::store::{TOOLCHAIN_CLEANUP_MARKER, UNIFIED_SESSION_MARKER};

fn marker_detail(content: &str) -> String {
    let pairs: Vec<String> = content
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    if pairs.is_empty() {
        String::new()
    } else {
        format!("（{}）", pairs.join("，"))
    }
}

pub fn unified_main_check(ctx: &MaintenanceCtx<'_>) -> CheckResult {
    let path = ctx.config.get().session_path().join(UNIFIED_SESSION_MARKER);
    match fs::read_to_string(&path) {
        Ok(content) => CheckResult::new(
            ItemState::Ok,
            format!("统一主会话迁移已完成{}", marker_detail(&content)),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => CheckResult::new(
            ItemState::Pending,
            "尚未记录统一会话迁移标记。重启应用会自动重试；若反复出现，说明迁移文件写入失败。",
        ),
        Err(e) => CheckResult::new(ItemState::Unknown, format!("读取迁移标记失败: {e}")),
    }
}

pub fn toolchain_cleanup_check(ctx: &MaintenanceCtx<'_>) -> CheckResult {
    let path = ctx
        .config
        .get()
        .session_path()
        .join(TOOLCHAIN_CLEANUP_MARKER);
    match fs::read_to_string(&path) {
        Ok(content) => CheckResult::new(
            ItemState::Ok,
            format!("旧会话工具链清洗已完成{}", marker_detail(&content)),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => CheckResult::new(
            ItemState::Pending,
            "尚未记录工具链清洗标记。重启应用会自动重试；若反复出现，说明清洗文件写入失败。",
        ),
        Err(e) => CheckResult::new(ItemState::Unknown, format!("读取清洗标记失败: {e}")),
    }
}

/// 压缩块 v2 结构检测。P1 只报告数量，无损回填入口在 P2 实现。
pub fn chunks_v2_check(ctx: &MaintenanceCtx<'_>) -> CheckResult {
    let scan = scan_sessions(ctx);
    let mut notes = Vec::new();
    if scan.old_chunks > 0 {
        notes.push(format!(
            "{} 个普通块仍是旧版结构（schema_version < 2）",
            scan.old_chunks
        ));
    }
    if scan.old_stage > 0 {
        notes.push(format!("{} 处阶段记忆仍是旧普通块形状", scan.old_stage));
    }
    if scan.truncated {
        notes.push("归档块数量超过扫描上限，统计为抽样结果".to_string());
    }
    if !scan.errors.is_empty() {
        notes.push(format!("{} 个文件无法读取或解析", scan.errors.len()));
    }

    let state = if !scan.errors.is_empty() {
        ItemState::Warning
    } else if scan.old_chunks > 0 || scan.old_stage > 0 {
        ItemState::Pending
    } else {
        ItemState::Ok
    };
    let detail = if notes.is_empty() {
        format!(
            "已检查 {} 个会话文件，{} 个普通块均为 v2 结构",
            scan.session_files, scan.total_chunks
        )
    } else {
        format!(
            "已检查 {} 个会话文件、{} 个普通块：{}",
            scan.session_files,
            scan.total_chunks,
            notes.join("；")
        )
    };
    CheckResult::new(state, detail).with_counts(scan.session_files, scan.total_chunks, scan.bytes)
}
