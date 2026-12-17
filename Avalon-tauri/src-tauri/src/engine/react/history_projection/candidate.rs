//! 从落盘历史识别可以整体替换正文的旧读批次。

use std::collections::HashSet;

use crate::engine::ToolExecutionStatus;
use crate::session::artifact::is_safe_id;
use crate::session::{ArtifactRef, Message, MessageOrigin, MessageSource, SessionData, TrustLevel};

use super::super::first_result::{intent, Intent};

pub(in crate::engine::react) const RECENT_BATCHES: usize = 3;
const MAX_EXCERPT_BYTES: usize = 420;
const READ_TRUNCATION: &str = "\n...[文件过大，已截断前 5MB]";

pub(in crate::engine::react) struct Batch<'a> {
    pub(in crate::engine::react) entries: Vec<Entry<'a>>,
}

pub(in crate::engine::react) struct Entry<'a> {
    pub(in crate::engine::react) stored: usize,
    pub(in crate::engine::react) artifact: &'a ArtifactRef,
    pub(in crate::engine::react) content: &'a str,
    pub(in crate::engine::react) path: &'a str,
    pub(in crate::engine::react) call_id: &'a str,
    excerpt: &'a str,
}

pub(in crate::engine::react) fn batches<'a>(
    data: &'a SessionData,
    origin: &MessageOrigin,
    request: &str,
) -> Vec<Batch<'a>> {
    if intent(request) == Intent::Preserve {
        return Vec::new();
    }
    let messages = &data.messages;
    // 所有模型调用批次都计入近期保护，包括混合批、回读批和未收尾的批次。
    let Some((recent_start, _)) = messages
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, message)| {
            matches!(message, Message::Assistant { tool_calls: Some(calls), .. } if !calls.is_empty())
        })
        .nth(RECENT_BATCHES - 1)
    else {
        return Vec::new();
    };

    // 旧的 artifact ID 可能被覆盖。任何仍可见的重复引用都使该 ID 无法锚定独立原文。
    let mut seen = HashSet::new();
    let mut duplicates = HashSet::new();
    for message in messages {
        if let Message::Tool {
            artifact: Some(artifact),
            ..
        } = message
        {
            if !seen.insert(artifact.id.as_str()) {
                duplicates.insert(artifact.id.as_str());
            }
        }
    }

    let request = normalize_reference(request);
    let mut batches = Vec::new();
    let mut turn_start = None;
    for end in messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| matches!(message, Message::User { .. }).then_some(index))
        .chain(std::iter::once(messages.len()))
    {
        if let Some(start) = turn_start {
            if start >= recent_start {
                break;
            }
            if let Some(turn) = turn_batches(
                &messages[start..end],
                start,
                recent_start,
                origin,
                &request,
                &duplicates,
            ) {
                batches.extend(turn);
            }
        }
        turn_start = Some(end);
    }
    batches
}

fn turn_batches<'a>(
    messages: &'a [Message],
    start: usize,
    recent_start: usize,
    origin: &MessageOrigin,
    request: &str,
    duplicates: &HashSet<&str>,
) -> Option<Vec<Batch<'a>>> {
    let [Message::User {
        content,
        meta: Some(user),
        ..
    }, steps @ .., Message::Assistant {
        tool_calls: None,
        origin: Some(final_origin),
        ..
    }] = messages
    else {
        return None;
    };
    if !same_scope(user, origin)
        || user.is_stopped()
        || !same_turn(user, final_origin)
        || intent(content) == Intent::Preserve
    {
        return None;
    }

    let mut steps = steps.iter().enumerate();
    let mut batches = Vec::new();
    let mut ids = HashSet::new();
    while let Some((index, step)) = steps.next() {
        let Message::Assistant {
            tool_calls: Some(calls),
            origin: Some(assistant),
            ..
        } = step
        else {
            return None;
        };
        if calls.is_empty() || !same_turn(user, assistant) {
            return None;
        }
        let old = start + index + 1 < recent_start;
        let mut entries = Vec::new();
        for call in calls {
            let (index, result) = steps.next()?;
            let Message::Tool {
                tool_call_id,
                name,
                arguments,
                origin: Some(tool_origin),
                ..
            } = result
            else {
                return None;
            };
            if call.id.trim().is_empty()
                || !ids.insert(call.id.as_str())
                || call.id != *tool_call_id
                || call.name.trim().is_empty()
                || call.name != *name
                || call.arguments != *arguments
                || !same_turn(user, tool_origin)
            {
                return None;
            }
            if old {
                if let Some(entry) = read_entry(result, start + index + 1, request) {
                    if !duplicates.contains(entry.artifact.id.as_str()) {
                        entries.push(entry);
                    }
                }
            }
        }
        if entries.len() == calls.len() {
            batches.push(Batch { entries });
        }
    }
    Some(batches)
}

