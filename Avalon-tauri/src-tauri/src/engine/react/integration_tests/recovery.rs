use super::*;
use crate::session::{RecallAccess, RecallTarget, SessionStatus};

#[tokio::test]
async fn session_recovery_public_failure() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::new(&provider);
    let tools = FixtureTools::default();
    let (_stop, mut cancel) = watch::channel(false);
    let marker = "REVIEW3_PROVIDER_632";
    let service = async {
        let (stream, _) = read_request(&provider).await;
        respond(stream, "500 Internal Server Error", "text/plain", marker).await;
        let (stream, request) = read_request(&provider).await;
        respond_sse(stream, json!({"content":"继续回复"}), "stop").await;
        request
    };
    let run = async {
        let mut events = vec![];
        let error = fixture
            .run(&tools, &mut cancel, |e| events.push(e))
            .await
            .unwrap_err();
        let diagnostic = format!("{error:#}");
        assert!(
            diagnostic.contains("LLM 请求失败（HTTP 500）"),
            "诊断保留请求阶段与状态"
        );
        assert!(
            !diagnostic.contains(marker),
            "完整错误链也不保留任意服务正文"
        );
        assert!(!error.to_string().contains(marker));
        let saved = fixture.session.get_current_session().unwrap();
        let disk = serde_json::to_string(&saved).unwrap();
        assert!(!disk.contains(marker));
        assert!(disk.contains("模型请求失败"));
        assert!(!serde_json::to_string(&events).unwrap().contains(marker));
        assert_failed_reply(&fixture, "", "模型请求失败");
        fixture.run(&tools, &mut cancel, |_| {}).await.unwrap();
    };
    let ((), request) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(run, service)
    })
    .await
    .unwrap();
    let messages = request["messages"].to_string();
    assert!(messages.contains("模型请求失败"));
    assert!(!messages.contains(marker));
}

#[tokio::test]
async fn session_recovery_legacy_failure_projection() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::new(&provider);
    let message: Message = serde_json::from_value(json!({
        "role":"assistant", "time":"t", "content":"部分回复",
        "origin":{"source":"desktop", "run_status":"failed", "run_error":"附件保存失败，本轮登记的附件未发送: REVIEW3_PATH_567"}
    })).unwrap();
    let mut old = fixture.on_disk();
    old.messages = vec![message];
    let path = fixture.config.get().session_path().join("current/main.json");
    std::fs::write(path, serde_json::to_vec(&old).unwrap()).unwrap();
    let disk = fixture.on_disk();
    assert!(
        serde_json::to_string(&disk)
            .unwrap()
            .contains("REVIEW3_PATH_567"),
        "旧文件不批量改写"
    );
    for projection in [
        serde_json::to_string(&build_history_messages(&disk)).unwrap(),
        crate::session::compress::build_transcript(&disk.messages),
    ] {
        assert!(projection.contains("附件未发送") || projection.contains("附件保存失败"));
        assert!(!projection.contains("REVIEW3_PATH_567"));
    }
}

#[cfg(windows)]
fn hold(path: &std::path::Path) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(path)
        .unwrap()
}

fn tool_round() -> Vec<Message> {
    serde_json::from_value(json!([
        desktop_input("A-question", "t"),
        {"role":"assistant","time":"t","content":"","tool_calls":[{"id":"A-call","name":"read_file","arguments":{"path":"A"}}]},
        {"role":"tool","time":"t","tool_call_id":"A-call","name":"read_file","arguments":{"path":"A"},"success":true,"content":"A-result","origin":{"source":"desktop","trust":"owner"}},
        {"role":"assistant","time":"t","content":"A-final","origin":{"source":"desktop","desktop_delivery":{"message_id":"A-file","attachments":[{"name":"report.txt","id":"fileA","size":12}]}}}
    ])).unwrap()
}

