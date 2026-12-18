// 会话域：启动迁移状态与压缩块结构检测。
//
// 启动迁移本身仍在 session/store/migration.rs；启动流程与维护台都经注册表
// 调用同一组 apply，读取同一个 marker，避免「启动已完成、UI 仍显示待处理」。

use std::fs;
use std::path::Path;

use anyhow::Result;

use crate::maintenance::scan::scan_sessions;
use crate::maintenance::types::{
    CheckResult, ItemState, MaintenanceCtx, ProgressPhase, ProgressSink, StepApply,
};
use crate::session::store::{
    ChunkMigrationMode, ChunkMigrationProgress, TOOLCHAIN_CLEANUP_MARKER, UNIFIED_SESSION_MARKER,
};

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

/// 统一主会话迁移：复用启动时的幂等实现，成功后才写 marker。
pub fn unified_main_apply(ctx: &MaintenanceCtx<'_>, sink: &ProgressSink<'_>) -> Result<StepApply> {
    sink.emit(ProgressPhase::Prepare, 0, 0, "统一主会话迁移");
    let report = ctx.sessions.migrate_to_main_session()?;
    sink.emit(ProgressPhase::Apply, 0, 0, "迁移完成");
    Ok(StepApply {
        processed: report.archived,
        changed: report.merged_messages,
        skipped: report.skipped_turns,
        errors: (report.failures > 0)
            .then(|| format!("{} 个文件失败", report.failures))
            .into_iter()
            .collect(),
        cancelled: false,
    })
}

/// 旧工具链清洗：删除缺少配对结果的半条工具链，保留其余消息。
pub fn toolchain_cleanup_apply(
    ctx: &MaintenanceCtx<'_>,
    sink: &ProgressSink<'_>,
) -> Result<StepApply> {
    sink.emit(ProgressPhase::Prepare, 0, 0, "扫描旧工具链");
    let removed = ctx.sessions.cleanup_legacy_tool_chains()?;
    sink.emit(ProgressPhase::Apply, 0, 0, "清洗完成");
    Ok(StepApply {
        processed: removed,
        changed: removed,
        skipped: 0,
        errors: Vec::new(),
        cancelled: false,
    })
}

/// 压缩块 v2 结构检测（无损回填与紧凑化共用）。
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

pub fn artifact_integrity_check(ctx: &MaintenanceCtx<'_>) -> CheckResult {
    let audit = ctx.sessions.audit_artifacts();
    let state = if audit.incomplete > 0
        || audit.missing > 0
        || audit.mismatch > 0
        || audit.duplicate > 0
        || audit.orphan_candidates > 0
    {
        ItemState::Warning
    } else {
        ItemState::Ok
    };
    let mut detail = format!(
        "已检查 {} 个文件、{} 条工具结果引用。按会话内的结果 ID 统计，缺失 {} 个，内容长度或编码不符 {} 个，重复引用 {} 个。",
        audit.files, audit.references, audit.missing, audit.mismatch, audit.duplicate,
    );
    if audit.incomplete > 0 {
        detail.push_str(&format!(
            "扫描不完整（{} 次检查未完成），不报告孤立文件候选。",
            audit.incomplete
        ));
    } else {
        detail.push_str(&format!(
            "仅对已归档会话统计孤立文件候选：{} 个。",
            audit.orphan_candidates
        ));
    }
    CheckResult::new(state, detail).with_counts(audit.files, audit.references, audit.bytes)
}

/// 无损回填：只补 v2 元信息，不裁剪既有内容。
pub fn backfill_apply(ctx: &MaintenanceCtx<'_>, sink: &ProgressSink<'_>) -> Result<StepApply> {
    migrate_chunks(ctx, sink, ChunkMigrationMode::Backfill)
}

/// 紧凑化（高级）：对旧块执行完整 normalize，可能裁掉旧摘要细节。
pub fn compact_apply(ctx: &MaintenanceCtx<'_>, sink: &ProgressSink<'_>) -> Result<StepApply> {
    migrate_chunks(ctx, sink, ChunkMigrationMode::Compact)
}

fn migrate_chunks(
    ctx: &MaintenanceCtx<'_>,
    sink: &ProgressSink<'_>,
    mode: ChunkMigrationMode,
) -> Result<StepApply> {
    if ctx.backup.is_some() {
        sink.emit(ProgressPhase::Backup, 0, 0, "备份待改写文件");
    }
    let mut backup_file = |path: &Path| -> Result<()> {
        match ctx.backup {
            Some(cell) => cell.borrow_mut().backup(path),
            None => Ok(()),
        }
    };
    let stats = ctx.sessions.migrate_chunks(
        mode,
        ctx.cancel,
        &|progress: ChunkMigrationProgress| {
            sink.emit(
                ProgressPhase::Apply,
                progress.processed,
                progress.total,
                progress.current,
            );
        },
        &mut backup_file,
    )?;

    Ok(StepApply {
        processed: stats.files,
        changed: stats.changed,
        skipped: 0,
        errors: stats.errors,
        cancelled: stats.cancelled,
    })
}
