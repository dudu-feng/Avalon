// FileSessionStore：会话文件 CRUD + 压缩 + 渐进式总结 + 限界上下文 + rebuild 编排
//
// 存储布局：current/{channel}.json（活跃）+ history/{id}/index.json（归档）+ history/{id}/raw/{chunk}.json（原始消息）。
// 依赖注入：config（动态读路径/阈值）+ llm（压缩时动态构建 client）+ vector（摘要入库）。

#![allow(dead_code)] // session 模块供未来 engine/tool 引用，当前无调用方，接入后移除

mod artifact_audit;
mod compress_ops;
mod files;
mod history;
mod index;
pub(crate) mod index_source;
pub(crate) mod maintenance_ops;
mod migration;
mod recall;
#[cfg(test)]
mod recovery_tests;

pub(crate) use maintenance_ops::{
    ChunkMigrationMode, ChunkMigrationProgress, ChunkMigrationStats,
};

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::config::ConfigStore;
use crate::llm::LlmState;
use crate::vector::{RebuildProgress, RebuildStats, VectorStore};

use super::context::ContextBudget;
use super::types::*;
use super::SessionStore;
use super::{artifact, ArtifactRead, RecallAccess, RecallTarget};

use files::ensure_safe_session_id;

/// 旧会话工具链清洗标记：存在即表示已扫描过，无需每次启动重复读全部历史
pub(crate) const TOOLCHAIN_CLEANUP_MARKER: &str = ".toolchain_cleanup_v1";

/// 统一会话的唯一活跃槽位文件（current/main.json）。
/// channel 只作为消息属性存在，不再参与文件分区。
pub(crate) const ACTIVE_SESSION_KEY: &str = "main";

/// 统一会话迁移标记：存在即表示旧 current 已归档合并完毕
pub(crate) const UNIFIED_SESSION_MARKER: &str = ".unified_session_v1";

/// 会话文件存储实现
pub struct FileSessionStore {
    config: ConfigStore,
    llm: LlmState,
    vector: Arc<dyn VectorStore>,
    #[cfg(test)]
    pub(crate) interrupt_after_raw: std::sync::atomic::AtomicBool,
}

