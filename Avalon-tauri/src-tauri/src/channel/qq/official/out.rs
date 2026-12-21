// QQ 输出适配
//
// 按会话类型固定分流：
//   - 群聊：没有流式接口，攒完整段后按 2000 字符分片，最多 5 条被动回复；
//   - C2C：默认走 /stream_messages 原生流式，首帧失败自动退回普通分片。
//
// EngineEvent 由同步闭包产生，里面不能 await，所以网络请求都在本模块的 async
// 方法里完成；处理器每次收到 MessageDelta 调用一次 push。
//
// 被动回复的关键约束：同一个 msg_id 5 分钟内最多 5 条，msg_seq 必须递增。
// 流式本身占一条（seq=1），后续补发从 seq=2 开始。

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::api::{receipt_id, PostError, QqApi};
use super::proto::{IncomingMessage, Target};
use crate::channel::delivery::{self, Outcome, Target as DeliveryTarget};
use crate::engine::Engine;
use crate::file::{DesktopAttachment, DesktopAttachmentKind, DesktopDeliveryEvent};

/// 单条普通消息的字符上限。官方未公布统一值，社区普遍按 2000 保守分片
pub const TEXT_LIMIT: usize = 2000;
/// 同一个 msg_id 最多 5 条被动回复
pub const MAX_REPLIES: u32 = 5;
/// C2C 单次流式约 4096 字符上限，留 300 字符余量
pub const STREAM_LIMIT: usize = 3800;
/// 续帧节流。官方限 50 QPS，500ms 远低于上限，给网络抖动留足空间
const STREAM_THROTTLE: Duration = Duration::from_millis(500);
/// 首帧前至少攒这么多字符。逐字开流会先甩出「能…」这种碎片，
/// 短回复又根本来不及展示流式效果，不如直接走普通消息
const FIRST_STREAM_MIN_CHARS: usize = 24;
/// 兜底：首个 delta 后最多等这么久就开流，长回复不会因为字符数不够迟迟不动
const FIRST_STREAM_DELAY: Duration = Duration::from_millis(800);
/// 首帧之后至少间隔这么久再发结束帧，避免服务端流状态还没建好就收尾
const FINAL_FRAME_GAP: Duration = Duration::from_millis(300);
/// 提前 30 秒停止推流，避免临界失败。
const STREAM_MARGIN: Duration = Duration::from_secs(30);
/// 保留原先本地的五分钟保守回复窗口，从入站开始计时。
const PASSIVE_WINDOW: Duration = Duration::from_secs(300);
/// 官方 Node SDK 对 >= 5 MiB 的本地内容使用分片，本渠道只用直传。
const DIRECT_UPLOAD_LIMIT: u64 = 5 * 1024 * 1024;
/// 流式消息占用被动回复的第 1 条；续帧与结束帧必须复用同一个序号
const STREAM_SEQ: u32 = 1;
/// 首选的流式内容类型。Markdown 直接交给 QQ 渲染，避免用户看到裸的 `**`
const STREAM_CONTENT_TYPE: &str = "markdown";
/// 内容被截断时的提示
const TRUNCATED_SUFFIX: &str = "\n\n…（内容过长，已截断）";

#[derive(Debug, Clone, PartialEq, Eq)]
enum StreamState {
    /// 还没发过任何帧
    Idle,
    /// 已拿到 stream_msg_id，后续 index 递增
    Streaming { id: String, index: u32 },
    /// 已正常收尾
    Finished,
    /// 首帧失败，退回非流式
    Failed,
    /// 已推过帧但后续失败，不能重发全文，只能提示中断
    Broken,
}

struct ReplyBudget {
    deadline: Instant,
    used: u32,
}

pub(super) fn reply_deadline(received_at: Instant, timestamp: Option<&str>) -> Instant {
    // 网关补发旧消息时，不能为它重新开启完整窗口。缺时间戳则按本地入站时间。
    let age = timestamp
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .and_then(|sent| chrono::Utc::now().signed_duration_since(sent).to_std().ok())
        .unwrap_or_default();
    received_at + PASSIVE_WINDOW.saturating_sub(age)
}

