// 飞书消息事件处理
//
// 从 ws.rs 收到的原始事件 JSON 出发：解析 → 去重 → 准入判定 → 打「处理中」表情 →
// 驱动 Engine::run（正文走消息、过程走卡片，见 stream.rs）→ 打「完成」表情。
//
// 每条消息独立 spawn，彼此不阻塞；同一会话内的串行由本文件的 ChannelSlot 锁保证。
// 之所以要自己去重：ws.rs 是「收到就 ACK」，但网络抖动、服务端重投都可能让同一个
// event_id 到达两次，没有去重就会把同一句话跑两遍 ReAct。

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use serde_json::Value;
use tokio::sync::mpsc;

use super::api::{valid_message_id, FeishuApi};
use super::reaction::{ReactionGate, ReactionTracker};
use super::stream;
use crate::channel::common::{inbound::InboundStore, lifecycle::ChannelInstance};
use crate::channel::common::{sanitize_channel, PendingImages, SlotRegistry, MAX_WAITING};
use crate::channel::contact::{incoming_chat_kind, ContactStore, IncomingContact};
use crate::channel::delivery::{self, Outcome, Target};
use crate::channel::pairing::ChannelPairing;
use crate::config::{FeishuConfig, FeishuSessionMode};
use crate::engine::{Engine, EngineEvent, ReplyTarget, RunContext, UserInput};
use crate::file::{DesktopDelivery, FileSource, SaveRequest};
use crate::session::{MessageOrigin, MessageSource, TrustLevel};
use crate::vision::ChatAttachment;

/// 统一模式下所有飞书消息共用的会话名。
/// 刻意避开裸 "feishu" —— 那是 Python 版遗留会话文件的名字，两边的
/// 消息数组字段名不同（Python 是 session，Rust 是 messages），
/// 复用会让旧数据在下次写回时被静默清空。
const UNIFIED_CHANNEL: &str = "feishu_unified";

/// 一条待处理的飞书消息，已从事件 JSON 中提取好
struct IncomingMessage {
    message_id: String,
    chat_id: String,
    /// 缺失时旧的普通消息路由仍按私聊处理，但不能用来授权附件。
    chat_type: Option<String>,
    sender_open_id: String,
    message_type: String,
    /// 已剥离 @ 占位符的正文
    text: String,
    /// 图片消息的资源 key（message_type == "image" 时存在）
    image_key: Option<String>,
    mentioned_bot: bool,
}

impl IncomingMessage {
    fn is_group(&self) -> bool {
        self.chat_type.as_deref().unwrap_or("p2p") != "p2p"
    }

    fn can_reply_attachments(&self, enabled: bool) -> bool {
        enabled
            && self.chat_type.as_deref() == Some("p2p")
            && !self.chat_id.is_empty()
            && valid_message_id(&self.message_id)
    }

    fn attachment_target(&self, enabled: bool) -> Option<Target> {
        self.can_reply_attachments(enabled).then(|| Target::Feishu {
            chat_id: self.chat_id.clone(),
            message_id: self.message_id.clone(),
        })
    }

    /// 群聊回复引用对应的触发消息；私聊和无效消息 ID 继续按会话发送。
    fn reply_anchor(&self) -> Option<&str> {
        (self.is_group() && valid_message_id(&self.message_id)).then_some(self.message_id.as_str())
    }

    /// 会话 key，直接决定 data/memory/session/current/<key>.json
    fn channel_key(&self, mode: FeishuSessionMode) -> String {
        match mode {
            FeishuSessionMode::Unified => UNIFIED_CHANNEL.to_string(),
            FeishuSessionMode::Isolated => {
                let raw = if self.is_group() {
                    format!("feishu_group_{}", self.chat_id)
                } else {
                    format!("feishu_p2p_{}", self.sender_open_id)
                };
                sanitize_channel(&raw)
            }
        }
    }

