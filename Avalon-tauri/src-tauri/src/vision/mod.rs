// Agent 视觉模块
//
// 职责：图片预处理（本地）、视觉模型观察（远程）、观察缓存、会话附件构造。
// 设计见 doc/v0.7/03-vision-module.md。
//
// 依赖方向：vision 依赖 config / file / llm / usage，不反向依赖 engine。
// engine 只拿 VisionService 把附件变成当前轮消息内容。

mod cache;
mod ocr;
mod ocr_onnx;
mod prepare;
pub(crate) use prepare::decode_checked;
pub(crate) mod plan;
#[cfg(test)]
mod review6_b;
#[cfg(test)]
mod review6_d;
mod types;
mod understand;

#[allow(unused_imports)] // 供 engine / commands / 工具层按需引用
pub use ocr::{build_engine, OcrEngine, OcrHandle, OcrLine, OcrResult};
#[allow(unused_imports)]
pub use types::{
    Attachment, ChatAttachment, ImageProfile, Observation, PreparedImage, Thumbnail,
    VisionCapability, MAX_ATTACHMENTS_PER_MESSAGE, OBSERVATION_SCHEMA, OBSERVE_PROMPT_VERSION,
};
pub(crate) use understand::escape_untrusted;

use std::sync::{Arc, Mutex};

use tokio::sync::Semaphore;

use crate::config::{ConfigStore, ModelConfig, VisionConfig};
use crate::file::FileStore;
use crate::llm::LlmState;
use crate::usage::UsageStore;

type ExecutionAuthorization = dyn Fn() -> anyhow::Result<()> + Send + Sync;

/// 视觉能力的唯一入口。放进 Tauri State，engine / 命令 / 工具共享
#[derive(Clone)]
pub struct VisionService {
    pub(crate) config: ConfigStore,
    pub(crate) llm: LlmState,
    pub(crate) files: Arc<FileStore>,
    pub(crate) usage: Arc<UsageStore>,
    /// 限制并发视觉调用；固定 8，实际并发由配置里的 concurrency 在调用侧再收一次
    pub(crate) semaphore: Arc<Semaphore>,
    /// 串行化 phash 索引的「读 → 改 → 写」，避免并发观察互相覆盖条目
    pub(crate) index_lock: Arc<Mutex<()>>,
    /// 可选本地 OCR 引擎句柄。None 表示 OCR 未启用；句柄内部懒加载
    pub(crate) ocr: Option<Arc<OcrHandle>>,
    /// 仅对本轮实例生效；视觉层不依赖工具上下文或通讯录。
    execution_authorization: Option<Arc<ExecutionAuthorization>>,
}

impl VisionService {
    pub fn new(
        config: ConfigStore,
        llm: LlmState,
        files: Arc<FileStore>,
        usage: Arc<UsageStore>,
        ocr: Option<Arc<OcrHandle>>,
    ) -> Self {
        Self {
            config,
            llm,
            files,
            usage,
            semaphore: Arc::new(Semaphore::new(8)),
            index_lock: Arc::new(Mutex::new(())),
            ocr,
            execution_authorization: None,
        }
    }

    /// 本轮图片处理使用与聊天客户端相同的配置快照，等待期间不切换收图服务。
    pub(crate) fn snapshot(&self, cfg: crate::config::AppConfig) -> Self {
        Self {
            config: ConfigStore::from_config(cfg), llm: self.llm.clone(),
            files: self.files.clone(), usage: self.usage.clone(),
            semaphore: self.semaphore.clone(), index_lock: self.index_lock.clone(), ocr: self.ocr.clone(),
            execution_authorization: self.execution_authorization.clone(),
        }
    }

    /// 为一次工具执行注入动态授权，不改共享服务或配置快照。
    pub(crate) fn with_execution_authorization(
        &self,
        authorize: impl Fn() -> anyhow::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            execution_authorization: Some(Arc::new(authorize)),
            ..self.clone()
        }
    }

    fn authorize_execution(&self) -> anyhow::Result<()> {
        if let Some(authorize) = &self.execution_authorization {
            authorize()?;
        }
        Ok(())
    }

    /// 文件存储句柄（view_image 在 file_root 内解析相对路径）
    pub(crate) fn file_store(&self) -> &FileStore {
        &self.files
    }

    /// 当前生效的视觉配置（已归一化到安全范围）
    pub(crate) fn vision_config(&self) -> VisionConfig {
        self.config.get().vision.normalized()
    }

    /// 解析实际使用的视觉模型：
    ///   1. [vision].model 非空 → 按名字查；
    ///   2. 留空 → 活跃模型，但必须标记 supports_vision；
    ///   3. 都不满足 → None（视觉不可用）。
    pub fn resolve_model(&self) -> Option<ModelConfig> {
        plan::resolve_model(&self.config.get())
    }

    /// 前端据此决定附件入口是否显示
    pub fn capability(&self) -> VisionCapability {
        let cfg = self.config.get();
        let active_supports_vision = cfg
            .active_model_config()
            .map(|m| m.supports_vision)
            .unwrap_or(false);
        let model = plan::resolve_model(&cfg).map(|m| m.name);

        VisionCapability {
            enabled: cfg.vision.enabled && model.is_some(),
            model,
            active_supports_vision,
            // 配置有效且模型齐全才显示 OCR 能力；不触发模型加载
            ocr_enabled: self.ocr_available(),
            confirm_before_send: cfg.vision.confirm_before_send,
            recipients: plan::image_send_plan(&cfg),
        }
    }
}
