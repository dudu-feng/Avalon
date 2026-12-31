//! 同一条流式消息：合并快照、单一终态、按字节分片和超时续发。
use super::{proto::MAX_CONTENT, ws::Reply};
use crate::{
    engine::{EngineEvent, ToolExecutionStatus},
    session::MessageOrigin,
};
use anyhow::{bail, Result};
use std::{collections::VecDeque, time::Duration};
use tokio::{sync::watch, time::Instant};

const MAX_ROUNDS: usize = 8;
const MAX_TOOLS: usize = 8;
const PROCESS_BYTES: usize = 4096;

#[derive(Clone)]
struct Tool {
    id: String,
    label: &'static str,
    status: Option<ToolExecutionStatus>,
}

impl Tool {
    fn state(&self, active: bool) -> &'static str {
        match self.status {
            Some(ToolExecutionStatus::Success) => "已完成",
            Some(ToolExecutionStatus::Failed) => "失败",
            Some(ToolExecutionStatus::Blocked) => "已阻止",
            Some(ToolExecutionStatus::Cancelled) => "已取消",
            Some(ToolExecutionStatus::Uncertain) => "结果未确认",
            None if active => "执行中",
            None => "结果未确认",
        }
    }
}

#[derive(Clone, Default)]
struct Round {
    thought: String,
    truncated: bool,
    tools: VecDeque<Tool>,
    omitted_tools: usize,
}

