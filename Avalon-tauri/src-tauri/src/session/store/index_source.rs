//! 重建和只读体检共享可信摘要来源；不读取原始消息块。
use super::files::ensure_safe_session_id;
use crate::session::{types::super_value_is_legacy, CompressedChunk, SessionData, SessionStatus};
use anyhow::{ensure, Context, Result};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
};

pub(crate) struct SourceChunk {
    pub session_id: String,
    pub chunk: CompressedChunk,
    pub active: bool,
}
#[derive(Default)]
pub(crate) struct SourceScan {
    pub chunks: Vec<SourceChunk>,
    pub session_files: usize,
    pub old_stage: usize,
    pub bytes: u64,
    pub truncated: bool,
    pub errors: Vec<String>,
}

fn entries(path: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(path) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ensure!(!path.try_exists()?, "扫描目录不可用");
            return Ok(Vec::new());
        }
        Err(e) => return Err(e).context("读取摘要来源目录失败"),
    };
    let mut paths = entries
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.sort();
    Ok(paths)
}
fn read(path: &Path, scan: &mut SourceScan) -> Result<Vec<u8>> {
    scan.session_files += 1;
    let bytes = fs::read(path).with_context(|| format!("读取摘要来源失败: {}", path.display()))?;
    scan.bytes += bytes.len() as u64;
    Ok(bytes)
}
fn session(path: &Path, scan: &mut SourceScan) -> Result<SessionData> {
    let value = serde_json::from_slice(&read(path, scan)?)?;
    if super_value_is_legacy(&value) {
        scan.old_stage += 1;
    }
    let data: SessionData = serde_json::from_value(value)?;
    if !data.id.is_empty() {
        ensure_safe_session_id(&data.id)?;
    }
    Ok(data)
}
fn add(chunks: &mut BTreeMap<String, CompressedChunk>, chunk: CompressedChunk) -> Result<()> {
    if let Some(old) = chunks.get(&chunk.chunk) {
        ensure!(
            serde_json::to_value(old)? == serde_json::to_value(&chunk)?,
            "同一普通块存在冲突来源"
        );
    } else {
        chunks.insert(chunk.chunk.clone(), chunk);
    }
    Ok(())
}

pub(crate) fn scan(root: &Path, cap: usize) -> SourceScan {
    let mut scan = SourceScan::default();
    if let Err(error) = collect(root, cap, &mut scan) {
        scan.errors.push(format!("{error:#}"));
    }
    scan
}
fn collect(root: &Path, cap: usize, scan: &mut SourceScan) -> Result<()> {
    // 缺失根目录不等同于已完整扫描的合法空会话集。
    let _root = fs::read_dir(root).context("会话根目录不可用")?;
    let mut sessions = BTreeMap::new();
    let mut main_id = None;
    let mut current = entries(&root.join("current"))?;
    current.sort_by_key(|p| (p.file_name().is_none_or(|n| n != "main.json"), p.clone()));
    for path in current {
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        match session(&path, scan) {
            Ok(data) if data.status == SessionStatus::Active && !data.id.is_empty() => {
                if sessions.contains_key(&data.id) {
                    scan.errors
                        .push("主槽位与旧 current 存在重复会话，需确认来源".into());
                } else {
                    if path.file_name().is_some_and(|name| name == "main.json") {
                        main_id = Some(data.id.clone());
                    }
                    sessions.insert(data.id.clone(), data);
                }
            }
            Ok(_) => {}
            Err(error) => scan.errors.push(format!("{}: {error:#}", path.display())),
        }
    }
    for dir in entries(&root.join("history"))? {
        if !dir.is_dir() {
            continue;
        }
        let path = dir.join("index.json");
        if !path.try_exists()? {
            continue;
        }
        match session(&path, scan) {
            Ok(data) => {
                if Some(data.id.as_str()) != dir.file_name().and_then(|n| n.to_str()) {
                    scan.errors
                        .push(format!("会话索引 ID 与目录不符: {}", path.display()));
                    continue;
                }
                // 主 current 权威，活动占位和上次切换留下的归档不覆盖主槽位。
                if data.status == SessionStatus::Archived {
                    if !sessions.contains_key(&data.id) {
                        sessions.insert(data.id.clone(), data);
                    } else if main_id.as_deref() != Some(data.id.as_str()) {
                        scan.errors.push(format!(
                            "旧 current 与可信归档存在会话冲突，需确认来源: {}",
                            data.id
                        ));
                    }
                }
            }
            Err(error) => scan.errors.push(format!("{}: {error:#}", path.display())),
        }
    }
    let mut files_seen = 0;
    for data in sessions.into_values() {
        let mut chunks = BTreeMap::new();
        let mut complete = true;
        for chunk in &data.compressed {
            if let Err(e) = add(&mut chunks, chunk.clone()) {
                scan.errors.push(format!("{}: {e:#}", data.id));
            }
        }
        match entries(&root.join("history").join(&data.id).join("chunks")) {
            Ok(paths) => {
                for path in paths {
                    if path.extension().is_none_or(|e| e != "json") {
                        continue;
                    }
                    if files_seen >= cap {
                        scan.truncated = true;
                        complete = false;
                        break;
                    }
                    files_seen += 1;
                    let result = (|| -> Result<()> {
                        let chunk: CompressedChunk = serde_json::from_slice(&read(&path, scan)?)?;
                        ensure!(
                            path.file_stem().and_then(|s| s.to_str()) == Some(chunk.chunk.as_str()),
                            "普通块文件名与内部块号不符"
                        );
                        ensure!(
                            !chunk.chunk.is_empty()
                                && chunk.chunk.bytes().all(|b| b.is_ascii_digit()),
                            "普通块号非法"
                        );
                        add(&mut chunks, chunk)
                    })();
                    if let Err(e) = result {
                        scan.errors.push(format!("{}: {e:#}", path.display()));
                    }
                }
            }
            Err(e) => {
                complete = false;
                scan.errors.push(format!("{}: {e:#}", data.id));
            }
        }
        if complete {
            if let Some(stage) = &data.super_compressed {
                for n in &stage.merged_from_chunks {
                    if n.parse::<u64>().is_ok_and(|v| v > 0 && v.to_string() == *n)
                        && !chunks.contains_key(n)
                    {
                        scan.errors
                            .push(format!("会话 {} 缺少阶段来源普通块 {n}", data.id));
                    }
                }
            }
        }
        for chunk in chunks.into_values() {
            if !chunk.index_text().is_empty() {
                scan.chunks.push(SourceChunk {
                    session_id: data.id.clone(),
                    chunk,
                    active: data.status == SessionStatus::Active,
                });
            }
        }
    }
    // 集合按文档键稳定排序，不让目录枚举顺序决定冲突结果或编码顺序。
    let mut seen = HashMap::new();
    for c in &scan.chunks {
        ensure!(
            seen.insert(format!("{}_chunk_{}", c.session_id, c.chunk.chunk), ())
                .is_none(),
            "重复文档 ID"
        );
    }
    Ok(())
}
