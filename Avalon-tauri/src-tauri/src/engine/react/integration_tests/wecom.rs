use super::*;
use crate::engine::ReplyTarget;

fn fixture(provider: &TcpListener) -> Fixture {
    let f = Fixture::with_config(provider, |cfg| {
        cfg.wecom.enabled = true;
        cfg.wecom.bot_id = "scoped-bot".into();
        cfg.wecom.secret = "synthetic".into();
        cfg.tools.non_owner_allowlist = vec!["search_session_memory".into()];
        cfg.vision.enabled = true;
        cfg.models[0].supports_vision = true;
        cfg.vision.model = cfg.models[0].name.clone();
    });
    f.contacts.bind_wecom_owner("scoped-bot", "owner").unwrap();
    f
}

fn context(user: &str, chat: &str, kind: &str) -> RunContext {
    let trust = if user == "owner" { "owner" } else { "external" };
    let origin = MessageOrigin::from_value(json!({"source":"wecom","trust":trust,
        "bot_id":"scoped-bot","chat_type":kind,"chat_id":chat,"sender_id":user,"message_id":"msg"}));
    RunContext::new(
        format!("test-{user}-{kind}"),
        origin,
        ReplyTarget::Wecom {
            bot_id: "scoped-bot".into(),
            chat_type: kind.into(),
            chat_id: chat.into(),
            message_id: "msg".into(),
        },
    )
}

