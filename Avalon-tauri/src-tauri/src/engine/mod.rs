// Engine 编排层模块
//
// 职责：组装系统提示词、驱动 ReAct 双层循环、发射中间事件、编排工具调用与会话持久化。
// Engine struct 聚合依赖（config/llm/prompt/tools/session），放 Arc<Engine> 进 Tauri State，
// 消息网关、渠道和会话控制共享同一引擎与全局单写者队列。
// 依赖反转：engine 依赖 tool/session 的 trait，不 import 具体实现。

#![allow(dead_code)]

pub mod events;
pub mod history;
pub mod react;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tokio::sync::watch;

use crate::channel::contact::ContactStore;
use crate::config::ConfigStore;
use crate::heart::{EventLevel, Heart, HeartEventKind};
use crate::llm::LlmState;
use crate::prompt::PromptAssembler;
use crate::session::{
    ContextUsage, LoadHistoryResult, MessageOrigin, MessageSource, SessionData, SessionMeta,
    SessionStore, TrustLevel,
};
use crate::tool::ToolRegistry;
use crate::usage::UsageStore;
use crate::vector::{RebuildProgress, RebuildStats};
use crate::vision::{ChatAttachment, VisionService};

pub use events::{EngineEvent, ToolExecutionStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    Completed,
    Stopped,
}

/// 在可中止的等待点竞争停止信号。已启动的工具不经过这里。
async fn until_stopped<T>(
    stop: &mut watch::Receiver<bool>,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = stop.wait_for(|stopped| *stopped) => None,
        result = work => Some(result),
    }
}

/// 取到写许可后才复核本次委托。false 表示委托已撤销，错误表示无法核验。
pub(crate) type StartCheck<'a> = Option<&'a (dyn Fn() -> Result<bool> + Sync)>;

/// 一次用户输入。
///
/// 输入只承载正文和文件。身份统一取自 RunContext，临时提示只随本次模型请求发送。
pub struct UserInput<'a> {
    /// 发给模型的正文，可含仅本轮有效的来源提示
    pub for_model: &'a str,
    /// 落盘保存的原文
    pub for_history: &'a str,
    /// 本轮图片附件（只含后端相对路径）。由 VisionService 转成图片字节或观察文本
    pub attachments: Vec<ChatAttachment>,
    /// 桌面用户选中用于本轮交付的上传文件。
    pub delivery_files: Vec<String>,
    /// 桌面本次明确确认的图片接收方身份，不写入会话。
    pub image_acknowledgements: Vec<String>,
}

impl<'a> UserInput<'a> {
    /// 桌面端等无渠道来源的输入：模型看到的与落盘的一致
    pub fn plain(text: &'a str) -> Self {
        Self {
            for_model: text,
            for_history: text,
            attachments: Vec::new(),
            delivery_files: Vec::new(),
            image_acknowledgements: Vec::new(),
        }
    }
}

/// 保守限制未投递计划的生命周期。QQ 还沿用发送器基于入站消息的本地窗口。
fn delivery_is_fresh(origin: &MessageOrigin) -> bool {
    delivery_is_fresh_at(origin, chrono::Utc::now().timestamp())
}

fn delivery_is_fresh_at(origin: &MessageOrigin, now: i64) -> bool {
    origin
        .extra
        .get("channel_delivery_at")
        .and_then(serde_json::Value::as_i64)
        .is_some_and(|time| (0..300).contains(&now.saturating_sub(time)))
}

/// 本次 run 的回复目标。仅由触发方持有，engine 不决定消息发往哪个渠道。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "channel", rename_all = "lowercase")]
pub enum ReplyTarget {
    Desktop,
    Feishu {
        chat_id: String,
        message_id: Option<String>,
    },
    Qq {
        chat_id: String,
        msg_idx: Option<String>,
        message_id: Option<String>,
    },
    Wecom {
        bot_id: String,
        chat_type: String,
        chat_id: String,
        message_id: String,
    },
    /// 定时任务等不自动回复；需要通知时由任务配置主动投递
    None,
}

/// 一次 ReAct 执行的上下文（不是会话身份）。
#[derive(Debug, Clone, Serialize)]
pub struct RunContext {
    pub run_id: String,
    pub origin: MessageOrigin,
    pub reply: ReplyTarget,
    /// 仅桌面 IPC 绑定界面确认的会话；渠道仍共享当前 main。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_session_id: Option<String>,
}

