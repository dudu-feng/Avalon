// 消息结构转换
//
// 把 llm 层结果（ChatResult）转成 session 层消息结构（Message），
// 供 session 持久化。engine 不定义类型，只做转换。

#![allow(dead_code)]

use serde_json::Value;

use crate::llm::ChatResult;
use crate::session::{ArtifactRef, Message, MessageOrigin};

/// 消息时间戳：%Y-%m-%d-%H:%M:%S（冒号，对齐 Python get_current_time）
/// 与 session_id 的 %Y-%m-%d-%H_%M_%S（下划线，文件名安全）格式不同，分别定义。
pub fn now_str() -> String {
    chrono::Local::now().format("%Y-%m-%d-%H:%M:%S").to_string()
}

/// 用户消息（本轮输入）。meta 承载来源与附件，桌面端也会写入默认 desktop origin
pub fn user_entry(content: &str, meta: Option<MessageOrigin>, time: &str) -> Message {
    Message::User {
        time: time.to_string(),
        content: content.to_string(),
        meta,
    }
}

/// 助手消息（一轮 chat_stream 的结果：reasoning + content + tool_calls + usage）
pub fn assistant_entry(result: &ChatResult, origin: &MessageOrigin) -> Message {
    Message::Assistant {
        time: now_str(),
        content: result.message.clone(),
        // 空思考（模型未输出 reasoning）→ None，保持 Option 语义
        reasoning_content: (!result.thought.is_empty()).then(|| result.thought.clone()),
        // 空 tool_calls → None（最终正文轮）
        tool_calls: (!result.tool_calls.is_empty()).then(|| result.tool_calls.clone()),
        token_usage: result.usage.clone(),
        model: result.model.clone(),
        origin: Some(origin.clone()),
    }
}

/// 失败说明独立于模型正文保存，供历史界面、下一轮上下文及压缩转录读取。
pub(super) fn mark_failed(message: &mut Message, error: &str) {
    if let Message::Assistant {
        origin: Some(origin),
        ..
    } = message
    {
        origin
            .extra
            .insert("run_status".into(), Value::String("failed".into()));
        origin
            .extra
            .insert("run_error".into(), Value::String(error.into()));
    }
}

/// 兼容历史视图的错误提示，轮次编码器会省略没有实际内容的占位响应。
pub(super) fn failure_marker(origin: &MessageOrigin, error: &str) -> Message {
    let mut message = Message::Assistant {
        time: now_str(),
        content: String::new(),
        reasoning_content: None,
        tool_calls: None,
        token_usage: Default::default(),
        model: String::new(),
        origin: Some(origin.clone()),
    };
    mark_failed(&mut message, error);
    message
}

/// 收尾时只保留能与真实工具结果配对的调用，避免下一次模型请求带上悬空调用。
pub(super) fn mark_stopped(
    messages: &mut Vec<Message>,
    partial: Option<ChatResult>,
    origin: &MessageOrigin,
) {
    if let Some(index) = messages
        .iter()
        .rposition(|message| matches!(message, Message::Assistant { .. }))
    {
        let (before, after) = messages.split_at_mut(index + 1);
        if let Message::Assistant { tool_calls, .. } = &mut before[index] {
            if let Some(calls) = tool_calls {
                calls.retain(|call| after.iter().any(|message| {
                    matches!(message, Message::Tool { tool_call_id, .. } if tool_call_id == &call.id)
                }));
                if calls.is_empty() {
                    *tool_calls = None;
                }
            }
        }
    }

    if partial.is_none() {
        if let Some(Message::Assistant {
            origin: Some(last_origin),
            tool_calls: None,
            ..
        }) = messages.last_mut()
        {
            last_origin
                .extra
                .insert("run_status".into(), Value::String("stopped".into()));
            return;
        }
    }
    let mut origin = origin.clone();
    origin
        .extra
        .insert("run_status".into(), Value::String("stopped".into()));
    let partial = partial.unwrap_or_else(|| ChatResult {
        message: String::new(),
        thought: String::new(),
        tool_calls: Vec::new(),
        usage: Default::default(),
        model: String::new(),
    });
    messages.push(assistant_entry(&partial, &origin));
}

/// 工具执行结果消息（对齐 OpenAI tool 消息，content 存预览/摘要，arguments 自包含）
pub fn tool_entry(
    tool_call_id: &str,
    name: &str,
    arguments: Value,
    success: bool,
    content: &str,
    artifact: Option<ArtifactRef>,
    origin: &MessageOrigin,
) -> Message {
    Message::Tool {
        time: now_str(),
        tool_call_id: tool_call_id.to_string(),
        name: name.to_string(),
        arguments,
        success,
        status: None,
        content: content.to_string(),
        artifact,
        model_projection: None,
        origin: Some(origin.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ToolCall;
    use crate::session::{context::build_history_messages, SessionData};
    use serde_json::json;

    #[test]
    fn stopped_history_keeps_the_question_completed_tool_and_partial_reply() {
        let origin = MessageOrigin::desktop_owner();
        let call = |id: &str| ToolCall {
            id: id.into(),
            name: "read_file".into(),
            arguments: json!({}),
        };
        let reply = ChatResult {
            thought: String::new(),
            message: "我先检查文件。".into(),
            tool_calls: vec![call("completed"), call("unstarted")],
            usage: Default::default(),
            model: "test".into(),
        };
        let mut data = SessionData::empty();
        data.messages = vec![
            user_entry("查看这个文件", Some(origin.clone()), "2026-12-08-10:00:00"),
            assistant_entry(&reply, &origin),
            tool_entry(
                "completed",
                "read_file",
                json!({}),
                true,
                "文件内容",
                None,
                &origin,
            ),
        ];
        let partial = ChatResult {
            message: "文件里的第一条是".into(),
            tool_calls: Vec::new(),
            ..reply
        };
        mark_stopped(&mut data.messages, Some(partial), &origin);

        let encoded = serde_json::to_string(&data).unwrap();
        let reloaded: SessionData = serde_json::from_str(&encoded).unwrap();
        let history = build_history_messages(&reloaded);
        assert_eq!(history.len(), 4);
        assert!(history[0]["content"]
            .as_str()
            .unwrap()
            .contains("查看这个文件"));
        assert_eq!(history[1]["tool_calls"].as_array().unwrap().len(), 1);
        assert_eq!(history[1]["tool_calls"][0]["id"], "completed");
        assert_eq!(history[2]["tool_call_id"], "completed");
        assert_eq!(history[2]["content"], "文件内容");
        assert_eq!(
            history[3]["content"],
            "文件里的第一条是\n\n[本轮已停止，以上是部分回复]"
        );
    }
}
