// 心脏模块的类型契约
//
// 事件信封、事件种类、状态快照与 Provider / HealthCheck / HeartTask 接口。
// 这里不依赖任何业务模块 —— 依赖方向只能是业务模块 → Heart。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 快照契约版本。域快照是 `serde_json::Value`，结构变化靠它提示消费方
pub const HEART_SCHEMA_VERSION: u32 = 1;

/// 本地时间戳（RFC 3339）。日志与快照统一用本地时区，避免跨日对不上
pub fn now_ts() -> String {
    chrono::Local::now().to_rfc3339()
}

/// 事件级别。Debug 只发 Bus，不落 telemetry —— 心跳本身不该写盘
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl EventLevel {
    /// 是否写入结构化日志
    pub fn is_telemetry(self) -> bool {
        !matches!(self, Self::Debug)
    }
}

/// 统一事件信封：公共字段 + 由枚举展开的事件体。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartEvent {
    pub seq: u64,
    pub ts: String,
    pub level: EventLevel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(flatten)]
    pub kind: HeartEventKind,
}

/// 事件种类。序列化为 `kind: "run_finished"` 加平铺字段。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HeartEventKind {
    // —— 心脏自身 ——
    HeartStarted {
        interval_ms: u64,
    },
    HeartIdleChanged {
        idle: bool,
        interval_ms: u64,
    },
    /// Debug：仅 Bus，不写 telemetry
    HeartTick {
        interval_ms: u64,
        idle: bool,
        busy: bool,
    },
    HeartLag {
        lag_ms: u64,
        threshold_ms: u64,
    },
    StateChanged {
        domain: String,
        version: u64,
    },
    HealthChanged {
        component: String,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },

    // —— 引擎 ——
    RunQueued {
        run_id: String,
        source: String,
    },
    RunStarted {
        run_id: String,
        source: String,
    },
    RunFinished {
        run_id: String,
        source: String,
        ok: bool,
        stopped: bool,
        duration_ms: u64,
    },
    ToolInvoked {
        run_id: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        tool_call_id: String,
        tool: String,
        ok: bool,
        duration_ms: u64,
    },

    // —— 渠道 ——
    ChannelState {
        channel: String,
        state: String,
    },

    // —— 定时任务 ——
    TaskTriggered {
        task_id: String,
        name: String,
    },
    TaskFinished {
        task_id: String,
        ok: bool,
        stopped: bool,
        duration_ms: u64,
    },

    // —— 模块生命周期 / 错误 ——
    ModuleState {
        module: String,
        phase: String,
    },
    Error {
        scope: String,
        message: String,
    },
}

/// 健康探测结果
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthItem {
    pub component: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub checked_at: String,
}

/// 状态快照：前端、桌宠等消费方只读这一份
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeartSnapshot {
    pub schema_version: u32,
    pub seq: u64,
    pub updated_at: String,
    pub uptime_secs: u64,
    pub interval_ms: u64,
    pub idle: bool,
    pub busy: bool,
    /// domain → 域快照。新增域不需要改心脏类型
    pub domains: BTreeMap<String, Value>,
    pub health: Vec<HealthItem>,
}

/// 状态提供者：读取某个域的当前快照。
///
/// 约束：必须快速、无阻塞 IO。若底层可能读盘，模块需自建缓存或降低刷新频率。
pub trait StateProvider: Send + Sync {
    fn key(&self) -> &'static str;
    fn snapshot(&self) -> Value;
}

/// 闭包版 Provider，装配根不需要为每个域定义类型
pub struct FnProvider {
    key: &'static str,
    read: Box<dyn Fn() -> Value + Send + Sync>,
}

impl FnProvider {
    pub fn new(key: &'static str, read: impl Fn() -> Value + Send + Sync + 'static) -> Self {
        Self {
            key,
            read: Box::new(read),
        }
    }
}

impl StateProvider for FnProvider {
    fn key(&self) -> &'static str {
        self.key
    }

    fn snapshot(&self) -> Value {
        (self.read)()
    }
}

/// 健康检查：比 StateProvider 更重（可能探测/写盘），有独立间隔
pub trait HealthCheck: Send + Sync {
    fn key(&self) -> &'static str;
    fn interval(&self) -> Duration;
    fn check(&self) -> HealthItem;
}

/// 闭包版健康检查，返回 `Err(detail)` 即视为不健康
pub struct FnHealthCheck {
    key: &'static str,
    interval: Duration,
    probe: Box<dyn Fn() -> Result<(), String> + Send + Sync>,
}

impl FnHealthCheck {
    pub fn new(
        key: &'static str,
        interval: Duration,
        probe: impl Fn() -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            key,
            interval,
            probe: Box::new(probe),
        }
    }
}

impl HealthCheck for FnHealthCheck {
    fn key(&self) -> &'static str {
        self.key
    }

    fn interval(&self) -> Duration {
        self.interval
    }

    fn check(&self) -> HealthItem {
        let (ok, detail) = match (self.probe)() {
            Ok(()) => (true, None),
            Err(e) => (false, Some(e)),
        };
        HealthItem {
            component: self.key.to_string(),
            ok,
            detail,
            checked_at: now_ts(),
        }
    }
}

/// 心跳周期任务。
///
/// `idle_eligible = false` 表示固定周期（调度检查必须 30s）；
/// `true` 表示空闲时按 `idle_interval` 降频。
/// `run` 必须短小，长任务自行 spawn。
pub struct HeartTask {
    pub name: &'static str,
    pub interval: Duration,
    pub idle_eligible: bool,
    pub run: Arc<dyn Fn() + Send + Sync>,
}

impl HeartTask {
    pub fn new(
        name: &'static str,
        interval: Duration,
        idle_eligible: bool,
        run: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            name,
            interval,
            idle_eligible,
            run: Arc::new(run),
        }
    }
}
