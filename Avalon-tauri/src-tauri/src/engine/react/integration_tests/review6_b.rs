use super::*;
use crate::tool::registry::ToolSet;

fn ctx(contacts: &ContactStore, source: MessageSource, id: &str) -> ToolContext {
    let mut origin = MessageOrigin::new(source, TrustLevel::Unknown);
    origin.sender_id = Some(id.into());
    origin.chat_id = Some("private".into());
    origin.chat_type = Some(
        if source == MessageSource::Qq {
            "c2c"
        } else {
            "p2p"
        }
        .into(),
    );
    ToolContext::from_origin(&resolve_origin(Some(origin), contacts))
}
#[tokio::test]
async fn revoke_blocks_regular_scheduled_and_sending_tools() {
    for (source, channel, old, new) in [
        (MessageSource::Qq, "qq", "old", "new"),
        (MessageSource::Feishu, "feishu", "ou_old", "ou_new"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let f = Fixture::new(&listener);
        let contacts = Arc::new(ContactStore::new(f.root.join("channel.json")));
        contacts.set_owner(channel, old, "").unwrap();
        let tools = ToolSet::new()
            .with_config(f.config.clone())
            .with_contacts(contacts.clone())
            .with_session(f.session.clone());
        let active = ctx(&contacts, source, old);
        let path = f.config.get().workspace_path().join("sample.txt");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "original").unwrap();
        tools
            .invoke_tool_result(&active, "read_file", &json!({"file_path":path}))
            .await
            .unwrap();
        contacts.set_owner(channel, new, "").unwrap();
        let (_stop, cancel) = watch::channel(false);
        for name in [
            "list_session_history",
            "read_session_history",
            "read_tool_result",
            "read_file",
            "write_file",
            "delete_file",
            "create_skill",
            "create_scheduled_task",
            "qq_send_to",
            "feishu_send_to",
        ] {
            let error = tools
                .invoke_tool_result(
                    &active,
                    name,
                    &json!({"file_path":path,"content":"changed"}),
                )
                .await
                .unwrap_err();
            assert!(error.starts_with("权限不足"), "{name}: {error}");
        }
        for name in ["read_file", "get_directory_contents"] {
            let result = tools
                .invoke_scheduled_observed(
                    &active,
                    name,
                    &json!({"file_path":path,"directory_path":path.parent()}),
                    &cancel,
                    None,
                )
                .await
                .unwrap();
            assert!(result.result.unwrap_err().starts_with("权限不足"));
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
        assert!(!ctx(&contacts, source, old).is_owner);
        assert!(tools.get_tools_schema(&active).is_empty());
        let mut group = active.clone();
        group.recall_origin.as_mut().unwrap().chat_type = Some("group".into());
        assert!(tools
            .invoke_tool_result(
                &group,
                "write_file",
                &json!({"file_path":path,"content":"changed"})
            )
            .await
            .unwrap_err()
            .starts_with("权限不足"));
        tools
            .invoke_tool_result(
                &ctx(&contacts, source, new),
                "list_session_history",
                &json!({}),
            )
            .await
            .unwrap();
    }
}
#[tokio::test]
async fn history_allowlist_never_offers_private_history() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Fixture::new(&listener);
    let t = ToolSet::new()
        .with_config(f.config.clone())
        .with_session(f.session.clone());
    let guest = ctx(&f.contacts, MessageSource::Qq, "guest");
    for allow in [false, true, false] {
        let mut cfg = f.config.get();
        cfg.tools.non_owner_allowlist = if allow {
            vec!["list_session_history".into(), "read_session_history".into()]
        } else {
            vec![]
        };
        f.config.save(cfg).unwrap();
        for name in ["list_session_history", "read_session_history"] {
            assert!(!tool_offered(&t.get_tools_schema(&guest), name));
            assert!(t
                .invoke_tool_result(&guest, name, &json!({}))
                .await
                .unwrap_err()
                .starts_with("权限不足"));
            t.invoke_tool_result(&ToolContext::owner_desktop(), name, &json!({}))
                .await
                .unwrap();
        }
    }
}
#[tokio::test]
async fn late_model_response_cannot_use_revoked_identity() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Fixture::new(&listener);
    let contacts = Arc::new(ContactStore::new(f.root.join("channel.json")));
    contacts.set_owner("feishu", "ou_old", "").unwrap();
    let tools = ToolSet::new()
        .with_config(f.config.clone())
        .with_contacts(contacts.clone())
        .with_session(f.session.clone());
    let context = RunContext::new(
        "revoked",
        ctx(&contacts, MessageSource::Feishu, "ou_old")
            .recall_origin
            .unwrap(),
        crate::engine::ReplyTarget::None,
    );
    let (_stop, mut cancel) = watch::channel(false);
    let mut event = |_| {};
    let run = run_loop(
        UserInput::plain("sample"),
        &context,
        &f.config,
        &f.llm,
        &f.prompt,
        &tools,
        f.session.as_ref(),
        &f.usage,
        &f.vision,
        &contacts,
        &f.history_projection,
        &mut cancel,
        &mut event,
    );
    let server = async {
        let (socket, _) = read_request(&listener).await;
        contacts.set_owner("feishu", "ou_new", "").unwrap();
        respond_sse(
            socket,
            json!({"tool_calls":[sse_tool_call(0,"call","list_session_history",json!({}))]}),
            "tool_calls",
        )
        .await;
        let (socket, request) = read_request(&listener).await;
        assert!(
            request["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap()
                .starts_with("权限不足")
        );
        respond_sse(socket, json!({"content":"done"}), "stop").await;
    };
    let (result, _) = tokio::time::timeout(std::time::Duration::from_secs(8), async {
        tokio::join!(run, server)
    })
    .await
    .unwrap();
    result.unwrap();
}

