use super::*;
use crate::session::store::RawChunkContent;

fn fixture(turns: Value) -> Value {
    json!({"id":"main_case","status":"active","title":"测试","compress_round":0,"compressed":[],"super_compressed":null,"turns":turns,"stats":SessionStats::default()})
}

fn user() -> Value {
    json!({"role":"user","time":"t","content":"你好"})
}

#[test]
fn wecom_turns_round_trip_and_reject_missing_or_foreign_bot_scope() {
    let turn = json!({"turn_id":"w1","source":"wecom","bot_id":"bot-a","chat_type":"single",
        "chat_id":"user","sender_id":"user","is_owner":true,"messages":[user()]});
    let original = fixture(json!([turn.clone()]));
    let session = decode_session(original.clone()).unwrap();
    let Message::User { meta: Some(origin), .. } = &session.messages[0] else { panic!("缺少用户来源"); };
    assert_eq!(origin.bot_id.as_deref(), Some("bot-a"));
    let response_origin = origin.clone();
    assert_eq!(encode_session(&session).unwrap(), original);
    let raw = encode_raw(&session.messages).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&raw).unwrap(), json!([turn.clone()]));
    assert_eq!(upgrade_raw(&json!([turn.clone()]), "main_case", 1).unwrap(), json!([turn.clone()]));
    for field in ["bot_id", "chat_type", "chat_id", "sender_id"] {
        let mut invalid = turn.clone();
        invalid.as_object_mut().unwrap().remove(field);
        assert!(decode_session(fixture(json!([invalid]))).is_err(), "缺少 {field}");
    }
    for (field, value) in [("bot_id", ""), ("chat_type", "p2p"), ("chat_id", "another-user")] {
        let mut invalid = turn.clone();
        invalid[field] = json!(value);
        assert!(decode_session(fixture(json!([invalid]))).is_err());
    }
    for source in ["desktop", "task", "feishu", "qq"] {
        let mut invalid = turn.clone();
        invalid["source"] = json!(source);
        assert!(decode_session(fixture(json!([invalid]))).is_err());
    }
    let mut messages = session.messages;
    let mut response_origin = response_origin;
    response_origin.bot_id = Some("bot-b".into());
    messages.push(Message::Assistant {
        time: "t".into(), content: "答复".into(), reasoning_content: None, tool_calls: None,
        token_usage: Default::default(), model: String::new(), origin: Some(response_origin),
    });
    assert!(encode_raw(&messages).is_err(), "轮内机器人范围不能变化");
}

#[test]
fn wecom_recall_requires_each_scope_component_and_same_trust() {
    let current = MessageOrigin::from_value(json!({"source":"wecom","trust":"owner","bot_id":"bot",
        "chat_type":"single","chat_id":"user","sender_id":"user"}));
    assert!(crate::session::recall_origin_matches(&current, &current));
    for field in ["bot_id", "chat_type", "chat_id", "sender_id", "trust", "source"] {
        let mut invalid = serde_json::to_value(&current).unwrap();
        invalid[field] = json!("other");
        assert!(!crate::session::recall_origin_matches(&current, &MessageOrigin::from_value(invalid)));
    }
    let mut missing = current.clone();
    missing.bot_id = None;
    assert!(!crate::session::recall_origin_matches(&missing, &missing));
    assert!(super::super::recall::identifiable_source(&serde_json::to_value(&current).unwrap()));
    assert!(!super::super::recall::identifiable_source(&json!({"source":"wecom","sender_id":"user"})));
    assert!(!super::super::recall::identifiable_source(&json!({"source":"desktop","bot_id":"bot"})));
    assert!(serde_json::to_value(MessageOrigin::desktop_owner()).unwrap().get("bot_id").is_none());
    let opaque = json!({"source":"wecom","trust":"owner","bot_id":"bot", "chat_type":"single",
        "chat_id":"qq:user:opaque","sender_id":"qq:user:opaque"});
    assert!(super::super::recall::identifiable_source(&opaque));
    let opaque = MessageOrigin::from_value(opaque);
    assert_eq!(opaque.platform_sender(), Some("qq:user:opaque"));
    assert!(crate::session::recall_origin_matches(&opaque, &opaque));
}

