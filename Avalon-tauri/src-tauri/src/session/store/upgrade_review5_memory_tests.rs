use super::*;
use crate::maintenance::types::ItemState;
fn status(svc: &MaintenanceService, id: &str) -> ItemState {
    svc.plan(&[id.into()], None).unwrap().state
}
#[tokio::test]
async fn next_append_keeps_preserved_stage_and_unknown_fields() {
    let (_f, s, svc) = setup(); old(&s);
    let stage = json!([{"chunk":1,"summary":["firststage"]},{"chunk":2,"summary":["长".repeat(1200)+"tailmarker"],"tool_outcomes":["toolmarker"]}]);
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(s.current_file()).unwrap()).unwrap();
    value["super_compressed"] = stage.clone(); value["future"] = json!("keep"); write(&s.current_file(), value);
    svc.run(req(BACK), |_| {}).await.unwrap();
    s.update_current_session(&[message("next")]).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&fs::read(s.current_file()).unwrap()).unwrap();
    assert_eq!(value["super_compressed"], stage); assert_eq!(value["future"], "keep");
}
#[tokio::test]
async fn missing_round_is_preserved_by_both_maintenance_modes() {
    for step in [crate::maintenance::registry::resolve(&[BACK.into()]).unwrap(), &LEGACY_COMPACT] {
        let (f, s, svc) = setup();
        old(&s);
        let id = s.read_current().unwrap().id;
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(s.current_file()).unwrap()).unwrap();
        value.as_object_mut().unwrap().remove("compress_round");
        value["future"] = json!({"keep":"unknown"});
        write(&s.current_file(), value);
        assert_eq!(s.read_session_raw_messages(&id).unwrap().len(), 1);
        assert_eq!(
            svc.run_step(step, |_| {}).await.unwrap().status,
            RunStatus::Ok
        );
        let r = f.reopen();
        assert_eq!(r.read_current().unwrap().compress_round, 1);
        assert_eq!(r.read_session_raw_messages(&id).unwrap().len(), 1);
        let raw = r.history_dir().join(&id).join("raw/1.json");
        let before = fs::read(&raw).unwrap();
        assert!(!r.compress_session().await.unwrap());
        assert_eq!(fs::read(&raw).unwrap(), before);
        let value: serde_json::Value =
            serde_json::from_slice(&fs::read(r.current_file()).unwrap()).unwrap();
        assert_eq!(value["future"]["keep"], "unknown");
    }
}
#[tokio::test]
async fn explicit_zero_is_not_inferred_from_uncommitted_raw() {
    let (_f, s, svc) = setup();
    old(&s);
    let mut d = s.read_current().unwrap();
    d.compress_round = 0;
    s.write_current(&d).unwrap();
    let before = fs::read(s.current_file()).unwrap();
    let raw = s.history_dir().join(&d.id).join("raw/1.json");
    let original = fs::read(&raw).unwrap();
    // 提交边界为零，不能把仍有普通摘要的矛盾状态当作已完成转换。
    let blocked = svc.run(req(BACK), |_| {}).await.unwrap();
    assert_eq!(blocked.status, RunStatus::Failed);
    assert!(blocked.backup_path.is_none());
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
    d.compressed.clear();
    write(&s.current_file(), json!(d));
    let report = svc.run(req(BACK), |_| {}).await.unwrap();
    assert_eq!(report.status, RunStatus::Ok);
    assert_eq!(report.steps[0].changed, 1);
    assert_eq!(fs::read(&raw).unwrap(), original);
    assert_eq!(s.read_current().unwrap().compress_round, 0);
    assert!(s.read_session_raw_messages(&d.id).unwrap().is_empty());
}
#[tokio::test]
async fn missing_round_gap_blocks_rewrite_and_keeps_original() {
    let (_f, s, svc) = setup();
    old(&s);
    let id = s.read_current().unwrap().id;
    let dir = s.history_dir().join(&id).join("raw");
    fs::rename(dir.join("1.json"), dir.join("2.json")).unwrap();
    let mut value: serde_json::Value =
        serde_json::from_slice(&fs::read(s.current_file()).unwrap()).unwrap();
    value.as_object_mut().unwrap().remove("compress_round");
    write(&s.current_file(), value);
    let before = fs::read(s.current_file()).unwrap();
    let result = svc.run(req(BACK), |_| {}).await.unwrap();
    assert_ne!(result.status, RunStatus::Ok);
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
}
#[tokio::test]
async fn backfill_preserves_full_legacy_stage_shape_and_unknown_fields() {
    for stage in [
        json!({"chunk":1,"summary":["firststage"],"tool_outcomes":["toolmarker"],"future":"keep"}),
        json!([{"chunk":1,"summary":["firststage"]},{"chunk":2,"summary":["长".repeat(1200)+"tailmarker"],"tool_outcomes":["toolmarker"]}]),
    ] {
        let (_f, s, svc) = setup();
        old(&s);
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(s.current_file()).unwrap()).unwrap();
        value["super_compressed"] = stage.clone();
        value["future"] = json!({"source":"keep"});
        write(&s.current_file(), value);
        let before = fs::read(s.current_file()).unwrap();
        let plan = svc.plan(&[BACK.into()], None).unwrap();
        assert_eq!(plan.state, ItemState::Blocked);
        assert!(!plan.can_run && !plan.will_backup);
        let report = svc.run(req(BACK), |_| {}).await.unwrap();
        assert_eq!(report.status, RunStatus::Failed);
        assert!(!report.steps[0].errors.is_empty());
        assert!(report.backup_path.is_none());
        assert_eq!(fs::read(s.current_file()).unwrap(), before);
        let after: serde_json::Value =
            serde_json::from_slice(&fs::read(s.current_file()).unwrap()).unwrap();
        assert_eq!(after["super_compressed"], stage);
        assert_eq!(after["future"]["source"], "keep");
        assert_eq!(
            svc.run(req(BACK), |_| {}).await.unwrap().steps[0].changed,
            0
        );
    }
}
#[tokio::test]
async fn hidden_pending_snapshot_is_reported_and_not_rewritten() {
    let (_f, s, svc) = setup();
    let mut a = SessionData::new_active(A.into());
    a.compressed = vec![chunk(1, "old")];
    a.compressed[0].schema_version = 1;
    s.write_session_index(&a).unwrap();
    let path = s.history_dir().join(A).join("index.json");
    let before = fs::read(&path).unwrap();
    assert_eq!(
        s.list_sessions()
            .unwrap()
            .iter()
            .find(|x| x.id == A)
            .unwrap()
            .status,
        SessionStatus::Inactive
    );
    assert_ne!(status(&svc, BACK), ItemState::Ok);
    let plan = svc.plan(&req(BACK).action_ids, None).unwrap();
    assert_eq!(plan.items, 0);
    assert!(!plan.notes.is_empty());
    let report = svc.run(req(BACK), |_| {}).await.unwrap();
    assert_eq!(report.steps[0].changed, 0);
    assert!(!report.steps[0].errors.is_empty() || report.steps[0].skipped > 0);
    assert_eq!(fs::read(path).unwrap(), before);
}
#[tokio::test]
async fn v2_metadata_plan_matches_actual_changes_without_vector_text() {
    let (_f, s, svc) = setup();
    let mut d = s.read_current().unwrap();
    d.compress_round = 1;
    d.compressed = vec![chunk(1, "")];
    s.write_raw_chunk(&d.id, 1, &[message("raw")]).unwrap();
    s.write_current(&d).unwrap();
    let before = fs::read(s.current_file()).unwrap();
    let plan = svc.plan(&req(BACK).action_ids, None).unwrap();
    assert_eq!(plan.state, ItemState::Blocked);
    let report = svc.run(req(BACK), |_| {}).await.unwrap();
    assert_eq!(report.status, RunStatus::Failed);
    assert!(report.backup_path.is_none());
    assert_eq!(plan.items, report.steps[0].changed);
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
    let mut d = s.read_current().unwrap();
    d.compressed[0].summary = vec!["metadata".into()];
    d.compressed[0].title.clear();
    d.compressed[0].keywords.clear();
    s.write_current(&d).unwrap();
    let plan = svc.plan(&req(BACK).action_ids, None).unwrap();
    assert_eq!(plan.items, 1);
    assert_eq!(
        svc.run(req(BACK), |_| {}).await.unwrap().steps[0].changed,
        1
    );
}
#[tokio::test]
async fn wrong_directory_is_visible_and_never_rewritten() {
    let (_f, s, svc) = setup();
    let mut a = SessionData::new_active(A.into()); a.status = SessionStatus::Archived;
    a.compressed = vec![chunk(1, "old")]; a.compressed[0].schema_version = 1;
    let path = s.history_dir().join("misplaced/index.json"); write(&path, json!(a));
    let before = fs::read(&path).unwrap(); assert_ne!(status(&svc, BACK), ItemState::Ok);
    let result = svc.run(req(BACK), |_| {}).await.unwrap(); assert!(!result.steps[0].errors.is_empty());
    assert_eq!(fs::read(path).unwrap(), before);
}
#[tokio::test]
async fn conflicting_duplicate_chunk_sources_are_not_rewritten() {
    let (_f, s, svc) = setup(); old(&s); let id = s.read_current().unwrap().id;
    let path = s.history_dir().join(&id).join("chunks/1.json"); write(&path, json!(chunk(1, "different")));
    let before = fs::read(s.current_file()).unwrap(); let other = fs::read(&path).unwrap();
    assert_ne!(status(&svc, BACK), ItemState::Ok);
    let result = svc.run(req(BACK), |_| {}).await.unwrap(); assert!(!result.steps[0].errors.is_empty());
    assert_eq!(fs::read(s.current_file()).unwrap(), before); assert_eq!(fs::read(path).unwrap(), other);
}
#[tokio::test]
async fn scan_limit_is_visible_and_does_not_expand_rewrite_scope() {
    let (_f, s, svc) = setup();
    let a = archive(&s, A, "old"); let directory = s.history_dir().join(A).join("chunks");
    fs::create_dir_all(&directory).unwrap();
    for n in 2..=crate::maintenance::scan::DEFAULT_CHUNK_SCAN_CAP + 2 {
        let mut c = chunk(n, "old"); c.schema_version = 1; write(&directory.join(format!("{n}.json")), json!(c));
    }
    assert_ne!(status(&svc, BACK), ItemState::Ok);
    let before = fs::read(s.history_dir().join(A).join("index.json")).unwrap();
    let result = svc.run(req(BACK), |_| {}).await.unwrap();
    assert!(!result.steps[0].errors.is_empty() || result.steps[0].skipped > 0);
    assert_eq!(result.steps[0].changed, 0);
    assert_eq!(fs::read(s.history_dir().join(A).join("index.json")).unwrap(), before);
    assert_eq!(a.id, A);
}
#[tokio::test]
async fn cancel_resume_control() {
    let (_f, s, svc) = setup();
    old(&s);
    let mut a = archive(&s, A, "second");
    a.compressed[0].schema_version = 1;
    s.write_session_index(&a).unwrap();
    let control = svc.clone();
    let result = svc
        .run(req(BACK), move |p| {
            if p.phase == crate::maintenance::types::ProgressPhase::Apply && p.processed == 1 {
                assert!(control.cancel_current());
            }
        })
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Cancelled);
    assert_eq!(result.steps[0].changed, 1);
    assert_eq!(
        svc.backups()
            .iter()
            .find(|b| b.run_id == result.run_id)
            .unwrap()
            .files,
        2
    );
    assert_eq!(
        svc.run(req(BACK), |_| {}).await.unwrap().steps[0].changed,
        1
    );
    assert_eq!(
        svc.run(req(BACK), |_| {}).await.unwrap().steps[0].changed,
        0
    );
}