/// 两条路径共用同一证据要求；调用配对由各自的批次边界验证。
pub(in crate::engine::react) fn read_entry<'a>(
    message: &'a Message,
    stored: usize,
    request: &str,
) -> Option<Entry<'a>> {
    let Message::Tool {
        name,
        arguments,
        success: true,
        status: Some(ToolExecutionStatus::Success),
        content,
        artifact: Some(artifact),
        tool_call_id,
        ..
    } = message
    else {
        return None;
    };
    if name != "read_file" {
        return None;
    }
    let path = arguments.get("file_path")?.as_str()?;
    if path.trim().is_empty() || references(request, path, &artifact.id) {
        return None;
    }
    Some(Entry {
        stored,
        artifact,
        content,
        path,
        call_id: tool_call_id,
        excerpt: original_head(content, artifact)?,
    })
}

fn same_turn(user: &MessageOrigin, message: &MessageOrigin) -> bool {
    same_scope(user, message) && user.run_id == message.run_id && !message.is_stopped()
}

fn same_scope(left: &MessageOrigin, right: &MessageOrigin) -> bool {
    fn same_id(left: Option<&str>, right: Option<&str>) -> bool {
        left.is_some_and(|id| !id.trim().is_empty() && Some(id) == right)
    }

    if left.source != right.source || left.trust != right.trust || left.trust == TrustLevel::Unknown
    {
        return false;
    }
    match left.source {
        MessageSource::Desktop => left.trust == TrustLevel::Owner,
        MessageSource::Task => same_id(left.task_id.as_deref(), right.task_id.as_deref()),
        MessageSource::Feishu | MessageSource::Qq => {
            same_id(left.chat_id.as_deref(), right.chat_id.as_deref())
                && same_id(left.sender_id.as_deref(), right.sender_id.as_deref())
        }
    }
}

pub(in crate::engine::react) fn normalize_reference(text: &str) -> String {
    text.replace('\\', "/").to_ascii_lowercase()
}

fn references(request: &str, path: &str, artifact_id: &str) -> bool {
    let path = normalize_reference(path);
    let basename = path.rsplit('/').next().unwrap_or(&path);
    let artifact_id = artifact_id.to_ascii_lowercase();
    let references = [path.as_str(), basename, artifact_id.as_str()];
    references.iter().copied().any(|reference| {
        !reference.is_empty()
            && request.match_indices(reference).any(|(index, found)| {
                let joins_reference = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
                !request[..index].ends_with(joins_reference)
                    && !request[index + found.len()..].starts_with(joins_reference)
            })
    })
}

fn original_head<'a>(preview: &'a str, artifact: &ArtifactRef) -> Option<&'a str> {
    const OMITTED: &str = "\n\n... [已截断 ";
    const TAIL: &str = " 字]\n\n";
    const HEAD_CHARS: usize = 1_200;
    const TAIL_CHARS: usize = 300;
    const MAX_BYTES: usize = (HEAD_CHARS + TAIL_CHARS) * 4 + OMITTED.len() + TAIL.len() + 20;
    if !is_safe_id(&artifact.id) {
        return None;
    }
    let suffix = format!("\n\n[完整结果: artifact:{}]", artifact.id);
    let preview = preview.strip_suffix(&suffix)?;
    if preview.len() > MAX_BYTES || preview.ends_with(READ_TRUNCATION) {
        return None;
    }

    // 核对 session::artifact::build_preview 的头尾边界和精确省略字符数。
    // 文件原文也可能包含同样的分隔符，只接受唯一能解释预览的分割点。
    let mut heads = preview.match_indices(OMITTED).filter_map(|(index, _)| {
        let head = &preview[..index];
        let (omitted, tail) = preview[index + OMITTED.len()..].split_once(TAIL)?;
        let count = omitted.parse::<usize>().ok()?;
        if count == 0
            || omitted.starts_with('0')
            || !omitted.bytes().all(|b| b.is_ascii_digit())
            || !valid_edge(head, HEAD_CHARS, 30, head.ends_with('\n'))
            || !valid_edge(tail, TAIL_CHARS, 10, tail.starts_with('\n'))
            || artifact
                .chars
                .checked_sub(head.chars().count() + tail.chars().count())
                != Some(count)
        {
            return None;
        }
        let hidden_bytes = artifact.bytes.checked_sub(head.len() + tail.len())?;
        (count..=count.saturating_mul(4))
            .contains(&hidden_bytes)
            .then_some(head)
    });
    let head = heads.next()?;
    heads.next().is_none().then_some(head)
}

