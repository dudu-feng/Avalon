// IPC：灵魂 / 画像条目管理。桌面保留完整管理能力，智能体权限不限制用户。

use std::sync::Arc;

use tauri::State;

use crate::prompt::PromptAssembler;
use crate::soul::{EntryCategory, SoulEntry, SoulEntryDetail, SoulEntrySummary, SoulRegistry};

#[tauri::command]
pub async fn list_soul_entries(
    registry: State<'_, Arc<SoulRegistry>>,
) -> Result<Vec<SoulEntrySummary>, String> {
    let registry = registry.inner().clone();
    tokio::task::spawn_blocking(move || registry.list_visible_summaries())
        .await
        .map_err(|_| "读取核心条目失败：后台任务异常".to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_soul_entry(
    id: String,
    registry: State<'_, Arc<SoulRegistry>>,
) -> Result<SoulEntryDetail, String> {
    registry.get(&id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_soul_entry_enabled(
    id: String,
    enabled: bool,
    registry: State<'_, Arc<SoulRegistry>>,
    prompt: State<'_, Arc<PromptAssembler>>,
) -> Result<SoulEntry, String> {
    prompt
        .apply_soul_mutation(registry.set_enabled(&id, enabled))
        .map_err(|e| e.to_string())
}

/// 智能体无此工具，编辑权限由用户决定。
#[tauri::command]
pub fn set_soul_entry_agent_editable(
    id: String,
    agent_editable: bool,
    registry: State<'_, Arc<SoulRegistry>>,
    prompt: State<'_, Arc<PromptAssembler>>,
) -> Result<SoulEntry, String> {
    prompt
        .apply_soul_mutation(registry.set_agent_editable(&id, agent_editable))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_soul_entry(
    category: String,
    title: String,
    content: String,
    agent_editable: Option<bool>,
    registry: State<'_, Arc<SoulRegistry>>,
    prompt: State<'_, Arc<PromptAssembler>>,
) -> Result<SoulEntry, String> {
    let category = EntryCategory::parse(&category)
        .ok_or_else(|| "category 应为 soul 或 profile".to_string())?;
    prompt
        .apply_soul_mutation(registry.create(
            category,
            &title,
            &content,
            agent_editable.unwrap_or(false),
        ))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn update_soul_entry(
    id: String,
    title: Option<String>,
    content: Option<String>,
    registry: State<'_, Arc<SoulRegistry>>,
    prompt: State<'_, Arc<PromptAssembler>>,
) -> Result<SoulEntry, String> {
    prompt
        .apply_soul_mutation(registry.update(&id, title.as_deref(), content.as_deref()))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_soul_entry(
    id: String,
    registry: State<'_, Arc<SoulRegistry>>,
    prompt: State<'_, Arc<PromptAssembler>>,
) -> Result<(), String> {
    prompt
        .apply_soul_mutation(registry.delete(&id))
        .map_err(|e| e.to_string())
}
