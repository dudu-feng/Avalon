// 向量数据库模块
//
// 职责：会话记忆的向量存储与检索（semantic / keyword / hybrid）。
// 定义 VectorStore（存储）+ MemoryIndex（检索）契约，InMemoryStore 为自研轻量实现，
// trait 抽象预留 sqlite 扩展（config.vector.backend 抉择）。
// 依赖 embedding 的 Embedder 做文本编码（依赖反转：消费 trait，不关心模型）。

#![allow(dead_code)] // 供未来 session/tool 引用，当前无调用方，接入后移除
#![allow(unused_imports)] // MemoryDoc 等 re-export 供外部模块使用，mod 内暂未引用

pub mod doc;
pub mod memory;
pub mod search;

use std::sync::Arc;

use anyhow::{anyhow, Result};

use crate::config::{AppConfig, SearchMode, VectorBackend};
use crate::embedding::EmbedderHandle;

pub use doc::{MemoryDoc, MemoryHit, RebuildProgress, RebuildStats};
pub use memory::InMemoryStore;

/// 检索契约：检索工具（04 search_session_memory）依赖，只读语义
pub trait MemoryIndex: Send + Sync {
    /// 三模式检索，topk 结果按分数降序
    fn search(
        &self,
        query: &str,
        mode: SearchMode,
        topk: usize,
        time_range: &str,
    ) -> Result<Vec<MemoryHit>>;
    /// 按 doc_id 读取完整文档（详情工具用）
    fn get(&self, doc_id: &str) -> Result<Option<MemoryDoc>>;
    /// 清空索引（扫描 session 文件的重建编排在 session 层）
    fn rebuild(&self) -> Result<RebuildStats>;
}

/// 存储契约：session 模块（未来）写入依赖，MemoryIndex 的超集
pub trait VectorStore: MemoryIndex {
    fn insert(
        &self,
        doc_id: &str,
        text: &str,
        keywords: &[String],
        timestamp: &str,
    ) -> Result<()>;
    /// 显式分离语义向量文本与检索/详情文本：
    /// - `embed_text` 控制嵌入模型输入（≤450 字，避免 512 token 截断）；
    /// - `index_text` 作为 description 落库，供 BM25 与详情读取；
    /// - `timestamp` 传普通块的 time_range，未知传空串，不用会话时间兜底。
    fn insert_indexed(
        &self,
        doc_id: &str,
        embed_text: &str,
        index_text: &str,
        keywords: &[String],
        timestamp: &str,
    ) -> Result<()>;
    fn upsert(
        &self,
        doc_id: &str,
        text: &str,
        keywords: &[String],
        timestamp: &str,
    ) -> Result<()>;
    fn delete(&self, doc_id: &str) -> Result<()>;
    fn batch_delete(&self, doc_ids: &[String]) -> Result<()>;
    /// 按实际索引键精确删除一个会话的全部文档，缺失源块不影响清理。
    fn delete_session(&self, session_id: &str) -> Result<()>;
    /// 在来源扫描前取得版本，覆盖扫描与编码期间的并发写入。
    fn index_revision(&self) -> u64;
    /// 在隔离候选中编码全部文档，仅在来源版本未变化时完整发布。
    fn replace_index(&self, documents: Vec<IndexDocument>, revision: u64) -> Result<()>;
    /// 当前文档键，供完整一致性体检使用。
    fn document_ids(&self) -> Vec<String>;
    /// 当前记录数
    fn len(&self) -> usize;
}

pub struct IndexDocument {
    pub id: String,
    pub embed_text: String,
    pub description: String,
    pub keywords: Vec<String>,
    pub timestamp: String,
}

/// 按 config.vector.backend 构造向量库，同时返回两个视角：
/// `Arc<dyn VectorStore>` 供 session 写入，`Arc<dyn MemoryIndex>` 供 tool 检索（只读）。
/// 二者共享同一底层实例（同源 Arc，仅 trait 视角收窄）。
pub fn build(
    config: &AppConfig,
    handle: EmbedderHandle,
) -> Result<(Arc<dyn VectorStore>, Arc<dyn MemoryIndex>)> {
    match config.vector.backend {
        VectorBackend::Memory => {
            let path = config.vector_db_path().join("memory.bin");
            let store: Arc<InMemoryStore> = Arc::new(InMemoryStore::open(&path, handle)?);
            let memory: Arc<dyn MemoryIndex> = store.clone();
            let vector: Arc<dyn VectorStore> = store;
            Ok((vector, memory))
        }
        VectorBackend::Sqlite => Err(anyhow!("sqlite 后端尚未实现（预留扩展）")),
    }
}