    /// 待合并图片的分组 key。与 session_mode 无关，始终按聊天局部化 ——
    /// 统一模式下所有人共享会话，但图片不应跨聊天合并：A 私聊发的图
    /// 不该被 B 在群里的一句文字带走
    fn pending_key(&self) -> String {
        if self.can_reply_attachments(true) {
            // 用等价于二元组的键隔离私聊与发言人，避免合并其他身份挂起的图片。
            return format!(
                "feishu_attachment_p2p:{}:{}{}",
                self.chat_id.len(),
                self.chat_id,
                self.sender_open_id
            );
        }
        sanitize_channel(&format!("feishu_chat_{}", self.chat_id))
    }

    /// 身份只取平台 open_id，不把缺失的 chat_type 推断为私聊。
    fn origin(&self) -> MessageOrigin {
        MessageOrigin {
            message_id: (!self.message_id.is_empty()).then(|| self.message_id.clone()),
            chat_id: Some(self.chat_id.clone()),
            chat_type: self.chat_type.clone(),
            sender_id: (!self.sender_open_id.is_empty()).then(|| self.sender_open_id.clone()),
            ..MessageOrigin::new(MessageSource::Feishu, TrustLevel::Unknown)
        }
    }
}

pub struct MessageHandler {
    engine: Arc<Engine>,
    api: FeishuApi,
    config: FeishuConfig,
    /// 机器人自身 open_id，用于判断群聊里是否 @ 了自己
    bot_open_id: String,
    /// 通讯录。用于普通消息自动登记，主人身份只由限时配对绑定产生
    contacts: Arc<ContactStore>,
    pairing: Arc<ChannelPairing>,
    inbound: InboundStore,
    instance: ChannelInstance,
    /// 每会话一把串行锁
    slots: SlotRegistry,
    /// 等待用户文字说明的图片，按会话 key 分组
    pending_images: Mutex<PendingImages>,
    /// 表情能力的熔断开关，跨消息共享
    reactions: ReactionGate,
}

impl MessageHandler {
    pub fn new(
        engine: Arc<Engine>,
        api: FeishuApi,
        config: FeishuConfig,
        bot_open_id: String,
        contacts: Arc<ContactStore>,
    ) -> Self {
        let inbound = engine.inbound_store();
        let instance = ChannelInstance::new();
        Self {
            engine,
            api: api.with_instance(instance.clone()),
            config,
            bot_open_id,
            contacts,
            pairing: Arc::new(ChannelPairing::new()),
            inbound,
            instance,
            slots: SlotRegistry::new(),
            pending_images: Mutex::new(PendingImages::default()),
            reactions: ReactionGate::new(),
        }
    }

    pub(crate) fn with_instance(mut self, instance: ChannelInstance) -> Self {
        self.api = self.api.with_instance(instance.clone());
        self.instance = instance;
        self
    }

    pub(crate) fn with_pairing(mut self, pairing: Arc<ChannelPairing>) -> Self {
        self.pairing = pairing;
        self
    }

    /// 处理 `/bind <配对码>`：仅当前连接实例的私聊、存在有效配对码时尝试绑定。
    /// 群聊或未知会话类型中的指令不绑定、不回显，也不进入模型、历史或日志正文。
    async fn handle_binding(&self, msg: &IncomingMessage, code: &str) -> Result<()> {
        if msg.chat_type.as_deref() != Some("p2p")
            || msg.sender_open_id.is_empty()
            || msg.chat_id.is_empty()
        {
            return Ok(());
        }
        if !self.pairing.has_active() {
            return Ok(());
        }
        let result = self.pairing.bind(code, || {
            self.instance.ensure_current()?;
            self.contacts.bind_owner(
                "feishu",
                None,
                &msg.sender_open_id,
                &msg.chat_id,
                None,
                None,
            )?;
            Ok(())
        });
        let text = match &result {
            Ok(()) => "主人绑定成功，可以开始对话了。",
            Err(e) => e.channel_reply(),
        };
        if let Err(e) = self.reply_text(msg, text).await {
            log::warn!(target: "feishu", "发送绑定结果提示失败: {e:#}");
        }
        Ok(())
    }

