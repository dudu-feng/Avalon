use super::*;
mod rolling_tests {
    use super::*;
    use crate::config::SearchMode;
    use crate::tool::memory_tools::search_session_memory;
    use std::fs;
    struct Fixed;
    impl crate::embedding::Embedder for Fixed {
        fn dim(&self) -> usize {
            512
        }
        fn doc_embedding(&self, _: &str) -> Result<Vec<f32>> {
            let mut v = vec![0.; 512];
            v[0] = 1.;
            Ok(v)
        }
        fn query_embedding(&self, t: &str) -> Result<Vec<f32>> {
            self.doc_embedding(t)
        }
        fn batch_doc_embedding(&self, _: &[String]) -> Result<Vec<Vec<f32>>> {
            unreachable!()
        }
    }
    #[tokio::test]
    async fn rolling() {
        for blocked in [false, true] {
            let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let fixture = Fixture::with_config(&provider, |cfg| {
                cfg.session_memory.max_chunks = 2;
                cfg.session_memory.preserve_recent_rounds = 0;
            });
            let cfg = fixture.config.get();
            let (v, m) =
                vector::build(&cfg, EmbedderHandle::from_embedder(Arc::new(Fixed))).unwrap();
            let s = FileSessionStore::new(fixture.config.clone(), fixture.llm.clone(), v);
            let id = fixture.on_disk().id;
            let key = format!("{id}_chunk_1");
            let root = cfg.session_path().join("history").join(&id);
            let chunks = root.join("chunks");
            if blocked {
                fs::write(&chunks, b"obstruction").unwrap();
            }
            let serve = async {
                for text in [
                    json!({"title":"一","summary":["fourmarker"],"tool_outcomes":["fieldmarker"]}),
                    json!({"title":"二","summary":["第二段"]}),
                    json!({"title":"三","summary":["第三段"]}),
                    json!({"overview":["总览"],"durable_facts":[],"threads":[]}),
                ] {
                    let (stream, _) = read_request(&provider).await;
                    let result = json!({"choices":[{"message":{"content":text.to_string()}}]});
                    respond(stream, "200 OK", "application/json", &result.to_string()).await;
                }
            };
            let work = async {
                for n in 1..=3 {
                    s.update_current_session(&[desktop_input(
                        &format!("原文{n}"),
                        "2026-12-28-09:00:00",
                    )])
                    .unwrap();
                    assert!(s.compress_session().await.unwrap());
                }
            };
            tokio::time::timeout(Duration::from_secs(12), async { tokio::join!(work, serve) })
                .await
                .unwrap();
            let d = fixture.on_disk();
            assert_eq!(d.compress_round, 3);
            assert_eq!(d.super_compressed.is_some(), !blocked);
            assert_eq!(d.compressed.len(), if blocked { 3 } else { 2 });
            assert_eq!(s.read_session_raw_messages(&id).unwrap().len(), 3);
            assert_eq!(
                serde_json::to_string(&d).unwrap().contains("fieldmarker"),
                blocked
            );
            assert_eq!(chunks.join("1.json").is_file(), !blocked);
            if !blocked {
                let archived: Value =
                    serde_json::from_slice(&fs::read(chunks.join("1.json")).unwrap()).unwrap();
                assert_eq!(
                    archived,
                    json!({
                        "schema_version":3,"chunk":"1","title":"一","summary":["fourmarker","fieldmarker"],
                        "time_range":"2026-12-28"
                    })
                );
                let stage = d.super_compressed.as_ref().unwrap();
                assert_eq!(stage.merged_from_chunks, ["1"]);
                assert_eq!(stage.schema_version, 3);
            }
            let search = || {
                search_session_memory(
                    &json!({"query":"fourmarker","mode":"keyword"}),
                    m.as_ref(),
                    SearchMode::Keyword,
                    None,
                )
            };
            assert!(search().contains(&key));
            if blocked {
                fs::remove_file(&chunks).unwrap();
            }
            let stats = s.rebuild_index(&|_| {}).unwrap();
            assert_eq!(stats.total_chunks, 3);
            assert!(search().contains(&key));
            println!(
                "R4 rolling blocked={blocked} raw=3 before_hit=true after_hit={} rebuilt={}",
                search().contains(&key),
                stats.total_chunks
            );
        }
    }
}