impl FileSessionStore {
    pub fn new(config: ConfigStore, llm: LlmState, vector: Arc<dyn VectorStore>) -> Self {
        Self {
            config, llm, vector,
            #[cfg(test)]
            interrupt_after_raw: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// 从 session_id 提取时间戳（去掉任意 `{prefix}_` 前缀）
    ///
    /// 旧 id 可能以 app / feishu / qq 开头，迁移后仍保留原 id，不能按 main_ 硬切。
    fn doc_timestamp(&self, session_id: &str) -> String {
        super::session_timestamp(session_id).to_string()
    }

    /// 标题为「初始时间戳占位」或空时，用首条 user 消息截断生成（归档前调用，因 compress 会清空 messages）
    fn ensure_title(&self) -> Result<()> {
        let mut data = self.read_current()?;
        if data.id.is_empty() {
            return Ok(());
        }
        // 标题为空或等于初始时间戳占位（用户未手动改名）时，才用首条消息覆盖
        let default_ts = self.doc_timestamp(&data.id);
        if !data.title.is_empty() && data.title != default_ts {
            return Ok(());
        }
        let first = data.messages.iter().find_map(|m| match m {
            Message::User { content, .. } => Some(content.clone()),
            _ => None,
        });
        if let Some(content) = first {
            data.title = truncate_title(&content);
            self.write_current(&data)?;
        }
        Ok(())
    }

    /// 按 id 找到会话：优先 current（活跃副本比 history index 新），否则 history index
    fn locate_session(&self, id: &str) -> Result<SessionData> {
        let current = self.read_current()?;
        if current.id == id && current.status == SessionStatus::Active { return Ok(current); }
        let index = self.history_dir().join(id).join("index.json");
        if index.is_file() {
            let data = self.read_session_file(&index)?;
            anyhow::ensure!(data.id == id, "会话索引 ID 与目录不符");
            return Ok(data);
        }
        Err(anyhow::anyhow!("会话 '{id}' 不存在"))
    }

    /// 先保留旧会话的完整归档，调用方负责最终替换 current。
    async fn prepare_archive(&self) -> Result<Option<SessionData>> {
        let data = self.read_current()?;
        if data.id.is_empty() { return Ok(None); }
        if !session_empty(&data) {
            self.ensure_title()?;
            if let Err(e) = self.compress_session().await {
                log::warn!(target: "session", "归档压缩失败，保留原文: {e:#}");
            }
            let mut saved = self.read_current()?;
            saved.status = SessionStatus::Archived;
            self.write_session_index(&saved)?;
            return Ok(Some(saved));
        }
        Ok(Some(data))
    }

    fn cleanup_empty_session(&self, data: &SessionData) {
        if !session_empty(data) { return; }
        let dir = self.history_dir().join(&data.id);
        // 有 raw、工具或其他恢复材料时不以空会话名义递归删除。
        if let Ok(entries) = std::fs::read_dir(&dir) {
            let entries: Result<Vec<_>, _> = entries.collect();
            if let Ok(entries) = entries {
                if entries.iter().all(|e| e.file_name() == "index.json") {
                    let _ = std::fs::remove_file(dir.join("index.json"));
                    let _ = std::fs::remove_dir(dir);
                }
            }
        }
    }

    fn finish_current_commit(&self, data: &SessionData, previous: Option<&SessionData>) {
        if let Err(e) = self.write_session_index(data) {
            // current 已提交，不让调用者误以为切换没发生；列表直接以 current 为准。
            log::warn!(target: "session", "会话已提交，索引将在初始化时重试: {e:#}");
        }
        if let Some(previous) = previous { self.cleanup_empty_session(previous); }
    }

    fn reconcile_current_index(&self, data: &SessionData) -> Result<()> {
        let path = self.history_dir().join(&data.id).join("index.json");
        match self.read_session_file(&path) {
            Ok(saved) if saved.id == data.id && saved.status == data.status && saved.title == data.title => return Ok(()),
            Ok(saved) => {
                anyhow::ensure!(saved.id == data.id, "会话索引 ID 与目录不符");
                self.preserve_file(&path, "recovery", false)?;
            }
            Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|e|e.kind()==std::io::ErrorKind::NotFound) => {},
            Err(e) if e.downcast_ref::<serde_json::Error>().is_some() => { self.preserve_file(&path, "recovery", false)?; },
            Err(e) => return Err(e),
        }
        self.write_session_index(data)
    }

    /// 全部会话元信息：history 存档 + current 活跃，按 id 倒序去重
    fn all_session_metas(&self) -> Result<Vec<SessionMeta>> {
        let mut by_id: HashMap<String, SessionMeta> = HashMap::new();

        let history = self.history_dir();
        if history.is_dir() {
            for entry in std::fs::read_dir(&history).with_context(|| "读取 history 目录失败")? {
                let dir = entry.context("读取 history 条目失败")?.path();
                if !dir.is_dir() {
                    continue;
                }
                let index = dir.join("index.json");
                if !index.is_file() {
                    continue;
                }
                if let Ok(data) = self.read_session_file(&index) {
                    if data.id == dir.file_name().unwrap_or_default().to_string_lossy()
                        && !(data.status == SessionStatus::Inactive && session_empty(&data)) {
                        by_id.insert(data.id.clone(), meta_from(&data));
                    }
                }
            }
        }

        let current = self.read_current()?;
        for meta in by_id.values_mut() {
            if meta.status == SessionStatus::Active && meta.id != current.id {
                // 无法证明旧 Active 快照完整，先保留为待恢复，不自动开放删除。
                meta.status = SessionStatus::Inactive;
            }
        }
        if current.status == SessionStatus::Active && !current.id.is_empty() {
            by_id.insert(current.id.clone(), meta_from(&current));
        }

        let mut out: Vec<SessionMeta> = by_id.into_values().collect();
        out.sort_by(|a, b| b.id.cmp(&a.id));
        Ok(out)
    }
}

#[async_trait]
impl SessionStore for FileSessionStore {
    fn init_session(&self) -> Result<()> {
        let data = self.recover_current()?;
        if data.status == SessionStatus::Active && !data.id.is_empty() {
            self.reconcile_current_index(&data)?;
            return Ok(());
        }
        self.create_active_session()?;
        Ok(())
    }

