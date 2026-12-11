// 会话数据的维护期改写：压缩块 v2 无损回填与紧凑化。
//
// 与启动迁移不同，这里的操作由「数据运维控制台」显式触发：
//   - Backfill：只补 schema_version/title/keywords，并对旧阶段记忆做结构转换，
//     不调用 normalize，不裁剪任何既有摘要；
//   - Compact：对仍为旧结构（schema_version < 2）的块执行完整 normalize，
//     按 v2 字段上限压缩，属于破坏性操作。
//
// 写入策略：先完整检查出将要改写的文件并全部备份，备份失败直接中止；
// 任一步骤不写半套数据。单个文件解析/写入失败会记录到 errors 并继续，
// 由上层把本次执行标记为 Partial。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use serde_json::Value;

use super::files::temp_path;
use super::FileSessionStore;
use crate::session::types::{super_value_is_legacy, CompressedChunk, SessionData};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkMigrationMode {
    /// 无损回填：不裁剪既有内容
    Backfill,
    /// 紧凑化：对旧结构执行完整 normalize
    Compact,
}

#[derive(Debug, Clone, Default)]
pub struct ChunkMigrationStats {
    /// 扫描到的会话文件数
    pub files: usize,
    /// 扫描到的普通块数（含 non-archived 与归档块文件）
    pub chunks: usize,
    /// 其中 schema_version < 2 的普通块数
    pub old_chunks: usize,
    /// 旧形状阶段记忆数量
    pub old_stage: usize,
    /// 实际发生变化的块 + 阶段记忆数量
    pub changed: usize,
    /// 收到取消请求而提前结束（已完成的文件已写入）
    pub cancelled: bool,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ChunkMigrationProgress {
    pub processed: usize,
    pub total: usize,
    pub current: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileKind {
    /// current/*.json 或 history/{id}/index.json
    Session,
    /// history/{id}/chunks/*.json
    Chunk,
}

#[derive(Debug, Clone)]
struct MemoryFile {
    path: PathBuf,
    kind: FileKind,
}

/// 单文件检查结果。检查阶段不落盘，只得出统计与是否需要改写。
#[derive(Debug, Clone, Copy, Default)]
struct FileInspect {
    chunks: usize,
    old_chunks: usize,
    old_stage: usize,
    changed: usize,
}

impl FileSessionStore {
    /// 扫描并改写会话文件。所有目标文件先备份，备份失败即中止（不写入任何文件）。
    ///
    /// `backup_file` 由维护台提供，负责把源文件复制到本次运行的备份目录；
    /// 传空闭包时等价于「不备份」。
    pub(crate) fn migrate_chunks(
        &self,
        mode: ChunkMigrationMode,
        cancel: Option<&AtomicBool>,
        on_progress: &(dyn Fn(ChunkMigrationProgress) + Send + Sync),
        backup_file: &mut dyn FnMut(&Path) -> Result<()>,
    ) -> Result<ChunkMigrationStats> {
        let cancelled = || cancel.is_some_and(|flag| flag.load(Ordering::Relaxed));
        let files = self.memory_files();
        let mut stats = ChunkMigrationStats {
            files: files.len(),
            ..Default::default()
        };
        let mut targets: Vec<MemoryFile> = Vec::new();

        // ① 检查：统计旧块数量，收集真正需要改写的文件
        for file in &files {
            if cancelled() {
                stats.cancelled = true;
                return Ok(stats);
            }
            match self.inspect_memory_file(file, mode) {
                Ok(info) => {
                    stats.chunks += info.chunks;
                    stats.old_chunks += info.old_chunks;
                    stats.old_stage += info.old_stage;
                    if info.changed > 0 {
                        targets.push(file.clone());
                    }
                }
                Err(e) => stats.errors.push(format!("{e:#}")),
            }
        }

        // ② 备份：先全部备份，再开始写入
        for file in &targets {
            if cancelled() {
                stats.cancelled = true;
                return Ok(stats);
            }
            backup_file(&file.path)?;
        }

        // ③ 改写
        let total = targets.len();
        for (index, file) in targets.iter().enumerate() {
            if cancelled() {
                stats.cancelled = true;
                break;
            }
            on_progress(ChunkMigrationProgress {
                processed: index + 1,
                total,
                current: file
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| file.path.display().to_string()),
            });
            match self.rewrite_memory_file(file, mode) {
                Ok(changed) => stats.changed += changed,
                Err(e) => stats.errors.push(format!("{e:#}")),
            }
        }

        Ok(stats)
    }

    /// 枚举维护范围内的会话文件：current/*.json、history/*/index.json、history/*/chunks/*.json。
    /// 排序保证运行记录与进度稳定。
    fn memory_files(&self) -> Vec<MemoryFile> {
        let root = self.session_path();
        let mut out = Vec::new();

        let current = root.join("current");
        if let Ok(entries) = fs::read_dir(&current) {
            for entry in entries.flatten() {
                let path = entry.path();
                if is_json(&path) {
                    out.push(MemoryFile {
                        path,
                        kind: FileKind::Session,
                    });
                }
            }
        }

        let history = root.join("history");
        if let Ok(entries) = fs::read_dir(&history) {
            for entry in entries.flatten() {
                let dir = entry.path();
                if !dir.is_dir() {
                    continue;
                }
                let index = dir.join("index.json");
                if index.is_file() {
                    out.push(MemoryFile {
                        path: index,
                        kind: FileKind::Session,
                    });
                }
                let chunks = dir.join("chunks");
                if let Ok(chunk_entries) = fs::read_dir(&chunks) {
                    for chunk_entry in chunk_entries.flatten() {
                        let path = chunk_entry.path();
                        if is_json(&path) {
                            out.push(MemoryFile {
                                path,
                                kind: FileKind::Chunk,
                            });
                        }
                    }
                }
            }
        }

        out.sort_by(|a, b| a.path.cmp(&b.path));
        out
    }

    fn inspect_memory_file(
        &self,
        file: &MemoryFile,
        mode: ChunkMigrationMode,
    ) -> Result<FileInspect> {
        match file.kind {
            FileKind::Session => {
                let (mut data, stage_legacy) = read_session_value(&file.path)?;
                Ok(rewrite_session_data(&mut data, mode, stage_legacy))
            }
            FileKind::Chunk => {
                let mut chunk: CompressedChunk = read_json(&file.path, "压缩块")?;
                Ok(rewrite_chunk(&mut chunk, mode))
            }
        }
    }

    fn rewrite_memory_file(&self, file: &MemoryFile, mode: ChunkMigrationMode) -> Result<usize> {
        match file.kind {
            FileKind::Session => {
                let (mut data, stage_legacy) = read_session_value(&file.path)?;
                let info = rewrite_session_data(&mut data, mode, stage_legacy);
                if info.changed == 0 {
                    return Ok(0);
                }
                self.write_session_file(&file.path, &data)
                    .with_context(|| format!("写回会话文件失败: {}", file.path.display()))?;
                Ok(info.changed)
            }
            FileKind::Chunk => {
                let mut chunk: CompressedChunk = read_json(&file.path, "压缩块")?;
                let info = rewrite_chunk(&mut chunk, mode);
                if info.changed == 0 {
                    return Ok(0);
                }
                write_json(&file.path, &chunk)
                    .with_context(|| format!("写回归档块失败: {}", file.path.display()))?;
                Ok(info.changed)
            }
        }
    }
}

/// 解析会话文件，同时判断磁盘上的阶段记忆是否为旧形状。
fn read_session_value(path: &Path) -> Result<(SessionData, bool)> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("读取会话文件失败: {}", path.display()))?;
    let value: Value = serde_json::from_str(&content)
        .with_context(|| format!("解析会话 JSON 失败: {}", path.display()))?;
    let stage_legacy = super_value_is_legacy(&value);
    let data = serde_json::from_value(value)
        .with_context(|| format!("解析会话数据失败: {}", path.display()))?;
    Ok((data, stage_legacy))
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path, what: &str) -> Result<T> {
    let content =
        fs::read_to_string(path).with_context(|| format!("读取{what}失败: {}", path.display()))?;
    serde_json::from_str(&content).with_context(|| format!("解析{what}失败: {}", path.display()))
}