    /// 普通消息自动登记用户与对应会话；失败只记录日志，不阻断本轮对话。
    fn register_message(&self, msg: &IncomingMessage) {
        if let Err(e) = self.contacts.register_message(IncomingContact {
            channel: "feishu",
            bot_id: None,
            chat_kind: incoming_chat_kind("feishu", msg.chat_type.as_deref()),
            chat_id: (!msg.chat_id.is_empty()).then_some(msg.chat_id.as_str()),
            sender_id: (!msg.sender_open_id.is_empty()).then_some(msg.sender_open_id.as_str()),
            user_name: None,
            chat_name: None,
        }) {
            log::warn!(target: "feishu", "自动登记通讯录失败: {e:#}");
        }
    }

    /// 取（或新建）某会话的串行锁
    fn slot(&self, channel: &str) -> Arc<crate::channel::common::ChannelSlot> {
        self.slots.slot(channel)
    }

    async fn reply_text(&self, msg: &IncomingMessage, text: &str) -> Result<String> {
        match msg.reply_anchor() {
            Some(message_id) => self.api.reply_text_to(message_id, text).await,
            None => self.api.send_text(&msg.chat_id, text).await,
        }
    }

    /// 处理一条原始事件。内部吞掉所有错误，只打日志 —— 单条消息失败不该影响长连接
    pub async fn handle(&self, payload: Vec<u8>) {
        if let Err(e) = self.instance.scope(self.try_handle(payload)).await {
            log::error!(target: "feishu", "处理消息失败: {e:#}");
        }
    }

    async fn try_handle(&self, payload: Vec<u8>) -> Result<()> {
        self.instance.ensure_current()?;
        let event: Value = serde_json::from_slice(&payload)?;

        // 只认消息接收事件，其余（进群、表情回复等）本期不处理
        let event_type = event
            .pointer("/header/event_type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if event_type != "im.message.receive_v1" {
            return Ok(());
        }

        let Some(msg) = Self::parse_message(&event, &self.bot_open_id) else {
            return Ok(());
        };

        // —— 准入判定 ——

        // 群聊里没被 @ 就当没听见，否则群里每句话都会触发一次 ReAct
        if msg.is_group() && self.config.group_require_mention && !msg.mentioned_bot {
            return Ok(());
        }

        if !self.config.allow_users.is_empty()
            && !self.config.allow_users.contains(&msg.sender_open_id)
        {
            log::info!(target: "feishu", "消息准入拒绝：不在白名单，已忽略");
            return Ok(());
        }

        self.instance.ensure_current()?;
        if !self.inbound.claim(
            "feishu",
            &self.config.app_id,
            msg.chat_type.as_deref().unwrap_or("p2p"),
            &msg.chat_id,
            &msg.message_id,
        )? {
            return Ok(());
        }

        if let Some(code) = msg.text.trim().strip_prefix("/bind ").map(str::trim) {
            return self.handle_binding(&msg, code).await;
        }

        match msg.message_type.as_str() {
            "text" => {}
            // 图片资源在准入之后才下载：没资格的人不该触发网络请求
            "image" if msg.image_key.is_some() => {}
            _ => {
                self.reply_text(&msg, "目前只能处理文本和图片消息哦。")
                    .await?;
                return Ok(());
            }
        }

        if msg.text.trim().is_empty() && msg.image_key.is_none() {
            return Ok(());
        }

        // 普通消息在准入、去重和绑定指令处理之后自动登记通讯录。
        self.instance.ensure_current()?;
        self.register_message(&msg);

        self.dispatch(msg).await
    }