#[test]
fn four_sources_round_trip_without_foreign_fields() {
    let mut qq = user();
    qq["meta"] = json!({"message_id":"qq1","msg_idx":"REFIDX_1","attachments":[{"path":"image/a.png","observation":"内容"}]});
    let mut fs = user();
    fs["meta"] = json!({"message_id":"om_1"});
    let turns = json!([
        {"turn_id":"r1","source":"desktop","messages":[user()]},
        {"turn_id":"r2","source":"task","task_id":"job","status":"stopped","messages":[user()]},
        {"turn_id":"r3","source":"feishu","chat_id":"group","chat_type":"group","sender_id":"abc","is_owner":false,"messages":[fs]},
        {"turn_id":"r4","source":"qq","chat_id":"person","chat_type":"c2c","sender_id":"abc","is_owner":true,"messages":[qq]}
    ]);
    let original = fixture(turns.clone());
    let session = decode_session(original.clone()).unwrap();
    assert_eq!(encode_session(&session).unwrap(), original);
    let raw = encode_raw(&session.messages).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&raw).unwrap(), turns);
    let raw: RawChunkContent = serde_json::from_slice(&raw).unwrap();
    assert_eq!(
        encode_raw(&raw.into_messages()).unwrap(),
        encode_raw(&session.messages).unwrap()
    );
    assert_eq!(upgrade_session(&original).unwrap(), original);
    assert_eq!(upgrade_raw(&turns, "main_case", 1).unwrap(), turns);
}

#[test]
fn strict_turn_validation_and_migration() {
    let old = json!([{"role":"user","content":"你好","time":"t","meta":{"source":"qq","sender_id":"qq:u","sender":"qq:u","trust":"external","message_id":"m","chat_id":"c","chat_type":"group","sender_name":"昵称"}}]);
    let legacy = json!({"kind":"messages","session_id":"s","chunk":"1","messages":old});
    let a = upgrade_raw(&old, "s", 1).unwrap();
    assert_eq!(a, upgrade_raw(&legacy, "s", 1).unwrap());
    assert_eq!(a[0]["sender_id"], "u");
    assert_eq!(a[0]["is_owner"], false);
    assert_eq!(a[0]["messages"][0]["meta"], json!({"message_id":"m"}));
    assert!(upgrade_raw(&legacy, "s", 2).is_err());
    assert!(upgrade_raw(&json!([user()]), "s", 1).is_err());
    let mut mixed = fixture(a.clone());
    mixed["messages"] = old;
    assert!(decode_session(mixed).is_err());
    let mut invalid = fixture(a);
    invalid["turns"][0]["task_id"] = json!("cross-scope");
    assert!(decode_session(invalid).is_err());
}

