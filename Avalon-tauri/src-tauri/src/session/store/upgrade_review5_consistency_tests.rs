use super::*;
use crate::maintenance::types::ItemState;
const VECTOR: &str = "vector.rebuild";
const INDEX_STATE: &str = "maintenance/index-source-state.json";
fn status(svc: &MaintenanceService, id: &str) -> ItemState {
    svc.overview()
        .unwrap()
        .domains
        .into_iter()
        .flat_map(|d| d.items)
        .find(|i| i.id == id)
        .unwrap()
        .state
}
fn rejected(result: Result<crate::maintenance::types::RestoreReport>) -> bool {
    result.map_or(true, |r| !r.errors.is_empty())
}
#[tokio::test]
async fn restore_later_round_is_rejected_without_touching_raw() {
    let (f, s, svc) = setup();
    old(&s);
    let id = svc.run(req(BACK), |_| {}).await.unwrap().run_id;
    let mut d = s.read_current().unwrap();
    d.compress_round = 2;
    d.compressed.push(chunk(2, "second"));
    s.write_raw_chunk(&d.id, 2, &[message("secondraw")])
        .unwrap();
    s.write_current(&d).unwrap();
    let before = fs::read(s.current_file()).unwrap();
    assert!(rejected(svc.restore(&id).await));
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
    assert!(!s.compress_session().await.unwrap());
    let r = f.reopen();
    assert_eq!(r.read_current().unwrap().compress_round, 2);
    assert_eq!(r.read_session_raw_messages(&d.id).unwrap().len(), 2);
}
#[tokio::test]
async fn restore_other_current_preserves_current_identity_and_messages() {
    let (f, s, svc) = setup();
    old(&s);
    let id = svc.run(req(BACK), |_| {}).await.unwrap().run_id;
    let b = s.create_session().await.unwrap();
    s.update_current_session(&[message("onlyB")]).unwrap();
    let before = fs::read(s.current_file()).unwrap();
    assert!(rejected(svc.restore(&id).await));
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
    let r = f.reopen();
    r.init_session().unwrap();
    assert_eq!(r.read_current().unwrap().id, b.id);
    assert_eq!(r.read_session_raw_messages(&b.id).unwrap().len(), 1);
}
#[tokio::test]
async fn after_delete_restore_cannot_publish_incomplete_archive() {
    let (f, s, svc) = setup();
    let mut a = archive(&s, A, "fourmarker");
    a.compressed[0].schema_version = 1;
    s.write_session_index(&a).unwrap();
    let id = svc.run(req(BACK), |_| {}).await.unwrap().run_id;
    s.delete_session(A).unwrap();
    assert!(rejected(svc.restore(&id).await));
    let (r, _) = open(&f, Emb(None));
    assert!(!r.list_sessions().unwrap().iter().any(|v| v.id == A));
    r.rebuild_index(&|_| {}).unwrap();
    assert!(!r.vector.document_ids().iter().any(|v| v.starts_with(A)));
}
#[tokio::test]
async fn repeat_zero_change_does_not_clear_stale_index() {
    let (f, s, svc) = setup();
    old(&s);
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    let ids = s.vector.document_ids();
    assert!(s.vector.get(&ids[0]).unwrap().unwrap().keywords.is_empty());
    assert_eq!(
        svc.run(req(BACK), |_| {}).await.unwrap().steps[0].changed,
        1
    );
    assert_eq!(status(&svc, VECTOR), ItemState::Pending);
    assert_eq!(
        svc.run(req(BACK), |_| {}).await.unwrap().steps[0].changed,
        0
    );
    assert_eq!(status(&svc, VECTOR), ItemState::Pending);
    assert_eq!(status(&service(&f, &s), VECTOR), ItemState::Pending);
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    assert_eq!(status(&svc, VECTOR), ItemState::Ok);
    assert!(!s.vector.get(&ids[0]).unwrap().unwrap().keywords.is_empty());
}
#[tokio::test]
async fn restore_marks_existing_index_stale_until_rebuild() {
    let (f, s, svc) = setup();
    old(&s);
    let id = svc.run(req(BACK), |_| {}).await.unwrap().run_id;
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    assert!(svc.restore(&id).await.unwrap().errors.is_empty());
    assert!(s.read_current().unwrap().compressed[0].keywords.is_empty());
    assert_eq!(status(&svc, VECTOR), ItemState::Pending);
    assert_eq!(status(&service(&f, &s), VECTOR), ItemState::Pending);
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    assert_eq!(status(&svc, VECTOR), ItemState::Ok);
}
#[tokio::test]
async fn same_id_same_round_metadata_restore_remains_available() {
    let (_f, s, svc) = setup();
    old(&s);
    let report = svc.run(req(BACK), |_| {}).await.unwrap();
    let mut d = s.read_current().unwrap();
    let original_title = d.title.clone();
    d.title = "new title".into();
    s.write_current(&d).unwrap();
    let result = svc.restore(&report.run_id).await.unwrap();
    assert!(result.errors.is_empty());
    assert!(result.safety_backup.is_some());
    assert_eq!(s.read_current().unwrap().title, original_title);
    assert_eq!(s.read_session_raw_messages(&d.id).unwrap().len(), 1);
}
#[tokio::test]
async fn cancelled_partial_backfill_keeps_stale_state_after_restart() {
    let (f, s, svc) = setup();
    old(&s);
    let mut a = archive(&s, A, "second");
    a.compressed[0].schema_version = 1;
    s.write_session_index(&a).unwrap();
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    let control = svc.clone();
    let result = svc
        .run(req(BACK), move |p| {
            if p.phase == crate::maintenance::types::ProgressPhase::Apply && p.processed == 1 {
                control.cancel_current();
            }
        })
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Cancelled);
    assert_eq!(result.steps[0].changed, 1);
    assert_eq!(status(&service(&f, &s), VECTOR), ItemState::Pending);
}
#[tokio::test]
async fn failed_rebuild_does_not_clear_previous_staleness() {
    let (_f, s, svc) = setup();
    old(&s);
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    svc.run(req(BACK), |_| {}).await.unwrap();
    let mut data = s.read_current().unwrap();
    let original = data.compressed[0].summary.clone();
    data.compressed[0].summary = vec!["FAILENCODE".into()];
    s.write_current(&data).unwrap();
    let report = svc.run(req(VECTOR), |_| {}).await.unwrap();
    assert_ne!(report.status, RunStatus::Ok);
    assert_eq!(status(&svc, VECTOR), ItemState::Pending);
    data.compressed[0].summary = original;
    s.write_current(&data).unwrap();
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    assert_eq!(status(&svc, VECTOR), ItemState::Ok);
}
#[tokio::test]
async fn restore_rejects_missing_committed_dependency_before_writing() {
    let (_f, s, svc) = setup();
    old(&s);
    let report = svc.run(req(BACK), |_| {}).await.unwrap();
    let id = s.read_current().unwrap().id;
    fs::remove_file(s.history_dir().join(&id).join("raw/1.json")).unwrap();
    let before = fs::read(s.current_file()).unwrap();
    assert!(rejected(svc.restore(&report.run_id).await));
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
}
#[tokio::test]
async fn memory_bundle_clears_staleness_only_after_complete_rebuild() {
    let (_f, s, svc) = setup();
    old(&s);
    let result = svc
        .run(
            RunMaintenanceRequest {
                action_ids: vec![BACK.into(), VECTOR.into()],
                backup: Some(true),
            },
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Ok);
    assert_eq!(status(&svc, VECTOR), ItemState::Ok);
    assert_eq!(
        svc.run(req(BACK), |_| {}).await.unwrap().steps[0].changed,
        0
    );
    assert_eq!(status(&svc, VECTOR), ItemState::Ok);
}

