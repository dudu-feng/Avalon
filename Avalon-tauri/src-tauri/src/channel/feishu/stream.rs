// 飞书输出：双通道
//
// 对齐 Python 版的交互形态：
//   正文 → 独立消息，每轮一条，可被引用、转发、在会话列表里有预览
//   过程 → 流式卡片（思考 + 工具调用），跑完折叠成 collapsible_panel 默认收起
//
// EngineEvent 由同步闭包发出（on_event 是 FnMut，里面不能 await），
// 所以正文和过程卡片 HTTP 挪进 pump 任务，闭包只负责往 mpsc 里塞。
//
// 过程卡片是 lazy 创建的：纯聊天（无思考、无工具）根本不会产生卡片，
// 不然每句「你好」后面都跟一张空卡片。

use std::time::Duration;

use anyhow::Result;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::time::{interval_at, Instant, MissedTickBehavior};

use super::api::{FeishuApi, Rejected};
use crate::channel::delivery::Unconfirmed;
use crate::engine::{EngineEvent, ToolExecutionStatus};
#[cfg(test)]
use crate::file::DesktopDelivery;

/// 过程卡片里那个 markdown 元素的 id，流式更新都打在它身上。
/// 由我们自己指定 —— CardKit 不会自动生成，不写就没法定位元素
const ELEMENT_ID: &str = "stream_md";
/// 节流间隔。飞书卡片更新限 10 QPS（100ms），留出安全边际
const TICK: Duration = Duration::from_millis(120);
/// 过程卡片累积内容上限，超长会被飞书拒收
const MAX_CHARS: usize = 8000;
/// 单个代码块的长度上限（工具参数、工具结果都可能很长）
const CODE_LIMIT: usize = 4000;
/// 工具结果短于这个长度就直接跟在同一行，否则折进代码块
const INLINE_RESULT_LIMIT: usize = 200;
/// 卡片刚建出来时的占位。CardKit 不接受空内容
const PLACEHOLDER: &str = "思考中…";
/// 连续推送失败多少次后放弃流式，免得网络或权限问题导致刷屏
const MAX_FAILURES: u32 = 3;

/// 过程卡片里的一步
enum Step {
    /// 思考。ThoughtDelta 是流式增量，累积进同一段
    Thought(String),
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
        outcome: Option<(ToolExecutionStatus, String)>,
    },
    Error(String),
}

/// 把过程事件累积成一份可渲染的 markdown
pub struct ProcessRenderer {
    steps: Vec<Step>,
}

impl ProcessRenderer {
    pub fn new() -> Self {
        Self { steps: Vec::new() }
    }

    /// 思考是流式来的，续写末尾那段；中间隔了工具调用就另起一段
    pub fn push_thought(&mut self, delta: &str) {
        match self.steps.last_mut() {
            Some(Step::Thought(t)) => t.push_str(delta),
            _ => self.steps.push(Step::Thought(delta.to_string())),
        }
    }

    pub fn push_tool_call(&mut self, id: String, name: String, arguments: Value) {
        self.steps.push(Step::ToolCall {
            id,
            name,
            arguments,
            outcome: None,
        });
    }

    pub fn push_tool_result(
        &mut self,
        id: &str,
        status: ToolExecutionStatus,
        result: String,
    ) -> bool {
        let outcome = self.steps.iter_mut().rev().find_map(|step| match step {
            Step::ToolCall {
                id: call_id,
                outcome,
                ..
            } if call_id == id && outcome.is_none() => Some(outcome),
            _ => None,
        });
        let Some(outcome) = outcome else {
            return false;
        };
        *outcome = Some((status, result));
        true
    }

    pub fn push_error(&mut self, message: &str) {
        self.steps.push(Step::Error(message.to_string()));
    }

    /// 是否什么过程都没有 —— 纯聊天时据此跳过整张卡片
    pub fn is_empty(&self) -> bool {
        !self.steps.iter().any(|s| !render_step(s).is_empty())
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        for step in &self.steps {
            let piece = render_step(step);
            if piece.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(&piece);
        }
        if out.is_empty() {
            return PLACEHOLDER.to_string();
        }
        truncate(out, MAX_CHARS, "\n\n…（内容过长，已截断）")
    }
}

