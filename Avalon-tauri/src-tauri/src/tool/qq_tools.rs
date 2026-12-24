//! QQ 统一发送：省略目标时给主人，显式目标区分私聊和群聊。

use super::{
    channel_send::{self, arg, Receipt},
    sandbox::Sandbox,
    ToolContext,
};
use crate::channel::contact::ContactStore;
use crate::channel::delivery::Outcome;
use crate::channel::qq::official::proto::{ChatType, Target as QqTarget};
use crate::channel::QqHandle;
use serde_json::Value;
use std::sync::Arc;

fn target(args: &Value, contacts: Option<&ContactStore>) -> Result<QqTarget, String> {
    let id = arg(args, &["chat_id", "open_id", "group_openid", "user_openid"]);
    let kind = arg(args, &["chat_type", "type"]);
    let kind = match kind.as_deref().map(str::to_ascii_lowercase).as_deref() {
        Some("group") => Some(ChatType::Group),
        Some("c2c" | "private" | "user" | "p2p") => Some(ChatType::C2c),
        Some(_) => return Err("参数错误: chat_type 只能是 group 或 c2c".into()),
        None => None,
    };
    let (kind, id) = match id {
        Some(id) => (
            kind.ok_or("参数错误: 指定 chat_id 时缺少 chat_type（group 或 c2c）")?,
            id,
        ),
        None => {
            if kind == Some(ChatType::Group) {
                return Err("参数错误: 群聊目标缺少 chat_id".into());
            }
            (
                ChatType::C2c,
                contacts
                    .and_then(|c| c.owner_open_id("qq"))
                    .ok_or("尚未记录 QQ 主人，请先私聊机器人或在设置 → 通讯录补填")?,
            )
        }
    };
    if id.len() > 256
        || id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err("参数错误: QQ 目标或通讯录主人 openid 格式不合法".into());
    }
    Ok(QqTarget::new(kind, id))
}

pub(super) async fn send_to(
    args: &Value,
    handle: &Arc<QqHandle>,
    contacts: Option<&ContactStore>,
    ctx: &ToolContext,
    sandbox: Sandbox,
) -> channel_send::SendResult {
    let message = channel_send::prepare(args, ctx, sandbox)
        .await
        .map_err(|e| format!("参数错误: {e}。本次未发送。"))?;
    super::check_current_owner(ctx, contacts)?;
    let target = target(args, contacts)?;
    let quote = arg(args, &["quote_message_id", "reply_to", "quote_id"]);
    if quote.as_deref().is_some_and(|id| {
        !id.starts_with("REFIDX_")
            || id.len() <= 7
            || id.len() > 512
            || id.chars().any(char::is_whitespace)
    }) {
        return Err("参数错误: quote_message_id 须为 REFIDX_ 开头的消息索引"
            .to_owned()
            .into());
    }
    for (file, bytes) in &message.attachments {
        if let Err(e) = crate::channel::qq::official::api::validate_attachment(file, bytes) {
            return Err(format!(
                "附件「{}」无法发送：{e}。本次正文和附件均未发送。",
                file.name
            )
            .into());
        }
    }
    if !handle.is_online() {
        return Err(format!(
            "发送失败: QQ 渠道未运行，本次未发送。请在设置中启动渠道。渠道状态：{}",
            handle.status()
        )
        .into());
    }
    let total = usize::from(message.text.is_some()) + message.attachments.len();
    super::check_current_owner(ctx, contacts)?;
    let mut claim = message.claim(
        ctx,
        "qq",
        target.chat_type.as_str(),
        &target.chat_id,
        quote.as_deref(),
    )?;
    let file_offset = usize::from(message.text.is_some());
    let mut receipt = Receipt::default();
    if let Some(text) = message.text {
        claim.start(0);
        let result = handle.send_to(&target, &text, quote.as_deref()).await;
        claim.record(0, channel_send::text_outcome(&result));
        if !receipt.record_text(result) {
            return receipt.finish("QQ", total);
        }
    }
    for (index, (file, bytes)) in message.attachments.into_iter().enumerate() {
        if let Err(error) = super::check_current_owner(ctx, contacts) {
            receipt.details.push(error);
            break;
        }
        let index = file_offset + index;
        claim.start(index);
        match handle
            .send_attachment(&target, &file, bytes, quote.as_deref())
            .await
        {
            Ok(outcome) => {
                claim.record(index, outcome);
                if !receipt.record(&file.name, outcome) {
                    break;
                }
            }
            Err(e) => {
                claim.record(index, Outcome::Failed);
                receipt.record(&file.name, Outcome::Failed);
                receipt.details.push(e.to_string());
                break;
            }
        }
    }
    receipt.finish("QQ", total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_owner_and_explicit_target_types() {
        let path = std::env::temp_dir().join(format!(
            "avalon-qq-send-{:032x}.json",
            rand::random::<u128>()
        ));
        let contacts = ContactStore::new(path.clone());
        contacts.record_owner("qq", "U_owner", "").unwrap();
        let owner = target(&json!({}), Some(&contacts)).unwrap();
        assert_eq!(owner.chat_type, ChatType::C2c);
        assert_eq!(owner.chat_id, "U_owner");
        assert!(target(&json!({"chat_id":"G1"}), None)
            .unwrap_err()
            .contains("chat_type"));
        assert!(target(&json!({"chat_type":"group"}), Some(&contacts))
            .unwrap_err()
            .contains("chat_id"));
        assert!(target(&json!({"chat_type":"guild","chat_id":"G1"}), None).is_err());
        assert_eq!(
            target(&json!({"chat_type":"private","chat_id":"U1"}), None)
                .unwrap()
                .chat_type,
            ChatType::C2c
        );
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn unsupported_attachment_prevents_text_send() {
        let run = Arc::new(crate::file::DesktopDeliveryRun::default());
        let id: Value = serde_json::from_str(
            &run.create_file(&json!({"name":"data.csv","content":"a,b"}))
                .unwrap(),
        )
        .unwrap();
        let ctx = ToolContext {
            desktop_delivery: Some(run),
            ..ToolContext::owner_desktop()
        };
        let out = send_to(&json!({"chat_type":"c2c","chat_id":"U1","text":"hi","attachments":[{"artifact_id":id["artifact_id"]}]}),
            &Arc::new(QqHandle::new()), None, &ctx, Sandbox::deny_all()).await;
        let out = out.unwrap_err().message;
        assert!(out.contains("均未发送"));
        assert!(!out.contains("渠道未运行"));
    }
}
