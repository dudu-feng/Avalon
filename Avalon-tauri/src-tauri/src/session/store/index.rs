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
                timestamp: self.doc_timestamp(&c.session_id),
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
