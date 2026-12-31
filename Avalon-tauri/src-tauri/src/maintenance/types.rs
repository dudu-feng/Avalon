// 数据维护的共享类型。
//
// 这些类型直接作为 Tauri 命令的返回值序列化给前端；字段保持 snake_case，
// 与项目现有配置类型一致。内部扫描结果（CheckResult / SessionScan）不落盘。

use std::cell::RefCell;
use std::sync::atomic::AtomicBool;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use super::backup::BackupWriter;
use crate::channel::contact::ContactStore;
use crate::config::ConfigStore;
use crate::session::FileSessionStore;
use crate::vector::VectorStore;

/// 单项状态。仅在手动请求时返回。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemState {
    Ok,
    Pending,
    Warning,
    Blocked,
    Unknown,
}

impl ItemState {
    pub fn severity(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Pending => 1,
            Self::Warning => 2,
            Self::Blocked => 3,
            Self::Unknown => 4,
        }
    }

    pub fn worst(self, other: Self) -> Self {
        if other.severity() > self.severity() {
            other
        } else {
            self
        }
    }
}

/// 一次运行的总体结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Ok,
    Partial,
    Failed,
    Cancelled,
}

/// 进度阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressPhase {
    Prepare,
    Backup,
    Apply,
    Verify,
}

/// 扫描结果（内部使用，不直接返回前端）。
#[derive(Debug, Clone)]
pub struct CheckResult {
    pub state: ItemState,
    pub detail: String,
    pub files: usize,
    pub items: usize,
    pub bytes: u64,
}

impl CheckResult {
    pub fn new(state: ItemState, detail: impl Into<String>) -> Self {
        Self {
            state,
            detail: detail.into(),
            files: 0,
            items: 0,
            bytes: 0,
        }
    }

    pub fn with_counts(mut self, files: usize, items: usize, bytes: u64) -> Self {
        self.files = files;
        self.items = items;
        self.bytes = bytes;
        self
    }
}

/// 会话数据扫描结果：由 session 与 vector 两个检查项共享。
#[derive(Debug, Clone, Default)]
pub struct SessionScan {
    pub document_ids: Vec<String>,
    /// 参与扫描的会话文件数（current 的 json、history 的 index.json、chunks/*.json）
    pub session_files: usize,
    /// 可被向量化的普通块总数（index_text 非空）
    pub total_chunks: usize,
    /// 历史扫描对照仍验证旧形状统计；生产维护改用独立目标分类。
    #[cfg(test)]
    pub old_chunks: usize,
    #[cfg(test)]
    pub old_stage: usize,
    /// 文件字节数
    pub bytes: u64,
    /// 超过扫描上限时为 true
    pub truncated: bool,
    pub errors: Vec<String>,
}

/// 单项维护所需的依赖。
pub struct MaintenanceCtx<'a> {
    pub config: &'a ConfigStore,
    pub sessions: &'a FileSessionStore,
    pub vector: &'a dyn VectorStore,
    pub contacts: Option<&'a ContactStore>,
    /// 本次运行启用了备份时，步骤通过它把待改写文件写入备份目录
    pub backup: Option<&'a RefCell<BackupWriter>>,
    /// 运行期取消标志；步骤在批量循环中定期检查
    pub cancel: Option<&'a AtomicBool>,
}

impl<'a> MaintenanceCtx<'a> {
    pub fn new(
        config: &'a ConfigStore,
        sessions: &'a FileSessionStore,
        vector: &'a dyn VectorStore,
    ) -> Self {
        Self {
            config,
            sessions,
            vector,
            contacts: None,
            backup: None,
            cancel: None,
        }
    }

    pub fn with_contacts(mut self, contacts: &'a ContactStore) -> Self {
        self.contacts = Some(contacts);
        self
    }

    pub fn with_backup(mut self, backup: &'a RefCell<BackupWriter>) -> Self {
        self.backup = Some(backup);
        self
    }

    pub fn with_cancel(mut self, cancel: &'a AtomicBool) -> Self {
        self.cancel = Some(cancel);
        self
    }
}

/// 进度回调包装：把各步骤的局部进度补全为统一事件。
pub struct ProgressSink<'a> {
    initial_id: &'a str,
    pub backup_id: OnceLock<String>,
    pub action_id: &'a str,
    on_progress: &'a (dyn Fn(MaintenanceProgress) + Send + Sync),
}

impl<'a> ProgressSink<'a> {
    pub fn new(
        run_id: &'a str,
        action_id: &'a str,
        on_progress: &'a (dyn Fn(MaintenanceProgress) + Send + Sync),
    ) -> Self {
        Self {
            initial_id: run_id,
            backup_id: OnceLock::new(),
            action_id,
            on_progress,
        }
    }

    pub fn run_id(&self) -> &str {
        self.backup_id.get().map_or(self.initial_id, String::as_str)
    }

    pub fn emit(
        &self,
        phase: ProgressPhase,
        processed: usize,
        total: usize,
        current: impl Into<String>,
    ) {
        (self.on_progress)(MaintenanceProgress {
            run_id: self.run_id().to_string(),
            action_id: self.action_id.to_string(),
            phase,
            processed,
            total,
            current: current.into(),
            message: None,
        });
    }
}

// ============ 前端返回类型 ============

#[derive(Debug, Clone, Serialize)]
pub struct MaintenancePlan {
    pub can_run: bool,
    pub action_ids: Vec<String>,
    pub state: ItemState,
    pub files: usize,
    pub items: usize,
    pub bytes: u64,
    pub backup_bytes: u64,
    pub needs_idle: bool,
    pub will_backup: bool,
    pub notes: Vec<String>,
    pub requirements: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RunMaintenanceRequest {
    pub action_ids: Vec<String>,
    #[serde(default)]
    pub backup: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MaintenanceProgress {
    pub run_id: String,
    pub action_id: String,
    pub phase: ProgressPhase,
    pub processed: usize,
    pub total: usize,
    pub current: String,
    pub message: Option<String>,
}

/// 步骤执行结果（内部汇总用）。
#[derive(Debug, Clone, Default)]
pub struct StepApply {
    pub processed: usize,
    pub changed: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
    /// 步骤因收到取消请求而提前结束
    pub cancelled: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct StepReport {
    pub action_id: String,
    pub status: RunStatus,
    pub processed: usize,
    pub changed: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MaintenanceReport {
    pub run_id: String,
    pub status: RunStatus,
    pub steps: Vec<StepReport>,
    pub backup_path: Option<String>,
    pub started_at: String,
    pub finished_at: String,
}

/// 可恢复的历史备份。
#[derive(Debug, Clone, Serialize)]
pub struct BackupInfo {
    pub run_id: String,
    pub files: usize,
    pub bytes: u64,
    pub created_at: String,
}

/// 从备份恢复的结果。
#[derive(Debug, Clone, Serialize)]
pub struct RestoreReport {
    pub run_id: String,
    pub files: usize,
    pub bytes: u64,
    /// 恢复前自动保存当前版本的安全备份目录（仅包含被覆盖的已有文件）
    pub safety_backup: Option<String>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: String,
    pub bundle: Option<String>,
    pub steps: Vec<String>,
    pub app_version: String,
    pub started_at: String,
    pub finished_at: String,
    pub status: RunStatus,
    pub changed: usize,
    #[serde(default)]
    pub errors: Vec<String>,
    pub backup: Option<String>,
}