    /// 图片消息先挂起并回一句询问，文字消息到达后再合并处理。
    ///
    /// 外部渠道的图文通常分两条消息发送：收到图片就调用模型，等于在用户
    /// 还没提出问题时先跑一次视觉理解。这里先下载落盘、存进 pending，再发
    /// 一段可配置的询问文本；下一条文字消息会把这些图片作为附件一起送进
    /// engine。询问文本为空时退回旧的「收到即处理」行为。
    async fn dispatch(&self, msg: IncomingMessage) -> Result<()> {
        let ack = self.config.image_ack_text.trim();
        let image_only = msg.image_key.is_some() && msg.text.trim().is_empty();
        if !image_only || ack.is_empty() {
            return self.run_engine(msg).await;
        }

        let Some(image_key) = msg.image_key.clone() else {
            return self.run_engine(msg).await;
        };
        let pending_key = msg.pending_key();

        let path = match self.save_image(&msg, &image_key).await {
            Ok(path) => path,
            Err(e) => {
                log::warn!(target: "feishu", "图片下载失败: {e:#}");
                self.reply_text(&msg, &format!("图片接收失败：{e:#}"))
                    .await?;
                return Ok(());
            }
        };

        // 连发多张图只询问一次；同会话的图片一起等下一段文字
        let ask = self
            .pending_images
            .lock()
            .unwrap()
            .push(pending_key, path, Instant::now());

        if ask {
            if let Err(e) = self.reply_text(&msg, ack).await {
                log::warn!(target: "feishu", "发送图片确认文本失败: {e:#}");
            }
        }
        Ok(())
    }

    /// 取走某会话待处理的图片；过期项直接丢弃
    fn take_pending(&self, channel: &str) -> Vec<ChatAttachment> {
        self.pending_images
            .lock()
            .unwrap()
            .take(channel, Instant::now())
            .into_iter()
            .map(|path| ChatAttachment { path })
            .collect()
    }

    /// 驱动 ReAct 循环。输出分两路：正文走独立消息，思考与工具调用走流式卡片。
    ///
    /// 整个过程用表情标记包住 —— 用户在自己发的那条消息上就能看到状态，
    /// 不必盯着机器人有没有回话，在消息列表里也一眼可见。
    async fn run_engine(&self, msg: IncomingMessage) -> Result<()> {
        let channel = msg.channel_key(self.config.session_mode);
        let cfg = &self.config;
        let mut mark = ReactionTracker::new(&self.api, &self.reactions, &msg.message_id);

        // 同一会话内串行：拿不到锁就排队等，而不是直接拒绝 ——
        // 统一模式下所有人共用一个会话，拒绝会让群里其他人莫名收不到回应。
        // 但也不能无限积压，超过阈值就不接了。
        let slot = self.slot(&channel);
        if slot.waiting.fetch_add(1, Ordering::SeqCst) >= MAX_WAITING {
            slot.waiting.fetch_sub(1, Ordering::SeqCst);
            // 优先只打表情：群里连发时逐条回「排队太多」会把会话刷爆。
            // 表情打不上（没权限）才退回发文本，否则用户就完全没有反馈了
            if !mark.set(&cfg.rejected_reaction).await {
                self.reply_text(&msg, "我这边排队的消息有点多，等我忙完这几条再来吧。")
                    .await?;
            }
            return Ok(());
        }

        // 抢得到锁说明前面没人，直接进「处理中」；抢不到才先标「排队」，
        // 让用户能区分「轮到我了」和「还在等前面的」
        let _guard = match slot.lock.try_lock() {
            Ok(guard) => {
                mark.set(&cfg.processing_reaction).await;
                guard
            }
            Err(_) => {
                mark.set(&cfg.queued_reaction).await;
                let mut cancelled = self.instance.cancelled();
                let guard = tokio::select! {
                    biased;
                    _ = cancelled.wait_for(|stopped| *stopped) => {
                        slot.waiting.fetch_sub(1, Ordering::SeqCst);
                        return Ok(());
                    }
                    guard = slot.lock.lock() => guard,
                };
                mark.set(&cfg.processing_reaction).await;
                guard
            }
        };
        slot.waiting.fetch_sub(1, Ordering::SeqCst);
        self.instance.ensure_current()?;

        // 之前先收到、还在等文字说明的图片，和这条消息一起处理
        let pending = self.take_pending(&msg.pending_key());
        let result = self.drive(&msg, &channel, pending).await;

        // 成败要分开标：之前无论如何都打「完成」，ReAct 崩了也显示 ✅
        let final_emoji = if result
            .as_ref()
            .err()
            .is_some_and(|e| e.is::<delivery::Unconfirmed>())
        {
            // 回执未知时只撤掉处理中，不把可能已送达的正文标成成功或失败。
            ""
        } else if result.is_ok() {
            &cfg.done_reaction
        } else {
            &cfg.failed_reaction
        };
        mark.set(final_emoji).await;

        result
    }

