// IPC：数据维护。
//
// 体检与计划是只读操作，放到阻塞线程执行；执行通过维护服务获得 Engine
// 全局单写者队列的独占许可，并沿 Channel 推送逐步骤进度。

use std::sync::Arc;

use tauri::ipc::Channel;
use tauri::State;

use crate::maintenance::types::{
    BackupInfo, MaintenancePlan, MaintenanceProgress, MaintenanceReport, RestoreReport,
    RunMaintenanceRequest, RunRecord,
};
use crate::maintenance::MaintenanceService;

#[tauri::command]
pub async fn maintenance_plan(
    service: State<'_, Arc<MaintenanceService>>,
    action_ids: Vec<String>,
    backup: Option<bool>,
) -> Result<MaintenancePlan, String> {
    let service = service.inner().clone();
    tokio::task::spawn_blocking(move || service.plan(&action_ids, backup))
        .await
        .map_err(|e| format!("维护计划线程失败: {e}"))?
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub async fn run_maintenance(
    app: tauri::AppHandle,
    service: State<'_, Arc<MaintenanceService>>,
    channels: State<'_, Arc<crate::channel::ChannelManager>>,
    request: RunMaintenanceRequest,
    on_event: Channel<MaintenanceProgress>,
) -> Result<MaintenanceReport, String> {
    let service = service.inner().clone();
    let channels = channels.inner().clone();
    use tauri::Emitter;
    let structure = request
        .action_ids
        .first()
        .is_some_and(|id| id == crate::maintenance::registry::STRUCTURE);
    let contacts = request
        .action_ids
        .first()
        .is_some_and(|id| id == crate::maintenance::registry::CONTACTS);
    let result = service
        .run(request, move |progress| {
            let _ = on_event.send(progress);
        })
        .await
        .map_err(|e| format!("{e:#}"));
    let changed = result
        .as_ref()
        .is_ok_and(|report| report.steps.iter().any(|s| s.changed > 0));
    if structure && changed {
        let _ = app.emit(
            "session-updated",
            serde_json::json!({"maintenance_restore": true}),
        );
    }
    if contacts && changed {
        if let Err(error) = channels.reload_contacts() {
            log::warn!(target: "maintenance", "转换通讯录后刷新渠道状态失败: {error:#}");
        }
        let _ = app.emit("contacts-updated", serde_json::json!({}));
    }
    result
}

#[tauri::command]
pub fn maintenance_history(
    service: State<'_, Arc<MaintenanceService>>,
    limit: Option<usize>,
) -> Vec<RunRecord> {
    service.history(limit.unwrap_or(20))
}

/// 请求取消当前维护运行。返回 false 表示当前没有可取消的任务。
#[tauri::command]
pub fn cancel_maintenance(service: State<'_, Arc<MaintenanceService>>) -> bool {
    service.cancel_current()
}

/// 列出可恢复的备份。
#[tauri::command]
pub async fn maintenance_backups(
    service: State<'_, Arc<MaintenanceService>>,
) -> Result<Vec<BackupInfo>, String> {
    let service = service.inner().clone();
    tokio::task::spawn_blocking(move || service.backups())
        .await
        .map_err(|e| format!("读取备份目录失败: {e}"))
}

/// 从备份恢复；经 Engine 队列获得独占许可。
#[tauri::command]
pub async fn restore_maintenance_backup(
    app: tauri::AppHandle,
    service: State<'_, Arc<MaintenanceService>>,
    run_id: String,
) -> Result<RestoreReport, String> {
    use tauri::Emitter;
    let service = service.inner().clone();
    let result = service.restore(&run_id).await.map_err(|e| format!("{e:#}"));
    // 报错也可能已有部分文件发布，所有窗口都重新核对当前会话。
    if let Err(error) = app.emit(
        "session-updated",
        serde_json::json!({"maintenance_restore": true}),
    ) {
        log::warn!("广播维护恢复后的会话刷新失败: {error}");
    }
    result
}