impl Round {
    fn append(&mut self, delta: &str) {
        self.thought.push_str(delta);
        if self.thought.len() > PROCESS_BYTES {
            let start = self
                .thought
                .ceil_char_boundary(self.thought.len() - PROCESS_BYTES);
            self.thought.drain(..start);
            self.truncated = true;
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Render {
    text: String,
    rounds: VecDeque<Round>,
    round_number: usize,
    done: bool,
    pub(super) delivery: Option<crate::file::DesktopDelivery>,
}
impl Render {
    fn start_round(&mut self) {
        if self.rounds.len() == MAX_ROUNDS {
            self.rounds.pop_front();
        }
        self.rounds.push_back(Round::default());
        self.round_number += 1;
    }

    fn current(&mut self) -> &mut Round {
        if self.rounds.is_empty() {
            self.start_round();
        }
        self.rounds.back_mut().unwrap()
    }

    pub fn apply(&mut self, event: &EngineEvent) {
        if self.done {
            return;
        }
        match event {
            EngineEvent::MessageDelta { delta } => self.text.push_str(delta),
            EngineEvent::RoundStart => self.start_round(),
            EngineEvent::ThoughtDelta { delta } => self.current().append(delta),
            EngineEvent::ToolCall { id, tool_name, .. } => {
                let round = self.current();
                if round.tools.len() == MAX_TOOLS {
                    round.tools.pop_front();
                    round.omitted_tools += 1;
                }
                round.tools.push_back(Tool {
                    id: id.clone(),
                    label: tool_label(tool_name),
                    status: None,
                });
            }
            EngineEvent::ToolResult { id, status, .. } => {
                // 并行完成顺序不固定。只更新原位置，不展示结果正文、参数或内部 ID。
                if let Some(tool) = self
                    .rounds
                    .iter_mut()
                    .rev()
                    .flat_map(|r| &mut r.tools)
                    .find(|t| t.id == *id)
                {
                    tool.status = Some(*status);
                }
            }
            EngineEvent::Done {
                result, delivery, ..
            } => {
                self.delivery = delivery
                    .as_ref()
                    .map(|d| d.metadata.clone())
                    .filter(|d| !d.attachments.is_empty());
                self.text = if self.delivery.is_some() && result.message.trim().is_empty() {
                    "正在发送附件。".into()
                } else {
                    result.message.clone()
                };
                // 终态思考是跨轮拼接值，不带分界。多轮保留已分段的增量，避免重复或错位。
                if self.round_number <= 1 && !result.thought.is_empty() {
                    let round = self.current();
                    round.thought.clear();
                    round.truncated = false;
                    round.append(&result.thought);
                }
                self.done = true;
            }
            EngineEvent::Stopped => self.fail("本轮已停止。"),
            EngineEvent::Error { message, .. } => {
                self.fail(MessageOrigin::public_run_error(message))
            }
            _ => {}
        }
    }

    fn thought_block(&self, enabled: bool) -> String {
        if !enabled {
            return String::new();
        }
        const OMITTED: &str = "（仅展示最近的处理记录）\n";
        const EMPTY: &str = "<think></think>\n\n";
        const MIN_FRAGMENT: usize = 64;
        let mut budget = PROCESS_BYTES - EMPTY.len() - OMITTED.len();
        let mut rows = Vec::new();
        let mut omitted = self.round_number > self.rounds.len();
        // 先为轮次、工具状态和每轮最短思考片段留位置，避免长思考挤掉调用记录。
        for (offset, round) in self.rounds.iter().rev().enumerate() {
            let active = offset == 0 && !self.done;
            let mut tools = String::new();
            if round.omitted_tools > 0 {
                tools.push_str(&format!("\n…已省略 {} 次调用", round.omitted_tools));
            }
            for tool in &round.tools {
                tools.push_str(&format!("\n· {}  {}", tool.label, tool.state(active)));
            }
            let thought = round.thought.trim();
            if thought.is_empty() && tools.is_empty() {
                if !active {
                    continue;
                }
                tools.push_str("\n正在分析与整理结果……");
            }
            let title = format!("第 {} 轮", self.round_number - offset);
            let reserve = title.len()
                + tools.len()
                + "\n\n".len()
                + if thought.is_empty() {
                    0
                } else {
                    "\n…".len() + MIN_FRAGMENT
                };
            let Some(left) = budget.checked_sub(reserve) else {
                omitted = true;
                break;
            };
            budget = left;
            rows.push((title, tools, thought, round.truncated));
        }
        if rows.is_empty() {
            return if self.done {
                String::new()
            } else {
                "<think>正在处理中……</think>\n\n".into()
            };
        }
        // 先满足短片段，再把余量均分给长片段。按转义后的长度计，避免短轮次浪费额度。
        let mut lengths: Vec<_> = rows
            .iter()
            .filter(|(_, _, text, _)| !text.is_empty())
            .map(|(_, _, text, _)| text.len() + 3 * text.matches(['<', '>']).count())
            .collect();
        lengths.sort_unstable();
        budget += MIN_FRAGMENT * lengths.len();
        let mut limit = PROCESS_BYTES;
        for (i, &len) in lengths.iter().enumerate() {
            limit = budget / (lengths.len() - i);
            if len >= limit {
                break;
            }
            budget -= len;
        }
        let mut blocks = Vec::new();
        for (mut title, tools, thought, truncated) in rows.into_iter().rev() {
            if !thought.is_empty() {
                let (tail, cut) = visible_tail(thought, limit);
                title.push('\n');
                if truncated || cut {
                    title.push('…');
                    omitted = true;
                }
                title.push_str(&tail);
            }
            title.push_str(&tools);
            blocks.push(title);
        }
        let marker = if omitted { OMITTED } else { "" };
        format!("<think>{marker}{}</think>\n\n", blocks.join("\n\n"))
    }
    pub fn fail(&mut self, message: &str) {
        if !self.done {
            self.text.push_str("\n\n");
            self.text.push_str(message);
            self.done = true;
        }
    }
}
fn tool_label(name: &str) -> &'static str {
    match name {
        "search_session_memory" => "检索会话记忆",
        "read_memory_chunk" => "读取记忆块",
        "list_session_history" => "列出历史会话",
        "read_session_history" => "读取历史会话",
        "read_tool_result" => "读取工具结果",
        "get_owner_contact" => "查询主人信息",
        "query_contacts" | "list_users" => "查询通讯录",
        "get_user" => "查询联系人",
        "record_user" => "登记联系人",
        "update_contact" | "update_user" => "更新联系人",
        "read_file" => "读取文件",
        "write_file" => "写入文件",
        "delete_file" => "删除文件",
        "get_directory_contents" => "查看目录",
        "run_shell_command" => "执行命令",
        "web_search" => "搜索公开资料",
        "read_web_page" => "读取网页",
        "view_image" => "查看图片",
        "ocr_image" => "识别图片文字",
        "list_skills" => "查询技能",
        "use_skill" => "使用技能",
        "create_skill" => "创建技能",
        "update_skill" => "更新技能",
        "delete_skill" => "删除技能",
        "install_skill" => "安装技能",
        "list_soul_entries" | "get_soul_entry" => "查看灵魂条目",
        "edit_soul_entry" | "append_soul_entry" => "更新灵魂条目",
        "list_diary_entries" | "search_diary_entries" | "get_diary_entry" => "查询日记",
        "create_diary_entry" | "append_diary_entry" | "update_diary_entry" => "记录日记",
        "delete_diary_entry" => "删除日记",
        "list_scheduled_tasks" => "查询定时任务",
        "create_scheduled_task" => "创建定时任务",
        "update_scheduled_task" => "更新定时任务",
        "delete_scheduled_task" => "删除定时任务",
        "feishu_send_to" | "feishu_notify_owner" => "发送飞书消息",
        "qq_send_to" | "qq_notify_owner" => "发送 QQ 消息",
        "import_reply_file" | "import_reply_image" => "准备附件",
        "attach_file" => "登记附件",
        "create_reply_file" => "生成文件",
        "wecom_send_to" => "发送企业微信消息",
        _ => "执行工具",
    }
}

/// 转义外来 HTML，只有渲染器可以生成过程标签。同时返回已消费的原文字节。
fn visible_prefix(text: &str, limit: usize) -> (String, usize) {
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let value = match c {
            '<' => "&lt;".into(),
            '>' => "&gt;".into(),
            _ => c.to_string(),
        };
        if out.len() + value.len() > limit {
            break;
        }
        out.push_str(&value);
        used += c.len_utf8();
    }
    (out, used)
}
/// 从末尾取完整字符并转义；不会截断 UTF-8、HTML 实体或生成外来 think 标签。
fn visible_tail(text: &str, limit: usize) -> (String, bool) {
    let mut remaining = limit;
    let mut start = text.len();
    for (index, ch) in text.char_indices().rev() {
        let len = if matches!(ch, '<' | '>') {
            4
        } else {
            ch.len_utf8()
        };
        let Some(left) = remaining.checked_sub(len) else {
            break;
        };
        remaining = left;
        start = index;
    }
    (
        text[start..].replace('<', "&lt;").replace('>', "&gt;"),
        start != 0,
    )
}

fn split_markdown(text: &str, mut fence: bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let opening = if fence { "```\n" } else { "" };
        let (mut part, mut used) = visible_prefix(rest, MAX_CONTENT - 64 - opening.len());
        if used < rest.len() {
            if let Some(newline) = rest[..used].rfind('\n').filter(|n| *n > used / 2) {
                used = newline + 1;
                part = visible_prefix(&rest[..used], MAX_CONTENT).0;
            }
        }
        let count = part
            .lines()
            .filter(|l| l.trim_start().starts_with("```"))
            .count();
        fence ^= count % 2 == 1;
        out.push(format!(
            "{opening}{part}{}",
            if fence { "\n```" } else { "" }
        ));
        rest = &rest[used..];
    }
    out
}