impl ReplyBudget {
    fn new(deadline: Instant) -> Self {
        Self { deadline, used: 0 }
    }

    fn stream_window_closed(&self) -> bool {
        self.deadline.saturating_duration_since(Instant::now()) <= STREAM_MARGIN
    }

    fn remaining(&self) -> u32 {
        if Instant::now() < self.deadline {
            MAX_REPLIES - self.used
        } else {
            0
        }
    }

    fn take(&mut self) -> Option<u32> {
        if self.remaining() == 0 {
            return None;
        }
        self.used += 1;
        Some(self.used)
    }
}

pub struct QqOut {
    api: QqApi,
    target: Target,
    msg_id: String,
    stream_enabled: bool,
    text: String,
    /// Done.result.message 的兜底正文
    fallback: String,
    budget: ReplyBudget,
    attachment_target: Option<DeliveryTarget>,
    attachments: Vec<DesktopAttachment>,
    stream: StreamState,
    /// 当前流的内容类型。Markdown 被拒时会降为 text，后续帧必须保持一致
    stream_content_type: &'static str,
    last_push: Instant,
    /// 第一个正文增量到达的时间。首帧延迟按它算，不能用 QqOut 创建时间，
    /// 否则模型思考几秒后第一个 delta 会立刻触发开流
    first_delta_at: Option<Instant>,
    /// 流式已下发或送达未确认的字符数。断流只补发未尝试的尾部。
    sent_chars: usize,
    /// 是否实际向用户发出过内容
    sent_any: bool,
}

impl QqOut {
    pub fn new(
        api: QqApi,
        msg: &IncomingMessage,
        stream_enabled: bool,
        reply_attachments: bool,
        deadline: Instant,
    ) -> Self {
        Self {
            api,
            target: Target::new(msg.chat_type, msg.chat_id.clone()),
            msg_id: msg.message_id.clone(),
            stream_enabled,
            text: String::new(),
            fallback: String::new(),
            budget: ReplyBudget::new(deadline),
            attachment_target: msg.attachment_target(reply_attachments),
            attachments: Vec::new(),
            stream: StreamState::Idle,
            stream_content_type: STREAM_CONTENT_TYPE,
            last_push: Instant::now(),
            first_delta_at: None,
            sent_chars: 0,
            sent_any: false,
        }
    }

    /// 正文增量。C2C 流式会在这里节流推帧；群聊只累积。
    pub async fn push(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        self.text.push_str(delta);

        if !self.stream_enabled {
            return;
        }
        if self.first_delta_at.is_none() {
            self.first_delta_at = Some(Instant::now());
        }
        self.pump_stream(false).await;
    }

    pub fn set_done(&mut self, text: &str, delivery: Option<DesktopDeliveryEvent>) {
        self.fallback = text.to_owned();
        if self.attachment_target.is_some() {
            self.attachments = delivery.map_or_else(Vec::new, |event| event.metadata.attachments);
        }
    }

    /// 先结束流（若有），必要时留一条给正文，然后优先图片，最后补发正文尾部。
    pub async fn finish(mut self, engine: &Engine, error: Option<&str>) -> bool {
        if self.text.trim().is_empty() {
            self.text = std::mem::take(&mut self.fallback);
        }
        if let Some(e) = error {
            if self.text.trim().is_empty() {
                self.text = format!("处理出错了：{e}");
            } else {
                self.text.push_str(&format!("\n\n处理出错：{e}"));
            }
        }

        if matches!(self.stream, StreamState::Streaming { .. }) {
            let gap = FINAL_FRAME_GAP.saturating_sub(self.last_push.elapsed());
            if !gap.is_zero() {
                tokio::time::sleep(gap).await;
            }
            self.stream = if self.final_frame().await {
                StreamState::Finished
            } else {
                StreamState::Broken
            };
        }

        let mut rest: String = self.text.chars().skip(self.sent_chars).collect();
        if let Some(target) = self
            .attachment_target
            .take()
            .filter(|_| !self.attachments.is_empty())
        {
            // 已送达或未确认的流式首帧本身就是那条正文，不另占一条补尾。
            if self.budget.used == 0 && !rest.trim().is_empty() {
                let (first, tail) = split_first(&rest);
                self.send_text(&first).await;
                rest = tail;
            }
            let (failed, unknown) = self
                .send_attachments(engine, &target, error.is_none())
                .await;
            let notice = match (failed, unknown) {
                (true, true) => Some("（部分图片发送失败，另有图片未收到发送回执）"),
                (true, false) => Some("（有图片未能发送）"),
                (false, true) => Some("（有图片未收到发送回执）"),
                _ => None,
            };
            if let Some(notice) = notice {
                rest = format!("{notice}\n\n{rest}");
            }
        } else if rest.trim().is_empty() && self.budget.used == 0 {
            rest = "（这次没有产出内容）".to_owned();
        }

        self.send_chunks(&rest).await;
        self.sent_any
    }