#[test]
fn old_app_inference_stays_within_the_unverified_turn() {
    let id = "app_2026-09-06-10_15_00";
    let mut old = json!([
        {"role":"user","time":"t","content":"附件","meta":{"attachments":[{"path":"image/a.png","observation":"示例"}]}},
        {"role":"assistant","time":"t","content":"","model":"m","tool_calls":[
            {"id":"a","name":"read_file","arguments":{"path":"a"}},
            {"id":"b","name":"read_file","arguments":{"path":"b"}}]},
        {"role":"tool","time":"t","content":"失败","tool_call_id":"b","name":"read_file","success":false,"origin":null},
        {"role":"tool","time":"t","content":"完成","tool_call_id":"a","name":"read_file","success":true,"arguments":{"path":"a"}},
        {"role":"user","time":"t","content":"旧输入","meta":null},
        {"role":"user","time":"t","content":"新输入","meta":{"source":"desktop","trust":"owner","run_id":"new"}}
    ]);
    let turns = upgrade_raw(&old, id, 1).unwrap();
    assert_eq!(turns[0]["messages"][0], old[0]);
    assert_eq!(turns[0]["model"], "m");
    assert_eq!(turns[0]["unverified"], true);
    assert_eq!(turns[1]["unverified"], true);
    assert!(turns[2].get("unverified").is_none());
    let data = decode_session(fixture(turns.clone())).unwrap();
    assert!(
        matches!(&data.messages[2], Message::Tool {success:false, arguments, origin:Some(o), ..}
        if arguments == &json!({"path":"b"}) && o.trust == TrustLevel::Unknown)
    );
    assert!(
        matches!(&data.messages[5], Message::User {meta:Some(o), ..} if o.trust == TrustLevel::Owner)
    );
    assert_eq!(encode_session(&data).unwrap()["turns"], turns);
    for other in ["app_1", "app_2026-13-06-10_15_00", "qq_2026-09-06-10_15_00"] {
        assert!(upgrade_raw(&old, other, 1).is_err());
    }
    assert!(upgrade_raw(&json!([old[0], old[1], old[2]]), id, 1).is_err());
    let mut invalid = turns;
    invalid[0]["source"] = json!("task");
    assert!(upgrade_raw(&invalid, id, 1).is_err());
    old[3]["arguments"] = json!({"path":"other"});
    assert!(upgrade_raw(&old, id, 1).is_err());
    old[3]["arguments"] = json!({"path":"a"});
    old[3]["origin"] = json!({"source":"desktop","trust":"owner","run_id":"recorded"});
    let mixed = upgrade_raw(&old, id, 1).unwrap();
    assert_eq!(mixed[0]["unverified"], true);
    assert_eq!(mixed[0]["turn_id"], "recorded");
    assert!(mixed[2].get("unverified").is_none());
    old[1]["origin"] = json!({"source":"desktop","trust":"owner","run_id":"different"});
    let error = format!("{:#}", upgrade_raw(&old, id, 1).unwrap_err());
    assert!(
        error.contains("run_id") && !error.contains("recorded") && !error.contains("different")
    );
    old[1]["origin"] = Value::Null;
    old[3]["origin"] = Value::Null;
    old[0]["meta"] = json!({"source":"desktop","trust":"owner"});
    assert_eq!(upgrade_raw(&old, id, 1).unwrap()[0]["unverified"], true);
    for meta in [
        json!({"source":"invalid"}),
        json!({"attachments":[],"chat_id":"foreign"}),
        json!({"source":"task","task_id":"job"}),
        json!({"source":"qq","sender_id":"qq:u"}),
        json!({"source":"desktop","trust":"invalid"}),
        json!({"source":"desktop","trust":"external"}),
        json!({"attachments":[{"path":"../x"}]}),
    ] {
        old[0]["meta"] = meta;
        assert!(upgrade_raw(&old, id, 1).is_err());
    }
}

#[test]
fn tool_pairing_usage_and_reasoning_survive_without_replay() {
    let turn = json!({"turn_id":"turn","source":"desktop","status":"completed","model":"m","messages":[
        user(),
        {"role":"assistant","time":"1","content":"","reasoning_content":"仅供回看","tool_calls":[{"id":"a","name":"read_file","arguments":{"path":"a"}},{"id":"b","name":"read_file","arguments":{}}],"token_usage":{"input_tokens":90,"output_tokens":0,"cached_tokens":0}},
        {"role":"tool","time":"2","content":"无法确认","tool_call_id":"b","status":"uncertain"},
        {"role":"tool","time":"3","content":"ok","tool_call_id":"a","status":"success"},
        {"role":"assistant","time":"4","content":"部分完成","token_usage":{"total_tokens":150},"meta":{"delivery":{"message_id":"out","attachments":[{"name":"报告.pdf","id":"file","size":100}]}}}
    ]});
    let value = fixture(json!([turn]));
    let data = decode_session(value.clone()).unwrap();
    assert!(
        matches!(&data.messages[2],Message::Tool{arguments,success:false,..} if arguments==&json!({}))
    );
    assert!(
        matches!(&data.messages[3],Message::Tool{arguments,success:true,..} if arguments==&json!({"path":"a"}))
    );
    assert_eq!(encode_session(&data).unwrap(), value);
    let prompt = crate::session::context::build_history_messages(&data);
    assert!(!json!(prompt).to_string().contains("仅供回看"));
    assert!(!crate::session::compress::build_transcript(&data.messages).contains("仅供回看"));
    let mut corrupt = value;
    corrupt["turns"][0]["messages"][2]["tool_call_id"] = json!("a");
    assert!(decode_session(corrupt).is_err());
}

