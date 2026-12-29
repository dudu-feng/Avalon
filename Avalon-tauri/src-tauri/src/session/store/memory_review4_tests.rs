use super::*;
use crate::tool::memory_tools::read_memory_chunk;

fn chunk(n: usize, text: &str) -> CompressedChunk {
    serde_json::from_value(json!({"schema_version":2,"chunk":n,"summary":[text]})).unwrap()
}

#[cfg(windows)]
#[tokio::test]
async fn stale_switch() {
    for blocked in [false, true] {
        let f = Fixture::new();
        let s = &f.store;
        let mut a = s.read_current().unwrap();
        let id = a.id.clone();
        a.compress_round = 1;
        a.compressed = vec![chunk(1, "old")];
        a.messages.push(message("tail"));
        s.write_raw_chunk(&id, 1, &[message("original")]).unwrap();
        s.write_current(&a).unwrap();
        assert_eq!(s.read_session_raw_messages(&id).unwrap().len(), 2);
        let raw = s.history_dir().join(&id).join("raw/1.json");
        let artifact = s
            .write_tool_artifact(&id, "saved", "original-tool")
            .unwrap();
        fs::write(s.current_file(), b"{broken").unwrap();
        let s = f.reopen();
        s.init_session().unwrap();
        let index = s.history_dir().join(&id).join("index.json");
        let current = fs::read(s.current_file()).unwrap();
        let snapshot = fs::read(&index).unwrap();
        let original = fs::read(&raw).unwrap();
        let held = blocked.then(|| hold(&s.current_file()));
        assert!(s.switch_session(&id).await.is_err(), "待恢复项不得普通切换");
        drop(held);
        assert_eq!(fs::read(s.current_file()).unwrap(), current);
        assert_eq!(fs::read(&index).unwrap(), snapshot);
        assert_eq!(fs::read(&raw).unwrap(), original);
        assert!(s.tool_artifact_available(&id, &artifact));
        assert!(s.delete_session(&id).is_err());
        for _ in 0..2 {
            let reopened = f.reopen();
            reopened.init_session().unwrap();
            assert!(reopened
                .list_sessions()
                .unwrap()
                .iter()
                .any(|m| m.id == id && m.status == SessionStatus::Inactive));
            assert_eq!(fs::read(&raw).unwrap(), original);
        }
        assert_eq!(fs::read_dir(raw.parent().unwrap()).unwrap().count(), 1);
    }
}

#[test]
fn raw_tool() {
    let f = Fixture::new();
    let s = &f.store;
    let id = "main_2024-01-01-01_02_03";
    let mut a = SessionData::new_active(id.into());
    a.status = SessionStatus::Archived;
    a.compress_round = 1;
    s.write_session_index(&a).unwrap();
    s.write_raw_chunk(id, 1, &[message("good")]).unwrap();
    let cfg = s.config.get();
    let (_, memory) = vector::build(&cfg, EmbedderHandle::new(cfg.clone())).unwrap();
    let root = s.session_path();
    let read = |n: &str| {
        read_memory_chunk(
            &json!({"doc_id":format!("{id}_chunk_{n}"),"mode":"raw"}),
            memory.as_ref(),
            Some(s),
        )
    };
    assert!(read("1").contains("good"));
    s.write_raw_chunk(id, 2, &[message("extramarker")]).unwrap();
    assert!(!read("2").contains("extramarker"));
    let raw = s.history_dir().join(id).join("raw/1.json");
    for (kind, owner, n) in [
        ("messages", "other", "1"),
        ("messages", id, "9"),
        ("other", id, "1"),
    ] {
        fs::write(
            &raw,
            json!({"kind":kind,"session_id":owner,"chunk":n,"messages":[message("wrongmarker")]})
                .to_string(),
        )
        .unwrap();
        assert!(!read("1").contains("wrongmarker"));
    }
    fs::write(&raw, serde_json::to_vec(&[message("legacy")]).unwrap()).unwrap();
    assert!(read("1").contains("legacy"));
    for n in ["0", "01", "merged_1_2", "../1"] {
        assert!(!read(n).contains("legacy"));
    }
    a.compress_round = 0;
    s.write_session_index(&a).unwrap();
    assert!(!read("1").contains("legacy"));
    a.compress_round = 1;
    a.status = SessionStatus::Active;
    s.write_session_index(&a).unwrap();
    assert!(!read("1").contains("legacy"));
    assert!(!read("1").contains(&root.display().to_string()));
}