#[tokio::test]
async fn response_completion() {
    for (reason, content, accepted) in [
        (Some("stop"), "完成的纯文本摘要", true),
        (None, "{\"summary\":[\"旧供应商\"]}", true),
        (Some("length"), "{\"summary\":[\"可解析但截断\"]}", false),
        (Some("content_filter"), "被拦截", false),
    ] {
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let f = Fixture::with_config(&provider, |cfg| {
            cfg.session_memory.preserve_recent_rounds = 0
        });
        f.session
            .update_current_session(&[desktop_input("originalmarker", "t")])
            .unwrap();
        let before = serde_json::to_value(f.on_disk()).unwrap();
        let work = async {
            let result = f.session.compress_session().await;
            assert_eq!(result.is_ok(), accepted);
            if accepted {
                assert_eq!(f.on_disk().compress_round, 1);
            } else {
                assert_eq!(serde_json::to_value(f.on_disk()).unwrap(), before);
            }
        };
        let service = async {
            let (stream, _) = read_request(&provider).await;
            let mut choice = json!({"message":{"content":content}});
            if let Some(reason) = reason {
                choice["finish_reason"] = json!(reason);
            }
            respond(
                stream,
                "200 OK",
                "application/json",
                &json!({"choices":[choice]}).to_string(),
            )
            .await;
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(work, service)
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn stage_truncated() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Fixture::with_config(&provider, |cfg| {
        cfg.session_memory.preserve_recent_rounds = 0;
        cfg.session_memory.max_chunks = 2;
    });
    let service = async {
        for n in 0..4 {
            let (stream, _) = read_request(&provider).await;
            let reason = if n == 3 { "length" } else { "stop" };
            respond(stream,"200 OK","application/json",&json!({"choices":[{"finish_reason":reason,"message":{"content":"{\"summary\":[\"valid\"]}"}}]}).to_string()).await;
        }
    };
    let work = async {
        for _ in 0..3 {
            f.session
                .update_current_session(&[desktop_input("original", "t")])
                .unwrap();
            assert!(f.session.compress_session().await.unwrap());
        }
        assert_eq!(f.on_disk().compress_round, 3);
        assert_eq!(f.on_disk().compressed.len(), 3);
        assert!(f.on_disk().super_compressed.is_none());
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(work, service)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn incomplete_stage_keeps_previous_stage_and_recent_chunks() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::with_config(&provider, |cfg| {
        cfg.session_memory.preserve_recent_rounds = 0;
        cfg.session_memory.max_chunks = 1;
    });
    let service = async {
        for text in [
            json!({"title":"一","summary":["开始"]}),
            json!({"title":"二","summary":["继续"]}),
            json!({"overview":["旧主线"],"durable_facts":[],"threads":[{"topic":"事项","state":"跟进"}]}),
            json!({"title":"三","summary":["近期"]}),
            json!({"overview":["缺少线索数组"],"durable_facts":[]}),
        ] {
            let (stream, _) = read_request(&provider).await;
            let result = json!({"choices":[{"message":{"content":text.to_string()}}]});
            respond(stream, "200 OK", "application/json", &result.to_string()).await;
        }
    };
    let work = async {
        for n in 1..=3 {
            fixture
                .session
                .update_current_session(&[desktop_input(
                    &format!("原文{n}"),
                    "2026-12-28-09:00:00",
                )])
                .unwrap();
            assert!(fixture.session.compress_session().await.unwrap());
        }
        let data = fixture.on_disk();
        let stage = data.super_compressed.unwrap();
        assert_eq!(stage.chunk, "merged_1_1");
        assert_eq!(stage.overview, ["旧主线"]);
        assert_eq!(stage.threads[0].state, "跟进");
        assert_eq!(data.compress_round, 3);
        assert_eq!(
            data.compressed
                .iter()
                .map(|c| c.chunk.as_str())
                .collect::<Vec<_>>(),
            ["2", "3"]
        );
        let path = fixture
            .config
            .get()
            .session_path()
            .join("history")
            .join(data.id);
        assert!(!path.join("chunks/2.json").exists());
        assert!(!path.join("raw/merged_1_2.json").exists());
    };
    tokio::time::timeout(Duration::from_secs(12), async {
        tokio::join!(work, service)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn review4_truncated() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::with_config(&provider, |cfg| {
        cfg.session_memory.preserve_recent_rounds = 0
    });
    fixture
        .session
        .update_current_session(&[desktop_input("originalmarker", "t")])
        .unwrap();
    let tools = FixtureTools::default();
    let (_stop, mut cancel) = watch::channel(false);
    let serve = async {
        let (stream, q) = read_request(&provider).await;
        assert!(q["messages"].to_string().contains("originalmarker"));
        let result = json!({"choices":[{"finish_reason":"length","message":{"content":"{\"summary\":[\"truncatedmarker"}}]});
        respond(stream, "200 OK", "application/json", &result.to_string()).await;
        let (stream, request) = read_request(&provider).await;
        assert_eq!(request["stream"], true);
        let msgs = request["messages"].to_string();
        assert!(!msgs.contains("truncatedmarker"));
        assert!(msgs.contains("originalmarker"));
        respond_sse(stream, json!({"content":"ok"}), "stop").await;
    };
    let run = async {
        assert!(fixture.session.compress_session().await.is_err());
        let d = fixture.on_disk();
        assert_eq!(d.messages.len(), 1);
        assert_eq!(d.compress_round, 0);
        assert!(d.compressed.is_empty());
        assert!(!fixture
            .config
            .get()
            .session_path()
            .join("history")
            .join(&d.id)
            .join("raw/1.json")
            .exists());
        assert_eq!(
            fixture
                .session
                .read_session_raw_messages(&d.id)
                .unwrap()
                .len(),
            1
        );
        fixture.run(&tools, &mut cancel, |_| {}).await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, serve) })
        .await
        .unwrap();
}
