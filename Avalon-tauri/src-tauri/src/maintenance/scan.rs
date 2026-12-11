// 数据扫描的共享实现。
//
// 只读：读取配置与会话 JSON，判断旧结构、旧块和索引一致性的线索；
// 不读取 raw 原始转录，不写任何文件。

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use serde_json::Value;

use super::types::{MaintenanceCtx, SessionScan};
use crate::session::types::{CompressedChunk, SessionData, SessionStatus};

/// 归档块目录默认最多扫描的文件数；超过后只做抽样并提示。
pub const DEFAULT_CHUNK_SCAN_CAP: usize = 2000;

/// 旧版 `[llm]` 配置：models 为空，且 llm 段里有非空的旧字段。
///
/// 与 `migrate_legacy_llm` 的触发条件一致：只检查原始 TOML 文本，
/// 避免受内存中已完成迁移的配置影响。
pub fn config_legacy(content: &str) -> bool {
    let Ok(value) = content.parse::<toml::Value>() else {
        return false;
    };
    let models_empty = value
        .get("models")
        .and_then(toml::Value::as_array)
        .map(Vec::is_empty)
        .unwrap_or(true);
    if !models_empty {
        return false;
    }
    let Some(llm) = value.get("llm").and_then(toml::Value::as_table) else {
        return false;
    };
    ["api_key", "model", "base_url"].iter().any(|key| {
        llm.get(*key)
            .and_then(toml::Value::as_str)
            .is_some_and(|v| !v.trim().is_empty())
    })
}

/// 旧超级压缩块形状：
/// - 非空数组（旧 Python 端 `super_compressed` 存合并块列表）；
/// - 对象但不含 `overview`，且 `schema_version < 2`。
pub fn super_is_legacy(value: &Value) -> bool {
    let Some(stage) = value.get("super_compressed") else {
        return false;
    };
    match stage {
        Value::Null => false,
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => {
            if map.is_empty() {
                return false;
            }
            let has_new_shape = map.contains_key("overview")
                || map
                    .get("schema_version")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    >= 2;
            !has_new_shape
        }
        _ => false,
    }
}

/// 扫描会话目录（只读）。`ctx` 版本用 OnceCell 复用同一次 overview 的结果。
pub fn scan_sessions(ctx: &MaintenanceCtx<'_>) -> SessionScan {
    ctx.session_scan
        .get_or_init(|| scan_sessions_at(&ctx.config.get().session_path(), DEFAULT_CHUNK_SCAN_CAP))
        .clone()
}

/// 扫描任意会话根目录，供测试与运维命令复用。
pub fn scan_sessions_at(session_root: &Path, cap: usize) -> SessionScan {
    let mut scan = SessionScan::default();
    // 与 rebuild_index 的 doc_id 去重口径保持一致：同一会话同一块号只算一次
    let mut seen: HashSet<String> = HashSet::new();
    let mut chunk_files_seen = 0usize;

    // ① current/*.json：正常只有 main.json，旧数据可能有分渠道文件
    let current_dir = session_root.join("current");
    if let Ok(entries) = fs::read_dir(&current_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            scan.session_files += 1;
            scan.bytes += file_len(&path);
            if let Some(data) = scan_session_file(&path, &mut scan) {
                // 重建只索引 current 中的活跃会话
                if data.status == SessionStatus::Active {
                    for chunk in &data.compressed {
                        count_chunk(&data.id, chunk, &mut scan, &mut seen);
                    }
                }
            }
        }
    }

    // ② history/{id}/index.json + history/{id}/chunks/*.json
    let history = session_root.join("history");
    if let Ok(entries) = fs::read_dir(&history) {
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }

            let index = dir.join("index.json");
            let mut archived_id: Option<String> = None;
            if index.is_file() {
                scan.session_files += 1;
                scan.bytes += file_len(&index);
                if let Some(data) = scan_session_file(&index, &mut scan) {
                    // 重建只处理归档状态的 index；active 占位 index 会被跳过
                    if data.status == SessionStatus::Archived && !data.id.is_empty() {
                        for chunk in &data.compressed {
                            count_chunk(&data.id, chunk, &mut scan, &mut seen);
                        }
                        archived_id = Some(data.id);
                    }
                }
            }

            // 没有有效归档 index 时，重建不会读取该会话的 chunks 目录
            let Some(session_id) = archived_id else {
                continue;
            };
            let chunks = dir.join("chunks");
            if let Ok(chunk_entries) = fs::read_dir(&chunks) {
                for chunk_entry in chunk_entries.flatten() {
                    let path = chunk_entry.path();
                    if path.extension().and_then(|s| s.to_str()) != Some("json") {
                        continue;
                    }
                    if chunk_files_seen >= cap {
                        scan.truncated = true;
                        break;
                    }
                    chunk_files_seen += 1;
                    scan.session_files += 1;
                    scan.bytes += file_len(&path);
                    scan_chunk_file(&path, &session_id, &mut scan, &mut seen);
                }
            }
        }
    }

    scan
}

fn scan_session_file(path: &Path, scan: &mut SessionScan) -> Option<SessionData> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) => {
            scan.errors
                .push(format!("读取 {} 失败: {e}", path.display()));
            return None;
        }
    };
    let value: Value = match serde_json::from_str(&content) {
        Ok(value) => value,
        Err(e) => {
            scan.errors
                .push(format!("解析 {} 失败: {e}", path.display()));
            return None;
        }
    };
    if super_is_legacy(&value) {
        scan.old_stage += 1;
    }
    match serde_json::from_value(value) {
        Ok(data) => Some(data),
        Err(e) => {
            scan.errors
                .push(format!("解析会话 {} 失败: {e}", path.display()));
            None
        }
    }
}