impl RunContext {
    pub fn new(run_id: impl Into<String>, origin: MessageOrigin, reply: ReplyTarget) -> Self {
        Self {
            run_id: run_id.into(),
            origin,
            reply,
            expected_session_id: None,
        }
    }

    pub fn desktop(run_id: impl Into<String>) -> Self {
        Self::new(run_id, MessageOrigin::desktop_owner(), ReplyTarget::Desktop)
    }

    fn resolved_origin(&self, contacts: &ContactStore) -> MessageOrigin {
        let mut origin = react::resolve_origin(self.origin.clone(), contacts);
        origin.run_id = Some(self.run_id.clone());
        origin
    }

    /// 排队前后按当前绑定和名单复核，回复必须指向原机器人、会话和回调消息。
    fn check_wecom_authorized(&self, config: &ConfigStore, contacts: &ContactStore) -> Result<()> {
        if self.origin.source != MessageSource::Wecom {
            return Ok(());
        }
        let cfg = config.get();
        let origin = self.resolved_origin(contacts);
        anyhow::ensure!(
            matches!(&self.reply, ReplyTarget::Wecom { bot_id, chat_type, chat_id, message_id }
            if bot_id == &cfg.wecom.bot_id && Some(bot_id) == origin.bot_id.as_ref()
                && (self.origin.trust != TrustLevel::Owner || origin.trust == TrustLevel::Owner)
                && Some(chat_type) == origin.chat_type.as_ref() && Some(chat_id) == origin.chat_id.as_ref()
                && !message_id.trim().is_empty() && Some(message_id) == origin.message_id.as_ref()
                && origin.sender_id.as_deref().is_some_and(|user| crate::channel::wecom::allowed(
                    &cfg.wecom, chat_type, chat_id, user))),
            "企微本轮授权已失效，请检查当前机器人和会话路由"
        );
        Ok(())
    }

    /// 队列优先级：桌面 > 主人私聊 > 群聊 > 定时任务
    pub fn priority(&self) -> u8 {
        match self.origin.source {
            MessageSource::Desktop => 0,
            MessageSource::Task => 3,
            _ => {
                let group = self
                    .origin
                    .chat_type
                    .as_deref()
                    .map(|t| t.eq_ignore_ascii_case("group"))
                    .unwrap_or(false);
                if group || self.origin.trust != TrustLevel::Owner {
                    2
                } else {
                    1
                }
            }
        }
    }
}

/// 广播给前端的事件包装：桌面统一时间线按 run_id 归组，并区分来源。
#[derive(Debug, Clone, Serialize)]
pub struct SessionEvent {
    pub run_id: String,
    pub origin: MessageOrigin,
    pub event: EngineEvent,
}

/// 全局单写者队列。
///
/// 所有 run（桌面 / 飞书 / QQ / 定时任务）排队串行执行；同优先级 FIFO，
/// 数值越小优先级越高。控制操作通过 `pending_count()` 判断是否可以执行。
struct RunQueue {
    inner: Mutex<QueueInner>,
    notify: tokio::sync::Notify,
}

struct QueueInner {
    next_ticket: u64,
    running: bool,
    waiting: BTreeMap<(u8, u64), ()>,
}

struct RunPermit {
    queue: Arc<RunQueue>,
}

impl Drop for RunPermit {
    fn drop(&mut self) {
        let mut inner = self.queue.inner.lock().unwrap();
        inner.running = false;
        drop(inner);
        // 必须唤醒全部等待者：只唤醒一个的话，被唤醒者未必是新的队首
        // （高优先级后插入），它会重新睡下，队列此后无人唤醒，全局卡死。
        self.queue.notify.notify_waiters();
    }
}

/// 排队 ticket 的守卫：等待中的 future 被 drop（任务 abort / select 取消）时，
/// 从等待队列移除自己，否则幽灵 ticket 会永久占据队首。
struct WaitTicket<'a> {
    queue: &'a RunQueue,
    key: Option<(u8, u64)>,
}

impl Drop for WaitTicket<'_> {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else { return };
        let mut inner = self.queue.inner.lock().unwrap();
        let removed = inner.waiting.remove(&key).is_some();
        drop(inner);
        if removed {
            self.queue.notify.notify_waiters();
        }
    }
}

