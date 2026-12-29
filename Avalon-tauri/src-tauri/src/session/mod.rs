// 会话管理模块
//
// 职责：会话文件生命周期（初始化/追加/归档）+ 自动压缩 + 渐进式总结（永恒会话）
// + 限界上下文 + 向量索引重建编排。
// 定义 SessionStore 契约（依赖反转：engine 依赖本模块的 trait），FileSessionStore 为落地实现。
// 依赖 llm（压缩）+ prompt（组装压缩提示词）+ vector（摘要入库）+ config（路径/阈值）。

#![allow(dead_code)] // session 模块供未来 engine/tool 引用，当前无调用方，接入后移除
#![allow(unused_imports)] // FileSessionStore 等 re-export 供外部模块引用，mod 内暂未使用

pub mod artifact;
pub mod compress;
pub mod context;
pub mod migrate;
pub mod store;
pub(crate) mod tool_context;
pub mod types;

use anyhow::Result;
use async_trait::async_trait;

use crate::vector::{RebuildProgress, RebuildStats};

pub use artifact::ArtifactRead;
pub use store::FileSessionStore;
pub use types::*;

pub enum RecallTarget<'a> {
    Artifact(&'a str),
    Arguments {
        tool_call_id: &'a str,
        run_id: Option<&'a str>,
    },
}

/// 调用方已完成实时主人校验；存储层检查记录来源与会话范围。
pub enum RecallAccess<'a> {
    Model(&'a MessageOrigin),
    Desktop,
}

/// 校验两条来源是否在同一回读范围内。运行 ID 仅用于定位调用。
pub fn recall_origin_matches(current: &MessageOrigin, saved: &MessageOrigin) -> bool {
    fn same_id(current: Option<&str>, saved: Option<&str>) -> bool {
        current.is_some_and(|id| !id.trim().is_empty() && Some(id) == saved)
    }

    if current.source != saved.source
        || current.trust != saved.trust
        || saved.trust == TrustLevel::Unknown
    {
        return false;
    }
    match saved.source {
        MessageSource::Desktop => saved.trust == TrustLevel::Owner,
        MessageSource::Task => same_id(current.task_id.as_deref(), saved.task_id.as_deref()),
        MessageSource::Wecom => {
            same_id(current.bot_id.as_deref(), saved.bot_id.as_deref())
                && matches!(saved.chat_type.as_deref(), Some("single" | "group"))
                && same_id(current.chat_type.as_deref(), saved.chat_type.as_deref())
                && same_id(current.chat_id.as_deref(), saved.chat_id.as_deref())
                && same_id(current.platform_sender(), saved.platform_sender())
        }
        MessageSource::Feishu | MessageSource::Qq => {
            same_id(current.chat_id.as_deref(), saved.chat_id.as_deref())
                && same_id(current.platform_sender(), saved.platform_sender())
        }
    }
}

