// 梦境域：只读展示决策账本状态。
//
// 账本条目绑定块内容的版本摘要；源块变化后自动失效，不需要数据迁移。

use std::fs;

use serde_json::Value;

use crate::maintenance::types::{CheckResult, ItemState, MaintenanceCtx};

pub fn ledger_info_check(ctx: &MaintenanceCtx<'_>) -> CheckResult {
    let root = ctx.config.get().session_path();
    let ledger = root.join("dream/decisions-v1.json");
    let runs_dir = root.join("dream/runs");

    let runs = fs::read_dir(&runs_dir)
        .map(|entries| entries.flatten().count())
        .unwrap_or(0);

    match fs::read(&ledger) {
        Ok(bytes) => match serde_json::from_slice::<Vec<Value>>(&bytes) {
            Ok(rows) => {
                let active = rows
                    .iter()
                    .filter(|row| !row.get("revoked").and_then(Value::as_bool).unwrap_or(false))
                    .count();
                CheckResult::new(
                    ItemState::Ok,
                    format!(
                        "决策账本 {} 条（{} 条生效），运行记录 {runs} 份",
                        rows.len(),
                        active
                    ),
                )
                .with_counts(1, rows.len(), bytes.len() as u64)
            }
            Err(e) => CheckResult::new(ItemState::Warning, format!("决策账本无法解析: {e}")),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => CheckResult::new(
            ItemState::Ok,
            format!("尚无梦境决策记录；运行记录 {runs} 份"),
        ),
        Err(e) => CheckResult::new(ItemState::Unknown, format!("读取决策账本失败: {e}")),
    }
}