impl RunQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(QueueInner {
                next_ticket: 0,
                running: false,
                waiting: BTreeMap::new(),
            }),
            notify: tokio::sync::Notify::new(),
        })
    }

    async fn acquire(self: &Arc<Self>, priority: u8) -> RunPermit {
        let key = {
            let mut inner = self.inner.lock().unwrap();
            let key = (priority, inner.next_ticket);
            inner.next_ticket += 1;
            inner.waiting.insert(key, ());
            key
        };

        let mut ticket = WaitTicket {
            queue: self,
            key: Some(key),
        };

        loop {
            let notified = self.notify.notified();
            let mut notified = std::pin::pin!(notified);
            // 先注册等待者再检查状态：notify_waiters 不保存许可，检查后才注册会丢唤醒
            let _ = notified.as_mut().enable();
            {
                let mut inner = self.inner.lock().unwrap();
                let first = inner.waiting.keys().next().copied();
                if !inner.running && first == Some(key) {
                    inner.waiting.remove(&key);
                    inner.running = true;
                    ticket.key = None; // 正常获得执行权：守卫退出时不再摘 ticket
                    return RunPermit {
                        queue: self.clone(),
                    };
                }
            }
            notified.await;
        }
    }

    /// 正在执行 + 排队中的数量
    fn pending_count(&self) -> usize {
        let inner = self.inner.lock().unwrap();
        inner.waiting.len() + usize::from(inner.running)
    }

    fn is_running(&self) -> bool {
        self.inner.lock().unwrap().running
    }
}

/// ReAct 编排引擎与跨用户轮次的运行时状态。
pub struct Engine {
    config: ConfigStore,
    llm: LlmState,
    prompt: Arc<PromptAssembler>,
    tools: Arc<dyn ToolRegistry>,
    session: Arc<dyn SessionStore>,
    history_projection: Mutex<react::history_projection::HistoryProjection>,
    usage: Arc<UsageStore>,
    vision: Arc<VisionService>,
    /// 渠道通讯录。工具上下文靠它判断当前发言人是否主人
    contacts: Arc<ContactStore>,
    /// 全局单写者队列
    queue: Arc<RunQueue>,
    /// 按 run_id 唤醒可取消的等待（排队、模型请求）。
    cancels: Mutex<BTreeMap<String, watch::Sender<bool>>>,
    /// 正在执行 / 排队中的 run 来源，供桌面展示
    active: Mutex<BTreeMap<String, RunContext>>,
    /// Tauri AppHandle；setup 阶段注入，用于广播 session-event
    app: Mutex<Option<AppHandle>>,
    /// 心脏句柄；setup 阶段注入。只发低频事件，流式 delta 不经过它
    heart: Mutex<Option<Arc<Heart>>>,
}

impl Engine {
    #[allow(clippy::too_many_arguments)] // 装配入口，依赖按类型注入，打包无收益
    pub fn new(
        config: ConfigStore,
        llm: LlmState,
        prompt: Arc<PromptAssembler>,
        tools: Arc<dyn ToolRegistry>,
        session: Arc<dyn SessionStore>,
        usage: Arc<UsageStore>,
        vision: Arc<VisionService>,
        contacts: Arc<ContactStore>,
    ) -> Self {
        Self {
            config,
            llm,
            prompt,
            tools,
            session,
            history_projection: Mutex::default(),
            usage,
            vision,
            contacts,
            queue: RunQueue::new(),
            cancels: Mutex::new(BTreeMap::new()),
            active: Mutex::new(BTreeMap::new()),
            app: Mutex::new(None),
            heart: Mutex::new(None),
        }
    }

    /// setup 阶段注入 AppHandle，之后每次 run 的事件都会广播到前端。
    pub fn attach_app(&self, app: AppHandle) {
        *self.app.lock().unwrap() = Some(app);
    }

    /// setup 阶段注入心脏；之后 run 生命周期与工具调用会以低频事件进入 Heart。
    pub fn attach_heart(&self, heart: Arc<Heart>) {
        *self.heart.lock().unwrap() = Some(heart);
    }

    fn heart(&self) -> Option<Arc<Heart>> {
        self.heart.lock().unwrap().clone()
    }

    pub(crate) fn inbound_store(&self) -> crate::channel::common::inbound::InboundStore {
        self.config.inbound_store()
    }

