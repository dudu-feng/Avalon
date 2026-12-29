use super::*;
use crate::maintenance::types::ItemState;
const VECTOR: &str = "vector.rebuild";
const INDEX_STATE: &str = "maintenance/index-source-state.json";
fn status(svc: &MaintenanceService, id: &str) -> ItemState {
    svc.plan(&[id.into()], None).unwrap().state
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
    let mut data = s.read_current().unwrap();
    data.compressed[0].decisions = vec!["preserve marker".into()];
    s.write_current(&data).unwrap();
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    let ids = s.vector.document_ids();
    assert!(s.vector.get(&ids[0]).unwrap().unwrap().keywords.is_empty());
    assert_eq!(
        svc.run(req(BACK), |_| {}).await.unwrap().steps[0].changed,
        1
    );
    assert_eq!(status(&svc, VECTOR), ItemState::Pending);
    let runs = svc.history(10).len();
    let backups = svc.backups().len();
    let before = fs::read(s.current_file()).unwrap();
    let repeated = svc.run(req(BACK), |_| {}).await.unwrap();
    assert_eq!(repeated.status, RunStatus::Ok);
    assert_eq!(repeated.steps[0].changed, 0);
    assert!(repeated.backup_path.is_none());
    assert_eq!(svc.backups().len(), backups);
    assert_eq!(svc.history(10).len(), runs);
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
    assert_eq!(status(&svc, VECTOR), ItemState::Pending);
    assert_eq!(status(&service(&f, &s), VECTOR), ItemState::Pending);
    let changed = "已决定：preserve marker";
    assert!(!s
        .vector
        .get(&ids[0])
        .unwrap()
        .unwrap()
        .description
        .contains(changed));
    svc.run(req(VECTOR), |_| {}).await.unwrap();
    assert_eq!(status(&svc, VECTOR), ItemState::Ok);
    let rebuilt = s.vector.get(&ids[0]).unwrap().unwrap();
    assert!(rebuilt.description.contains(changed));
    assert!(rebuilt.keywords.is_empty(), "v3 不补造关键词");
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
async fn independent_actions_clear_staleness_only_after_complete_rebuild() {
    let (_f, s, svc) = setup();
    old(&s);
    let before = fs::read(s.current_file()).unwrap();
    let combined = svc
        .run(
            RunMaintenanceRequest {
                action_ids: vec![BACK.into(), VECTOR.into()],
                backup: Some(true),
            },
            |_| {},
        )
        .await;
    assert!(combined.is_err());
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
    assert!(svc.backups().is_empty());
    let report = svc.run(req(BACK), |_| {}).await.unwrap();
    assert_eq!(report.status, RunStatus::Ok);
    assert!(s.vector.document_ids().is_empty());
    assert_eq!(status(&svc, VECTOR), ItemState::Pending);
    let result = svc.run(req(VECTOR), |_| {}).await.unwrap();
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
        .run_step(&LEGACY_COMPACT, move |p| {
            if p.phase == crate::maintenance::types::ProgressPhase::Apply && p.processed == 1 {
                control.cancel_current();
            }
        })
        .await
        .unwrap();
    assert_eq!(result.status, RunStatus::Cancelled);
    assert_eq!(result.steps[0].changed, 1);
    assert_eq!(status(&service(&f, &s), VECTOR), ItemState::Pending);
    svc.run_step(&LEGACY_COMPACT, |_| {}).await.unwrap();
    assert_eq!(
        svc.run_step(&LEGACY_COMPACT, |_| {}).await.unwrap().steps[0].changed,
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
    assert!(!svc.plan(&[VECTOR.into()], None).unwrap().can_run);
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
    assert!(svc.plan(&[VECTOR.into()], None).unwrap().can_run);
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
            // 新原文是根数组；这里专门构造仍可读取的旧信封，再逐一破坏归属字段。
            let mut value = json!({
                "kind":"messages", "session_id":id, "chunk":"1", "messages":[message("rawmarker")]
            });
            write(&raw, value.clone());
            assert_eq!(s.read_raw_chunk(&id, 1).unwrap().len(), 1);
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
                overview: vec!["保留已滚出的阶段主线".into()],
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
            let call = serde_json::from_value(json!({
                "role":"assistant", "time":"t", "content":"",
                "tool_calls":[{"id":"orphan", "name":"read_file", "arguments":{}}]
            }))
            .unwrap();
            data.messages.extend([message("查阅原件"), call, entry]);
            s.session_path()
                .join("artifacts")
                .join(&data.id)
                .join("dependency.txt")
        };
        s.write_current(&data).unwrap();
        let backup = svc.run(req(BACK), |_| {}).await.unwrap();
        assert_eq!(
            backup.status,
            RunStatus::Ok,
            "{damage}: {:?}",
            backup.steps[0].errors
        );
        assert!(backup.backup_path.is_some());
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

#[test]
fn review_console_legacy_summary_is_not_a_message() {
    let (_f, s, _svc) = setup();
    let d = s.read_current().unwrap();
    let raw = s.history_dir().join(&d.id).join("raw");
    fs::create_dir_all(&raw).unwrap();
    for n in 1..=3 {
        write(&raw.join(format!("{n}.json")), json!([message("example")]));
    }
    let p = raw.join("merged_1_3.json");
    write(
        &p,
        json!({"type":"merged_summary","created_at":"2025-01-01T00:00:00Z",
        "merged_from_chunks":["1","2","3"],"summary":["example"],"keywords":[],"facts":[],
        "decisions":[],"open_tasks":[],"tool_outcomes":[],"time_range":""}),
    );
    let before = fs::read(&p).unwrap();
    let result = s.cleanup_legacy_tool_chains();
    assert_eq!(fs::read(&p).unwrap(), before);
    assert_eq!(result.unwrap(), 0);
}

#[tokio::test]
async fn missing_stage_sources_block_both_manual_actions() {
    let (_f, s, svc) = setup();
    let mut d = s.read_current().unwrap();
    d.compress_round = 4;
    d.compressed = vec![chunk(4, "recent")];
    d.super_compressed = serde_json::from_value(
        json!({"chunk":"merged_1_3","overview":["stage"],"merged_from_chunks":["1","2","3"]}),
    )
    .unwrap();
    for n in 1..=4 {
        s.write_raw_chunk(&d.id, n, &[message("example")]).unwrap();
    }
    s.write_current(&d).unwrap();
    let before = fs::read(s.current_file()).unwrap();
    for action in [BACK, VECTOR] {
        let plan = svc.plan(&[action.into()], None).unwrap();
        assert!(!plan.can_run && !plan.will_backup);
        assert!(plan.notes.join(" ").contains("缺少阶段来源普通块"));
        let result = svc.run(req(action), |_| {}).await.unwrap();
        assert_eq!(result.status, RunStatus::Failed);
        assert!(result.backup_path.is_none());
    }
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
}

// 旧版只保留 1～3 的滚动摘要，升级后 4～7 正常滚出，8～11 留在当前会话。
fn rolling_history(s: &FileSessionStore) -> PathBuf {
    let mut data = s.read_current().unwrap();
    let history = s.history_dir().join(&data.id);
    for n in 1..=11 {
        write(
            &history.join(format!("raw/{n}.json")),
            json!([message("original")]),
        );
    }
    let merged = history.join("raw/merged_1_3.json");
    write(
        &merged,
        json!({
            "type":"merged_summary", "created_at":"2026-12-11T17:45:41+08:00",
            "merged_from_chunks":["1","2","3"], "summary":["legacy marker"], "keywords":["legacy"],
            "facts":[], "decisions":[], "open_tasks":[], "tool_outcomes":[], "time_range":"2026-09-05"
        }),
    );
    data.compress_round = 11;
    data.super_compressed = serde_json::from_value(json!({
        "schema_version":2, "chunk":"merged_1_7", "overview":["stage"],
        "merged_from_chunks":["1","2","3","4","5","6","7"]
    }))
    .unwrap();
    for n in 4..=7 {
        write(
            &history.join(format!("chunks/{n}.json")),
            json!(chunk(n, "archived")),
        );
    }
    data.compressed = (8..=11).map(|n| chunk(n, "recent")).collect();
    data.compressed[0].schema_version = 1;
    s.write_current(&data).unwrap();
    merged
}

// 构造旧版仅含主文件的摘要备份，确保恢复预检仍实际核对合并前缀依赖。
// 新版维护还会备份数字原文，此类原件只供查阅，不得绕过恢复路径白名单。
fn backup_rolling_summary(s: &FileSessionStore) -> &'static str {
    let id = "old-rolling-summary";
    let root = s.config.get().data_root();
    let mut writer = crate::maintenance::backup::BackupWriter::new(
        root.join("maintenance/backups").join(id),
        root,
    );
    writer.backup(&s.current_file()).unwrap();
    writer.publish().unwrap();
    id
}

#[tokio::test]
async fn verified_rolling_prefix_survives_backfill_restore_and_reindex() {
    let (_f, s, svc) = setup();
    let merged = rolling_history(&s);
    let before = fs::read(&merged).unwrap();
    let current = fs::read(s.current_file()).unwrap();
    let plan = svc.plan(&[BACK.into()], None).unwrap();
    assert!(plan.can_run && plan.will_backup, "{:?}", plan.notes);
    assert!(plan.notes.join(" ").contains("旧版合并摘要"));
    assert_eq!(fs::read(s.current_file()).unwrap(), current);
    assert!(svc.backups().is_empty());
    let summary_backup = backup_rolling_summary(&s);
    let report = svc.run(req(BACK), |_| {}).await.unwrap();
    assert_eq!(report.status, RunStatus::Ok);
    assert_eq!(report.steps[0].skipped, 0);
    let originals = Path::new(report.backup_path.as_ref().unwrap());
    assert_eq!(
        fs::read(originals.join("memory/session/current/main.json")).unwrap(),
        current
    );
    assert!(svc
        .backups()
        .iter()
        .any(|entry| entry.run_id == report.run_id));
    let checked = svc.plan(&[BACK.into()], None).unwrap();
    assert_eq!(checked.state, ItemState::Ok);
    assert_eq!(checked.items, 0);
    assert!(!checked.can_run && !checked.will_backup);
    assert!(checked.notes.join(" ").contains("1 条旧版合并摘要"));
    let plan = svc.plan(&[VECTOR.into()], None).unwrap();
    assert!(plan.can_run);
    assert_eq!(plan.items, 9);
    assert_eq!(
        svc.run(req(VECTOR), |_| {}).await.unwrap().status,
        RunStatus::Ok
    );
    let id = s.read_current().unwrap().id;
    let key = format!("{id}_chunk_merged_1_3");
    assert_eq!(s.vector.len(), 9);
    assert!(s
        .vector
        .get(&key)
        .unwrap()
        .unwrap()
        .description
        .contains("legacy marker"));
    assert!(s
        .vector
        .get(&format!("{id}_chunk_merged_1_7"))
        .unwrap()
        .is_none());
    assert!(s.vector.get(&format!("{id}_chunk_1")).unwrap().is_none());
    let converted = fs::read(s.current_file()).unwrap();
    let raw = s.history_dir().join(&id).join("raw/1.json");
    let converted_raw = fs::read(&raw).unwrap();
    assert!(rejected(svc.restore(&report.run_id).await));
    assert_eq!(fs::read(s.current_file()).unwrap(), converted);
    assert_eq!(fs::read(&raw).unwrap(), converted_raw);
    assert!(svc.restore(summary_backup).await.unwrap().errors.is_empty());
    assert_eq!(fs::read(s.current_file()).unwrap(), current);
    assert_eq!(fs::read(&raw).unwrap(), converted_raw);
    assert_eq!(fs::read(&merged).unwrap(), before);
    assert!(!s.history_dir().join(&id).join("chunks/1.json").exists());
}

#[tokio::test]
async fn rolling_prefix_restore_requires_evidence_and_full_archive_takes_precedence() {
    let (_f, s, svc) = setup();
    let merged = rolling_history(&s);
    let summary_backup = backup_rolling_summary(&s);
    let report = svc.run(req(BACK), |_| {}).await.unwrap();
    assert_eq!(report.status, RunStatus::Ok);
    let current = fs::read(s.current_file()).unwrap();
    let before = fs::read(&merged).unwrap();
    fs::remove_file(&merged).unwrap();
    assert!(rejected(svc.restore(summary_backup).await));
    assert_eq!(fs::read(s.current_file()).unwrap(), current);
    fs::write(&merged, before).unwrap();
    assert!(svc.restore(summary_backup).await.unwrap().errors.is_empty());
    let mut data = s.read_current().unwrap();
    data.status = crate::session::SessionStatus::Archived;
    s.write_session_index(&data).unwrap();
    s.write_current(&SessionData::empty()).unwrap();
    assert_eq!(svc.plan(&[VECTOR.into()], None).unwrap().items, 9);
    for n in 1..=3 {
        let path = s
            .history_dir()
            .join(&data.id)
            .join(format!("chunks/{n}.json"));
        write(&path, json!(chunk(n, "original")));
    }
    assert_eq!(
        svc.run(req(VECTOR), |_| {}).await.unwrap().status,
        RunStatus::Ok
    );
    assert_eq!(s.vector.len(), 11);
    assert!(s
        .vector
        .get(&format!("{}_chunk_merged_1_3", data.id))
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn unverified_rolling_prefix_never_replaces_index_or_session() {
    for damage in [
        "new_stage",
        "wrong_refs",
        "foreign",
        "empty",
        "raw",
        "owner",
        "overlap",
        "later_gap",
        "round",
    ] {
        let (_f, s, svc) = setup();
        let merged = rolling_history(&s);
        let raw = merged.parent().unwrap();
        let chunks = raw.parent().unwrap().join("chunks");
        assert_eq!(
            svc.run(req(VECTOR), |_| {}).await.unwrap().status,
            RunStatus::Ok
        );
        let before = s.vector.index_revision();
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&merged).unwrap()).unwrap();
        match damage {
            "new_stage" => value["type"] = json!("stage_memory"),
            "wrong_refs" => value["merged_from_chunks"] = json!(["1", "3", "2"]),
            "foreign" => value["session_id"] = json!("another"),
            "empty" => value["summary"] = json!([]),
            "raw" => fs::remove_file(raw.join("2.json")).unwrap(),
            "owner" => write(
                &raw.join("2.json"),
                json!({"kind":"messages", "session_id":"another", "chunk":"2", "messages":[message("other")]}),
            ),
            "overlap" => write(&chunks.join("2.json"), json!(chunk(2, "partial"))),
            "later_gap" => fs::remove_file(chunks.join("6.json")).unwrap(),
            "round" => {
                let mut d = s.read_current().unwrap();
                d.compress_round = 2;
                s.write_current(&d).unwrap();
            }
            _ => unreachable!(),
        }
        write(&merged, value);
        let current = fs::read(s.current_file()).unwrap();
        for action in [BACK, VECTOR] {
            assert!(
                !svc.plan(&[action.into()], None).unwrap().can_run,
                "{damage}"
            );
            assert_eq!(
                svc.run(req(action), |_| {}).await.unwrap().status,
                RunStatus::Failed,
                "{damage}"
            );
        }
        assert_eq!(fs::read(s.current_file()).unwrap(), current);
        assert_eq!(s.vector.index_revision(), before);
        assert!(svc.backups().is_empty());
    }
}

#[tokio::test]
async fn manual_legacy_archive_is_independent_and_restorable() {
    let (f, s, svc) = setup();
    let main = fs::read(s.current_file()).unwrap();
    let mut a = SessionData::new_active(A.into());
    a.messages.push(message("legacy-marker"));
    let path = legacy(&s);
    let mut original = json!(a);
    original["extension"] = json!({"keep": true});
    original.as_object_mut().unwrap().remove("compress_round");
    write(&path, original.clone());
    let before = fs::read(&path).unwrap();
    let index = s.history_dir().join(A).join("index.json");
    let plan = svc.plan(&[BACK.into()], None).unwrap();
    assert!(plan.can_run && plan.will_backup);
    assert!(svc.history(10).is_empty() && !index.exists());
    assert_eq!(fs::read(&path).unwrap(), before);
    let report = svc.run(req(BACK), |_| {}).await.unwrap();
    assert_eq!(report.status, RunStatus::Ok, "{:?}", report.steps[0].errors);
    assert_eq!(fs::read(s.current_file()).unwrap(), main);
    assert!(!path.exists());
    assert_eq!(
        fs::read(
            Path::new(report.backup_path.as_ref().unwrap())
                .join(path.strip_prefix(&f.root).unwrap())
        )
        .unwrap(),
        before
    );
    assert_eq!(
        s.read_session_file(&index).unwrap().status,
        SessionStatus::Archived
    );
    assert!(s.list_sessions().unwrap().iter().any(|item| item.id == A));
    assert!(!svc.plan(&[BACK.into()], None).unwrap().can_run);
    assert!(svc.restore(&report.run_id).await.unwrap().errors.is_empty());
    original["status"] = json!(SessionStatus::Archived);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(index).unwrap()).unwrap(),
        original
    );
    assert!(!path.exists());
}

#[tokio::test]
async fn missing_committed_raw_is_visible_without_writing() {
    let (_f, s, svc) = setup();
    old(&s);
    let data = s.read_current().unwrap();
    fs::remove_file(s.history_dir().join(&data.id).join("raw/1.json")).unwrap();
    let error = s.load_session_history(&data.id, None).unwrap_err();
    assert!(crate::session::public_session_error(error).contains("数据维护"));
    let before = fs::read(s.current_file()).unwrap();
    let plan = svc.plan(&[BACK.into()], None).unwrap();
    assert!(!plan.can_run && !plan.will_backup);
    assert_eq!(plan.state, ItemState::Blocked);
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
    assert!(svc.history(10).is_empty());
}