    async fn create_session(&self) -> Result<SessionData> {
        let mut fresh = self.allocate_session(&super::now_id_ts())?;
        fresh.status = SessionStatus::Inactive;
        self.write_session_index(&fresh)?;
        let previous = self.prepare_archive().await?;
        fresh.status = SessionStatus::Active;
        self.write_current(&fresh)?;
        self.finish_current_commit(&fresh, previous.as_ref());
        Ok(fresh)
    }

    fn get_current_session(&self) -> Result<SessionData> {
        self.read_current()
    }

    fn update_current_session(&self, chat_history: &[Message]) -> Result<()> {
        let mut data = self.ensure_active()?;
        data.messages.extend_from_slice(chat_history);
        self.write_current(&data)
    }

    fn record_request_usage(
        &self,
        model: &str,
        usage: &crate::llm::TokenUsage,
    ) -> Result<()> {
        let mut data = self.read_current()?;
        if data.id.is_empty() {
            return Ok(());
        }

        data.stats = SessionStats {
            last_input_tokens: usage.input_tokens as usize,
            last_output_tokens: usage.output_tokens as usize,
            last_model: model.to_string(),
            last_request_at: chrono::Local::now().to_rfc3339(),
        };
        self.write_current(&data)
    }

    fn set_current_title(&self, title: &str) -> Result<()> {
        let mut data = self.ensure_active()?;
        if data.title == title {
            return Ok(());
        }
        data.title = title.to_string();
        self.write_current(&data)
    }

    async fn auto_compress_check(
        &self,
        anchor_tokens: usize,
        force: bool,
    ) -> Result<bool> {
        let cfg = self.config.get();
        let budget =
            ContextBudget::from_config(cfg.active_model_config(), &cfg.session_memory);
        if force || anchor_tokens >= budget.trigger_tokens {
            log::info!(
                target: "session",
                "输入锚点({anchor_tokens}) >= 触发线({})（force={force}），触发自动压缩...",
                budget.trigger_tokens
            );
            self.compress_session().await
        } else {
            Ok(false)
        }
    }

    async fn compress_session(&self) -> Result<bool> {
        self.compress_session_protecting(0).await
    }

    async fn compress_session_protecting(&self, protected_tail: usize) -> Result<bool> {
        self.compress(protected_tail).await
    }

    async fn save_current_session(&self) -> Result<()> {
        let previous = self.prepare_archive().await?;
        self.write_current(&SessionData::empty())?;
        if let Some(data) = previous.as_ref() { self.cleanup_empty_session(data); }
        Ok(())
    }

    fn rebuild_index(
        &self,
        on_progress: &(dyn Fn(RebuildProgress) + Send + Sync),
    ) -> Result<RebuildStats> {
        FileSessionStore::rebuild_index(self, on_progress)
    }

    fn list_sessions(&self) -> Result<Vec<SessionMeta>> {
        self.all_session_metas()
    }

    async fn switch_session(&self, id: &str) -> Result<SessionData> {
        ensure_safe_session_id(id)?;
        let current = self.read_current()?;
        if current.id == id && current.status == SessionStatus::Active { return Ok(current); }
        let src = self.history_dir().join(id).join("index.json");
        let mut target = self.read_session_file(&src)?;
        anyhow::ensure!(target.id == id, "会话索引 ID 与目录不符");
        anyhow::ensure!(target.status == SessionStatus::Archived, "此会话待恢复，暂时无法切换，原始记录已保留");
        // 仅对可信归档预检可写性，不能把旧活动占位转换成可删除归档。
        self.write_session_index(&target)?;
        let previous = self.prepare_archive().await?;
        target.status = SessionStatus::Active;
        self.write_current(&target)?;
        self.finish_current_commit(&target, previous.as_ref());
        Ok(target)
    }

    fn load_session_history(
        &self,
        id: &str,
        before_chunk: Option<u64>,
    ) -> Result<LoadHistoryResult> {
        ensure_safe_session_id(id)?;
        let (chunk, messages, has_earlier) = self.load_history_chunk(id, before_chunk)?;
        Ok(LoadHistoryResult { chunk, messages, has_earlier })
    }

    fn list_all_sessions(&self) -> Result<Vec<SessionMeta>> {
        self.all_session_metas()
    }