#[test]
fn recallable_artifacts_follow_strict_access() {
    use crate::engine::history;
    let f = Fixture::new();
    let s = &f.store;
    let mut d = s.read_current().unwrap();
    let origin = MessageOrigin::desktop_owner();
    let a = s.write_tool_artifact(&d.id, "ref", "正文").unwrap();
    let record = history::tool_entry(
        "call",
        "read_file",
        json!({}),
        true,
        "preview",
        Some(a.clone()),
        &origin,
    );
    // 直接构造仅含工具记录的旧文件，核对遗留来源及重复引用的权限。
    d.messages = vec![record.clone()];
    fs::write(s.current_file(), serde_json::to_vec(&d).unwrap()).unwrap();
    let available = || {
        s.recallable_tool_artifacts(&d.id, &origin, &[])
            .contains("ref")
    };
    assert!(available());
    assert_eq!(
        s.recall_tool_record(
            &d.id,
            RecallTarget::Artifact("ref"),
            RecallAccess::Model(&origin)
        )
        .unwrap(),
        "正文"
    );
    d.messages.push(record.clone());
    s.write_current(&d).unwrap();
    assert!(!available());
    d.messages = vec![record];
    s.write_current(&d).unwrap();
    let file = s
        .session_path()
        .join("artifacts")
        .join(&d.id)
        .join("ref.txt");
    fs::write(&file, "bad").unwrap();
    assert!(!available());
    fs::remove_file(&file).unwrap();
    assert!(!available());
    s.write_tool_artifact(&d.id, "ref", "正文").unwrap();
    assert!(available());
    let mut wrong = origin.clone();
    wrong.source = MessageSource::Task;
    wrong.task_id = Some("other".into());
    assert!(s.recallable_tool_artifacts(&d.id, &wrong, &[]).is_empty());
    s.write_raw_chunk(&d.id, 2, &[message("gap")]).unwrap();
    assert!(!available());
}

#[test]
fn archive_publish_retry() {
    let f = Fixture::new();
    let s = &f.store;
    let id = s.read_current().unwrap().id;
    let dir = s.history_dir().join(&id).join("chunks");
    fs::create_dir_all(dir.join("2.json")).unwrap();
    let chunks = [chunk(1, "first"), chunk(2, "second")];
    assert!(s.archive_chunks(&id, &chunks).is_err());
    let first = fs::read(dir.join("1.json")).unwrap();
    fs::remove_dir(dir.join("2.json")).unwrap();
    s.archive_chunks(&id, &chunks).unwrap();
    s.archive_chunks(&id, &chunks).unwrap();
    assert_eq!(fs::read(dir.join("1.json")).unwrap(), first);
    assert!(s.archive_chunks(&id, &[chunk(1, "conflict")]).is_err());
    assert_eq!(fs::read(dir.join("1.json")).unwrap(), first);
    fs::write(dir.join("2.json"), b"broken").unwrap();
    assert!(s.archive_chunks(&id, &chunks).is_err());
    assert_eq!(fs::read(dir.join("2.json")).unwrap(), b"broken");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
}

#[tokio::test]
async fn raw_tool_registry() {
    use crate::tool::{ToolContext, ToolRegistry, ToolSet};
    let f = Fixture::new();
    let s = &f.store;
    let mut d = s.read_current().unwrap();
    d.compress_round = 1;
    s.write_raw_chunk(&d.id, 1, &[message("registrymarker")])
        .unwrap();
    s.write_current(&d).unwrap();
    let cfg = s.config.get();
    let (_, memory) = vector::build(&cfg, EmbedderHandle::new(cfg.clone())).unwrap();
    let tools = ToolSet::new()
        .with_memory(memory)
        .with_session(Arc::new(f.reopen()));
    let output = tools
        .invoke_tool(
            &ToolContext::owner_desktop(),
            "read_memory_chunk",
            &json!({"doc_id":format!("{}_chunk_1",d.id),"mode":"raw"}),
        )
        .await;
    assert!(output.contains("registrymarker"), "{output}");
}
