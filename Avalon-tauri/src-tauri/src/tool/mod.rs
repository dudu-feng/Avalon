// Tool 工具层模块
//
// 职责：智能体基础操作工具（文件增删改查、目录列举、终端命令）+ 记忆检索工具
// （search_session_memory，接入 vector::MemoryIndex 检索契约），统一分发。
// 定义 engine 层所需的 ToolRegistry 契约（依赖反转：engine 依赖本模块的 trait，
// tool 不依赖 engine 的实现；记忆检索依赖 vector 的 MemoryIndex trait 而非具体实现）。

#![allow(dead_code)] // tool 模块部分工具供未来 engine 引用，接入后逐步移除

mod channel_send;
pub mod contact_tools;
pub mod diary_tools;
pub mod feishu_tools;
pub mod fs_tools;
pub mod history_tools;
pub mod memory_tools;
pub mod qq_tools;
pub mod registry;
pub mod sandbox;
pub mod scheduler_tools;
mod schema;
pub mod skill_tools;
pub mod soul_tools;
pub mod vision_tools;
pub mod web_tools;
mod wecom_tools;

use std::sync::{
    atomic::{AtomicUsize, Ordering::Relaxed},
    Arc,
};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::Value;

use crate::session::{MessageOrigin, MessageSource, TrustLevel};

/// 一次工具调用所在的上下文。
///
/// 保存当前身份和本轮工具状态，不参与消息路由、不落盘、不是消息信封。
/// 通讯录工具靠它判断非主人只能操作自己；渠道发送类工具靠它判断是否暴露。
#[derive(Clone)]
pub struct ToolContext {
    /// 当前渠道：feishu / qq / wecom / desktop / scheduler
    pub channel: String,
    /// engine 的会话键（current/{key}.json），用于默认读取「当前会话」原文
    pub session_key: String,
    /// 当前发言人 id，带渠道前缀（如 feishu:ou_xxx）；桌面/后台任务为 None
    pub sender_id: Option<String>,
    /// 当前发言人是否通讯录记录的主人。桌面端与后台任务默认是
    pub is_owner: bool,
    /// 精准回读使用引擎解析的来源和当前会话。
    pub(crate) recall_origin: Option<MessageOrigin>,
    pub(crate) recall_session_id: Option<String>,
    pub(crate) desktop_delivery: Option<Arc<crate::file::DesktopDeliveryRun>>,
    /// 本轮主动发送按实际动作保留逐项回执，跨模型批次和上下文 clone 共用。
    pub(crate) channel_sends: Arc<channel_send::SendState>,
}

impl ToolContext {
    /// 桌面端/后台任务：没有外部渠道发言人，按主人处理
    pub fn owner_desktop() -> Self {
        Self {
            channel: "desktop".to_string(),
            session_key: "main".to_string(),
            sender_id: None,
            is_owner: true,
            recall_origin: Some(MessageOrigin::desktop_owner()),
            recall_session_id: None,
            desktop_delivery: None,
            channel_sends: Arc::default(),
        }
    }

    /// 从已判定的消息来源构造工具上下文。
    ///
    /// 信任级别在 engine 层结合通讯录判定后写入 origin；该快照不会在同轮提权，
    /// 工具实际执行前仍复核外部渠道主人的当前绑定。
    pub fn from_origin(origin: &MessageOrigin) -> Self {
        let channel_kind = match origin.source {
            MessageSource::Feishu => "feishu",
            MessageSource::Qq => "qq",
            MessageSource::Wecom => "wecom",
            MessageSource::Task => "scheduler",
            MessageSource::Desktop => "desktop",
        };
        let channel_kind = origin.source.channel_prefix().unwrap_or(channel_kind);

        Self {
            channel: channel_kind.to_string(),
            session_key: "main".to_string(),
            sender_id: origin.contact_id(),
            is_owner: origin.trust == TrustLevel::Owner,
            recall_origin: Some(origin.clone()),
            recall_session_id: None,
            desktop_delivery: None,
            channel_sends: Arc::default(),
        }
    }

    pub(crate) fn desktop_delivery_allowed(&self) -> bool {
        self.is_owner && self.channel == "desktop"
    }

