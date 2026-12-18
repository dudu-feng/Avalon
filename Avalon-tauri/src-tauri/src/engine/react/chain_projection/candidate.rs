//! 从完整落盘回合中提取可折叠的历史工具批次。

use std::collections::HashSet;
use std::ops::Range;

use serde_json::Value;

use crate::engine::ToolExecutionStatus;
use crate::scheduler::parse_schedule;
use crate::session::{recall_origin_matches, Message, MessageOrigin, SessionData};

use super::super::first_result::{intent, Intent};
use super::super::history_projection::candidate::{
    normalize_reference, references, same_turn, RECENT_BATCHES,
};

const MIN_WRITE_BYTES: usize = 4096;
const LIST_TASKS: &str = "list_scheduled_tasks";

pub(super) struct Candidate<'a> {
    pub(super) ranges: Vec<Range<usize>>,
    pub(super) record: String,
    pub(super) recall: Option<(&'a str, &'a str, &'a Value)>,
    pub(super) retained: Option<usize>,
    pub(super) key: (&'a str, &'a str),
}

pub(super) fn candidates<'a>(
    data: &'a SessionData,
    origin: &MessageOrigin,
    request: &str,
) -> Vec<Candidate<'a>> {
    if intent(request) == Intent::Preserve {
        return Vec::new();
    }
    let messages = &data.messages;
    // 近期保护按落盘顺序计数，混合批和未收尾回合也占用名额。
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

    let request = normalize_reference(request);
    let mut protected = HashSet::new();
    let mut seen = HashSet::new();
    for (index, message) in messages.iter().enumerate() {
        let Message::Tool {
            tool_call_id,
            name,
            arguments,
            origin: Some(saved),
            ..
        } = message
        else {
            continue;
        };
        let saved_run = saved.run_id.as_deref();
        if let Some(run) = saved_run {
            let key = (Some(run), tool_call_id.as_str());
            if !seen.insert(key) {
                protected.insert(key);
            }
        }
        if index >= recent_start
            && name == "read_tool_result"
            && recall_origin_matches(origin, saved)
        {
            if let Some(target) = argument_target(arguments, saved_run) {
                protected.insert(target);
            }
        }
    }
    let mut candidates = Vec::new();
    let mut turns = messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| matches!(message, Message::User { .. }).then_some(index))
        .chain(std::iter::once(messages.len()));
    let Some(mut start) = turns.next() else {
        return candidates;
    };
    for end in turns {
        if start >= recent_start {
            break;
        }
        if let Some(turn) = turn_candidates(
            &messages[start..end],
            start,
            recent_start,
            origin,
            &request,
            &protected,
        ) {
            candidates.extend(turn);
        }
        start = end;
    }
    candidates
}

fn argument_target<'a>(
    arguments: &'a Value,
    saved_run: Option<&'a str>,
) -> Option<(Option<&'a str>, &'a str)> {
    if arguments.get("mode")?.as_str()? != "arguments" {
        return None;
    }
    let call = arguments
        .get("tool_call_id")?
        .as_str()
        .filter(|id| !id.trim().is_empty())?;
    let run = match arguments.get("run_id") {
        None => None,
        Some(value) => match value.as_str().filter(|id| !id.trim().is_empty())? {
            "current" => Some(saved_run?),
            id => Some(id),
        },
    };
    Some((run, call))
}

struct Batch<'a> {
    start: usize,
    tool: Option<Tool<'a>>,
}

struct Tool<'a> {
    name: &'a str,
    id: &'a str,
    arguments: &'a Value,
    output: &'a str,
}

