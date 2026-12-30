//! 企业微信主动发送。仅省略整组目标参数时使用当前机器人绑定的主人。
use super::{
    channel_send::{self, Receipt},
    sandbox::Sandbox,
    ToolContext,
};
use crate::channel::{
    common::lifecycle::Authorization,
    contact::ContactStore,
    wecom::{Target, WecomHandle},
};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::watch;

fn parse(args: &Value) -> Result<Target, String> {
    let fields = args.as_object().ok_or("企业微信发送参数须为对象")?;
    if fields.keys().any(|key| {
        !matches!(
            key.as_str(),
            "chat_id" | "chat_type" | "text" | "attachments"
        )
    }) {
        return Err(
            "企业微信主动发送仅接受 text、attachments、chat_id 和 chat_type，不支持引用。本次未发送。"
                .into(),
        );
    }
    let target = match (fields.get("chat_id"), fields.get("chat_type")) {
        (None, None) => Target::Owner,
        (Some(Value::String(id)), Some(Value::String(kind))) if !id.is_empty() => {
            // 规范通讯录键不能当作跨机器人可复用的地址，其他含冒号的原始 ID 原样传递。
            if id
                .strip_prefix("wecom:")
                .and_then(|s| s.split_once(':'))
                .is_some_and(|(len, _)| !len.is_empty() && len.bytes().all(|b| b.is_ascii_digit()))
            {
                return Err("请使用企业微信原始 userid 或 chatid，不要填写通讯录规范 ID".into());
            }
            match kind.as_str() {
                "single" => Target::Single(id.clone()),
                "group" => Target::Group(id.clone()),
                _ => return Err("企业微信 chat_type 只能是 single 或 group".into()),
            }
        }
        _ => return Err("请同时提供非空的 chat_id 和 chat_type，发给主人时两项都省略".into()),
    };
    Ok(target)
}

pub(super) async fn send_to(
    args: &Value,
    handle: &WecomHandle,
    contacts: Option<Arc<ContactStore>>,
    ctx: &ToolContext,
    sandbox: Sandbox,
    cancel: Option<watch::Receiver<bool>>,
) -> channel_send::SendResult {
    let target = parse(args)?;
    let caller = ctx.clone();
    let source = Authorization::capture_source();
    let push = handle
        .prepare(
            target,
            Arc::new(move || {
                source.check()?;
                anyhow::ensure!(
                    !cancel.as_ref().is_some_and(super::tool_execution_stopped),
                    "本次发送已取消"
                );
                super::check_current_owner(&caller, contacts.as_deref()).map_err(anyhow::Error::msg)
            }),
        )
        .map_err(|e| format!("{e}。本次未发送。"))?;
    let message = channel_send::prepare(args, ctx, sandbox)
        .await
        .map_err(|e| format!("参数错误: {e}。本次未发送。"))?;
    for (index, (file, bytes)) in message.attachments.iter().enumerate() {
        if message.attachments[..index]
            .iter()
            .any(|(previous, data)| previous.name == file.name && data == bytes)
        {
            return Err("本批包含相同附件，请移除重复项。本次未发送。"
                .to_string()
                .into());
        }
    }
    let mut claim = message.claim(ctx, "wecom", push.kind(), push.key(), None)?;
    let offset = usize::from(message.text.is_some());
    let total = offset + message.attachments.len();
    let mut receipt = Receipt::default();
    if let Some(text) = message.text {
        claim.start(0);
        let result = push.send(&text).await;
        claim.record(0, channel_send::text_outcome(&result));
        if !receipt.record_text(result) {
            return receipt.finish("企业微信", total);
        }
    }
    for (i, (file, bytes)) in message.attachments.into_iter().enumerate() {
        claim.start(offset + i);
        let result = push.send_attachment(&file, &bytes).await;
        let outcome = channel_send::text_outcome(&result);
        claim.record(offset + i, outcome);
        if !receipt.record(&file.name, outcome) {
            if let Err(error) = result {
                receipt.details.push(error.to_string());
            }
            break;
        }
    }
    receipt.finish("企业微信", total)
}
