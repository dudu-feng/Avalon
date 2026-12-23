// IPC：数据运维控制台。
//
// 体检与计划是只读操作，放到阻塞线程执行；执行通过维护服务获得 Engine
// 全局单写者队列的独占许可，并沿 Channel 推送逐步骤进度。

use std::sync::Arc;

use tauri::ipc::Channel;
use tauri::State;

use crate::maintenance::types::{
    BackupInfo, MaintenanceOverview, MaintenancePlan, MaintenanceProgress, MaintenanceReport,
    RestoreReport, RunMaintenanceRequest, RunRecord,
};
use crate::maintenance::MaintenanceService;

#[tauri::command]
pub async fn maintenance_overview(
    service: State<'_, Arc<MaintenanceService>>,
) -> Result<MaintenanceOverview, String> {
    let service = service.inner().clone();
    tokio::task::spawn_blocking(move || service.overview())
        .await
        .map_err(|e| format!("维护体检线程失败: {e}"))?
        .map_err(|e| format!("{e:#}"))
}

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
    service: State<'_, Arc<MaintenanceService>>,
    request: RunMaintenanceRequest,
    on_event: Channel<MaintenanceProgress>,
) -> Result<MaintenanceReport, String> {
    let service = service.inner().clone();
    service
        .run(request, move |progress| {
            let _ = on_event.send(progress);
        })
        .await
        .map_err(|e| format!("{e:#}"))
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
