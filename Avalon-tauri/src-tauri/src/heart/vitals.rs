// 状态中心
//
// 两路来源：模块主动 push_state（变化即上报），Pulse 周期调用 Provider 拉取兜底。
// 变化检测以 serde_json::Value 相等为准，低频下开销可接受。

use std::collections::{BTreeMap, HashMap};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, RwLock};

use serde_json::{json, Value};
use tokio::time::Instant;

use super::types::{
    now_ts, HealthCheck, HealthItem, HeartSnapshot, StateProvider, HEART_SCHEMA_VERSION,
};

struct DomainState {
    value: Value,
    version: u64,
}

pub struct Vitals {
    domains: RwLock<BTreeMap<String, DomainState>>,
    providers: RwLock<Vec<Arc<dyn StateProvider>>>,
    checks: RwLock<Vec<Arc<dyn HealthCheck>>>,
    last_checks: Mutex<HashMap<String, Instant>>,
    health: RwLock<BTreeMap<String, HealthItem>>,
}

impl Vitals {
    pub fn new() -> Self {
        Self {
            domains: RwLock::new(BTreeMap::new()),
            providers: RwLock::new(Vec::new()),
            checks: RwLock::new(Vec::new()),
            last_checks: Mutex::new(HashMap::new()),
            health: RwLock::new(BTreeMap::new()),
        }
    }

    pub fn register_provider(&self, provider: Arc<dyn StateProvider>) {
        self.providers
            .write()
            .expect("heart providers lock poisoned")
            .push(provider);
    }

    pub fn register_check(&self, check: Arc<dyn HealthCheck>) {
        self.checks
            .write()
            .expect("heart checks lock poisoned")
            .push(check);
    }

    /// 写入一个域快照。内容相同返回 None，变化返回新版本号
    pub fn push_state(&self, domain: &str, value: Value) -> Option<u64> {
        let mut domains = self.domains.write().expect("heart domains lock poisoned");
        match domains.get(domain) {
            Some(prev) if prev.value == value => None,
            Some(prev) => {
                let version = prev.version + 1;
                domains.insert(domain.to_string(), DomainState { value, version });
                Some(version)
            }
            None => {
                domains.insert(domain.to_string(), DomainState { value, version: 1 });
                Some(1)
            }
        }
    }

    /// 遍历 Provider 拉取所有域。
    /// 返回（变化的域及新版本，发生 panic 的域）。
    pub fn refresh_providers(&self) -> (Vec<(String, u64)>, Vec<String>) {
        let providers = self
            .providers
            .read()
            .expect("heart providers lock poisoned")
            .clone();

        let mut changed = Vec::new();
        let mut panicked = Vec::new();
        for provider in providers {
            let key = provider.key();
            let value = catch_unwind(AssertUnwindSafe(|| provider.snapshot()));
            let value = match value {
                Ok(value) => value,
                Err(_) => {
                    panicked.push(key.to_string());
                    json!({ "error": "provider panic" })
                }
            };
            if let Some(version) = self.push_state(key, value) {
                changed.push((key.to_string(), version));
            }
        }
        (changed, panicked)
    }

    /// 执行到期的健康检查。只返回结果发生变化（或首次执行）的项
    pub fn run_checks(&self, now: Instant) -> Vec<HealthItem> {
        let checks = self
            .checks
            .read()
            .expect("heart checks lock poisoned")
            .clone();

        let mut changed = Vec::new();
        for check in checks {
            let key = check.key().to_string();
            let due = {
                let mut last = self.last_checks.lock().expect("heart checks lock poisoned");
                match last.get(&key) {
                    Some(at) if now.saturating_duration_since(*at) < check.interval() => false,
                    _ => {
                        last.insert(key.clone(), now);
                        true
                    }
                }
            };
            if !due {
                continue;
            }

            let mut item = match catch_unwind(AssertUnwindSafe(|| check.check())) {
                Ok(item) => item,
                Err(_) => HealthItem {
                    component: key.clone(),
                    ok: false,
                    detail: Some("check panic".to_string()),
                    checked_at: now_ts(),
                },
            };
            // component 以注册时的 key 为准，避免 check 实现里写错
            item.component = key.clone();
            item.checked_at = now_ts();

            let is_changed = {
                let mut health = self.health.write().expect("heart health lock poisoned");
                let prev = health.get(&key);
                let is_changed = prev
                    .map(|p| p.ok != item.ok || p.detail != item.detail)
                    .unwrap_or(true);
                health.insert(key, item.clone());
                is_changed
            };
            if is_changed {
                changed.push(item);
            }
        }
        changed
    }