fn render_step(step: &Step) -> String {
    match step {
        Step::Thought(t) => {
            let t = t.trim();
            if t.is_empty() {
                String::new()
            } else {
                format!("💭 思考\n\n{t}")
            }
        }
        Step::ToolCall {
            name,
            arguments,
            outcome,
            ..
        } => {
            let mut s = format!("🛠️ 调用工具：**{name}**");
            // 无参工具（比如 get_time）就别挂一个空的 {} 代码块了
            let has_args = match arguments {
                Value::Null => false,
                Value::Object(m) => !m.is_empty(),
                _ => true,
            };
            if has_args {
                let pretty = serde_json::to_string_pretty(arguments)
                    .unwrap_or_else(|_| arguments.to_string());
                s.push('\n');
                s.push_str(&code_block(&pretty));
            }
            if let Some((status, result)) = outcome {
                let label = match status {
                    ToolExecutionStatus::Success => "✅ 成功",
                    ToolExecutionStatus::Failed => "❌ 失败",
                    ToolExecutionStatus::Blocked => "🚫 已阻止",
                    ToolExecutionStatus::Cancelled => "⏹️ 已取消",
                    ToolExecutionStatus::Uncertain => "⚠️ 结果不确定",
                };
                s.push('\n');
                s.push_str(label);
                if !result.is_empty() {
                    s.push('：');
                    if result.chars().count() <= INLINE_RESULT_LIMIT {
                        s.push_str(result);
                    } else {
                        s.push('\n');
                        s.push_str(&code_block(result));
                    }
                }
            }
            s
        }
        Step::Error(m) => format!("⚠️ {m}"),
    }
}

/// 把文本安全包进代码块：内部的 ``` 会提前闭合代码块，必须替换掉
fn code_block(text: &str) -> String {
    let safe = truncate(text.replace("```", "'''"), CODE_LIMIT, "\n…（已截断）");
    format!("```\n{safe}\n```")
}

/// 按字符（而非字节）截断，避免把多字节字符切碎
fn truncate(s: String, max: usize, suffix: &str) -> String {
    if s.chars().count() <= max {
        return s;
    }
    let kept: String = s.chars().take(max).collect();
    format!("{kept}{suffix}")
}

/// 流式过程卡片。lazy 创建 —— 第一次真有内容要推时才建
pub struct ProcessCard {
    api: FeishuApi,
    chat_id: String,
    reply_to: Option<String>,
    open: Option<OpenCard>,
    failures: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CardSubmission {
    NotAttempted,
    Confirmed,
    Unknown,
}

struct OpenCard {
    card_id: String,
    submission: CardSubmission,
    /// 必须严格递增，飞书据此丢弃乱序到达的旧内容
    sequence: u32,
    /// 上次成功推送的内容，相同则跳过
    last: String,
}

impl ProcessCard {
    pub fn new(api: FeishuApi, chat_id: String) -> Self {
        Self {
            api,
            chat_id,
            reply_to: None,
            open: None,
            failures: 0,
        }
    }

    /// 群聊回复时把卡片作为对触发消息的回复发送，以引用原消息。
    pub fn with_reply_to(mut self, reply_to: Option<String>) -> Self {
        self.reply_to = reply_to;
        self
    }

    /// 推一次累积全文。首次调用时才真正创建并发出卡片
    async fn push(&mut self, content: &str) -> Result<()> {
        if self.failures >= MAX_FAILURES {
            anyhow::bail!("过程卡片连续 {MAX_FAILURES} 次更新失败，已放弃流式推送");
        }

        if self.open.is_none() {
            match self.create().await {
                Ok(card) => self.open = Some(card),
                Err(e) => {
                    self.failures += 1;
                    return Err(e);
                }
            }
        }

        let card = self.open.as_mut().expect("上面刚创建过");
        match card.submission {
            CardSubmission::Unknown => {
                anyhow::bail!("过程卡片发送状态未确认，不再提交或更新");
            }
            CardSubmission::NotAttempted => {
                // 同一资源只在明确未提交或被拒绝时允许有限重试。
                let sent = match self.reply_to.as_deref() {
                    Some(message_id) => self.api.reply_card(message_id, &card.card_id).await,
                    None => self.api.send_card(&self.chat_id, &card.card_id).await,
                };
                match sent {
                    Ok(_) => card.submission = CardSubmission::Confirmed,
                    Err(error) => {
                        if error.is::<Unconfirmed>() {
                            card.submission = CardSubmission::Unknown;
                        }
                        self.failures += 1;
                        return Err(error);
                    }
                }
            }
            CardSubmission::Confirmed => {}
        }
        if content == card.last {
            return Ok(());
        }

        card.sequence += 1;
        match self
            .api
            .update_card_element(&card.card_id, ELEMENT_ID, content, card.sequence)
            .await
        {
            Ok(()) => {
                card.last = content.to_string();
                self.failures = 0;
                Ok(())
            }
            Err(e) => {
                self.failures += 1;
                Err(e)
            }
        }
    }