#[test]
fn queued_read_rechecks_owner_after_blocking_queue() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let f = Fixture::new(&listener);
        let contacts = Arc::new(ContactStore::new(f.root.join("channel.json")));
        contacts.set_owner("qq", "old", "").unwrap();
        let active = ctx(&contacts, MessageSource::Qq, "old");
        let tools = ToolSet::new()
            .with_config(f.config.clone())
            .with_contacts(contacts.clone());
        let path = f.config.get().workspace_path().join("queued.txt");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "private").unwrap();
        let (release, gate) = std::sync::mpsc::channel();
        let (started, ready) = tokio::sync::oneshot::channel();
        let occupied = tokio::task::spawn_blocking(move || {
            started.send(()).unwrap();
            gate.recv().unwrap();
        });
        ready.await.unwrap();
        let (_stop, cancel) = watch::channel(false);
        let args = json!({"file_path":path});
        let invocation = tools.invoke_scheduled(&active, "read_file", &args, &cancel, None);
        tokio::pin!(invocation);
        assert!(futures_util::poll!(&mut invocation).is_pending());
        contacts.set_owner("qq", "new", "").unwrap();
        release.send(()).unwrap();
        assert!(invocation
            .await
            .unwrap()
            .result
            .unwrap_err()
            .starts_with("权限不足"));
        occupied.await.unwrap();
    });
}

#[tokio::test]
async fn skill_download_rechecks_before_publish() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Fixture::new(&listener);
    let contacts = Arc::new(ContactStore::new(f.root.join("channel.json")));
    contacts.set_owner("qq", "old", "").unwrap();
    let registry = Arc::new(crate::skill::SkillRegistry::new(f.root.join("skills")));
    let tools = ToolSet::new()
        .with_contacts(contacts.clone())
        .with_skill(registry.clone());
    let active = ctx(&contacts, MessageSource::Qq, "old");
    let url = format!("http://{}/sample.md", listener.local_addr().unwrap());
    let args = json!({"url":url,"name":"sample"});
    let run = tools.invoke_tool_result(&active, "install_skill", &args);
    let service = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("GET /sample.md "));
        loop {
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            if line == "\r\n" {
                break;
            }
        }
        let socket = reader.into_inner();
        contacts.set_owner("qq", "new", "").unwrap();
        let text = "---\nname: sample\ndescription: fixture\n---\ncontent";
        use tokio::io::AsyncWriteExt;
        let mut socket = socket;
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    };
    let (result, _) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(run, service)
    })
    .await
    .unwrap();
    assert!(result.unwrap_err().starts_with("权限不足"));
    assert!(!f.root.join("skills/sample").exists());
}