#[tokio::test]
async fn dirty_state_write_failure_stops_backfill_and_restore_before_business_writes() {
    let (_f, s, svc) = setup();
    old(&s);
    let marker = s.config.get().data_root().join(INDEX_STATE);
    fs::create_dir_all(marker.parent().unwrap()).unwrap();
    fs::create_dir(&marker).unwrap();
    let before = fs::read(s.current_file()).unwrap();
    let failed = svc.run(req(BACK), |_| {}).await.unwrap();
    assert_ne!(failed.status, RunStatus::Ok);
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
    fs::remove_dir(&marker).unwrap();
    let good = svc.run(req(BACK), |_| {}).await.unwrap();
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    fs::remove_file(&marker).unwrap();
    fs::create_dir(&marker).unwrap();
    let before = fs::read(s.current_file()).unwrap();
    assert!(svc.restore(&good.run_id).await.is_err());
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
    assert_eq!(status(&svc, VECTOR), ItemState::Unknown);
    fs::remove_dir(marker).unwrap();
    assert!(svc.restore(&good.run_id).await.unwrap().errors.is_empty());
    assert_eq!(status(&svc, VECTOR), ItemState::Pending);
}

#[tokio::test]
async fn direct_engine_rebuild_clears_dirty_state_and_old_journal_fallback() {
    let (f, s, svc) = setup();
    old(&s);
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    svc.run(req(BACK), |_| {}).await.unwrap();
    assert_eq!(status(&svc, VECTOR), ItemState::Pending);
    make_engine(&f, s.clone())
        .rebuild_memory_index(|_| {})
        .await
        .unwrap();
    assert_eq!(status(&service(&f, &s), VECTOR), ItemState::Ok);
    let cfg = s.config.get();
    let root = crate::maintenance::journal::root(&cfg);
    let mut state = crate::maintenance::journal::load_state(&root);
    state.record(BACK, 1, RunStatus::Ok, 1, 0);
    crate::maintenance::journal::save_state(&root, &state).unwrap();
    assert_eq!(status(&service(&f, &s), VECTOR), ItemState::Ok);
}