    async fn send_attachments(
        &mut self,
        engine: &Engine,
        target: &DeliveryTarget,
        can_send: bool,
    ) -> (bool, bool) {
        let mut failed = false;
        let mut unknown = false;
        for item in std::mem::take(&mut self.attachments) {
            let outcome = if !can_send || self.budget.remaining() == 0 {
                delivery::fail(engine, target, &item.id)
            } else {
                let out = &mut *self;
                delivery::deliver(engine, target, &item.id, move |file, bytes| async move {
                    out.send_attachment(&file, &bytes).await
                })
                .await
            };
            match outcome {
                Outcome::Sent => self.sent_any = true,
                Outcome::Failed => failed = true,
                Outcome::Pending | Outcome::Unknown => unknown = true,
            }
        }
        (failed, unknown)
    }

    async fn send_attachment(&mut self, file: &DesktopAttachment, bytes: &[u8]) -> Outcome {
        if self.budget.remaining() == 0 || !valid_c2c_image(file, bytes) {
            return Outcome::Failed;
        }
        let upload = match self
            .api
            .upload_c2c_image(&self.target.chat_id, bytes, self.budget.deadline)
            .await
        {
            Ok(upload) => upload,
            Err(error) => {
                // 上传无回执也不会发消息（srv_send_msg=false），不扣回复额度。
                log::warn!(target: "qq", "QQ 图片上传失败（未发送）: {error:?}");
                return Outcome::Failed;
            }
        };
        if Instant::now() >= upload.send_deadline(self.budget.deadline) {
            return Outcome::Failed;
        }
        let Some(seq) = self.budget.take() else {
            return Outcome::Failed;
        };
        match self
            .api
            .send_c2c_image(
                &self.target.chat_id,
                &self.msg_id,
                seq,
                &upload,
                self.budget.deadline,
            )
            .await
        {
            Ok(()) => Outcome::Sent,
            Err(PostError::Unconfirmed) => {
                log::warn!(target: "qq", "QQ 图片已尝试发送但未收到回执 seq={seq}");
                Outcome::Unknown
            }
            Err(error) => {
                log::warn!(target: "qq", "QQ 图片发送未成功 seq={seq}: {error:?}");
                Outcome::Failed
            }
        }
    }

    /// 首帧是否值得开：攒够字符，或者第一个增量后已经等够时间
    fn ready_to_open_stream(&self) -> bool {
        self.text.chars().count() >= FIRST_STREAM_MIN_CHARS
            || self
                .first_delta_at
                .map(|t| t.elapsed() >= FIRST_STREAM_DELAY)
                .unwrap_or(false)
    }