#[cfg(windows)]
#[tokio::test]
async fn session_recovery_uncommitted_raw() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::new(&provider);
    let s = &fixture.session;
    let id = fixture.on_disk().id;
    let root = fixture.config.get().session_path();
    let current = root.join("current/main.json");
    let round = tool_round();
    s.update_current_session(&round).unwrap();
    s.update_current_session(&[desktop_input("A-question", "t")]).unwrap();
    let target = || RecallTarget::Arguments {
        tool_call_id: "A-call",
        run_id: None,
    };
    assert!(s
        .recall_tool_record(&id, target(), RecallAccess::Desktop)
        .is_ok());
    let serve = async {
        for _ in 0..2 {
            let (stream, _) = read_request(&provider).await;
            let result = json!({"choices":[{"message":{"content":json!({"title":"T","summary":["测试摘要"]}).to_string()}}]});
            respond(stream, "200 OK", "application/json", &result.to_string()).await;
        }
    };
    let work = async {
        let held = hold(&current);
        assert!(s.compress_session().await.is_err());
        drop(held);
        assert_eq!(fixture.on_disk().compress_round, 0);
        assert!(s
            .load_session_history(&id, None)
            .unwrap()
            .messages
            .is_empty());
        assert_eq!(s.read_session_raw_messages(&id).unwrap().len(), 5);
        assert!(s
            .recall_tool_record(&id, target(), RecallAccess::Desktop)
            .is_ok());
        // 模拟中断留下的额外文件；恢复时必须保全再重试，不覆盖旧内容。
        let raw = root.join("history").join(&id).join("raw/1.json");
        std::fs::write(&raw, b"uncommitted-original").unwrap();
        assert!(s
            .recall_tool_record(&id, target(), RecallAccess::Desktop)
            .is_err());
        assert!(s.compress_session().await.unwrap());
        assert_eq!(s.read_session_raw_messages(&id).unwrap().len(), 5);
        assert!(s
            .recall_tool_record(&id, target(), RecallAccess::Desktop)
            .is_ok());
        let preserved = std::fs::read_dir(raw.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_dir())
            .any(|e| {
                std::fs::read(e.path().join("1.json"))
                    .is_ok_and(|bytes| bytes == b"uncommitted-original")
            });
        assert!(preserved);
        assert_eq!(fixture.on_disk().compress_round, 1);
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(work, serve);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn session_recovery_queued_stop() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::new(&provider);
    let s = &fixture.session;
    let a = fixture.on_disk().id;
    let mut b = SessionData::new_active("main_2024-01-01-10_00_00".into());
    b.status = SessionStatus::Archived;
    b.messages = vec![tool_round()[0].clone()];
    let index = fixture
        .config
        .get()
        .session_path()
        .join("history")
        .join(&b.id)
        .join("index.json");
    std::fs::create_dir_all(index.parent().unwrap()).unwrap();
    std::fs::write(&index, serde_json::to_vec(&b).unwrap()).unwrap();
    s.update_current_session(&tool_round()).unwrap();
    let saved_a = fixture.on_disk().messages;
    assert_eq!(saved_a.len(), 4);
    assert!(matches!(&saved_a[3], Message::Assistant { origin: Some(origin), .. }
        if origin.extra["desktop_delivery"]["attachments"][0]["id"] == "fileA"));
    s.rename_session(&a, "A-title").unwrap();
    s.switch_session(&b.id).await.unwrap();
    s.rename_session(&b.id, "B-title").unwrap();
    let soul = Arc::new(SoulRegistry::new(fixture.root.join("soul")));
    let engine = crate::engine::Engine::new(
        fixture.config.clone(),
        fixture.llm.clone(),
        Arc::new(PromptAssembler::new(soul)),
        Arc::new(FixtureTools::default()),
        s.clone(),
        fixture.usage.clone(),
        Arc::new(VisionService::new(
            fixture.config.clone(),
            fixture.llm.clone(),
            Arc::new(FileStore::new(fixture.root.join("files"))),
            fixture.usage.clone(),
            None,
        )),
        Arc::new(ContactStore::new(fixture.root.join("contacts.json"))),
    );
    let permit = engine.queue.acquire(0).await;
    let mut events = vec![];
    {
        let mut run = std::pin::pin!(engine.run_with_input(
            UserInput::plain("B-stop"),
            RunContext::desktop("test-stop"),
            |e| events.push(e)
        ));
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        engine.stop_chat("test-stop");
        assert!(futures_util::poll!(run.as_mut()).is_pending());
        assert_eq!(engine.pending_count(), 2);
        drop(permit);
        assert!(matches!(run.await.unwrap(), RunOutcome::Stopped));
    }
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, EngineEvent::Stopped))
            .count(),
        1
    );
    assert_eq!(engine.pending_count(), 0);
    let b_messages = fixture.on_disk().messages;
    assert!(serde_json::to_string(&b_messages)
        .unwrap()
        .contains("B-stop"));
    assert!(
        matches!(b_messages.last(),Some(Message::Assistant {origin:Some(origin),..}) if origin.is_stopped())
    );
    let serve = async {
        let (stream, _) = read_request(&provider).await;
        respond(
            stream,
            "500 Internal Server Error",
            "text/plain",
            "compression fixture",
        )
        .await;
    };
    let (restored, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(engine.switch_session(&a), serve)
    })
    .await
    .unwrap();
    let restored = restored.unwrap();
    assert_eq!(restored.title, "A-title");
    assert_eq!(
        serde_json::to_value(&restored.messages).unwrap(),
        serde_json::to_value(saved_a).unwrap()
    );
    let restored_b = engine.switch_session(&b.id).await.unwrap();
    assert_eq!(restored_b.title, "B-title");
    assert_eq!(
        serde_json::to_value(restored_b.messages).unwrap(),
        serde_json::to_value(b_messages).unwrap()
    );
}
