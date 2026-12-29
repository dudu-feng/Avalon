use std::{fs, path::PathBuf};

use serde_json::json;

use super::*;
use crate::{config::default_config, embedding::EmbedderHandle, vector};

mod memory_review4 {
    include!("memory_review4_tests.rs");
}
mod memory_review4_index {
    include!("memory_review4_index_tests.rs");
}
mod upgrade_review5 {
    include!("upgrade_review5_tests.rs");
}

struct Fixture {
    root: PathBuf,
    store: FileSessionStore,
}

impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("avalon-recovery-{:032x}", rand::random::<u128>()));
        fs::create_dir(&root).unwrap();
        let mut cfg = default_config();
        cfg.config_path = root.join("synthetic.toml");
        cfg.paths.data_root = root.clone();
        cfg.paths.file_root = root.join("files");
        let config = ConfigStore::from_config(cfg.clone());
        let (vector, _) = vector::build(&cfg, EmbedderHandle::new(cfg.clone())).unwrap();
        let store = FileSessionStore::new(config, LlmState::new(1), vector);
        store.init_session().unwrap();
        Self { root, store }
    }

    fn reopen(&self) -> FileSessionStore {
        let cfg = self.store.config.get();
        let (vector, _) = vector::build(&cfg, EmbedderHandle::new(cfg.clone())).unwrap();
        FileSessionStore::new(self.store.config.clone(), self.store.llm.clone(), vector)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn message(text: &str) -> Message {
    let mut origin = MessageOrigin::desktop_owner();
    origin.run_id = Some(format!("test_{:032x}", rand::random::<u128>()));
    Message::User {
        time: "t".into(),
        content: text.into(),
        meta: Some(origin),
    }
}

#[cfg(windows)]
fn hold(path: &std::path::Path) -> fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(path)
        .unwrap()
}

#[test]
fn scoped_turns_keep_recall_permissions_from_main_to_raw() {
    let f = Fixture::new();
    let store = &f.store;
    let mut data = store.read_current().unwrap();
    let cases = json!([
        {"source":"desktop"},
        {"source":"task","task_id":"job"},
        {"source":"feishu","chat_id":"room","sender_id":"same","is_owner":true},
        {"source":"qq","chat_id":"room","sender_id":"same","is_owner":true}
    ]);
    let mut callers = Vec::new();
    for (n, mut turn) in cases.as_array().unwrap().iter().cloned().enumerate() {
        turn["turn_id"] = json!(format!("r{n}"));
        turn["messages"] = json!([
            {"role":"user","time":"t","content":"检查"},
            {"role":"assistant","time":"t","content":"","tool_calls":[{"id":"same","name":"read_file","arguments":{"n":n}}]},
            {"role":"tool","time":"t","content":"ok","tool_call_id":"same","status":"success"}
        ]);
        let parsed: RawChunkContent = serde_json::from_value(json!([turn])).unwrap();
        let messages = parsed.into_messages();
        let Message::User { meta: Some(origin), .. } = &messages[0] else { panic!() };
        callers.push(origin.clone());
        data.messages.extend(messages);
    }
    store.write_current(&data).unwrap();
    for archived in [false, true] {
        if archived {
            store.write_raw_chunk(&data.id, 1, &data.messages).unwrap();
            data.compress_round = 1;
            data.messages.clear();
            store.write_current(&data).unwrap();
        }
        for (i, caller) in callers.iter().enumerate() {
            for n in 0..callers.len() {
                let run = format!("r{n}");
                let target = RecallTarget::Arguments { tool_call_id: "same", run_id: Some(&run) };
                let result = store.recall_tool_record(&data.id, target, RecallAccess::Model(caller));
                assert_eq!(result.is_ok(), i == n);
                if i == n { assert_eq!(result.unwrap(), json!({"n":n}).to_string()); }
            }
            let ambiguous = RecallTarget::Arguments { tool_call_id: "same", run_id: None };
            assert!(store.recall_tool_record(&data.id, ambiguous, RecallAccess::Model(caller)).is_err());
        }
    }
}

