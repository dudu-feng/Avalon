// 心脏模块
//
// 职责：
//   - Pulse：进程内唯一时钟，驱动固定/自适应周期任务
//   - Bus：低频事件的发布/订阅
//   - Vitals：各模块状态快照与健康探测
//   - Telemetry：结构化事件日志（JSONL）
//
// 依赖方向：业务模块 → Heart。Heart 不 use 任何业务模块，
// Provider / 健康检查由装配根（lib.rs）注册。

mod bus;
mod pulse;
mod telemetry;
mod types;
mod vitals;

pub use types::*;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant as StdInstant, SystemTime, UNIX_EPOCH};

use serde_json::json;
use tauri::{AppHandle, Emitter};
use tokio::sync::broadcast;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::config::HeartConfig;

use bus::Bus;
use pulse::Pulse;
use telemetry::Telemetry;
use vitals::Vitals;

pub struct Heart {
    cfg: HeartConfig,
    bus: Bus,
    vitals: Vitals,
    telemetry: Option<Telemetry>,
    tasks: RwLock<Vec<Arc<HeartTask>>>,
    activity: Notify,
    last_activity_ms: AtomicI64,
    busy: AtomicBool,
    idle: AtomicBool,
    started: AtomicBool,
    seq: AtomicU64,
    tick_seq: AtomicU64,
    started_at: StdInstant,
    app: OnceLock<AppHandle>,
    state_dirty: AtomicBool,
}

impl Heart {
    /// 创建心脏。此时还不启动任何循环 —— AppHandle 要等 setup 才可用。
    pub fn new(cfg: HeartConfig, telemetry_dir: PathBuf) -> Arc<Self> {
        let cfg = cfg.normalized();
        let telemetry = if cfg.telemetry_enabled {
            Some(Telemetry::new(&cfg, telemetry_dir))
        } else {
            None
        };
        let bus = Bus::new(cfg.event_capacity);

        Arc::new(Self {
            cfg,
            bus,
            vitals: Vitals::new(),
            telemetry,
            tasks: RwLock::new(Vec::new()),
            activity: Notify::new(),
            last_activity_ms: AtomicI64::new(now_ms()),
            busy: AtomicBool::new(false),
            idle: AtomicBool::new(false),
            started: AtomicBool::new(false),
            seq: AtomicU64::new(0),
            tick_seq: AtomicU64::new(0),
            started_at: StdInstant::now(),
            app: OnceLock::new(),
            state_dirty: AtomicBool::new(false),
        })
    }

    /// setup 阶段注入 AppHandle（与 Engine::attach_app 同款）
    pub fn attach_app(&self, app: AppHandle) {
        let _ = self.app.set(app);
    }

    /// 启动 Pulse、状态桥与前端事件桥。重复调用无副作用。
    pub fn start(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }

        // 先订阅再发 HeartStarted，保证首条事件也能到达前端
        let event_rx = self.bus.subscribe();

        // 启动即拉一次，避免快照在首个 tick 前只有 system 域
        self.refresh_vitals();
        self.run_health_checks(Instant::now());

        self.publish(
            EventLevel::Info,
            None,
            HeartEventKind::HeartStarted {
                interval_ms: self.cfg.base_interval_secs * 1000,
            },
        );

        let this = self.clone();
        tauri::async_runtime::spawn(async move {
            Pulse::new(this).run().await;
        });

        let this = self.clone();
        tauri::async_runtime::spawn(async move {
            state_bridge(this).await;
        });