    /// 尝试推流。`force` = 收尾/超长时跳过节流。
    async fn pump_stream(&mut self, force: bool) {
        if self.text.trim().is_empty() {
            return;
        }

        match self.stream.clone() {
            StreamState::Idle => {
                // 内容还太少、时间也太短：先攒着。短回复最终会走普通消息，
                // 既不会出现「能…」碎片，PC 端也能正常看到
                if !force && !self.ready_to_open_stream() {
                    return;
                }
                // 被动回复窗口快到了就别再开流，直接攒到结束走普通消息
                if self.budget.stream_window_closed() {
                    self.stream = StreamState::Failed;
                    return;
                }

                let content = take_chars(&self.text, STREAM_LIMIT);
                let mut result = self
                    .api
                    .stream_c2c(
                        &self.target.chat_id,
                        &stream_body(
                            &self.msg_id,
                            STREAM_SEQ,
                            self.stream_content_type,
                            1,
                            0,
                            &content,
                            None,
                        ),
                        self.budget.deadline,
                    )
                    .await;

                // 仅明确拒绝时才允许同序号退回纯文本流式。
                if matches!(result, Err(PostError::Rejected { .. })) {
                    self.stream_content_type = "text";
                    result = self
                        .api
                        .stream_c2c(
                            &self.target.chat_id,
                            &stream_body(
                                &self.msg_id,
                                STREAM_SEQ,
                                self.stream_content_type,
                                1,
                                0,
                                &content,
                                None,
                            ),
                            self.budget.deadline,
                        )
                        .await;
                }
                match result.and_then(|resp| receipt_id(&resp).map(str::to_owned)) {
                    Ok(id) => {
                        self.budget.used = STREAM_SEQ;
                        self.sent_any = true;
                        self.sent_chars = content.chars().count();
                        self.last_push = Instant::now();
                        self.stream = StreamState::Streaming { id, index: 1 };
                        if self.text.chars().count() > STREAM_LIMIT {
                            self.finish_stream_at_limit().await;
                        }
                    }
                    Err(PostError::Unconfirmed) => {
                        self.budget.used = STREAM_SEQ;
                        self.sent_chars = content.chars().count();
                        self.stream = StreamState::Broken;
                        log::warn!(target: "qq", "C2C 流式首帧未获回执，不重发已尝试内容");
                    }
                    Err(error) => {
                        log::warn!(target: "qq", "C2C 流式首帧未发送，退回非流式: {error:?}");
                        self.stream = StreamState::Failed;
                    }
                }
            }
            StreamState::Streaming { id, index } => {
                if !force && self.last_push.elapsed() < STREAM_THROTTLE {
                    return;
                }
                if self.budget.stream_window_closed() {
                    self.finish_stream_at_limit().await;
                    return;
                }

                if self.text.chars().count() > STREAM_LIMIT {
                    self.finish_stream_at_limit().await;
                    return;
                }

                let content = self.text.clone();
                match self
                    .api
                    .stream_c2c(
                        &self.target.chat_id,
                        &stream_body(
                            &self.msg_id,
                            STREAM_SEQ,
                            self.stream_content_type,
                            1,
                            index,
                            &content,
                            Some(&id),
                        ),
                        self.budget.deadline,
                    )
                    .await
                {
                    Ok(_) => {
                        self.sent_chars = content.chars().count();
                        self.last_push = Instant::now();
                        self.stream = StreamState::Streaming {
                            id,
                            index: index + 1,
                        };
                    }
                    Err(PostError::Unconfirmed) => {
                        self.sent_chars = content.chars().count();
                        self.stream = StreamState::Broken;
                        log::warn!(target: "qq", "C2C 流式续帧无回执，不重发已尝试内容");
                    }
                    Err(error) => {
                        log::warn!(target: "qq", "C2C 流式续帧失败: {error:?}");
                        self.finish_stream_at_limit().await;
                    }
                }
            }
            StreamState::Finished | StreamState::Failed | StreamState::Broken => {}
        }
    }

    /// 超过流式上限或临近超时：用截断内容收尾，余下部分记下来最后补发
    async fn finish_stream_at_limit(&mut self) {
        self.stream = if self.final_frame().await {
            StreamState::Finished
        } else {
            StreamState::Broken
        };
    }

    /// 发送 input_state=10 的最终帧
    async fn final_frame(&mut self) -> bool {
        let StreamState::Streaming { id, index } = self.stream.clone() else {
            return false;
        };

        let content = take_chars(&self.text, STREAM_LIMIT);
        let body = stream_body(
            &self.msg_id,
            STREAM_SEQ,
            self.stream_content_type,
            10,
            index,
            &content,
            Some(&id),
        );
        match self
            .api
            .stream_c2c(&self.target.chat_id, &body, self.budget.deadline)
            .await
        {
            Ok(_) => {
                self.sent_chars = content.chars().count();
                true
            }
            Err(error) => {
                if error == PostError::Unconfirmed {
                    self.sent_chars = content.chars().count();
                }
                log::warn!(target: "qq", "C2C 流式收尾未确认: {error:?}");
                false
            }
        }
    }