    /// 下载飞书图片并落进 FileStore，返回 `file_root` 相对路径。
    /// 后续观察/压缩/会话快照都复用桌面端同一条视觉链路
    async fn save_image(&self, msg: &IncomingMessage, image_key: &str) -> Result<String> {
        let bytes = self.api.download_image(&msg.message_id, image_key).await?;
        let stored = self.engine.file_store().save_image(SaveRequest {
            bytes: &bytes,
            original_name: "",
            declared_mime: None,
            source: FileSource::Feishu,
            session_id: None,
            message_id: Some(&msg.message_id),
        })?;
        Ok(stored.path)
    }

    /// 跑一次 ReAct 并把输出推给飞书。
    /// `pending` 是此前已下载、等本条文字一起处理的图片
    async fn drive(
        &self,
        msg: &IncomingMessage,
        channel: &str,
        pending: Vec<ChatAttachment>,
    ) -> Result<()> {
        // 幂等：已有 active 会话就复用，没有才新建
        self.instance.ensure_current()?;
        self.engine.init_session().await?;
        self.instance.ensure_current()?;

        let attachment_target = msg.attachment_target(self.config.reply_attachments);
        let run = RunContext::new(
            Engine::new_run_id("feishu"),
            msg.origin(),
            ReplyTarget::Feishu {
                chat_id: msg.chat_id.clone(),
                message_id: valid_message_id(&msg.message_id).then(|| msg.message_id.clone()),
            },
        );

        // 纯图允许空正文；下载提示只给当轮模型，不写进用户原文。
        let mut model_text = msg.text.clone();
        let mut attachments = pending;
        if let Some(image_key) = &msg.image_key {
            match self.save_image(msg, image_key).await {
                Ok(path) => attachments.push(ChatAttachment { path }),
                Err(_) => model_text.push_str("\n\n[图片下载失败，请重新发送]"),
            }
        }

        // 来源由 origin 结构化承载，正文不再重复拼提示；engine 会在当前轮
        // user 消息上统一渲染 [时间 · 来源 · 场景 · 发言人 · 可信级别] 前缀。
        let delivery_files = if msg.attachment_target(true).is_some() {
            // 只有本次接收或同一私聊挂起队列中的已保存图片，不能接受模型给的路径。
            attachments.iter().map(|image| image.path.clone()).collect()
        } else {
            Vec::new()
        };
        let input = UserInput {
            for_model: &model_text,
            attachments,
            delivery_files,
            ..UserInput::plain(&msg.text)
        };

        // Done 有独立的单次有界通道，不能排在卡片 HTTP 或引擎后置压缩之后。
        let (tx, rx) = mpsc::unbounded_channel::<EngineEvent>();
        let (done_tx, mut done_rx) = mpsc::channel::<DesktopDelivery>(1);
        let mut done_tx = Some(done_tx);
        let reply_to = msg.reply_anchor().map(str::to_owned);
        let pump = tauri::async_runtime::spawn(stream::pump(
            self.api.clone(),
            msg.chat_id.clone(),
            reply_to,
            self.config.show_thinking,
            rx,
        ));

        let run = self.engine.run_with_input_cancelled(
            input,
            run,
            self.instance.cancelled(),
            move |ev| {
                if let EngineEvent::Done { delivery, .. } = &ev {
                    // Engine 在持久提交成功后才发 Done；领取仍由 delivery::deliver 验证。
                    if let Some(sender) = done_tx.take() {
                        if let Some(delivery) = delivery
                            .as_ref()
                            .filter(|d| !d.metadata.attachments.is_empty())
                        {
                            let _ = sender.try_send(delivery.metadata.clone());
                        }
                    }
                }
                let _ = tx.send(ev);
            },
        );
        let deliver = async {
            let delivery = done_rx.recv().await?;
            Some(match attachment_target.as_ref() {
                Some(target) => self.deliver_attachments(target, delivery, true).await,
                None => Err(anyhow::anyhow!(
                    "拒绝向未启用或无有效私聊锚点的飞书消息投递附件"
                )),
            })
        };
        // 不丢弃 Engine future：停止与压缩异常也要完成其落盘和队列清理。
        let (run_result, attachment_result) = tokio::join!(run, deliver);

        // 引擎返回后事件发送端 drop，pump 自然收尾；附件结果只在这里汇总一次。
        let stream::PumpResult {
            card,
            mut renderer,
            sent_any,
            text,
            ..
        } = pump.await.context("卡片推送任务异常退出")?;
        let empty_output = !text.produced && renderer.is_empty() && attachment_result.is_none();
        if let Err(e) = &run_result {
            log::error!(target: "feishu", "ReAct 执行失败 channel={channel}: {e:#}");
            renderer.push_error(&format!("处理出错：{e}"));
        }

        if let Err(e) = card.finish(&renderer.render()).await {
            log::warn!(target: "feishu", "过程卡片收尾失败: {e:#}");
        }
        if let Some(result) = attachment_result {
            result?;
        }

        if let Err(e) = &run_result {
            // 正文一条都没发出去的话，错误就只躺在折叠面板里没人看得见；
            // 关闭过程展示时没有面板，也要把错误发给用户。
            if !sent_any || !self.config.show_thinking {
                self.reply_text(&msg, &format!("处理出错了：{e}")).await?;
            }
        } else if empty_output {
            self.reply_text(&msg, "（这次没有产出内容）").await?;
        }
        run_result?;
        if text.unknown > 0 {
            return Err(delivery::Unconfirmed.into());
        }
        if text.rejected > 0 || text.not_attempted > 0 {
            bail!(
                "正文交付：已确认 {} 条，被拒绝 {} 条，未提交 {} 条",
                text.confirmed,
                text.rejected,
                text.not_attempted
            );
        }
        Ok(())
    }