    async fn create(&self) -> Result<OpenCard> {
        let card_id = self
            .api
            .create_card(&json!({
                "schema": "2.0",
                "config": {
                    // 打开流式态，客户端才有逐字浮现的动画
                    "streaming_mode": true,
                    "summary": { "content": "思考过程" },
                },
                "body": {
                    "elements": [{
                        "tag": "markdown",
                        "element_id": ELEMENT_ID,
                        "content": PLACEHOLDER,
                    }]
                }
            }))
            .await?;

        Ok(OpenCard {
            card_id,
            submission: CardSubmission::NotAttempted,
            sequence: 0,
            last: PLACEHOLDER.to_string(),
        })
    }

    /// 收尾：推最终全文 → 关流式 → 重构成默认收起的折叠面板。
    ///
    /// 卡片没建起来（纯聊天，或建卡片就失败了）时什么都不做。
    pub async fn finish(mut self, content: &str) -> Result<()> {
        let Some(card) = self.open.as_ref() else {
            return Ok(());
        };
        // 未确认的聊天提交不能补发；仅安全关闭同一个已知卡片资源。
        let push_err = if card.submission == CardSubmission::Confirmed {
            self.push(content).await.err()
        } else {
            None
        };

        let card = self.open.as_mut().expect("上面判过非空");

        card.sequence += 1;
        let finish_err = self
            .api
            .finish_card_streaming(&card.card_id, card.sequence)
            .await
            .err();

        // 折叠：把整段过程收进 collapsible_panel，默认不展开，
        // 免得几十行思考把正文挤到看不见的地方
        card.sequence += 1;
        let fold_err = self
            .api
            .update_card(&card.card_id, &folded_card(content), card.sequence)
            .await
            .err();

        match push_err.or(finish_err).or(fold_err) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// 折叠面板形态的卡片快照。collapsible_panel 是卡片 JSON 2.0 的容器组件
fn folded_card(content: &str) -> Value {
    json!({
        "schema": "2.0",
        // 显式关掉流式态：全量替换会覆盖 config，不写的话行为不确定
        "config": {
            "streaming_mode": false,
            "summary": { "content": "思考过程" },
        },
        "body": {
            "elements": [{
                "tag": "collapsible_panel",
                "expanded": false,
                "header": { "title": { "tag": "plain_text", "content": "💭 思考过程" } },
                "elements": [{ "tag": "markdown", "content": content }],
            }]
        }
    })
}

/// 正文产生与发送结果分开记录，未知回执不能被当成没有产出。
#[derive(Default)]
pub struct TextProgress {
    pub produced: bool,
    pub confirmed: usize,
    pub rejected: usize,
    pub not_attempted: usize,
    pub unknown: usize,
}

impl TextProgress {
    fn record(&mut self, outcome: TextOutcome) {
        self.produced |= !matches!(outcome, TextOutcome::Empty);
        match outcome {
            TextOutcome::Empty => {}
            TextOutcome::Confirmed => self.confirmed += 1,
            TextOutcome::Rejected => self.rejected += 1,
            TextOutcome::NotAttempted => self.not_attempted += 1,
            TextOutcome::Unknown => self.unknown += 1,
        }
    }
}

enum TextOutcome {
    Empty,
    Confirmed,
    Rejected,
    NotAttempted,
    Unknown,
}

/// pump 跑完后交还给调用方的东西
pub struct PumpResult {
    pub card: ProcessCard,
    pub renderer: ProcessRenderer,
    /// 正文已确认或提交未知时抑制重复兜底；详细结果见 text。
    pub sent_any: bool,
    pub text: TextProgress,
    /// 测试核对 Done 来源；生产交付由 handler 的独立通道唯一消费。
    #[cfg(test)]
    pub delivery: Option<DesktopDelivery>,
}

/// 消费 EngineEvent：正文攒够一轮就发消息，过程节流推卡片。
///
/// 不负责收尾 —— Engine 的 Err 只有调用方拿得到，要等它追加错误后再 finish。
pub async fn pump(
    api: FeishuApi,
    chat_id: String,
    reply_to: Option<String>,
    show_thinking: bool,
    mut rx: mpsc::UnboundedReceiver<EngineEvent>,
) -> PumpResult {
    let mut renderer = ProcessRenderer::new();
    let mut card = ProcessCard::new(api.clone(), chat_id.clone()).with_reply_to(reply_to.clone());
    let mut message = String::new();
    let mut text = TextProgress::default();
    // Done.result.message 是所有轮次的原样拼接。仅使用已观察增量后的后缀兜底。
    let mut observed = String::new();
    let mut round_produced = false;
    #[cfg(test)]
    let mut delivery = None;
    let mut dirty = false;

    // interval 的首个 tick 会立即触发，用 interval_at 推迟一整个周期，
    // 免得卡片刚建好就被推一次和占位符相同的内容
    let mut ticker = interval_at(Instant::now() + TICK, TICK);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            ev = rx.recv() => match ev {
                Some(ev) => {
                    // 调工具前、新一轮开始前，先把攒着的正文发出去 ——
                    // 「我先查一下」要出现在工具调用卡片之前，顺序才符合直觉
                    if matches!(ev, EngineEvent::ToolCall { .. } | EngineEvent::RoundStart) {
                        text.record(flush(&api, &chat_id, reply_to.as_deref(), &mut message).await);
                    }

                    match ev {
                        EngineEvent::MessageDelta { delta } => {
                            text.produced |= !delta.trim().is_empty();
                            round_produced |= !delta.trim().is_empty();
                            observed.push_str(&delta);
                            message.push_str(&delta);
                        },
                        EngineEvent::ThoughtDelta { delta } => {
                            if show_thinking {
                                renderer.push_thought(&delta);
                                dirty = true;
                            }
                        }
                        EngineEvent::ToolCall { id, tool_name, arguments } => {
                            if show_thinking {
                                renderer.push_tool_call(id, tool_name, arguments);
                                dirty = true;
                            }
                        }
                        EngineEvent::ToolResult { id, status, result, .. } => {
                            if show_thinking {
                                dirty |= renderer.push_tool_result(&id, status, result);
                            }
                        }
                        EngineEvent::Error { message: m, .. } => {
                            if show_thinking {
                                renderer.push_error(&m);
                                dirty = true;
                            }
                        }
                        EngineEvent::Done { result, delivery: committed } => {
                            if message.trim().is_empty() {
                                let unsent = match committed.as_ref() {
                                    // 附件事件 content 是准确末轮正文；本轮已有增量则不补。
                                    Some(event) if !round_produced => event.content.as_str(),
                                    Some(_) => "",
                                    None => result.message.strip_prefix(&observed).unwrap_or(""),
                                };
                                text.produced |= !unsent.trim().is_empty();
                                message.push_str(unsent);
                            }
                            #[cfg(test)]
                            { delivery = committed.map(|event| event.metadata); }
                        }
                        EngineEvent::Stopped => {
                            if !message.is_empty() {
                                message.push_str("\n\n");
                            }
                            message.push_str("（已停止）");
                        }
                        EngineEvent::RoundStart => round_produced = false,
                        // 压缩上下文事件：飞书走过程卡片，无气泡可更新，忽略即可
                        EngineEvent::CompressStart | EngineEvent::CompressDone { .. } => {}
                    }
                }
                // 发送端随 Engine::run 的闭包一起 drop，这是正常的结束信号
                None => break,
            },
            _ = ticker.tick(), if dirty => {
                dirty = false;
                if let Err(e) = card.push(&renderer.render()).await {
                    log::warn!(target: "feishu", "过程卡片更新失败: {e:#}");
                }
            }
        }
    }

