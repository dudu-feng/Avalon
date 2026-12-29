fn c_origins() -> Vec<(serde_json::Value, bool)> {
    vec![
        (json!({"source":"desktop","trust":"owner"}), true),
        (json!({"source":"app","trust":"owner"}), true),
        (json!({"source":" APP "}), true),
        (json!({"source":"unknown-old"}), false),
        (json!({}), false),
        (json!({"sender":" qq:member "}), false),
        (json!({"sender":"desktop:legacy","trust":"owner"}), false),
        (
            json!({"sender_id":"qq:member","task_id":"task-a","trust":"owner"}),
            false,
        ),
        (json!({"source":"desktop","trust":"unknown"}), false),
        (json!({"source":"desktop","trust":"invalid"}), false),
        (json!({"source":"desktop","trust":7}), false),
        (json!({"source":null,"trust":"owner"}), false),
        (
            json!({"source":"desktop","sender_id":"qq:member","trust":"owner"}),
            false,
        ),
        (
            json!({"source":"desktop","task_id":"other","trust":"owner"}),
            false,
        ),
        (
            json!({"source":"unknown-old","verified":true,"avalon_origin_trusted":true,
            "\0avalon_origin_raw":{"source":"desktop","trust":"owner"}}),
            false,
        ),
        (json!("bad"), false),
        (json!([]), false),
        (serde_json::Value::Null, false),
    ]
}

fn c_data(
    s: &FileSessionStore,
    id: &str,
    origin: Option<serde_json::Value>,
    artifact: bool,
) -> serde_json::Value {
    let reference = artifact.then(|| {
        s.write_tool_artifact(id, "ref", "fixture🙂\r\nend")
            .unwrap()
    });
    let owner = MessageOrigin::desktop_owner();
    let mut data = SessionData::new_active(id.into());
    data.messages = vec![
        message("sample"),
        call("two"),
        crate::engine::history::tool_entry(
            "two",
            "read_file",
            json!({"marker":"argument"}),
            true,
            "preview",
            reference,
            &owner,
        ),
    ];
    let mut raw = json!(data);
    // 明确用户来源也不能补发缺失工具来源的权限。
    raw["messages"][0]["meta"] = json!(owner);
    match origin {
        Some(origin) => raw["messages"][2]["origin"] = origin,
        None => {
            raw["messages"][2].as_object_mut().unwrap().remove("origin");
        }
    }
    raw
}

fn c_access(
    s: &FileSessionStore,
    id: &str,
    current: &MessageOrigin,
    allowed: bool,
    artifact: bool,
) {
    let args = s.recall_tool_record(
        id,
        RecallTarget::Arguments {
            tool_call_id: "two",
            run_id: None,
        },
        RecallAccess::Model(current),
    );
    assert_eq!(args.is_ok(), allowed, "arguments {current:?}");
    if allowed {
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&args.unwrap()).unwrap(),
            json!({"marker":"argument"})
        );
    }
    let body = s.recall_tool_record(
        id,
        RecallTarget::Artifact("ref"),
        RecallAccess::Model(current),
    );
    assert_eq!(body.is_ok(), allowed && artifact, "artifact {current:?}");
    if allowed && artifact {
        assert_eq!(body.unwrap(), "fixture🙂\r\nend");
    }
    assert_eq!(
        s.recallable_tool_artifacts(id, current, &[])
            .contains("ref"),
        allowed && artifact
    );
}