fn valid_edge(text: &str, max_chars: usize, max_lines: usize, newline_at_cut: bool) -> bool {
    if text.len() > max_chars * 4 {
        return false;
    }
    let chars = text.chars().count();
    let lines = text.bytes().filter(|&byte| byte == b'\n').count();
    chars <= max_chars
        && (lines < max_lines && chars == max_chars || lines == max_lines && newline_at_cut)
}

pub(in crate::engine::react) fn body(entry: &Entry<'_>, receipt: bool) -> String {
    let mut text = format!(
        "历史读取成功：{}\n[完整结果: artifact:{}]",
        entry.path, entry.artifact.id
    );
    if !receipt {
        let mut end = entry.excerpt.len().min(MAX_EXCERPT_BYTES);
        while !entry.excerpt.is_char_boundary(end) {
            end -= 1;
        }
        text.push_str("\n原样片段：\n");
        text.push_str(&entry.excerpt[..end]);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ToolCall;
    use crate::session::artifact::build_preview;
    use serde_json::json;

    fn assistant(origin: &MessageOrigin, tool_calls: Option<Vec<ToolCall>>) -> Message {
        Message::Assistant {
            time: String::new(),
            content: String::new(),
            reasoning_content: None,
            tool_calls,
            token_usage: Default::default(),
            model: String::new(),
            origin: Some(origin.clone()),
        }
    }

    fn preview(id: &str, full: &str) -> (String, ArtifactRef) {
        (
            build_preview(id, full).unwrap(),
            ArtifactRef {
                id: id.into(),
                chars: full.chars().count(),
                bytes: full.len(),
            },
        )
    }

    fn history(origin: &MessageOrigin) -> SessionData {
        let mut data = SessionData::empty();
        for i in 0..5 {
            let mut origin = origin.clone();
            origin.run_id = Some(format!("run_{i}"));
            let arguments = json!({"file_path": format!("C:\\project\\file_{i}.txt")});
            let (content, artifact) = preview(&format!("ref_{i}"), &"原文".repeat(1_000));
            data.messages.extend([
                Message::User {
                    time: String::new(),
                    content: "继续分析".into(),
                    meta: Some(origin.clone()),
                },
                assistant(
                    &origin,
                    Some(vec![ToolCall {
                        id: "reused_call".into(),
                        name: "read_file".into(),
                        arguments: arguments.clone(),
                    }]),
                ),
                Message::Tool {
                    time: String::new(),
                    tool_call_id: "reused_call".into(),
                    name: "read_file".into(),
                    arguments,
                    success: true,
                    status: Some(ToolExecutionStatus::Success),
                    content,
                    artifact: Some(artifact),
                    model_projection: None,
                    origin: Some(origin.clone()),
                },
                assistant(&origin, None),
            ]);
        }
        data
    }

    fn positions(data: &SessionData, origin: &MessageOrigin, request: &str) -> Vec<usize> {
        batches(data, origin, request)
            .iter()
            .flat_map(|batch| batch.entries.iter().map(|entry| entry.stored))
            .collect()
    }

    #[test]
    fn retains_recent_batches_and_explicit_references() {
        let origin = MessageOrigin::desktop_owner();
        let data = history(&origin);
        assert_eq!(positions(&data, &origin, "继续分析"), [2, 6]);
        for request in [
            "对照file_0.txt。",
            "对照 C:/PROJECT/FILE_0.TXT",
            "看 artifact:ref_0",
        ] {
            assert_eq!(positions(&data, &origin, request), [6]);
        }
        assert!(positions(&data, &origin, "给我原文").is_empty());

        let candidates = batches(&data, &origin, "继续分析");
        let entry = &candidates[0].entries[0];
        let receipt = body(entry, true);
        assert!(receipt.contains(entry.path) && receipt.contains("artifact:ref_0"));
        let excerpt = body(entry, false);
        let fragment = excerpt
            .strip_prefix(&format!("{receipt}\n原样片段：\n"))
            .unwrap();
        assert!(!fragment.is_empty() && fragment.len() <= MAX_EXCERPT_BYTES);
        assert!(entry.content.starts_with(fragment));
    }

    #[test]
    fn rejects_stopped_incomplete_or_ambiguous_history() {
        let origin = MessageOrigin::desktop_owner();
        let mut data = history(&origin);
        if let Message::Assistant {
            origin: Some(last), ..
        } = &mut data.messages[3]
        {
            last.extra.insert("run_status".into(), json!("stopped"));
        }
        assert_eq!(positions(&data, &origin, "继续分析"), [6]);
        if let Message::Tool { arguments, .. } = &mut data.messages[6] {
            *arguments = json!({"file_path": "other.txt"});
        }
        assert!(positions(&data, &origin, "继续分析").is_empty());

        let mut data = history(&origin);
        if let Message::Tool {
            artifact: Some(artifact),
            ..
        } = &mut data.messages[18]
        {
            artifact.id = "ref_0".into();
        }
        assert_eq!(positions(&data, &origin, "继续分析"), [6]);
        if let Message::User { content, .. } = &mut data.messages[4] {
            *content = "逐字引用这份文件".into();
        }
        assert!(positions(&data, &origin, "继续分析").is_empty());
    }

    #[test]
    fn p22_hard_budget_uses_l2_and_rebuilds_shifted_history() {
        use super::super::HistoryProjection;
        use crate::config::SessionMemoryConfig;
        use crate::session::context::{
            build_indexed_history_messages, estimate_messages_tokens, estimate_text_tokens,
            ContextBudget, MessageTokens,
        };
        use crate::session::tool_context::Watermarks;

        let origin = MessageOrigin::desktop_owner();
        let mut data = history(&origin);
        data.id = "session_1".into();
        let request = "继续分析";
        let render = |data: &SessionData| {
            let mut positions = Vec::new();
            let messages = build_indexed_history_messages(data, &|_| true, &mut positions, 0);
            let mut base = MessageTokens::default();
            for message in &messages {
                base.append(message, true);
            }
            (messages, positions, base)
        };
        let (mut messages, positions, mut base) = render(&data);
        let l1_only: usize = batches(&data, &origin, request)
            .iter()
            .flat_map(|batch| &batch.entries)
            .map(|entry| {
                estimate_text_tokens(entry.content) - estimate_text_tokens(&body(entry, false))
            })
            .sum();
        let input_budget = base.total - l1_only - 1;
        let budget = ContextBudget {
            context_window: input_budget,
            max_output_tokens: 0,
            safety_margin: 0,
            input_budget,
            trigger_tokens: input_budget,
            memory_tokens: 0,
        };
        let water = Watermarks::new(input_budget, &SessionMemoryConfig::default());
        let mut state = HistoryProjection::default();
        let pending = state.project(
            &data,
            &origin,
            request,
            &mut messages,
            &positions,
            &mut base,
            budget,
            &water,
            Some(0),
            |_| true,
        );
        assert!(base.total <= input_budget);
        assert_eq!(base.total, estimate_messages_tokens(&messages));
        let retained = messages[positions[6].unwrap()].clone();
        assert!(!retained["content"].as_str().unwrap().contains("原样片段"));
        pending.commit(&mut state);

        data.messages.drain(..4);
        let (mut rebuilt, positions, mut base) = render(&data);
        state.project(
            &data,
            &origin,
            request,
            &mut rebuilt,
            &positions,
            &mut base,
            budget,
            &water,
            None,
            |_| true,
        );
        assert_eq!(rebuilt[positions[2].unwrap()], retained);
        assert_eq!(base.total, estimate_messages_tokens(&rebuilt));
    }

    #[test]
    fn verifies_origin_and_preview_structure() {
        let mut origin = MessageOrigin::new(MessageSource::Feishu, TrustLevel::Owner);
        origin.chat_id = Some("chat".into());
        origin.sender_id = Some("sender".into());
        let data = history(&origin);
        assert_eq!(positions(&data, &origin, "继续分析"), [2, 6]);
        origin.sender_id = Some("another".into());
        assert!(positions(&data, &origin, "继续分析").is_empty());

        let full = "原始行\r\n".repeat(80);
        let (content, artifact) = preview("valid", &full);
        let head = original_head(&content, &artifact).unwrap();
        assert_eq!(head, "原始行\r\n".repeat(30));
        let invalid = content.replacen("已截断 ", "已截断 0", 1);
        assert!(original_head(&invalid, &artifact).is_none());
        let (content, artifact) = preview("valid", &format!("{full}{READ_TRUNCATION}"));
        assert!(original_head(&content, &artifact).is_none());
    }
}
