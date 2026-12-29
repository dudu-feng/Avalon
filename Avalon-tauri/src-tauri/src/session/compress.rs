// 压缩输入渲染
//
// 压缩模型看到的是「干净的对话转录」，不是 SessionData 的存储 JSON：
// - 保留来源、附件观察、工具调用与结果；
// - 丢弃 time / token_usage / model / success / arguments 等元数据；
// - 工具结果使用比正常上下文更宽的预览预算，提高摘要质量。

use crate::session::context::{desktop_delivery_summary, render_user_content};
use crate::session::Message;

/// 压缩转录里单个工具结果的字符上限（比正常上下文更宽）
const COMPRESS_TOOL_PREVIEW_CHARS: usize = 4_000;

/// 把消息渲染成压缩模型可读的对话转录。
///
/// 每条消息带 `#序号`、时间与渠道头；序号从 1 开始、按本段消息计数，
/// 只用于区分转录中的事件，不再写回摘要。工具调用与结果分属不同消息，
/// 各自占一个序号，但 assistant 正文与它的 tool_calls 共用同一个序号。
pub fn build_transcript(messages: &[Message]) -> String {
    let mut blocks: Vec<String> = Vec::new();

    for (idx, message) in messages.iter().enumerate() {
        let seq = idx + 1;
        match message {
            Message::User {
                time,
                content,
                meta,
            } => {
                // 复用统一来源渲染（含时间、渠道、场景、发送者、可信级别、附件），
                // 再把第一行前缀改写成紧凑的 `#seq · ...`。
                let body = render_user_content(content, meta.as_ref(), time);
                let (prefix, rest) = body.split_once("\n\n").unwrap_or((&body, ""));
                let origin = prefix
                    .trim()
                    .trim_start_matches('[')
                    .trim_end_matches(']');
                let mut block = if origin.is_empty() {
                    format!("[#{seq}]")
                } else {
                    format!("[#{seq} · {origin}]")
                };
                if !rest.trim().is_empty() {
                    block.push('\n');
                    block.push_str(rest);
                }
                blocks.push(block);
            }
            Message::Assistant {
                time,
                content,
                tool_calls,
                origin,
                ..
            } => {
                let content = content.trim();
                if !content.is_empty() {
                    blocks.push(format!("[#{seq} · assistant · {}]\n{content}", short_time(time)));
                }
                if let Some(summary) = desktop_delivery_summary(origin.as_ref(), "desktop_delivery")
                {
                    blocks.push(format!(
                        "[#{seq} · assistant · {}]\n{summary}",
                        short_time(time)
                    ));
                }
                if origin.as_ref().is_some_and(crate::session::MessageOrigin::is_stopped) {
                    blocks.push(format!("[#{seq} · assistant · {}]\n[本轮已停止]", short_time(time)));
                }
                if let Some(error) = origin
                    .as_ref()
                    .and_then(crate::session::MessageOrigin::run_error)
                {
                    blocks.push(format!(
                        "[#{seq} · assistant · {}]\n[本轮失败：{error}]",
                        short_time(time)
                    ));
                }
                if let Some(calls) = tool_calls {
                    for call in calls {
                        let args = serde_json::to_string(&call.arguments)
                            .unwrap_or_else(|_| "{}".to_string());
                        blocks.push(format!(
                            "[#{seq} · tool_call · {}]\n{}({args})",
                            short_time(time),
                            call.name
                        ));
                    }
                }
            }
            Message::Tool {
                tool_call_id,
                name,
                success,
                content,
                artifact,
                time,
                ..
            } => {
                let status = if *success { "成功" } else { "失败" };
                let preview = clip_chars(content, COMPRESS_TOOL_PREVIEW_CHARS);
                let mut block = format!(
                    "[#{seq} · tool result {tool_call_id} · {name} · {status} · {}]\n{preview}",
                    short_time(time)
                );
                if let Some(artifact) = artifact {
                    block.push_str(&format!(
                        "\n[完整结果: artifact:{}（{} 字符）]",
                        artifact.id, artifact.chars
                    ));
                }
                blocks.push(block);
            }
        }
    }

    blocks.join("\n\n")
}

/// `2026-11-01-10:00:00` → `2026-11-01 10:00`；无法识别时原样返回。
fn short_time(time: &str) -> String {
    match (time.get(..10), time.get(11..16)) {
        (Some(date), Some(clock))
            if time.as_bytes().get(10) == Some(&b'-')
                && time.as_bytes().get(13) == Some(&b':') =>
        {
            format!("{date} {clock}")
        }
        _ => time.to_string(),
    }
}