fn turn_candidates<'a>(
    messages: &'a [Message],
    start: usize,
    recent_start: usize,
    origin: &MessageOrigin,
    request: &str,
    protected: &HashSet<(Option<&str>, &str)>,
) -> Option<Vec<Candidate<'a>>> {
    let [Message::User {
        content,
        meta: Some(user),
        ..
    }, steps @ .., Message::Assistant {
        tool_calls: None,
        origin: Some(terminal),
        ..
    }] = messages
    else {
        return None;
    };
    let run = user.run_id.as_deref().filter(|id| !id.trim().is_empty())?;
    if !recall_origin_matches(user, origin)
        || user.is_stopped()
        || !same_turn(user, terminal)
        || terminal.extra.get("run_status").and_then(Value::as_str) != Some("completed")
        || intent(content) == Intent::Preserve
        || references(request, "", run)
        || user
            .task_id
            .as_deref()
            .is_some_and(|id| references(request, "", id))
    {
        return None;
    }

    // 整轮配对成功后才考虑候选，避免把晚到结果或重复调用 ID 当作独立批次。
    let mut ids = HashSet::new();
    let mut batches = Vec::new();
    let mut steps = steps.iter().enumerate();
    while let Some((index, assistant)) = steps.next() {
        let Message::Assistant {
            tool_calls: Some(calls),
            origin: Some(assistant_origin),
            ..
        } = assistant
        else {
            return None;
        };
        if calls.is_empty() || !same_turn(user, assistant_origin) {
            return None;
        }
        let mut tool = None;
        for call in calls {
            let (_, result) = steps.next()?;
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
            if calls.len() == 1 {
                tool = complete_tool(result);
            }
        }
        batches.push(Batch {
            start: start + index + 1,
            tool,
        });
    }

    let source = user.source.label();
    let can_remove = |tool: &Tool<'_>| {
        !references(request, "", tool.id)
            && !protected.contains(&(Some(run), tool.id))
            && !protected.contains(&(None, tool.id))
    };
    let mut candidates = Vec::new();
    for group in batches.chunk_by(|a, b| {
        matches!((&a.tool, &b.tool), (Some(a), Some(b))
            if a.name == LIST_TASKS && b.name == LIST_TASKS
                && a.arguments == b.arguments && a.output == b.output)
    }) {
        let first = &group[0];
        if first.start >= recent_start {
            break;
        }
        let Some(tool) = &first.tool else {
            continue;
        };
        if tool.name == "write_file" {
            if can_remove(tool) {
                if let Some(candidate) = write_candidate(first.start, tool, source, run, request) {
                    candidates.push(candidate);
                }
            }
        } else if tool.name == LIST_TASKS
            && group.len() > 1
            && snapshot_unreferenced(tool.output, request)
        {
            let (last, earlier) = group.split_last().unwrap();
            let mut removed = earlier.iter().filter(|batch| {
                batch.start < recent_start && can_remove(batch.tool.as_ref().unwrap())
            });
            let Some(first_removed) = removed.next() else {
                continue;
            };
            let first_id = first_removed.tool.as_ref().unwrap().id;
            let ranges: Vec<_> = std::iter::once(first_removed)
                .chain(removed)
                .map(|batch| batch.start..batch.start + 2)
                .collect();
            let retained_id = last.tool.as_ref().unwrap().id;
            let record = format!(
                "[历史证据] 来源 {source}，run_id={run:?}。折叠 list_scheduled_tasks 的 {} 份历史快照（每份 {} 字节），均与保留的最后一份逐字节相同。首个折叠快照 tool_call_id={first_id:?}，保留快照 tool_call_id={retained_id:?}。",
                ranges.len(), tool.output.len(),
            );
            candidates.push(Candidate {
                ranges,
                record,
                recall: None,
                retained: Some(last.start),
                key: (run, first_id),
            });
        }
    }
    Some(candidates)
}

fn complete_tool(message: &Message) -> Option<Tool<'_>> {
    let Message::Tool {
        tool_call_id,
        name,
        arguments,
        content,
        success: true,
        status: Some(ToolExecutionStatus::Success),
        artifact: None,
        model_projection: None,
        ..
    } = message
    else {
        return None;
    };
    if !matches!(name.as_str(), "write_file" | LIST_TASKS)
        || !arguments.is_object()
        || content.contains("[完整结果: artifact:")
        || content.contains("[已截断 ")
        || content.ends_with("…（结果过长，已截断）")
    {
        return None;
    }
    Some(Tool {
        name,
        id: tool_call_id,
        arguments,
        output: content,
    })
}

