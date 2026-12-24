//! 渠道发送共用的正文解析、附件预读和逐项投递回执。

use super::{sandbox::Sandbox, ToolContext};
use crate::channel::delivery::Outcome;
use crate::file::{read_workspace_attachment, DesktopAttachment};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

/// 仅随本轮 ToolContext 存活；clone 共用记录，不保留原始参数或附件路径。
#[derive(Default)]
pub(crate) struct SendState(Mutex<HashMap<Action, Outcome>>);

#[derive(Clone, Hash, PartialEq, Eq)]
struct Destination {
    channel: &'static str,
    kind: &'static str,
    id: String,
    quote: Option<String>,
}

#[derive(Clone, Hash, PartialEq, Eq)]
enum Payload {
    Text([u8; 32]),
    Attachment {
        digest: [u8; 32],
        name: String,
        mime: String,
        image: bool,
    },
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct Action {
    destination: Destination,
    payload: Payload,
}

/// 整批先独占预留，避免包含重复项的批次先发出合法正文或附件。
/// 未开始项和明确失败项释放；已开始但未收尾的项保守保留未知。
pub(super) struct SendClaim {
    state: Arc<SendState>,
    actions: Vec<Action>,
    started: Vec<bool>,
    outcomes: Vec<Option<Outcome>>,
}

impl Message {
    pub fn claim(
        &self,
        ctx: &ToolContext,
        channel: &'static str,
        kind: &'static str,
        id: &str,
        quote: Option<&str>,
    ) -> Result<SendClaim, SendError> {
        let destination = Destination {
            channel,
            kind,
            id: id.to_owned(),
            quote: quote.map(str::to_owned),
        };
        let payloads = self
            .text
            .iter()
            .map(|text| Payload::Text(Sha256::digest(text.as_bytes()).into()))
            .chain(
                self.attachments
                    .iter()
                    .map(|(file, bytes)| Payload::Attachment {
                        digest: Sha256::digest(bytes).into(),
                        name: file.name.clone(),
                        mime: file.mime.clone(),
                        image: file.kind == crate::file::DesktopAttachmentKind::Image,
                    }),
            );
        let actions: Vec<_> = payloads
            .map(|payload| Action {
                destination: destination.clone(),
                payload,
            })
            .collect();
        let state = ctx.channel_sends.clone();
        let mut records = state.0.lock().unwrap();
        if let Some(outcome) = actions.iter().find_map(|action| records.get(action)) {
            let status = if *outcome == Outcome::Sent {
                "平台已接收"
            } else {
                "回执未确认或正在提交"
            };
            return Err(SendError {
                message: format!("本批包含本轮{status}的相同发送项，已阻断整批发送。请先核对渠道；可单独发送明确未尝试的剩余项。"),
                delivery_failure: Some(super::DeliveryFailure::Blocked),
            });
        }
        for action in &actions {
            records.insert(action.clone(), Outcome::Pending);
        }
        drop(records);
        let count = actions.len();
        Ok(SendClaim {
            state,
            actions,
            started: vec![false; count],
            outcomes: vec![None; count],
        })
    }
}

impl SendClaim {
    pub fn start(&mut self, index: usize) {
        self.started[index] = true;
    }