fn write_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建目录失败: {}", parent.display()))?;
    }
    let content = serde_json::to_string_pretty(value).context("序列化维护数据失败")?;
    let tmp = temp_path(path);
    fs::write(&tmp, &content).with_context(|| format!("写入临时文件失败: {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("原子替换文件失败: {}", path.display()))?;
    Ok(())
}

/// 改写单个普通块，返回该块是否变化。
fn rewrite_chunk(chunk: &mut CompressedChunk, mode: ChunkMigrationMode) -> FileInspect {
    let old = chunk.schema_version < 2;
    let changed = match mode {
        ChunkMigrationMode::Backfill => chunk.backfill_v2(),
        ChunkMigrationMode::Compact => {
            if old {
                chunk.normalize();
            }
            old
        }
    };
    FileInspect {
        chunks: 1,
        old_chunks: usize::from(old),
        old_stage: 0,
        changed: usize::from(changed),
    }
}

/// 改写一个会话文件（不落盘）。`stage_legacy` 必须来自磁盘原始 JSON，
/// 因为反序列化会把旧阶段记忆转换成新结构，之后无法再判断。
fn rewrite_session_data(
    data: &mut SessionData,
    mode: ChunkMigrationMode,
    stage_legacy: bool,
) -> FileInspect {
    let mut info = FileInspect {
        chunks: data.compressed.len(),
        old_stage: usize::from(stage_legacy),
        ..Default::default()
    };

    for chunk in &mut data.compressed {
        let old = chunk.schema_version < 2;
        info.old_chunks += usize::from(old);
        let changed = match mode {
            ChunkMigrationMode::Backfill => chunk.backfill_v2(),
            ChunkMigrationMode::Compact => {
                if old {
                    chunk.normalize();
                }
                old
            }
        };
        info.changed += usize::from(changed);
    }

    match mode {
        ChunkMigrationMode::Backfill => {
            if let Some(stage) = data.super_compressed.as_mut() {
                if stage.backfill_v2() {
                    info.changed += 1;
                }
            }
            // 旧形状落盘后结构会变化（数组/旧对象 → 新对象或 null），必须写回
            if stage_legacy {
                info.changed += 1;
            }
        }
        ChunkMigrationMode::Compact => {
            if stage_legacy {
                // 旧阶段在读取时已经过 from_legacy + normalize；这里再保证一次并写回新形状
                if let Some(stage) = data.super_compressed.as_mut() {
                    stage.normalize();
                }
                info.changed += 1;
            }
        }
    }

    info
}

fn is_json(path: &Path) -> bool {
    path.extension().and_then(|s| s.to_str()) == Some("json")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::config::{default_config, ConfigStore};
    use crate::embedding::{Embedder, EmbedderHandle};
    use crate::llm::LlmState;
    use crate::session::types::{MemoryThread, SessionStatus, SuperChunk};
    use crate::session::FileSessionStore;
    use crate::vector::{InMemoryStore, VectorStore};

    struct ZeroEmbedder;

    impl Embedder for ZeroEmbedder {
        fn dim(&self) -> usize {
            4
        }
        fn doc_embedding(&self, _text: &str) -> Result<Vec<f32>> {
            Ok(vec![0.0; 4])
        }
        fn query_embedding(&self, _text: &str) -> Result<Vec<f32>> {
            Ok(vec![0.0; 4])
        }
        fn batch_doc_embedding(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
            Ok(texts.iter().map(|_| vec![0.0; 4]).collect())
        }
    }

    fn make_store(root: &Path) -> FileSessionStore {
        let mut config = default_config();
        config.paths.data_root = root.to_path_buf();
        let vector: Arc<dyn VectorStore> = Arc::new(
            InMemoryStore::open(
                &root.join("vector.bin"),
                EmbedderHandle::from_embedder(Arc::new(ZeroEmbedder)),
            )
            .unwrap(),
        );
        FileSessionStore::new(ConfigStore::from_config(config), LlmState::new(120), vector)
    }

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "avalon_chunk_migration_{}_{}",
            std::process::id(),
            name
        ));
        let _ = fs::remove_dir_all(&root);
        root
    }

    #[test]
    fn backfill_is_lossless_and_idempotent() {
        let long_summary = "很长的摘要".repeat(120);
        let mut chunk = CompressedChunk {
            chunk: "2".into(),
            summary: vec![long_summary.clone()],
            facts: vec!["长期事实".repeat(50)],
            ..Default::default()
        };

        assert!(chunk.backfill_v2());
        assert_eq!(chunk.schema_version, 2);
        assert_eq!(chunk.summary, vec![long_summary]);
        assert!(!chunk.title.is_empty());
        assert!(!chunk.keywords.is_empty());
        assert_eq!(chunk.facts[0].chars().count(), 200);

        // 第二次执行不应再报告变更
        assert!(!chunk.backfill_v2());
    }

    #[test]
    fn compact_trims_old_chunk() {
        let long_summary = "很长的摘要".repeat(120);
        let mut data = SessionData::new_active("main_2026-01-01-10_00_00".into());
        data.compressed.push(CompressedChunk {
            chunk: "2".into(),
            summary: vec![long_summary],
            ..Default::default()
        });

        let info = rewrite_session_data(&mut data, ChunkMigrationMode::Compact, false);
        assert_eq!(info.old_chunks, 1);
        assert_eq!(info.changed, 1);
        assert_eq!(data.compressed[0].schema_version, 2);
        assert!(data.compressed[0].summary[0].chars().count() <= 121);
    }

    #[test]
    fn backfill_session_keeps_chunk_fields_and_converts_legacy_stage() {
        let long_fact = "事实".repeat(100);
        let mut data = SessionData::new_active("main_2026-01-01-10_00_00".into());
        data.compressed.push(CompressedChunk {
            chunk: "1".into(),
            summary: vec!["摘要".into()],
            facts: vec![long_fact.clone()],
            ..Default::default()
        });
        data.super_compressed = Some(SuperChunk {
            schema_version: 1,
            chunk: "merged_1_3".into(),
            overview: vec!["阶段主线".into()],
            keywords: Vec::new(),
            threads: vec![MemoryThread {
                topic: "未完成".into(),
                state: "等待".into(),
            }],
            ..Default::default()
        });

        let info = rewrite_session_data(&mut data, ChunkMigrationMode::Backfill, true);
        assert_eq!(info.old_chunks, 1);
        assert_eq!(info.old_stage, 1);
        assert_eq!(info.changed, 3); // 普通块 + 阶段字段 + 旧形状写回
        assert_eq!(data.compressed[0].facts, vec![long_fact]);
        let stage = data.super_compressed.as_ref().unwrap();
        assert_eq!(stage.schema_version, 2);
        assert_eq!(stage.title, "阶段主线");

        let again = rewrite_session_data(&mut data, ChunkMigrationMode::Backfill, false);
        assert_eq!(again.changed, 0);
    }

    #[test]
    fn migrates_session_files_and_backs_up_only_targets() {
        let root = temp_root("pipeline");
        let store = make_store(&root);
        let session_root = root.join("memory/session");
        let current = session_root.join("current/main.json");
        let history = session_root.join("history/s_1");
        fs::create_dir_all(current.parent().unwrap()).unwrap();
        fs::create_dir_all(history.join("chunks")).unwrap();

        let long_summary = "很长的摘要".repeat(120);
        let mut current_data = SessionData::new_active("main_2026-01-01-10_00_00".into());
        current_data.compressed.push(CompressedChunk {
            chunk: "1".into(),
            summary: vec![long_summary.clone()],
            ..Default::default()
        });
        fs::write(
            &current,
            serde_json::to_string_pretty(&current_data).unwrap(),
        )
        .unwrap();

        let mut archived = SessionData::new_active("s_1".into());
        archived.status = SessionStatus::Archived;
        archived.compressed.push(CompressedChunk {
            chunk: "2".into(),
            summary: vec!["归档摘要".into()],
            ..Default::default()
        });
        fs::write(
            history.join("index.json"),
            serde_json::to_string_pretty(&archived).unwrap(),
        )
        .unwrap();
        fs::write(
            history.join("chunks/3.json"),
            serde_json::to_string_pretty(&CompressedChunk {
                chunk: "3".into(),
                summary: vec!["块文件摘要".into()],
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();

        let mut backups: Vec<PathBuf> = Vec::new();
        let stats = store
            .migrate_chunks(
                ChunkMigrationMode::Backfill,
                None,
                &|_| {},
                &mut |path: &Path| -> Result<()> {
                    backups.push(path.to_path_buf());
                    Ok(())
                },
            )
            .unwrap();

        assert_eq!(stats.files, 3);
        assert_eq!(stats.chunks, 3);
        assert_eq!(stats.old_chunks, 3);
        assert_eq!(stats.changed, 3);
        assert_eq!(backups.len(), 3);
        assert!(stats.errors.is_empty());

        // 无损回填：长摘要原样保留，只补元信息
        let after: SessionData =
            serde_json::from_str(&fs::read_to_string(&current).unwrap()).unwrap();
        assert_eq!(after.compressed[0].schema_version, 2);
        assert_eq!(after.compressed[0].summary, vec![long_summary]);

        // 幂等：第二次没有目标文件，也不再触发备份
        let mut second_backups: Vec<PathBuf> = Vec::new();
        let again = store
            .migrate_chunks(
                ChunkMigrationMode::Backfill,
                None,
                &|_| {},
                &mut |path: &Path| -> Result<()> {
                    second_backups.push(path.to_path_buf());
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(again.changed, 0);
        assert!(second_backups.is_empty());

        let _ = fs::remove_dir_all(root);
    }
}
