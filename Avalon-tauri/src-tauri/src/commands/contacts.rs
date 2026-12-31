// IPC：按渠道管理通讯录。
//
// 主人绑定与解绑只在对应渠道设置中完成（见 channel.rs 命令）；
// 通讯录可编辑已有记录的名称与备注；删除仅限普通记录，主人与主人私聊须成对解绑。

use std::sync::Arc;

use tauri::State;

use crate::channel::contact::{ChannelView, Contact, ContactKind, ContactStore, OWNER_CHANNELS};
use crate::config::ConfigStore;

fn validate_channel(channel: &str) -> Result<String, String> {
    let channel = channel.trim();
    if OWNER_CHANNELS.contains(&channel) {
        Ok(channel.to_string())
    } else {
        Err("未知渠道，只支持 feishu / qq / wecom".to_string())
    }
}

/// 企业微信桌面管理界面只操作当前配置的机器人范围；其他渠道忽略机器人参数。
fn bot_scope(channel: &str, config: &ConfigStore) -> Option<String> {
    (channel == "wecom").then(|| config.get().wecom.bot_id)
}

/// 读取单个渠道的通讯录视图与待恢复状态（来自同一个已提交快照）。
#[tauri::command]
pub fn list_contacts(
    channel: String,
    config: State<'_, ConfigStore>,
    contacts: State<'_, Arc<ContactStore>>,
) -> Result<ChannelView, String> {
    let channel = validate_channel(&channel)?;
    let bot = bot_scope(&channel, &config);
    Ok(contacts.view(&channel, bot.as_deref()))
}

/// 仅重读用户已修复的主文件，不自动选用隔离件或建立替代空表。
#[tauri::command]
pub fn reload_contacts(
    channels: State<'_, Arc<crate::channel::ChannelManager>>,
) -> Result<(), String> {
    channels.reload_contacts().map_err(|e| format!("{e:#}"))
}

/// 按渠道、类型和原始 ID 更新已有记录的名称或备注（至少提供一个）。
/// 不能建档、改 ID、改类型或修改绑定。
#[tauri::command]
pub fn update_contact(
    channel: String,
    kind: String,
    id: String,
    name: Option<String>,
    remark: Option<String>,
    config: State<'_, ConfigStore>,
    contacts: State<'_, Arc<ContactStore>>,
) -> Result<Contact, String> {
    let channel = validate_channel(&channel)?;
    let kind = ContactKind::parse(&kind).map_err(|e| e.to_string())?;
    let bot = bot_scope(&channel, &config);
    contacts
        .update_contact(
            &channel,
            bot.as_deref(),
            kind,
            &id,
            name.as_deref(),
            remark.as_deref(),
        )
        .map_err(|e| format!("{e:#}"))
}

/// 删除单条普通记录。主人与主人私聊只能在渠道设置中成对解绑。
#[tauri::command]
pub fn delete_contact(
    channel: String,
    kind: String,
    id: String,
    config: State<'_, ConfigStore>,
    contacts: State<'_, Arc<ContactStore>>,
) -> Result<(), String> {
    let channel = validate_channel(&channel)?;
    let kind = ContactKind::parse(&kind).map_err(|e| e.to_string())?;
    let bot = bot_scope(&channel, &config);
    contacts
        .delete_contact(&channel, bot.as_deref(), kind, &id)
        .map_err(|e| format!("{e:#}"))
}