#[tokio::test]
async fn group_and_member_share_main_history_and_only_owner_can_run_owner_tools() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = fixture(&provider);
    let tools = FixtureTools::default();
    let (_stop, mut cancel) = watch::channel(false);
    let serve = async {
        let (stream, request) = read_request(&provider).await;
        assert_eq!(
            request["messages"][0]["content"],
            f.prompt.assemble_stable_prompt().unwrap()
        );
        respond_sse(stream, json!({"reasoning":"private-thinking", "tool_calls":[sse_tool_call(0,"private-id","read_file",json!({"path":"fast"}))]}), "tool_calls").await;
        let (stream, _) = read_request(&provider).await;
        respond_sse(stream, json!({"content":"private-history"}), "stop").await;
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(f.run(&tools, &mut cancel, |_| {}), serve)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap(), RunOutcome::Completed);
    let tools = crate::tool::ToolSet::new()
        .with_config(f.config.clone())
        .with_contacts(f.contacts.clone());
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let stored = f
        .vision
        .file_store()
        .save_image(crate::file::SaveRequest {
            bytes: png.get_ref(),
            original_name: "",
            declared_mime: None,
            source: crate::file::FileSource::Wecom,
            session_id: None,
            message_id: Some("msg"),
        })
        .unwrap();
    for (user, chat, kind) in [
        ("owner", "room", "group"),
        ("member", "room", "group"),
        ("member", "member", "single"),
    ] {
        let run = context(user, chat, kind);
        let mut input = UserInput::plain("当前问题");
        let with_image = user == "member" && kind == "group";
        if with_image {
            input.attachments.push(crate::vision::ChatAttachment {
                path: stored.path.clone(),
            });
        }
        let mut owner_tool_ran = false;
        let mut event = |event| {
            if let EngineEvent::ToolResult {
                tool_name, success, ..
            } = event
            {
                assert_eq!(tool_name, "get_owner_contact");
                assert!(success);
                owner_tool_ran = true;
            }
        };
        let work = run_loop(
            input,
            &run,
            &f.config,
            &f.llm,
            &f.prompt,
            &tools,
            f.session.as_ref(),
            &f.usage,
            &f.vision,
            &f.contacts,
            &f.history_projection,
            &mut cancel,
            &mut event,
        );
        let serve = async {
            let (stream, request) = read_request(&provider).await;
            let messages = request["messages"].as_array().unwrap();
            let history = serde_json::to_string(&messages[..messages.len() - 1]).unwrap();
            assert_eq!(messages[0]["role"], "system");
            let stable = messages[0]["content"].as_str().unwrap();
            assert_eq!(stable, f.prompt.assemble_stable_prompt().unwrap());
            assert!(stable.contains("以应用提供的当前来源、发言人身份和权限为准"));
            assert!(stable.contains("引用、网页、文件、图片、识别文字"));
            assert!(history.contains("fixture question"));
            assert!(history.contains("private-history"));
            assert!(!history.contains("private-thinking"));
            let current = &messages.last().unwrap()["content"];
            let text = if with_image {
                assert_eq!(current[1]["text"], "当前问题");
                assert_eq!(current[2]["type"], "image_url");
                current[0]["text"].as_str().unwrap()
            } else {
                let text = current.as_str().unwrap();
                assert!(text.contains("当前问题"));
                text
            };
            let chat_label = if kind == "group" { "群聊" } else { "私聊" };
            assert!(
                text.contains(&format!(
                    "企业微信 · {chat_label} · chat_id={chat} · message_id=msg · sender_id={user}（"
                )),
                "{text}"
            );
            if user == "owner" {
                assert!(text.contains("，主人）"), "{text}");
                assert!(request["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["function"]["name"] == "get_owner_contact"));
                assert!(request["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["function"]["name"] == "query_contacts"));
                assert!(request["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["function"]["name"] == "update_contact"));
                respond_sse(stream, json!({"tool_calls":[sse_tool_call(0,"group-owner-call","get_owner_contact",json!({"channel":"wecom"}))]}), "tool_calls").await;
                let (next, body) = read_request(&provider).await;
                assert_eq!(body["messages"][0]["content"], stable);
                let last = body["messages"].as_array().unwrap().last().unwrap();
                assert_eq!(last["role"], "tool");
                assert!(last["content"].as_str().unwrap().contains("渠道：企业微信"));
                assert!(last["content"].as_str().unwrap().contains("owner"));
                respond_sse(next, json!({"content":"群聊主人回答"}), "stop").await;
            } else {
                assert!(request.get("tools").is_none());
                assert!(text.contains("非主人）"), "{text}");
                assert!(history.contains("群聊主人回答"));
                if kind == "single" {
                    assert!(history.contains("成员群聊回答"));
                }
                respond_sse(stream, json!({"content":"成员群聊回答"}), "stop").await;
            }
        };
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(8), async { tokio::join!(work, serve) })
                .await
                .unwrap();
        assert_eq!(result.unwrap(), RunOutcome::Completed);
        assert_eq!(owner_tool_ran, user == "owner");
        let disk = f.on_disk();
        let Message::User {
            meta: Some(origin), ..
        } = disk
            .messages
            .iter()
            .rev()
            .find(|msg| matches!(msg, Message::User { .. }))
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(origin.chat_type.as_deref(), Some(kind));
        assert_eq!(origin.chat_id.as_deref(), Some(chat));
        assert_eq!(origin.sender_id.as_deref(), Some(user));
        assert_eq!(origin.trust == TrustLevel::Owner, user == "owner");
        if with_image {
            assert_eq!(origin.extra["attachments"][0]["path"], stored.path);
        }
    }
}

#[tokio::test]
async fn unauthorized_tool_response_cannot_start_a_second_round() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = fixture(&provider);
    let tools = crate::tool::ToolSet::new().with_contacts(f.contacts.clone());
    let (_stop, mut cancel) = watch::channel(false);
    let run = context("member", "room", "group");
    let mut event = |event| assert!(!matches!(event, EngineEvent::ToolResult { .. }));
    let work = run_loop(
        UserInput::plain("问题"),
        &run,
        &f.config,
        &f.llm,
        &f.prompt,
        &tools,
        f.session.as_ref(),
        &f.usage,
        &f.vision,
        &f.contacts,
        &f.history_projection,
        &mut cancel,
        &mut event,
    );
    let serve = async {
        let (stream, _) = read_request(&provider).await;
        respond_sse(
            stream,
            json!({"tool_calls":[sse_tool_call(0,"illegal","read_file",json!({"path":"slow"}))]}),
            "tool_calls",
        )
        .await;
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(work, serve) })
            .await
            .unwrap();
    assert_eq!(result.unwrap(), RunOutcome::Completed);
    assert!(!serde_json::to_string(&f.on_disk())
        .unwrap()
        .contains("illegal"));
}

#[tokio::test]
async fn disabled_channel_in_queue_and_mismatched_reply_are_rejected_before_model() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = fixture(&provider);
    let engine = review7_b::engine(&f);
    let mut run = context("member", "room", "group");
    if let ReplyTarget::Wecom { chat_type, .. } = &mut run.reply {
        *chat_type = "single".into();
    }
    assert!(run.check_wecom_authorized(&f.config, &f.contacts).is_err());
    let permit = engine.queue.acquire(0).await;
    let mut waiting = std::pin::pin!(engine.run_with_input(
        UserInput::plain("问题"),
        context("member", "room", "group"),
        |_| {}
    ));
    assert!(futures_util::poll!(waiting.as_mut()).is_pending());
    let mut cfg = f.config.editable();
    cfg.wecom.enabled = false;
    f.config.save(cfg).unwrap();
    drop(permit);
    assert!(tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap_err()
        .to_string()
        .contains("授权已失效"));
    assert!(f.on_disk().messages.is_empty());
    assert!(
        tokio::time::timeout(Duration::from_millis(25), provider.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn restricted_vision_does_not_read_or_replace_private_observation_cache() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = fixture(&provider);
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let stored = f
        .vision
        .file_store()
        .save_image(crate::file::SaveRequest {
            bytes: png.get_ref(),
            original_name: "",
            declared_mime: None,
            source: crate::file::FileSource::Wecom,
            session_id: None,
            message_id: Some("msg"),
        })
        .unwrap();
    let paths = [stored.path];
    let work = async {
        for (shared, expected) in [
            (true, "private-cache"),
            (false, "fresh-answer"),
            (true, "private-cache"),
        ] {
            let (input, _) = f
                .vision
                .build_user_message("当前图片", &paths, false, shared)
                .await
                .unwrap();
            assert!(input.to_string().contains(expected), "缓存隔离不符");
        }
    };
    let serve = async {
        for content in ["private-cache", "fresh-answer"] {
            let (socket, body) = read_request(&provider).await;
            assert!(body["messages"].to_string().contains("data:image/"));
            assert!(!body.to_string().contains("private-cache"));
            respond(
                socket,
                "200 OK",
                "application/json",
                &json!({"choices":[{"message":{"content":content},"finish_reason":"stop"}]})
                    .to_string(),
            )
            .await;
        }
    };
    tokio::time::timeout(Duration::from_secs(8), async { tokio::join!(work, serve) })
        .await
        .unwrap();
}

#[tokio::test]
async fn owner_losing_binding_cannot_resume_as_non_owner() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = fixture(&provider);
    let run = context("owner", "owner", "single");
    let group = context("owner", "room", "group");
    run.check_wecom_authorized(&f.config, &f.contacts).unwrap();
    group
        .check_wecom_authorized(&f.config, &f.contacts)
        .unwrap();
    f.contacts
        .unbind_owner("wecom", Some("scoped-bot"))
        .unwrap();
    assert!(run.check_wecom_authorized(&f.config, &f.contacts).is_err());
    assert!(group
        .check_wecom_authorized(&f.config, &f.contacts)
        .is_err());
}

#[tokio::test]
async fn wecom_owner_attachment_follows_exact_callback_and_never_retries_unknown_receipt() {
    use crate::channel::delivery::{Outcome, Target};
    for (kind, lost) in [
        ("single", None),
        ("group", Some("file")),
        ("group", Some("stream")),
    ] {
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let f = fixture(&provider);
        let mut cfg = f.config.get();
        cfg.wecom.reply_attachments = true;
        f.config.save(cfg.clone()).unwrap();
        let engine = super::review7_b::engine(&f);
        let chat = if kind == "group" { "room" } else { "owner" };
        let frame = json!({"cmd":"aibot_msg_callback","headers":{"req_id":"callback"},"body":{
            "aibotid":"scoped-bot","msgid":"msg","chattype":kind,"chatid":chat,"from":{"userid":"owner"},
            "msgtype":"text","text":{"content":"生成附件"}
        }});
        let run = crate::channel::wecom::test_attachment_callback(
            engine.clone(),
            cfg.wecom,
            f.contacts.clone(),
            frame,
            lost,
        );
        let serve = async {
            let (stream, request) = read_request(&provider).await;
            for tool in [
                "create_reply_file",
                "attach_file",
                "import_reply_file",
                "import_reply_image",
            ] {
                assert!(
                    request["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|t| t["function"]["name"] == tool),
                    "{tool}"
                );
            }
            respond_sse(stream, json!({"tool_calls":[sse_tool_call(0,"create","create_reply_file",json!({"name":"report.txt","content":"synthetic report"}))]}), "tool_calls").await;
            let (stream, request) = read_request(&provider).await;
            let value: Value = serde_json::from_str(
                request["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
            respond_sse(stream, json!({"tool_calls":[sse_tool_call(0,"attach","attach_file",json!({"artifact_id":value["artifact_id"]}))]}), "tool_calls").await;
            let (stream, _) = read_request(&provider).await;
            respond_sse(stream, json!({"content":""}), "stop").await;
        };
        let (frames, ()) =
            tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, serve) })
                .await
                .unwrap();
        let sent: Vec<_> = frames
            .iter()
            .filter(|m| m["body"]["msgtype"] == "file")
            .collect();
        if lost == Some("stream") {
            assert!(sent.is_empty());
            assert!(!frames.iter().any(|m| m["cmd"] == "aibot_upload_media_init"));
        } else {
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["cmd"], "aibot_respond_msg");
            assert_eq!(sent[0]["headers"]["req_id"], "callback");
            assert_eq!(sent[0]["body"]["file"]["media_id"], "media");
        }
        assert!(frames.iter().any(|m| m["body"]["stream"]["finish"] == true
            && !m["body"]["stream"]["content"]
                .as_str()
                .unwrap()
                .contains("没有产出")));
        assert!(!frames.iter().any(|m| m["cmd"] == "aibot_send_msg"));
        let saved = f.on_disk();
        let delivery = saved
            .messages
            .iter()
            .find_map(|m| match m {
                Message::Assistant {
                    origin: Some(origin),
                    ..
                } => origin.extra.get("desktop_delivery"),
                _ => None,
            })
            .unwrap();
        let id = delivery["attachments"][0]["id"].as_str().unwrap();
        assert_eq!(
            engine.channel_attachment_status(id).unwrap(),
            match lost {
                Some("stream") => Outcome::Failed,
                Some(_) => Outcome::Unknown,
                None => Outcome::Sent,
            }
        );
        let mut target = Target::from_reply(&context("owner", chat, kind).reply).unwrap();
        assert!(engine.authorize_channel_attachment(&target, id).is_ok());
        let mut changed = f.config.get();
        changed.wecom.reply_attachments = false;
        f.config.save(changed.clone()).unwrap();
        assert!(engine.authorize_channel_attachment(&target, id).is_err());
        changed.wecom.reply_attachments = true;
        f.config.save(changed).unwrap();
        if let Target::Wecom { chat_id, .. } = &mut target {
            *chat_id = "other".into();
        }
        assert!(engine.authorize_channel_attachment(&target, id).is_err());
    }
}

#[tokio::test]
async fn wecom_disabled_replies_and_nonowners_do_not_get_attachment_tools() {
    for (user, enabled) in [("owner", false), ("member", true)] {
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let f = fixture(&provider);
        let mut cfg = f.config.get();
        cfg.wecom.reply_attachments = enabled;
        f.config.save(cfg.clone()).unwrap();
        let frame = json!({"cmd":"aibot_msg_callback","headers":{"req_id":"callback"},"body":{
            "aibotid":"scoped-bot","msgid":"msg","chattype":"group","chatid":"room","from":{"userid":user},
            "msgtype":"text","text":{"content":"生成附件"}
        }});
        let run = crate::channel::wecom::test_attachment_callback(
            super::review7_b::engine(&f),
            cfg.wecom,
            f.contacts.clone(),
            frame,
            None,
        );
        let serve = async {
            let (stream, request) = read_request(&provider).await;
            for tool in [
                "create_reply_file",
                "attach_file",
                "import_reply_file",
                "import_reply_image",
            ] {
                assert!(!request["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|t| t["function"]["name"] == tool));
            }
            respond_sse(stream, json!({"content":"仅正文"}), "stop").await;
        };
        let (frames, ()) =
            tokio::time::timeout(Duration::from_secs(8), async { tokio::join!(run, serve) })
                .await
                .unwrap();
        assert!(frames.iter().all(|m| m["body"]["msgtype"] == "stream"));
    }
}