#[tokio::test]
async fn cancelled_rebuild_keeps_dirty_state_and_old_index_until_retry() {
    let (f, s, svc) = setup();
    old(&s);
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    svc.run(req(BACK), |_| {}).await.unwrap();
    let control = svc.clone();
    let result = svc
        .run(req(VECTOR), move |p| {
            if p.phase == crate::maintenance::types::ProgressPhase::Prepare {
                control.cancel_current();
            }
        })
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Cancelled);
    let id = &s.vector.document_ids()[0];
    assert!(s.vector.get(id).unwrap().unwrap().keywords.is_empty());
    assert_eq!(status(&service(&f, &s), VECTOR), ItemState::Pending);
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    assert_eq!(status(&svc, VECTOR), ItemState::Ok);
}

#[tokio::test]
async fn compact_partial_write_keeps_dirty_state_after_zero_change_retry() {
    let (f, s, svc) = setup();
    old(&s);
    let mut a = archive(&s, A, "second");
    a.compressed[0].schema_version = 1;
    s.write_session_index(&a).unwrap();
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    let control = svc.clone();
    let result = svc
        .run(req("session.chunks_v2_compact"), move |p| {
            if p.phase == crate::maintenance::types::ProgressPhase::Apply && p.processed == 1 {
                control.cancel_current();
            }
        })
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Cancelled);
    assert_eq!(result.steps[0].changed, 1);
    assert_eq!(status(&service(&f, &s), VECTOR), ItemState::Pending);
    svc.run(req("session.chunks_v2_compact"), |_| {})
        .await
        .unwrap();
    assert_eq!(
        svc.run(req("session.chunks_v2_compact"), |_| {})
            .await
            .unwrap()
            .steps[0]
            .changed,
        0
    );
    assert_eq!(status(&service(&f, &s), VECTOR), ItemState::Pending);
}

#[tokio::test]
async fn source_errors_stay_unknown_while_dirty() {
    let (_f, s, svc) = setup();
    old(&s);
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    svc.run(req(BACK), |_| {}).await.unwrap();
    let before = fs::read(s.current_file()).unwrap();
    fs::write(s.current_file(), "{").unwrap();
    assert_eq!(status(&svc, VECTOR), ItemState::Unknown);
    let failed = svc.run(req(VECTOR), |_| {}).await.unwrap();
    assert_ne!(failed.status, RunStatus::Ok);
    fs::write(s.current_file(), before).unwrap();
    assert_eq!(status(&svc, VECTOR), ItemState::Pending);
}

#[tokio::test]
async fn legacy_state_remains_readable_and_bad_source_state_is_unknown() {
    let (f, s, svc) = setup();
    old(&s);
    let root = f.root.join("maintenance");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("state.json"), r#"{"schema":1,"applied":[]}"#).unwrap();
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    fs::write(s.config.get().data_root().join(INDEX_STATE), "{").unwrap();
    assert_eq!(status(&svc, VECTOR), ItemState::Unknown);
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    assert_eq!(status(&svc, VECTOR), ItemState::Ok);
}

#[tokio::test]
async fn restore_raw_envelope_and_extra_uncommitted_block_are_rejected() {
    for damage in ["owner", "kind", "number", "extra"] {
        let (_f, s, svc) = setup();
        old(&s);
        let backup = svc.run(req(BACK), |_| {}).await.unwrap();
        let id = s.read_current().unwrap().id;
        let raw = s.history_dir().join(&id).join("raw/1.json");
        if damage == "extra" {
            s.write_raw_chunk(&id, 2, &[message("uncommitted")])
                .unwrap();
        } else {
            let mut value: serde_json::Value =
                serde_json::from_slice(&fs::read(&raw).unwrap()).unwrap();
            let (key, value_new) = match damage {
                "owner" => ("session_id", json!("other")),
                "kind" => ("kind", json!("other")),
                _ => ("chunk", json!("2")),
            };
            value[key] = value_new;
            write(&raw, value);
        }
        let before = fs::read(s.current_file()).unwrap();
        let raw_before = fs::read(&raw).unwrap();
        assert!(rejected(svc.restore(&backup.run_id).await), "{damage}");
        assert_eq!(fs::read(s.current_file()).unwrap(), before);
        assert_eq!(fs::read(raw).unwrap(), raw_before);
    }
}