    // 快速结束的轮次也要在开关开启时把已累积的过程推出去。
    if dirty {
        if let Err(e) = card.push(&renderer.render()).await {
            log::warn!(target: "feishu", "过程卡片更新失败: {e:#}");
        }
    }

    // 最后一轮的正文
    text.record(flush(&api, &chat_id, reply_to.as_deref(), &mut message).await);

    PumpResult {
        card,
        renderer,
        sent_any: text.confirmed > 0 || text.unknown > 0,
        text,
        #[cfg(test)]
        delivery,
    }
}

/// 清空本轮缓冲，保留确认、拒绝、未提交与回执未知的区别，不自动重发。
async fn flush(
    api: &FeishuApi,
    chat_id: &str,
    reply_to: Option<&str>,
    buf: &mut String,
) -> TextOutcome {
    let text = buf.trim().to_string();
    buf.clear();
    if text.is_empty() {
        return TextOutcome::Empty;
    }
    let sent = match reply_to {
        Some(message_id) => api.reply_markdown_to(message_id, &text).await,
        None => api.send_markdown(chat_id, &text).await,
    };
    match sent {
        Ok(_) => TextOutcome::Confirmed,
        Err(error) => {
            log::error!(target: "feishu", "正文消息发送失败: {error:#}");
            if error.is::<Unconfirmed>() {
                TextOutcome::Unknown
            } else if error.is::<Rejected>() {
                TextOutcome::Rejected
            } else {
                TextOutcome::NotAttempted
            }
        }
    }
}

#[cfg(test)]
#[path = "review7_e.rs"]
pub(crate) mod review7_e;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::feishu::token::TokenProvider;
    use crate::file::{DesktopAttachment, DesktopAttachmentKind, DesktopDeliveryEvent};
    use crate::llm::ChatResult;
    use std::sync::Arc;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn group_replies_quote_source_while_private_chat_keeps_chat_send() {
        use super::review7_e::{good, Site};
        for (reply_to, expected) in [
            (
                Some("om_group_request"),
                "/open-apis/im/v1/messages/om_group_request/reply",
            ),
            (None, "/open-apis/im/v1/messages?receive_id_type=chat_id"),
        ] {
            let site = Site::new().await;
            let (tx, rx) = mpsc::unbounded_channel();
            tx.send(EngineEvent::Done {
                result: ChatResult {
                    message: "group body".into(),
                    thought: String::new(),
                    tool_calls: Vec::new(),
                    usage: Default::default(),
                    model: String::new(),
                },
                delivery: None,
            })
            .unwrap();
            drop(tx);
            let (result, log) = site
                .serve(
                    pump(
                        site.api.clone(),
                        "oc_chat".into(),
                        reply_to.map(str::to_owned),
                        false,
                        rx,
                    ),
                    |_| good(),
                )
                .await;
            assert!(result.sent_any);
            let posts: Vec<_> = log
                .iter()
                .filter(|request| request.path.contains("/im/v1/messages"))
                .collect();
            assert_eq!(posts.len(), 1);
            assert!(posts[0].path.starts_with(expected), "{}", posts[0].path);
            if reply_to.is_some() {
                assert!(posts[0].body.get("receive_id").is_none());
            } else {
                assert!(!posts[0].path.contains("/reply"));
            }
        }
    }