    /// 外部生命周期停止只发协作信号，始终等待原运行完成保存和队列清理。
    pub(crate) async fn run_with_input_cancelled(
        &self,
        input: UserInput<'_>,
        run: RunContext,
        mut cancel: watch::Receiver<bool>,
        on_event: impl FnMut(EngineEvent) + Send,
    ) -> Result<RunOutcome> {
        self.run_main(input, run, on_event, Some(&mut cancel), None)
            .await
    }

    /// 渠道送达未确认时向桌面和 Heart 发布公开提醒，消息由渠道先行脱敏。
    pub(crate) fn report_channel_delivery(&self, run_id: &str, channel: &str, message: &str) {
        if let Some(heart) = self.heart() {
            heart.publish(
                EventLevel::Error,
                Some(run_id.to_owned()),
                HeartEventKind::Error { scope: "channel.delivery".into(), message: message.to_owned() },
            );
        }
        self.emit("channel-delivery-warning", serde_json::json!({
            "run_id": run_id, "channel": channel, "message": message,
        }));
    }

    /// 文件存储句柄。渠道层下载图片后需要落盘，复用视觉服务持有的同一个 FileStore
    pub(crate) fn file_store(&self) -> &crate::file::FileStore {
        self.vision.file_store()
    }

    /// 生成一个全局唯一 run_id（时间戳 + 进程内自增，避免同一毫秒冲突）
    pub fn new_run_id(prefix: &str) -> String {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        format!(
            "{prefix}_{}_{n}",
            chrono::Local::now().format("%Y%m%d%H%M%S%3f")
        )
    }

    #[cfg(test)]
    pub(crate) async fn run_with_input(
        &self,
        input: UserInput<'_>,
        run: RunContext,
        on_event: impl FnMut(EngineEvent) + Send,
    ) -> Result<RunOutcome> {
        self.run_main(input, run, on_event, None, None).await
    }

    /// 所有主会话运行共用登记、取消、排队和收尾路径。
    pub(crate) async fn run_main(
        &self,
        input: UserInput<'_>,
        run: RunContext,
        on_event: impl FnMut(EngineEvent) + Send,
        external: Option<&mut watch::Receiver<bool>>,
        can_start: StartCheck<'_>,
    ) -> Result<RunOutcome> {
        let run_id = run.run_id.clone();
        let source = source_label(run.origin.source);
        let started = std::time::Instant::now();
        let (stop, cancel) = watch::channel(false);
        {
            let mut cancels = self.cancels.lock().unwrap();
            if cancels.contains_key(&run_id) {
                anyhow::bail!("请求 {run_id} 已经在执行或排队");
            }
            cancels.insert(run_id.clone(), stop);
        }
        self.active
            .lock()
            .unwrap()
            .insert(run_id.clone(), run.clone());

        if let Some(heart) = self.heart() {
            heart.note_activity("engine");
            heart.publish(
                EventLevel::Info,
                Some(run_id.clone()),
                HeartEventKind::RunQueued {
                    run_id: run_id.clone(),
                    source: source.to_string(),
                },
            );
            // 排队中的 run 也体现在 active_runs，立即刷新一次快照
            heart.refresh_vitals();
        }

        // ReAct future 包含较大的模型/工具状态；两个入口共用堆上的同一份执行。
        let mut execute = Box::pin(self.execute(input, &run, cancel, can_start, on_event));
        let result = if let Some(external) = external {
            // 本轮已完成登记，外部取消不会在 stop sender 尚未注册时丢失。
            tokio::select! {
                biased;
                _ = async { let _ = external.wait_for(|stopped| *stopped).await; } => {
                    self.stop_chat(&run_id);
                    execute.await
                }
                result = &mut execute => result,
            }
        } else {
            execute.await
        };

        self.cancels.lock().unwrap().remove(&run_id);
        self.active.lock().unwrap().remove(&run_id);
        self.emit("session-updated", serde_json::json!({ "run_id": run_id }));

        let completed = matches!(result, Ok(RunOutcome::Completed));
        let stopped = matches!(result, Ok(RunOutcome::Stopped));
        // 心跳侧的收尾：完成事件、忙碌状态与会话用量。
        if let Some(heart) = self.heart() {
            heart.publish(
                if result.is_ok() {
                    EventLevel::Info
                } else {
                    EventLevel::Warn
                },
                Some(run_id.clone()),
                HeartEventKind::RunFinished {
                    run_id: run_id.clone(),
                    source: source.to_string(),
                    ok: completed,
                    stopped,
                    duration_ms: started.elapsed().as_millis() as u64,
                },
            );
            heart.set_busy(self.queue.pending_count() > 0);
            // busy 未变时 set_busy 不会刷新，这里补一次，让 active_runs 立即反映收尾
            heart.refresh_vitals();

            // 发布当前会话用量，供状态面板展示。
            if let Ok(usage) = self.get_context_usage() {
                if let Ok(value) = serde_json::to_value(usage) {
                    heart.push_state("session", value);
                }
            }
        }

        result
    }

