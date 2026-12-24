// 配置域：检测旧的 `[llm]` 结构。
//
// 只检查原始 TOML，不在这里保存配置。加载阶段已把旧结构迁移到内存中的
// `models[]`；维护台若直接走 `save` 可能把环境变量覆盖后的密钥写回文件。

use std::fs;

use crate::maintenance::scan::config_legacy;
use crate::maintenance::types::{CheckResult, ItemState, MaintenanceCtx};

pub fn check(ctx: &MaintenanceCtx<'_>) -> CheckResult {
    let path = ctx.config.get().config_path.clone();
    match fs::read_to_string(&path) {
        Ok(content) => {
            let bytes = content.len() as u64;
            if toml::from_str::<crate::config::AppConfig>(&content).is_err() {
                return CheckResult::new(ItemState::Warning, "配置格式无效，原件已保留；请修复后在设置重新读取").with_counts(1, 0, bytes);
            }
            if ctx.config.editable().runtime_status.is_some_and(|s| s.recovery_required) {
                return CheckResult::new(ItemState::Warning, "配置仍处于待恢复状态，请显式重新读取后核对").with_counts(1, 0, bytes);
            }
            if config_legacy(&content) {
                CheckResult::new(
                    ItemState::Warning,
                    "配置文件仍是旧版 [llm] 结构。当前运行已自动兼容；打开设置并保存一次即可回写为 models[]。",
                )
                .with_counts(1, 1, bytes)
            } else {
                CheckResult::new(ItemState::Ok, "配置结构正常").with_counts(0, 0, bytes)
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => CheckResult::new(
            ItemState::Unknown,
            format!("未找到配置文件: {}", path.display()),
        ),
        Err(e) => CheckResult::new(ItemState::Unknown, format!("读取配置失败: {e}")),
    }
}
