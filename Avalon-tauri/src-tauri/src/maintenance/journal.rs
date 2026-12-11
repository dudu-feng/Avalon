// 维护状态与运行记录。
//
// state.json 记录已成功应用的步骤版本；journal.jsonl 追加每次运行。
// 两者都不是数据的唯一真相：marker 与重新扫描仍能得出正确结论，
// 这里只补充完成时间、变更数量和运行历史。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::AppConfig;

use super::types::{RunRecord, RunStatus};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppliedStep {
    pub id: String,
    pub version: u32,
    pub status: RunStatus,
    pub applied_at: String,
    pub changed: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaintenanceState {
    #[serde(default = "default_schema")]
    pub schema: u32,
    #[serde(default)]
    pub applied: Vec<AppliedStep>,
}

fn default_schema() -> u32 {
    1
}

impl Default for MaintenanceState {
    fn default() -> Self {
        Self {
            schema: 1,
            applied: Vec::new(),
        }
    }
}

impl MaintenanceState {
    pub fn applied(&self, id: &str, version: u32) -> Option<&AppliedStep> {
        self.applied
            .iter()
            .find(|s| s.id == id && s.version >= version)
    }

    pub fn record(
        &mut self,
        id: &str,
        version: u32,
        status: RunStatus,
        changed: usize,
        skipped: usize,
    ) {
        let now = chrono::Local::now().to_rfc3339();
        if let Some(existing) = self.applied.iter_mut().find(|s| s.id == id) {
            existing.version = version;
            existing.status = status;
            existing.applied_at = now;
            existing.changed = changed;
            existing.skipped = skipped;
        } else {
            self.applied.push(AppliedStep {
                id: id.to_string(),
                version,
                status,
                applied_at: now,
                changed,
                skipped,
            });
        }
    }
}

/// data/maintenance
pub fn root(config: &AppConfig) -> PathBuf {
    config.data_root().join("maintenance")
}

pub fn state_path(root: &Path) -> PathBuf {
    root.join("state.json")
}

pub fn journal_path(root: &Path) -> PathBuf {
    root.join("journal.jsonl")
}

/// 启动体检提醒的日期标记：同一天最多提示一次，避免每次启动都弹通知。
pub fn reminder_path(root: &Path) -> PathBuf {
    root.join("reminder.date")
}

pub fn reminder_due(root: &Path) -> bool {
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    match fs::read_to_string(reminder_path(root)) {
        Ok(last) => last.trim() != today,
        Err(_) => true,
    }
}

pub fn mark_reminded(root: &Path) -> Result<()> {
    fs::create_dir_all(root).with_context(|| format!("创建维护目录失败: {}", root.display()))?;
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    fs::write(reminder_path(root), today)
        .with_context(|| format!("写入维护提醒标记失败: {}", root.display()))?;
    Ok(())
}

/// 读取状态文件。缺失或损坏时返回默认值 —— 扫描与 marker 才是真相来源。
pub fn load_state(root: &Path) -> MaintenanceState {
    let path = state_path(root);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            log::warn!(target: "maintenance", "维护状态文件解析失败，按空状态处理: {e}");
            MaintenanceState::default()
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => MaintenanceState::default(),
        Err(e) => {
            log::warn!(target: "maintenance", "读取维护状态失败: {e}");
            MaintenanceState::default()
        }
    }
}

pub fn save_state(root: &Path, state: &MaintenanceState) -> Result<()> {
    fs::create_dir_all(root).with_context(|| format!("创建维护目录失败: {}", root.display()))?;
    let path = state_path(root);
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(state)?)
        .with_context(|| format!("写入维护状态临时文件失败: {}", tmp.display()))?;
    fs::rename(&tmp, &path).with_context(|| format!("替换维护状态文件失败: {}", path.display()))?;
    Ok(())
}

pub fn append_run(root: &Path, record: &RunRecord) -> Result<()> {
    fs::create_dir_all(root).with_context(|| format!("创建维护目录失败: {}", root.display()))?;
    let path = journal_path(root);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("打开运行记录失败: {}", path.display()))?;
    writeln!(file, "{}", serde_json::to_string(record)?)
        .with_context(|| format!("追加运行记录失败: {}", path.display()))?;
    Ok(())
}

/// 最近 N 条运行记录，按时间倒序（新的在前）。
pub fn recent_runs(root: &Path, limit: usize) -> Vec<RunRecord> {
    let Ok(content) = fs::read_to_string(journal_path(root)) else {
        return Vec::new();
    };
    content
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<RunRecord>(line).ok())
        .take(limit)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "avalon_maintenance_journal_{name}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn state_roundtrip_and_update() {
        let root = temp_root("state");
        let mut state = load_state(&root);
        assert!(state.applied.is_empty());
        state.record("vector.rebuild", 1, RunStatus::Ok, 12, 0);
        save_state(&root, &state).unwrap();

        let loaded = load_state(&root);
        let row = loaded.applied("vector.rebuild", 1).unwrap();
        assert_eq!(row.changed, 12);

        let mut loaded = loaded;
        loaded.record("vector.rebuild", 1, RunStatus::Partial, 3, 2);
        assert_eq!(loaded.applied.len(), 1);
        assert_eq!(loaded.applied[0].changed, 3);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn reminder_is_once_per_day() {
        let root = temp_root("reminder");
        assert!(reminder_due(&root));
        mark_reminded(&root).unwrap();
        assert!(!reminder_due(&root));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn journal_keeps_newest_first() {
        let root = temp_root("journal");
        for (i, status) in [RunStatus::Ok, RunStatus::Partial].into_iter().enumerate() {
            let now = chrono::Local::now().to_rfc3339();
            append_run(
                &root,
                &RunRecord {
                    run_id: format!("run-{i}"),
                    bundle: None,
                    steps: vec!["vector.rebuild".into()],
                    app_version: "test".into(),
                    started_at: now.clone(),
                    finished_at: now,
                    status,
                    changed: i,
                    errors: Vec::new(),
                    backup: None,
                },
            )
            .unwrap();
        }
        let runs = recent_runs(&root, 10);
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].run_id, "run-1");
        assert_eq!(runs[1].run_id, "run-0");
        let _ = fs::remove_dir_all(root);
    }
}
