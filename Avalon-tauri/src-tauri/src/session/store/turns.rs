//! 磁盘只存一份轮次来源和工具请求。引擎、历史 IPC 继续使用原有消息视图。
use std::collections::{HashMap, HashSet};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};

use crate::engine::ToolExecutionStatus;
use crate::llm::{ReportedUsage, ToolCall};
use crate::session::types::*;

mod convert;
#[cfg(test)]
mod tests;
pub(super) use convert::{check_chunk_fields, upgrade_raw, upgrade_session};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Turn {
    turn_id: String,
    source: MessageSource,
    /// 早期桌面记录只有会话归属，不能据此授予工具回读权限。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unverified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    bot_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<End>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sender_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_owner: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_id: Option<String>,
    messages: Vec<Entry>,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum End {
    Completed,
    Failed,
    Stopped,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase", deny_unknown_fields)]
enum Entry {
    User {
        time: String,
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        meta: Option<Input>,
    },
    Assistant {
        time: String,
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        #[serde(skip_serializing_if = "Option::is_none")]
        token_usage: Option<ReportedUsage>,
        #[serde(skip_serializing_if = "Option::is_none")]
        meta: Option<Output>,
    },
    Tool {
        time: String,
        content: String,
        tool_call_id: String,
        status: ToolExecutionStatus,
        #[serde(skip_serializing_if = "Option::is_none")]
        artifact: Option<ArtifactRef>,
        #[serde(skip_serializing_if = "Option::is_none")]
        model_projection: Option<String>,
    },
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(skip_serializing_if = "Option::is_none")]
    message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    msg_idx: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    attachments: Vec<Attachment>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Attachment {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    observation: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Output {
    delivery: Delivery,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Delivery {
    message_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel_delivery_at: Option<i64>,
    attachments: Vec<DeliveredFile>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeliveredFile {
    id: String,
    name: String,
    size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    caption: Option<String>,
}

impl Delivery {
    fn validate(&self, origin: &MessageOrigin) -> Result<()> {
        ensure!(
            !self.message_id.trim().is_empty() && !self.attachments.is_empty(),
            "交付记录为空"
        );
        ensure!(
            self.channel_delivery_at.is_none() || origin.source.channel_prefix().is_some(),
            "非渠道轮次携带渠道交付时间"
        );
        let mut ids = HashSet::new();
        ensure!(
            self.attachments
                .iter()
                .all(|a| !a.id.trim().is_empty() && !a.name.trim().is_empty() && ids.insert(&a.id)),
            "交付附件标识缺失或重复"
        );
        Ok(())
    }

    fn restore(self, origin: &mut MessageOrigin) -> Result<()> {
        use crate::file::{DesktopAttachment, DesktopAttachmentKind, DesktopDelivery};
        self.validate(origin)?;
        if let Some(at) = self.channel_delivery_at {
            origin.extra.insert("channel_delivery_at".into(), json!(at));
        }
        // 历史展示无须打开 sidecar，实际交付另行核验来源、归属、大小和类型。
        let attachments = self
            .attachments
            .into_iter()
            .map(|f| {
                let mime = mime_guess::from_path(&f.name)
                    .first_or_octet_stream()
                    .to_string();
                let kind = if mime.starts_with("image/") {
                    DesktopAttachmentKind::Image
                } else {
                    DesktopAttachmentKind::File
                };
                DesktopAttachment {
                    id: f.id,
                    name: f.name,
                    size: f.size,
                    caption: f.caption,
                    mime,
                    kind,
                }
            })
            .collect();
        origin.extra.insert(
            "desktop_delivery".into(),
            json!(DesktopDelivery {
                message_id: self.message_id,
                attachments
            }),
        );
        Ok(())
    }
}

impl Turn {
    fn origin(&self) -> Result<MessageOrigin> {
        let channel = self.source.channel_prefix().is_some();
        if self.source == MessageSource::Wecom {
            ensure!(self.bot_id.as_deref().zip(self.sender_id.as_deref()).is_some_and(|(bot, sender)| {
                crate::channel::contact::wecom_contact_id(bot, sender).is_some()
            }) && matches!(self.chat_type.as_deref(), Some("single" | "group"))
                && self.chat_id.as_ref().is_some_and(|id| !id.trim().is_empty()),
                "企微轮次缺少有效机器人、会话或发送者范围");
            ensure!(self.chat_type.as_deref() != Some("single") || self.chat_id == self.sender_id,
                "企微私聊会话与发送者不一致");
        } else {
            ensure!(self.bot_id.is_none(), "非企微轮次包含 bot_id");
        }
        ensure!(!self.turn_id.trim().is_empty(), "轮次 ID 为空");
        ensure!(
            channel
                || (self.chat_id.is_none()
                    && self.chat_type.is_none()
                    && self.sender_id.is_none()
                    && self.is_owner.is_none()),
            "非渠道轮次包含渠道身份"
        );
        ensure!(
            self.source == MessageSource::Task || self.task_id.is_none(),
            "非任务轮次包含 task_id"
        );
        ensure!(
            self.error.is_none() || self.status == Some(End::Failed),
            "非失败轮次包含错误"
        );
        ensure!(
            !self.unverified || self.source == MessageSource::Desktop,
            "仅桌面轮次允许标记来源未核实"
        );
        let trust = match (channel, self.is_owner) {
            (false, _) if self.unverified => TrustLevel::Unknown,
            (false, _) | (true, Some(true)) => TrustLevel::Owner,
            (true, Some(false)) => TrustLevel::External,
            (true, None) => TrustLevel::Unknown,
        };
        let mut origin = MessageOrigin::new(self.source, trust);
        origin.run_id = Some(self.turn_id.clone());
        origin.task_id = self.task_id.clone();
        origin.bot_id = self.bot_id.clone();
        origin.sender_id = self.sender_id.clone();
        origin.chat_id = self.chat_id.clone();
        origin.chat_type = self.chat_type.clone();
        if let Some(sender) = &self.sender_id {
            ensure!(
                origin.platform_sender() == Some(sender.as_str()),
                "平台身份前缀或来源不符"
            );
        }
        if channel && self.is_owner == Some(true) {
            ensure!(
                self.sender_id.is_some()
                    && self.chat_id.as_ref().is_some_and(|s| !s.trim().is_empty()),
                "渠道主人记录缺少身份或会话"
            );
        }
        Ok(origin)
    }

    fn expand(self, out: &mut Vec<Message>) -> Result<()> {
        let mut origin = self.origin()?;
        let mut pending = HashMap::new();
        let mut seen = HashSet::new();
        ensure!(
            matches!(self.messages.first(), Some(Entry::User { .. })),
            "轮次缺少用户输入"
        );
        for (i, entry) in self.messages.into_iter().enumerate() {
            out.push(match entry {
                Entry::User {
                    time,
                    content,
                    meta,
                } => {
                    ensure!(i == 0, "一个轮次内存在多条用户输入");
                    let mut user = origin.clone();
                    if let Some(input) = meta {
                        ensure!(
                            input.message_id.is_none() || self.source.channel_prefix().is_some(),
                            "非渠道输入包含平台消息 ID"
                        );
                        ensure!(
                            input.msg_idx.is_none() || self.source == MessageSource::Qq,
                            "非 QQ 输入包含 msg_idx"
                        );
                        origin.message_id = input.message_id;
                        user.message_id = origin.message_id.clone();
                        if let Some(idx) = input.msg_idx {
                            user.extra.insert("msg_idx".into(), json!(idx));
                        }
                        if !input.attachments.is_empty() {
                            for a in &input.attachments {
                                validate_path(&a.path)?;
                            }
                            user.extra
                                .insert("attachments".into(), json!(input.attachments));
                        }
                    }
                    Message::User {
                        time,
                        content,
                        meta: Some(user),
                    }
                }
                Entry::Assistant {
                    time,
                    content,
                    reasoning_content,
                    tool_calls,
                    token_usage,
                    meta,
                } => {
                    ensure!(pending.is_empty(), "工具结果缺失，不能跨批次配对");
                    for call in &tool_calls {
                        ensure!(
                            !call.id.trim().is_empty()
                                && !call.name.trim().is_empty()
                                && !call.arguments.is_null()
                                && seen.insert(call.id.clone()),
                            "工具调用参数、名称或 ID 无效"
                        );
                        pending
                            .insert(call.id.clone(), (call.name.clone(), call.arguments.clone()));
                    }
                    let mut saved = origin.clone();
                    if let Some(meta) = meta {
                        meta.delivery.restore(&mut saved)?;
                    }
                    Message::Assistant {
                        time,
                        content,
                        reasoning_content,
                        tool_calls: (!tool_calls.is_empty()).then_some(tool_calls),
                        token_usage: token_usage.map(Into::into).unwrap_or_default(),
                        model: self.model.clone().unwrap_or_default(),
                        origin: Some(saved),
                    }
                }
                Entry::Tool {
                    time,
                    content,
                    tool_call_id,
                    status,
                    artifact,
                    model_projection,
                } => {
                    let (name, arguments) = pending
                        .remove(&tool_call_id)
                        .context("孤立或重复工具结果")?;
                    Message::Tool {
                        time,
                        content,
                        tool_call_id,
                        name,
                        arguments,
                        success: status == ToolExecutionStatus::Success,
                        status: Some(status),
                        artifact,
                        model_projection,
                        origin: Some(origin.clone()),
                    }
                }
            });
        }
        ensure!(pending.is_empty(), "工具批次缺少结果");
        if let Some(status) = self.status {
            // 仅在旧界面投影时补出停止提示，不把占位响应写入磁盘。
            if !matches!(out.last(), Some(Message::Assistant { .. })) {
                ensure!(status != End::Completed, "已完成的轮次缺少最终回复");
                let time = match out.last() {
                    Some(Message::User { time, .. } | Message::Tool { time, .. }) => time.clone(),
                    _ => bail!("轮次无效"),
                };
                out.push(Message::Assistant {
                    time,
                    content: String::new(),
                    reasoning_content: None,
                    tool_calls: None,
                    token_usage: Default::default(),
                    model: String::new(),
                    origin: Some(origin),
                });
            }
            if let Some(Message::Assistant {
                origin: Some(saved),
                ..
            }) = out.last_mut()
            {
                saved.extra.insert("run_status".into(), json!(status));
                if let Some(error) = self.error {
                    saved.extra.insert(
                        "run_error".into(),
                        json!(MessageOrigin::public_run_error(&error)),
                    );
                }
            }
        }
        Ok(())
    }
}

fn validate_path(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty()
            && !path.contains([':', '\0'])
            && path
                .split(['/', '\\'])
                .all(|part| !matches!(part, "" | "." | "..")),
        "附件路径不是相对路径"
    );
    Ok(())
}

pub(super) fn project_legacy_turn(
    group: &[Message],
    id: &str,
    index: usize,
) -> Result<Vec<Message>> {
    let turns = convert::upgrade_messages(json!(group), &format!("{id}_merge_{index}"))?;
    expand(serde_json::from_value(turns)?)
}

fn expand(turns: Vec<Turn>) -> Result<Vec<Message>> {
    let mut ids = HashSet::new();
    let mut out = Vec::new();
    for turn in turns {
        ensure!(ids.insert(turn.turn_id.clone()), "轮次 ID 重复");
        turn.expand(&mut out)?;
    }
    Ok(out)
}

/// 新数组和旧数组不能混用。旧回读专用类型在原始 JSON 上核实来源，不经过默认身份补全。
pub(crate) fn deserialize_messages<'de, D, M>(d: D) -> Result<Vec<M>, D::Error>
where
    D: Deserializer<'de>,
    M: serde::de::DeserializeOwned + From<Message>,
{
    use serde::de::Error;
    let value = Value::deserialize(d)?;
    if value
        .get(0)
        .is_some_and(|e| e.get("turn_id").is_some() || e.get("messages").is_some())
    {
        let turns = serde_json::from_value(value).map_err(D::Error::custom)?;
        let messages = expand(turns).map_err(D::Error::custom)?;
        Ok(messages.into_iter().map(M::from).collect())
    } else {
        if value.as_array().is_some_and(|list| {
            list.iter()
                .any(|m| m.get("turn_id").is_some() || m.get("messages").is_some())
        }) {
            return Err(D::Error::custom("原始消息混合了新旧结构"));
        }
        serde_json::from_value(value).map_err(D::Error::custom)
    }
}

pub(super) fn decode_session(value: Value) -> Result<SessionData> {
    let (key, field) = match (value.get("turns"), value.get("messages")) {
        (Some(v), None) => ("turns", v),
        (None, Some(v)) => ("messages", v),
        _ => bail!("会话须且仅能包含 turns 或旧 messages 数组"),
    };
    let list = field.as_array().context("会话消息不是数组")?;
    ensure!(
        list.iter().all(|x| if key == "turns" {
            x.get("turn_id").is_some()
        } else {
            x.get("role").is_some() && x.get("turn_id").is_none() && x.get("messages").is_none()
        }),
        "会话数组与字段不匹配"
    );
    serde_json::from_value(value).map_err(Into::into)
}

pub(super) fn encode_session(data: &SessionData) -> Result<Value> {
    let turns = convert::pack(&data.messages, None)?;
    let compressed = data
        .compressed
        .iter()
        .map(|c| {
            if c.schema_version == 3 {
                c.to_v3_value()
            } else {
                Ok(serde_json::to_value(c)?)
            }
        })
        .collect::<Result<Vec<Value>>>()?;
    let stage = data
        .super_compressed
        .as_ref()
        .map(|s| {
            if s.schema_version == 3 {
                s.to_v3_value()
            } else {
                Ok(serde_json::to_value(s)?)
            }
        })
        .transpose()?;
    Ok(
        json!({"id":data.id,"title":data.title,"status":data.status,"compress_round":data.compress_round,"compressed":compressed,"super_compressed":stage,"turns":turns,"stats":data.stats}),
    )
}

pub(super) fn encode_raw(messages: &[Message]) -> Result<Vec<u8>> {
    ensure!(!messages.is_empty(), "拒绝写入空原始块");
    let bytes = serde_json::to_vec(&convert::pack(messages, None)?)?;
    ensure!(
        bytes.len() <= super::recall::MAX_RECORD_FILE,
        "原始块超出读取限额"
    );
    Ok(bytes)
}
