// QQ 消息事件处理
//
// 与飞书 handler 同构：去重 → 准入 → 图片落盘 → 驱动 Engine → 输出。
// 差异集中在输出侧：QQ 没有交互卡片/表情接口，群聊只能发纯文本被动回复，
// 单聊才有原生流式，所以整个过程交给 out::QqOut 按会话类型分流。
//
// 外部渠道的图文通常分两条消息到达。纯图片先下载、回一句可配置的询问文本，
// 把图片挂在 PendingImages 里；下一条文字消息再一起送进 Engine。
// 这是为了不在用户还没提问时先跑一次视觉理解。

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result};
use tokio::sync::mpsc;

use super::api::QqApi;
use super::out::QqOut;
use super::proto::{self, GatewayEvent, IncomingMessage, Target};
use crate::channel::common::{inbound::InboundStore, lifecycle::ChannelInstance};
use crate::channel::common::{sanitize_channel, PendingImages, SlotRegistry, MAX_WAITING};
use crate::channel::contact::{incoming_chat_kind, ContactStore, IncomingContact};
use crate::channel::pairing::ChannelPairing;
use crate::config::{QqConfig, QqSessionMode};
use crate::engine::{Engine, EngineEvent, ReplyTarget, RunContext, UserInput};
use crate::file::{FileSource, SaveRequest};
use crate::vision::ChatAttachment;

/// 统一模式下所有 QQ 消息共用的会话名。与飞书的 feishu_unified 分开，
/// 避免两个渠道的上下文互相污染
const UNIFIED_CHANNEL: &str = "qq_unified";

pub struct MessageHandler {
    engine: Arc<Engine>,
    api: QqApi,
    config: QqConfig,
    /// 通讯录。用于普通消息自动登记，主人身份只由限时配对绑定产生
    contacts: Arc<ContactStore>,
    pairing: Arc<ChannelPairing>,
    inbound: InboundStore,
    instance: ChannelInstance,
    slots: SlotRegistry,
    pending_images: Mutex<PendingImages>,
}