    async fn execute(
        &self,
        input: UserInput<'_>,
        run: &RunContext,
        mut cancel: watch::Receiver<bool>,
        can_start: StartCheck<'_>,
        on_event: impl FnMut(EngineEvent) + Send,
    ) -> Result<RunOutcome> {
        let mut on_event = on_event;
        let app = self.app.lock().unwrap().clone();
        let run_id = run.run_id.clone();
        let origin = run.origin.clone();
        let heart = self.heart();

        let mut emit = move |event: EngineEvent| {
            // 旁路到 Heart：只映射低频的最终结果/错误，流式 delta 保持原路
            if let Some(heart) = &heart {
                match &event {
                    EngineEvent::ToolResult {
                        id,
                        tool_name,
                        success,
                        duration_ms: Some(duration_ms),
                        ..
                    } if !id.is_empty() => {
                        heart.publish(
                            if *success {
                                EventLevel::Info
                            } else {
                                EventLevel::Warn
                            },
                            Some(run_id.clone()),
                            HeartEventKind::ToolInvoked {
                                run_id: run_id.clone(),
                                tool_call_id: id.clone(),
                                tool: tool_name.clone(),
                                ok: *success,
                                duration_ms: *duration_ms,
                            },
                        );
                    }
                    EngineEvent::Error { code, message } => {
                        heart.publish(
                            EventLevel::Error,
                            Some(run_id.clone()),
                            HeartEventKind::Error {
                                scope: format!("engine.{code}"),
                                message: message.clone(),
                            },
                        );
                    }
                    _ => {}
                }
            }

            if let Some(app) = &app {
                let payload = SessionEvent {
                    run_id: run_id.clone(),
                    origin: origin.clone(),
                    event: event.clone(),
                };
                if let Err(e) = app.emit("session-event", payload) {
                    log::warn!(target: "engine", "广播 session-event 失败: {e}");
                }
            }
            on_event(event);
        };

        run.check_wecom_authorized(&self.config, &self.contacts)?;
        let mut queued = run.clone();
        queued.origin = run.resolved_origin(&self.contacts);
        let (_permit, stopped) =
            match until_stopped(&mut cancel, self.queue.acquire(queued.priority())).await {
                Some(permit) => (permit, false),
                None => {
                    // 原等待票据已移除。先告知前端，再经单写者队列补记停止历史。
                    emit(EngineEvent::Stopped);
                    (self.queue.acquire(0).await, true)
                }
            };

        // 初始化和正式执行都可能排队。已撤销的委托不进入 ReAct，也不补记主会话。
        if let Some(check) = can_start {
            if !check()? {
                return Ok(RunOutcome::Stopped);
            }
        }
        self.config.ensure_ready()?;
        self.check_expected_session(run)?;
        run.check_wecom_authorized(&self.config, &self.contacts)?;
        if stopped {
            let origin = run.resolved_origin(&self.contacts);
            return react::save_stopped_input(&input, &origin, &self.vision, self.session.as_ref());
        }

        if let Some(heart) = self.heart() {
            heart.set_busy(true);
            heart.note_activity("engine.run");
            heart.publish(
                EventLevel::Info,
                Some(run.run_id.clone()),
                HeartEventKind::RunStarted {
                    run_id: run.run_id.clone(),
                    source: source_label(run.origin.source).to_string(),
                },
            );
        }

        react::run_loop(
            input,
            run,
            &self.config,
            &self.llm,
            self.prompt.as_ref(),
            self.tools.as_ref(),
            self.session.as_ref(),
            self.usage.as_ref(),
            self.vision.as_ref(),
            self.contacts.as_ref(),
            &self.history_projection,
            &mut cancel,
            &mut emit,
        )
        .await
    }

    /// 必须在取得单写许可之后调用，排队前确认过的身份可能已经变化。
    fn check_expected_session(&self, run: &RunContext) -> Result<()> {
        if let Some(expected) = &run.expected_session_id {
            let current = self.session.get_current_session()?;
            anyhow::ensure!(
                !expected.is_empty()
                    && current.id == *expected
                    && current.status == crate::session::SessionStatus::Active,
                "当前会话已变化，请重新读取会话后发送；输入尚未执行"
            );
        }
        Ok(())
    }

