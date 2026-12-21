// 旧核心条目迁移与备份恢复仅提供桌面 IPC，不注册为智能体工具。

use std::sync::Arc;

use tauri::State;

use crate::diary::DiaryRegistry;
use crate::maintenance::soul_diary::{
    BackupSummary, MigrationPreview, MigrationResult, SoulDiaryMigration,
};
use crate::maintenance::MaintenanceService;
use crate::prompt::PromptAssembler;
use crate::soul::SoulRegistry;

#[tauri::command]
pub async fn preview_soul_diary_migration(
    migration: State<'_, SoulDiaryMigration>,
    soul: State<'_, Arc<SoulRegistry>>,
) -> Result<MigrationPreview, String> {
    let migration = migration.inner().clone();
    let soul = soul.inner().clone();
    tokio::task::spawn_blocking(move || migration.preview(&soul))
        .await
        .map_err(|e| format!("读取迁移预览失败: {e}"))?
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub async fn execute_soul_diary_migration(
    snapshot: String,
    selected_ids: Vec<String>,
    confirm_enabled: bool,
    migration: State<'_, SoulDiaryMigration>,
    soul: State<'_, Arc<SoulRegistry>>,
    diary: State<'_, Arc<DiaryRegistry>>,
    prompt: State<'_, Arc<PromptAssembler>>,
    maintenance: State<'_, Arc<MaintenanceService>>,
) -> Result<MigrationResult, String> {
    let (migration, soul, diary, prompt) = (
        migration.inner().clone(),
        soul.inner().clone(),
        diary.inner().clone(),
        prompt.inner().clone(),
    );
    maintenance
        .inner()
        .run_exclusive(move || {
            migration.execute(
                (&soul, &diary),
                &snapshot,
                &selected_ids,
                confirm_enabled,
                || prompt.refresh(),
            )
        })
        .await
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub async fn list_soul_diary_migration_backups(
    migration: State<'_, SoulDiaryMigration>,
) -> Result<Vec<BackupSummary>, String> {
    let migration = migration.inner().clone();
    tokio::task::spawn_blocking(move || migration.list())
        .await
        .map_err(|e| format!("读取迁移备份列表失败: {e}"))?
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub async fn recover_soul_diary_migration(
    backup_id: String,
    migration: State<'_, SoulDiaryMigration>,
    soul: State<'_, Arc<SoulRegistry>>,
    diary: State<'_, Arc<DiaryRegistry>>,
    prompt: State<'_, Arc<PromptAssembler>>,
    maintenance: State<'_, Arc<MaintenanceService>>,
) -> Result<MigrationResult, String> {
    let (migration, soul, diary, prompt) = (
        migration.inner().clone(),
        soul.inner().clone(),
        diary.inner().clone(),
        prompt.inner().clone(),
    );
    maintenance
        .inner()
        .run_exclusive(move || {
            migration.resume((&soul, &diary), &backup_id, false, || prompt.refresh())
        })
        .await
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub async fn restore_soul_diary_migration(
    backup_id: String,
    migration: State<'_, SoulDiaryMigration>,
    soul: State<'_, Arc<SoulRegistry>>,
    diary: State<'_, Arc<DiaryRegistry>>,
    prompt: State<'_, Arc<PromptAssembler>>,
    maintenance: State<'_, Arc<MaintenanceService>>,
) -> Result<MigrationResult, String> {
    let (migration, soul, diary, prompt) = (
        migration.inner().clone(),
        soul.inner().clone(),
        diary.inner().clone(),
        prompt.inner().clone(),
    );
    maintenance
        .inner()
        .run_exclusive(move || {
            migration.resume((&soul, &diary), &backup_id, true, || prompt.refresh())
        })
        .await
        .map_err(|e| format!("{e:#}"))
}
