// 向量索引重建：只在完整候选成功后发布，失败保留旧库。
use super::{index_source, FileSessionStore};
use crate::vector::{IndexDocument, RebuildProgress, RebuildStats};
use anyhow::Result;
use std::{
    collections::HashSet,
    sync::atomic::{AtomicBool, Ordering},
};

impl FileSessionStore {
    pub(crate) fn rebuild_index(
        &self,
        on_progress: &(dyn Fn(RebuildProgress) + Send + Sync),
    ) -> Result<RebuildStats> {
        self.rebuild_index_cancellable(on_progress, None)
    }
    /// 开始前接受取消，进入完整候选构建后完成或失败，不发布部分索引。
    pub(crate) fn rebuild_index_cancellable(
        &self,
        on_progress: &(dyn Fn(RebuildProgress) + Send + Sync),
        cancel: Option<&AtomicBool>,
    ) -> Result<RebuildStats> {
        let mut stats = RebuildStats {
            cleared: false,
            ..Default::default()
        };
        if cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
            stats.cancelled = true;
            return Ok(stats);
        }
        let revision = self.vector.index_revision();
        let source = index_source::scan(&self.session_path(), usize::MAX);
        if !source.errors.is_empty() || source.truncated {
            stats.errors = source.errors;
            if source.truncated {
                stats.errors.push("摘要来源扫描未完成".into());
            }
            return Ok(stats);
        }
        let total = source.chunks.len();
        let mut active = HashSet::new();
        let mut archived = HashSet::new();
        let mut docs = Vec::with_capacity(total);
        for (i, c) in source.chunks.into_iter().enumerate() {
            on_progress(RebuildProgress {
                processed: i + 1,
                total,
                current: c.session_id.clone(),
            });
            if c.active {
                active.insert(c.session_id.clone());
            } else {
                archived.insert(c.session_id.clone());
            }
            docs.push(IndexDocument {
                id: format!("{}_chunk_{}", c.session_id, c.chunk.chunk),
                embed_text: c.chunk.embed_text(),
                description: c.chunk.index_text(),
                keywords: c.chunk.keywords,
                timestamp: c.chunk.time_range.unwrap_or_default(),
            });
        }
        self.vector.replace_index(docs, revision)?;
        super::index_state::save(&self.config.get().data_root(), false)?;
        stats.cleared = true;
        stats.total_chunks = total;
        stats.active_sessions = active.len();
        stats.archived_sessions = archived.len();
        Ok(stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{default_config, ConfigStore, SearchMode},
        dream::store::{digest, save, Decision, Item},
        embedding::{Embedder, EmbedderHandle},
        llm::LlmState,
        session::{CompressedChunk, SessionData},
        tool::memory_tools::{read_memory_chunk, search_session_memory},
        vector::{self, MemoryDoc},
    };
    use serde_json::json;
    use std::{collections::HashMap, fs, sync::Arc};

    // 固定分数使三路排名稳定，验证日期和卡片不依赖真实模型。
    struct Fixed;
    impl Embedder for Fixed {
        fn dim(&self) -> usize {
            1
        }
        fn doc_embedding(&self, _: &str) -> Result<Vec<f32>> {
            Ok(vec![1.])
        }
        fn query_embedding(&self, _: &str) -> Result<Vec<f32>> {
            Ok(vec![1.])
        }
        fn batch_doc_embedding(&self, _: &[String]) -> Result<Vec<Vec<f32>>> {
            unreachable!()
        }
    }