/// 压缩消息覆盖的时间范围（按 time 字段的日期部分）。
pub fn message_time_range(messages: &[Message]) -> Option<String> {
    let mut dates = messages.iter().filter_map(|m| {
        let time = message_time(m);
        let date = time.get(..10)?;
        if time.len() > 10 && !matches!(time.as_bytes()[10], b'-' | b'T' | b' ') {
            return None;
        }
        valid_date(date).then_some(date)
    });
    let first = dates.next()?;
    let (start, end) = dates.fold((first, first), |(a, b), d| (a.min(d), b.max(d)));
    Some(format_time_range(start, end))
}

fn message_time(message: &Message) -> &str {
    match message {
        Message::User { time, .. }
        | Message::Assistant { time, .. }
        | Message::Tool { time, .. } => time,
    }
}

fn valid_date(date: &str) -> bool {
    date.len() == 10
        && chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
            .is_ok_and(|d| d.to_string() == date)
}

pub(crate) fn parse_time_range(range: &str) -> Option<(&str, &str)> {
    let (start, end) = range.split_once('~').unwrap_or((range, range));
    let (start, end) = (start.trim(), end.trim());
    (valid_date(start) && valid_date(end) && start <= end).then_some((start, end))
}

pub(crate) fn format_time_range(start: &str, end: &str) -> String {
    if start == end {
        start.to_string()
    } else {
        format!("{start} ~ {end}")
    }
}

