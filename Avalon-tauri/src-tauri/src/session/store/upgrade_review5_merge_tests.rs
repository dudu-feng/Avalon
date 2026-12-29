use super::*;
use crate::session::context::build_history_messages;
include!("review6_c_tests.rs");

// 旧跨槽位合并必须保留每条消息各自的来源和扩展，不能模拟成已重构的轮次。
fn write_legacy_main(s: &FileSessionStore) {
    write(&s.current_file(), json!(s.read_current().unwrap()));
}

#[test]
fn indistinguishable_text_from_different_legacy_sessions_is_preserved() {
    let f = Fixture::new();
    let s = &f.store;
    for (channel, id) in [("qq", A), ("feishu", "another_old")] {
        let mut data = SessionData::new_active(id.into());
        data.messages = vec![message("same")];
        write(
            &s.session_path().join(format!("current/{channel}.json")),
            json!(data),
        );
    }
    assert!(s.migrate_to_main_session().unwrap().is_clean());
    assert_eq!(s.read_current().unwrap().messages.len(), 2);
    assert_eq!(s.read_session_raw_messages(A).unwrap().len(), 1);
    assert_eq!(s.read_session_raw_messages("another_old").unwrap().len(), 1);
}

#[test]
fn duplicate_calls_in_one_batch_are_not_merged() {
    let f = Fixture::new();
    let s = &f.store;
    let duplicate: Message = serde_json::from_value(
        json!({"role":"assistant","time":"same","content":"","tool_calls":[
            {"id":"dup","name":"read_file","arguments":{}},
            {"id":"dup","name":"read_file","arguments":{}}
        ]}),
    )
    .unwrap();
    let mut data = SessionData::new_active(A.into());
    data.messages = vec![message("other"), duplicate, result("dup", "original")];
    write(&legacy(s), json!(data));
    let report = s.migrate_to_main_session().unwrap();
    assert!(report.failures > 0 || report.skipped_turns > 0);
    assert!(s.read_current().unwrap().messages.is_empty());
    assert_eq!(s.read_session_raw_messages(A).unwrap().len(), 3);
}

#[test]
fn artifact_character_mismatch_does_not_publish_a_reference() {
    let f = Fixture::new();
    let s = &f.store;
    let mut reference = s.write_tool_artifact(A, "ref", "正文🙂").unwrap();
    reference.chars += 1;
    let mut data = SessionData::new_active(A.into());
    data.messages = vec![
        message("other"),
        call("two"),
        crate::engine::history::tool_entry(
            "two",
            "read_file",
            json!({}),
            true,
            "preview",
            Some(reference),
            &MessageOrigin::desktop_owner(),
        ),
    ];
    write(&legacy(s), json!(data));
    let report = s.migrate_to_main_session().unwrap();
    assert!(report.failures > 0 || report.skipped_turns > 0);
    assert!(s.read_current().unwrap().messages.is_empty());
    assert_eq!(
        fs::read_to_string(s.session_path().join("artifacts").join(A).join("ref.txt")).unwrap(),
        "正文🙂"
    );
}

#[cfg(windows)]
#[test]
fn retry_after_merged_turn_was_compressed_does_not_append_it_again() {
    let f = Fixture::new();
    let s = &f.store;
    let mut data = SessionData::new_active(A.into());
    data.messages = vec![message("legacy"), call("two"), result("two", "original")];
    write(&legacy(s), json!(data));
    let lock = hold(&legacy(s));
    assert!(!s.migrate_to_main_session().unwrap().is_clean());
    drop(lock);
    let mut main = s.read_current().unwrap();
    s.write_raw_chunk(&main.id, 1, &main.messages).unwrap();
    main.compress_round = 1;
    main.compressed = serde_json::from_value(json!([{"chunk":"1","summary":["merged"]}])).unwrap();
    main.messages = vec![message("new tail")];
    s.write_current(&main).unwrap();
    assert!(f.reopen().migrate_to_main_session().unwrap().is_clean());
    assert_eq!(s.read_current().unwrap().messages.len(), 1);
    assert_eq!(s.read_session_raw_messages(&main.id).unwrap().len(), 4);
}

