// 数据扫描的共享实现。
//
// 只读：读取配置与会话 JSON，判断旧结构、旧块和索引一致性的线索；
// 不读取 raw 原始转录，不写任何文件。

use std::path::Path;

use super::types::{MaintenanceCtx, SessionScan};
#[cfg(test)]
use crate::session::types::{super_value_is_legacy, CompressedChunk, SessionData};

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

/// 扫描会话目录（只读）。`ctx` 版本用 OnceCell 复用同一次 overview 的结果。
pub fn scan_sessions(ctx: &MaintenanceCtx<'_>) -> SessionScan {
    ctx.session_scan
        .get_or_init(|| scan_sessions_at(&ctx.config.get().session_path(), DEFAULT_CHUNK_SCAN_CAP))
        .clone()
}

/// 扫描任意会话根目录，供测试与运维命令复用。
pub fn scan_sessions_at(session_root: &Path, cap: usize) -> SessionScan {
    let source = crate::session::store::index_source::scan(session_root, cap);
    SessionScan {
        session_files: source.session_files,
        total_chunks: source.chunks.len(),
        #[cfg(test)]
        old_chunks: source.chunks.iter().filter(|c| c.chunk.schema_version < 2).count(),
        #[cfg(test)]
        old_stage: source.old_stage,
        bytes: source.bytes,
        truncated: source.truncated, errors: source.errors,
        document_ids: source.chunks.iter().map(|c|format!("{}_chunk_{}",c.session_id,c.chunk.chunk)).collect(),
    }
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
        assert!(super_value_is_legacy(&serde_json::json!({
            "super_compressed": [{"summary": ["旧"]}]
        })));
        assert!(super_value_is_legacy(&serde_json::json!({
            "super_compressed": {"summary": ["旧"]}
        })));
        assert!(!super_value_is_legacy(&serde_json::json!({
            "super_compressed": {"overview": ["新"]}
        })));
        assert!(!super_value_is_legacy(&serde_json::json!({
            "super_compressed": {"schema_version": 2}
        })));
        assert!(!super_value_is_legacy(&serde_json::json!({
            "super_compressed": []
        })));
        assert!(!super_value_is_legacy(&serde_json::json!({})));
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
        let history_dir = root.join("history").join("main_2026-01-02-10_00_00");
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

        let mut archived = SessionData::new_active("main_2026-01-02-10_00_00".into());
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
