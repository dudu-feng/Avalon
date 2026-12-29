// 会话文件 IO：存储布局、原子读写与 active 会话初始化。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};

use super::{FileSessionStore, ACTIVE_SESSION_KEY};
use crate::session::{artifact, now_id_ts, SessionData, SessionStatus, SessionStructureError};

/// 同一目标的每次写入使用自己的临时文件。
pub(super) fn temp_path(path: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    path.with_extension(format!(
        "{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

pub(super) fn ensure_safe_session_id(id: &str) -> Result<()> {
    anyhow::ensure!(artifact::is_safe_id(id), "非法会话 ID: {id}");
    Ok(())
}

impl FileSessionStore {
    pub(super) fn session_path(&self) -> PathBuf {
        self.config.get().session_path()
    }
    pub(super) fn current_file(&self) -> PathBuf {
        self.session_path().join("current").join("main.json")
    }
    pub(super) fn history_dir(&self) -> PathBuf {
        self.session_path().join("history")
    }

    /// 纯读取。只有明确不存在时才返回空会话，损坏数据不在读取时移动。
    pub(super) fn read_current(&self) -> Result<SessionData> {
        let path = self.current_file();
        match self.read_session_file(&path) {
            Ok(data) => Ok(data),
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                Ok(SessionData::empty())
            }
            Err(e) => Err(e),
        }
    }

    /// 仅初始化允许隔离坏 JSON；隔离失败则保留原件并中止。
    pub(super) fn recover_current(&self) -> Result<SessionData> {
        match self.read_current() {
            Ok(data) => Ok(data),
            Err(error) if error.downcast_ref::<serde_json::Error>().is_some() => {
                let backup = self.preserve_file(&self.current_file(), "corrupt", true)?;
                log::warn!(target: "session", "损坏会话已保存在 {}", backup.display());
                Ok(SessionData::empty())
            }
            Err(error) => Err(error),
        }
    }

    /// 独占创建隔离目录，绝不覆盖之前的备份。只能清理本次创建的空目录。
    pub(super) fn preserve_file(
        &self,
        path: &Path,
        label: &str,
        move_source: bool,
    ) -> Result<PathBuf> {
        loop {
            let directory = path.with_extension(format!(
                "{label}-{}-{:032x}",
                now_id_ts(),
                rand::random::<u128>()
            ));
            match std::fs::create_dir(&directory) {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                result => result.context("创建会话备份目录失败")?,
            }
            let target = directory.join(path.file_name().context("会话备份缺少文件名")?);
            let result = if move_source {
                std::fs::rename(path, &target)
            } else {
                std::fs::copy(path, &target).map(|_| ())
            };
            if let Err(e) = result {
                let _ = std::fs::remove_dir(&directory);
                return Err(e).context("无法保全会话原件，操作已中止");
            }
            return Ok(target);
        }
    }

    pub(super) fn write_current(&self, data: &SessionData) -> Result<()> {
        self.write_session_file(&self.current_file(), data)
    }

    pub(super) fn ensure_active(&self) -> Result<SessionData> {
        let data = self.read_current()?;
        if data.status == SessionStatus::Active && !data.id.is_empty() {
            return Ok(data);
        }
        self.create_active_session()
    }

    /// 独占预留目录，秒级时间仅作排序；目录已占用时递增后缀。
    pub(super) fn allocate_session(&self, timestamp: &str) -> Result<SessionData> {
        let current = self.read_current()?;
        std::fs::create_dir_all(self.history_dir())?;
        for suffix in 0u64.. {
            let base = format!("{ACTIVE_SESSION_KEY}_{timestamp}");
            let id = if suffix == 0 {
                base
            } else {
                format!("{base}-{suffix:06}")
            };
            ensure_safe_session_id(&id)?;
            if current.id == id
                || self.delete_intent_path(&id).try_exists()?
                || self
                    .session_path()
                    .join("artifacts")
                    .join(&id)
                    .try_exists()?
            {
                continue;
            }
            match std::fs::create_dir(self.history_dir().join(&id)) {
                Ok(()) => return Ok(SessionData::new_active(id)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).context("预留新会话目录失败"),
            }
        }
        unreachable!()
    }

    pub(super) fn create_active_session(&self) -> Result<SessionData> {
        let fresh = self.allocate_session(&now_id_ts())?;
        let mut prepared = fresh.clone();
        prepared.status = SessionStatus::Inactive;
        self.write_session_index(&prepared)?;
        self.write_current(&fresh)?;
        self.finish_current_commit(&fresh, None);
        Ok(fresh)
    }

    pub(super) fn write_session_index(&self, data: &SessionData) -> Result<()> {
        ensure_safe_session_id(&data.id)?;
        self.write_session_file(&self.history_dir().join(&data.id).join("index.json"), data)
    }

    pub(super) fn write_session_file(&self, path: &Path, data: &SessionData) -> Result<()> {
        // 同 ID 的活跃文件决定写入布局；旧文件只有手动维护才转换。
        let mut previous = None;
        let mut extensions = serde_json::Map::new();
        let current = self.current_file();
        let index = self.history_dir().join(&data.id).join("index.json");
        for source in [current.as_path(), index.as_path()] {
            // 切换会话才需要从归档继承布局，正常写入不额外打开历史快照。
            if source == index && path == current && previous.is_some() {
                break;
            }
            let bytes = match std::fs::read(source) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).context("读取会话扩展字段失败"),
            };
            let saved: serde_json::Value = serde_json::from_slice(&bytes)?;
            if saved["id"].as_str() != Some(data.id.as_str()) {
                continue;
            }
            for (key, item) in saved.as_object().context("会话形状非法")? {
                if !matches!(key.as_str(), "id"|"status"|"title"|"compress_round"|"compressed"|"super_compressed"|"messages"|"turns"|"stats") {
                    extensions.entry(key.clone()).or_insert_with(|| item.clone());
                }
            }
            previous.get_or_insert(saved);
        }
        let mut value = if previous.as_ref().is_some_and(|v| v.get("turns").is_none()) {
            serde_json::to_value(data)?
        } else {
            super::turns::encode_session(data)
                .context(SessionStructureError("无法按轮保存会话".into()))?
        };
        // 旧阶段的展示投影可能只取最后一项，追加消息不能以投影覆盖原件。
        if let Some(stage) = previous.as_ref().and_then(|v| v.get("super_compressed")) {
            let projection = crate::session::types::deserialize_super_compressed(stage)?;
            if serde_json::to_value(projection)? == serde_json::to_value(&data.super_compressed)? {
                value["super_compressed"] = stage.clone();
            }
        }
        value.as_object_mut().context("会话形状非法")?.extend(extensions);
        self.write_atomic(path, &serde_json::to_vec_pretty(&value)?)
    }

    pub(super) fn write_atomic(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = temp_path(path);
        let result = (|| {
            std::fs::write(&tmp, bytes).context("写入会话临时文件失败")?;
            std::fs::rename(&tmp, path)
                .with_context(|| format!("原子替换会话文件失败: {}", path.display()))
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    /// 发布新 raw 前固定旧记录的推定轮次，保留尾部、统计和未知字段。
    pub(super) fn solidify_current_round(&self, data: &SessionData) -> Result<bool> {
        let path = self.current_file();
        let mut value: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        anyhow::ensure!(
            value["id"].as_str() == Some(data.id.as_str()),
            "当前会话已变化"
        );
        if value.get("compress_round").is_none() {
            value["compress_round"] = serde_json::json!(data.compress_round);
            self.write_atomic(&path, &serde_json::to_vec_pretty(&value)?)?;
        }
        Ok(value.get("turns").is_some())
    }

    pub(super) fn read_session_file(&self, path: &Path) -> Result<SessionData> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("读取会话文件失败: {}", path.display()))?;
        let value: serde_json::Value = serde_json::from_str(&content).with_context(|| {
            SessionStructureError(format!("解析会话文件失败: {}", path.display()))
        })?;
        self.decode_session_file(value)
    }

    pub(super) fn parse_session_value(&self, value: &serde_json::Value) -> Result<SessionData> {
        self.decode_session_file(value.clone())
    }

    fn decode_session_file(&self, value: serde_json::Value) -> Result<SessionData> {
        let infer_round = value.get("compress_round").is_none();
        let mut data = super::turns::decode_session(value)
            .map_err(|e| anyhow::anyhow!(SessionStructureError(format!("会话字段格式无效：{e:#}"))))?;
        if !data.id.is_empty() {
            ensure_safe_session_id(&data.id)?;
        }
        // 缺字段的旧记录以现有连续块推定；写回时保存推定轮次，避免默认为 0 后屏蔽历史。
        if infer_round && !data.id.is_empty() {
            let nums = self.raw_chunk_nums(&data.id)?;
            for (index, &n) in nums.iter().enumerate() {
                anyhow::ensure!(
                    n == index as u64 + 1,
                    SessionStructureError(format!("旧会话原始历史缺失块 {}", index + 1))
                );
                self.read_raw_chunk(&data.id, n)?;
            }
            data.compress_round = nums.len();
        }
        Ok(data)
    }
}