fn write_candidate<'a>(
    start: usize,
    tool: &Tool<'a>,
    source: &str,
    run: &'a str,
    request: &str,
) -> Option<Candidate<'a>> {
    let path = tool.arguments.get("file_path")?.as_str()?;
    let body = tool.arguments.get("content")?.as_str()?;
    let resolved = tool
        .output
        .strip_prefix("文件 ")?
        .strip_suffix(" 写入成功")?;
    if body.len() < MIN_WRITE_BYTES
        || !matching_write_path(path, resolved)
        || references(request, path, "")
        || references(request, resolved, "")
    {
        return None;
    }
    let id = tool.id;
    Some(Candidate {
        ranges: std::iter::once(start..start + 2).collect(),
        record: format!(
            "[历史证据] 来源 {source}，run_id={run:?}，tool_call_id={id:?}。write_file 当时返回文件 {resolved:?} 写入成功，写入正文 {} 字节。可按上述运行和调用 ID 用 read_tool_result 的 arguments 模式回读。",
            body.len(),
        ),
        recall: Some((run, id, tool.arguments)),
        retained: None,
        key: (run, id),
    })
}

fn matching_write_path(path: &str, resolved: &str) -> bool {
    if path.trim().is_empty() || path.chars().chain(resolved.chars()).any(char::is_control) {
        return false;
    }
    let absolute = |path: &str| {
        path.starts_with('/')
            || matches!(path.as_bytes(), [drive, b':', b'/', ..] if drive.is_ascii_alphabetic())
    };
    let mut path = path.replace('\\', "/");
    let mut resolved = resolved.replace('\\', "/");
    if resolved.starts_with("//") || !resolved.starts_with('/') {
        path.make_ascii_lowercase();
        resolved.make_ascii_lowercase();
    }
    let path = path.strip_prefix("//?/").unwrap_or(&path);
    let resolved = resolved.strip_prefix("//?/").unwrap_or(&resolved);
    if !absolute(resolved) {
        return false;
    }
    // 工具回执用沙箱解析后的路径，相对参数须匹配完整的路径组件后缀。
    fn components(path: &str) -> Vec<&str> {
        path.split('/')
            .filter(|part| !matches!(*part, "" | "."))
            .collect()
    }
    let parts = components(path);
    let resolved_parts = components(resolved);
    !parts.is_empty()
        && if absolute(path) {
            parts == resolved_parts
        } else {
            resolved_parts.ends_with(&parts)
        }
}

fn snapshot_unreferenced(output: &str, request: &str) -> bool {
    if output == "当前无定时任务" {
        return true;
    }
    let mut row = 0;
    let mut ids = HashSet::new();
    for line in output.split('\n') {
        if row > 0 && !line.starts_with('[') {
            continue; // 多行 prompt 的续行。
        }
        row += 1;
        let Some((index, fields)) = line.strip_prefix('[').and_then(|s| s.split_once("] id="))
        else {
            return false;
        };
        let Some((id, fields)) = fields.split_once(" source=") else {
            return false;
        };
        let Some((source, fields)) = fields.split_once(" schedule=") else {
            return false;
        };
        let Some((state, _prompt)) = fields.split_once(" prompt=") else {
            return false;
        };
        let Some((schedule, enabled)) = state.split_once(" enabled=") else {
            return false;
        };
        if index != row.to_string()
            || !id.starts_with("task_")
            || id.len() == "task_".len()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || !ids.insert(id)
            || references(request, "", id)
            || !matches!(source, "Agent" | "User")
            || !matches!(enabled, "true" | "false")
            || !valid_schedule(schedule)
        {
            return false;
        }
    }
    row > 0
}

