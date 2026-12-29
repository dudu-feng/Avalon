// InMemoryStore：自研轻量内存索引 + bincode 持久化
//
// 存储布局：单一 RwLock<Index> 保护三份状态（docs + 倒排 + 文档长度），
// 规避多锁交叉的死锁风险。检索走 search.rs 纯函数；写入维护三态并全量落盘。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result};

use crate::config::SearchMode;
use crate::embedding::{Embedder, EmbedderHandle};

use super::doc::{MemoryDoc, MemoryHit, RebuildStats};
use super::search;
use super::{MemoryIndex, VectorStore};

/// 内存索引的完整状态（单锁保护，读写一致）
struct Index {
    /// doc_id → MemoryDoc
    docs: HashMap<String, MemoryDoc>,
    /// 倒排索引：bigram → (doc_id → tf)
    inverted: HashMap<String, HashMap<String, u32>>,
    /// doc_id → bigram 数量（BM25 文档长度）
    doc_len: HashMap<String, usize>,
}

impl Index {
    fn new() -> Self {
        Self {
            docs: HashMap::new(),
            inverted: HashMap::new(),
            doc_len: HashMap::new(),
        }
    }

    fn clear(&mut self) {
        self.docs.clear();
        self.inverted.clear();
        self.doc_len.clear();
    }

    /// 平均文档长度（BM25 归一化）
    fn avgdl(&self) -> f32 {
        if self.doc_len.is_empty() {
            1.0
        } else {
            self.doc_len.values().sum::<usize>() as f32 / self.doc_len.len() as f32
        }
    }
}

/// 文档索引词项：description bigram + keywords bigram（重复一次做字段加权）。
///
/// keywords 是模型给出的检索锚点，只出现在 embed_text 里，description 不包含；
/// 若只索引 description，关键词检索会始终漏掉这些锚点。
fn doc_terms(doc: &MemoryDoc) -> Vec<String> {
    let mut terms = search::bigrams(&doc.description);
    for keyword in &doc.keywords {
        let kw_terms = search::bigrams(keyword);
        terms.extend(kw_terms.iter().cloned());
        terms.extend(kw_terms);
    }
    terms
}

/// 从索引中移除某 doc（清理其倒排贡献 + 文档长度），返回是否真的移除过
fn remove_from_index(index: &mut Index, doc_id: &str) {
    if let Some(doc) = index.docs.remove(doc_id) {
        for term in doc_terms(&doc) {
            if let Some(posting) = index.inverted.get_mut(&term) {
                posting.remove(doc_id);
                if posting.is_empty() {
                    index.inverted.remove(&term);
                }
            }
        }
        index.doc_len.remove(doc_id);
    }
}

/// 自研轻量向量库（重资源仅 embedder，由调用方 Arc 注入；索引本身轻量）
pub struct InMemoryStore {
    index: RwLock<Index>,
    revision: AtomicU64,
    /// 持久化文件路径
    path: PathBuf,
    /// 串行化落盘：并发写若共用临时文件会互相截断，rename 还可能用旧快照覆盖新快照
    persist_lock: Mutex<()>,
    /// 检索/入库编码器句柄（决策甲：持 handle 而非 Arc<dyn Embedder>，编码时 get_sync 取实例）
    handle: EmbedderHandle,
}

