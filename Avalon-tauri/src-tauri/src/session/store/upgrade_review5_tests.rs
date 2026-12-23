use super::memory_review4_index::archive;
use super::*;
use std::path::Path;

mod backup {
    include!("upgrade_review5_backup_tests.rs");
}
mod merge {
    include!("upgrade_review5_merge_tests.rs");
}
mod deletion {
    include!("upgrade_review5_delete_tests.rs");
}

const A: &str = "main_2024-01-01-01_02_03";
fn write(path: &Path, value: serde_json::Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}
fn legacy(s: &FileSessionStore) -> PathBuf {
    s.session_path().join("current/qq.json")
}
fn tool() -> Message {
    crate::engine::history::tool_entry(
        "orphan",
        "read_file",
        json!({}),
        true,
        "leftover",
        None,
        &MessageOrigin::desktop_owner(),
    )
}
fn automatic(s: &FileSessionStore) -> Vec<crate::maintenance::runner::AutoStepOutcome> {
    crate::maintenance::run_auto_steps(
        &s.config,
        s,
        s.vector.as_ref(),
        &crate::file::FileStore::new(s.config.get().paths.file_root),
    )
}
fn failed(outcome: &crate::maintenance::runner::AutoStepOutcome) -> bool {
    outcome
        .result
        .as_ref()
        .map_or(true, |r| !r.errors.is_empty())
}

