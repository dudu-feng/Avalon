//! 手动会话维护。只读检查与独占执行共用同一份转换逻辑；所有变更先备份再逐文件发布。
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{ensure, Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{turns, FileSessionStore};
use crate::maintenance::backup::ensure_safe_path;
use crate::session::compress::{message_time_range, parse_time_range};
use crate::session::{CompressedChunk, SessionStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkMigrationMode {
    Backfill,
    /// 仅用于原紧凑化路径的回归测试，未注册为用户操作。
    #[cfg(test)]
    Compact,
}

#[derive(Debug, Clone, Default)]
pub struct ChunkMigrationStats {
    pub files: usize,
    /// 预计需要保护的目标文件字节数。
    pub bytes: u64,
    pub chunks: usize,
    /// 检查时为待改写文件数，执行后为实际改写文件数。
    pub changed: usize,
    pub cancelled: bool,
    pub errors: Vec<String>,
    pub notes: Vec<String>,
    pub legacy_sessions: usize,
    /// 已核验且可直接使用的旧版合并摘要，不计入跳过或改写数量。
    pub legacy_summaries: usize,
}

#[derive(Debug, Clone)]
pub struct ChunkMigrationProgress {
    pub processed: usize,
    pub total: usize,
    pub current: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum FileKind {
    // 先按块号核对原文，再检查引用它的摘要和尾部；merged_* 不在此列。
    Raw(usize),
    Chunk(usize),
    Session,
    Legacy,
}

struct MemoryFile {
    path: PathBuf,
    id: String,
    kind: FileKind,
}

/// 只保留当前会话的跨文件校验信息，不在内存累积整批历史正文。
#[derive(Default)]
struct RawEvidence {
    messages: HashMap<usize, usize>,
    dates: HashMap<usize, String>,
    turns: HashMap<String, usize>,
}

impl RawEvidence {
    fn record(&mut self, n: usize, value: &Value) -> Result<()> {
        let turns = value.as_array().context("原始块不是轮次数组")?;
        // 用正式回读结果计数：停止/失败的空终态在轮次内只存状态，展开后仍占一条消息。
        let raw: super::RawChunkContent = serde_json::from_value(value.clone())?;
        let messages = raw.into_messages();
        let count = messages.len();
        ensure!(count > 0, "原始块为空");
        for turn in turns {
            let id = turn["turn_id"].as_str().context("原始块缺少轮次标识")?;
            ensure!(
                self.turns.insert(id.into(), n).is_none(),
                "重复轮次标识 {id}"
            );
        }
        if let Some(range) = message_time_range(&messages) {
            self.dates.insert(n, range);
        }
        self.messages.insert(n, count);
        Ok(())
    }

    fn check_chunk(&self, chunk: &CompressedChunk) -> Result<()> {
        let n = chunk.chunk.parse::<usize>()?;
        let count = self
            .messages
            .get(&n)
            .with_context(|| format!("普通块 {n} 无法核对来源，请检查 raw/{n}.json 的预检结果"))?;
        for range in &chunk.source_message_ids {
            ensure!(
                *range == format!("#1..#{count}"),
                "普通块 {n} 的来源 {range} 与原文 {count} 条消息不符"
            );
        }
        Ok(())
    }

    fn check_session(&self, original: &Value, next: &Value) -> Result<()> {
        let round = next["compress_round"].as_u64().context("缺少已提交边界")? as usize;
        let recent = next["compressed"].as_array().context("缺少普通块数组")?;
        let prefix = next["super_compressed"]["merged_from_chunks"]
            .as_array()
            .map_or(0, Vec::len);
        ensure!(
            prefix + recent.len() == round
                && recent
                    .iter()
                    .enumerate()
                    .all(|(i, c)| c["chunk"].as_str().and_then(|v| v.parse::<usize>().ok()) == Some(prefix + i + 1)),
            "普通块和阶段来源未连续覆盖已提交范围 1..{round}"
        );
        for turn in next["turns"].as_array().context("缺少轮次数组")? {
            let id = turn["turn_id"].as_str().context("缺少轮次标识")?;
            // 同 ID 的旧快照可以仍含已被当前会话移入更晚原始块的轮次。
            ensure!(
                self.turns.get(id).is_none_or(|&n| n > round),
                "轮次 {id} 与已归档原文重复"
            );
        }
        if let Some(chunks) = original["compressed"].as_array() {
            for chunk in chunks {
                self.check_chunk(&serde_json::from_value(chunk.clone())?)?;
            }
        }
        if let Some(ranges) = original["super_compressed"]["source_message_ids"].as_array() {
            let refs = next["super_compressed"]["merged_from_chunks"]
                .as_array()
                .context("阶段缺少来源")?;
            for range in ranges {
                ensure!(
                    refs.iter()
                        .filter_map(|r| r.as_str()?.parse::<usize>().ok())
                        .filter_map(|n| self.messages.get(&n))
                        .any(|count| *range == format!("#1..#{count}")),
                    "阶段来源 {range} 与覆盖的原始消息数量不符"
                );
            }
        }
        Ok(())
    }
}

struct Prepared {
    digest: [u8; 32],
    bytes: usize,
    chunks: usize,
    output: Option<Value>,
}

impl FileSessionStore {
    pub(crate) fn migrate_chunks(
        &self,
        mode: ChunkMigrationMode,
        cancel: Option<&AtomicBool>,
        on_progress: &(dyn Fn(ChunkMigrationProgress) + Send + Sync),
        backup_file: &mut dyn FnMut(&Path) -> Result<()>,
        publish_backup: &mut dyn FnMut() -> Result<()>,
    ) -> Result<ChunkMigrationStats> {
        let cancelled = || cancel.is_some_and(|flag| flag.load(Ordering::Relaxed));
        let (targets, mut stats) = self.migration_plan(mode, &cancelled);
        stats.changed = 0;
        if stats.cancelled || !stats.errors.is_empty() || targets.is_empty() {
            return Ok(stats);
        }
        for (file, _) in &targets {
            if cancelled() {
                stats.cancelled = true;
                return Ok(stats);
            }
            backup_file(&file.path)?;
        }
        publish_backup()?;
        if cancelled() {
            stats.cancelled = true;
            return Ok(stats);
        }

        // 先持久标记索引来源变化；只转换原文时不影响向量内容。
        if targets
            .iter()
            .any(|(file, _)| !matches!(file.kind, FileKind::Raw(_)))
        {
            super::index_state::save(&self.config.get().data_root(), true)?;
        }
        for (index, (file, digest)) in targets.iter().enumerate() {
            if cancelled() {
                stats.cancelled = true;
                break;
            }
            on_progress(ChunkMigrationProgress {
                processed: index + 1,
                total: targets.len(),
                current: file
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            });
            match self.rewrite_memory_file(file, mode, digest) {
                Ok(()) => stats.changed += 1,
                Err(e) => {
                    // 原文未能按预检结果发布时，不能继续删除引用它的旧摘要来源字段。
                    stats.errors.push(format!("{}: {e:#}", file.path.display()));
                    break;
                }
            }
        }
        Ok(stats)
    }

    /// 维护目标独立于可向量化文本数量，仍共用可信来源、旧合并前缀与扫描上限保护。
    fn memory_files(&self) -> Result<(Vec<MemoryFile>, ChunkMigrationStats)> {
        let root = self.session_path();
        let source =
            super::index_source::scan(&root, crate::maintenance::scan::DEFAULT_CHUNK_SCAN_CAP);
        ensure!(
            source.errors.is_empty(),
            "维护来源校验失败: {}",
            source.errors.join("；")
        );
        ensure!(!source.truncated, "维护来源超过扫描上限，本次不改写");
        let mut out = Vec::new();
        let mut notes = Vec::new();
        let mut ids = BTreeMap::new();
        let main = self.read_current()?;
        if self.current_file().try_exists()? {
            if main.id.is_empty() {
                ensure!(
                    main.status == SessionStatus::Inactive && super::session_empty(&main),
                    "当前会话缺少有效身份"
                );
            } else if main.status == SessionStatus::Active {
                ids.insert(main.id.clone(), main.compress_round);
            }
            if main.status == SessionStatus::Active || main.id.is_empty() {
                out.push(MemoryFile {
                    path: self.current_file(),
                    id: main.id.clone(),
                    kind: FileKind::Session,
                });
            } else {
                notes.push(format!("非活跃主会话已保留：{}", main.id));
            }
        }
        for entry in directory_entries(&root.join("current"))? {
            let path = entry.path();
            if !is_json(&path) || entry.file_name() == "main.json" {
                continue;
            }
            if !matches!(
                path.file_stem().and_then(|s| s.to_str()),
                Some("app" | "qq" | "feishu")
            ) {
                notes.push(format!("未识别的会话文件已保留：{}", path.display()));
                continue;
            }
            let data = self.read_session_file(&path)?;
            if data.status != SessionStatus::Active || super::session_empty(&data) {
                notes.push(format!("未启用或空的旧会话已保留：{}", path.display()));
                continue;
            }
            ensure!(
                entry.file_type()?.is_file()
                    && !data.id.is_empty()
                    && ids.insert(data.id.clone(), data.compress_round).is_none(),
                "旧会话文件或身份冲突"
            );
            let index = self.history_dir().join(&data.id).join("index.json");
            ensure_safe_path(&root, index.strip_prefix(&root)?)?;
            if index.try_exists()? {
                // 只允许原件与占位索引逐字节相同，确保备份可完整保全二者。
                ensure!(
                    fs::read(&index)? == fs::read(&path)?,
                    "旧会话 {} 与已有索引内容冲突，已保留原件",
                    data.id
                );
            }
            out.push(MemoryFile {
                path,
                id: data.id,
                kind: FileKind::Legacy,
            });
        }
        for entry in directory_entries(&self.history_dir())? {
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let dir = entry.path();
            let path = dir.join("index.json");
            if !path.try_exists()? {
                continue;
            }
            let data = self.read_session_file(&path)?;
            ensure!(
                Some(data.id.as_str()) == dir.file_name().and_then(|v| v.to_str()),
                "会话索引与目录不符"
            );
            if let Some(&round) = ids.get(&data.id) {
                // 旧渠道的同内容占位索引随独立归档替换。同 ID 快照独立转换，不合并尾部。
                if data.id != main.id {
                    continue;
                }
                ensure!(
                    data.compress_round <= round,
                    "快照超出活跃会话的提交边界: {}",
                    path.display()
                );
            } else if data.status != SessionStatus::Archived {
                notes.push(format!("待恢复快照保留，不执行维护: {}", data.id));
                continue;
            }
            ids.entry(data.id.clone()).or_insert(data.compress_round);
            out.push(MemoryFile {
                path,
                id: data.id,
                kind: FileKind::Session,
            });
        }
        for (id, round) in ids {
            let dir = self.history_dir().join(&id);
            ensure_safe_path(&root, dir.join("raw").strip_prefix(&root)?)?;
            for n in self
                .committed_chunk_nums(&id, round)
                .with_context(|| format!("会话 {id} 原始历史"))?
            {
                out.push(MemoryFile {
                    path: dir.join(format!("raw/{n}.json")),
                    id: id.clone(),
                    kind: FileKind::Raw(n as usize),
                });
            }
            for entry in directory_entries(&dir.join("chunks"))? {
                let path = entry.path();
                if !is_json(&path) {
                    continue;
                }
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .context("普通块文件名无效")?;
                let n = stem.parse::<usize>()?;
                ensure!(
                    entry.file_type()?.is_file() && n > 0 && n <= round && n.to_string() == stem,
                    "普通块编号或文件类型异常: {}",
                    path.display()
                );
                out.push(MemoryFile {
                    path,
                    id: id.clone(),
                    kind: FileKind::Chunk(n),
                });
            }
        }
        out.sort_by(|a, b| (&a.id, a.kind, &a.path).cmp(&(&b.id, b.kind, &b.path)));
        let stats = ChunkMigrationStats {
            files: out.len(),
            notes,
            legacy_summaries: source.legacy_summaries,
            ..Default::default()
        };
        Ok((out, stats))
    }

    pub(crate) fn inspect_chunk_migration(&self, mode: ChunkMigrationMode) -> ChunkMigrationStats {
        self.migration_plan(mode, &|| false).1
    }

    fn migration_plan(
        &self,
        mode: ChunkMigrationMode,
        cancelled: &dyn Fn() -> bool,
    ) -> (Vec<(MemoryFile, [u8; 32])>, ChunkMigrationStats) {
        let (files, mut stats) = match self.memory_files() {
            Ok(v) => v,
            Err(e) => {
                return (
                    Vec::new(),
                    ChunkMigrationStats {
                        errors: vec![format!("{e:#}")],
                        ..Default::default()
                    },
                )
            }
        };
        let mut targets = Vec::new();
        let mut evidence = RawEvidence::default();
        let mut id = String::new();
        for file in files {
            if cancelled() {
                stats.cancelled = true;
                break;
            }
            if file.id != id {
                id.clone_from(&file.id);
                evidence = RawEvidence::default();
            }
            match self.prepare_memory_file(&file, mode, Some(&mut evidence)) {
                Ok(prepared) => {
                    stats.legacy_sessions += usize::from(file.kind == FileKind::Legacy);
                    stats.chunks += prepared.chunks;
                    if prepared.output.is_some() {
                        stats.bytes += prepared.bytes as u64;
                        targets.push((file, prepared.digest));
                    }
                }
                Err(e) => {
                    stats
                        .errors
                        .push(format!("会话 {}，{}: {e:#}", file.id, file.path.display()))
                }
            }
        }
        stats.changed = targets.len();
        (targets, stats)
    }

    fn rewrite_memory_file(
        &self,
        file: &MemoryFile,
        mode: ChunkMigrationMode,
        digest: &[u8; 32],
    ) -> Result<()> {
        let prepared = self.prepare_memory_file(file, mode, None)?;
        ensure!(&prepared.digest == digest, "预检后文件已变化，停止覆盖");
        let value = prepared.output.context("预检后转换结果已变化")?;
        let target = if file.kind == FileKind::Legacy {
            let index = self.history_dir().join(&file.id).join("index.json");
            ensure_safe_path(
                &self.session_path(),
                index.strip_prefix(self.session_path())?,
            )?;
            if index.try_exists()? {
                ensure!(
                    fs::read(&index)? == fs::read(&file.path)?,
                    "旧会话索引已变化"
                );
            }
            index
        } else {
            file.path.clone()
        };
        let bytes = if matches!(file.kind, FileKind::Raw(_)) {
            serde_json::to_vec(&value)?
        } else {
            serde_json::to_vec_pretty(&value)?
        };
        self.write_atomic(&target, &bytes)?;
        ensure!(fs::read(&target)? == bytes, "转换后复核失败");
        if file.kind == FileKind::Legacy {
            self.preserve_file(&file.path, "archived", true)?;
        }
        Ok(())
    }

    // 旧版可能把模型返回的自由文本当作日期。只修复旧格式的无效值，
    // 缺失的日期不补造，合并范围必须覆盖每个来源块。
    fn repair_legacy_range(
        &self,
        id: &str,
        chunk: &mut Value,
        stage: bool,
        evidence: Option<&RawEvidence>,
    ) -> Result<()> {
        if chunk["schema_version"].as_u64().unwrap_or_default() >= 3
            || !chunk["time_range"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty() && parse_time_range(s).is_none())
        {
            return Ok(());
        }
        // 完整的编号、前缀连续性和已提交边界仍由块转换与跨文件校验核实。
        let range = if stage {
            let refs = chunk["merged_from_chunks"]
                .as_array()
                .context("阶段缺少来源")?;
            1..=refs.len()
        } else {
            let n = match &chunk["chunk"] {
                Value::String(s) => s.parse::<usize>()?,
                Value::Number(n) => usize::try_from(n.as_u64().context("普通块编号无效")?)?,
                _ => anyhow::bail!("普通块编号无效"),
            };
            n..=n
        };
        let mut dates = Vec::new();
        for n in range {
            // 预检复用已核验原文。正式写入时，前序原文已转换并复核。
            let date = match evidence {
                Some(raw) => raw.dates.get(&n).cloned(),
                None => message_time_range(&self.read_raw_chunk(id, n as u64)?),
            };
            dates.push(date);
        }
        chunk["time_range"] = serde_json::json!(super::compress_ops::combine_time_ranges(
            dates.iter().map(Option::as_deref)
        ));
        Ok(())
    }

    fn prepare_memory_file(
        &self,
        file: &MemoryFile,
        mode: ChunkMigrationMode,
        evidence: Option<&mut RawEvidence>,
    ) -> Result<Prepared> {
        let root = self.session_path();
        let relative = file.path.strip_prefix(&root)?;
        ensure_safe_path(&root, relative)?;
        let content = if matches!(file.kind, FileKind::Raw(_)) {
            let mut budget = super::recall::MAX_RECORD_FILE;
            Self::read_bounded_record(&root, relative, &mut budget)?
        } else {
            fs::read_to_string(&file.path)?
        };
        let original: Value = serde_json::from_str(&content)?;
        let next = match file.kind {
            FileKind::Raw(n) => {
                let turns = turns::upgrade_raw(&original, &file.id, n)?;
                ensure!(
                    serde_json::to_vec(&turns)?.len() <= super::recall::MAX_RECORD_FILE,
                    "转换后原始块超出读取限额"
                );
                if let Some(evidence) = evidence {
                    evidence.record(n, &turns)?;
                }
                turns
            }
            FileKind::Chunk(n) => {
                turns::check_chunk_fields(&original)?;
                let mut source = original.clone();
                self.repair_legacy_range(&file.id, &mut source, false, evidence.as_deref())?;
                let chunk: CompressedChunk = serde_json::from_value(source)?;
                ensure!(chunk.chunk == n.to_string(), "普通块文件名与内部块号不符");
                if let Some(evidence) = evidence {
                    evidence.check_chunk(&chunk)?;
                }
                chunk.to_v3_value()?
            }
            FileKind::Session | FileKind::Legacy => {
                let mut source = original.clone();
                ensure!(source["id"] == file.id, "会话身份已变化");
                if source.get("compress_round").is_none() {
                    let data = self.parse_session_value(&source)?;
                    source["compress_round"] = serde_json::json!(data.compress_round);
                }
                if file.kind == FileKind::Legacy {
                    source["status"] = serde_json::json!(crate::session::SessionStatus::Archived);
                }
                if let Some(chunks) = source.get_mut("compressed").and_then(Value::as_array_mut) {
                    for chunk in chunks {
                        self.repair_legacy_range(&file.id, chunk, false, evidence.as_deref())?;
                    }
                }
                if let Some(stage) = source.get_mut("super_compressed") {
                    self.repair_legacy_range(&file.id, stage, true, evidence.as_deref())?;
                }
                let next = turns::upgrade_session(&source)?;
                if let Some(evidence) = evidence {
                    evidence.check_session(&original, &next)?;
                }
                next
            }
        };
        let next = match mode {
            ChunkMigrationMode::Backfill => next,
            #[cfg(test)]
            ChunkMigrationMode::Compact => compact_for_test(&original, next)?,
        };
        Ok(Prepared {
            digest: Sha256::digest(content.as_bytes()).into(),
            bytes: content.len(),
            chunks: match file.kind {
                FileKind::Chunk(_) => 1,
                FileKind::Raw(_) => 0,
                _ => next["compressed"].as_array().map_or(0, Vec::len),
            },
            output: (next != original).then_some(next),
        })
    }
}

#[cfg(test)]
fn compact_for_test(original: &Value, mut next: Value) -> Result<Value> {
    fn compact(original: &Value, next: &mut Value) -> Result<()> {
        let mut chunk: CompressedChunk = serde_json::from_value(original.clone())?;
        if chunk.schema_version < 2 {
            chunk.normalize();
            *next = chunk.to_v3_value()?;
        }
        Ok(())
    }
    if let Some(chunks) = original["compressed"].as_array() {
        for (index, chunk) in chunks.iter().enumerate() {
            compact(chunk, &mut next["compressed"][index])?;
        }
    } else if original.get("chunk").is_some() && original.get("summary").is_some() {
        compact(original, &mut next)?;
    }
    Ok(next)
}

fn directory_entries(path: &Path) -> Result<Vec<fs::DirEntry>> {
    match fs::read_dir(path) {
        Ok(entries) => Ok(entries.collect::<std::io::Result<Vec<_>>>()?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("读取维护目录失败: {}", path.display())),
    }
}

fn is_json(path: &Path) -> bool {
    path.extension().and_then(|s| s.to_str()) == Some("json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{default_config, ConfigStore};
    use crate::embedding::EmbedderHandle;
    use crate::llm::LlmState;
    use crate::maintenance::backup::{self, BackupWriter};
    use serde_json::json;
    use std::cell::RefCell;

    const MODE: ChunkMigrationMode = ChunkMigrationMode::Backfill;

    struct Fixture {
        root: PathBuf,
        store: FileSessionStore,
        history: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "avalon-v3-maintenance-{:032x}",
                rand::random::<u128>()
            ));
            fs::create_dir(&root).unwrap();
            let mut cfg = default_config();
            cfg.config_path = root.join("synthetic.toml");
            cfg.paths.data_root = root.clone();
            cfg.paths.file_root = root.join("files");
            let (vector, _) = crate::vector::build(&cfg, EmbedderHandle::new(cfg.clone())).unwrap();
            let store =
                FileSessionStore::new(ConfigStore::from_config(cfg), LlmState::new(1), vector);
            let history = store.history_dir().join("app_1");
            let chunk = |n| {
                json!({"schema_version":2,"chunk":n,"title":"主题","summary":["摘要".repeat(1200)],
                "decisions":["决定"],"tool_outcomes":["验证结果"],"source_message_ids":["#1..#1"]})
            };
            write(
                &store.current_file(),
                json!({
                    "id":"app_1", "status":"active", "title":"我的标题", "compress_round":2,
                    "messages":[user("tail")], "compressed":[chunk(2)],
                    "super_compressed":{"schema_version":2,"chunk":"merged_1_1","merged_from_chunks":["1"],"overview":["阶段"],"source_message_ids":["#1..#1"]}
                }),
            );
            // 同 ID 旧快照落后，不能和主文件拼接，也不应造成假重复。
            write(
                &history.join("index.json"),
                json!({"id":"app_1","status":"active","compress_round":0,"messages":[user("first")]}),
            );
            write(
                &store.history_dir().join("archived_1/index.json"),
                json!({"id":"archived_1","status":"archived","messages":[user("archived")]}),
            );
            write(&history.join("chunks/1.json"), chunk(1));
            write(&history.join("raw/1.json"), json!([user("first")]));
            write(
                &history.join("raw/2.json"),
                json!({"kind":"messages","session_id":"app_1","chunk":"2","messages":[user("second")]}),
            );
            write(&history.join("raw/3.json"), json!([user("uncommitted")]));
            write(
                &history.join("raw/merged_1_1.json"),
                json!({"type":"stage_memory"}),
            );
            Self {
                root,
                store,
                history,
            }
        }

        fn no_write(&self) -> ChunkMigrationStats {
            self.store
                .migrate_chunks(
                    MODE,
                    None,
                    &|_| panic!("不应有改写进度"),
                    &mut |_| panic!("不应备份"),
                    &mut || panic!("不应发布备份"),
                )
                .unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn user(id: &str) -> Value {
        json!({"role":"user","time":"2026-12-28-11:00:00","content":id,"meta":{"source":"desktop","trust":"owner","run_id":id}})
    }

    fn write(path: &Path, value: Value) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
    }

    fn read(path: &Path) -> Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn checks_then_publishes_only_changed_originals_and_repeats_without_writes() {
        let f = Fixture::new();
        let main = f.store.current_file();
        // 旧普通块可能超过新摘要的 12 个关键词限额，主文件和外置块都要无损迁移。
        let keywords = json!((1..=15).map(|n| format!("旧专名{n}")).collect::<Vec<_>>());
        let mut session = read(&main);
        session["compressed"][0]["keywords"] = keywords.clone();
        write(&main, session);
        let archived = f.history.join("chunks/1.json");
        let mut chunk = read(&archived);
        chunk["keywords"] = keywords.clone();
        write(&archived, chunk);
        let originals = [
            main.clone(),
            f.history.join("index.json"),
            f.store.history_dir().join("archived_1/index.json"),
            f.history.join("raw/1.json"),
            f.history.join("raw/2.json"),
            f.history.join("chunks/1.json"),
        ]
        .map(|p| (p.clone(), fs::read(p).unwrap()));
        let plan = f.store.inspect_chunk_migration(MODE);
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        assert_eq!(plan.changed, originals.len());
        assert_eq!(
            plan.bytes,
            originals.iter().map(|(_, b)| b.len() as u64).sum::<u64>()
        );
        for (path, bytes) in &originals {
            assert_eq!(&fs::read(path).unwrap(), bytes);
        }
        let dir = f.root.join("maintenance/backups/test-run");
        assert!(!dir.parent().unwrap().exists());
        let backup = RefCell::new(BackupWriter::new(dir.clone(), f.root.clone()));
        let report = f
            .store
            .migrate_chunks(
                MODE,
                None,
                &|_| assert!(dir.join("manifest.json").is_file()),
                &mut |path| backup.borrow_mut().backup(path),
                &mut || backup.borrow_mut().publish(),
            )
            .unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.changed, plan.changed);
        let listed = backup::list(dir.parent().unwrap());
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].files, originals.len());
        assert!(
            backup::validate(&dir).is_err(),
            "原始块只能查阅，不能扩大旧恢复路径"
        );
        for (path, bytes) in originals {
            assert_eq!(
                fs::read(dir.join(path.strip_prefix(&f.root).unwrap())).unwrap(),
                bytes
            );
        }
        let after = read(&main);
        assert_eq!(after["id"], "app_1");
        assert_eq!(after["title"], "我的标题");
        assert_eq!(after["turns"][0]["turn_id"], "tail");
        assert!(after.get("messages").is_none());
        assert_eq!(after["super_compressed"]["schema_version"], 3);
        assert_eq!(after["compressed"][0]["schema_version"], 3);
        assert_eq!(
            read(&f.history.join("index.json"))["turns"][0]["turn_id"],
            "first"
        );
        assert_eq!(
            read(&f.store.history_dir().join("archived_1/index.json"))["turns"][0]["turn_id"],
            "archived"
        );
        let chunk = read(&f.history.join("chunks/1.json"));
        assert_eq!(chunk["schema_version"], 3);
        assert_eq!(chunk["keywords"], keywords);
        assert_eq!(after["compressed"][0]["keywords"], keywords);
        assert_eq!(chunk["summary"][0], "摘要".repeat(1200));
        assert_eq!(chunk["summary"][1], "验证结果");
        assert!(chunk.get("source_message_ids").is_none());
        for (n, id) in [(1, "first"), (2, "second")] {
            assert_eq!(
                read(&f.history.join(format!("raw/{n}.json")))[0]["turn_id"],
                id
            );
        }
        assert_eq!(
            read(&f.history.join("raw/3.json")),
            json!([user("uncommitted")])
        );
        assert_eq!(
            read(&f.history.join("raw/merged_1_1.json")),
            json!({"type":"stage_memory"})
        );
        let repeat = f.no_write();
        assert!(repeat.errors.is_empty(), "{:?}", repeat.errors);
        assert_eq!(repeat.changed, 0);
        assert_eq!(repeat.chunks, 2);

        let loaded = f.store.read_current().unwrap();
        f.store.write_current(&loaded).unwrap();
        assert_eq!(read(&main)["compressed"][0]["keywords"], keywords);
    }

    #[test]
    fn old_desktop_raw_and_stage_keywords_migrate_together_without_granting_recall() {
        use crate::session::{MessageOrigin, RecallAccess, RecallTarget, SessionStore, TrustLevel};
        let f = Fixture::new();
        let id = "app_2026-09-06-10_15_00";
        let dir = f.store.history_dir().join(id);
        fs::remove_dir_all(&f.history).unwrap();
        let main = f.store.current_file();
        let index = dir.join("index.json");
        let input = json!({"role":"user","time":"t","content":"合成输入"});
        let chunk = |n| json!({"chunk":n,"summary":["普通摘要"],"source_message_ids":["#1..#4"]});
        let data = json!({"id":id,"status":"active","compress_round":5,
            "messages":[input], "compressed":[chunk(4),chunk(5)],
            "super_compressed":{"schema_version":2,"chunk":"merged_1_3","merged_from_chunks":["1","2","3"],
                "overview":["阶段概述"],"keywords":["概述","独有词甲","独有词乙","独有词甲"]}});
        write(&index, data.clone());
        let mut current = data;
        current["messages"].as_array_mut().unwrap().extend([
            user("verified"),
            json!({"role":"assistant","time":"t","content":"","tool_calls":[
                {"id":"verified-call","name":"read_file","arguments":{"path":"test.txt"}}]}),
            json!({"role":"tool","time":"t","content":"可信结果","tool_call_id":"verified-call",
                "name":"read_file","success":true,"origin":{"source":"desktop","trust":"owner","run_id":"verified"}}),
        ]);
        write(&main, current);
        let artifacts = f.store.session_path().join("artifacts").join(id);
        fs::create_dir_all(&artifacts).unwrap();
        fs::write(artifacts.join("old-result.txt"), "test").unwrap();
        write(
            &dir.join("raw/merged_1_3.json"),
            json!({"type":"merged_summary",
            "created_at":"2026-09-06T11:00:00+08:00", "merged_from_chunks":["1","2","3"],
            "summary":["早期合并摘要"]}),
        );
        for n in 1..=5 {
            let call = format!("call-{n}");
            let mut records = json!([
                input,
                {"role":"assistant","time":"t","content":"","tool_calls":[{"id":call,"name":"read_file","arguments":{"file_path":"demo.txt"}}]},
                {"role":"tool","time":"t","content":"合成结果","name":"read_file","success":true,"tool_call_id":call},
                {"role":"assistant","time":"t","content":"完成"}
            ]);
            if n == 5 {
                records[2]["artifact"] = json!({"id":"old-result","bytes":4,"chars":4});
            }
            write(&dir.join(format!("raw/{n}.json")), records);
            if n > 3 {
                write(&dir.join(format!("chunks/{n}.json")), chunk(n));
            }
        }
        let raw = dir.join("raw/4.json");
        let originals = [&main, &index, &raw].map(|path| (path, fs::read(path).unwrap()));
        let plan = f.store.inspect_chunk_migration(MODE);
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        for (path, bytes) in &originals {
            assert_eq!(&fs::read(path).unwrap(), bytes);
        }
        let archive = f.root.join("maintenance/backups/desktop-run");
        let backup = RefCell::new(BackupWriter::new(archive.clone(), f.root.clone()));
        let report = f
            .store
            .migrate_chunks(
                MODE,
                None,
                &|_| {},
                &mut |p| backup.borrow_mut().backup(p),
                &mut || backup.borrow_mut().publish(),
            )
            .unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.changed, plan.changed);
        assert_eq!(
            backup::list(archive.parent().unwrap())[0].files,
            report.changed
        );
        for (path, bytes) in originals {
            assert_eq!(
                fs::read(archive.join(path.strip_prefix(&f.root).unwrap())).unwrap(),
                bytes
            );
        }
        for path in [&main, &index] {
            let saved = read(path);
            assert_eq!(
                saved["super_compressed"]["overview"],
                json!(["阶段概述", "相关词：独有词甲、独有词乙"])
            );
            assert!(saved["super_compressed"].get("keywords").is_none());
            assert_eq!(saved["turns"][0]["messages"][0]["content"], "合成输入");
        }
        let messages = f.store.read_raw_chunk(id, 4).unwrap();
        assert_eq!(messages.len(), 4);
        assert!(
            matches!(&messages[2], crate::session::Message::Tool {origin: Some(o), content, ..} if o.trust == TrustLevel::Unknown && content == "合成结果")
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&turns::encode_raw(&messages).unwrap()).unwrap(),
            read(&raw)
        );
        let loaded = f.store.read_current().unwrap();
        f.store.write_current(&loaded).unwrap();
        assert_eq!(read(&main)["turns"][0]["unverified"], true);
        assert_eq!(read(&index)["turns"].as_array().unwrap().len(), 1);
        let desktop = MessageOrigin::desktop_owner();
        let accesses = || [RecallAccess::Desktop, RecallAccess::Model(&desktop)];
        let arguments = |tool_call_id| RecallTarget::Arguments {
            tool_call_id,
            run_id: None,
        };
        for access in accesses() {
            assert!(f
                .store
                .recall_tool_record(id, arguments("call-4"), access)
                .is_err());
        }
        for access in accesses() {
            assert!(f
                .store
                .recall_tool_record(id, RecallTarget::Artifact("old-result"), access)
                .is_err());
        }
        for access in accesses() {
            assert!(f
                .store
                .recall_tool_record(id, arguments("verified-call"), access)
                .is_ok());
        }
        let again = f.no_write();
        assert!(
            again.errors.is_empty() && again.changed == 0,
            "{:?}",
            again.errors
        );
    }

    #[test]
    fn mixed_desktop_turn_and_legacy_dates_use_the_committed_raw_history() {
        let f = Fixture::new();
        let id = "app_2026-09-06-10_15_00";
        let dir = f.store.history_dir().join(id);
        fs::remove_dir_all(&f.history).unwrap();
        let main = f.store.current_file();
        let index = dir.join("index.json");
        let chunk = |n| {
            let mut chunk = json!({"chunk":n,"summary":["普通摘要"]});
            if n == 5 {
                chunk["time_range"] = json!("旧版的自由文本日期");
            }
            chunk
        };
        let data = json!({"id":id,"status":"active","compress_round":5,"messages":[],
            "compressed":[chunk(4),chunk(5)],
            "super_compressed":{"schema_version":2,"chunk":"merged_1_3","merged_from_chunks":["1","2","3"],
                "overview":["阶段概述"],"time_range":"早期阶段"}});
        write(&main, data.clone());
        write(&index, data);
        for n in 1..=5 {
            let input =
                json!({"role":"user","time":format!("2026-09-0{n}-12:00:00"),"content":"合成输入"});
            let mut records = vec![input];
            if n == 5 {
                records.resize(33, records[0].clone());
                records.extend([
                    json!({"role":"user","time":"2026-09-06-12:00:00","content":"旧图",
                        "meta":{"source":"desktop","trust":"owner","attachments":[{"path":"image/a.png"}]}}),
                    json!({"role":"assistant","time":"t","content":"","tool_calls":[{"id":"call","name":"read_file","arguments":{}}]}),
                    json!({"role":"tool","time":"t","content":"记录","tool_call_id":"call","name":"read_file","success":true}),
                ]);
            }
            write(&dir.join(format!("raw/{n}.json")), json!(records));
            write(&dir.join(format!("chunks/{n}.json")), chunk(n));
        }
        let plan = f.store.inspect_chunk_migration(MODE);
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        assert_eq!(read(&index)["super_compressed"]["time_range"], "早期阶段");
        let report = f
            .store
            .migrate_chunks(MODE, None, &|_| {}, &mut |_| Ok(()), &mut || Ok(()))
            .unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let raw = read(&dir.join("raw/5.json"));
        assert_eq!(raw[33]["unverified"], true);
        assert_eq!(
            raw[33]["messages"][0]["meta"]["attachments"][0]["path"],
            "image/a.png"
        );
        for path in [&main, &index] {
            let saved = read(path);
            assert_eq!(
                saved["super_compressed"]["time_range"],
                "2026-09-01 ~ 2026-09-03"
            );
            assert!(saved["compressed"][0].get("time_range").is_none());
            assert_eq!(
                saved["compressed"][1]["time_range"],
                "2026-09-05 ~ 2026-09-06"
            );
            assert_eq!(saved["compressed"][1], read(&dir.join("chunks/5.json")));
        }
        let repeat = f.no_write();
        assert!(repeat.errors.is_empty() && repeat.changed == 0);
    }

    #[test]
    fn invalid_legacy_dates_are_optional_but_v3_remains_strict() {
        let f = Fixture::new();
        let main = f.store.current_file();
        let mut data = read(&main);
        data["super_compressed"]["time_range"] = json!("2026-02-30");
        data["compressed"][0]["time_range"] = json!("2026-12-19");
        write(&main, data);
        let mut unknown = user("first");
        unknown["time"] = json!("无日期");
        write(&f.history.join("raw/1.json"), json!([unknown]));
        let report = f
            .store
            .migrate_chunks(MODE, None, &|_| {}, &mut |_| Ok(()), &mut || Ok(()))
            .unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let mut saved = read(&main);
        assert!(saved["super_compressed"].get("time_range").is_none());
        assert_eq!(saved["compressed"][0]["time_range"], "2026-12-19");
        saved["super_compressed"]["time_range"] = json!("2026-02-30");
        write(&main, saved.clone());
        assert!(f.no_write().errors.join(" ").contains("日期范围无效"));
        assert_eq!(read(&main), saved);
    }

    #[test]
    fn only_verified_legacy_prefix_can_replace_a_missing_archived_summary() {
        let f = Fixture::new();
        let merged = f.history.join("raw/merged_1_1.json");
        let chunk = f.history.join("chunks/1.json");
        fs::remove_file(&chunk).unwrap();
        assert!(
            !f.no_write().errors.is_empty(),
            "阶段快照不能代替旧合并摘要"
        );
        write(
            &merged,
            json!({"type":"merged_summary","created_at":"2026-12-28T11:00:00+08:00",
            "merged_from_chunks":["1"],"summary":["早期唯一合并来源"]}),
        );
        let original = fs::read(&merged).unwrap();
        let report = f
            .store
            .migrate_chunks(
                MODE,
                None,
                &|_| {},
                &mut |path| {
                    assert_ne!(path, merged.as_path());
                    Ok(())
                },
                &mut || Ok(()),
            )
            .unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.legacy_summaries, 1);
        assert_eq!(report.changed, 5);
        assert_eq!(fs::read(&merged).unwrap(), original);
        assert!(!chunk.exists());
        let repeat = f.no_write();
        assert!(repeat.errors.is_empty(), "{:?}", repeat.errors);
        assert_eq!(repeat.legacy_summaries, 1);
        assert_eq!(repeat.changed, 0);
    }

    #[test]
    fn changed_raw_after_publication_stops_before_overwriting_dependencies() {
        let f = Fixture::new();
        let raw = f.history.join("raw/1.json");
        let before = fs::read(f.store.current_file()).unwrap();
        let changed = json!([user("changed-after-preflight")]);
        let report = f
            .store
            .migrate_chunks(MODE, None, &|_| {}, &mut |_| Ok(()), &mut || {
                write(&raw, changed.clone());
                Ok(())
            })
            .unwrap();
        assert!(report.errors.join(" ").contains("预检后文件已变化"));
        assert_eq!(report.changed, 0);
        assert_eq!(read(&raw), changed);
        assert_eq!(fs::read(f.store.current_file()).unwrap(), before);
    }

    #[test]
    fn invalid_raw_or_source_blocks_the_whole_batch_before_backup() {
        for case in [
            "empty",
            "mixed",
            "wrong_id",
            "duplicate",
            "tail_duplicate",
            "missing",
            "source",
            "embedded",
            "stage",
            "extension",
            "boundary",
        ] {
            let f = Fixture::new();
            let raw = f.history.join("raw/1.json");
            let chunk = f.history.join("chunks/1.json");
            let main = f.store.current_file();
            let mut session = read(&main);
            match case {
                "empty" => write(&raw, json!([])),
                "mixed" => write(
                    &raw,
                    json!([user("ok"), {"turn_id":"wrong", "messages":[]}]),
                ),
                "wrong_id" => write(
                    &raw,
                    json!({"kind":"messages","session_id":"foreign","chunk":"1","messages":[user("first")]}),
                ),
                "duplicate" => write(&raw, json!([user("second")])),
                "tail_duplicate" => write(&raw, json!([user("tail")])),
                "missing" => fs::remove_file(&raw).unwrap(),
                "source" => {
                    let mut value = read(&chunk);
                    value["source_message_ids"] = json!(["#1..#2"]);
                    write(&chunk, value);
                }
                "extension" => {
                    let mut value = read(&chunk);
                    value["future"] = json!(true);
                    write(&chunk, value);
                }
                "embedded" => session["compressed"][0]["source_message_ids"] = json!(["#1..#2"]),
                "stage" => session["super_compressed"]["source_message_ids"] = json!(["#1..#2"]),
                "boundary" => session["compress_round"] = json!(3),
                _ => unreachable!(),
            }
            write(&main, session.clone());
            let plan = f.store.inspect_chunk_migration(MODE);
            assert!(!plan.errors.is_empty(), "{case}");
            let report = f.no_write();
            assert!(!report.errors.is_empty(), "{case}");
            assert_eq!(report.changed, 0);
            assert_eq!(read(&main), session);
        }
    }
}