    async fn send_chunks(&mut self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        let remaining = self.budget.remaining();
        if remaining == 0 {
            log::warn!(target: "qq", "被动回复额度或期限已用完，剩余内容未发送");
            return;
        }
        let (chunks, _) = split_text(text, TEXT_LIMIT, remaining as usize);
        for chunk in chunks {
            if !self.send_text(&chunk).await {
                break;
            }
        }
    }

    async fn send_text(&mut self, text: &str) -> bool {
        let Some(seq) = self.budget.take() else {
            return false;
        };
        match self
            .api
            .passive_text(&self.target, text, &self.msg_id, seq, self.budget.deadline)
            .await
        {
            Ok(()) => {
                self.sent_any = true;
                true
            }
            Err(error) => {
                log::warn!(target: "qq", "QQ 正文发送未确认 seq={seq}: {error:?}");
                false
            }
        }
    }
}

fn valid_c2c_image(file: &DesktopAttachment, bytes: &[u8]) -> bool {
    file.kind == DesktopAttachmentKind::Image
        && file.size == bytes.len() as u64
        && (1..DIRECT_UPLOAD_LIMIT).contains(&file.size)
        && matches!(file.mime.as_str(), "image/png" | "image/jpeg")
        && infer::get(bytes).is_some_and(|format| format.mime_type() == file.mime.as_str())
}

/// 先留一条正文但不剪掉尾部；尚有额度时可在图片后补发。
fn split_first(text: &str) -> (String, String) {
    let text = text.trim();
    let window = take_chars(text, TEXT_LIMIT);
    let cut = if window.len() < text.len() {
        find_boundary(&window)
            .filter(|cut| *cut >= window.len() / 2)
            .unwrap_or(window.len())
    } else {
        window.len()
    };
    (text[..cut].trim().to_owned(), text[cut..].to_owned())
}

/// 构造 stream_messages 请求体。
///
/// 每一帧都要带同一个 `msg_id` + `msg_seq`：这是被动回复的锚点，也是服务端把
/// 多帧归到同一条流上的依据。只带 `stream_msg_id` 不带锚点时，首帧能成功，
/// 但续帧会被服务端判成无主请求并返回 500（50015001 系统繁忙）。
/// 首帧不传 `stream_msg_id`；续帧/结束帧必须传。内容用 replace 语义，传当前全文。
fn stream_body(
    msg_id: &str,
    msg_seq: u32,
    content_type: &str,
    input_state: u32,
    index: u32,
    content: &str,
    stream_msg_id: Option<&str>,
) -> Value {
    let mut body = json!({
        "input_state": input_state,
        "input_mode": "replace",
        "index": index,
        "content_type": content_type,
        "content_raw": content,
    });

    if !msg_id.is_empty() {
        body["msg_id"] = Value::String(msg_id.to_string());
        body["msg_seq"] = Value::Number(msg_seq.into());
    }
    if let Some(id) = stream_msg_id {
        body["stream_msg_id"] = Value::String(id.to_string());
    }
    body
}

/// 按字符（而非字节）截断
fn take_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// 文本分片。
///
/// 优先在段落、换行、空格处切；边界太靠前（不到半片）就宁可硬切，避免产出
/// 一堆很短的碎片。返回 (分片, 是否因超过 max_chunks 而截断)。
pub fn split_text(text: &str, limit: usize, max_chunks: usize) -> (Vec<String>, bool) {
    let text = text.trim();
    if text.is_empty() || max_chunks == 0 || limit == 0 {
        return (Vec::new(), false);
    }

    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut start = 0usize;

    while start < chars.len() && out.len() < max_chunks {
        let remaining = chars.len() - start;
        if remaining <= limit {
            let chunk: String = chars[start..].iter().collect();
            push_trimmed(&mut out, chunk);
            start = chars.len();
            break;
        }

        let window: String = chars[start..start + limit].iter().collect();
        let boundary = find_boundary(&window).filter(|cut| *cut >= window.len() / 2);
        let cut = boundary.unwrap_or(window.len());
        let consumed_chars = window[..cut].chars().count().max(1);
        let chunk: String = chars[start..start + consumed_chars].iter().collect();
        push_trimmed(&mut out, chunk);
        start += consumed_chars;
    }

    let truncated = start < chars.len();
    if truncated {
        if let Some(last) = out.last_mut() {
            let keep = limit.saturating_sub(TRUNCATED_SUFFIX.chars().count());
            let mut s: String = last.chars().take(keep).collect();
            s.push_str(TRUNCATED_SUFFIX);
            *last = s;
        }
    }
    (out, truncated)
}