#[test]
fn session_recovery_refuses_active_delete() {
    let f = Fixture::new();
    let mut data = f.store.read_current().unwrap();
    data.compress_round = 1;
    data.messages.push(message("retained"));
    f.store
        .write_raw_chunk(&data.id, 1, &(0..4).map(|_| message("raw")).collect::<Vec<_>>())
        .unwrap();
    f.store.write_current(&data).unwrap();
    data.status = SessionStatus::Archived;
    f.store.write_session_index(&data).unwrap();
    let artifact = f.store.session_path().join("artifacts").join(&data.id);
    fs::create_dir_all(&artifact).unwrap();
    fs::write(artifact.join("result.txt"), b"original").unwrap();
    assert!(f.store.delete_session(&data.id).is_err());
    assert_eq!(fs::read(artifact.join("result.txt")).unwrap(), b"original");
    assert_eq!(
        f.store.read_session_raw_messages(&data.id).unwrap().len(),
        5
    );
}

#[cfg(windows)]
#[test]
fn session_recovery_preserves_corrupt_source() {
    let f = Fixture::new();
    let path = f.store.current_file();
    let bytes = b"{\"title\":\"recover-me\",";
    fs::write(&path, bytes).unwrap();
    let held = hold(&path);
    assert!(f.store.get_current_session().is_err());
    assert!(f.store.init_session().is_err());
    assert!(f.store.update_current_session(&[message("new")]).is_err());
    assert_eq!(fs::read(&path).unwrap(), bytes);
    drop(held);
    f.store.init_session().unwrap();
    f.store.init_session().unwrap();
    let backups: Vec<_> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("main.corrupt-"))
        .collect();
    assert_eq!(backups.len(), 1);
    // 隔离目录内保存原件，不能覆盖同名旧备份。
    let backup = if backups[0].path().is_dir() {
        backups[0].path().join("main.json")
    } else {
        backups[0].path()
    };
    assert_eq!(fs::read(backup).unwrap(), bytes);
}

#[tokio::test]
async fn session_recovery_distinct_ids_same_second() {
    let f = Fixture::new();
    // 同一秒连续创建；保留所有索引，避免空会话清理掩盖冲突。
    let mut ids = HashSet::new();
    for _ in 0..4 {
        let data = f.store.get_current_session().unwrap();
        assert!(ids.insert(data.id.clone()));
        f.store
            .update_current_session(&[message(&data.id)])
            .unwrap();
        f.store.create_session().await.unwrap();
    }
    for id in ids {
        assert_eq!(f.reopen().read_session_raw_messages(&id).unwrap().len(), 1);
        assert!(id_epoch(&id) > 0);
    }
}

#[test]
fn session_recovery_fixed_timestamp_allocation() {
    let f = Fixture::new();
    let timestamp = "2024-01-01-10_00_00";
    let base = format!("main_{timestamp}");
    // 只有 raw 的旧目录和遗留 artifact 同样占用候选，不能覆盖。
    let raw = f.store.history_dir().join(&base).join("raw");
    fs::create_dir_all(&raw).unwrap();
    fs::write(raw.join("1.json"), b"original").unwrap();
    let artifact = f
        .store
        .session_path()
        .join("artifacts")
        .join(format!("{base}-000001"));
    fs::create_dir_all(&artifact).unwrap();
    fs::write(artifact.join("result.txt"), b"artifact").unwrap();
    let first = f.store.allocate_session(timestamp).unwrap();
    let second = f.store.allocate_session(timestamp).unwrap();
    assert_eq!(first.id, format!("{base}-000002"));
    assert_eq!(second.id, format!("{base}-000003"));
    assert!(second.id > first.id);
    assert_eq!(first.title, timestamp);
    assert_eq!(id_epoch(&first.id), id_epoch(&base));
    assert!(id_epoch(&first.id) > 0);
    assert_eq!(f.store.doc_timestamp(&first.id), timestamp);
    assert_eq!(meta_from(&first).created_at, meta_from(&second).created_at);
    f.store.write_current(&first).unwrap();
    f.store
        .update_current_session(&[message("自动标题")])
        .unwrap();
    f.store.ensure_title().unwrap();
    assert_eq!(f.store.read_current().unwrap().title, "自动标题");
    f.store.rename_session(&first.id, "自定义标题").unwrap();
    f.store.ensure_title().unwrap();
    assert_eq!(f.reopen().read_current().unwrap().title, "自定义标题");
    assert_eq!(fs::read(raw.join("1.json")).unwrap(), b"original");
    assert_eq!(fs::read(artifact.join("result.txt")).unwrap(), b"artifact");
}