    /// 私人记忆只允许主人及已确认的渠道来源使用，不区分私聊或群聊。
    /// 非主人、缺失来源或未知会话类型仍拒绝，避免伪造上下文回读私人资料。
    pub(crate) fn private_memory_allowed(&self) -> bool {
        if !self.is_owner {
            return false;
        }
        match self.channel.as_str() {
            "desktop" | "scheduler" => true,
            "feishu" => self.recall_origin.as_ref().is_some_and(|origin| {
                origin.source == MessageSource::Feishu
                    && match origin.chat_type.as_deref() {
                        Some("p2p") => true,
                        Some("group") => origin
                            .chat_id
                            .as_deref()
                            .is_some_and(|chat| !chat.trim().is_empty()),
                        _ => false,
                    }
            }),
            "qq" => self.recall_origin.as_ref().is_some_and(|origin| {
                origin.source == MessageSource::Qq
                    && match origin.chat_type.as_deref() {
                        Some("c2c") => true,
                        Some("group") => origin
                            .chat_id
                            .as_deref()
                            .is_some_and(|chat| !chat.trim().is_empty()),
                        _ => false,
                    }
            }),
            "wecom" => self.recall_origin.as_ref().is_some_and(|origin| {
                origin.source == MessageSource::Wecom
                    && origin.bot_id.is_some()
                    && match origin.chat_type.as_deref() {
                        Some("single") => origin.chat_id == origin.sender_id,
                        Some("group") => origin
                            .chat_id
                            .as_deref()
                            .is_some_and(|chat| !chat.trim().is_empty()),
                        _ => false,
                    }
            }),
            _ => false,
        }
    }

    /// 当前渠道前缀；桌面/后台任务没有
    pub fn channel_prefix(&self) -> Option<&str> {
        match self.channel.as_str() {
            "feishu" | "qq" | "wecom" => Some(self.channel.as_str()),
            _ => None,
        }
    }
}

/// 只撤销外部渠道主人快照，不允许旧非主人轮次随绑定变化提权。
pub(crate) fn check_current_owner(
    ctx: &ToolContext,
    contacts: Option<&crate::channel::contact::ContactStore>,
) -> Result<(), String> {
    if ctx.is_owner {
        if let Some(channel) = ctx.channel_prefix() {
            let sender = ctx.sender_id.as_deref().unwrap_or_default();
            let raw = sender.strip_prefix(&format!("{channel}:")).unwrap_or(sender);
            let current_owner = contacts.is_some_and(|store| {
                if channel == "wecom" {
                    ctx.recall_origin.as_ref().is_some_and(|origin| {
                        origin.source == MessageSource::Wecom
                            && origin.contact_id().as_deref() == ctx.sender_id.as_deref()
                            && origin.bot_id.as_deref().zip(origin.platform_sender())
                                .is_some_and(|(bot, user)| store.is_wecom_owner(bot, user))
                    })
                } else { store.is_owner(channel, raw) }
            });
            if !current_owner {
                return Err("权限不足: 本轮主人身份已失效，请由当前主人重新发起操作".into());
            }
        }
    }
    Ok(())
}

/// 工具权限级别：非主人白名单只能放行 NonOwnerSafe。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolScope {
    NonOwnerSafe,
    OwnerOnly,
}

/// 工具名 → 权限级别。新增工具时必须在这里归类，默认按 OwnerOnly 处理。
pub fn tool_scope(name: &str) -> ToolScope {
    match name {
        "web_search" | "read_web_page" | "search_session_memory" => ToolScope::NonOwnerSafe,
        // read_tool_result 读的是全局 main 会话的 artifact，无法区分归属：
        // 非主人放行会读到主人轮次的完整工具输出，因此归为 OwnerOnly。
        _ => ToolScope::OwnerOnly,
    }
}

/// 一个模型批次中，工具已返回但仍由调度器持有的原文字节。
#[derive(Clone, Default)]
pub struct RawResultBytes(Arc<RawByteCounts>);

#[derive(Default)]
struct RawByteCounts {
    current: AtomicUsize,
    peak: AtomicUsize,
}

impl RawResultBytes {
    pub(crate) fn peak(&self) -> usize {
        self.0.peak.load(Relaxed)
    }

    fn retain(&self, bytes: usize) -> RawResultGuard {
        let previous = self.0.current.fetch_add(bytes, Relaxed);
        self.0.peak.fetch_max(previous + bytes, Relaxed);
        RawResultGuard {
            counts: self.clone(),
            bytes,
        }
    }
}

pub(crate) struct RawResultGuard {
    counts: RawResultBytes,
    bytes: usize,
}

impl Drop for RawResultGuard {
    fn drop(&mut self) {
        self.counts.0.current.fetch_sub(self.bytes, Relaxed);
    }
}

pub(crate) use fs_tools::FileSnapshot;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ToolProjectionEvidence {
    File(FileSnapshot),
    Directory { directories: usize, files: usize },
}