        let this = self.clone();
        tauri::async_runtime::spawn(async move {
            event_bridge(this, event_rx).await;
        });
    }

    // —— 事件 ——

    /// 发布事件：Bus + Telemetry。返回全局序号
    pub fn publish(
        &self,
        level: EventLevel,
        trace_id: Option<String>,
        kind: HeartEventKind,
    ) -> u64 {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let event = Arc::new(HeartEvent {
            seq,
            ts: now_ts(),
            level,
            trace_id,
            kind,
        });

        self.bus.publish(event.clone());
        if let Some(telemetry) = &self.telemetry {
            telemetry.publish(event);
        }
        seq
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<HeartEvent>> {
        self.bus.subscribe()
    }

    // —— 状态 ——

    pub fn register_provider(&self, provider: Arc<dyn StateProvider>) {
        self.vitals.register_provider(provider);
    }

    pub fn register_check(&self, check: Arc<dyn HealthCheck>) {
        self.vitals.register_check(check);
    }

    /// 模块主动上报状态。内容变化才发 StateChanged 并标记前端脏位
    pub fn push_state(&self, domain: &str, value: serde_json::Value) {
        if let Some(version) = self.vitals.push_state(domain, value) {
            self.state_dirty.store(true, Ordering::Relaxed);
            self.publish(
                EventLevel::Info,
                None,
                HeartEventKind::StateChanged {
                    domain: domain.to_string(),
                    version,
                },
            );
        }
    }

    pub fn snapshot(&self) -> HeartSnapshot {
        let idle = self.is_idle();
        let interval_ms = self.current_interval_ms(idle);
        let mut snapshot = self.vitals.snapshot(
            self.seq.load(Ordering::Relaxed),
            idle,
            self.is_busy(),
            self.started_at.elapsed().as_secs(),
            interval_ms,
        );

        // system 域由心脏自己维护，不需要注册 Provider
        snapshot.domains.insert(
            "system".to_string(),
            json!({
                "version": env!("CARGO_PKG_VERSION"),
                "base_interval_ms": self.cfg.base_interval_secs * 1000,
                "idle_interval_ms": self.cfg.idle_interval_secs * 1000,
                "tick_seq": self.tick_seq.load(Ordering::Relaxed),
            }),
        );
        snapshot
    }

    // —— 周期任务与活动 ——

    pub fn register_task(&self, task: HeartTask) {
        self.tasks
            .write()
            .expect("heart tasks lock poisoned")
            .push(Arc::new(task));
    }

    /// 记录一次活动：把 adaptive 排期拉回基线并唤醒下一次 tick
    pub fn note_activity(&self, _source: &str) {
        self.last_activity_ms.store(now_ms(), Ordering::Relaxed);
        self.activity.notify_one();
    }

    pub fn set_busy(&self, busy: bool) {
        let was_busy = self.busy.swap(busy, Ordering::Relaxed);
        if busy == was_busy {
            return;
        }
        // busy 本身要进快照，active_runs 等域也随 run 生命周期变化，
        // 立即刷新一次，前端不必等到下一个 30s tick
        self.state_dirty.store(true, Ordering::Relaxed);
        self.refresh_vitals();
        if busy {
            self.activity.notify_one();
        }
    }

    pub fn is_idle(&self) -> bool {
        self.idle.load(Ordering::Relaxed)
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Relaxed)
    }

    pub fn config(&self) -> &HeartConfig {
        &self.cfg
    }

    // —— 内部（Pulse 使用）——

    fn tasks_snapshot(&self) -> Vec<Arc<HeartTask>> {
        self.tasks
            .read()
            .expect("heart tasks lock poisoned")
            .clone()
    }

    fn activity_notified(&self) -> &Notify {
        &self.activity
    }

    fn compute_idle(&self) -> bool {
        if self.busy.load(Ordering::Relaxed) {
            return false;
        }
        let threshold =
            self.cfg.idle_after_ticks as i64 * self.cfg.base_interval_secs as i64 * 1000;
        now_ms() - self.last_activity_ms.load(Ordering::Relaxed) >= threshold
    }

    fn set_idle(&self, idle: bool) {
        if self.idle.swap(idle, Ordering::Relaxed) != idle {
            // idle 是快照字段，变化时推一帧
            self.state_dirty.store(true, Ordering::Relaxed);
        }
    }

    fn current_interval_ms(&self, idle: bool) -> u64 {
        if idle {
            self.cfg.idle_interval_secs * 1000
        } else {
            self.cfg.base_interval_secs * 1000
        }
    }

    fn bump_tick(&self) {
        self.tick_seq.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn refresh_vitals(&self) {
        let (changed, panicked) = self.vitals.refresh_providers();
        for (domain, version) in changed {
            self.state_dirty.store(true, Ordering::Relaxed);
            self.publish(
                EventLevel::Info,
                None,
                HeartEventKind::StateChanged { domain, version },
            );
        }
        for domain in panicked {
            self.publish(
                EventLevel::Error,
                None,
                HeartEventKind::Error {
                    scope: format!("heart.provider.{domain}"),
                    message: "provider panic".to_string(),
                },
            );
        }
    }

    fn run_health_checks(&self, now: Instant) {
        for item in self.vitals.run_checks(now) {
            // 健康状态属于快照；仅有健康变化时也要让状态桥推送。
            self.state_dirty.store(true, Ordering::Relaxed);
            let level = if item.ok {
                EventLevel::Info
            } else {
                EventLevel::Warn
            };
            self.publish(
                level,
                None,
                HeartEventKind::HealthChanged {
                    component: item.component,
                    ok: item.ok,
                    detail: item.detail,
                },
            );
        }
    }
}