#[cfg(windows)]
#[tokio::test]
async fn session_recovery_create_commit_failure() {
    let f = Fixture::new();
    let id = f.store.read_current().unwrap().id;
    f.store.rename_session(&id, "A-title").unwrap();
    f.store
        .update_current_session(&[message("A-tail")])
        .unwrap();
    let held = hold(&f.store.current_file());
    assert!(f.store.create_session().await.is_err());
    drop(held);
    for _ in 0..2 {
        let reopened = f.reopen();
        reopened.init_session().unwrap();
        let current = reopened.read_current().unwrap();
        assert_eq!(current.id, id);
        assert_eq!(current.title, "A-title");
        assert_eq!(current.messages.len(), 1);
        let list = reopened.list_sessions().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, id);
        assert_eq!(list[0].status, SessionStatus::Active);
    }
    let next = f.store.create_session().await.unwrap();
    assert_ne!(next.id, id);
    assert_eq!(f.reopen().read_session_raw_messages(&id).unwrap().len(), 1);
}

#[test]
fn session_recovery_list_uses_current() {
    let f = Fixture::new();
    let data = f.store.read_current().unwrap();
    fs::remove_file(f.store.history_dir().join(&data.id).join("index.json")).unwrap();
    let list = f.store.list_sessions().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, data.id);
    assert_eq!(list[0].status, SessionStatus::Active);
    f.reopen().init_session().unwrap();
    assert!(f
        .store
        .history_dir()
        .join(&data.id)
        .join("index.json")
        .is_file());
}

#[test]
fn session_recovery_rejects_wrong_index_identity() {
    let f = Fixture::new();
    let dir = f.store.history_dir().join("requested");
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("index.json"),
        json!({"id":"other", "status":"archived"}).to_string(),
    )
    .unwrap();
    assert!(f.store.rename_session("requested", "wrong").is_err());
    assert!(f.store.delete_session("requested").is_err());
    assert!(dir.exists());
}

#[cfg(windows)]
#[tokio::test]
async fn session_recovery_switch_failure() {
    let f = Fixture::new();
    let a = f.store.read_current().unwrap().id;
    f.store.rename_session(&a, "A-title").unwrap();
    f.store
        .update_current_session(&[message("A-tail")])
        .unwrap();
    let mut b = SessionData::new_active("main_2024-01-01-10_00_00".into());
    b.status = SessionStatus::Archived;
    b.messages.push(message("B-tail"));
    f.store.write_session_index(&b).unwrap();
    let index = f.store.history_dir().join(&b.id).join("index.json");
    let held = hold(&index);
    assert!(f.store.switch_session(&b.id).await.is_err());
    drop(held);
    assert_eq!(f.store.read_current().unwrap().id, a);
    let held = hold(&f.store.current_file());
    assert!(f.store.switch_session(&b.id).await.is_err());
    drop(held);
    let reopened = f.reopen();
    reopened.init_session().unwrap();
    assert_eq!(reopened.read_current().unwrap().id, a);
    assert_eq!(
        reopened
            .list_sessions()
            .unwrap()
            .iter()
            .filter(|m| m.status == SessionStatus::Active)
            .count(),
        1
    );
    assert_eq!(
        reopened.switch_session(&b.id).await.unwrap().messages.len(),
        1
    );
    assert_eq!(reopened.switch_session(&a).await.unwrap().title, "A-title");
    assert_eq!(reopened.read_current().unwrap().messages.len(), 1);
}

#[cfg(windows)]
#[test]
fn session_recovery_rename_consistency() {
    let f = Fixture::new();
    let id = f.store.read_current().unwrap().id;
    let held = hold(&f.store.current_file());
    assert!(f.store.rename_session(&id, "rejected").is_err());
    drop(held);
    assert_ne!(f.store.list_sessions().unwrap()[0].title, "rejected");
    let index = f.store.history_dir().join(&id).join("index.json");
    let held = hold(&index);
    f.store.rename_session(&id, "committed").unwrap();
    drop(held);
    f.reopen().init_session().unwrap();
    assert_eq!(f.store.list_sessions().unwrap()[0].title, "committed");
    assert_eq!(
        f.store.read_session_file(&index).unwrap().title,
        "committed"
    );
}