#[test]
fn another_reference_cannot_make_existing_main_artifact_ambiguous() {
    let f = Fixture::new();
    let s = &f.store;
    let main = s.read_current().unwrap().id;
    let reference = s.write_tool_artifact(&main, "ref", "source").unwrap();
    s.update_current_session(&[
        message("main"),
        call("one"),
        crate::engine::history::tool_entry(
            "one",
            "read_file",
            json!({}),
            true,
            "main preview",
            Some(reference),
            &MessageOrigin::desktop_owner(),
        ),
    ])
    .unwrap();
    let reference = s.write_tool_artifact(A, "ref", "source").unwrap();
    let mut data = SessionData::new_active(A.into());
    data.messages = vec![
        message("other"),
        call("two"),
        crate::engine::history::tool_entry(
            "two",
            "read_file",
            json!({}),
            true,
            "other preview",
            Some(reference),
            &MessageOrigin::desktop_owner(),
        ),
    ];
    write(&legacy(s), json!(data));
    let report = s.migrate_to_main_session().unwrap();
    assert!(report.failures > 0 || report.skipped_turns > 0);
    assert_eq!(s.read_current().unwrap().messages.len(), 3);
    assert_eq!(
        s.recall_tool_record(&main, RecallTarget::Artifact("ref"), RecallAccess::Desktop)
            .unwrap(),
        "source"
    );
    assert_eq!(
        s.recall_tool_record(A, RecallTarget::Artifact("ref"), RecallAccess::Desktop)
            .unwrap(),
        "source"
    );
}

