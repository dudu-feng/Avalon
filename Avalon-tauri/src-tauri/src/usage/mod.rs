// 用量统计模块
//
// 独立于会话生命周期的 token 聚合层：每次对话收尾时按「天 × 模型」增量累加，
// 供首页控制台报表按模型/日期查询消耗。设计要点（见 doc/v0.2/03-usage-stats-module.md）：
//   - 报表常驻内存；写入前重读累计值，避免旧快照覆盖外部变化；
//   - 每次增量先独立保全，再以唯一身份合并，读取失败或恢复重试不会覆盖原件或重复累计；
//   - 旁路失败静默：record_usage 失败只记日志，绝不把 chat 主流程带崩。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::llm::{CacheUsage, TokenUsage};

/// 单个模型在某天的累计用量（u64 累计，避免长期溢出）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_usage: Option<CacheUsage>,
    #[serde(default)]
    pub requests: u64,
    #[serde(flatten)]
    extra: HashMap<String, serde_json::Value>,
}

/// 报表查询返回的一行（展平 date + model + 用量），前端直接映射表格/图
#[derive(Debug, Clone, Serialize)]
pub struct DailyUsageRow {
    pub date: String,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub reasoning_tokens: u64,
    pub cached_tokens: u64,
    pub cache_usage: Option<CacheUsage>,
    pub requests: u64,
}

/// usage.json 磁盘结构：顶层 daily 包装（为将来扩展非 daily 统计留空间）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct UsageFile {
    #[serde(default)]
    daily: HashMap<String, HashMap<String, ModelUsage>>,
    #[serde(default)]
    applied_deltas: std::collections::BTreeSet<String>,
    #[serde(flatten)]
    extra: HashMap<String, serde_json::Value>,
}

mod persistence;

#[derive(Default)]
struct UsageState {
    view: UsageFile,
    // 尚未成功保全的增量留在内存，下次写入按原 ID 重试。
    unsaved: Vec<persistence::Delta>,
}

/// 用量统计存储：内存累计 + 即时原子写
pub struct UsageStore {
    path: PathBuf,
    file: Mutex<UsageState>,
}

impl UsageStore {
    /// 只有明确缺失才视为空表。失败不阻断聊天，也不授权覆盖原件。
    pub fn new(path: PathBuf) -> Self {
        let mut state = UsageState::default();
        if let Err(e) = persistence::recover(&path, &mut state) {
            log::warn!(target: "usage", "用量历史暂不可用，统计不完整，待恢复后合并增量: {e}");
        }
        Self {
            path,
            file: Mutex::new(state),
        }
    }

    /// 收尾调用：内存累加 + 原子写（实时落盘）
    pub fn record_usage(&self, model: &str, usage: &TokenUsage) -> Result<()> {
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        self.record_usage_on(model, usage, &today)
    }

    /// 按指定日期累加（抽出日期参数，便于单测覆盖跨天分桶）
    pub(crate) fn record_usage_on(
        &self,
        model: &str,
        usage: &TokenUsage,
        date: &str,
    ) -> Result<()> {
        let mut state = self.file.lock().unwrap();
        let delta = persistence::Delta::new(model, usage, date);
        delta.apply(&mut state.view);
        state.unsaved.push(delta);
        persistence::recover(&self.path, &mut state)
    }

    /// 报表读取：直接读内存，返回最近 days 天（日期升序、同天按模型名升序，无数据的天跳过）
    pub fn query_daily(&self, days: usize) -> Vec<DailyUsageRow> {
        let state = self.file.lock().unwrap();
        let file = &state.view;
        let mut dates: Vec<&String> = file.daily.keys().collect();
        dates.sort();
        // %Y-%m-%d 字典序即时间序，取最近 days 天
        let start = dates.len().saturating_sub(days);
        let mut rows = Vec::new();
        for date in dates.into_iter().skip(start) {
            if let Some(models) = file.daily.get(date) {
                let mut names: Vec<&String> = models.keys().collect();
                names.sort();
                for name in names {
                    let u = &models[name];
                    rows.push(DailyUsageRow {
                        date: date.clone(),
                        model: name.clone(),
                        input_tokens: u.input_tokens,
                        output_tokens: u.output_tokens,
                        total_tokens: u.total_tokens,
                        reasoning_tokens: u.reasoning_tokens,
                        cached_tokens: u.cached_tokens,
                        cache_usage: u.cache_usage,
                        requests: u.requests,
                    });
                }
            }
        }
        rows
    }
}

#[cfg(test)]
mod storage_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_coverage_survives_reloading_legacy_daily_totals() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("avalon-usage-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("usage.json");
        std::fs::write(
            &path,
            r#"{"daily":{"2026-08-20":{"m":{"input_tokens":100,"cached_tokens":20}}}}"#,
        )
        .unwrap();
        let store = UsageStore::new(path.clone());
        assert!(store.query_daily(1)[0].cache_usage.is_none());
        let usage = TokenUsage {
            input_tokens: 40,
            cache_usage: Some(CacheUsage {
                input_tokens: 40,
                cached_tokens: 0,
                samples: 1,
            }),
            ..Default::default()
        };
        store.record_usage_on("m", &usage, "2026-08-20").unwrap();
        let rows = UsageStore::new(path).query_daily(1);
        assert_eq!((rows[0].input_tokens, rows[0].cached_tokens), (140, 20));
        let cache = rows[0].cache_usage.unwrap();
        assert_eq!(
            (cache.input_tokens, cache.cached_tokens, cache.samples),
            (40, 0, 1)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
