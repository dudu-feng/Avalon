// IPC：渠道通讯录与主人管理。

use std::sync::Arc;

use tauri::State;

use crate::channel::contact::{Contact, ContactStore, ContactView, OwnerContact};

/// 通讯录列表与待恢复状态来自同一个已提交快照。
pub type ContactList = ContactView;

/// 列出通讯录（前端主人管理页用）。query 对 id / name / profile 模糊匹配。
/// owners 不受 query 影响，始终返回全部已记录的主人
#[tauri::command]
pub fn list_contacts(
    query: Option<String>,
    limit: Option<usize>,
    contacts: State<'_, Arc<ContactStore>>,
) -> Result<ContactList, String> {
    let limit = limit.unwrap_or(200).clamp(1, 1000);
    Ok(contacts.view(query.as_deref(), limit))
}

/// 仅重读用户已修复的主文件，不自动选用隔离件或建立替代空表。
#[tauri::command]
pub fn reload_contacts(channels: State<'_, Arc<crate::channel::ChannelManager>>) -> Result<(), String> {
    channels.reload_contacts().map_err(|e| format!("{e:#}"))
}

/// 手工更正某渠道主人（前端通讯录页）。id 必填，昵称可空；
/// 通常由渠道首次私聊自动记录，这里只用于纠正
#[tauri::command]
pub fn update_owner(
    channel: String,
    id: String,
    name: Option<String>,
    contacts: State<'_, Arc<ContactStore>>,
    config: State<'_, crate::config::ConfigStore>,
    channels: State<'_, Arc<crate::channel::ChannelManager>>,
) -> Result<OwnerContact, String> {
    if channel.trim() == "wecom" {
        return channels.wecom_update_owner(
            &config.get().wecom.bot_id,
            &id,
            name.as_deref().unwrap_or(""),
        );
    }
    contacts
        .set_owner(&channel, &id, name.as_deref().unwrap_or(""))
        .map_err(|e| format!("{e:#}"))
}

/// 更新通讯录条目。profile 是整体替换；name / profile 至少提供一个
#[tauri::command]
pub fn update_contact(
    id: String,
    name: Option<String>,
    profile: Option<String>,
    contacts: State<'_, Arc<ContactStore>>,
) -> Result<Contact, String> {
    contacts
        .update(&id, name.as_deref(), profile.as_deref())
        .map_err(|e| format!("{e:#}"))
}

/// 删除通讯录条目。只供前端主人管理，智能体工具没有删除权限
#[tauri::command]
pub fn delete_contact(id: String, contacts: State<'_, Arc<ContactStore>>) -> Result<(), String> {
    contacts.delete(&id).map_err(|e| format!("{e:#}"))
}