pub(super) async fn pump(
    reply: Reply,
    id: String,
    mut state: watch::Receiver<Render>,
) -> Result<()> {
    let mut interval = tokio::time::interval(Duration::from_millis(2200));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval.tick().await;
    let mut first: Option<Instant> = None;
    let mut last = String::new();
    let mut closed = false;
    let mut prefix = String::new();
    let mut continuation_fence = false;
    loop {
        // 终态立即唤醒，普通增量只在节流 tick 刷新，避免逐 token 网络请求。
        tokio::select! {
            changed=state.changed()=>{
                if !state.borrow().done {
                    if changed.is_err() { return Ok(()); }
                    continue;
                }
            },
            _=interval.tick()=>{},
        }
        let snapshot = state.borrow_and_update().clone();
        if closed {
            if !snapshot.done {
                continue;
            }
            if !snapshot.text.starts_with(&prefix) {
                bail!("企业微信已发送正文与最终正文不一致，已暂停续发");
            }
            let remaining = &snapshot.text[prefix.len()..];
            if remaining.trim().is_empty() {
                return Ok(());
            }
            for part in split_markdown(remaining, continuation_fence) {
                reply.markdown(&part).await?;
            }
            return Ok(());
        }
        let deadline = first.is_some_and(|t| t.elapsed() >= Duration::from_secs(570));
        let thought = snapshot.thought_block(reply.show_thinking());
        let (body, used) = visible_prefix(&snapshot.text, MAX_CONTENT - 1024 - thought.len());
        let too_long = used < snapshot.text.len();
        let finish = snapshot.done || deadline || too_long;
        let open_fence = body
            .lines()
            .filter(|l| l.trim_start().starts_with("```"))
            .count()
            % 2
            == 1;
        let shown = if finish && open_fence {
            format!("{body}\n```")
        } else {
            body.clone()
        };
        let content = if snapshot.done {
            if body.trim().is_empty() {
                format!("{thought}（本次没有产出正文）")
            } else {
                format!("{thought}{shown}")
            }
        } else if deadline || too_long {
            format!(
                "{thought}{shown}\n\n{}",
                if deadline {
                    "任务仍在处理，后续结果将继续发送。"
                } else {
                    "内容较长，后续结果将分段发送。"
                }
            )
        } else if body.is_empty() && thought.is_empty() {
            "已收到，正在处理中……".into()
        } else {
            format!("{thought}{body}")
        };
        if content == last && !finish {
            continue;
        }
        if first.is_none() {
            first = Some(Instant::now());
        }
        match reply
            .stream_before(
                &id,
                &content,
                finish,
                first.unwrap() + Duration::from_secs(590),
            )
            .await
        {
            Err(super::ws::SendError::Throttled) => continue,
            result => result?,
        }
        last = content;
        if finish {
            closed = true;
            prefix = snapshot.text[..used].to_string();
            continuation_fence = open_fence;
            if snapshot.done {
                for part in split_markdown(&snapshot.text[used..], open_fence) {
                    reply.markdown(&part).await?;
                }
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ChatResult;
    #[test]
    fn terminal_event_replaces_accumulation_and_ignores_compression_error() {
        let mut r = Render::default();
        r.apply(&EngineEvent::ThoughtDelta {
            delta: "不应外发的推理".into(),
        });
        r.apply(&EngineEvent::MessageDelta {
            delta: "第一段".into(),
        });
        r.apply(&EngineEvent::RoundStart);
        r.apply(&EngineEvent::MessageDelta {
            delta: "第二段".into(),
        });
        r.apply(&EngineEvent::Done {
            result: ChatResult {
                message: "第一段第二段".into(),
                thought: String::new(),
                tool_calls: vec![],
                usage: Default::default(),
                model: "test".into(),
            },
            delivery: None,
        });
        r.apply(&EngineEvent::Error {
            code: 1,
            message: "压缩内部诊断".into(),
        });
        assert_eq!(r.text, "第一段第二段");
        assert!(r.done);
    }
    fn call(id: &str, name: &str) -> EngineEvent {
        EngineEvent::ToolCall {
            id: id.into(),
            tool_name: name.into(),
            arguments: serde_json::json!({"path":"private-argument"}),
        }
    }

    fn result(id: &str, status: ToolExecutionStatus) -> EngineEvent {
        EngineEvent::ToolResult {
            id: id.into(),
            tool_name: "private-tool".into(),
            success: status == ToolExecutionStatus::Success,
            result: "private-result".into(),
            artifact: None,
            session_id: Some("private-session".into()),
            duration_ms: Some(35),
            queue_ms: 0,
            status,
        }
    }

    fn done(thought: &str) -> EngineEvent {
        EngineEvent::Done {
            result: ChatResult {
                message: "最终正文".into(),
                thought: thought.into(),
                tool_calls: vec![],
                usage: Default::default(),
                model: "synthetic".into(),
            },
            delivery: None,
        }
    }

    #[test]
    fn parallel_tools_keep_call_order_and_distinct_results_across_rounds() {
        let mut r = Render::default();
        r.apply(&EngineEvent::RoundStart);
        r.apply(&EngineEvent::ThoughtDelta {
            delta: "首段".into(),
        });
        r.apply(&call("private-a", "get_owner_contact"));
        r.apply(&call("private-b", "search_session_memory"));
        r.apply(&result("private-b", ToolExecutionStatus::Failed));
        let partial = r.thought_block(true);
        assert!(partial.contains("查询主人信息  执行中\n· 检索会话记忆  失败"));
        r.apply(&result("private-a", ToolExecutionStatus::Success));
        r.apply(&EngineEvent::RoundStart);
        r.apply(&call("push", "wecom_send_to"));
        r.apply(&result("push", ToolExecutionStatus::Uncertain));
        r.apply(&call("private-c", "private-unknown"));
        r.apply(&result("private-c", ToolExecutionStatus::Blocked));
        r.apply(&EngineEvent::RoundStart);
        r.apply(&EngineEvent::ThoughtDelta {
            delta: "末段".into(),
        });
        r.apply(&done("首段末段"));
        r.apply(&EngineEvent::ThoughtDelta {
            delta: "迟到增量".into(),
        });
        assert_eq!(
            r.thought_block(true),
            concat!(
                "<think>第 1 轮\n首段\n· 查询主人信息  已完成\n· 检索会话记忆  失败\n\n",
                "第 2 轮\n· 发送企业微信消息  结果未确认\n· 执行工具  已阻止\n\n第 3 轮\n末段</think>\n\n"
            )
        );
        assert!(r.thought_block(false).is_empty());
    }

    #[test]
    fn single_round_calibrates_without_erasing_tools_and_empty_rounds_leave_no_placeholder() {
        let mut r = Render::default();
        r.apply(&EngineEvent::RoundStart);
        r.apply(&EngineEvent::ThoughtDelta {
            delta: "流式片段".into(),
        });
        r.apply(&call("a", "read_file"));
        r.apply(&result("a", ToolExecutionStatus::Success));
        r.apply(&done("最终校准思考"));
        assert_eq!(
            r.thought_block(true),
            "<think>第 1 轮\n最终校准思考\n· 读取文件  已完成</think>\n\n"
        );
        let mut plain = Render::default();
        plain.apply(&EngineEvent::RoundStart);
        plain.apply(&done(""));
        assert!(plain.thought_block(true).is_empty());
    }

    #[test]
    fn stopped_or_failed_runs_do_not_leave_running_tools_or_private_errors() {
        for terminal in [
            EngineEvent::Stopped,
            EngineEvent::Error {
                code: 1,
                message: "private-error".into(),
            },
        ] {
            let mut r = Render::default();
            r.apply(&call("one", "read_file"));
            r.apply(&call("two", "read_file"));
            r.apply(&call("three", "web_search"));
            r.apply(&result("two", ToolExecutionStatus::Cancelled));
            r.apply(&result("one", ToolExecutionStatus::Uncertain));
            r.apply(&terminal);
            let shown = r.thought_block(true);
            assert!(shown
                .contains("读取文件  结果未确认\n· 读取文件  已取消\n· 搜索公开资料  结果未确认"));
            assert!(
                !shown.contains("执行中")
                    && !shown.contains("private")
                    && !r.text.contains("private")
            );
        }
    }

    #[test]
    fn short_round_releases_unused_space_for_longer_thought_in_either_order() {
        let long = "甲".repeat(1100);
        for thoughts in [["短", long.as_str()], [long.as_str(), "短"]] {
            let mut r = Render::default();
            for thought in thoughts {
                r.apply(&EngineEvent::RoundStart);
                r.apply(&EngineEvent::ThoughtDelta {
                    delta: thought.into(),
                });
            }
            let shown = r.thought_block(true);
            assert!(shown.contains(&long) && !shown.contains("仅展示最近"));
            assert!(shown.len() <= PROCESS_BYTES);
        }
    }

    #[test]
    fn long_rounds_keep_recent_tools_with_escaped_utf8_thought_fragments() {
        let mut r = Render::default();
        for n in 1..=12 {
            r.apply(&EngineEvent::RoundStart);
            r.apply(&EngineEvent::ThoughtDelta {
                delta: format!("{}末尾{n}", "中文🙂</think>".repeat(700)),
            });
            for i in 0..10 {
                let id = format!("{n}-{i}");
                r.apply(&call(&id, "search_session_memory"));
                r.apply(&result(&id, ToolExecutionStatus::Uncertain));
            }
        }
        r.apply(&done("不要回放跨轮汇总"));
        let shown = r.thought_block(true);
        assert!(shown.len() <= PROCESS_BYTES);
        assert!(shown.contains("仅展示最近的处理记录") && shown.contains("…已省略 2 次调用"));
        assert!(shown.contains("第 12 轮") && shown.contains("末尾12") && shown.contains("末尾11"));
        assert!(!shown.contains("第 1 轮") && !shown.contains("不要回放"));
        assert_eq!(shown.matches("</think>").count(), 1);
        assert_eq!(shown.matches("<think>").count(), 1);
        assert!(shown.ends_with("检索会话记忆  结果未确认</think>\n\n"));
    }

    #[tokio::test(start_paused = true)]
    async fn fast_tool_calls_survive_coalescing_and_are_hidden_with_display_off() {
        for enabled in [true, false] {
            let (reply, mut requests, _live, root) = channel_with_display(enabled);
            let (tx, rx) = watch::channel(Render::default());
            tx.send_modify(|r| {
                r.apply(&EngineEvent::RoundStart);
                r.apply(&call("private-id", "query_contacts"));
                r.apply(&result("private-id", ToolExecutionStatus::Success));
                r.apply(&EngineEvent::RoundStart);
                r.apply(&EngineEvent::ThoughtDelta {
                    delta: "第二轮思考".into(),
                });
                r.apply(&done("第二轮思考"));
            });
            drop(tx);
            let task = tokio::spawn(pump(reply, "fast".into(), rx));
            let frame = requests.recv().await.unwrap();
            assert_eq!(frame.frame["body"]["stream"]["finish"], true);
            let text = frame.frame["body"]["stream"]["content"].as_str().unwrap();
            assert_eq!(
                text,
                if enabled {
                    "<think>第 1 轮\n· 查询通讯录  已完成\n\n第 2 轮\n第二轮思考</think>\n\n最终正文"
                } else {
                    "最终正文"
                }
            );
            frame.reply.send(Ok(serde_json::Value::Null)).unwrap();
            task.await.unwrap().unwrap();
            assert!(requests.try_recv().is_err());
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn thought_display_bounds_utf8_escapes_tags_and_keeps_the_latest_fragment() {
        let mut render = Render::default();
        render.apply(&EngineEvent::ThoughtDelta {
            delta: "中文🙂".repeat(2000),
        });
        render.apply(&EngineEvent::ThoughtDelta {
            delta: "最新片段</think><think>嵌入标签".into(),
        });
        assert!(render.current().thought.len() <= PROCESS_BYTES);
        let shown = render.thought_block(true);
        assert!(shown.len() <= 4096);
        assert!(shown.contains("仅展示最近的处理记录"));
        assert!(shown.contains("最新片段&lt;/think&gt;&lt;think&gt;嵌入标签"));
        assert_eq!(shown.matches("<think>").count(), 1);
        assert_eq!(shown.matches("</think>").count(), 1);
        assert!(render.thought_block(false).is_empty());
    }

    #[test]
    fn utf8_limits_and_think_injection_are_handled() {
        let text = "中文🙂<think>外来内容</think>".repeat(2000);
        let parts = split_markdown(&text, false);
        assert!(parts.len() > 1);
        assert!(parts
            .iter()
            .all(|p| p.len() <= MAX_CONTENT && !p.contains("<think>")));
        assert_eq!(parts.concat(), visible_prefix(&text, usize::MAX).0);
        let (s, n) = visible_prefix("你好🙂", 7);
        assert_eq!(s, "你好");
        assert_eq!(n, 6);
    }
    fn channel() -> (
        Reply,
        tokio::sync::mpsc::Receiver<super::super::ws::Request>,
        watch::Sender<bool>,
        std::path::PathBuf,
    ) {
        channel_with_display(false)
    }
    fn channel_with_display(
        show_thinking: bool,
    ) -> (
        Reply,
        tokio::sync::mpsc::Receiver<super::super::ws::Request>,
        watch::Sender<bool>,
        std::path::PathBuf,
    ) {
        use super::super::{
            ws::{Client, Rates},
            Runtime,
        };
        use crate::{
            channel::{common::lifecycle::ChannelInstance, contact::ContactStore},
            config::WecomConfig,
        };
        let root =
            std::env::temp_dir().join(format!("avalon-wecom-stream-{:x}", rand::random::<u128>()));
        let contacts = std::sync::Arc::new(ContactStore::new(root.join("contacts.json")));
        contacts.bind_wecom_owner("bot", "user").unwrap();
        let runtime = Runtime::new(
            WecomConfig {
                enabled: true,
                bot_id: "bot".into(),
                secret: "synthetic".into(),
                show_thinking,
                ..Default::default()
            },
            ChannelInstance::new(),
            contacts,
            std::sync::Arc::new(Rates::default()),
        );
        let (client, requests, live) = Client::test_channel();
        (
            Reply::new(client, runtime, "callback".into(), "user".into(), true),
            requests,
            live,
            root,
        )
    }
    #[tokio::test(start_paused = true)]
    async fn display_option_controls_model_thought_in_stream_and_final_reply() {
        for show_thinking in [false, true] {
            let (reply, mut requests, _live, root) = channel_with_display(show_thinking);
            let (tx, rx) = watch::channel(Render::default());
            tx.send_modify(|r| {
                r.apply(&EngineEvent::ThoughtDelta {
                    delta: "synthetic_private_thought".into(),
                });
                r.apply(&EngineEvent::RoundStart);
            });
            let pump = tokio::spawn(super::pump(reply, "display_stream".into(), rx));
            let waiting = requests.recv().await.unwrap();
            let waiting_text = waiting.frame["body"]["stream"]["content"].as_str().unwrap();
            assert_eq!(waiting_text.contains("<think>"), show_thinking);
            assert_eq!(
                waiting_text.contains("synthetic_private_thought"),
                show_thinking
            );
            waiting.reply.send(Ok(serde_json::Value::Null)).unwrap();
            tx.send_modify(|r| {
                r.apply(&EngineEvent::MessageDelta {
                    delta: "合成正文".into(),
                })
            });
            let partial = requests.recv().await.unwrap();
            let partial_text = partial.frame["body"]["stream"]["content"].as_str().unwrap();
            assert_eq!(partial_text.contains("<think>"), show_thinking);
            assert!(partial_text.contains("合成正文"));
            partial.reply.send(Ok(serde_json::Value::Null)).unwrap();
            tx.send_modify(|r| {
                r.apply(&EngineEvent::Done {
                    result: ChatResult {
                        message: "最终正文".into(),
                        thought: "synthetic_private_thought".into(),
                        tool_calls: vec![],
                        usage: Default::default(),
                        model: "synthetic".into(),
                    },
                    delivery: None,
                })
            });
            let done = requests.recv().await.unwrap();
            assert_eq!(
                done.frame["body"]["stream"]["content"],
                if show_thinking {
                    "<think>第 1 轮\nsynthetic_private_thought</think>\n\n最终正文"
                } else {
                    "最终正文"
                }
            );
            done.reply.send(Ok(serde_json::Value::Null)).unwrap();
            assert!(pump.await.unwrap().is_ok());
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idle_long_run_closes_before_deadline_then_continues_without_duplicate_text() {
        let (reply, mut requests, _live, root) = channel();
        let (tx, rx) = watch::channel(Render::default());
        tx.send_modify(|r| {
            r.apply(&EngineEvent::MessageDelta {
                delta: "已生成的前文".into(),
            })
        });
        let started = Instant::now();
        let pump = tokio::spawn(super::pump(reply, "stream".into(), rx));
        let first = requests.recv().await.unwrap();
        assert_eq!(first.frame["body"]["stream"]["finish"], false);
        let _ = first.reply.send(Ok(serde_json::Value::Null));
        let deadline = requests.recv().await.unwrap();
        assert!(
            started.elapsed() >= Duration::from_secs(570)
                && started.elapsed() < Duration::from_secs(600)
        );
        assert_eq!(deadline.frame["body"]["stream"]["finish"], true);
        assert!(deadline.frame.to_string().contains("任务仍在处理"));
        let _ = deadline.reply.send(Ok(serde_json::Value::Null));
        tx.send_modify(|r| {
            r.apply(&EngineEvent::Done {
                result: ChatResult {
                    message: "已生成的前文后续结果".into(),
                    thought: String::new(),
                    tool_calls: vec![],
                    usage: Default::default(),
                    model: "mock".into(),
                },
                delivery: None,
            })
        });
        let rest = requests.recv().await.unwrap();
        assert_eq!(rest.frame["headers"]["req_id"], "callback");
        assert_eq!(rest.frame["body"]["markdown"]["content"], "后续结果");
        let _ = rest.reply.send(Ok(serde_json::Value::Null));
        assert!(pump.await.unwrap().is_ok());
        assert!(requests.try_recv().is_err());
        let _ = std::fs::remove_dir_all(root);
    }
    #[tokio::test(start_paused = true)]
    async fn oversized_final_answer_is_delivered_once_in_order() {
        let (reply, mut requests, _live, root) = channel();
        let (tx, rx) = watch::channel(Render::default());
        let text = "长答案🙂".repeat(4000);
        tx.send_modify(|r| {
            r.apply(&EngineEvent::Done {
                result: ChatResult {
                    message: text.clone(),
                    thought: String::new(),
                    tool_calls: vec![],
                    usage: Default::default(),
                    model: "mock".into(),
                },
                delivery: None,
            })
        });
        drop(tx);
        let pump = tokio::spawn(super::pump(reply, "stream".into(), rx));
        let mut received = String::new();
        let mut streams = 0;
        while let Some(r) = requests.recv().await {
            if r.frame["body"]["msgtype"] == "stream" {
                streams += 1;
                assert_eq!(r.frame["body"]["stream"]["finish"], true);
                received.push_str(r.frame["body"]["stream"]["content"].as_str().unwrap());
            } else {
                received.push_str(r.frame["body"]["markdown"]["content"].as_str().unwrap());
            }
            let _ = r.reply.send(Ok(serde_json::Value::Null));
        }
        assert!(pump.await.unwrap().is_ok());
        assert_eq!(streams, 1);
        assert_eq!(received, text);
        let _ = std::fs::remove_dir_all(root);
    }
    #[tokio::test(start_paused = true)]
    async fn long_final_thought_preserves_answer_byte_limits_and_continuation_order() {
        let (reply, mut requests, _live, root) = channel_with_display(true);
        let (tx, rx) = watch::channel(Render::default());
        let answer = "长答案🙂".repeat(4000);
        tx.send_modify(|r| {
            r.apply(&EngineEvent::Done {
                result: ChatResult {
                    message: answer.clone(),
                    thought: format!("{}最新思考", "思考🙂".repeat(3000)),
                    tool_calls: vec![],
                    usage: Default::default(),
                    model: "synthetic".into(),
                },
                delivery: None,
            })
        });
        drop(tx);
        let pump = tokio::spawn(super::pump(reply, "thought_stream".into(), rx));
        let mut body = String::new();
        let mut thoughts = 0;
        while let Some(request) = requests.recv().await {
            let content = if request.frame["body"]["msgtype"] == "stream" {
                request.frame["body"]["stream"]["content"].as_str().unwrap()
            } else {
                request.frame["body"]["markdown"]["content"]
                    .as_str()
                    .unwrap()
            };
            assert!(content.len() <= MAX_CONTENT);
            if let Some((process, rest)) = content.split_once("</think>\n\n") {
                thoughts += 1;
                assert!(process.contains("最新思考"));
                body.push_str(rest);
            } else {
                body.push_str(content);
            }
            request.reply.send(Ok(serde_json::Value::Null)).unwrap();
        }
        assert!(pump.await.unwrap().is_ok());
        assert_eq!(body, answer);
        assert_eq!(thoughts, 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn public_error_hides_internal_diagnostics() {
        let mut r = Render::default();
        r.apply(&EngineEvent::Error {
            code: 1,
            message: "internal path and token".into(),
        });
        assert!(r.text.contains("本轮未完成"));
        assert!(!r.text.contains("internal"));
    }
}