    async fn deliver_attachments(
        &self,
        target: &Target,
        delivery: DesktopDelivery,
        mut attempt: bool,
    ) -> Result<()> {
        let Target::Feishu {
            chat_id,
            message_id,
        } = target
        else {
            bail!("附件投递目标不是飞书");
        };
        let mut sent = 0;
        let mut failed = 0;
        let mut unknown = 0;
        for attachment in &delivery.attachments {
            let outcome = if attempt {
                // 只有 engine 验证已提交附件、目标绑定并领取后，闭包才会取得文件字节。
                delivery::deliver(
                    &self.engine,
                    target,
                    &attachment.id,
                    |file, bytes| async move {
                        self.api.reply_attachment(message_id, &file, bytes).await
                    },
                )
                .await
            } else {
                delivery::fail(&self.engine, target, &attachment.id)
            };
            match outcome {
                Outcome::Sent => sent += 1,
                Outcome::Failed => failed += 1,
                Outcome::Unknown | Outcome::Pending => {
                    unknown += 1;
                    // 无回执不等于失败，不重发，也不继续提交本批尚未发送的附件。
                    attempt = false;
                }
            }
        }
        if failed == 0 && unknown == 0 {
            return Ok(());
        }
        let status =
            format!("附件投递：已送达 {sent} 个，未送达 {failed} 个，状态未确认 {unknown} 个。");
        let receipt = self.api.send_text(chat_id, &status).await?;
        if !valid_message_id(&receipt) {
            bail!("未收到飞书附件投递提示的发送回执；{status}");
        }
        if unknown > 0 {
            return Err(anyhow::Error::new(delivery::Unconfirmed).context(status));
        }
        bail!("{status}");
    }