impl MessageHandler {
    pub fn new(
        engine: Arc<Engine>,
        api: QqApi,
        config: QqConfig,
        contacts: Arc<ContactStore>,
    ) -> Self {
        let inbound = engine.inbound_store();
        let instance = ChannelInstance::new();
        Self {
            engine,
            api: api.with_instance(instance.clone()),
            config,
            contacts,
            pairing: Arc::new(ChannelPairing::new()),
            inbound,
            instance,
            slots: SlotRegistry::new(),
            pending_images: Mutex::new(PendingImages::default()),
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

    /// 处理一条网关事件。单条失败只记日志，不影响长连接
    pub async fn handle(&self, event: GatewayEvent) {
        if let Err(e) = self.instance.scope(self.try_handle(event)).await {
            log::error!(target: "qq", "处理 QQ 消息失败: {e:#}");
        }
    }

    async fn try_handle(&self, event: GatewayEvent) -> Result<()> {
        self.instance.ensure_current()?;
        let deadline = super::out::reply_deadline(
            Instant::now(),
            event.d.get("timestamp").and_then(serde_json::Value::as_str),
        );
        if !proto::is_message_event(&event.t) {
            return Ok(());
        }

        let Some(msg) = proto::parse_message(&event.t, &event.d) else {
            log::debug!(target: "qq", "无法解析的 QQ 消息事件 {}，已忽略", event.t);
            return Ok(());
        };

        if msg.message_id.is_empty() {
            log::debug!(target: "qq", "QQ 消息缺少 message_id，无法被动回复，已忽略");
            return Ok(());
        }

        // —— 准入判定 ——

        if msg.is_group() && self.config.group_require_mention && !msg.mentioned_bot {
            return Ok(());
        }

        if !self.config.allow_users.is_empty()
            && !self.config.allow_users.contains(&msg.sender_open_id)
        {
            log::info!(target: "qq", "消息准入拒绝：不在白名单，已忽略");
            return Ok(());
        }

        self.instance.ensure_current()?;
        if !self.inbound.claim(
            "qq",
            &self.config.official.app_id,
            msg.chat_type.as_str(),
            &msg.chat_id,
            &msg.message_id,
        )? {
            return Ok(());
        }

        if let Some(code) = msg.text.trim().strip_prefix("/bind ").map(str::trim) {
            return self.handle_binding(&msg, code, deadline).await;
        }

        // 纯附件且没有可识别图片：语音、文件、视频都不支持，明确告知而不是装死
        if msg.images.is_empty() && msg.attachment_count > 0 {
            self.reply(&msg, "目前只能处理文本和图片消息哦。", deadline)
                .await?;
            return Ok(());
        }

        if msg.text.trim().is_empty() && msg.images.is_empty() {
            return Ok(());
        }

        // 普通消息在准入、去重和绑定指令处理之后自动登记通讯录。
        self.instance.ensure_current()?;
        self.register_message(&msg);

        self.dispatch(msg, deadline).await
    }

    /// 纯图片先挂起并回一句询问，等用户补充文字
    async fn dispatch(&self, msg: IncomingMessage, deadline: Instant) -> Result<()> {
        let ack = self.config.image_ack_text.trim();
        let image_only = !msg.images.is_empty() && msg.text.trim().is_empty();
        if !image_only || ack.is_empty() {
            return self.run_engine(msg, deadline).await;
        }

        let pending_key = msg.pending_key();
        let mut saved = Vec::new();
        for attachment in &msg.images {
            match self
                .save_image(&msg, &attachment.url, &attachment.filename)
                .await
            {
                Ok(path) => saved.push(path),
                Err(e) => {
                    log::warn!(target: "qq", "图片下载失败: {e:#}");
                    self.reply(
                        &msg,
                        &format!("图片接收失败：{e:#}。可以重新发一次，或者直接用文字描述。"),
                        deadline,
                    )
                    .await?;
                    return Ok(());
                }
            }
        }

        // 同一聊天连发多张只询问一次
        let ask = {
            let mut pending = self.pending_images.lock().unwrap();
            let mut ask = false;
            for path in saved {
                ask |= pending.push(pending_key.clone(), path, Instant::now());
            }
            ask
        };

        if ask {
            // 这条是主动发送的确认语，不进入 Engine，也占用一次被动回复
            if let Err(e) = self.reply(&msg, ack, deadline).await {
                log::warn!(target: "qq", "发送图片确认文本失败: {e:#}");
            }
        }
        Ok(())
    }

    /// 取走某会话待处理的图片
    fn take_pending(&self, channel: &str) -> Vec<ChatAttachment> {
        self.pending_images
            .lock()
            .unwrap()
            .take(channel, Instant::now())
            .into_iter()
            .map(|path| ChatAttachment { path })
            .collect()
    }

    /// 处理 `/bind <配对码>`：仅当前连接实例的私聊生效；群聊中的指令静默忽略。
    async fn handle_binding(
        &self,
        msg: &IncomingMessage,
        code: &str,
        deadline: Instant,
    ) -> Result<()> {
        if msg.chat_type != proto::ChatType::C2c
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
                "qq",
                None,
                &msg.sender_open_id,
                &msg.chat_id,
                msg.sender_name.as_deref(),
                None,
            )?;
            Ok(())
        });
        let text = match &result {
            Ok(()) => "主人绑定成功，可以开始对话了。",
            Err(e) => e.channel_reply(),
        };
        if let Err(e) = self.reply(msg, text, deadline).await {
            log::warn!(target: "qq", "发送绑定结果提示失败: {e:#}");
        }
        Ok(())
    }

    /// 普通消息自动登记用户与对应会话；QQ 只提供发言人昵称，不提供会话名称。
    fn register_message(&self, msg: &IncomingMessage) {
        if let Err(e) = self.contacts.register_message(IncomingContact {
            channel: "qq",
            bot_id: None,
            chat_kind: incoming_chat_kind("qq", Some(msg.chat_type.as_str())),
            chat_id: (!msg.chat_id.is_empty()).then_some(msg.chat_id.as_str()),
            sender_id: (!msg.sender_open_id.is_empty()).then_some(msg.sender_open_id.as_str()),
            user_name: msg.sender_name.as_deref(),
            chat_name: None,
        }) {
            log::warn!(target: "qq", "自动登记通讯录失败: {e:#}");
        }
    }

    fn channel_key(&self, msg: &IncomingMessage) -> String {
        match self.config.session_mode {
            QqSessionMode::Unified => UNIFIED_CHANNEL.to_string(),
            QqSessionMode::Isolated => {
                sanitize_channel(&format!("qq_{}_{}", msg.chat_type.as_str(), msg.chat_id))
            }
        }
    }

    async fn run_engine(&self, msg: IncomingMessage, deadline: Instant) -> Result<()> {
        let channel = self.channel_key(&msg);

        // 同一会话串行。QQ 没有表情兜底，排队超限只能回一条文字
        let slot = self.slots.slot(&channel);
        if slot.waiting.fetch_add(1, Ordering::SeqCst) >= MAX_WAITING {
            slot.waiting.fetch_sub(1, Ordering::SeqCst);
            self.reply(
                &msg,
                "我这边排队的消息有点多，等我忙完这几条再来吧。",
                deadline,
            )
            .await?;
            return Ok(());
        }

        let mut cancelled = self.instance.cancelled();
        let _guard = tokio::select! {
            biased;
            _ = cancelled.wait_for(|stopped| *stopped) => {
                slot.waiting.fetch_sub(1, Ordering::SeqCst);
                return Ok(());
            }
            guard = slot.lock.lock() => guard,
        };
        slot.waiting.fetch_sub(1, Ordering::SeqCst);
        self.instance.ensure_current()?;

        let pending = self.take_pending(&msg.pending_key());
        self.drive(&msg, &channel, pending, deadline).await
    }

    async fn save_image(&self, msg: &IncomingMessage, url: &str, filename: &str) -> Result<String> {
        let bytes = self.api.download_image(url).await?;
        let stored = self.engine.file_store().save_image(SaveRequest {
            bytes: &bytes,
            original_name: filename,
            declared_mime: None,
            source: FileSource::Qq,
            session_id: None,
            message_id: Some(&msg.message_id),
        })?;
        Ok(stored.path)
    }

    /// 跑一次 ReAct 并把输出交给 QqOut
    async fn drive(
        &self,
        msg: &IncomingMessage,
        channel: &str,
        pending: Vec<ChatAttachment>,
        deadline: Instant,
    ) -> Result<()> {
        self.instance.ensure_current()?;
        self.engine.init_session().await?;
        self.instance.ensure_current()?;
        let attachment_owner = self.contacts.owner_open_id("qq").as_deref()
            == Some(msg.sender_open_id.as_str())
            && msg.attachment_target(true).is_some();
        let reply_attachments = self.config.official.reply_attachments && attachment_owner;
        let run = RunContext::new(
            Engine::new_run_id("qq"),
            msg.origin(),
            ReplyTarget::Qq {
                chat_id: msg.chat_id.clone(),
                msg_idx: msg.msg_idx.clone(),
                message_id: reply_attachments.then(|| msg.message_id.clone()),
            },
        );

        // 纯图允许空正文；下载提示和主动引用索引仅在当轮提供给模型。
        let mut model_text = msg.text.clone();
        let mut attachments = pending;
        for attachment in &msg.images {
            match self
                .save_image(msg, &attachment.url, &attachment.filename)
                .await
            {
                Ok(path) => attachments.push(ChatAttachment { path }),
                Err(_) => model_text.push_str("\n\n[图片下载失败，请重新发送]"),
            }
        }
        if let Some(hint) = msg.msg_idx_hint() {
            model_text.push_str("\n\n");
            model_text.push_str(&hint);
        }
        let delivery_files = if attachment_owner {
            // 两部分均由 QQ 下载入库；挂起部分已按私聊及发信人精确匹配。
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

        let stream_enabled = !msg.is_group() && self.config.official.stream_c2c;
        let mut out = QqOut::new(
            self.api.clone(),
            msg,
            stream_enabled,
            reply_attachments,
            deadline,
        );

        // on_event 是同步闭包，所有网络推送都放到 pump 里
        let (tx, mut rx) = mpsc::unbounded_channel::<EngineEvent>();
        let engine = self.engine.clone();
        let pump = tauri::async_runtime::spawn(async move {
            while let Some(ev) = rx.recv().await {
                match ev {
                    EngineEvent::MessageDelta { delta } => out.push(&delta).await,
                    EngineEvent::Done { result, delivery } => {
                        out.set_done(&result.message, delivery);
                        // Done 已经提交附件。不要等后续自动压缩消耗被动回复窗口。
                        return (None, out.finish(&engine, None).await);
                    }
                    EngineEvent::Stopped => out.push("\n\n（已停止）").await,
                    _ => {}
                }
            }
            (Some(out), false)
        });

        let run_result = self
            .engine
            .run_with_input_cancelled(input, run, self.instance.cancelled(), move |ev| {
                let _ = tx.send(ev);
            })
            .await;

        // 闭包随 run 结束被 drop，tx 关闭后 pump 自然退出
        let (out, mut sent) = pump.await.context("QQ 输出任务异常退出")?;
        let error_text = run_result.as_ref().err().map(|e| format!("{e:#}"));
        if let Some(e) = &error_text {
            log::error!(target: "qq", "ReAct 执行失败 channel={channel}: {e}");
        }

        if let Some(out) = out {
            sent = out.finish(&self.engine, error_text.as_deref()).await;
        }
        if !sent {
            log::warn!(target: "qq", "本次 QQ 回复没有成功发出任何内容 channel={channel}");
        }
        Ok(())
    }

    /// 发一条纯文本被动回复（seq=1）。只用于 Engine 之前的提示
    async fn reply(&self, msg: &IncomingMessage, text: &str, deadline: Instant) -> Result<()> {
        self.api
            .passive_text(
                &Target::new(msg.chat_type, msg.chat_id.clone()),
                text,
                &msg.message_id,
                1,
                deadline,
            )
            .await
            .map_err(|error| anyhow::anyhow!("QQ 提示发送结果：{error:?}"))
    }
}