/// 会话存储契约：engine 通过此 trait 操作会话（不依赖具体实现）
#[async_trait]
pub trait SessionStore: Send + Sync {
    /// 初始化：active 则复用，否则新建空会话（id = main_{timestamp}）
    fn init_session(&self) -> Result<()>;
    /// 新建会话：归档当前（若非空），再创建新的 active 会话（写 current + history 初始存档），返回新会话
    async fn create_session(&self) -> Result<SessionData>;
    /// 读取当前会话完整数据（供前端加载历史消息 / 判断会话状态）
    fn get_current_session(&self) -> Result<SessionData>;
    /// 持久化本轮 chat_history（追加到 messages 字段）
    fn update_current_session(&self, chat_history: &[Message]) -> Result<()>;
    /// 文件实现将正文与有效用量一次提交，其他存储沿用原有接口。
    fn update_current_with_usage(
        &self,
        messages: &[Message],
        usage: Option<(&str, &crate::llm::TokenUsage)>,
    ) -> Result<()> {
        self.update_current_session(messages)?;
        if let Some((model, usage)) = usage {
            self.record_request_usage(model, usage)?;
        }
        Ok(())
    }
    /// 记录一次真实请求用量（下一次请求的锚点）
    fn record_request_usage(
        &self,
        model: &str,
        usage: &crate::llm::TokenUsage,
    ) -> Result<()>;
    /// 自动压缩检查：输入锚点超过预算触发线（或 force）时压缩，返回是否触发
    async fn auto_compress_check(
        &self,
        anchor_tokens: usize,
        force: bool,
    ) -> Result<bool>;
    /// 主动压缩当前会话（不归档，仅压缩未压缩消息并入库），返回是否实际压缩（空会话返回 false）
    async fn compress_session(&self) -> Result<bool>;
    /// 主动压缩，同时保留末尾 `protected_tail` 条消息。默认实现仅支持无保护的压缩。
    async fn compress_session_protecting(&self, protected_tail: usize) -> Result<bool> {
        if protected_tail == 0 {
            self.compress_session().await
        } else {
            Ok(false)
        }
    }
    /// 归档当前会话（先压缩，写 history/{id}/index.json，重置 current）
    async fn save_current_session(&self) -> Result<()>;
    /// 重建向量索引：清空 + 重扫 history/current + 重新入库（维护操作，设置页触发）
    /// 逐 session 处理时经 on_progress 上报进度（跨 spawn_blocking 线程，回调须 Send + Sync）
    fn rebuild_index(
        &self,
        on_progress: &(dyn Fn(RebuildProgress) + Send + Sync),
    ) -> Result<RebuildStats>;
    /// 列出全部会话元信息（active 置顶 + 归档按时间倒序），供会话历史列表
    fn list_sessions(&self) -> Result<Vec<SessionMeta>>;
    /// 切换会话：归档当前（若非空），将目标历史会话设为 active 并返回其完整数据
    async fn switch_session(&self, id: &str) -> Result<SessionData>;
    /// 渐进式加载历史块：before_chunk=None 读最新块，否则读更早一块；返回块号 + 消息 + 是否还有更早
    fn load_session_history(
        &self,
        id: &str,
        before_chunk: Option<u64>,
    ) -> Result<LoadHistoryResult>;
    /// 列出全部会话（跨渠道，含活跃与归档），供智能体的会话历史工具使用
    fn list_all_sessions(&self) -> Result<Vec<SessionMeta>>;
    /// 读取会话的原始消息：所有 raw 压缩块 + 尚未压缩的 messages，按时间顺序合并。
    /// 与记忆检索返回的压缩摘要不同，这里给的是原文
    fn read_session_raw_messages(&self, id: &str) -> Result<Vec<Message>>;
    /// 读取归属可信且已提交的普通原文块。
    fn read_session_raw_chunk(&self, _id: &str, _chunk: u64) -> Result<Vec<Message>> {
        anyhow::bail!("原始记忆不可用")
    }
    /// 写入工具结果全文 artifact，返回引用信息（同一 id 覆盖）
    fn write_tool_artifact(
        &self,
        session_id: &str,
        artifact_id: &str,
        content: &str,
    ) -> Result<ArtifactRef>;
    /// 检查指定会话的 artifact 是否位于预期路径且字节数匹配，不读正文。
    fn tool_artifact_available(&self, _session_id: &str, _artifact: &ArtifactRef) -> bool {
        false
    }
    /// 对本次请求共用一次严格扫描；pending 是发送前保证提交的本轮记录。
    fn recallable_tool_artifacts(&self, _session_id: &str, _origin: &MessageOrigin, _pending: &[Message]) -> std::collections::HashSet<String> {
        std::collections::HashSet::new()
    }
    /// 读取当前会话的工具结果 artifact（只允许当前会话，防止跨会话读取）
    fn read_tool_artifact(
        &self,
        artifact_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<ArtifactRead>;
    /// 在授权范围内读取唯一的已保存工具记录，返回原文或已保存的参数 JSON。
    fn recall_tool_record(
        &self,
        session_id: &str,
        target: RecallTarget<'_>,
        access: RecallAccess<'_>,
    ) -> Result<String>;
    /// 删除归档会话（目录 + 向量库该会话 chunk 一并清理）
    fn delete_session(&self, id: &str) -> Result<()>;
    /// 重命名会话标题（活跃或归档均可）
    fn rename_session(&self, id: &str, title: &str) -> Result<()>;
    /// 设置当前活跃会话标题（ensure_active 后写入；幂等，标题不变则不落盘）
    fn set_current_title(&self, title: &str) -> Result<()>;
}

/// 由会话读取点标识格式错误，调用方无需额外扫描会话或分析底层错误文本。
#[derive(Debug)]
pub(crate) struct SessionStructureError(pub String);

impl std::fmt::Display for SessionStructureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

pub(crate) fn public_session_error(error: anyhow::Error) -> String {
    if error.is::<SessionStructureError>() {
        "会话结构异常，请在设置 → 数据维护中检查会话结构。".into()
    } else {
        error.to_string()
    }
}

/// 压缩公开边界只返回固定说明；完整原因保留在内部诊断。
pub fn public_compress_error(error: &anyhow::Error) -> String {
    log::warn!(target: "session", "上下文压缩失败: {error:#}");
    if error.is::<SessionStructureError>() {
        return "会话结构异常，请在设置 → 数据维护中检查会话结构。".into();
    }
    "上下文压缩失败，原始记录已保留，请稍后重试。".into()
}

/// 会话 ID 时间戳：YYYY-MM-DD-HH_MM_SS（下划线，文件名安全，字典序 = 时间序）
pub fn now_id_ts() -> String {
    chrono::Local::now().format("%Y-%m-%d-%H_%M_%S").to_string()
}

/// 兼容旧 ID 和同秒分配后缀；引用始终保留完整 ID。
pub fn session_timestamp(id: &str) -> &str {
    let ts = id.split_once('_').map(|x| x.1).unwrap_or(id);
    if let Some((base, suffix)) = ts.rsplit_once('-') {
        if suffix.len() >= 6 && suffix.bytes().all(|b| b.is_ascii_digit())
            && chrono::NaiveDateTime::parse_from_str(base, "%Y-%m-%d-%H_%M_%S").is_ok() {
            return base;
        }
    }
    ts
}
