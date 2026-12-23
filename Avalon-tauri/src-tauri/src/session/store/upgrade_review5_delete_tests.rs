use super::super::memory_review4_index::{open, Emb};
use super::*;

#[test]
fn deletion_intent_publication_failure_preserves_sources_and_index() {
    let f = Fixture::new();
    let (s, _) = open(&f, Emb(None));
    archive(&s, A, "keep-index");
    s.rebuild_index(&|_| {}).unwrap();
    let history = s.history_dir().join(A).join("index.json");
    let before = fs::read(&history).unwrap();
    let ids = s.vector.document_ids();
    fs::write(s.session_path().join(".delete-intents"), "blocked").unwrap();
    assert!(s.delete_session(A).is_err());
    assert_eq!(fs::read(history).unwrap(), before);
    assert_eq!(s.vector.document_ids(), ids);
}

#[cfg(windows)]
#[test]
fn deletion_intent_cleanup_failure_is_retryable_and_reserves_identity() {
    let f = Fixture::new();
    let s = &f.store;
    archive(s, A, "old");
    s.write_tool_artifact(A, "ref", "body").unwrap();
    let artifact = s.session_path().join("artifacts").join(A).join("ref.txt");
    let lock = hold(&artifact);
    assert!(s.delete_session(A).is_err());
    drop(lock);
    let intent = s
        .session_path()
        .join(".delete-intents")
        .join(format!("{A}.json"));
    assert!(intent.is_file(), "合法删除失败后必须有持久清理依据");
    let lock = hold(&intent);
    assert!(f.reopen().delete_session(A).is_err());
    assert!(!artifact.exists());
    assert!(intent.is_file());
    assert_ne!(s.allocate_session("2024-01-01-01_02_03").unwrap().id, A);
    drop(lock);
    f.reopen().delete_session(A).unwrap();
    assert!(!intent.exists());
    assert!(s.delete_session(A).is_err());
}

#[cfg(windows)]
#[test]
fn damaged_deletion_intent_cannot_authorize_remaining_cleanup() {
    let f = Fixture::new();
    let s = &f.store;
    archive(s, A, "old");
    s.write_tool_artifact(A, "ref", "body").unwrap();
    let artifact = s.session_path().join("artifacts").join(A).join("ref.txt");
    let lock = hold(&artifact);
    assert!(s.delete_session(A).is_err());
    drop(lock);
    let intent = s
        .session_path()
        .join(".delete-intents")
        .join(format!("{A}.json"));
    assert!(intent.is_file());
    fs::write(&intent, "{").unwrap();
    assert!(f.reopen().delete_session(A).is_err());
    assert_eq!(fs::read(artifact).unwrap(), b"body");
    assert_eq!(fs::read(intent).unwrap(), b"{");
}

#[cfg(windows)]
#[test]
fn deletion_retry_after_artifact_failure_survives_reopen() {
    let f = Fixture::new();
    let (s, _) = open(&f, Emb(None));
    archive(&s, A, "fourmarker");
    s.rebuild_index(&|_| {}).unwrap();
    s.write_tool_artifact(A, "ref", "body").unwrap();
    let p = s.session_path().join("artifacts").join(A).join("ref.txt");
    let lock = hold(&p);
    assert!(s.delete_session(A).is_err());
    drop(lock);
    assert!(!s.history_dir().join(A).exists());
    assert_eq!(fs::read(&p).unwrap(), b"body");
    let (r, _) = open(&f, Emb(None));
    r.delete_session(A).unwrap();
    assert!(!p.exists());
    assert!(!r.list_sessions().unwrap().iter().any(|v| v.id == A));
    assert!(!r.vector.document_ids().iter().any(|id| id.starts_with(A)));
    // 已完成后不保留任意删除权限。
    assert!(r.delete_session(A).is_err());
}
#[test]
fn artifacts_without_trusted_archive_or_intent_cannot_be_deleted() {
    let f = Fixture::new();
    let s = &f.store;
    s.write_tool_artifact(A, "ref", "onlyoriginal").unwrap();
    assert!(s.delete_session(A).is_err());
    assert_eq!(
        fs::read(s.session_path().join("artifacts").join(A).join("ref.txt")).unwrap(),
        b"onlyoriginal"
    );
}
#[cfg(windows)]
#[test]
fn deletion_retry_cannot_remove_new_history_with_same_id() {
    let f = Fixture::new();
    let s = &f.store;
    archive(s, A, "old");
    s.write_tool_artifact(A, "ref", "body").unwrap();
    let p = s.session_path().join("artifacts").join(A).join("ref.txt");
    let lock = hold(&p);
    assert!(s.delete_session(A).is_err());
    drop(lock);
    let mut fresh = SessionData::new_active(A.into());
    fresh.status = SessionStatus::Archived;
    fresh.messages = vec![message("new-original")];
    s.write_session_index(&fresh).unwrap();
    let path = s.history_dir().join(A).join("index.json");
    let before = fs::read(&path).unwrap();
    assert!(f.reopen().delete_session(A).is_err());
    assert_eq!(fs::read(path).unwrap(), before);
    assert_eq!(fs::read(p).unwrap(), b"body");
}
#[cfg(windows)]
#[test]
fn deletion_retry_cannot_remove_new_artifact_content() {
    let f = Fixture::new();
    let s = &f.store;
    archive(s, A, "old");
    s.write_tool_artifact(A, "ref", "body").unwrap();
    let p = s.session_path().join("artifacts").join(A).join("ref.txt");
    let lock = hold(&p);
    assert!(s.delete_session(A).is_err());
    drop(lock);
    fs::write(&p, "new-original").unwrap();
    assert!(f.reopen().delete_session(A).is_err());
    assert_eq!(fs::read(p).unwrap(), b"new-original");
}
#[cfg(windows)]
#[test]
fn deletion_retry_rejects_same_length_rewrite_even_with_original_timestamp() {
    let f = Fixture::new();
    let s = &f.store;
    archive(s, A, "old");
    s.write_tool_artifact(A, "ref", "body").unwrap();
    let path = s.session_path().join("artifacts").join(A).join("ref.txt");
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    let lock = hold(&path);
    assert!(s.delete_session(A).is_err());
    drop(lock);
    fs::write(&path, "BODY").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(modified))
        .unwrap();
    assert!(f.reopen().delete_session(A).is_err());
    assert_eq!(fs::read(path).unwrap(), b"BODY");
}

#[cfg(windows)]
#[test]
fn deletion_retry_rejects_new_file_outside_original_remaining_set() {
    let f = Fixture::new();
    let s = &f.store;
    archive(s, A, "old");
    s.write_tool_artifact(A, "ref", "body").unwrap();
    let path = s.session_path().join("artifacts").join(A).join("ref.txt");
    let lock = hold(&path);
    assert!(s.delete_session(A).is_err());
    drop(lock);
    let new_file = path.with_file_name("new.txt");
    fs::write(&new_file, "new material").unwrap();
    assert!(f.reopen().delete_session(A).is_err());
    assert_eq!(fs::read(path).unwrap(), b"body");
    assert_eq!(fs::read(new_file).unwrap(), b"new material");
}

#[cfg(windows)]
#[test]
fn deletion_retry_handles_partial_history_removal() {
    let f = Fixture::new();
    let s = &f.store;
    archive(s, A, "old");
    let raw = s.history_dir().join(A).join("raw/1.json");
    let lock = hold(&raw);
    assert!(s.delete_session(A).is_err());
    drop(lock);
    f.reopen().delete_session(A).unwrap();
    assert!(!s.history_dir().join(A).exists());
}