/// 已发送部分内容或没有可靠回执时，禁止在同一轮重复提交整批请求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeliveryFailure {
    Partial,
    Unconfirmed,
    Blocked,
}

/// 已开始执行的工具及其实际执行时间。
pub struct TimedToolResult {
    pub(crate) delivery_failure: Option<DeliveryFailure>,
    pub result: Result<String, String>,
    pub started: Instant,
    pub elapsed: Duration,
    pub(crate) raw_bytes: Option<RawResultGuard>,
    pub(crate) projection_evidence: Option<ToolProjectionEvidence>,
}

impl TimedToolResult {
    pub(crate) fn new(
        result: Result<String, String>,
        started: Instant,
        tracker: Option<&RawResultBytes>,
    ) -> Self {
        let elapsed = started.elapsed();
        let raw_bytes = tracker.map(|tracker| {
            tracker.retain(match &result {
                Ok(content) | Err(content) => content.len(),
            })
        });
        Self {
            result,
            started,
            elapsed,
            raw_bytes,
            projection_evidence: None,
            delivery_failure: None,
        }
    }
}

pub(crate) fn tool_execution_stopped(cancel: &tokio::sync::watch::Receiver<bool>) -> bool {
    *cancel.borrow() || cancel.has_changed().is_err()
}

pub(crate) async fn invoke_when_running(
    tools: &(impl ToolRegistry + ?Sized),
    ctx: &ToolContext,
    name: &str,
    arguments: &Value,
    cancel: &tokio::sync::watch::Receiver<bool>,
    tracker: Option<&RawResultBytes>,
) -> Option<TimedToolResult> {
    if tool_execution_stopped(cancel) {
        return None;
    }
    let started = Instant::now();
    let result = tools.invoke_tool_result(ctx, name, arguments).await;
    Some(TimedToolResult::new(result, started, tracker))
}

/// 工具注册表契约：engine 通过此 trait 调用工具（不依赖具体实现）
#[async_trait]
pub trait ToolRegistry: Send + Sync {
    /// 生成 OpenAI 原生 `tools` 参数（function.name + description + parameters JSON Schema）。
    /// 需要按上下文隐藏的工具（如非主人不暴露通讯录枚举）在这里过滤
    fn get_tools_schema(&self, ctx: &ToolContext) -> Vec<Value>;
    /// 按名字调用工具，区分成功内容与错误信息。
    async fn invoke_tool_result(
        &self,
        ctx: &ToolContext,
        name: &str,
        arguments: &Value,
    ) -> Result<String, String>;

    /// 返回 None 表示工具在实际开始前已收到停止信号。
    async fn invoke_scheduled(
        &self,
        ctx: &ToolContext,
        name: &str,
        arguments: &Value,
        cancel: &tokio::sync::watch::Receiver<bool>,
        tracker: Option<&RawResultBytes>,
    ) -> Option<TimedToolResult> {
        invoke_when_running(self, ctx, name, arguments, cancel, tracker).await
    }

    /// 请求工具在支持时附带用于结果投影的证据。
    async fn invoke_scheduled_observed(
        &self,
        ctx: &ToolContext,
        name: &str,
        arguments: &Value,
        cancel: &tokio::sync::watch::Receiver<bool>,
        tracker: Option<&RawResultBytes>,
    ) -> Option<TimedToolResult> {
        self.invoke_scheduled(ctx, name, arguments, cancel, tracker)
            .await
    }

    #[allow(dead_code)]
    async fn invoke_tool(&self, ctx: &ToolContext, name: &str, arguments: &Value) -> String {
        self.invoke_tool_result(ctx, name, arguments)
            .await
            .unwrap_or_else(|error| error)
    }
}

