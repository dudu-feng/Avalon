//! 渠道发送共用的正文解析、附件预读和逐项投递回执。

use super::{sandbox::Sandbox, ToolContext};
use crate::channel::delivery::Outcome;
use crate::file::{read_workspace_attachment, DesktopAttachment};
use serde_json::Value;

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
        match result {
            Ok(_) => self.record("正文", Outcome::Sent),
            Err(error) => {
                let outcome = if error.is::<crate::channel::delivery::Unconfirmed>() {
                    Outcome::Unknown
                } else {
                    Outcome::Failed
                };
                self.record("正文", outcome);
                self.details.push(error.to_string());
                false
            }
        }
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