fn scan_chunk_file(
    path: &Path,
    session_id: &str,
    scan: &mut SessionScan,
    seen: &mut HashSet<String>,
) {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) => {
            scan.errors
                .push(format!("读取 {} 失败: {e}", path.display()));
            return;
        }
    };
    let chunk: CompressedChunk = match serde_json::from_str(&content) {
        Ok(chunk) => chunk,
        Err(e) => {
            scan.errors
                .push(format!("解析归档块 {} 失败: {e}", path.display()));
            return;
        }
    };
    count_chunk(session_id, &chunk, scan, seen);
}

fn count_chunk(
    session_id: &str,
    chunk: &CompressedChunk,
    scan: &mut SessionScan,
    seen: &mut HashSet<String>,
) {
    if chunk.index_text().is_empty() {
        return;
    }
    // chunk 号重复的条目在重建时会被同 session 的去重集合跳过
    if !seen.insert(format!("{session_id}_chunk_{}", chunk.chunk)) {
        return;
    }
    scan.total_chunks += 1;
    if chunk.schema_version < 2 {
        scan.old_chunks += 1;
    }
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_legacy_config() {
        assert!(config_legacy("[llm]\napi_key = \"k\"\nmodel = \"m\"\n"));
        assert!(config_legacy("[llm]\napi_key = \"k\"\n"));
        assert!(!config_legacy(
            "[[models]]\nname = \"d\"\n[llm]\napi_key = \"k\"\n"
        ));
        assert!(!config_legacy("[[models]]\nname = \"d\"\n"));
        assert!(!config_legacy("[llm]\n"));
        assert!(!config_legacy("[llm]\napi_key = \"\"\nmodel = \"\"\n"));
    }

    #[test]
    fn recognizes_super_shapes() {
        assert!(super_is_legacy(&serde_json::json!({
            "super_compressed": [{"summary": ["旧"]}]
        })));
        assert!(super_is_legacy(&serde_json::json!({
            "super_compressed": {"summary": ["旧"]}
        })));
        assert!(!super_is_legacy(&serde_json::json!({
            "super_compressed": {"overview": ["新"]}
        })));
        assert!(!super_is_legacy(&serde_json::json!({
            "super_compressed": {"schema_version": 2}
        })));
        assert!(!super_is_legacy(&serde_json::json!({
            "super_compressed": []
        })));
        assert!(!super_is_legacy(&serde_json::json!({})));
    }

    #[test]
    fn scans_current_and_archived_chunks() {
        let root = std::env::temp_dir().join(format!(
            "avalon_maintenance_scan_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let current_dir = root.join("current");
        let history_dir = root.join("history").join("main_2026-01-01-10_00_00");
        std::fs::create_dir_all(&current_dir).unwrap();
        std::fs::create_dir_all(history_dir.join("chunks")).unwrap();

        let mut current = SessionData::new_active("main_2026-01-01-10_00_00".into());
        current.compressed.push(CompressedChunk {
            chunk: "1".into(),
            summary: vec!["当前块".into()],
            ..Default::default()
        });
        std::fs::write(
            current_dir.join("main.json"),
            serde_json::to_string_pretty(&current).unwrap(),
        )
        .unwrap();

        let mut archived = SessionData::new_active("main_2026-01-01-10_00_00".into());
        archived.status = crate::session::types::SessionStatus::Archived;
        archived.compressed.push(CompressedChunk {
            schema_version: 2,
            chunk: "2".into(),
            summary: vec!["归档块".into()],
            ..Default::default()
        });
        std::fs::write(
            history_dir.join("index.json"),
            serde_json::to_string_pretty(&archived).unwrap(),
        )
        .unwrap();
        std::fs::write(
            history_dir.join("chunks").join("3.json"),
            serde_json::to_string_pretty(&CompressedChunk {
                chunk: "3".into(),
                summary: vec!["归档块文件".into()],
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();

        let scan = scan_sessions_at(&root, DEFAULT_CHUNK_SCAN_CAP);
        assert_eq!(scan.session_files, 3);
        assert_eq!(scan.total_chunks, 3);
        assert_eq!(scan.old_chunks, 2);
        assert_eq!(scan.old_stage, 0);
        assert!(!scan.truncated);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn caps_archived_chunk_scan() {
        let root = std::env::temp_dir().join(format!(
            "avalon_maintenance_cap_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let session = root.join("history").join("s_1");
        let chunks = session.join("chunks");
        std::fs::create_dir_all(&chunks).unwrap();
        let mut archived = SessionData::new_active("s_1".into());
        archived.status = crate::session::types::SessionStatus::Archived;
        std::fs::write(
            session.join("index.json"),
            serde_json::to_string(&archived).unwrap(),
        )
        .unwrap();
        for n in 0..3 {
            std::fs::write(
                chunks.join(format!("{n}.json")),
                serde_json::to_string(&CompressedChunk::default()).unwrap(),
            )
            .unwrap();
        }
        let scan = scan_sessions_at(&root, 1);
        assert!(scan.truncated);
        // index.json + 1 个归档块
        assert_eq!(scan.session_files, 2);
        let _ = std::fs::remove_dir_all(root);
    }
}