    pub fn record(&mut self, index: usize, outcome: Outcome) {
        self.outcomes[index] = Some(outcome);
    }
}

impl Drop for SendClaim {
    fn drop(&mut self) {
        let mut records = self.state.0.lock().unwrap();
        for action in &self.actions {
            let retained = self
                .actions
                .iter()
                .enumerate()
                .filter(|(_, item)| *item == action)
                .filter_map(|(index, _)| match self.outcomes[index] {
                    Some(Outcome::Sent) => Some(Outcome::Sent),
                    Some(Outcome::Unknown | Outcome::Pending) => Some(Outcome::Unknown),
                    None if self.started[index] => Some(Outcome::Unknown),
                    _ => None,
                })
                .max_by_key(|outcome| usize::from(*outcome == Outcome::Unknown));
            if let Some(outcome) = retained {
                records.insert(action.clone(), outcome);
            } else {
                records.remove(action);
            }
        }
    }
}

pub(super) fn text_outcome(result: &anyhow::Result<String>) -> Outcome {
    match result {
        Ok(_) => Outcome::Sent,
        Err(error) if error.is::<crate::channel::delivery::Unconfirmed>() => Outcome::Unknown,
        Err(_) => Outcome::Failed,
    }
}

pub(super) fn arg(args: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        args.get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
}

pub(super) struct Message {
    pub text: Option<String>,
    pub attachments: Vec<(DesktopAttachment, Vec<u8>)>,
}

pub(super) async fn prepare(
    args: &Value,
    ctx: &ToolContext,
    sandbox: Sandbox,
) -> Result<Message, String> {
    if !args.is_object() {
        return Err("发送参数须为对象".into());
    }
    for key in [
        "text",
        "content",
        "message",
        "msg",
        "chat_id",
        "open_id",
        "chat_type",
        "type",
        "quote_message_id",
        "reply_to",
        "quote_id",
    ] {
        if args.get(key).is_some_and(|value| !value.is_string()) {
            return Err(format!("{key} 须为字符串"));
        }
    }
    let text = arg(args, &["text", "content", "message", "msg"]);
    let items = match args.get("attachments") {
        None => Vec::new(),
        Some(Value::Array(items)) if items.len() <= 4 => items.clone(),
        Some(Value::Array(_)) => return Err("每次最多发送 4 份附件".into()),
        Some(_) => return Err("attachments 须为数组".into()),
    };
    if text.is_none() && items.is_empty() {
        return Err("缺少 text 或 attachments，至少提供一项非空内容".into());
    }
    let delivery = ctx.desktop_delivery.clone();
    let attachments = tokio::task::spawn_blocking(move || {
        let mut files = Vec::with_capacity(items.len());
        for item in items {
            let path = arg(&item, &["file_path"]);
            let id = arg(&item, &["artifact_id"]);
            let file = match (path, id) {
                (Some(path), None) if item.get("artifact_id").is_none() => {
                    read_workspace_attachment(&sandbox.resolve(&path)?)
                        .map_err(|e| e.to_string())?
                }
                (None, Some(id)) if item.get("file_path").is_none() => delivery
                    .as_ref()
                    .ok_or("本轮没有已登记的文件引用")?
                    .attachment_bytes(&id)
                    .map_err(|e| e.to_string())?,
                _ => return Err("每份附件须只填写 file_path 或 artifact_id 中的一项".to_owned()),
            };
            files.push(file);
        }
        Ok::<_, String>(files)
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(Message { text, attachments })
}

#[derive(Debug)]
pub(super) struct SendError {
    pub message: String,
    pub delivery_failure: Option<super::DeliveryFailure>,
}

impl From<String> for SendError {
    fn from(message: String) -> Self {
        Self {
            message,
            delivery_failure: None,
        }
    }
}

pub(super) type SendResult = Result<String, SendError>;

#[derive(Default)]
pub(super) struct Receipt {
    sent: usize,
    failed: usize,
    unknown: usize,
    pub details: Vec<String>,
}

impl Receipt {
    pub fn record(&mut self, name: &str, outcome: Outcome) -> bool {
        let status = match outcome {
            Outcome::Sent => {
                self.sent += 1;
                "平台已接收"
            }
            Outcome::Failed => {
                self.failed += 1;
                "发送失败"
            }
            Outcome::Unknown | Outcome::Pending => {
                self.unknown += 1;
                "结果未确认，勿自动重发"
            }
        };
        self.details.push(format!("{name}：{status}"));
        outcome == Outcome::Sent
    }

    pub fn record_text(&mut self, result: anyhow::Result<String>) -> bool {
        let outcome = text_outcome(&result);
        let sent = self.record("正文", outcome);
        if let Err(error) = result {
            self.details.push(error.to_string());
        }
        sent
    }

    pub fn finish(self, target: &str, total: usize) -> SendResult {
        let mut message = format!(
            "{target}：平台已接收 {} 项，失败 {} 项，结果未确认 {} 项，未发送 {} 项。{}",
            self.sent,
            self.failed,
            self.unknown,
            total.saturating_sub(self.sent + self.failed + self.unknown),
            self.details.join("；")
        );
        if self.sent == total {
            return Ok(message);
        }
        let delivery_failure = if self.unknown > 0 {
            Some(super::DeliveryFailure::Unconfirmed)
        } else if self.sent > 0 {
            message.push_str("。已有部分送达，请勿整批重发。");
            Some(super::DeliveryFailure::Partial)
        } else {
            None
        };
        Err(SendError {
            message,
            delivery_failure,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn review7_d_claims_block_inflight_and_retain_only_started_or_received_items() {
        let ctx = ToolContext::owner_desktop();
        let message = Message {
            text: Some("report".into()),
            attachments: vec![(
                DesktopAttachment {
                    id: "random-reference".into(),
                    name: "report.txt".into(),
                    mime: "text/plain".into(),
                    size: 4,
                    kind: crate::file::DesktopAttachmentKind::File,
                    caption: None,
                },
                b"data".to_vec(),
            )],
        };
        let mut claim = message.claim(&ctx, "feishu", "user", "ou_A", None).unwrap();
        let error = message
            .claim(&ctx.clone(), "feishu", "user", "ou_A", None)
            .err()
            .unwrap();
        assert_eq!(
            error.delivery_failure,
            Some(super::super::DeliveryFailure::Blocked)
        );
        claim.start(0);
        // 模拟 future 在已有网络动作后退出：正文未知，附件从未开始。
        drop(claim);
        let text_only = Message {
            text: Some("report".into()),
            attachments: vec![],
        };
        assert!(text_only
            .claim(&ctx, "feishu", "user", "ou_A", None)
            .is_err());
        let remaining = Message {
            text: None,
            attachments: message.attachments,
        };
        let mut claim = remaining
            .claim(&ctx, "feishu", "user", "ou_A", None)
            .unwrap();
        claim.start(0);
        claim.record(0, Outcome::Failed);
        drop(claim);
        let mut claim = remaining
            .claim(&ctx, "feishu", "user", "ou_A", None)
            .unwrap();
        claim.start(0);
        claim.record(0, Outcome::Sent);
        drop(claim);
        assert!(remaining
            .claim(&ctx, "feishu", "user", "ou_A", None)
            .is_err());
        assert!(remaining
            .claim(
                &ToolContext::owner_desktop(),
                "feishu",
                "user",
                "ou_A",
                None
            )
            .is_ok());
    }

    #[test]
    fn review7_d_unstarted_claims_release_the_entire_batch() {
        let ctx = ToolContext::owner_desktop();
        let message = Message {
            text: Some("report".into()),
            attachments: vec![],
        };
        drop(message.claim(&ctx, "qq", "c2c", "U_A", None).unwrap());
        assert!(message.claim(&ctx, "qq", "c2c", "U_A", None).is_ok());
    }

    #[tokio::test]
    async fn invalid_later_attachment_rejects_entire_message() {
        let run = std::sync::Arc::new(crate::file::DesktopDeliveryRun::default());
        let id: Value = serde_json::from_str(
            &run.create_file(&json!({"name":"ok.txt","content":"hello"}))
                .unwrap(),
        )
        .unwrap();
        let ctx = ToolContext {
            desktop_delivery: Some(run),
            ..ToolContext::owner_desktop()
        };
        let args = json!({"text":"正文", "attachments":[{"artifact_id":id["artifact_id"]}, {"artifact_id":"other-run"}]});
        assert!(prepare(&args, &ctx, Sandbox::deny_all())
            .await
            .err()
            .unwrap()
            .contains("本轮"));
    }

    #[tokio::test]
    async fn rejects_ambiguous_sources_and_invalid_types() {
        let ctx = ToolContext::owner_desktop();
        for args in [
            json!({}),
            json!({"text":3}),
            json!({"text":"hi","attachments":{}}),
            json!({"attachments":[{"file_path":"a", "artifact_id":"b"}]}),
            json!({"text":"hi","chat_id":42}),
            json!({"attachments":[{}, {}, {}, {}, {}]}),
        ] {
            assert!(prepare(&args, &ctx, Sandbox::deny_all()).await.is_err());
        }
    }

    #[test]
    fn receipt_distinguishes_complete_partial_and_failed_batches() {
        let mut receipt = Receipt::default();
        receipt.record("正文", Outcome::Sent);
        assert!(receipt.finish("QQ", 1).is_ok());
        let mut receipt = Receipt::default();
        receipt.record("图片", Outcome::Failed);
        assert_eq!(receipt.finish("QQ", 1).unwrap_err().delivery_failure, None);
        let mut receipt = Receipt::default();
        receipt.record("正文", Outcome::Sent);
        receipt.record("图片", Outcome::Failed);
        let error = receipt.finish("QQ", 2).unwrap_err();
        assert_eq!(
            error.delivery_failure,
            Some(crate::tool::DeliveryFailure::Partial)
        );
        assert!(error.message.contains("勿整批重发"));
    }

    #[test]
    fn receipt_preserves_partial_success_and_unknown() {
        let mut receipt = Receipt::default();
        receipt.record("正文", Outcome::Sent);
        receipt.record("图片", Outcome::Unknown);
        let failure = receipt.finish("飞书", 3).unwrap_err();
        assert_eq!(
            failure.delivery_failure,
            Some(crate::tool::DeliveryFailure::Unconfirmed)
        );
        let out = failure.message;
        assert!(out.contains("已接收 1 项"));
        assert!(out.contains("未确认 1 项"));
        assert!(out.contains("未发送 1 项"));
    }
}
