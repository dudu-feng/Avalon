// 恢复只回退摘要文件；必须先证明现有身份、提交边界及所有依赖仍然可用。
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context, Result};
use serde_json::Value;

use super::{FileSessionStore, RawChunkContent};
use crate::session::{artifact, CompressedChunk, Message, SessionData, SessionStatus};

impl FileSessionStore {
    /// 在备份整批字节校验后、任何业务写入前执行；不创建或修复缺失的历史。
    pub(crate) fn preflight_restore(
        &self,
        source: &Path,
        archived: &BTreeMap<PathBuf, Vec<u8>>,
        relatives: &[PathBuf],
    ) -> Result<()> {
        let data_root = self.config.get().data_root();
        let session_root = self.session_path();
        let prefix = session_root
            .strip_prefix(&data_root)
            .context("会话目录不在数据目录内")?;
        let main = self.read_current()?;
        let mut replacements = BTreeMap::new();
        let mut ids = BTreeSet::new();
        for relative in relatives {
            let path = relative
                .strip_prefix(prefix)
                .context("恢复包含非会话文件")?;
            let parts: Vec<_> = path.iter().map(|s| s.to_string_lossy()).collect();
            let value: Value = match archived.get(relative) {
                Some(bytes) => serde_json::from_slice(bytes)?,
                None => serde_json::from_slice(&fs::read(source.join(relative))?)?,
            };
            match parts.as_slice() {
                [current, name] if current == "current" && name == "main.json" => {
                    let saved = self.parse_session_value(&value)?;
                    ensure!(main.status == SessionStatus::Active && saved.status == SessionStatus::Active
                        && !main.id.is_empty() && saved.id == main.id,
                        "恢复主会话身份冲突；请保留备份，在原会话仍为当前会话时重试，跨会话替换需完整回退计划");
                    ensure!(saved.compress_round == main.compress_round,
                        "恢复主会话压缩轮次冲突；摘要备份不能回退 raw 提交边界，请使用完整会话恢复方案");
                    ids.insert(saved.id);
                }
                [history, id, index] if history == "history" && index == "index.json" => {
                    let saved = self.parse_session_value(&value)?;
                    let existing = self.read_session_file(&session_root.join(path))
                        .context("恢复归档已删除或无法验证；摘要备份不能重建已删除会话，请使用包含全部依赖的完整备份")?;
                    ensure!(
                        saved.id == id.as_ref()
                            && existing.id == saved.id
                            && saved.status == SessionStatus::Archived
                            && existing.status == SessionStatus::Archived
                            && main.id != saved.id,
                        "恢复归档身份或可信归档状态冲突；请先核对当前会话与归档目录"
                    );
                    ensure!(
                        existing.compress_round == saved.compress_round,
                        "恢复归档压缩轮次冲突；请使用包含全部依赖的完整备份"
                    );
                    ids.insert(saved.id);
                }
                [history, id, chunks, name] if history == "history" && chunks == "chunks" => {
                    super::files::ensure_safe_session_id(id)?;
                    let chunk: CompressedChunk = serde_json::from_value(value.clone())?;
                    ensure!(
                        name.as_ref() == format!("{}.json", chunk.chunk),
                        "恢复普通块文件名与编号不符"
                    );
                    ids.insert(id.to_string());
                }
                _ => anyhow::bail!("恢复路径没有可验证的会话身份: {}", path.display()),
            }
            replacements.insert(path.to_path_buf(), value);
        }
        let root = session_root.canonicalize()?;
        for id in ids {
            let path = if main.id == id && main.status == SessionStatus::Active {
                PathBuf::from("current/main.json")
            } else {
                PathBuf::from("history").join(&id).join("index.json")
            };
            let existing = self
                .read_session_file(&root.join(&path))
                .context("恢复缺少可信会话索引，已删除归档不能仅恢复摘要")?;
            ensure!(
                existing.id == id
                    && (path == Path::new("current/main.json")
                        || existing.status == SessionStatus::Archived),
                "恢复缺少可信归档身份"
            );
            let restored = match replacements.get(&path) {
                Some(value) => self.parse_session_value(value)?,
                None => existing.clone(),
            };
            // 同时检查现存与回退后的图，逐文件 Partial 也不能引入冲突副本。
            self.validate_restore_dependencies(&root, &existing, &BTreeMap::new())?;
            self.validate_restore_dependencies(&root, &restored, &replacements)?;
            if replacements.contains_key(&path) {
                self.validate_restore_dependencies(&root, &restored, &BTreeMap::new())?;
            }
            self.validate_restore_dependencies(&root, &existing, &replacements)?;
        }
        Ok(())
    }