    #[tokio::test]
    async fn process_card_and_tool_output_follow_show_thinking_for_every_triggerer() {
        use super::review7_e::{good, Site};
        for show_thinking in [false, true] {
            let site = Site::new().await;
            let (tx, rx) = mpsc::unbounded_channel();
            for event in [
                EngineEvent::RoundStart,
                EngineEvent::ThoughtDelta {
                    delta: "fixture thought".into(),
                },
                EngineEvent::ToolCall {
                    id: "call".into(),
                    tool_name: "web_search".into(),
                    arguments: json!({"query": "fixture"}),
                },
                EngineEvent::ToolResult {
                    id: "call".into(),
                    tool_name: "web_search".into(),
                    success: true,
                    result: "fixture result".into(),
                    artifact: None,
                    session_id: None,
                    duration_ms: Some(1),
                    queue_ms: 0,
                    status: ToolExecutionStatus::Success,
                },
                EngineEvent::Done {
                    result: ChatResult {
                        message: "final body".into(),
                        thought: "fixture thought".into(),
                        tool_calls: Vec::new(),
                        usage: Default::default(),
                        model: String::new(),
                    },
                    delivery: None,
                },
            ] {
                tx.send(event).unwrap();
            }
            drop(tx);
            let (renderer_empty, log) = site
                .serve(
                    async {
                        let result = pump(
                            site.api.clone(),
                            "oc_group".into(),
                            Some("om_group_request".into()),
                            show_thinking,
                            rx,
                        )
                        .await;
                        let renderer_empty = result.renderer.is_empty();
                        let content = result.renderer.render();
                        result.card.finish(&content).await.unwrap();
                        renderer_empty
                    },
                    |_| good(),
                )
                .await;
            assert_eq!(renderer_empty, !show_thinking);
            let card_requests: Vec<_> = log
                .iter()
                .filter(|request| request.path.contains("/cardkit/v1/cards"))
                .collect();
            if show_thinking {
                assert!(card_requests.len() >= 3, "应创建、更新并折叠过程卡片");
                assert!(log.iter().any(|request| {
                    request.path == "/open-apis/im/v1/messages/om_group_request/reply"
                        && request.body["content"]
                            .as_str()
                            .is_some_and(|content| content.contains("card_id"))
                }));
            } else {
                assert!(card_requests.is_empty());
            }
            let replies: Vec<_> = log
                .iter()
                .filter(|request| request.path == "/open-apis/im/v1/messages/om_group_request/reply")
                .collect();
            assert_eq!(replies.len(), if show_thinking { 2 } else { 1 });
            assert!(replies.iter().all(|request| !request.path.contains("/messages?")));
        }
    }