/// 仍以固定文本返回错误的工具，在注册表边界统一转换。
pub(crate) fn tool_failed(result: &str) -> bool {
    const FAIL_PREFIXES: &[&str] = &[
        "参数错误",
        "权限不足",
        "未找到工具",
        "读取文件失败",
        "写入文件失败",
        "删除文件失败",
        "获取目录内容失败",
        "执行命令失败",
        "执行命令超时",
        "记忆检索失败",
        "记忆检索未配置",
        "读取记忆详情失败",
        "记忆详情不存在",
        "记忆详情未配置",
        "会话历史读取失败",
        "会话历史未配置",
        "读取工具结果失败",
        "通讯录:",
        "通讯录未配置",
        "通讯录写入失败",
        "通讯录更新失败",
        "灵魂条目读取失败",
        "灵魂条目创建失败",
        "灵魂条目更新失败",
        "灵魂条目删除失败",
        "灵魂注册表未配置",
        "技能未配置",
        "技能加载失败",
        "技能参考加载失败",
        "技能创建失败",
        "技能更新失败",
        "技能删除失败",
        "技能安装失败",
        "定时任务未配置",
        "创建定时任务失败",
        "更新定时任务失败",
        "删除定时任务失败",
        "联网搜索未启用",
        "搜索失败",
        "读取网页失败",
        "尚未记录飞书主人",
        "尚未记录 QQ 主人",
        "飞书工具未配置",
        "QQ 工具未配置",
        "发送失败",
        "图片查看未启用",
        "图片输入未启用",
        "图片不在允许范围",
        "图片超过上限",
        "读取图片失败",
        "OCR 未启用",
        "OCR 引擎不可用",
        "OCR 失败",
    ];
    FAIL_PREFIXES
        .iter()
        .any(|prefix| result.starts_with(prefix))
}

#[allow(unused_imports)] // ToolSet 供未来 engine 显式引用
pub use registry::ToolSet;
/// 供 config::loader 校验白名单条目用（沙箱本身只在 tool 模块内部流转）
pub use sandbox::resolve_allowed_command;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn producer_tracks_overlapping_results_and_releases_on_drop() {
        let tracker = RawResultBytes::default();
        let first_tracker = tracker.clone();
        let second_tracker = tracker.clone();
        let first = tokio::task::spawn_blocking(move || {
            TimedToolResult::new(Ok("中文".into()), Instant::now(), Some(&first_tracker))
        });
        let second = tokio::task::spawn_blocking(move || {
            TimedToolResult::new(
                Err("test error".into()),
                Instant::now(),
                Some(&second_tracker),
            )
        });
        let (first, second) = tokio::join!(first, second);
        let total = "中文".len() + "test error".len();
        assert_eq!(tracker.peak(), total);
        assert_eq!(tracker.0.current.load(Relaxed), total);
        drop(first.unwrap());
        assert_eq!(tracker.0.current.load(Relaxed), "test error".len());
        drop(second.unwrap());
        assert_eq!(tracker.0.current.load(Relaxed), 0);
        assert!(TimedToolResult::new(Ok("x".into()), Instant::now(), None)
            .raw_bytes
            .is_none());
    }

    #[test]
    fn origin_drives_channel_and_owner() {
        // 统一到 main 会话后 channel 不再带渠道名，工具上下文靠 origin 识别来源与权限
        let origin = MessageOrigin::from_value(serde_json::json!({
            "source": "feishu",
            "sender_id": "feishu:ou_owner",
        }))
        .with_trust(TrustLevel::Owner);
        let ctx = ToolContext::from_origin(&origin);
        assert_eq!(ctx.channel, "feishu");
        assert_eq!(ctx.session_key, "main");
        assert_eq!(ctx.sender_id.as_deref(), Some("feishu:ou_owner"));
        assert!(ctx.is_owner);
    }

    #[test]
    fn non_owner_origin_is_not_owner() {
        let origin = MessageOrigin::from_value(serde_json::json!({
            "source": "qq",
            "sender_id": "qq:someone_else",
        }))
        .with_trust(TrustLevel::External);
        let ctx = ToolContext::from_origin(&origin);
        assert_eq!(ctx.channel, "qq");
        assert!(!ctx.is_owner);
    }

    #[test]
    fn scheduler_and_desktop_have_no_sender() {
        let task = MessageOrigin::task_owner(Some("daily".into()), Some("每日提醒".into()));
        let ctx = ToolContext::from_origin(&task);
        assert_eq!(ctx.channel, "scheduler");
        assert!(ctx.is_owner);

        let desktop = MessageOrigin::desktop_owner();
        let ctx = ToolContext::from_origin(&desktop);
        assert_eq!(ctx.channel, "desktop");
        assert!(ctx.is_owner);
    }

    #[test]
    fn whitelist_only_accepts_non_owner_safe_tools() {
        assert_eq!(tool_scope("web_search"), ToolScope::NonOwnerSafe);
        assert_eq!(tool_scope("read_tool_result"), ToolScope::OwnerOnly);
        assert_eq!(tool_scope("write_file"), ToolScope::OwnerOnly);
        assert_eq!(tool_scope("feishu_send_message"), ToolScope::OwnerOnly);
        assert_eq!(tool_scope("unknown_tool"), ToolScope::OwnerOnly);
    }
}