#[test]
fn session_recovery_invalid_raw() {
    let f = Fixture::new();
    let mut data = f.store.read_current().unwrap();
    let raw = f.store.history_dir().join(&data.id).join("raw");
    fs::create_dir(&raw).unwrap();
    for n in [1, 3] {
        fs::write(
            raw.join(format!("{n}.json")),
            serde_json::to_vec(&vec![message("old")]).unwrap(),
        )
        .unwrap();
    }
    data.compress_round = 3;
    f.store.write_current(&data).unwrap();
    assert!(f.store.load_session_history(&data.id, None).is_err());
    assert!(f.store.read_session_raw_messages(&data.id).is_err());
    fs::write(
        raw.join("2.json"),
        json!({"kind":"messages","session_id":"other","chunk":"2","messages":[message("wrong")]})
            .to_string(),
    )
    .unwrap();
    assert!(f.store.load_session_history(&data.id, Some(3)).is_err());
    assert!(f.store.read_session_raw_messages(&data.id).is_err());
    fs::write(
        raw.join("2.json"),
        serde_json::to_vec(&vec![message("old")]).unwrap(),
    )
    .unwrap();
    fs::write(raw.join("99.tmp"), b"ignored").unwrap();
    assert_eq!(
        f.store.load_session_history(&data.id, None).unwrap().chunk,
        Some(3)
    );
    assert_eq!(
        f.store.read_session_raw_messages(&data.id).unwrap().len(),
        3
    );
    data.compress_round = 0;
    data.messages.push(message("tail"));
    f.store.write_current(&data).unwrap();
    assert!(f
        .store
        .load_session_history(&data.id, None)
        .unwrap()
        .messages
        .is_empty());
    assert_eq!(
        f.store.read_session_raw_messages(&data.id).unwrap().len(),
        1
    );
}

#[test]
fn session_recovery_legacy_round_survives_write() {
    let f = Fixture::new();
    let id = f.store.read_current().unwrap().id;
    let raw = f.store.history_dir().join(&id).join("raw");
    fs::create_dir(&raw).unwrap();
    fs::write(
        raw.join("1.json"),
        serde_json::to_vec(&vec![message("legacy")]).unwrap(),
    )
    .unwrap();
    fs::write(
        f.store.current_file(),
        json!({"id":id,"status":"active","messages":[message("tail")]}).to_string(),
    )
    .unwrap();
    assert_eq!(f.store.read_session_raw_messages(&id).unwrap().len(), 2);
    f.store.update_current_session(&[message("new")]).unwrap();
    assert_eq!(f.reopen().read_session_raw_messages(&id).unwrap().len(), 3);
}

#[cfg(windows)]
#[test]
fn session_recovery_delete_index_retry() {
    use crate::vector::MemoryDoc;
    let f = Fixture::new();
    let cfg = f.store.config.get();
    let id = "main_2024-01-01-00_00_00";
    let mut data = SessionData::new_active(id.into());
    data.status = SessionStatus::Archived;
    data.compressed =
        serde_json::from_value(json!([{"chunk":"1","summary":["reviewmarker"]}])).unwrap();
    f.store.write_session_index(&data).unwrap();
    let doc_id = format!("{id}_chunk_1");
    let other = "other_chunk_1";
    let docs: HashMap<_, _> = [doc_id.clone(), other.into()]
        .into_iter()
        .map(|id| {
            (
                id.clone(),
                MemoryDoc {
                    id,
                    description: "reviewmarker".into(),
                    keywords: vec![],
                    timestamp: "2024-01-01-00_00_00".into(),
                    vector: vec![0.; 512],
                },
            )
        })
        .collect();
    let bin = cfg.vector_db_path().join("memory.bin");
    fs::write(&bin, bincode::serialize(&docs).unwrap()).unwrap();
    let store = f.reopen();
    let (_, before) = vector::build(&cfg, EmbedderHandle::new(cfg.clone())).unwrap();
    assert!(before
        .search("reviewmarker", crate::config::SearchMode::Keyword, 10, "")
        .unwrap()
        .iter()
        .any(|hit| hit.doc_id == doc_id));
    let chunks = store.history_dir().join(id).join("chunks");
    fs::create_dir(&chunks).unwrap();
    fs::write(chunks.join("1.json"), b"broken").unwrap();
    assert!(store.delete_session(id).is_err());
    assert!(store.history_dir().join(id).exists());
    fs::remove_file(chunks.join("1.json")).unwrap();
    let held = hold(&bin);
    assert!(store.delete_session(id).is_err());
    assert!(store.history_dir().join(id).exists());
    drop(held);
    store.delete_session(id).unwrap();
    let (_, memory) = vector::build(&cfg, EmbedderHandle::new(cfg.clone())).unwrap();
    assert!(memory.get(&doc_id).unwrap().is_none());
    assert!(memory.get(other).unwrap().is_some());
    let hits = memory
        .search("reviewmarker", crate::config::SearchMode::Keyword, 10, "")
        .unwrap();
    assert!(!hits.iter().any(|hit| hit.doc_id == doc_id));
    assert!(hits.iter().any(|hit| hit.doc_id == other));
}