/// 状态合帧推送：最多每 `state_push_interval_ms` 一次
async fn state_bridge(heart: Arc<Heart>) {
    let interval = Duration::from_millis(heart.cfg.state_push_interval_ms.max(100));
    loop {
        tokio::time::sleep(interval).await;
        if !heart.state_dirty.swap(false, Ordering::Relaxed) {
            continue;
        }
        if let Some(app) = heart.app.get() {
            let snapshot = heart.snapshot();
            let _ = app.emit("heart-state", &snapshot);
        }
    }
}

/// 只把对前端有意义的事件送到 `heart-event`；
/// 工具调用与心跳节拍继续走各自的通道，避免与 session-event 重复。
async fn event_bridge(heart: Arc<Heart>, mut rx: broadcast::Receiver<Arc<HeartEvent>>) {
    loop {
        match rx.recv().await {
            Ok(event) => {
                if !should_emit_frontend(&event.kind) {
                    continue;
                }
                if let Some(app) = heart.app.get() {
                    let _ = app.emit("heart-event", event.as_ref());
                }
            }
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                log::warn!(target: "heart.bus", "前端事件桥落后 {skipped} 条，已跳过");
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

fn should_emit_frontend(kind: &HeartEventKind) -> bool {
    matches!(
        kind,
        HeartEventKind::RunStarted { .. }
            | HeartEventKind::RunFinished { .. }
            | HeartEventKind::ChannelState { .. }
            | HeartEventKind::TaskTriggered { .. }
            | HeartEventKind::TaskFinished { .. }
            | HeartEventKind::HealthChanged { .. }
            | HeartEventKind::Error { .. }
    )
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod review8_tests {
    use super::*;

    #[test]
    fn health_changes_dirty_snapshot_but_unchanged_checks_do_not() {
        let mut cfg = crate::config::default_config().heart;
        cfg.telemetry_enabled = false;
        let heart = Heart::new(cfg, PathBuf::new());
        let healthy = Arc::new(AtomicBool::new(true));
        let flag = healthy.clone();
        heart.register_check(Arc::new(FnHealthCheck::new(
            "synthetic_dir",
            Duration::from_secs(300),
            move || {
                if flag.load(Ordering::Relaxed) {
                    Ok(())
                } else {
                    Err("synthetic unavailable".into())
                }
            },
        )));
        let now = Instant::now();
        heart.run_health_checks(now);
        assert!(heart.snapshot().health[0].ok);
        assert!(heart.state_dirty.swap(false, Ordering::Relaxed));
        let first_seq = heart.snapshot().seq;

        heart.run_health_checks(now + Duration::from_secs(301));
        assert!(!heart.state_dirty.swap(false, Ordering::Relaxed));
        assert_eq!(heart.snapshot().seq, first_seq);

        healthy.store(false, Ordering::Relaxed);
        heart.run_health_checks(now + Duration::from_secs(602));
        assert!(!heart.snapshot().health[0].ok);
        assert!(heart.snapshot().seq > first_seq);
        assert!(heart.state_dirty.swap(false, Ordering::Relaxed));
        let failed_seq = heart.snapshot().seq;

        heart.run_health_checks(now + Duration::from_secs(903));
        assert!(!heart.state_dirty.swap(false, Ordering::Relaxed));
        assert_eq!(heart.snapshot().seq, failed_seq);

        healthy.store(true, Ordering::Relaxed);
        heart.run_health_checks(now + Duration::from_secs(1204));
        assert!(heart.snapshot().health[0].ok);
        assert!(heart.state_dirty.swap(false, Ordering::Relaxed));
        assert!(heart.snapshot().seq > failed_seq);
    }
}