    fn validate_restore_dependencies(
        &self,
        root: &Path,
        data: &SessionData,
        replacements: &BTreeMap<PathBuf, Value>,
    ) -> Result<()> {
        use crate::maintenance::backup::ensure_safe_path;
        let history = PathBuf::from("history").join(&data.id);
        ensure_safe_path(root, &history.join("raw"))?;
        let nums = self.raw_chunk_nums(&data.id)?;
        ensure!(
            nums.iter().copied().eq(1..=data.compress_round as u64),
            "会话 {} raw 必须连续且严格等于提交轮次；请先修复缺块或隔离未提交块",
            data.id
        );
        let mut messages = data.messages.clone();
        for n in nums {
            let path = history.join("raw").join(format!("{n}.json"));
            ensure_safe_path(root, &path)?;
            let text = super::recall::read_file(root, &path, super::recall::MAX_RECORD_FILE)?
                .context("恢复缺少 raw 依赖")?;
            let raw: RawChunkContent = serde_json::from_str(&text).context("恢复 raw 结构损坏")?;
            if let RawChunkContent::Envelope(file) = &raw {
                ensure!(
                    file.kind == "messages"
                        && file.session_id == data.id
                        && file.chunk == n.to_string(),
                    "恢复 raw 信封归属或编号不符"
                );
            }
            messages.extend(raw.into_messages());
        }
        let mut artifacts = BTreeSet::new();
        for message in messages {
            if let Message::Tool {
                artifact: Some(a), ..
            } = message
            {
                ensure!(
                    artifact::is_safe_id(&a.id) && artifacts.insert(a.id.clone()),
                    "恢复工具引用非法或不唯一"
                );
                ensure!(
                    a.bytes <= super::recall::MAX_ARTIFACT_BYTES,
                    "恢复工具引用超过回读上限"
                );
                let path = PathBuf::from("artifacts")
                    .join(&data.id)
                    .join(format!("{}.txt", a.id));
                let text = super::recall::read_file(root, &path, a.bytes)?
                    .context("恢复缺少工具引用正文；请找回原始工具文件后重试")?;
                ensure!(
                    text.len() == a.bytes && text.chars().count() == a.chars,
                    "恢复工具引用正文大小不符"
                );
            }
        }
        let mut chunks = BTreeMap::new();
        for chunk in &data.compressed {
            add_chunk(&mut chunks, chunk, data.compress_round)?;
        }
        let dir = history.join("chunks");
        ensure_safe_path(root, &dir)?;
        let mut paths = BTreeSet::new();
        match fs::read_dir(root.join(&dir)) {
            Ok(entries) => {
                for entry in entries {
                    let path = entry?.path();
                    if path.extension().is_some_and(|e| e == "json") {
                        paths.insert(path.strip_prefix(root)?.to_path_buf());
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("恢复无法枚举滚出块"),
        }
        paths.extend(
            replacements
                .keys()
                .filter(|p| p.parent() == Some(dir.as_path()))
                .cloned(),
        );
        for path in paths {
            ensure_safe_path(root, &path)?;
            let chunk: CompressedChunk = match replacements.get(&path) {
                Some(value) => serde_json::from_value(value.clone())?,
                None => serde_json::from_slice(&fs::read(root.join(&path))?)?,
            };
            ensure!(
                path.file_stem().and_then(|s| s.to_str()) == Some(chunk.chunk.as_str()),
                "恢复滚出块编号不符"
            );
            add_chunk(&mut chunks, &chunk, data.compress_round)?;
        }
        // 旧滚动摘要只覆盖经原始消息核实的前缀，不能放宽其它块的完整性要求。
        let legacy = super::index_source::legacy_prefix(root, data, &chunks)?;
        let covered = legacy.as_ref().map_or(0, |c| c.merged_from_chunks.len());
        ensure!(
            chunks.len() + covered == data.compress_round,
            "会话 {} 缺少已提交的普通摘要或滚出块，请找回原始 chunks 后重试",
            data.id
        );
        if let Some(stage) = &data.super_compressed {
            // legacy_prefix 已逐项核实前 covered 个引用从 1 开始且连续。
            for n in stage.merged_from_chunks.iter().skip(covered) {
                if n.parse::<usize>().is_ok() {
                    ensure!(chunks.contains_key(n), "恢复缺少阶段来源块 {n}");
                }
            }
        }
        Ok(())
    }

    pub(crate) fn mark_index_source_dirty(&self) -> Result<()> {
        super::index_state::save(&self.config.get().data_root(), true)
    }
}

fn add_chunk(
    chunks: &mut BTreeMap<String, Value>,
    chunk: &CompressedChunk,
    round: usize,
) -> Result<()> {
    let n: usize = chunk.chunk.parse().context("恢复普通摘要块编号非法")?;
    ensure!(
        n > 0 && n <= round && n.to_string() == chunk.chunk,
        "恢复普通摘要超出提交边界"
    );
    let value = serde_json::to_value(chunk)?;
    if let Some(old) = chunks.insert(chunk.chunk.clone(), value.clone()) {
        ensure!(
            old == value,
            "恢复将产生同编号异文块；请使用整组原子恢复方案"
        );
    }
    Ok(())
}