#[cfg(windows)]
#[tokio::test]
async fn retry_stale_current_preserves_new_archive() {
    let f = Fixture::new();
    let s = &f.store;
    let mut a = SessionData::new_active(A.into());
    a.messages.push(message("oldmarker"));
    let path = legacy(s);
    write(&path, json!(a));
    let lock = hold(&path);
    assert!(failed(&automatic(s)[1]));
    drop(lock);
    s.init_session().unwrap();
    s.switch_session(A).await.unwrap();
    s.update_current_session(&[message("newmarker")]).unwrap();
    s.create_session().await.unwrap();
    let index = s.history_dir().join(A).join("index.json");
    let before = fs::read(&index).unwrap();
    for _ in 0..2 {
        let reopened = f.reopen();
        assert!(failed(&automatic(&reopened)[1]), "冲突必须报告");
        reopened.init_session().unwrap();
        assert_eq!(fs::read(&index).unwrap(), before);
        assert!(path.is_file());
        assert!(
            serde_json::to_string(&reopened.read_session_raw_messages(A).unwrap())
                .unwrap()
                .contains("newmarker")
        );
    }
}
#[test]
fn same_app_retry_control() {
    let f = Fixture::new();
    let s = &f.store;
    s.update_current_session(&[message("exact")]).unwrap();
    let d = s.read_current().unwrap();
    write(&s.session_path().join("current/app.json"), json!(d));
    assert!(!failed(&automatic(s)[1]));
    let r = f.reopen();
    r.init_session().unwrap();
    assert_eq!(r.read_session_raw_messages(&d.id).unwrap().len(), 1);
    assert!(r.delete_session(&d.id).is_err());
    assert_eq!(
        r.read_session_file(&r.history_dir().join(&d.id).join("index.json"))
            .unwrap()
            .status,
        SessionStatus::Active
    );
}
#[test]
fn wrong_directory_cleanup_keeps_both_originals() {
    let f = Fixture::new();
    let s = &f.store;
    let mut a = archive(s, A, "original");
    a.messages.push(message("onlycopy"));
    s.write_session_index(&a).unwrap();
    let index = s.history_dir().join(A).join("index.json");
    let path = s.history_dir().join("other/index.json");
    a.messages = vec![message("misfiled"), tool()];
    write(&path, json!(a));
    let before = fs::read(&index).unwrap();
    let misplaced = fs::read(&path).unwrap();
    let outcomes = automatic(s);
    assert!(failed(&outcomes[0]));
    assert!(failed(&outcomes[1]));
    assert_eq!(fs::read(&index).unwrap(), before);
    assert_eq!(fs::read(path).unwrap(), misplaced);
    assert!(!s.session_path().join(TOOLCHAIN_CLEANUP_MARKER).exists());
}
#[test]
fn bad_raw_is_visible_and_retryable() {
    let f = Fixture::new();
    let s = &f.store;
    archive(s, A, "x");
    let path = s.history_dir().join(A).join("raw/1.json");
    fs::write(&path, "{").unwrap();
    assert!(failed(&automatic(s)[0]));
    assert_eq!(fs::read(&path).unwrap(), b"{");
    assert!(!s.session_path().join(TOOLCHAIN_CLEANUP_MARKER).exists());
    write(&path, json!([tool()]));
    let r = f.reopen();
    assert_eq!(r.cleanup_legacy_tool_chains().unwrap(), 1);
    assert!(!fs::read_to_string(&path).unwrap().contains("leftover"));
    assert_eq!(f.reopen().cleanup_legacy_tool_chains().unwrap(), 0);
}
#[test]
fn empty_input_is_removed_once_after_commit() {
    let f = Fixture::new();
    let s = &f.store;
    write(&legacy(s), json!(SessionData::new_active(A.into())));
    assert!(s.migrate_to_main_session().unwrap().is_clean());
    assert!(!legacy(s).exists());
    assert!(s.session_path().join(UNIFIED_SESSION_MARKER).is_file());
    assert!(f.reopen().migrate_to_main_session().unwrap().is_clean());
}
#[test]
fn old_cleanup_marker_requires_protected_recheck() {
    let f = Fixture::new();
    let s = &f.store;
    archive(s, A, "x");
    fs::write(
        s.session_path().join(".toolchain_cleanup_v1"),
        "removed=0\n",
    )
    .unwrap();
    let p = s.history_dir().join(A).join("raw/1.json");
    write(&p, json!([tool()]));
    assert_eq!(s.cleanup_legacy_tool_chains().unwrap(), 1);
    assert!(!fs::read_to_string(p).unwrap().contains("leftover"));
}
#[test]
fn same_id_different_legacy_inputs_are_preserved() {
    let f = Fixture::new();
    let s = &f.store;
    let mut a = SessionData::new_active(A.into());
    a.messages.push(message("one"));
    write(&legacy(s), json!(a));
    a.messages = vec![message("two")];
    let second = s.session_path().join("current/feishu.json");
    write(&second, json!(a));
    let first_bytes = fs::read(legacy(s)).unwrap();
    let second_bytes = fs::read(&second).unwrap();
    assert!(!s.migrate_to_main_session().unwrap().is_clean());
    assert_eq!(fs::read(legacy(s)).unwrap(), first_bytes);
    assert_eq!(fs::read(second).unwrap(), second_bytes);
    assert!(!s.history_dir().join(A).join("index.json").exists());
}
#[test]
fn same_main_id_different_content_is_not_archived_over_current() {
    let f = Fixture::new();
    let s = &f.store;
    s.update_current_session(&[message("current")]).unwrap();
    let mut old = s.read_current().unwrap();
    old.messages = vec![message("different")];
    write(&legacy(s), json!(old));
    let main = fs::read(s.current_file()).unwrap();
    let source = fs::read(legacy(s)).unwrap();
    assert!(!s.migrate_to_main_session().unwrap().is_clean());
    assert_eq!(fs::read(s.current_file()).unwrap(), main);
    assert_eq!(fs::read(legacy(s)).unwrap(), source);
}
#[cfg(windows)]
#[test]
fn deletion_failure_without_new_writes_can_retry() {
    let f = Fixture::new();
    let s = &f.store;
    let mut a = SessionData::new_active(A.into());
    a.messages.push(message("oldmarker"));
    write(&legacy(s), json!(a));
    let lock = hold(&legacy(s));
    assert!(!s.migrate_to_main_session().unwrap().is_clean());
    drop(lock);
    assert!(f.reopen().migrate_to_main_session().unwrap().is_clean());
    assert!(!legacy(s).exists());
    assert_eq!(s.read_session_raw_messages(A).unwrap().len(), 1);
}
#[test]
fn raw_envelope_wrong_owner_is_not_cleaned() {
    let f = Fixture::new();
    let s = &f.store;
    archive(s, A, "x");
    let path = s.history_dir().join(A).join("raw/1.json");
    write(
        &path,
        json!({"kind":"messages","session_id":"other","chunk":"1","messages":[tool()]}),
    );
    let before = fs::read(&path).unwrap();
    assert!(s.cleanup_legacy_tool_chains().is_err());
    assert_eq!(fs::read(path).unwrap(), before);
}
#[cfg(windows)]
#[test]
fn empty_source_survives_main_publish_failure() {
    let f = Fixture::new();
    let s = &f.store;
    write(&legacy(s), json!(SessionData::new_active(A.into())));
    let before = fs::read(legacy(s)).unwrap();
    let lock = hold(&s.current_file());
    assert!(s.migrate_to_main_session().is_err());
    assert_eq!(fs::read(legacy(s)).unwrap(), before);
    drop(lock);
    assert!(s.migrate_to_main_session().unwrap().is_clean());
}
#[cfg(windows)]
#[test]
fn app_publish_index_failure_keeps_source_and_retries() {
    let f = Fixture::new();
    let s = &f.store;
    fs::remove_file(s.current_file()).unwrap();
    let mut a = SessionData::new_active(A.into());
    a.messages.push(message("app-original"));
    let app = s.session_path().join("current/app.json");
    write(&app, json!(a));
    let index = s.history_dir().join(A).join("index.json");
    write(&index, json!(SessionData::new_active(A.into())));
    let lock = hold(&index);
    assert!(s.migrate_to_main_session().is_err());
    assert!(app.is_file());
    assert_eq!(s.read_current().unwrap().id, A);
    drop(lock);
    assert!(f.reopen().migrate_to_main_session().unwrap().is_clean());
    assert!(!app.exists());
    assert_eq!(s.read_session_raw_messages(A).unwrap().len(), 1);
}
#[test]
fn legitimate_empty_placeholder_can_upgrade() {
    let f = Fixture::new();
    let s = &f.store;
    let mut a = SessionData::new_active(A.into());
    s.write_session_index(&a).unwrap();
    a.messages.push(message("old-original"));
    write(&legacy(s), json!(a));
    assert!(s.migrate_to_main_session().unwrap().is_clean());
    assert_eq!(s.read_session_raw_messages(A).unwrap().len(), 1);
}
#[test]
fn cleanup_keeps_exact_original_and_unknown_fields() {
    let f = Fixture::new();
    let s = &f.store;
    archive(s, A, "x");
    let path = s.history_dir().join(A).join("raw/1.json");
    write(
        &path,
        json!({"kind":"messages","session_id":A,"chunk":"1","future":"keep","messages":[tool()]}),
    );
    let before = fs::read(&path).unwrap();
    assert_eq!(s.cleanup_legacy_tool_chains().unwrap(), 1);
    let v: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(v["future"], "keep");
    let saved = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| {
            e.file_name().to_string_lossy().contains("cleanup-")
                && fs::read(e.path().join("1.json")).is_ok_and(|bytes| bytes == before)
        });
    assert!(saved, "清洗前必须保存逐字原件");
}
#[test]
fn empty_input_with_recovery_material_is_kept() {
    let f = Fixture::new();
    let s = &f.store;
    write(&legacy(s), json!(SessionData::new_active(A.into())));
    let dir = s.session_path().join("artifacts").join(A);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("only.txt"), "original").unwrap();
    assert!(!s.migrate_to_main_session().unwrap().is_clean());
    assert!(legacy(s).is_file());
    assert_eq!(fs::read(dir.join("only.txt")).unwrap(), b"original");
}