    fn emit(&self, event: &str, payload: serde_json::Value) {
        if let Some(app) = self.app.lock().unwrap().as_ref() {
            if let Err(e) = app.emit(event, payload) {
                log::warn!(target: "engine", "广播 {event} 失败: {e}");
            }
        }
    }

    /// 唤醒排队或模型等待。正在执行的工具返回后才结束本次运行。
    pub fn stop_chat(&self, run_id: &str) {
        if let Some(stop) = self.cancels.lock().unwrap().get(run_id) {
            stop.send_replace(true);
        }
    }

    /// 停止所有执行中 / 排队中的 run（退出应用等场景）
    pub fn stop_all(&self) {
        for stop in self.cancels.lock().unwrap().values() {
            stop.send_replace(true);
        }
    }

    /// 正在执行 + 排队中的数量。控制操作（新建/切换/删除）在 > 0 时拒绝。
    pub fn pending_count(&self) -> usize {
        self.queue.pending_count()
    }

    pub fn is_busy(&self) -> bool {
        self.queue.is_running()
    }

    /// 当前执行中 / 排队中的 run 来源快照（前端显示「正在处理来自飞书的请求」）。
    pub fn active_runs(&self) -> Vec<RunContext> {
        self.active.lock().unwrap().values().cloned().collect()
    }

    /// 初始化会话（active 复用 / 否则新建）—— 调用方在 run 前触发（决策 D3）
    pub async fn init_session(&self) -> Result<()> {
        let _permit = self.queue.acquire(0).await;
        self.session.init_session()
    }

    /// 设置当前活跃会话标题（仅手动改名使用）
    pub fn set_current_title(&self, title: &str) -> Result<()> {
        self.session.set_current_title(title)
    }

    /// 新建会话：归档当前（若非空）+ 创建新 active 会话。
    /// 控制操作进入同一队列，优先级高于普通 run。
    pub async fn create_session(&self) -> Result<SessionData> {
        let _permit = self.queue.acquire(0).await;
        self.session.create_session().await
    }

    /// 读取当前会话完整数据（供前端加载历史消息）
    pub fn get_current_session(&self) -> Result<SessionData> {
        self.session.get_current_session()
    }

    /// 读取当前会话上下文用量（供前端圆形进度条展示）
    pub fn get_context_usage(&self) -> Result<ContextUsage> {
        let session = self.session.get_current_session()?;
        react::context_usage(
            &session,
            &self.config.get(),
            &self.prompt,
            self.tools.as_ref(),
        )
    }

    /// 桌面主窗口可取回所有者已提交的附件，不论回复目标。
    pub(crate) fn resolve_desktop_attachment(
        &self,
        id: &str,
    ) -> Result<(crate::file::DesktopAttachment, String)> {
        let (file, path, _) = self.resolve_committed_attachment(id)?;
        Ok((file, path))
    }