/// 按字符截断，附原长度提示
fn clip_chars(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let truncated: String = text.chars().take(max_chars).collect();
    format!("{truncated}…（已截断，原 {total} 字符）")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{TokenUsage, ToolCall};
    use crate::session::MessageOrigin;

    fn user(content: &str) -> Message {
        Message::User {
            time: "2026-11-01-10:00:00".to_string(),
            content: content.to_string(),
            meta: Some(MessageOrigin::from_value(serde_json::json!({
                "source": "feishu",
                "sender_id": "feishu:ou_1",
                "sender_name": "张三",
                "chat_type": "group",
                "trust": "external"
            }))),
        }
    }

    #[test]
    fn transcript_keeps_source_and_tool_chain() {
        let messages = vec![
            user("看看这个文件"),
            Message::Assistant {
                time: "2026-11-01-10:00:01".to_string(),
                content: String::new(),
                reasoning_content: Some("内部思考不应出现".to_string()),
                tool_calls: Some(vec![ToolCall {
                    id: "call_1".to_string(),
                    name: "read_file".to_string(),
                    arguments: serde_json::json!({"path": "a.txt"}),
                }]),
                token_usage: TokenUsage::default(),
                model: "test".to_string(),
                origin: None,
            },
            Message::Tool {
                time: "2026-11-01-10:00:02".to_string(),
                tool_call_id: "call_1".to_string(),
                name: "read_file".to_string(),
                arguments: serde_json::json!({"path": "a.txt"}),
                success: true,
                status: None,
                content: "文件内容".to_string(),
                artifact: Some(crate::session::ArtifactRef {
                    id: "call_1".to_string(),
                    chars: 12_000,
                    bytes: 36_000,
                }),
                model_projection: Some("模型投影".to_string()),
                origin: None,
            },
        ];

        let text = build_transcript(&messages);
        assert!(text.contains("[#1 · 2026-11-01 10:00"), "{text}");
        assert!(text.contains("飞书"));
        assert!(text.contains("ou_1"));
        assert!(text.contains("read_file({\"path\":\"a.txt\"})"));
        assert!(text.contains("[#3 · tool result call_1 · read_file · 成功"));
        assert!(text.contains("文件内容"));
        assert!(text.contains("[完整结果: artifact:call_1（12000 字符）]"));
        assert!(!text.contains("模型投影"));
        assert!(!text.contains("内部思考"));
        assert!(!text.contains("token_usage"));
    }

    #[test]
    fn long_tool_result_is_clipped() {
        let messages = vec![Message::Tool {
            time: "2026-11-01-10:00:00".to_string(),
            tool_call_id: "call_1".to_string(),
            name: "read_file".to_string(),
            arguments: serde_json::Value::Null,
            success: false,
            status: None,
            content: "字".repeat(COMPRESS_TOOL_PREVIEW_CHARS + 10),
            artifact: None,
            model_projection: None,
            origin: None,
        }];
        let text = build_transcript(&messages);
        assert!(text.contains("· 失败 ·"));
        assert!(text.contains("已截断"));
        assert!(text.chars().count() < COMPRESS_TOOL_PREVIEW_CHARS + 200);
    }

    #[test]
    fn time_range_spans_dates() {
        let messages = vec![
            Message::User {
                time: "2026-11-01-10:00:00".to_string(),
                content: "a".to_string(),
                meta: None,
            },
            Message::User {
                time: "2026-11-03-09:00:00".to_string(),
                content: "b".to_string(),
                meta: None,
            },
        ];
        assert_eq!(
            message_time_range(&messages).as_deref(),
            Some("2026-11-01 ~ 2026-11-03")
        );
    }

    fn user_at(time: &str, content: &str) -> Message {
        Message::User {
            time: time.to_string(),
            content: content.to_string(),
            meta: None,
        }
    }

    /// 单日会话只返回那一天，不加范围分隔符。
    #[test]
    fn time_range_single_date() {
        let messages = vec![
            user_at("2026-11-01-10:00:00", "a"),
            user_at("2026-11-01-23:59:59", "b"),
        ];
        assert_eq!(
            message_time_range(&messages).as_deref(),
            Some("2026-11-01")
        );
    }

    /// 旧数据 / 异常时间戳不能让压缩崩溃：取不到合法日期就跳过，
    /// 全部非法时返回 None。
    #[test]
    fn time_range_ignores_malformed_times() {
        let messages = vec![
            user_at("", "a"),
            user_at("2026", "b"),
            user_at("2026-11-02-10:00:00", "c"),
        ];
        assert_eq!(
            message_time_range(&messages).as_deref(),
            Some("2026-11-02")
        );

        assert!(message_time_range(&[user_at("", "x")]).is_none());
        assert!(message_time_range(&[]).is_none());
    }

    #[test]
    fn time_ranges_only_accept_real_calendar_dates() {
        for bad in ["2026-02-29", "2026-13-01", "2026-01-00", "2026-11-01invalid"] {
            assert_eq!(message_time_range(&[user_at(bad, "x")]), None);
            assert_eq!(parse_time_range(bad), None);
        }
        assert_eq!(parse_time_range("2024-02-29"), Some(("2024-02-29", "2024-02-29")));
        let messages = [
            user_at("2026-03-01-01:00:00", "later"),
            user_at("2026-02-28-23:59:59", "earlier"),
        ];
        assert_eq!(message_time_range(&messages).as_deref(), Some("2026-02-28 ~ 2026-03-01"));
    }

    /// assistant 正文为空时不产生空块，但工具调用必须保留：
    /// 压缩摘要需要知道「谁在什么时候调用了什么」。
    #[test]
    fn transcript_skips_blank_assistant_but_keeps_tool_calls() {
        let messages = vec![Message::Assistant {
            time: "2026-11-01-10:00:01".to_string(),
            content: "  \n ".to_string(),
            reasoning_content: None,
            tool_calls: Some(vec![ToolCall {
                id: "call_1".to_string(),
                name: "read_file".to_string(),
                arguments: serde_json::json!({"path": "a.txt"}),
            }]),
            token_usage: TokenUsage::default(),
            model: "test".to_string(),
            origin: None,
        }];

        let text = build_transcript(&messages);
        assert!(!text.contains("· assistant ·"), "空白正文不应成块");
        assert!(text.contains("[#1 · tool_call ·"));
        assert!(text.contains("read_file"));
    }

    /// 用户消息即使正文为空，来源前缀仍要保留 —— 压缩摘要需要知道
    /// 这一轮是谁在哪个渠道发的，不能因为没文字就整条丢掉。
    #[test]
    fn transcript_keeps_user_origin_when_content_is_blank() {
        let messages = vec![user("")];
        let text = build_transcript(&messages);
        assert!(text.contains("[#1 ·"));
        assert!(text.contains("飞书"));
        assert!(text.contains("2026-11-01 10:00"));
    }

    /// 截断边界：等于上限不动，超过才加提示。
    #[test]
    fn clip_chars_only_marks_when_over_limit() {
        assert_eq!(clip_chars(&"x".repeat(10), 10), "x".repeat(10));
        let clipped = clip_chars(&"x".repeat(11), 10);
        assert!(clipped.starts_with(&"x".repeat(10)));
        assert!(clipped.contains("已截断"));
    }
}
