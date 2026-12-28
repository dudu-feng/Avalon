//! 只按用户请求检查会话结构或补齐可无损转换的字段。
use crate::maintenance::types::{
    CheckResult, ItemState, MaintenanceCtx, ProgressPhase, ProgressSink, StepApply,
};
use crate::session::store::{ChunkMigrationMode, ChunkMigrationProgress};
use anyhow::{Context, Result};
use std::path::Path;

/// 检查、计划和执行使用同一份维护目标与真实变更判定。
pub fn chunks_v2_check(ctx: &MaintenanceCtx<'_>) -> CheckResult {
    chunks_check(ctx, ChunkMigrationMode::Backfill)
}
#[cfg(test)]
pub fn chunks_compact_check(ctx: &MaintenanceCtx<'_>) -> CheckResult {
    chunks_check(ctx, ChunkMigrationMode::Compact)
}
fn chunks_check(ctx: &MaintenanceCtx<'_>, mode: ChunkMigrationMode) -> CheckResult {
    let stats = ctx.sessions.inspect_chunk_migration(mode);
    let mut notes = stats.errors.clone();
    notes.extend(stats.notes.iter().cloned());
    if stats.legacy_sessions > 0 {
        notes.push(format!(
            "将把 {} 个旧渠道会话单独归档，保留原始消息",
            stats.legacy_sessions
        ));
    }
    if stats.old_stage > 0 {
        notes.push(format!(
            "{} 处旧阶段保留原始形状，未做有损转换",
            stats.old_stage
        ));
    }
    let state = if !stats.errors.is_empty() {
        ItemState::Blocked
    } else if !notes.is_empty() {
        ItemState::Warning
    } else if stats.changed > 0 {
        ItemState::Pending
    } else {
        ItemState::Ok
    };
    if state == ItemState::Blocked {
        return CheckResult::new(state, notes.join("；")).with_counts(stats.files, 0, 0);
    }
    if stats.legacy_summaries > 0 {
        notes.push(format!(
            "已核验 {} 条旧版合并摘要，重建向量库时每条计为一条记忆",
            stats.legacy_summaries
        ));
    }
    let detail = format!(
        "已检查 {} 个文件、{} 个普通记忆块，可无损转换 {} 项{}",
        stats.files,
        stats.chunks,
        stats.changed,
        if notes.is_empty() {
            String::new()
        } else {
            format!("；{}", notes.join("；"))
        }
    );
    CheckResult::new(state, detail).with_counts(stats.files, stats.changed, stats.bytes)
}

/// 无损回填：只补 v2 元信息，不裁剪既有内容。
pub fn backfill_apply(ctx: &MaintenanceCtx<'_>, sink: &ProgressSink<'_>) -> Result<StepApply> {
    migrate_chunks(ctx, sink, ChunkMigrationMode::Backfill)
}

/// 紧凑化（高级）：对旧块执行完整 normalize，可能裁掉旧摘要细节。
#[cfg(test)]
pub fn compact_apply(ctx: &MaintenanceCtx<'_>, sink: &ProgressSink<'_>) -> Result<StepApply> {
    migrate_chunks(ctx, sink, ChunkMigrationMode::Compact)
}

fn migrate_chunks(
    ctx: &MaintenanceCtx<'_>,
    sink: &ProgressSink<'_>,
    mode: ChunkMigrationMode,
) -> Result<StepApply> {
    let backup = ctx.backup.context("重构会话结构需要备份")?;
    let mut backup_file = |path: &Path| -> Result<()> {
        let mut writer = backup.borrow_mut();
        if writer.files() == 0 {
            writer.reserve_unique()?;
            let id = writer.path().file_name().context("备份目录缺少标识")?;
            sink.backup_id
                .get_or_init(|| id.to_string_lossy().into_owned());
            sink.emit(ProgressPhase::Backup, 0, 0, "备份待改写文件");
        }
        writer.backup(path)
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
        &mut || backup.borrow_mut().publish(),
    )?;

    Ok(StepApply {
        processed: stats.files,
        changed: stats.changed,
        skipped: stats.notes.len(),
        errors: stats.errors,
        cancelled: stats.cancelled,
    })
}
