// IPC：定时任务管理。

use std::sync::Arc;

use tauri::State;

use crate::scheduler::{
    parse_schedule, ScheduledTask, Scheduler, TaskNotifyChannel, TaskReadRun, TaskSource, TaskStore,
};

#[derive(serde::Serialize)]
pub struct TaskUpdateError {
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest: Option<Box<ScheduledTask>>,
}
impl From<anyhow::Error> for TaskUpdateError {
    fn from(error: anyhow::Error) -> Self {
        let latest = error
            .downcast_ref::<crate::scheduler::store::DefinitionConflict>()
            .map(|conflict| Box::new(conflict.latest.clone()));
        Self {
            message: error.to_string(),
            latest,
        }
    }
}

/// 创建定时任务（用户 UI 入口，source=User）。参数扁平化，返回完整任务。
#[tauri::command]
pub fn create_scheduled_task(
    name: String,
    prompt: String,
    schedule_type: String,
    schedule_value: String,
    notify_channel: Option<String>,
    notify_target: Option<String>,
    store: State<'_, Arc<TaskStore>>,
) -> Result<ScheduledTask, String> {
    let schedule = parse_schedule(&schedule_type, &schedule_value).map_err(|e| e.to_string())?;
    let notify_channel = TaskNotifyChannel::parse(notify_channel.as_deref().unwrap_or("none"))
        .map_err(|e| e.to_string())?;
    store
        .create(
            TaskSource::User,
            &name,
            &prompt,
            schedule,
            notify_channel,
            notify_target.as_deref(),
        )
        .map_err(|e| e.to_string())
}

/// 列出全部定时任务（创建时间倒序）
#[tauri::command]
pub fn list_scheduled_tasks(
    store: State<'_, Arc<TaskStore>>,
) -> Result<Vec<ScheduledTask>, String> {
    store.checked_list().map_err(|e| e.to_string())
}

/// 删除定时任务
#[tauri::command]
pub fn delete_scheduled_task(
    task_id: String,
    store: State<'_, Arc<TaskStore>>,
) -> Result<(), String> {
    store.delete(&task_id).map_err(|e| e.to_string())
}

/// 停用 / 启用定时任务（不删除）
#[tauri::command]
pub fn toggle_scheduled_task(
    task_id: String,
    enabled: bool,
    store: State<'_, Arc<TaskStore>>,
) -> Result<(), String> {
    store.toggle(&task_id, enabled).map_err(|e| e.to_string())
}

/// 编辑定时任务定义（名称/内容/触发方式），id 不变，执行历史保留
#[tauri::command]
#[allow(clippy::too_many_arguments)] // IPC 字段与前端表单一一对应，打包成结构体会多一层协议
pub fn update_scheduled_task(
    task_id: String,
    name: String,
    prompt: String,
    schedule_type: String,
    schedule_value: String,
    notify_channel: String,
    notify_target: Option<String>,
    expected_revision: u64,
    store: State<'_, Arc<TaskStore>>,
) -> Result<ScheduledTask, TaskUpdateError> {
    let schedule = parse_schedule(&schedule_type, &schedule_value)?;
    let notify_channel = TaskNotifyChannel::parse(&notify_channel)?;
    store
        .update_definition(
            &task_id,
            Some(expected_revision),
            &name,
            &prompt,
            schedule,
            Some(notify_channel),
            Some(notify_target.as_deref()),
        )
        .map_err(Into::into)
}

/// 清除某任务的未读标记（前端查看执行历史后调用）
#[tauri::command]
pub fn mark_task_read(
    task_id: String,
    displayed_runs: Vec<TaskReadRun>,
    store: State<'_, Arc<TaskStore>>,
) -> Result<(), String> {
    store
        .mark_read_displayed(&task_id, &displayed_runs)
        .map_err(|e| e.to_string())
}

/// 全部任务的未读执行总数（驱动侧边栏角标）
#[tauri::command]
pub fn get_unread_task_count(store: State<'_, Arc<TaskStore>>) -> Result<usize, String> {
    Ok(store.unread_count())
}

/// 用户已修复原文件后重新加载；不自动选择历史备份。
#[tauri::command]
pub fn reload_scheduled_tasks(store: State<'_, Arc<TaskStore>>) -> Result<(), String> {
    store.reload().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn retry_interrupted_task(
    task_id: String,
    run_index: usize,
    scheduler: State<'_, Arc<Scheduler>>,
) -> Result<(), String> {
    scheduler
        .retry_interrupted(&task_id, run_index)
        .map_err(|e| e.to_string())
}