    fn resolve_committed_attachment(
        &self,
        id: &str,
    ) -> Result<(crate::file::DesktopAttachment, String, MessageOrigin)> {
        use crate::file::{delivery_locator, DesktopDelivery, FileSource};
        use crate::session::{Message, MessageSource, TrustLevel};

        let (session_id, path) = delivery_locator(id)?;
        let find = |messages: &[Message]| {
            messages.iter().rev().find_map(|message| {
                let Message::Assistant {
                    origin: Some(origin),
                    ..
                } = message
                else {
                    return None;
                };
                if origin.trust != TrustLevel::Owner
                    || !(origin.source == MessageSource::Desktop
                        || (matches!(
                            origin.source,
                            MessageSource::Feishu | MessageSource::Qq | MessageSource::Wecom
                        )
                            && origin
                                .extra
                                .get("channel_delivery_at")
                                .and_then(serde_json::Value::as_i64)
                                .is_some()))
                {
                    return None;
                }
                let delivery: DesktopDelivery =
                    serde_json::from_value(origin.extra.get("desktop_delivery")?.clone()).ok()?;
                let attachment = delivery
                    .attachments
                    .into_iter()
                    .find(|item| item.id == id)?;
                Some((delivery.message_id, attachment, origin.clone()))
            })
        };
        let current = self.session.get_current_session()?;
        let current_match = (current.id == session_id)
            .then(|| find(&current.messages))
            .flatten();
        let (message_id, mut attachment, origin) = match current_match {
            Some(found) => found,
            None => find(&self.session.read_session_raw_messages(&session_id)?)
                .ok_or_else(|| anyhow::anyhow!("附件不存在于已提交的助手回复"))?,
        };
        let sidecar = self
            .file_store()
            .read_sidecar(&path)?
            .ok_or_else(|| anyhow::anyhow!("附件文件信息已丢失"))?;
        if sidecar.source != FileSource::Generated
            || sidecar.session_id.as_deref() != Some(session_id.as_str())
            || sidecar.message_id.as_deref() != Some(message_id.as_str())
            || sidecar.size != attachment.size
            || std::fs::metadata(self.file_store().resolve(&path)?)?.len() != attachment.size
        {
            anyhow::bail!("附件与会话记录不一致");
        }
        // 文件名推断的类型仅用于历史卡片，实际操作使用核验后的元数据。
        attachment.kind = if sidecar.mime.starts_with("image/") {
            crate::file::DesktopAttachmentKind::Image
        } else {
            crate::file::DesktopAttachmentKind::File
        };
        attachment.mime = sidecar.mime;
        Ok((attachment, path, origin))
    }

    pub(crate) fn wecom_attachment_enabled(&self, bot: &str) -> bool {
        let cfg = self.config.get();
        cfg.wecom.is_ready() && cfg.wecom.bot_id == bot && cfg.wecom.reply_attachments
    }

    pub(crate) fn authorize_channel_attachment(
        &self,
        target: &crate::channel::delivery::Target,
        id: &str,
    ) -> Result<(crate::file::DesktopAttachment, String)> {
        let (file, path, origin) = self.resolve_committed_attachment(id)?;
        if !target.allowed(&self.config.get(), &origin)
            || !target.accepts(&file)
            || !delivery_is_fresh(&origin)
        {
            anyhow::bail!("附件目标不匹配、渠道不可用或已超过投递期限");
        }
        crate::channel::delivery::verify_current_owner(&origin, &self.contacts)?;
        Ok((file, path))
    }

    pub(crate) fn matches_committed_attachment_target(
        &self,
        target: &crate::channel::delivery::Target,
        id: &str,
    ) -> bool {
        self.resolve_committed_attachment(id)
            .is_ok_and(|(_, _, origin)| target.matches_origin(&origin))
    }

    pub(crate) fn attachment_receipt(&self, id: &str) -> crate::channel::delivery::Receipt {
        crate::channel::delivery::Receipt::new(
            &self.config.get().session_path().join("attachment-delivery"),
            id,
        )
    }

    pub(crate) fn channel_attachment_status(
        &self,
        id: &str,
    ) -> Result<crate::channel::delivery::Outcome> {
        use crate::channel::delivery::Outcome;
        let (_, _, origin) = self.resolve_committed_attachment(id)?;
        if !origin.extra.contains_key("channel_delivery_at") {
            anyhow::bail!("该附件未计划对外投递");
        }
        let state = self.attachment_receipt(id).status();
        Ok(
            if state == Outcome::Pending && !delivery_is_fresh(&origin) {
                Outcome::Failed
            } else {
                state
            },
        )
    }

    /// 归档当前会话（压缩 + 移入 history）
    pub async fn save_session(&self) -> Result<()> {
        let _permit = self.queue.acquire(0).await;
        self.session.save_current_session().await
    }

    /// 主动压缩当前会话（不归档），返回是否实际压缩
    pub async fn compress_session(&self) -> Result<bool> {
        let _permit = self.queue.acquire(0).await;
        self.session.compress_session().await
    }

    /// 重建会话向量库（维护操作，设置页触发）
    pub async fn rebuild_memory_index(
        &self,
        on_progress: impl Fn(RebuildProgress) + Send + Sync + 'static,
    ) -> Result<RebuildStats> {
        let session = self.session.clone();
        self.run_maintenance(move || session.rebuild_index(&on_progress))
            .await
    }