    fn read_session_raw_messages(&self, id: &str) -> Result<Vec<Message>> {
        ensure_safe_session_id(id)?;
        let data = self.locate_session(id)?;
        let mut messages = Vec::new();
        for n in self.committed_chunk_nums(id, data.compress_round)? {
            messages.extend(self.read_raw_chunk(id, n)?);
        }
        // raw 块是压缩前的历史，data.messages 是尚未压缩的尾部
        messages.extend(data.messages);
        Ok(messages)
    }

    fn read_session_raw_chunk(&self, id: &str, chunk: u64) -> Result<Vec<Message>> {
        ensure_safe_session_id(id)?;
        let data = self.locate_session(id)?;
        let current = self.read_current()?;
        anyhow::ensure!(
            data.status == SessionStatus::Archived
                || (current.id == id && data.status == SessionStatus::Active),
            "此会话待恢复"
        );
        let committed = self.committed_chunk_nums(id, data.compress_round)?;
        anyhow::ensure!(committed.contains(&chunk), "原始块未提交");
        self.read_raw_chunk(id, chunk)
    }

    fn write_tool_artifact(
        &self,
        session_id: &str,
        artifact_id: &str,
        content: &str,
    ) -> Result<ArtifactRef> {
        artifact::write(&self.session_path(), session_id, artifact_id, content)
    }

    fn tool_artifact_available(&self, session_id: &str, artifact: &ArtifactRef) -> bool {
        artifact.bytes <= recall::MAX_ARTIFACT_BYTES
            && artifact::is_available(&self.session_path(), session_id, artifact)
    }

    fn recallable_tool_artifacts(&self, session_id: &str, origin: &MessageOrigin, pending: &[Message]) -> HashSet<String> {
        recall::available(&self.session_path(), session_id, origin, pending).unwrap_or_default()
    }

