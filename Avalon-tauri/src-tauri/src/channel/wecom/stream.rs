//! 同一条流式消息：合并快照、单一终态、按字节分片和超时续发。
use super::{proto::MAX_CONTENT, ws::Reply};
use crate::{engine::EngineEvent, session::MessageOrigin};
use anyhow::{bail, Result};
use std::time::Duration;
use tokio::{sync::watch, time::Instant};

#[derive(Clone, Default)]
pub(super) struct Render {
    text: String,
    progress: String,
    done: bool,
}
impl Render {
    pub fn apply(&mut self, event: &EngineEvent) {
        if self.done {
            return;
        }
        match event {
            EngineEvent::MessageDelta { delta } => self.text.push_str(delta),
            EngineEvent::RoundStart => self.progress = "正在分析与整理结果……".into(),
            EngineEvent::ToolCall { tool_name, .. } => {
                self.progress = format!("正在{}……", tool_label(tool_name))
            }
            EngineEvent::ToolResult { success, .. } => {
                self.progress = if *success {
                    "工具执行完成，正在整理结果……"
                } else {
                    "工具未完成，正在处理后续步骤……"
                }
                .into()
            }
            EngineEvent::Done { result, .. } => {
                self.text = result.message.clone();
                self.done = true;
            }
            EngineEvent::Stopped => {
                self.text.push_str("\n\n本轮已停止。");
                self.done = true;
            }
            EngineEvent::Error { message, .. } => {
                self.fail(MessageOrigin::public_run_error(message));
            }
            _ => {} // 原始推理、参数、结果和压缩事件不会发往外部渠道。
        }
    }
    pub fn fail(&mut self, message: &str) {
        if !self.done {
            self.text.push_str("\n\n");
            self.text.push_str(message);
            self.done = true;
        }
    }
}
fn tool_label(name: &str) -> &str {
    match name {
        "search_memory" => "检索记忆",
        "read_memory_chunk" => "读取历史记录",
        "read_file" => "读取文件",
        "web_search" => "搜索公开资料",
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
        let (body, used) = visible_prefix(&snapshot.text, MAX_CONTENT - 1024);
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
                "（本次没有产出正文）".into()
            } else {
                shown.clone()
            }
        } else if deadline || too_long {
            format!(
                "{shown}\n\n{}",
                if deadline {
                    "任务仍在处理，后续结果将继续发送。"
                } else {
                    "内容较长，后续结果将分段发送。"
                }
            )
        } else if body.is_empty() {
            format!(
                "<think>{}</think>",
                if snapshot.progress.is_empty() {
                    "已收到，正在排队或处理中……"
                } else {
                    &snapshot.progress
                }
            )
        } else {
            format!(
                "<think>{}</think>\n\n{body}",
                if snapshot.progress.is_empty() {
                    "正在生成回复……"
                } else {
                    &snapshot.progress
                }
            )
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
        let _ = first.reply.send(Ok(()));
        let deadline = requests.recv().await.unwrap();
        assert!(
            started.elapsed() >= Duration::from_secs(570)
                && started.elapsed() < Duration::from_secs(600)
        );
        assert_eq!(deadline.frame["body"]["stream"]["finish"], true);
        assert!(deadline.frame.to_string().contains("任务仍在处理"));
        let _ = deadline.reply.send(Ok(()));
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
        let _ = rest.reply.send(Ok(()));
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
            let _ = r.reply.send(Ok(()));
        }
        assert!(pump.await.unwrap().is_ok());
        assert_eq!(streams, 1);
        assert_eq!(received, text);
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