#[test]
fn review6_c_append_preserves_recall_evidence() {
    for (raw_origin, allowed) in c_origins() {
        let f = Fixture::new();
        let s = &f.store;
        let id = s.read_current().unwrap().id;
        write(
            &s.current_file(),
            c_data(s, &id, Some(raw_origin.clone()), true),
        );
        let owner = MessageOrigin::desktop_owner();
        c_access(s, &id, &owner, allowed, true);
        for _ in 0..2 {
            s.update_current_session(&[message("follow")]).unwrap();
            let re = f.reopen();
            c_access(&re, &id, &owner, allowed, true);
            let raw: serde_json::Value =
                serde_json::from_slice(&fs::read(s.current_file()).unwrap()).unwrap();
            assert_eq!(raw["messages"][2]["origin"], raw_origin);
        }
        let mut current = s.read_current().unwrap();
        s.write_legacy_raw_chunk(&id, 1, &current.messages).unwrap();
        current.messages.clear();
        current.compress_round = 1;
        s.write_current(&current).unwrap();
        c_access(&f.reopen(), &id, &owner, allowed, true);
        let raw: serde_json::Value = serde_json::from_slice(
            &fs::read(s.history_dir().join(&id).join("raw/1.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(raw["messages"][2]["origin"], raw_origin);
    }
}

#[test]
fn review6_c_migration_does_not_promote_unknown_sources() {
    for (raw_origin, trusted) in c_origins() {
        for artifact in [true, false] {
            let f = Fixture::new();
            let s = &f.store;
            let main = s.read_current().unwrap().id;
            write_legacy_main(s);
            let mut raw = c_data(s, A, Some(raw_origin.clone()), artifact);
            raw["messages"][2]["historical_extension"] = json!({"keep":"original"});
            write(&legacy(s), raw.clone());
            let report = s.migrate_to_main_session().unwrap();
            assert!(report.is_clean());
            assert_eq!(report.skipped_turns, usize::from(!trusted), "{raw_origin}");
            assert_eq!(
                s.read_current().unwrap().messages.len(),
                if trusted { 3 } else { 0 }
            );
            c_access(
                &f.reopen(),
                &main,
                &MessageOrigin::desktop_owner(),
                trusted,
                artifact,
            );
            let archive: serde_json::Value = serde_json::from_slice(
                &fs::read(s.history_dir().join(A).join("index.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(archive["messages"], raw["messages"]);
            assert_eq!(
                s.recall_tool_record(
                    A,
                    RecallTarget::Arguments {
                        tool_call_id: "two",
                        run_id: None
                    },
                    RecallAccess::Desktop
                )
                .is_ok(),
                trusted
            );
            assert_eq!(
                s.recall_tool_record(A, RecallTarget::Artifact("ref"), RecallAccess::Desktop)
                    .is_ok(),
                trusted && artifact
            );
            if artifact {
                assert_eq!(
                    fs::read_to_string(s.session_path().join("artifacts").join(A).join("ref.txt"))
                        .unwrap(),
                    "fixture🙂\r\nend"
                );
            }
            // 移除成功标记强制重试同一旧来源，不能只验证标记短路。
            fs::remove_file(s.session_path().join(UNIFIED_SESSION_MARKER)).unwrap();
            write(&legacy(s), raw);
            assert!(f.reopen().migrate_to_main_session().unwrap().is_clean());
            assert_eq!(
                s.read_current().unwrap().messages.len(),
                if trusted { 3 } else { 0 }
            );
            c_access(
                &f.reopen(),
                &main,
                &MessageOrigin::desktop_owner(),
                trusted,
                artifact,
            );
        }
    }
}

#[test]
fn review6_c_missing_tool_origin_stays_unverifiable_after_merge() {
    for artifact in [true, false] {
        let f = Fixture::new();
        let s = &f.store;
        let main = s.read_current().unwrap().id;
        let raw = c_data(s, A, None, artifact);
        write(&legacy(s), raw.clone());
        assert_eq!(s.migrate_to_main_session().unwrap().skipped_turns, 1);
        assert!(s.read_current().unwrap().messages.is_empty());
        c_access(
            &f.reopen(),
            &main,
            &MessageOrigin::desktop_owner(),
            false,
            artifact,
        );
        let archived: serde_json::Value =
            serde_json::from_slice(&fs::read(s.history_dir().join(A).join("index.json")).unwrap())
                .unwrap();
        assert_eq!(archived["messages"], raw["messages"]);
        if artifact {
            assert!(s
                .session_path()
                .join("artifacts")
                .join(A)
                .join("ref.txt")
                .is_file());
        }
    }
}

fn c_scoped_origins() -> Vec<(serde_json::Value, Vec<MessageOrigin>)> {
    let mut cases = Vec::new();
    let task = MessageOrigin::task_owner(Some("task-a".into()), None);
    cases.push((
        json!({"source":"scheduler","task_id":"task-a"}),
        vec![
            task,
            MessageOrigin::task_owner(Some("task-b".into()), None),
            MessageOrigin::desktop_owner(),
        ],
    ));
    for source in [
        crate::session::MessageSource::Feishu,
        crate::session::MessageSource::Qq,
    ] {
        let mut same = MessageOrigin::new(source, crate::session::TrustLevel::Owner);
        same.chat_id = Some("chat-a".into());
        same.sender_id = Some(format!("{}:sender-a", source.channel_prefix().unwrap()));
        let mut other_chat = same.clone();
        other_chat.chat_id = Some("chat-b".into());
        let mut other_sender = same.clone();
        other_sender.sender_id = Some(format!("{}:sender-b", source.channel_prefix().unwrap()));
        cases.push((
            json!(&same),
            vec![
                same,
                other_chat,
                other_sender,
                MessageOrigin::desktop_owner(),
            ],
        ));
    }
    cases
}

#[test]
fn review6_c_scopes_survive_append_raw_and_migration() {
    for (raw_origin, callers) in c_scoped_origins() {
        let f = Fixture::new();
        let s = &f.store;
        let main = s.read_current().unwrap().id;
        write_legacy_main(s);
        let original = c_data(s, A, Some(raw_origin), true);
        write(&legacy(s), original.clone());
        assert!(s.migrate_to_main_session().unwrap().is_clean());
        for stage in 0..3 {
            let re = f.reopen();
            for (index, current) in callers.iter().enumerate() {
                c_access(&re, &main, current, index == 0, true);
            }
            if stage == 0 {
                s.update_current_session(&[message("follow")]).unwrap();
            }
            if stage == 1 {
                let mut data = s.read_current().unwrap();
                s.write_legacy_raw_chunk(&main, 1, &data.messages).unwrap();
                data.compress_round = 1;
                data.messages.clear();
                s.write_current(&data).unwrap();
            }
        }
        fs::remove_file(s.session_path().join(UNIFIED_SESSION_MARKER)).unwrap();
        write(&legacy(s), original);
        assert!(s.migrate_to_main_session().unwrap().is_clean());
        assert!(s.read_current().unwrap().messages.is_empty());
        for (index, current) in callers.iter().enumerate() {
            c_access(&f.reopen(), &main, current, index == 0, true);
        }
    }
}

#[test]
fn review6_c_origin_serialization_keeps_raw_fields_and_business_edits() {
    let raw = json!({"source":" APP ","trust":" OWNER ","chat_id":7,"sender_name":" name ",
        "run_id":null,"attachments":[{"id":"a"}],"future":{"v":1}});
    let mut origin = MessageOrigin::from_value(raw.clone());
    assert_eq!(origin.source, crate::session::MessageSource::Desktop);
    assert_eq!(origin.trust, crate::session::TrustLevel::Owner);
    assert_eq!(origin.sender_name.as_deref(), Some("name"));
    assert_eq!(serde_json::to_value(&origin).unwrap(), raw);
    origin.run_id = Some("new-run".into());
    origin.extra.insert("run_status".into(), json!("completed"));
    let mut expected = raw;
    expected["run_id"] = json!("new-run");
    expected["run_status"] = json!("completed");
    assert_eq!(serde_json::to_value(&origin).unwrap(), expected);
    assert_eq!(
        serde_json::to_value(serde_json::from_value::<MessageOrigin>(expected.clone()).unwrap())
            .unwrap(),
        expected
    );
}

#[tokio::test]
async fn review6_c_switch_and_reopen_keep_recall_scope() {
    for (raw_origin, allowed) in [
        (Some(json!({"source":"unknown-old"})), false),
        (Some(json!({"source":"desktop","trust":"unknown"})), false),
        (None, false),
        (Some(json!({"source":"app","trust":"owner"})), true),
    ] {
        let f = Fixture::new();
        let s = &f.store;
        let id = s.read_current().unwrap().id;
        write(&s.current_file(), c_data(s, &id, raw_origin, true));
        s.update_current_session(&[message("follow")]).unwrap();
        let fresh = s.create_session().await.unwrap();
        assert_ne!(fresh.id, id);
        assert_eq!(
            s.recall_tool_record(&id, RecallTarget::Artifact("ref"), RecallAccess::Desktop)
                .is_ok(),
            allowed
        );
        assert!(s
            .recall_tool_record(
                &id,
                RecallTarget::Artifact("ref"),
                RecallAccess::Model(&MessageOrigin::desktop_owner())
            )
            .is_err());
        s.switch_session(&id).await.unwrap();
        c_access(
            &f.reopen(),
            &id,
            &MessageOrigin::desktop_owner(),
            allowed,
            true,
        );
        assert_eq!(
            fs::read_to_string(s.session_path().join("artifacts").join(&id).join("ref.txt"))
                .unwrap(),
            "fixture🙂\r\nend"
        );
    }
}

#[test]
fn review6_c_app_migration_preserves_uncertain_raw_origin() {
    let f = Fixture::new();
    let s = &f.store;
    fs::remove_file(s.current_file()).unwrap();
    let raw = c_data(
        s,
        A,
        Some(json!({"source":"unknown-old","future":true})),
        true,
    );
    write(&s.session_path().join("current/app.json"), raw.clone());
    assert!(s.migrate_to_main_session().unwrap().is_clean());
    c_access(&f.reopen(), A, &MessageOrigin::desktop_owner(), false, true);
    let current: serde_json::Value =
        serde_json::from_slice(&fs::read(s.current_file()).unwrap()).unwrap();
    assert_eq!(current["messages"], raw["messages"]);
}