    fn read_tool_artifact(
        &self,
        artifact_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<ArtifactRead> {
        let data = self.read_current()?;
        if data.id.is_empty() {
            anyhow::bail!("当前没有进行中的会话");
        }
        artifact::read(&self.session_path(), &data.id, artifact_id, offset, limit)
    }

    fn recall_tool_record(
        &self,
        session_id: &str,
        target: RecallTarget<'_>,
        access: RecallAccess<'_>,
    ) -> Result<String> {
        recall::read(&self.session_path(), session_id, target, access)
    }

    fn delete_session(&self, id: &str) -> Result<()> {
        ensure_safe_session_id(id)?;
        let dir = self.history_dir().join(id);
        let index = dir.join("index.json");

        let current = self.read_current()?;
        anyhow::ensure!(current.id != id, "当前会话不能删除");
        // 仅归档会话可删除（active 会话的 index 在 current / 或为占位，raw 需保留）
        let archived = index.is_file()
            && self
                .read_session_file(&index)
                .map(|d| d.id == id && d.status == SessionStatus::Archived)
                .unwrap_or(false);
        if !archived {
            return Err(anyhow::anyhow!("会话 '{id}' 非归档状态，无法删除"));
        }

        // 已有归档块若损坏仍拒绝删除，保留第三轮的原件保护。
        // 实际索引键由向量库枚举，不能依赖源文件清单完整。
        let chunk_dir = dir.join("chunks");
        if chunk_dir.try_exists()? {
            for entry in std::fs::read_dir(&chunk_dir)? {
                let path = entry?.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") { continue; }
                let content = std::fs::read_to_string(&path)?;
                let _: CompressedChunk = serde_json::from_str(&content)?;
            }
        }
        // 即使内存已删除，重试仍须落盘成功后才移除源记录。
        self.vector.delete_session(id).context("记忆索引清理失败，会话原件已保留，请重试")?;

        // ② 删目录
        if dir.is_dir() {
            std::fs::remove_dir_all(&dir)
                .with_context(|| format!("删除会话目录失败: {}", dir.display()))?;
        }

        // ③ 删该会话的工具结果 artifact（与 history 分开存放，需单独清理）
        let artifacts = self.session_path().join("artifacts").join(id);
        if artifacts.is_dir() {
            std::fs::remove_dir_all(&artifacts)
                .with_context(|| format!("删除工具结果目录失败: {}", artifacts.display()))?;
        }
        Ok(())
    }

    fn rename_session(&self, id: &str, title: &str) -> Result<()> {
        ensure_safe_session_id(id)?;
        let title = title.trim().to_string();
        if title.is_empty() {
            return Err(anyhow::anyhow!("标题不能为空"));
        }

        let current = self.read_current()?;
        let mut data = self.locate_session(id)?;
        data.title = title;
        if current.id == id && current.status == SessionStatus::Active {
            self.write_current(&data)?;
            self.finish_current_commit(&data, None);
            Ok(())
        } else {
            self.write_session_index(&data)
        }
    }

}

fn session_empty(data: &SessionData) -> bool {
    data.messages.is_empty() && data.compressed.is_empty() && data.super_compressed.is_none() && data.compress_round == 0
}

/// 从 chunk 字符串提取块编号："" 或 "merged_1_5" → 数字列表
pub(crate) fn extract_chunk_nums(chunk: &str) -> Vec<u64> {
    if let Some(rest) = chunk.strip_prefix("merged_") {
        rest.split('_').filter_map(|p| p.parse().ok()).collect()
    } else {
        chunk.parse().ok().into_iter().collect()
    }
}

/// raw/{chunk}.json 的信封结构（旧数据是裸 `Vec<Message>` 数组，读取时兼容）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RawChunkFile<M = Message> {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    chunk: String,
    #[serde(default)]
    created_at: String,
    messages: Vec<M>,
    #[serde(default)]
    artifact_ids: Vec<String>,
}

/// raw 文件内容：信封（新）或裸消息数组（旧）
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum RawChunkContent<M = Message> {
    Envelope(RawChunkFile<M>),
    Legacy(Vec<M>),
}

impl<M> RawChunkContent<M> {
    pub(crate) fn into_messages(self) -> Vec<M> {
        match self {
            RawChunkContent::Envelope(f) => f.messages,
            RawChunkContent::Legacy(messages) => messages,
        }
    }
}

/// 按插入顺序去重
fn dedup_keep_order(items: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    items.retain(|item| seen.insert(item.clone()));
}

/// 标题截断：首条消息前 N 字，超长加省略号（按字符，兼容中文）
fn truncate_title(s: &str) -> String {
    let mut chars = s.chars();
    let mut out: String = chars.by_ref().take(20).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out.trim().to_string()
}

/// 从 session_id 解析创建时间（epoch 秒）。id 形如 {channel}_{%Y-%m-%d-%H_%M_%S}
fn id_epoch(id: &str) -> i64 {
    let ts = super::session_timestamp(id);
    chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%d-%H_%M_%S")
        .ok()
        .and_then(|naive| naive.and_local_timezone(chrono::Local).single())
        .map(|dt| dt.timestamp())
        .unwrap_or(0)
}

/// 从会话数据构建列表元信息（标题空则回退时间戳）
fn meta_from(data: &SessionData) -> SessionMeta {
    let title = if data.title.is_empty() {
        super::session_timestamp(&data.id)
            .to_string()
    } else {
        data.title.clone()
    };
    SessionMeta {
        id: data.id.clone(),
        title,
        status: data.status,
        created_at: id_epoch(&data.id),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::files::temp_path;
    use super::*;

    /// 会话 ID 会直接拼进 history/{id}/...：必须挡住路径穿越与绝对路径。
    #[test]
    fn ensure_safe_session_id_rejects_path_traversal() {
        for id in [
            "",
            ".",
            "..",
            "../evil",
            "..\\evil",
            "a/b",
            "a\\b",
            "C:\\evil",
            "a b",
            "会话_1",
        ] {
            assert!(
                ensure_safe_session_id(id).is_err(),
                "{id:?} 应被拒绝"
            );
        }

        for id in [
            "main_2026-11-28-10_00_00",
            "terminal_2026-08-17-10_00_00",
            "abc-123",
        ] {
            assert!(
                ensure_safe_session_id(id).is_ok(),
                "{id:?} 应被接受"
            );
        }
    }

    /// 同目标并发写的临时文件必须互不相同，否则会互相截断。
    #[test]
    fn temp_path_is_unique_per_call() {
        let base = Path::new("session.json");
        let a = temp_path(base);
        let b = temp_path(base);
        assert_ne!(a, b);
        assert!(a.to_string_lossy().ends_with(".tmp"));
    }
}