    /// 独占执行维护任务。
    ///
    /// 有对话正在执行或排队时直接拒绝，避免维护写入与会话写入交错；
    /// 队列优先级取最低值 9，即使检查与抢占之间来了新消息，也先让对话完成。
    /// 实际工作放到阻塞线程执行（扫描/重建是 CPU 与 IO 密集操作）。
    pub async fn run_maintenance<T, F>(&self, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T> + Send + 'static,
    {
        let pending = self.pending_count();
        if pending > 0 {
            anyhow::bail!("当前有 {pending} 条消息正在执行或排队，暂不能执行维护操作");
        }
        let permit = self.queue.acquire(9).await;
        // 等待 future 被取消时阻塞任务仍可能继续，许可随实际工作一起释放。
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
        .map_err(|e| anyhow::anyhow!("维护任务线程失败: {e}"))?
    }

    /// 列出全部会话元信息（active 置顶 + 归档按时间倒序）
    pub fn list_sessions(&self) -> Result<Vec<SessionMeta>> {
        self.session.list_sessions()
    }

    /// 切换会话：归档当前（若非空），将目标历史会话设为 active 并返回其完整数据
    pub async fn switch_session(&self, id: &str) -> Result<SessionData> {
        let _permit = self.queue.acquire(0).await;
        self.session.switch_session(id).await
    }

    /// 渐进式加载历史块
    pub fn load_session_history(
        &self,
        id: &str,
        before_chunk: Option<u64>,
    ) -> Result<LoadHistoryResult> {
        self.session.load_session_history(id, before_chunk)
    }

    pub(crate) fn read_tool_result_page(
        &self,
        session_id: &str,
        artifact_id: &str,
        offset: usize,
    ) -> Result<crate::session::artifact::ArtifactRead> {
        use crate::session::artifact::{query, DEFAULT_READ_LIMIT};
        use crate::session::{RecallAccess, RecallTarget};

        let text = self.session.recall_tool_record(
            session_id,
            RecallTarget::Artifact(artifact_id),
            RecallAccess::Desktop,
        )?;
        Ok(query::page(artifact_id, &text, offset, DEFAULT_READ_LIMIT))
    }

    /// 删除归档会话（目录 + 向量库 chunk）
    pub async fn delete_session(&self, id: &str) -> Result<()> {
        let _permit = self.queue.acquire(0).await;
        self.session.delete_session(id)
    }

    /// 重命名会话标题
    pub async fn rename_session(&self, id: &str, title: &str) -> Result<()> {
        let _permit = self.queue.acquire(0).await;
        self.session.rename_session(id, title)
    }
}

/// 心跳事件里的来源标识，与前端/日志口径保持一致
fn source_label(source: MessageSource) -> &'static str {
    match source {
        MessageSource::Desktop => "desktop",
        MessageSource::Feishu => "feishu",
        MessageSource::Qq => "qq",
        MessageSource::Wecom => "wecom",
        MessageSource::Task => "task",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future;
    use std::task::Poll;
    use std::time::Duration;

    #[tokio::test]
    async fn stopping_a_queued_run_removes_its_ticket_while_the_active_run_continues() {
        let queue = RunQueue::new();
        let active = queue.acquire(0).await;
        let (stop, mut signal) = watch::channel(false);
        let mut waiting = std::pin::pin!(until_stopped(&mut signal, queue.acquire(0)));

        assert!(futures_util::poll!(waiting.as_mut()).is_pending());
        assert_eq!(queue.pending_count(), 2);
        stop.send_replace(true);
        let permit = tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .unwrap();
        assert!(permit.is_none());
        assert_eq!(queue.pending_count(), 1);

        drop(active);
        let _next = tokio::time::timeout(Duration::from_secs(1), queue.acquire(0))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stopping_drops_a_pending_request_and_prevents_new_requests() {
        struct DropProbe<'a>(&'a mut bool);
        impl Drop for DropProbe<'_> {
            fn drop(&mut self) {
                *self.0 = true;
            }
        }

        let (stop, mut signal) = watch::channel(false);
        let mut dropped = false;
        {
            let work = async {
                let _probe = DropProbe(&mut dropped);
                future::pending::<()>().await;
            };
            let mut request = std::pin::pin!(until_stopped(&mut signal, work));
            assert_eq!(futures_util::poll!(request.as_mut()), Poll::Pending);
            stop.send_replace(true);
            let response = tokio::time::timeout(Duration::from_secs(1), request)
                .await
                .unwrap();
            assert_eq!(response, None);
        }
        assert!(dropped);
        let response = until_stopped(&mut signal, async { panic!("请求已停止") }).await;
        assert_eq!(response, None::<()>);
    }
}