#[test]
fn attachments_deduplicate_only_verified_paths_and_usage_keeps_reported_zero() {
    let mut o = MessageOrigin::desktop_owner();
    o.run_id = Some("r".into());
    o.extra.insert("attachments".into(),json!([{"path":"image/i.png","mime":"image/png","observation":"说明","observation_model":"m"}]));
    o.extra
        .insert("input_paths".into(), json!(["image/i.png", "d.pdf"]));
    let m = Message::User {
        time: "t".into(),
        content: String::new(),
        meta: Some(o),
    };
    let v: Value = serde_json::from_slice(&encode_raw(&[m]).unwrap()).unwrap();
    assert_eq!(
        v[0]["messages"][0]["meta"],
        json!({"attachments":[{"path":"image/i.png","observation":"说明"},{"path":"d.pdf"}]})
    );
    let usage = crate::llm::client::parse_usage(
        &json!({"prompt_tokens":10,"completion_tokens":0,"total_tokens":10,"prompt_tokens_details":{"cached_tokens":0}}),
    );
    assert!(usage.valid_anchor());
    assert_eq!(
        json!(usage.for_history()),
        json!({"input_tokens":10,"output_tokens":0,"cached_tokens":0})
    );
    assert!(!crate::llm::client::parse_usage(&json!({"prompt_tokens":10})).valid_anchor());
}

#[test]
fn stage_upgrade_keeps_unabridged_evidence() {
    let mut old = fixture(json!([]));
    let long = "长".repeat(1500) + "末尾";
    old["compress_round"] = json!(2);
    old["super_compressed"] = json!({"chunk":"merged_1_2", "merged_from_chunks":["1","2"],
        "summary":[long],"tool_outcomes":["工具结果"],"open_tasks":["继续核对"],"decisions":["保留记录"],
        "keywords":["末尾","继续核对","保留记录","独有旧词"]});
    let upgraded = upgrade_session(&old).unwrap();
    let stage = &upgraded["super_compressed"];
    assert_eq!(
        stage["overview"],
        json!([long, "工具结果", "相关词：独有旧词"])
    );
    assert_eq!(stage["threads"][0]["topic"], "继续核对");
    assert_eq!(stage["durable_facts"], json!(["已决定：保留记录"]));
    assert_eq!(upgrade_session(&upgraded).unwrap(), upgraded);
    let mut unsupported = upgraded;
    unsupported["super_compressed"]["threads"][0]["future"] = json!("保留");
    assert!(upgrade_session(&unsupported).is_err());
}

#[test]
fn legacy_tool_origin_and_arguments_are_verified_before_conversion() {
    let mut old = json!([
        {"role":"user","time":"t","content":"文件","meta":{"source":"task","task_id":"job"}},
        {"role":"assistant","time":"t","content":"","origin":{"source":"task","task_id":"job","run_id":"real"},
        "tool_calls":[{"id":"call","name":"create_reply_file","arguments":{"name":"f.txt","content":"私有正文"}}]},
        {"role":"tool","time":"t","tool_call_id":"call","name":"create_reply_file","success":true,"content":"ok",
        "origin":{"source":"task","task_id":"job"},"arguments":{"name":"f.txt","content":"私有正文"}}
    ]);
    let new = upgrade_raw(&old, "main_case", 1).unwrap();
    assert_eq!(new[0]["turn_id"], "real");
    assert!(!new.to_string().contains("私有正文"));
    assert_eq!(
        new[0]["messages"][1]["tool_calls"][0]["arguments"],
        json!({"name":"f.txt"})
    );
    old[2]["origin"]["task_id"] = json!("other");
    assert!(upgrade_raw(&old, "main_case", 1).is_err());
    old[2]["origin"] = json!({"source":"desktop"});
    assert!(upgrade_raw(&old, "main_case", 1).is_err());
    old[2]["origin"] = Value::Null;
    assert!(upgrade_raw(&old, "main_case", 1).is_err());
}