    /// 从事件 JSON 中提取消息要素
    fn parse_message(event: &Value, bot_open_id: &str) -> Option<IncomingMessage> {
        let message = event.pointer("/event/message")?;

        // 只处理真人发言，机器人消息会造成自问自答
        let sender_type = event
            .pointer("/event/sender/sender_type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if sender_type != "user" {
            return None;
        }

        let chat_id = message.get("chat_id").and_then(Value::as_str)?.to_string();
        // message_id 供后续的表情回应 / 消息引用工具使用
        let message_id = message
            .get("message_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let chat_type = message
            .get("chat_type")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let message_type = message
            .get("message_type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let sender_open_id = event
            .pointer("/event/sender/sender_id/open_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        // content 是「JSON 的字符串形式」，要二次解析
        let raw_content = message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("{}");
        let content: Value = serde_json::from_str(raw_content).unwrap_or(Value::Null);
        let mut text = content
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let image_key = if message_type == "image" {
            content
                .get("image_key")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|s| !s.is_empty())
        } else {
            None
        };

        // mentions[].key 形如 @_user_1，是正文里的占位符，要按 key 精确剔除
        let mut mentioned_bot = false;
        if let Some(mentions) = message.get("mentions").and_then(Value::as_array) {
            for m in mentions {
                let key = m.get("key").and_then(Value::as_str).unwrap_or_default();
                let open_id = m
                    .pointer("/id/open_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();

                if !bot_open_id.is_empty() && open_id == bot_open_id {
                    mentioned_bot = true;
                }
                if !key.is_empty() {
                    text = text.replace(key, "");
                }
            }
        }

        Some(IncomingMessage {
            message_id,
            chat_id,
            chat_type,
            sender_open_id,
            message_type,
            text: text.trim().to_string(),
            image_key,
            mentioned_bot,
        })
    }
}

#[cfg(test)]
mod pending_tests {
    use super::*;
    use crate::channel::common::pending::PENDING_IMAGE_TTL;
    use serde_json::json;

    fn incoming(chat_id: &str, chat_type: Option<&str>, message_id: &str) -> IncomingMessage {
        let mut event = json!({"event": {
            "sender": { "sender_type": "user" },
            "message": { "chat_id": chat_id, "message_id": message_id, "message_type": "text" },
        }});
        if let Some(chat_type) = chat_type {
            event["event"]["message"]["chat_type"] = json!(chat_type);
        }
        MessageHandler::parse_message(&event, "").unwrap()
    }

    #[test]
    fn origin_keeps_only_platform_identity_and_reply_anchor() {
        let mut msg = incoming("oc_private", Some("p2p"), "om_original");
        msg.sender_open_id = "ou_user".into();
        let origin = msg.origin();
        assert_eq!(origin.source, MessageSource::Feishu);
        assert_eq!(origin.trust, TrustLevel::Unknown);
        assert_eq!(origin.sender_id.as_deref(), Some("ou_user"));
        assert_eq!(origin.message_id.as_deref(), Some("om_original"));
        assert_eq!(origin.chat_id.as_deref(), Some("oc_private"));
        assert_eq!(origin.chat_type.as_deref(), Some("p2p"));
        assert!(origin.extra.is_empty());
    }

    #[test]
    fn group_replies_use_reply_anchor_only_for_valid_group_message_ids() {
        assert_eq!(
            incoming("oc_group", Some("group"), "om_original").reply_anchor(),
            Some("om_original")
        );
        assert_eq!(
            incoming("oc_private", Some("p2p"), "om_original").reply_anchor(),
            None
        );
        assert_eq!(
            incoming("oc_group", None, "om_original").reply_anchor(),
            None
        );
        for id in ["", "om_", "om_../reply", "om_ whitespace"] {
            assert_eq!(incoming("oc_group", Some("group"), id).reply_anchor(), None);
        }
    }

    #[test]
    fn attachments_require_explicit_private_chat_and_valid_message_id() {
        let private = incoming("oc_private", Some("p2p"), "om_original");
        assert!(matches!(
            private.attachment_target(true),
            Some(Target::Feishu { .. })
        ));
        assert!(private.attachment_target(false).is_none());
        assert!(incoming("oc_group", Some("group"), "om_original")
            .attachment_target(true)
            .is_none());
        let missing_type = incoming("oc_private", None, "om_original");
        assert!(!missing_type.is_group(), "保持普通消息的旧路由");
        assert!(missing_type.origin().chat_type.is_none());
        assert!(missing_type.attachment_target(true).is_none());
        for id in [
            "",
            "om_",
            "om_../reply",
            "om_path?query",
            "om_ whitespace",
            "oc_wrong",
        ] {
            assert!(
                incoming("oc_private", Some("p2p"), id)
                    .attachment_target(true)
                    .is_none(),
                "{id:?}"
            );
        }
    }

    #[test]
    fn pending_delivery_images_are_isolated_by_exact_private_chat() {
        let private = incoming("oc_a-b", Some("p2p"), "om_image");
        let key = private.pending_key();
        assert_eq!(
            key,
            incoming("oc_a-b", Some("p2p"), "om_text").pending_key()
        );
        assert_ne!(
            key,
            incoming("oc_a_b", Some("p2p"), "om_text").pending_key()
        );
        assert_ne!(
            key,
            incoming("oc_a-b", Some("group"), "om_text").pending_key()
        );
        assert_ne!(key, incoming("oc_a-b", None, "om_text").pending_key());
        assert_ne!(key, incoming("oc_a-b", Some("p2p"), "").pending_key());
        let mut other_sender = incoming("oc_a-b", Some("p2p"), "om_text");
        other_sender.sender_open_id = "ou_other".into();
        assert_ne!(key, other_sender.pending_key());
    }

    #[test]
    fn multiple_images_in_one_channel_ask_once() {
        let mut pending = PendingImages::default();
        let now = Instant::now();

        assert!(
            pending.push("chat-a".into(), "1.png".into(), now),
            "首张应询问"
        );
        assert!(
            !pending.push("chat-a".into(), "2.png".into(), now),
            "连发第二张不再询问"
        );
        assert!(
            pending.push("chat-b".into(), "3.png".into(), now),
            "不同会话各自询问"
        );

        assert_eq!(pending.take("chat-a", now), vec!["1.png", "2.png"]);
        assert!(pending.take("chat-a", now).is_empty(), "取走后应清空");
        assert_eq!(pending.take("chat-b", now), vec!["3.png"]);
    }

    #[test]
    fn expired_images_are_dropped_on_take() {
        let mut pending = PendingImages::default();
        let start = Instant::now();
        pending.push("chat-a".into(), "old.png".into(), start);

        let later = start + PENDING_IMAGE_TTL;
        assert!(pending.take("chat-a", later).is_empty());
    }

    #[test]
    fn push_prunes_expired_entries_of_other_channels() {
        let mut pending = PendingImages::default();
        let start = Instant::now();
        pending.push("chat-a".into(), "old.png".into(), start);

        let later = start + PENDING_IMAGE_TTL;
        assert!(pending.push("chat-b".into(), "new.png".into(), later));
        assert!(pending.take("chat-a", later).is_empty(), "过期项应被清理");
        assert_eq!(pending.take("chat-b", later), vec!["new.png"]);
    }
}