    #[tokio::test]
    async fn attachment_only_done_returns_metadata_without_sending_stale_text() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let http = reqwest::Client::new();
        let token = Arc::new(TokenProvider::new(http.clone(), &base, "test", "test"));
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(EngineEvent::Done {
            result: ChatResult {
                message: "先前轮次的累计正文".into(),
                thought: String::new(),
                tool_calls: Vec::new(),
                usage: Default::default(),
                model: String::new(),
            },
            delivery: Some(DesktopDeliveryEvent {
                metadata: DesktopDelivery {
                    message_id: "committed-message".into(),
                    attachments: vec![DesktopAttachment {
                        id: "committed-file".into(),
                        name: "report.txt".into(),
                        mime: "text/plain".into(),
                        size: 7,
                        kind: DesktopAttachmentKind::File,
                        caption: None,
                    }],
                },
                content: String::new(),
                thought: String::new(),
            }),
        })
        .unwrap();
        drop(tx);

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            pump(FeishuApi::new(http, &base, token), "oc_private".into(), None, false, rx),
        )
        .await
        .expect("没有最终正文，pump 不应访问监听地址");
        assert!(!result.sent_any);
        let delivery = result.delivery.unwrap();
        assert_eq!(delivery.message_id, "committed-message");
        assert_eq!(delivery.attachments[0].id, "committed-file");
    }

    #[test]
    fn pairs_out_of_order_results_with_same_name_calls_by_id() {
        let mut renderer = ProcessRenderer::new();
        renderer.push_tool_call("first".into(), "search".into(), json!({"query": "alpha"}));
        renderer.push_tool_call("second".into(), "search".into(), json!({"query": "beta"}));

        assert!(!renderer.push_tool_result(
            "unknown",
            ToolExecutionStatus::Failed,
            "orphan".into()
        ));
        assert!(renderer.push_tool_result(
            "second",
            ToolExecutionStatus::Blocked,
            "limited".into()
        ));
        assert!(renderer.push_tool_result("first", ToolExecutionStatus::Success, "found".into()));

        let rendered = renderer.render();
        let rows: Vec<_> = rendered.split("\n\n").collect();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].contains("alpha"));
        assert!(rows[0].contains("成功：found"));
        assert!(rows[1].contains("beta"));
        assert!(rows[1].contains("已阻止：limited"));
    }

    #[test]
    fn renders_each_terminal_status_without_result_text() {
        for (status, label) in [
            (ToolExecutionStatus::Success, "成功"),
            (ToolExecutionStatus::Failed, "失败"),
            (ToolExecutionStatus::Blocked, "已阻止"),
            (ToolExecutionStatus::Cancelled, "已取消"),
            (ToolExecutionStatus::Uncertain, "结果不确定"),
        ] {
            let mut renderer = ProcessRenderer::new();
            renderer.push_tool_call("call".into(), "search".into(), Value::Null);
            assert!(renderer.push_tool_result("call", status, String::new()));
            assert!(renderer.render().ends_with(label));
        }
    }
}
