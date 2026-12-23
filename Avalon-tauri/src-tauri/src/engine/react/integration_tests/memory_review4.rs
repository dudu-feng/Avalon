use super::*;

#[tokio::test]
async fn legacy_window() {
    for old_round in [0, 2] {
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let f = Fixture::with_config(&provider, |cfg| {
            cfg.session_memory.preserve_recent_rounds = 0
        });
        // 相同正文是合法的两个消息，不按正文去重。
        f.session
            .update_current_session(&[
                history::user_entry("same", None, "t"),
                history::user_entry("same", None, "t"),
            ])
            .unwrap();
        let root = f.config.get().session_path();
        let current = root.join("current/main.json");
        let id = f.on_disk().id;
        let raw = root.join("history").join(&id).join("raw");
        std::fs::create_dir_all(&raw).unwrap();
        for n in 1..=old_round {
            std::fs::write(
                raw.join(format!("{n}.json")),
                serde_json::to_vec(&[history::user_entry("old", None, "t")]).unwrap(),
            )
            .unwrap();
        }
        let mut value = serde_json::to_value(f.on_disk()).unwrap();
        value.as_object_mut().unwrap().remove("compress_round");
        value["legacy_unknown"] = json!("preserved");
        std::fs::write(&current, value.to_string()).unwrap();
        assert_eq!(
            f.session.get_current_session().unwrap().compress_round,
            old_round
        );
        f.session
            .interrupt_after_raw
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let service = async {
            let (stream, _) = read_request(&provider).await;
            respond(
                stream,
                "200 OK",
                "application/json",
                &json!({"choices":[{"message":{"content":"{\"summary\":[\"valid\"]}"}}]})
                    .to_string(),
            )
            .await;
        };
        let work = async {
            assert!(f.session.compress_session().await.is_err());
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(work, service)
        })
        .await
        .unwrap();
        assert!(raw.join(format!("{}.json", old_round + 1)).is_file());
        let saved: Value = serde_json::from_slice(&std::fs::read(&current).unwrap()).unwrap();
        assert_eq!(
            saved["compress_round"],
            json!(old_round),
            "新 raw 发布前必须固化旧轮次"
        );
        assert_eq!(saved["legacy_unknown"], "preserved");
        let cfg = f.config.get();
        let (v, _) = vector::build(&cfg, EmbedderHandle::new(cfg.clone())).unwrap();
        let reopened = FileSessionStore::new(f.config.clone(), f.llm.clone(), v);
        reopened.init_session().unwrap();
        assert_eq!(
            reopened.read_session_raw_messages(&id).unwrap().len(),
            old_round + 2
        );
    }
}