impl InMemoryStore {
    /// 打开（存在则加载，不存在则空），对齐 Python「已存在 open / 不存在 create」。
    /// 顺带确保目录存在：persist 写 memory.bin.tmp 前不建目录，首次压缩入库时若
    /// vector_db 目录缺失，std::fs::write 会直接报「写入向量库临时文件失败」。
    pub fn open(path: &Path, handle: EmbedderHandle) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建向量库目录失败: {}", parent.display()))?;
        }
        let store = Self {
            index: RwLock::new(Index::new()),
            revision: AtomicU64::new(0),
            path: path.to_path_buf(),
            persist_lock: Mutex::new(()),
            handle,
        };
        if let Err(e) = store.load() {
            // 反序列化失败（并发写损坏 / 磁盘问题 / 旧 schema）不能阻断应用启动：
            // 隔离坏文件、以空索引继续，用户可在设置页重建索引。
            log::error!(
                target: "vector",
                "向量库加载失败，隔离后以空索引启动: {e:#}"
            );
            let corrupt = path.with_extension("bin.corrupt");
            if let Err(re) = std::fs::rename(path, &corrupt) {
                log::warn!(
                    target: "vector",
                    "隔离损坏向量库失败（{} → {}）: {re}",
                    path.display(),
                    corrupt.display()
                );
            }
        }
        Ok(store)
    }

    /// 从持久化文件加载 docs，并重建倒排索引
    fn load(&self) -> Result<()> {
        if !self.path.exists() {
            return Ok(());
        }
        let bytes = std::fs::read(&self.path)
            .with_context(|| format!("读取向量库文件失败: {}", self.path.display()))?;
        let docs: HashMap<String, MemoryDoc> = bincode::deserialize(&bytes)
            .with_context(|| format!("解析向量库文件失败: {}", self.path.display()))?;

        let mut index = self.index.write().unwrap();
        index.inverted.clear();
        index.doc_len.clear();
        // 遍历反序列化得到的 docs（独立局部变量），同时可变借用 index 的倒排/长度字段，无借用冲突
        for (id, doc) in &docs {
            let terms = doc_terms(doc);
            index.doc_len.insert(id.clone(), terms.len());
            for term in terms {
                let posting = index.inverted.entry(term).or_default();
                *posting.entry(id.clone()).or_insert(0) += 1;
            }
        }
        index.docs = docs;
        Ok(())
    }

    /// 全量序列化写回（tmp + rename 原子写）。
    /// 全程持 persist_lock：序列化到 rename 之间必须独占，既保证最后落盘的是最新快照，
    /// 也避免并发写共用临时文件互相截断。
    fn persist(&self) -> Result<()> {
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let _guard = self.persist_lock.lock().unwrap();
        let bytes = {
            let index = self.index.read().unwrap();
            bincode::serialize(&index.docs).context("序列化向量库失败")?
        };
        let tmp = self.path.with_extension(format!(
            "bin.{}.{}.tmp",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&tmp, &bytes)
            .with_context(|| format!("写入向量库临时文件失败: {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("原子替换向量库文件失败: {}", self.path.display()))?;
        Ok(())
    }

    /// 写入文档（insert / upsert 共用，覆盖写语义）
    fn write_doc(&self, doc: MemoryDoc) -> Result<()> {
        let terms = doc_terms(&doc);
        let doc_len = terms.len();
        let id = doc.id.clone();
        {
            let mut index = self.index.write().unwrap();
            self.revision.fetch_add(1, Ordering::Relaxed);
            remove_from_index(&mut index, &id); // 覆盖写：先清旧索引
            for term in terms {
                let posting = index.inverted.entry(term).or_default();
                *posting.entry(id.clone()).or_insert(0) += 1;
            }
            index.doc_len.insert(id.clone(), doc_len);
            index.docs.insert(id, doc);
        }
        self.persist()
    }

    /// 三模式检索：锁外编码 query，锁内计算排名 + 时间过滤 + 取 topk
    fn search_impl(
        &self,
        query: &str,
        mode: SearchMode,
        topk: usize,
        time_range: &str,
    ) -> Result<Vec<MemoryHit>> {
        let topk = topk.clamp(1, 20);
        let (start, end) = search::parse_time_range(time_range)?;

        // 需向量编码的模式，先在锁外编码（candle 推理 CPU 密集，不持锁）
        let query_vec = match mode {
            SearchMode::Semantic | SearchMode::Hybrid => {
                Some(self.handle.get_sync()?.query_embedding(query)?)
            }
            SearchMode::Keyword => None,
        };

        let index = self.index.read().unwrap();
        let ranked: Vec<(String, f32)> = match mode {
            SearchMode::Semantic => search::semantic_rank(
                query_vec.as_ref().expect("semantic 必有 query_vec"),
                &index.docs,
            ),
            SearchMode::Keyword => search::keyword_rank(
                query,
                &index.inverted,
                &index.doc_len,
                index.avgdl(),
                index.docs.len(),
            ),
            SearchMode::Hybrid => {
                let semantic = search::semantic_rank(
                    query_vec.as_ref().expect("hybrid 必有 query_vec"),
                    &index.docs,
                );
                let keyword = search::keyword_rank(
                    query,
                    &index.inverted,
                    &index.doc_len,
                    index.avgdl(),
                    index.docs.len(),
                );
                search::rrf_fuse(&semantic, &keyword, 60.0)
            }
        };

        // 时间过滤 + topk + 组装 MemoryHit
        let mut hits: Vec<MemoryHit> = Vec::with_capacity(topk);
        for (id, score) in ranked {
            if hits.len() >= topk {
                break;
            }
            if let Some(doc) = index.docs.get(&id) {
                let date = search::block_date(&doc.timestamp);
                if search::in_range(date, start, end) {
                    hits.push(MemoryHit {
                        doc_id: id,
                        description: doc.description.clone(),
                        keywords: doc.keywords.clone(),
                        timestamp: date.to_string(),
                        score,
                    });
                }
            }
        }
        Ok(hits)
    }
}

impl MemoryIndex for InMemoryStore {
    fn search(
        &self,
        query: &str,
        mode: SearchMode,
        topk: usize,
        time_range: &str,
    ) -> Result<Vec<MemoryHit>> {
        self.search_impl(query, mode, topk, time_range)
    }

    fn get(&self, doc_id: &str) -> Result<Option<MemoryDoc>> {
        let mut doc = self.index.read().unwrap().docs.get(doc_id).cloned();
        if let Some(doc) = &mut doc {
            doc.timestamp = search::block_date(&doc.timestamp).to_string();
        }
        Ok(doc)
    }

    fn rebuild(&self) -> Result<RebuildStats> {
        // 清空内存索引 + 删除持久化文件，回到空集合（扫描 session 文件的重建编排在 session 层）
        {
            let mut index = self.index.write().unwrap();
            self.revision.fetch_add(1, Ordering::Relaxed);
            index.clear();
        }
        if self.path.exists() {
            std::fs::remove_file(&self.path)
                .with_context(|| format!("删除向量库文件失败: {}", self.path.display()))?;
        }
        Ok(RebuildStats::default())
    }
}

impl VectorStore for InMemoryStore {
    fn insert(
        &self,
        doc_id: &str,
        text: &str,
        keywords: &[String],
        timestamp: &str,
    ) -> Result<()> {
        let vector = self.handle.get_sync()?.doc_embedding(text)?;
        self.write_doc(MemoryDoc {
            id: doc_id.to_string(),
            description: text.to_string(),
            keywords: keywords.to_vec(),
            timestamp: search::indexed_date(timestamp),
            vector,
        })
    }

    fn insert_indexed(
        &self,
        doc_id: &str,
        embed_text: &str,
        index_text: &str,
        keywords: &[String],
        timestamp: &str,
    ) -> Result<()> {
        let vector = self.handle.get_sync()?.doc_embedding(embed_text)?;
        let description = if index_text.trim().is_empty() {
            embed_text.to_string()
        } else {
            index_text.to_string()
        };
        self.write_doc(MemoryDoc {
            id: doc_id.to_string(),
            description,
            keywords: keywords.to_vec(),
            timestamp: search::indexed_date(timestamp),
            vector,
        })
    }

    fn upsert(
        &self,
        doc_id: &str,
        text: &str,
        keywords: &[String],
        timestamp: &str,
    ) -> Result<()> {
        // 覆盖写语义与 insert 一致（write_doc 内部先清旧索引）
        self.insert(doc_id, text, keywords, timestamp)
    }

    fn delete(&self, doc_id: &str) -> Result<()> {
        {
            let mut index = self.index.write().unwrap();
            self.revision.fetch_add(1, Ordering::Relaxed);
            remove_from_index(&mut index, doc_id);
        }
        self.persist()
    }

    fn batch_delete(&self, doc_ids: &[String]) -> Result<()> {
        {
            let mut index = self.index.write().unwrap();
            self.revision.fetch_add(1, Ordering::Relaxed);
            for id in doc_ids {
                remove_from_index(&mut index, id);
            }
        }
        self.persist()
    }

    fn delete_session(&self, session_id: &str) -> Result<()> {
        {
            let mut index = self.index.write().unwrap();
            self.revision.fetch_add(1, Ordering::Relaxed);
            let ids: Vec<_> = index.docs.keys()
                .filter(|id| super::doc::parse_doc_id(id).0 == session_id)
                .cloned().collect();
            for id in ids { remove_from_index(&mut index, &id); }
        }
        // 上次删除在内存成功、落盘失败时仍重试持久化。
        self.persist()
    }

    fn index_revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    fn replace_index(&self, documents: Vec<super::IndexDocument>, revision: u64) -> Result<()> {
        // 扫描及编码期间不持查询锁；版本变化即拒绝候选，不能覆盖删除。
        let mut candidate = Index::new();
        let embedder = if documents.is_empty() {None} else {Some(self.handle.get_sync()?)};
        for document in documents {
            anyhow::ensure!(!candidate.docs.contains_key(&document.id), "重复重建文档");
            let doc = MemoryDoc {
                vector: embedder.as_ref().expect("非空候选已有编码器").doc_embedding(&document.embed_text)?,
                id: document.id, description:document.description,
                keywords: document.keywords,
                timestamp: search::indexed_date(&document.timestamp),
            };
            let terms = doc_terms(&doc);
            candidate.doc_len.insert(doc.id.clone(),terms.len());
            for term in terms {*candidate.inverted.entry(term).or_default().entry(doc.id.clone()).or_default()+=1;}
            candidate.docs.insert(doc.id.clone(),doc);
        }
        let bytes = bincode::serialize(&candidate.docs).context("序列化重建索引失败")?;
        let _: HashMap<String,MemoryDoc> = bincode::deserialize(&bytes)?;
        let _persist = self.persist_lock.lock().unwrap();
        let mut index = self.index.write().unwrap();
        anyhow::ensure!(self.revision.load(Ordering::Relaxed)==revision,"重建期间索引已变化，请重试");
        let tmp = self.path.with_extension(format!("bin.rebuild.{:032x}.tmp",rand::random::<u128>()));
        let result = (|| -> Result<()> {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp,&self.path).context("发布重建索引失败")?;
            Ok(())
        })();
        if result.is_err() {let _=std::fs::remove_file(&tmp);}
        result?;
        *index = candidate;
        self.revision.fetch_add(1,Ordering::Relaxed);
        Ok(())
    }

    fn document_ids(&self) -> Vec<String> {
        self.index.read().unwrap().docs.keys().cloned().collect()
    }

    fn len(&self) -> usize {
        self.index.read().unwrap().docs.len()
    }
}