fn valid_schedule(schedule: &str) -> bool {
    // 列表工具用 Debug 格式输出排期。复用定时模块的取值校验，再核对原格式。
    let parsed = if let Some(at) = schedule
        .strip_prefix("Once { at: \"")
        .and_then(|s| s.strip_suffix("\" }"))
    {
        parse_schedule("once", at)
    } else if let Some(time) = schedule
        .strip_prefix("Daily { time: \"")
        .and_then(|s| s.strip_suffix("\" }"))
    {
        parse_schedule("daily", time)
    } else if let Some((weekday, time)) = schedule
        .strip_prefix("Weekly { weekday: ")
        .and_then(|s| s.strip_suffix("\" }"))
        .and_then(|s| s.split_once(", time: \""))
    {
        parse_schedule("weekly", &format!("{weekday} {time}"))
    } else {
        return false;
    };
    parsed.is_ok_and(|parsed| format!("{parsed:?}") == schedule)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ToolCall;
    use crate::session::ArtifactRef;
    use serde_json::json;

    const EMPTY: &str = "当前无定时任务";
    const SNAPSHOT: &str = "[1] id=task_123 source=Agent schedule=Daily { time: \"09:00\" } enabled=true prompt=整理周报\n第二行";

    fn assistant(origin: &MessageOrigin, tool_calls: Option<Vec<ToolCall>>) -> Message {
        Message::Assistant {
            time: String::new(),
            content: "助手原话".into(),
            reasoning_content: None,
            tool_calls,
            token_usage: Default::default(),
            model: String::new(),
            origin: Some(origin.clone()),
        }
    }

    fn append_turn(data: &mut SessionData, run: &str, batches: &[(&str, Value, &str)]) {
        let mut saved = MessageOrigin::desktop_owner();
        saved.run_id = Some(run.into());
        data.messages.push(Message::User {
            time: String::new(),
            content: "继续处理".into(),
            meta: Some(saved.clone()),
        });
        for (index, (name, arguments, output)) in batches.iter().enumerate() {
            let id = format!("call_{index}");
            data.messages.push(assistant(
                &saved,
                Some(vec![ToolCall {
                    id: id.clone(),
                    name: (*name).into(),
                    arguments: arguments.clone(),
                }]),
            ));
            data.messages.push(Message::Tool {
                time: String::new(),
                tool_call_id: id,
                name: (*name).into(),
                arguments: arguments.clone(),
                content: (*output).into(),
                success: true,
                status: Some(ToolExecutionStatus::Success),
                artifact: None,
                model_projection: None,
                origin: Some(saved.clone()),
            });
        }
        saved.extra.insert("run_status".into(), json!("completed"));
        data.messages.push(assistant(&saved, None));
    }

    fn history(batches: &[(&str, Value, &str)]) -> (SessionData, MessageOrigin) {
        let mut data = SessionData::empty();
        append_turn(&mut data, "run_chain", batches);
        (data, MessageOrigin::desktop_owner())
    }

    fn poll(output: &str) -> (&str, Value, &str) {
        (LIST_TASKS, json!({}), output)
    }

    fn write(output: &str, body: String) -> (&str, Value, &str) {
        (
            "write_file",
            json!({"file_path": "./docs/report.txt", "content": body}),
            output,
        )
    }

    #[test]
    fn extracts_grounded_write_receipt_and_exact_recall_arguments() {
        let receipt = r"文件 C:\workspace\docs\report.txt 写入成功";
        let body = "正文".repeat(683);
        let write = write(receipt, body.clone());
        let (data, origin) = history(&[write.clone(), write.clone(), write.clone(), write.clone()]);
        let results = candidates(&data, &origin, "继续处理");
        assert_eq!(results.len(), 1);
        let candidate = &results[0];
        assert_eq!(candidate.ranges.as_slice(), std::slice::from_ref(&(1..3)));
        assert_eq!(candidate.key, ("run_chain", "call_0"));
        assert_eq!(candidate.recall, Some(("run_chain", "call_0", &write.1)));
        assert_eq!(candidate.retained, None);
        for text in [
            "[历史证据]",
            "桌面",
            "run_chain",
            "call_0",
            "写入成功",
            "4098 字节",
        ] {
            assert!(candidate.record.contains(text), "{text}");
        }
        assert!(!candidate.record.contains(&body));
        assert!(!candidate.record.contains("助手原话"));
        for request in [
            "回看原文",
            "检查 report.txt",
            "检查 C:/workspace/docs/REPORT.txt",
            "回看 run_chain",
            "回看 call_0",
        ] {
            assert!(candidates(&data, &origin, request).is_empty(), "{request}");
        }
    }

    #[test]
    fn repeated_polls_keep_the_last_snapshot_and_named_calls() {
        let polls = std::array::from_fn::<_, 6, _>(|_| poll(SNAPSHOT));
        let (data, origin) = history(&polls);
        let results = candidates(&data, &origin, "检查 call_1");
        assert_eq!(results.len(), 1);
        let candidate = &results[0];
        assert_eq!(candidate.ranges, [1..3, 5..7]);
        assert_eq!(candidate.retained, Some(11));
        assert_eq!(candidate.key, ("run_chain", "call_0"));
        assert_eq!(candidate.recall, None);
        assert!(candidate.record.contains("call_5"));
        assert!(candidate
            .record
            .contains(&format!("{} 字节", SNAPSHOT.len())));
        assert!(!candidate.record.contains("enabled"));
        assert!(candidates(&data, &origin, "检查 task_123").is_empty());
    }

    #[test]
    fn polls_require_consecutive_identical_complete_successes() {
        let changed = SNAPSHOT.replace("enabled=true", "enabled=false");
        let (data, origin) = history(&[
            poll(SNAPSHOT),
            poll(&changed),
            poll(SNAPSHOT),
            (
                "create_scheduled_task",
                json!({}),
                "已创建定时任务，id = task_789",
            ),
            poll(SNAPSHOT),
            poll(EMPTY),
            poll(EMPTY),
            poll(EMPTY),
        ]);
        assert!(candidates(&data, &origin, "继续处理").is_empty());
        for invalid in [
            "参数错误: 定时任务服务不可用",
            "[1] id=task_123 source=Agent schedule=Daily { time: \"09:00\" } enabled=true",
            "[1] id=task_123 source=Agent schedule=Daily { time: \"09:00\" } enabled=true prompt=截…（结果过长，已截断）",
        ] {
            let (data, origin) = history(&[poll(invalid), poll(invalid), poll(EMPTY), poll(EMPTY)]);
            assert!(candidates(&data, &origin, "继续处理").is_empty(), "{invalid}");
        }
        let (mut data, origin) = history(&[poll(EMPTY), poll(EMPTY), poll(EMPTY), poll(EMPTY)]);
        let Message::Tool { artifact, .. } = &mut data.messages[2] else {
            unreachable!()
        };
        *artifact = Some(ArtifactRef {
            id: "poll_artifact".into(),
            bytes: EMPTY.len(),
            chars: EMPTY.chars().count(),
        });
        assert!(candidates(&data, &origin, "继续处理").is_empty());
        let Message::Tool {
            artifact, status, ..
        } = &mut data.messages[2]
        else {
            unreachable!()
        };
        *artifact = None;
        *status = Some(ToolExecutionStatus::Failed);
        assert!(candidates(&data, &origin, "继续处理").is_empty());
    }

    #[test]
    fn rejects_unproven_or_mismatched_turns() {
        let (data, origin) = history(&[poll(EMPTY), poll(EMPTY), poll(EMPTY), poll(EMPTY)]);
        assert_eq!(candidates(&data, &origin, "继续处理").len(), 1);
        for status in [None, Some("stopped"), Some("failed")] {
            let mut incomplete = data.clone();
            let Some(Message::Assistant {
                origin: Some(terminal),
                ..
            }) = incomplete.messages.last_mut()
            else {
                unreachable!()
            };
            terminal.extra.remove("run_status");
            if let Some(status) = status {
                terminal.extra.insert("run_status".into(), json!(status));
            }
            assert!(candidates(&incomplete, &origin, "继续处理").is_empty());
        }
        let mut crossed = data.clone();
        crossed.messages.swap(2, 4);
        assert!(candidates(&crossed, &origin, "继续处理").is_empty());
        let mut duplicate = data.clone();
        let Message::Assistant {
            tool_calls: Some(calls),
            ..
        } = &mut duplicate.messages[3]
        else {
            unreachable!()
        };
        calls[0].id = "call_0".into();
        let Message::Tool { tool_call_id, .. } = &mut duplicate.messages[4] else {
            unreachable!()
        };
        *tool_call_id = "call_0".into();
        assert!(candidates(&duplicate, &origin, "继续处理").is_empty());
        let mut mismatched = data.clone();
        let Message::Tool {
            origin: Some(saved),
            ..
        } = &mut mismatched.messages[8]
        else {
            unreachable!()
        };
        saved.run_id = Some("another_run".into());
        assert!(candidates(&mismatched, &origin, "继续处理").is_empty());
        let mut explicit = data;
        let Message::User { content, .. } = &mut explicit.messages[0] else {
            unreachable!()
        };
        *content = "输出完整快照".into();
        assert!(candidates(&explicit, &origin, "继续处理").is_empty());
    }

    #[test]
    fn recent_argument_recalls_protect_targets_across_turns() {
        for (run_arg, expected) in [
            (Some("run_chain"), Some("run_next")),
            (Some("current"), Some("run_chain")),
            (None, None),
        ] {
            let write = write("文件 /workspace/docs/report.txt 写入成功", "a".repeat(4096));
            let (mut data, origin) = history(std::slice::from_ref(&write));
            let mut arguments = json!({"mode": "arguments", "tool_call_id": "call_0"});
            if let Some(run_arg) = run_arg {
                arguments["run_id"] = json!(run_arg);
            }
            append_turn(
                &mut data,
                "run_next",
                &[
                    write,
                    poll(EMPTY),
                    poll(EMPTY),
                    ("read_tool_result", arguments, "参数回读"),
                ],
            );
            let results = candidates(&data, &origin, "继续处理");
            // 两个空快照仍在近期保护内，因此这里只有写入候选。
            assert_eq!(
                results
                    .iter()
                    .map(|candidate| candidate.key.0)
                    .collect::<Vec<_>>(),
                expected.into_iter().collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn ambiguous_cross_turn_keys_are_ineligible() {
        let write = write("文件 /workspace/docs/report.txt 写入成功", "a".repeat(4096));
        let (mut data, origin) = history(std::slice::from_ref(&write));
        append_turn(
            &mut data,
            "run_chain",
            &[write, poll(EMPTY), poll(EMPTY), poll(EMPTY)],
        );
        assert!(candidates(&data, &origin, "继续处理").is_empty());
    }

    #[test]
    fn rejects_short_writes_and_unrecognized_receipts() {
        for write in [
            write("文件 /workspace/docs/report.txt 写入成功", "a".repeat(4095)),
            write("文件 /workspace/docs/other.txt 写入成功", "a".repeat(4096)),
            write("写入文件失败: 磁盘空间不足", "a".repeat(4096)),
            write(
                "文件 /workspace/docs/report.txt 写入成功\n附加正文",
                "a".repeat(4096),
            ),
        ] {
            let (data, origin) = history(&[write, poll(EMPTY), poll(EMPTY), poll(EMPTY)]);
            assert!(candidates(&data, &origin, "继续处理").is_empty());
        }
    }
}
