//! 飞书统一发送：默认给主人，也可指定会话或用户，支持正文和附件。

use super::{
    channel_send::{self, arg, Receipt},
    sandbox::Sandbox,
    ToolContext,
};
use crate::channel::contact::{valid_feishu_id, ContactStore};
use crate::channel::delivery::Outcome;
use crate::channel::{FeishuHandle, Target};
use serde_json::Value;
use std::sync::Arc;

fn target(args: &Value, contacts: Option<&ContactStore>) -> Result<Target, String> {
    let Some(id) = arg(args, &["chat_id", "open_id"]) else {
        let owner = contacts
            .and_then(|c| c.owner_open_id("feishu"))
            .ok_or("尚未绑定飞书主人，请在飞书设置中生成配对码并私聊发送 /bind <配对码>；通讯录待维护或待恢复时请先处理")?;
        // 旧通讯录可能存有会话 ID，不能把默认主人推送变成群消息。
        if !valid_feishu_id(&owner, "ou_") {
            return Err("通讯录里的飞书主人必须是 ou_ 开头的用户，请解绑后重新配对".into());
        }
        return Ok(Target::User(owner));
    };
    if valid_feishu_id(&id, "oc_") {
        Ok(Target::Chat(id))
    } else if valid_feishu_id(&id, "ou_") {
        Ok(Target::User(id))
    } else {
        Err("飞书目标 ID 格式不正确：会话应以 oc_ 开头，用户或通讯录主人应以 ou_ 开头".into())
    }
}

pub(super) async fn send_to(
    args: &Value,
    handle: &Arc<FeishuHandle>,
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
    if let Some(id) = quote.as_deref() {
        if !crate::channel::feishu::api::valid_message_id(id) {
            return Err("参数错误: quote_message_id 须为 om_ 开头的有效消息 ID"
                .to_owned()
                .into());
        }
        if let Err(e) = handle.validate_reply_target(&target, id).await {
            return Err(format!("发送失败: {e}。本次未发送。").into());
        }
    }
    if !handle.is_online() {
        return Err(format!(
            "发送失败: 飞书渠道未运行，本次未发送。请在设置中启动渠道。渠道状态：{}",
            handle.status()
        )
        .into());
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
    super::check_current_owner(ctx, contacts)?;
    let (kind, id) = match &target {
        Target::Chat(id) => ("chat", id.as_str()),
        Target::User(id) => ("user", id.as_str()),
    };
    let mut claim = message.claim(ctx, "feishu", kind, id, quote.as_deref())?;
    let file_offset = usize::from(message.text.is_some());
    let mut receipt = Receipt::default();
    if let Some(text) = message.text {
        claim.start(0);
        let result = match quote.as_deref() {
            Some(id) => handle.send_reply(id, &text).await,
            None => handle.send(&target, &text).await,
        };
        claim.record(0, channel_send::text_outcome(&result));
        if !receipt.record_text(result) {
            return receipt.finish(&label, total);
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
            .send_attachment(&target, quote.as_deref(), &run_id, &file, bytes)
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
    receipt.finish(&label, total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolves_default_owner_and_explicit_user_or_chat() {
        let root =
            std::env::temp_dir().join(format!("avalon-send-{:032x}", rand::random::<u128>()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("contacts.json");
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
        assert!(contacts.set_owner("feishu", "oc_room", "").is_err());
        assert_eq!(
            contacts.owner_open_id("feishu").as_deref(),
            Some("ou_owner")
        );
        let legacy = r#"{"owners":{"feishu":{"id":"feishu:oc_room"}}}"#;
        std::fs::write(&path, legacy).unwrap();
        let contacts = ContactStore::new(path.clone());
        assert!(target(&json!({}), Some(&contacts)).is_err());
        assert!(matches!(
            target(&json!({"chat_id":"oc_room"}), Some(&contacts)),
            Ok(Target::Chat(_))
        ));
        // 旧结构保留原样，由数据维护转换，不隔离、不改写
        assert_eq!(std::fs::read_to_string(&path).unwrap(), legacy);
        assert!(contacts
            .view("feishu", None)
            .status
            .legacy_version
            .is_some());
        assert!(!std::fs::read_dir(&root).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".bad-")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn sends_text_and_both_attachment_sources_to_owner_without_app_handle() {
        send_report(false).await;
    }

    #[tokio::test]
    async fn rejection_after_confirmed_text_does_not_send_the_remaining_files() {
        send_report(true).await;
    }

    async fn send_report(reject_first_file: bool) {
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
            let steps = if reject_first_file { 4 } else { 6 };
            for step in 0..steps {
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
                        if reject_first_file && step == 3 {
                            json!({"code":230001})
                        } else {
                            json!({"code":0,"data":{"message_id":format!("om_sent{step}")}})
                        }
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
        if reject_first_file {
            let failure = out.unwrap_err();
            assert_eq!(
                failure.delivery_failure,
                Some(crate::tool::DeliveryFailure::Partial)
            );
            assert!(failure
                .message
                .contains("已接收 1 项，失败 1 项，结果未确认 0 项，未发送 1 项"));
        } else {
            let out = out.unwrap();
            assert!(out.contains("已接收 3 项"), "{out}");
            assert!(out.contains("失败 0 项"));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn validates_content_and_reports_offline_without_dialog() {
        let handle = Arc::new(FeishuHandle::new());
        let ctx = ToolContext::owner_desktop();
        let out = send_to(&json!({}), &handle, None, &ctx, Sandbox::deny_all()).await;
        let out = out.unwrap_err().message;
        assert!(out.contains("缺少 text"));
        let out = send_to(
            &json!({"chat_id":"ou_user","text":"hi"}),
            &handle,
            None,
            &ctx,
            Sandbox::deny_all(),
        )
        .await;
        let out = out.unwrap_err().message;
        assert!(out.contains("未运行"));
        assert!(!out.contains("确认窗口"));
    }
}
