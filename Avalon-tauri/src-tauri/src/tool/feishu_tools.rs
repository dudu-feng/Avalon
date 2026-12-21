//! 飞书统一发送：默认给主人，也可指定会话或用户，支持正文和附件。

use super::{
    channel_send::{self, arg, Receipt},
    sandbox::Sandbox,
    ToolContext,
};
use crate::channel::contact::ContactStore;
use crate::channel::delivery::Outcome;
use crate::channel::{FeishuHandle, Target};
use serde_json::Value;
use std::sync::Arc;

fn target(args: &Value, contacts: Option<&ContactStore>) -> Result<Target, String> {
    let id = arg(args, &["chat_id", "open_id"])
        .or_else(|| contacts.and_then(|c| c.owner_open_id("feishu")))
        .ok_or("尚未记录飞书主人，请先私聊机器人或在设置 → 通讯录补填")?;
    let valid = |prefix: &str| {
        id.strip_prefix(prefix).is_some_and(|s| {
            !s.is_empty()
                && s.len() <= 252
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
    };
    if valid("oc_") {
        Ok(Target::Chat(id))
    } else if valid("ou_") {
        Ok(Target::User(id))
    } else {
        Err("飞书目标 ID 格式不正确：会话应以 oc_ 开头，用户或通讯录主人应以 ou_ 开头".into())
    }
}

pub async fn send_to(
    args: &Value,
    handle: &Arc<FeishuHandle>,
    contacts: Option<&ContactStore>,
    ctx: &ToolContext,
    sandbox: Sandbox,
) -> String {
    let message = match channel_send::prepare(args, ctx, sandbox).await {
        Ok(message) => message,
        Err(e) => return format!("参数错误: {e}。本次未发送。"),
    };
    let target = match target(args, contacts) {
        Ok(target) => target,
        Err(e) => return e,
    };
    let quote = arg(args, &["quote_message_id", "reply_to", "quote_id"]);
    if let Some(id) = quote.as_deref() {
        if !crate::channel::feishu::api::valid_message_id(id) {
            return "参数错误: quote_message_id 须为 om_ 开头的有效消息 ID".into();
        }
        if let Err(e) = handle.validate_reply_target(&target, id).await {
            return format!("发送失败: {e}。本次未发送。");
        }
    }
    if !handle.is_online() {
        return format!(
            "发送失败: 飞书渠道未运行，本次未发送。请在设置中启动渠道。渠道状态：{}",
            handle.status()
        );
    }
    let run_id = ctx
        .recall_origin
        .as_ref()
        .and_then(|origin| origin.run_id.as_deref())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("send-{:032x}", rand::random::<u128>()));
    let total = usize::from(message.text.is_some()) + message.attachments.len();
    let label = match &target {
        Target::Chat(id) => format!("飞书会话 {id}"),
        Target::User(id) => format!("飞书用户 {id}"),
    };
    let mut receipt = Receipt::default();
    if let Some(text) = message.text {
        let result = match quote.as_deref() {
            Some(id) => handle.send_reply(id, &text).await,
            None => handle.send(&target, &text).await,
        };
        match result {
            Ok(_) => {
                receipt.record("正文", Outcome::Sent);
            }
            Err(e) => {
                receipt.record("正文", Outcome::Unknown);
                receipt
                    .details
                    .push(format!("发送失败或未确认: {e}；请核对渠道，勿自动重发"));
                return receipt.finish(&label, total);
            }
        }
    }
    for (file, bytes) in message.attachments {
        match handle
            .send_attachment(&target, quote.as_deref(), &run_id, &file, bytes)
            .await
        {
            Ok(outcome) => {
                if !receipt.record(&file.name, outcome) {
                    break;
                }
            }
            Err(e) => {
                receipt.record(&file.name, Outcome::Failed);
                receipt.details.push(e.to_string());
                break;
            }
        }
    }
    receipt.finish(&label, total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolves_default_owner_and_explicit_user_or_chat() {
        let path =
            std::env::temp_dir().join(format!("avalon-send-{:032x}.json", rand::random::<u128>()));
        let contacts = ContactStore::new(path.clone());
        contacts.record_owner("feishu", "ou_owner", "").unwrap();
        assert!(
            matches!(target(&json!({}), Some(&contacts)), Ok(Target::User(id)) if id == "ou_owner")
        );
        assert!(matches!(
            target(&json!({"chat_id":"oc_room"}), None),
            Ok(Target::Chat(_))
        ));
        assert!(matches!(
            target(&json!({"chat_id":"ou_other"}), None),
            Ok(Target::User(_))
        ));
        assert!(target(&json!({"chat_id":"oc_/bad"}), None).is_err());
        assert!(target(&json!({}), None).unwrap_err().contains("通讯录"));
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn sends_text_and_both_attachment_sources_to_owner_without_app_handle() {
        use crate::channel::feishu::{api::FeishuApi, token::TokenProvider};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;
        let root =
            std::env::temp_dir().join(format!("avalon-send-mock-{:032x}", rand::random::<u128>()));
        std::fs::create_dir_all(&root).unwrap();
        let file_path = root.join("report.json");
        std::fs::write(&file_path, b"{\"result\":42}").unwrap();
        let contacts = ContactStore::new(root.join("contacts.json"));
        contacts.record_owner("feishu", "ou_owner", "").unwrap();
        let run = Arc::new(crate::file::DesktopDeliveryRun::default());
        let artifact: Value = serde_json::from_str(
            &run.create_file(&json!({"name":"data.csv","content":"a,b\n1,2"}))
                .unwrap(),
        )
        .unwrap();
        let ctx = ToolContext {
            desktop_delivery: Some(run),
            ..ToolContext::owner_desktop()
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let handle = Arc::new(FeishuHandle::new());
        handle.set(FeishuApi::new(
            http.clone(),
            &base,
            Arc::new(TokenProvider::new(http, &base, "app", "secret")),
        ));
        let service = async {
            for step in 0..6 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(socket);
                let mut request = String::new();
                reader.read_line(&mut request).await.unwrap();
                let mut size = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':') {
                        if key.eq_ignore_ascii_case("content-length") {
                            size = value.trim().parse().unwrap();
                        }
                    }
                }
                let mut body = vec![0; size];
                reader.read_exact(&mut body).await.unwrap();
                let response = match step {
                    0 => {
                        assert!(request.contains("tenant_access_token"));
                        json!({"code":0,"tenant_access_token":"token"})
                    }
                    2 | 4 => {
                        assert!(request.starts_with("POST /open-apis/im/v1/files "));
                        let body = String::from_utf8(body).unwrap();
                        assert!(body.contains(if step == 2 { "report.json" } else { "data.csv" }));
                        json!({"code":0,"data":{"file_key":"uploaded"}})
                    }
                    _ => {
                        assert!(request.starts_with(
                            "POST /open-apis/im/v1/messages?receive_id_type=open_id "
                        ));
                        let body: Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(body["receive_id"], "ou_owner");
                        assert_eq!(
                            body["msg_type"],
                            if step == 1 { "interactive" } else { "file" }
                        );
                        json!({"code":0,"data":{"message_id":format!("om_sent{step}")}})
                    }
                }
                .to_string();
                reader.into_inner().write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).as_bytes()).await.unwrap();
            }
        };
        let args = json!({"text":"报告", "attachments":[{"file_path":file_path.to_string_lossy()},{"artifact_id":artifact["artifact_id"]}]});
        let (out, _) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(
                send_to(
                    &args,
                    &handle,
                    Some(&contacts),
                    &ctx,
                    Sandbox::with(vec![root.clone()], vec![])
                ),
                service
            )
        })
        .await
        .unwrap();
        assert!(out.contains("已接收 3 项"), "{out}");
        assert!(out.contains("失败 0 项"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn validates_content_and_reports_offline_without_dialog() {
        let handle = Arc::new(FeishuHandle::new());
        let ctx = ToolContext::owner_desktop();
        let out = send_to(&json!({}), &handle, None, &ctx, Sandbox::deny_all()).await;
        assert!(out.contains("缺少 text"));
        let out = send_to(
            &json!({"chat_id":"ou_user","text":"hi"}),
            &handle,
            None,
            &ctx,
            Sandbox::deny_all(),
        )
        .await;
        assert!(out.contains("未运行"));
        assert!(!out.contains("确认窗口"));
    }
}