    pub fn snapshot(
        &self,
        seq: u64,
        idle: bool,
        busy: bool,
        uptime_secs: u64,
        interval_ms: u64,
    ) -> HeartSnapshot {
        let domains = self
            .domains
            .read()
            .expect("heart domains lock poisoned")
            .iter()
            .map(|(k, v)| (k.clone(), v.value.clone()))
            .collect();

        let health = self
            .health
            .read()
            .expect("heart health lock poisoned")
            .values()
            .cloned()
            .collect();

        HeartSnapshot {
            schema_version: HEART_SCHEMA_VERSION,
            seq,
            updated_at: now_ts(),
            uptime_secs,
            interval_ms,
            idle,
            busy,
            domains,
            health,
        }
    }
}

impl Default for Vitals {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heart::{FnHealthCheck, FnProvider};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn push_state_detects_changes_and_bumps_version() {
        let vitals = Vitals::new();

        assert_eq!(
            vitals.push_state("engine", json!({ "busy": false })),
            Some(1)
        );
        assert_eq!(vitals.push_state("engine", json!({ "busy": false })), None);
        assert_eq!(
            vitals.push_state("engine", json!({ "busy": true })),
            Some(2)
        );

        let snapshot = vitals.snapshot(9, false, true, 12, 30_000);
        assert_eq!(snapshot.seq, 9);
        assert_eq!(snapshot.domains["engine"]["busy"], true);
    }

    #[test]
    fn provider_panic_is_isolated_to_its_domain() {
        let vitals = Vitals::new();
        vitals.register_provider(Arc::new(FnProvider::new(
            "engine",
            || json!({ "pending": 1 }),
        )));
        vitals.register_provider(Arc::new(FnProvider::new("bad", || {
            panic!("boom");
        })));

        let (changed, panicked) = vitals.refresh_providers();

        assert!(changed.iter().any(|(domain, _)| domain == "engine"));
        assert_eq!(panicked, vec!["bad".to_string()]);

        let snapshot = vitals.snapshot(1, false, false, 0, 30_000);
        assert_eq!(snapshot.domains["engine"]["pending"], 1);
        assert_eq!(snapshot.domains["bad"]["error"], "provider panic");
    }

    #[test]
    fn health_checks_respect_interval_and_report_changes() {
        let vitals = Vitals::new();
        let healthy = Arc::new(AtomicBool::new(true));
        let flag = healthy.clone();
        vitals.register_check(Arc::new(FnHealthCheck::new(
            "data_dir",
            Duration::from_secs(5),
            move || {
                if flag.load(Ordering::Relaxed) {
                    Ok(())
                } else {
                    Err("数据目录不可写".to_string())
                }
            },
        )));

        let t0 = Instant::now();
        let first = vitals.run_checks(t0);
        assert_eq!(first.len(), 1);
        assert!(first[0].ok);
        assert_eq!(first[0].component, "data_dir");

        // 未到间隔不重复执行，也不产生变化
        assert!(vitals.run_checks(t0 + Duration::from_secs(1)).is_empty());

        healthy.store(false, Ordering::Relaxed);
        let changed = vitals.run_checks(t0 + Duration::from_secs(6));
        assert_eq!(changed.len(), 1);
        assert!(!changed[0].ok);
        assert_eq!(changed[0].detail.as_deref(), Some("数据目录不可写"));

        // 结果不变时不再上报
        assert!(vitals.run_checks(t0 + Duration::from_secs(12)).is_empty());
    }
}