#[tokio::test]
async fn restore_rolled_chunk_and_tool_dependencies_are_required() {
    for damage in ["rolled", "artifact"] {
        let (_f, s, svc) = setup();
        old(&s);
        let mut data = s.read_current().unwrap();
        let missing = if damage == "rolled" {
            s.archive_chunks(&data.id, &data.compressed).unwrap();
            data.compressed.clear();
            data.super_compressed = Some(crate::session::SuperChunk {
                schema_version: 1,
                chunk: "merged_1_1".into(),
                merged_from_chunks: vec!["1".into()],
                ..Default::default()
            });
            s.history_dir().join(&data.id).join("chunks/1.json")
        } else {
            let reference = crate::session::artifact::write(
                &s.session_path(),
                &data.id,
                "dependency",
                "original text",
            )
            .unwrap();
            let mut entry = tool();
            if let Message::Tool { artifact, .. } = &mut entry {
                *artifact = Some(reference);
            }
            data.messages.push(entry);
            s.session_path()
                .join("artifacts")
                .join(&data.id)
                .join("dependency.txt")
        };
        s.write_current(&data).unwrap();
        let backup = svc.run(req(BACK), |_| {}).await.unwrap();
        let missing_before = fs::read(&missing).unwrap();
        fs::remove_file(&missing).unwrap();
        let before = fs::read(s.current_file()).unwrap();
        assert!(rejected(svc.restore(&backup.run_id).await), "{damage}");
        assert_eq!(fs::read(s.current_file()).unwrap(), before);
        fs::write(&missing, missing_before).unwrap();
        assert!(
            svc.restore(&backup.run_id).await.unwrap().errors.is_empty(),
            "{damage}"
        );
    }
}

#[tokio::test]
async fn same_round_summary_restore_can_be_undone_and_rebuilt_after_reopen() {
    let (f, s, svc) = setup();
    old(&s);
    let backup = svc.run(req(BACK), |_| {}).await.unwrap();
    let mut data = s.read_current().unwrap();
    data.compressed[0].summary = vec!["new summary".into()];
    s.write_current(&data).unwrap();
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    let before = fs::read(s.current_file()).unwrap();
    let restored = svc.restore(&backup.run_id).await.unwrap();
    assert!(restored.errors.is_empty());
    let r = f.reopen();
    assert_eq!(
        r.read_current().unwrap().compressed[0].summary,
        vec!["before"]
    );
    assert_eq!(r.read_session_raw_messages(&data.id).unwrap().len(), 1);
    assert!(!r.compress_session().await.unwrap());
    let safety = PathBuf::from(restored.safety_backup.unwrap());
    assert!(svc
        .restore(safety.file_name().unwrap().to_str().unwrap())
        .await
        .unwrap()
        .errors
        .is_empty());
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
    make_engine(&f, s.clone())
        .rebuild_memory_index(|_| {})
        .await
        .unwrap();
    assert_eq!(status(&service(&f, &s), VECTOR), ItemState::Ok);
}

#[tokio::test]
async fn cancelled_restore_keeps_written_file_and_stale_state() {
    let (f, s, svc) = setup();
    old(&s);
    let mut a = archive(&s, A, "archived");
    a.compressed[0].schema_version = 1;
    s.write_session_index(&a).unwrap();
    let backup = svc.run(req(BACK), |_| {}).await.unwrap();
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    svc.cancel_restore_after
        .store(1, std::sync::atomic::Ordering::Relaxed);
    let restored = svc.restore(&backup.run_id).await.unwrap();
    assert_eq!(restored.files, 1);
    assert_eq!(restored.errors.len(), 1);
    assert_eq!(status(&service(&f, &s), VECTOR), ItemState::Pending);
    svc.cancel_restore_after
        .store(0, std::sync::atomic::Ordering::Relaxed);
    assert!(svc.restore(&backup.run_id).await.unwrap().errors.is_empty());
    assert_eq!(status(&service(&f, &s), VECTOR), ItemState::Pending);
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    assert_eq!(status(&svc, VECTOR), ItemState::Ok);
}