/// 在窗口里找最后一个自然边界，返回字节下标
fn find_boundary(window: &str) -> Option<usize> {
    window
        .rfind("\n\n")
        .map(|i| i + 2)
        .or_else(|| window.rfind('\n').map(|i| i + 1))
        .or_else(|| window.rfind(' ').map(|i| i + 1))
}

fn push_trimmed(out: &mut Vec<String>, chunk: String) {
    let trimmed = chunk.trim();
    if !trimmed.is_empty() {
        out.push(trimmed.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passive_budget_counts_every_send_and_rejects_expired_anchors() {
        let now = Instant::now();
        let mut budget = ReplyBudget::new(reply_deadline(now, None));
        assert!(!budget.stream_window_closed());
        assert_eq!(
            (0..5).map(|_| budget.take()).collect::<Vec<_>>(),
            vec![Some(1), Some(2), Some(3), Some(4), Some(5)]
        );
        assert_eq!(budget.take(), None);
        let mut stale = ReplyBudget::new(reply_deadline(now, Some("2001-01-01T00:00:00Z")));
        assert!(stale.stream_window_closed());
        assert_eq!(stale.take(), None);
    }

    #[test]
    fn first_chunk_leaves_long_text_for_after_images() {
        let text = format!("{}\n\n{}", "甲".repeat(1500), "乙".repeat(4000));
        let (first, tail) = split_first(&text);
        assert_eq!(first, "甲".repeat(1500));
        assert_eq!(tail, "乙".repeat(4000));
        assert!(split_first(" \n ").0.is_empty());
    }

    #[tokio::test]
    async fn upload_rejection_does_not_consume_sequence_but_media_attempts_do() {
        use std::sync::Arc;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let http = reqwest::Client::new();
        let token = Arc::new(super::super::token::TokenProvider::new(
            http.clone(),
            &format!("{base}/token"),
            "app",
            "secret",
        ));
        let msg = super::super::proto::parse_message(
            super::super::proto::C2C_MESSAGE_CREATE,
            &json!({"id": "ROBOT1.0_+a/b=", "author": {"user_openid": "U1"}}),
        )
        .unwrap();
        let mut out = QqOut::new(
            QqApi::new(http, &base, token),
            &msg,
            false,
            true,
            Instant::now() + Duration::from_secs(10),
        );
        let server = tokio::spawn(async move {
            let file = json!({"file_type": 1, "file_data": "iVBORw0KGgo=", "srv_send_msg": false});
            let media = |seq| {
                json!({"msg_type": 7, "msg_id": "ROBOT1.0_+a/b=", "msg_seq": seq,
                "content": " ", "media": {"file_info": "opaque"}})
            };
            let uploaded = json!({"file_info": "opaque", "ttl": 0});
            for (path, body, status, response) in [
                (
                    "/token",
                    json!({"appId": "app", "clientSecret": "secret"}),
                    200,
                    json!({"access_token": "token"}),
                ),
                (
                    "/v2/users/U1/messages",
                    json!({"msg_type": 2, "msg_id": "ROBOT1.0_+a/b=", "msg_seq": 1,
                    "markdown": {"content": "正文"}}),
                    200,
                    json!({"id": "text"}),
                ),
                ("/v2/users/U1/files", file.clone(), 400, json!({"code": 1})),
                ("/v2/users/U1/files", file.clone(), 200, uploaded.clone()),
                (
                    "/v2/users/U1/messages",
                    media(2),
                    400,
                    json!({"code": 304082}),
                ),
                ("/v2/users/U1/files", file.clone(), 200, uploaded.clone()),
                ("/v2/users/U1/messages", media(3), 200, json!({})),
                ("/v2/users/U1/files", file, 200, uploaded),
                (
                    "/v2/users/U1/messages",
                    media(4),
                    200,
                    json!({"id": "media"}),
                ),
            ] {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert!(line.starts_with(&format!("POST {path} ")), "{line}");
                let mut body_len = None;
                loop {
                    line.clear();
                    assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':') {
                        if key.eq_ignore_ascii_case("content-length") {
                            body_len = Some(value.trim().parse().unwrap());
                        }
                    }
                }
                let mut bytes = vec![0; body_len.unwrap()];
                stream.read_exact(&mut bytes).await.unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), body);
                let response = response.to_string();
                stream.get_mut().write_all(format!(
                    "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len(),
                ).as_bytes()).await.unwrap();
            }
        });
        let png = b"\x89PNG\r\n\x1a\n";
        let file = DesktopAttachment {
            id: "test".into(),
            name: "test.png".into(),
            mime: "image/png".into(),
            size: png.len() as u64,
            kind: DesktopAttachmentKind::Image,
            caption: None,
        };
        assert!(out.send_text("正文").await);
        assert_eq!(out.send_attachment(&file, png).await, Outcome::Failed);
        assert_eq!(out.budget.used, 1);
        assert_eq!(out.send_attachment(&file, png).await, Outcome::Failed);
        assert_eq!(out.send_attachment(&file, png).await, Outcome::Unknown);
        assert_eq!(out.send_attachment(&file, png).await, Outcome::Sent);
        assert_eq!(out.budget.remaining(), 1);
        server.await.unwrap();
    }

    #[test]
    fn short_text_is_one_chunk() {
        let (chunks, truncated) = split_text("你好", TEXT_LIMIT, 5);
        assert_eq!(chunks, vec!["你好"]);
        assert!(!truncated);
    }

    #[test]
    fn splits_at_paragraph_boundary() {
        let text = format!("{}\n\n{}", "a".repeat(1500), "b".repeat(1500));
        let (chunks, truncated) = split_text(&text, TEXT_LIMIT, 5);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], "a".repeat(1500));
        assert_eq!(chunks[1], "b".repeat(1500));
        assert!(!truncated);
    }

    #[test]
    fn unicode_is_not_split_mid_character() {
        let text = "中".repeat(4500);
        let (chunks, truncated) = split_text(&text, TEXT_LIMIT, 5);
        assert!(chunks.iter().all(|c| c.chars().all(|ch| ch == '中')));
        assert_eq!(
            chunks.iter().map(|c| c.chars().count()).sum::<usize>(),
            4500
        );
        assert!(!truncated);
    }

    #[test]
    fn caps_at_max_chunks_and_marks_truncated() {
        let text = "x".repeat(TEXT_LIMIT * 8);
        let (chunks, truncated) = split_text(&text, TEXT_LIMIT, 5);
        assert_eq!(chunks.len(), 5);
        assert!(truncated);
        assert!(chunks.last().unwrap().ends_with("已截断）"));
    }

    #[test]
    fn first_stream_frame_has_msg_id_but_no_stream_id() {
        let body = stream_body("M1", 1, "markdown", 1, 0, "hi", None);
        assert_eq!(body["msg_id"], "M1");
        assert_eq!(body["msg_seq"], 1);
        assert_eq!(body["content_type"], "markdown");
        assert_eq!(body["input_state"], 1);
        assert_eq!(body["index"], 0);
        assert!(body.get("stream_msg_id").is_none());
        assert_eq!(body["input_mode"], "replace");
        assert_eq!(body["content_raw"], "hi");
    }

    #[test]
    fn continuation_and_end_frames_carry_stream_id() {
        let body = stream_body("M1", 1, "markdown", 10, 3, "hi", Some("S1"));
        assert_eq!(body["stream_msg_id"], "S1");
        assert_eq!(body["content_type"], "markdown");
        assert_eq!(body["input_state"], 10);
        assert_eq!(body["index"], 3);
        // 续帧必须继续带同一个锚点，否则服务端会返回 50015001
        assert_eq!(body["msg_id"], "M1");
        assert_eq!(body["msg_seq"], 1);
    }
}
