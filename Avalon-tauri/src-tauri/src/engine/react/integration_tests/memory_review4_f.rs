use super::*;

#[tokio::test]
async fn round_end_error_and_stop() {
    for stop in [false, true] {
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let f = Fixture::with_config(&provider, |cfg| {
            cfg.session_memory.preserve_recent_rounds = 0;
            cfg.session_memory.compress_threshold = 1;
        });
        let tools = FixtureTools::default();
        let (stop_tx, mut cancel) = watch::channel(false);
        let mut events = vec![];
        let work = f.run(&tools, &mut cancel, |e| events.push(e));
        let serve = async {
            let (stream, _) = read_request(&provider).await;
            let chunk = json!({"choices":[{"delta":{"content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":20,"completion_tokens":1}});
            respond(
                stream,
                "200 OK",
                "text/event-stream",
                &format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            )
            .await;
            for _ in 0..if stop { 1 } else { 2 } {
                let (stream, q) = read_request(&provider).await;
                assert_eq!(q["stream"], false);
                if stop {
                    stop_tx.send_replace(true);
                    drop(stream);
                    break;
                }
                respond(
                    stream,
                    "500 Internal Server Error",
                    "text/plain",
                    "REVIEW4_BODY_718",
                )
                .await;
            }
        };
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(work, serve) })
                .await
                .unwrap();
        result.unwrap();
        let event = events
            .iter()
            .find(|e| matches!(e, EngineEvent::CompressDone { .. }))
            .unwrap();
        let value = serde_json::to_value(event).unwrap();
        assert_eq!(value["outcome"], if stop { "stopped" } else { "failed" });
        assert_eq!(value["success"], false);
        assert!(!serde_json::to_string(&events)
            .unwrap()
            .contains("REVIEW4_BODY_718"));
        assert_eq!(f.on_disk().compress_round, 0);
        assert_eq!(f.on_disk().messages.len(), 2);
    }
}

#[tokio::test]
async fn manual_compression_keeps_diagnostics_private() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Fixture::with_config(&provider, |cfg| {
        cfg.session_memory.preserve_recent_rounds = 0
    });
    f.session
        .update_current_session(&[history::user_entry("oldmarker", None, "t")])
        .unwrap();
    let work = async {
        let error = f.session.compress_session().await.unwrap_err();
        let diagnostic = format!("{error:#}");
        assert!(diagnostic.contains("LLM 请求失败（HTTP 500）"));
        assert!(!diagnostic.contains("REVIEW4_BODY_718"));
        // 与手动 IPC 使用完全相同的公开映射。
        let public = crate::session::public_compress_error(&error);
        assert!(!public.contains("REVIEW4_BODY_718"));
        assert!(public.contains("原始记录已保留"));
        assert_eq!(f.on_disk().compress_round, 0);
        assert_eq!(f.on_disk().messages.len(), 1);
    };
    let serve = async {
        for _ in 0..2 {
            let (stream, _) = read_request(&provider).await;
            respond(
                stream,
                "500 Internal Server Error",
                "text/plain",
                "REVIEW4_BODY_718",
            )
            .await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(work, serve) })
        .await
        .unwrap();
}
#[tokio::test]
async fn false_success() {
    for preflight in [true, false] {
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fixture = Fixture::with_config(&provider, |cfg| {
            cfg.session_memory.compress_threshold = 1;
        });
        if preflight {
            fixture
                .session
                .update_current_session(&[history::user_entry("原文", None, "t")])
                .unwrap();
        }
        let tools = FixtureTools::default();
        let (_stop, mut cancel) = watch::channel(false);
        let mut events = Vec::new();
        let run = fixture.run(&tools, &mut cancel, |e| events.push(e));
        let service = async {
            let (stream, r) = read_request(&provider).await;
            assert_eq!(r["stream"], true);
            let mut chunk =
                json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]});
            if !preflight {
                chunk["usage"] =
                    json!({"prompt_tokens":20,"completion_tokens":1,"total_tokens":21});
            }
            respond(
                stream,
                "200 OK",
                "text/event-stream",
                &format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            )
            .await;
        };
        let (r, ()) =
            tokio::time::timeout(Duration::from_secs(8), async { tokio::join!(run, service) })
                .await
                .unwrap();
        r.unwrap();
        let n = events
            .iter()
            .filter(|e| matches!(e, EngineEvent::CompressDone { success: true, .. }))
            .count();
        let d = fixture.on_disk();
        println!(
            "R4 preflight={preflight} success_events={n} round={} usage={}",
            d.compress_round, d.stats.last_input_tokens
        );
        assert_eq!(n, 0);
        let end = events
            .iter()
            .find(|e| matches!(e, EngineEvent::CompressDone { .. }))
            .unwrap();
        assert_eq!(serde_json::to_value(end).unwrap()["outcome"], "skipped");
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, EngineEvent::CompressStart))
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, EngineEvent::CompressDone { .. }))
                .count(),
            1
        );
        assert_eq!(d.compress_round, 0);
        assert!(!fixture
            .config
            .get()
            .session_path()
            .join("history")
            .join(d.id)
            .join("raw/1.json")
            .exists());
    }
}
#[tokio::test]
async fn review4_compression_error() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::with_config(&provider, |cfg| {
        cfg.session_memory.preserve_recent_rounds = 0;
        cfg.session_memory.compress_threshold = 1;
    });
    fixture
        .session
        .update_current_session(&[history::user_entry("oldmarker", None, "t")])
        .unwrap();
    let tools = FixtureTools::default();
    let (_stop, mut cancel) = watch::channel(false);
    let mut events = vec![];
    let run = fixture.run(&tools, &mut cancel, |e| events.push(e));
    let serve = async {
        for _ in 0..2 {
            let (stream, q) = read_request(&provider).await;
            assert_eq!(q["stream"], false);
            respond(
                stream,
                "500 Internal Server Error",
                "text/plain",
                "REVIEW4_BODY_718",
            )
            .await;
        }
        let (stream, next) = read_request(&provider).await;
        assert!(next["messages"].to_string().contains("oldmarker"));
        respond_sse(stream, json!({"content":"ok"}), "stop").await;
    };
    let (r, ()) = tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, serve) })
        .await
        .unwrap();
    r.unwrap();
    let event = events
        .iter()
        .find(|e| matches!(e, EngineEvent::CompressDone { success: false, .. }))
        .unwrap();
    let output = serde_json::to_string(event).unwrap();
    println!("R4 error: {output}");
    assert!(!output.contains("REVIEW4_BODY_718"));
    assert!(!serde_json::to_string(&fixture.on_disk())
        .unwrap()
        .contains("REVIEW4_BODY_718"));
}
