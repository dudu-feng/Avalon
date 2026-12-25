// 向量域：索引一致性检测与重建。
//
// 重建复用 FileSessionStore::rebuild_index，和原存储页入口行为一致；
// 维护台只负责独占执行与统一进度上报。

use anyhow::Result;

use crate::maintenance::scan::scan_sessions;
use crate::maintenance::types::{
    CheckResult, ItemState, MaintenanceCtx, ProgressPhase, ProgressSink, StepApply,
};
use crate::vector::RebuildProgress;

pub fn check(ctx: &MaintenanceCtx<'_>) -> CheckResult {
    let scan = scan_sessions(ctx);
    let indexed = ctx.vector.len();
    let detail = format!(
        "索引 {indexed} 条，可向量化块 {}{}",
        scan.total_chunks,
        if scan.truncated {
            "（归档块超出扫描上限，预期值为抽样结果）"
        } else {
            ""
        }
    );

    if !scan.errors.is_empty() {
        return CheckResult::new(
            ItemState::Unknown,
            format!(
                "会话记忆来源不完整，原向量库已保留。请先检查会话结构。{}",
                scan.errors.join("；")
            ),
        )
        .with_counts(scan.session_files, scan.total_chunks, scan.bytes);
    }

    if scan.truncated {
        return CheckResult::new(ItemState::Unknown, format!("{detail}，扫描未完成，无法确认一致性"))
            .with_counts(scan.session_files, scan.total_chunks, scan.bytes);
    }
    let indexed_ids: std::collections::HashSet<_> = ctx.vector.document_ids().into_iter().collect();
    let expected_ids: std::collections::HashSet<_> = scan.document_ids.into_iter().collect();
    let state = if indexed_ids == expected_ids {
        ItemState::Ok
    } else {
        ItemState::Pending
    };
    let detail = if state == ItemState::Ok {
        format!("{detail}，一致")
    } else {
        format!("{detail}，建议重建")
    };
    CheckResult::new(state, detail).with_counts(scan.session_files, scan.total_chunks, scan.bytes)
}

pub fn apply(ctx: &MaintenanceCtx<'_>, sink: &ProgressSink<'_>) -> Result<StepApply> {
    let stats = ctx.sessions.rebuild_index_cancellable(
        &|p: RebuildProgress| {
            sink.emit(ProgressPhase::Apply, p.processed, p.total, p.current);
        },
        ctx.cancel,
    )?;

    let processed = stats.archived_sessions + stats.active_sessions;
    Ok(StepApply {
        processed,
        changed: stats.total_chunks,
        skipped: 0,
        errors: stats.errors,
        cancelled: stats.cancelled,
    })
}