    #[test]
    fn ordinary_hits_survive_archiving_and_rebuild_without_dream_folding() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("avalon-dates-{:032x}", rand::random::<u128>()));
        fs::create_dir(&root)?;
        let mut cfg = default_config();
        cfg.config_path = root.join("synthetic.toml");
        cfg.paths.data_root = root.clone();
        let handle = EmbedderHandle::from_embedder(Arc::new(Fixed));
        let session = "main_2026-09-05-01_02_03";
        let ids = [1, 2].map(|n| format!("{session}_chunk_{n}"));
        let old = MemoryDoc {
            id: ids[0].clone(),
            description: "旧版".into(),
            keywords: vec![],
            timestamp: "2026-09-05-01_02_03".into(),
            vector: vec![1.],
        };
        fs::create_dir_all(cfg.vector_db_path())?;
        fs::write(
            cfg.vector_db_path().join("memory.bin"),
            bincode::serialize(&HashMap::from([(old.id.clone(), old)]))?,
        )?;
        let (writer, reader) = vector::build(&cfg, handle.clone())?;
        let mode = SearchMode::Keyword;
        assert_eq!(reader.search("旧版", mode, 1, "")?[0].timestamp, "");
        assert!(reader.search("旧版", mode, 1, "2026-09-05")?.is_empty());
        let detail = read_memory_chunk(&json!({"doc_id":ids[0]}), reader.as_ref(), None);
        assert!(detail.contains("时间：未知"));

        let store = FileSessionStore::new(
            ConfigStore::from_config(cfg.clone()),
            LlmState::new(1),
            writer,
        );
        let mut data = SessionData::new_active(session.into());
        data.compress_round = 2;
        let first = CompressedChunk {
            schema_version: 3,
            chunk: "1".into(),
            title: "统一标题".into(),
            summary: vec!["完成核对".into()],
            facts: vec!["已排除 E4952。".into()],
            keywords: vec!["验收".into()],
            time_range: Some("2026-11-30 ~ 2026-12-02".into()),
            ..Default::default()
        };
        let text = first.index_text();
        let date = first.time_range.as_deref().unwrap();
        store
            .vector
            .insert_indexed(&ids[0], &first.embed_text(), &text, &first.keywords, date)?;
        let before = reader
            .search("E4952", mode, 1, "2026-12-01,2026-12-01")?
            .remove(0);
        assert_eq!(before.timestamp, date);
        let chunks = store.history_dir().join(session).join("chunks");
        fs::create_dir_all(&chunks)?;
        fs::write(chunks.join("1.json"), serde_json::to_vec(&first)?)?;
        data.compressed.push(CompressedChunk {
            chunk: "2".into(),
            time_range: Some("2026-12-03".into()),
            ..first.clone()
        });
        fs::create_dir_all(store.current_file().parent().unwrap())?;
        store.write_current(&data)?;
        assert_eq!(store.rebuild_index(&|_| {})?.total_chunks, 2);
        let (_, reader) = vector::build(&cfg, handle)?;
        for mode in [
            SearchMode::Keyword,
            SearchMode::Semantic,
            SearchMode::Hybrid,
        ] {
            let hits = reader.search("E4952", mode, 2, "2026-12-01,2026-12-01")?;
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].doc_id, before.doc_id);
            assert_eq!(hits[0].timestamp, before.timestamp);
            assert_eq!(hits[0].description, before.description);
            assert_eq!(
                reader.search("E4952", mode, 1, "2026-12-03")?[0].doc_id,
                ids[1]
            );
        }
        for term in ["统一标题", "验收"] {
            assert_eq!(reader.search(term, mode, 2, "")?.len(), 2);
        }
        let decision = Decision {
            run: "test".into(),
            key: "test".into(),
            summary: Some("旧梦境改写".into()),
            members: std::array::from_fn(|i| Item {
                doc: ids[i].clone(),
                version: digest(&text),
                text: "已排除 E4952。".into(),
                session: session.into(),
                raw: vec![(i + 1) as u64],
                index: store.current_file(),
            }),
            reason: String::new(),
            model: String::new(),
            tokens: 0,
            revoked: false,
        };
        save(&store.session_path(), &[decision])?;
        let cards = search_session_memory(
            &json!({"query":"E4952", "topk":2}),
            reader.as_ref(),
            mode,
            Some(&store.session_path()),
        );
        assert!(cards.contains(&format!("[1] {}（已归档）", ids[0])));
        assert!(cards.contains(&format!("[2] {}（近期）", ids[1])));
        assert_eq!(cards.matches("摘要：已排除 E4952。").count(), 2);
        assert_eq!(cards.matches("关键词：验收").count(), 2);
        assert!(!cards.contains("旧梦境改写"));
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
