// 日记桌面 IPC；耗时文件操作在阻塞线程执行。

use crate::diary::{
    DiaryDetail, DiaryEntry, DiaryMutation, DiaryPage, DiaryRegistry, DiarySearchPage,
};
use crate::soul::{EntryCategory, SoulEntry, SoulRegistry};
use std::sync::Arc;
use tauri::State;

async fn run<T: Send + 'static>(
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| "日记操作失败: 后台任务异常".to_string())?
        .map_err(|e| format!("日记操作失败: {e}"))
}

#[tauri::command]
pub async fn list_diary_entries(
    registry: State<'_, Arc<DiaryRegistry>>,
    page: Option<usize>,
    page_size: Option<usize>,
    from: Option<String>,
    to: Option<String>,
) -> Result<DiaryPage, String> {
    let registry = registry.inner().clone();
    run(move || {
        registry.list(
            page.unwrap_or(1),
            page_size.unwrap_or(10),
            from.as_deref(),
            to.as_deref(),
        )
    })
    .await
}

#[tauri::command]
pub async fn search_diary_entries(
    registry: State<'_, Arc<DiaryRegistry>>,
    query: String,
    page: Option<usize>,
    page_size: Option<usize>,
    from: Option<String>,
    to: Option<String>,
) -> Result<DiarySearchPage, String> {
    let registry = registry.inner().clone();
    run(move || {
        registry.search(
            &query,
            page.unwrap_or(1),
            page_size.unwrap_or(10),
            from.as_deref(),
            to.as_deref(),
        )
    })
    .await
}

#[tauri::command]
pub async fn get_diary_entry(
    registry: State<'_, Arc<DiaryRegistry>>,
    id: String,
    offset: Option<usize>,
    limit: Option<usize>,
    revision: Option<u64>,
) -> Result<DiaryDetail, String> {
    let registry = registry.inner().clone();
    run(move || registry.get(&id, offset.unwrap_or(0), limit.unwrap_or(2000), revision)).await
}

#[tauri::command]
pub async fn get_diary_entry_for_edit(
    registry: State<'_, Arc<DiaryRegistry>>,
    id: String,
    revision: u64,
) -> Result<DiaryDetail, String> {
    let registry = registry.inner().clone();
    run(move || registry.get_full(&id, revision)).await
}

#[tauri::command]
pub async fn copy_diary_entry_to_soul(
    registry: State<'_, Arc<DiaryRegistry>>,
    soul: State<'_, Arc<SoulRegistry>>,
    id: String,
    revision: u64,
    category: EntryCategory,
) -> Result<SoulEntry, String> {
    let registry = registry.inner().clone();
    let soul = soul.inner().clone();
    run(move || copy_to_soul(&registry, &soul, &id, revision, category)).await
}

fn copy_to_soul(
    diary: &DiaryRegistry,
    soul: &SoulRegistry,
    id: &str,
    revision: u64,
    category: EntryCategory,
) -> anyhow::Result<SoulEntry> {
    let detail = diary.get_full(id, revision)?;
    // 新副本从未参与注入，不刷新提示词。原日记和其版本不变。
    Ok(soul
        .create_disabled_copy(category, &detail.entry.title, &detail.content)?
        .value)
}

#[tauri::command]
pub async fn create_diary_entry(
    registry: State<'_, Arc<DiaryRegistry>>,
    title: String,
    content: String,
) -> Result<DiaryEntry, String> {
    let registry = registry.inner().clone();
    run(move || registry.create(&title, &content)).await
}

#[tauri::command]
pub async fn append_diary_entry(
    registry: State<'_, Arc<DiaryRegistry>>,
    id: String,
    revision: u64,
    text: String,
) -> Result<DiaryMutation, String> {
    let registry = registry.inner().clone();
    run(move || registry.append(&id, revision, &text)).await
}

#[tauri::command]
pub async fn update_diary_entry(
    registry: State<'_, Arc<DiaryRegistry>>,
    id: String,
    revision: u64,
    title: Option<String>,
    content: Option<String>,
) -> Result<DiaryMutation, String> {
    let registry = registry.inner().clone();
    run(move || registry.update(&id, revision, title.as_deref(), content.as_deref())).await
}

#[tauri::command]
pub async fn delete_diary_entry(
    registry: State<'_, Arc<DiaryRegistry>>,
    id: String,
    revision: u64,
) -> Result<DiaryEntry, String> {
    let registry = registry.inner().clone();
    run(move || registry.delete(&id, revision)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::PromptAssembler;

    #[test]
    fn 长日记完整复制为停用锁定的核心且不改原文() {
        let root =
            std::env::temp_dir().join(format!("avalon-diary-copy-{:032x}", rand::random::<u128>()));
        std::fs::create_dir(&root).unwrap();
        let diary = DiaryRegistry::new(root.join("diary"));
        let soul = Arc::new(SoulRegistry::new(root.join("prompt")));
        diary.init().unwrap();
        soul.init().unwrap();
        let prompt = PromptAssembler::new(soul.clone());
        let before = prompt.assemble_stable_prompt().unwrap();
        let content = format!("  标题\r\n{}\r\n\r\n", "正文🌟".repeat(3_000));
        let original = diary.create("旧记录", &content).unwrap();
        let first = diary.get(&original.id, 0, 2_000, None).unwrap();
        assert_eq!(first.next_offset, Some(2_000));
        assert_eq!(
            diary
                .get_full(&original.id, original.revision)
                .unwrap()
                .content,
            content
        );
        assert!(copy_to_soul(
            &diary,
            &soul,
            &original.id,
            original.revision + 1,
            EntryCategory::Profile
        )
        .is_err());
        let copied = copy_to_soul(
            &diary,
            &soul,
            &original.id,
            original.revision,
            EntryCategory::Profile,
        )
        .unwrap();
        assert!(!copied.enabled && !copied.agent_editable);
        assert_eq!(copied.category, EntryCategory::Profile);
        assert_eq!(copied.kind, crate::soul::EntryKind::User);
        assert_eq!(soul.get(&copied.id).unwrap().content, content);
        let summary = soul
            .list_visible_summaries()
            .unwrap()
            .into_iter()
            .find(|item| item.entry.id == copied.id)
            .unwrap();
        assert_eq!(summary.char_count, Some(content.chars().count()));
        let original_after = diary.get_full(&original.id, original.revision).unwrap();
        assert_eq!(original_after.entry, original);
        assert_eq!(original_after.content, content);
        prompt.refresh();
        assert_eq!(prompt.assemble_stable_prompt().unwrap(), before);
        std::fs::remove_dir_all(root).unwrap();
    }
}