fn call(id: &str) -> Message {
    serde_json::from_value(json!({"role":"assistant","time":"same","content":"","tool_calls":[{"id":id,"name":"read_file","arguments":{}}]})).unwrap()
}
fn result(id: &str, text: &str) -> Message {
    crate::engine::history::tool_entry(
        id,
        "read_file",
        json!({}),
        true,
        text,
        None,
        &MessageOrigin::desktop_owner(),
    )
}
fn assert_paired(data: &SessionData) {
    let rendered = build_history_messages(data);
    let mut calls = std::collections::HashSet::new();
    for item in rendered {
        if let Some(items) = item["tool_calls"].as_array() {
            for call in items {
                assert!(
                    calls.insert(call["id"].as_str().unwrap().to_string()),
                    "调用 ID 在合并投影中不能重复"
                );
            }
        }
        if let Some(id) = item["tool_call_id"].as_str() {
            assert!(calls.remove(id), "结果缺少调用: {id}");
        }
    }
    assert!(calls.is_empty(), "调用缺少结果");
}
#[test]
fn split_tool_pair_is_merged_as_complete_turns() {
    let f = Fixture::new();
    let s = &f.store;
    s.update_current_session(&[message("main"), call("one"), result("one", "result1")])
        .unwrap();
    let mut a = SessionData::new_active(A.into());
    a.messages = vec![message("other"), call("two"), result("two", "result2")];
    write(&legacy(s), json!(a));
    assert!(s.migrate_to_main_session().unwrap().is_clean());
    let data = s.read_current().unwrap();
    assert_paired(&data);
    let rendered = serde_json::to_string(&build_history_messages(&data)).unwrap();
    assert!(rendered.contains("result1") && rendered.contains("result2"));
    assert_eq!(s.read_session_raw_messages(A).unwrap().len(), 3);
}
#[test]
fn identical_text_and_time_with_distinct_message_ids_are_kept() {
    let f = Fixture::new();
    let s = &f.store;
    let msg = |id: &str| {
        serde_json::from_value::<Message>(json!({"role":"user","time":"same","content":"same","meta":{"source":"desktop","trust":"owner","message_id":id}})).unwrap()
    };
    write_legacy_main(s);
    s.update_current_session(&[msg("main-message")]).unwrap();
    let mut a = SessionData::new_active(A.into());
    a.messages = vec![msg("legacy-message")];
    write(&legacy(s), json!(a));
    assert!(s.migrate_to_main_session().unwrap().is_clean());
    assert_eq!(s.read_current().unwrap().messages.len(), 2);
}
#[test]
fn duplicate_call_ids_cannot_publish_invalid_merged_projection() {
    let f = Fixture::new();
    let s = &f.store;
    s.update_current_session(&[
        message("main"),
        call("same-call"),
        result("same-call", "main-result"),
    ])
    .unwrap();
    let mut a = SessionData::new_active(A.into());
    a.messages = vec![
        message("other"),
        call("same-call"),
        result("same-call", "other-result"),
    ];
    write(&legacy(s), json!(a));
    let before = s.read_current().unwrap();
    let report = s.migrate_to_main_session().unwrap();
    let after = s.read_current().unwrap();
    assert_paired(&after);
    if !serde_json::to_string(&after.messages)
        .unwrap()
        .contains("other-result")
    {
        assert!(report.skipped_turns > 0 || report.failures > 0);
        assert_eq!(s.read_session_raw_messages(A).unwrap().len(), 3);
    }
    assert!(serde_json::to_string(&after.messages)
        .unwrap()
        .contains("main-result"));
    assert_eq!(before.id, after.id);
}
#[cfg(windows)]
#[test]
fn identical_input_retry_does_not_duplicate_whole_turn() {
    let f = Fixture::new();
    let s = &f.store;
    let mut a = SessionData::new_active(A.into());
    a.messages = vec![message("legacy"), call("two"), result("two", "result")];
    write(&legacy(s), json!(a));
    let lock = hold(&legacy(s));
    assert!(!s.migrate_to_main_session().unwrap().is_clean());
    drop(lock);
    let before = s.read_current().unwrap().messages.len();
    assert!(f.reopen().migrate_to_main_session().unwrap().is_clean());
    assert_eq!(s.read_current().unwrap().messages.len(), before);
    assert_paired(&s.read_current().unwrap());
}
#[test]
fn artifact_collision_never_retargets_reference_to_other_content() {
    for collision in [false, true] {
        let f = Fixture::new();
        let s = &f.store;
        let main = s.read_current().unwrap().id;
        let reference = s.write_tool_artifact(A, "ref", "source").unwrap();
        if collision {
            s.write_tool_artifact(&main, "ref", "other!").unwrap();
        }
        let mut a = SessionData::new_active(A.into());
        a.messages = vec![
            message("other"),
            call("two"),
            crate::engine::history::tool_entry(
                "two",
                "read_file",
                json!({}),
                true,
                "preview",
                Some(reference),
                &MessageOrigin::desktop_owner(),
            ),
        ];
        write(&legacy(s), json!(a));
        let report = s.migrate_to_main_session().unwrap();
        assert_eq!(
            s.recall_tool_record(A, RecallTarget::Artifact("ref"), RecallAccess::Desktop)
                .unwrap(),
            "source"
        );
        if collision {
            assert_eq!(
                fs::read(
                    s.session_path()
                        .join("artifacts")
                        .join(&main)
                        .join("ref.txt")
                )
                .unwrap(),
                b"other!"
            );
            assert!(s
                .recall_tool_record(&main, RecallTarget::Artifact("ref"), RecallAccess::Desktop)
                .is_err());
            assert!(report.failures > 0 || report.skipped_turns > 0);
        } else {
            assert!(report.is_clean());
            assert_eq!(
                s.recall_tool_record(&main, RecallTarget::Artifact("ref"), RecallAccess::Desktop)
                    .unwrap(),
                "source"
            );
        }
    }
}
#[test]
fn missing_artifact_keeps_turn_in_archive_without_dangling_main_reference() {
    let f = Fixture::new();
    let s = &f.store;
    let artifact = s.write_tool_artifact(A, "ref", "source").unwrap();
    fs::remove_file(s.session_path().join("artifacts").join(A).join("ref.txt")).unwrap();
    let mut a = SessionData::new_active(A.into());
    a.messages = vec![
        message("other"),
        call("two"),
        crate::engine::history::tool_entry(
            "two",
            "read_file",
            json!({}),
            true,
            "preview",
            Some(artifact),
            &MessageOrigin::desktop_owner(),
        ),
    ];
    write(&legacy(s), json!(a));
    let report = s.migrate_to_main_session().unwrap();
    assert!(report.failures > 0 || report.skipped_turns > 0);
    assert_eq!(s.read_session_raw_messages(A).unwrap().len(), 3);
    assert!(!serde_json::to_string(&s.read_current().unwrap().messages)
        .unwrap()
        .contains("preview"));
}
#[test]
fn budget_that_cannot_fit_a_turn_keeps_entire_turn_in_archive() {
    let f = Fixture::new();
    let s = &f.store;
    let mut cfg = s.config.get();
    cfg.session_memory.compress_threshold = 1;
    s.config.save(cfg).unwrap();
    let mut a = SessionData::new_active(A.into());
    a.messages = vec![
        message("large"),
        call("two"),
        result("two", "工具结果".repeat(100).as_str()),
    ];
    write(&legacy(s), json!(a));
    let report = s.migrate_to_main_session().unwrap();
    assert!(report.is_clean());
    assert_eq!(report.skipped_turns, 1);
    assert!(s.read_current().unwrap().messages.is_empty());
    assert_eq!(s.read_session_raw_messages(A).unwrap().len(), 3);
    assert_paired(&s.read_current().unwrap());
}
#[test]
fn artifact_copy_failure_keeps_original_turn_and_main_bytes() {
    let f = Fixture::new();
    let s = &f.store;
    let main = s.read_current().unwrap().id;
    let artifact = s.write_tool_artifact(A, "ref", "source").unwrap();
    let dir = s.session_path().join("artifacts").join(&main);
    fs::create_dir_all(dir.parent().unwrap()).unwrap();
    fs::write(&dir, "blocked").unwrap();
    let main_before = fs::read(s.current_file()).unwrap();
    let mut a = SessionData::new_active(A.into());
    a.messages = vec![
        message("other"),
        call("two"),
        crate::engine::history::tool_entry(
            "two",
            "read_file",
            json!({}),
            true,
            "preview",
            Some(artifact),
            &MessageOrigin::desktop_owner(),
        ),
    ];
    write(&legacy(s), json!(a));
    let report = s.migrate_to_main_session().unwrap();
    assert!(report.failures > 0 || report.skipped_turns > 0);
    assert!(s.read_current().unwrap().messages.is_empty());
    assert_eq!(
        s.recall_tool_record(A, RecallTarget::Artifact("ref"), RecallAccess::Desktop)
            .unwrap(),
        "source"
    );
    assert_eq!(fs::read(dir).unwrap(), b"blocked");
    assert_eq!(fs::read(s.current_file()).unwrap(), main_before);
}
#[test]
fn matching_artifact_can_be_reused_without_modification() {
    let f = Fixture::new();
    let s = &f.store;
    let main = s.read_current().unwrap().id;
    s.write_tool_artifact(&main, "ref", "source").unwrap();
    let artifact = s.write_tool_artifact(A, "ref", "source").unwrap();
    let mut a = SessionData::new_active(A.into());
    a.messages = vec![
        message("other"),
        call("two"),
        crate::engine::history::tool_entry(
            "two",
            "read_file",
            json!({}),
            true,
            "preview",
            Some(artifact),
            &MessageOrigin::desktop_owner(),
        ),
    ];
    write(&legacy(s), json!(a));
    assert!(s.migrate_to_main_session().unwrap().is_clean());
    assert_eq!(
        s.recall_tool_record(&main, RecallTarget::Artifact("ref"), RecallAccess::Desktop)
            .unwrap(),
        "source"
    );
    assert_eq!(
        s.recall_tool_record(A, RecallTarget::Artifact("ref"), RecallAccess::Desktop)
            .unwrap(),
        "source"
    );
}
