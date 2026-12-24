use super::*;
use serde_json::json;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "avalon-storage-dream-{:032x}",
            rand::random::<u128>()
        ));
        fs::create_dir_all(root.join("current")).unwrap();
        fs::create_dir_all(root.join("history/s/raw")).unwrap();
        let f = Self(root);
        f.index(2, "相同的合成测试记忆");
        f.raw(1, "s", "1", "SAME_RECORD");
        f.raw(2, "s", "2", "SECOND_RECORD");
        f
    }
    fn index(&self, round: usize, text: &str) {
        let mut data = SessionData::new_active("s".into());
        data.compress_round = round;
        for n in 1..=2 {
            data.compressed
                .push(serde_json::from_value(json!({"chunk":n,"summary":[text]})).unwrap());
        }
        fs::write(
            self.0.join("current/main.json"),
            serde_json::to_vec(&data).unwrap(),
        )
        .unwrap();
    }
    fn raw(&self, n: u64, id: &str, chunk: &str, marker: &str) {
        fs::write(
            self.0.join(format!("history/s/raw/{n}.json")),
            serde_json::to_vec(&json!({
                "kind":"messages","session_id":id,"chunk":chunk,
                "messages":[{"role":"user","time":"t","content":marker}]
            }))
            .unwrap(),
        )
        .unwrap();
    }
    fn item(&self) -> Item {
        snapshot(&self.0).unwrap().remove(0)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn storage_dream_evidence_accepts_owned_envelope_and_legacy_array() {
    let f = Fixture::new();
    let item = f.item();
    assert!(item.evidence(&f.0).unwrap().contains("SAME_RECORD"));
    fs::write(
        f.0.join("history/s/raw/1.json"),
        br#"[{"role":"user","time":"t","content":"LEGACY_RECORD"}]"#,
    )
    .unwrap();
    assert!(item.evidence(&f.0).unwrap().contains("LEGACY_RECORD"));
}

#[test]
fn storage_dream_rejects_wrong_envelope_before_exposing_evidence() {
    let f = Fixture::new();
    let item = f.item();
    for (id, n) in [("other-session", "1"), ("s", "99")] {
        f.raw(1, id, n, "UNRELATED_RECORD");
        assert!(
            item.evidence(&f.0).is_err(),
            "mismatched evidence must never reach a model request"
        );
    }
}

#[test]
fn storage_dream_rejects_changed_version_missing_and_uncommitted_chunks() {
    let f = Fixture::new();
    let item = f.item();
    f.index(2, "改变后的摘要");
    assert!(item.evidence(&f.0).is_err());
    f.index(2, "相同的合成测试记忆");
    fs::remove_file(f.0.join("history/s/raw/2.json")).unwrap();
    assert!(item.evidence(&f.0).is_err());
    f.raw(2, "s", "2", "SECOND_RECORD");
    f.index(1, "相同的合成测试记忆");
    assert!(snapshot(&f.0).is_err());
}

#[test]
fn storage_dream_rejects_archive_directory_mismatch_and_oversized_raw() {
    let f = Fixture::new();
    let mut data = SessionData::new_active("wrong-session".into());
    data.status = SessionStatus::Archived;
    data.compress_round = 1;
    data.compressed
        .push(serde_json::from_value(json!({"chunk":1,"summary":["FOREIGN_SUMMARY"]})).unwrap());
    fs::create_dir_all(f.0.join("history/other")).unwrap();
    fs::write(
        f.0.join("history/other/index.json"),
        serde_json::to_vec(&data).unwrap(),
    )
    .unwrap();
    assert!(!snapshot(&f.0)
        .unwrap_or_default()
        .iter()
        .any(|i| i.text.contains("FOREIGN_SUMMARY")));
    fs::remove_dir_all(f.0.join("history/other")).unwrap();
    let item = f.item();
    let file = fs::OpenOptions::new()
        .write(true)
        .open(f.0.join("history/s/raw/1.json"))
        .unwrap();
    file.set_len(8 * 1024 * 1024 + 1).unwrap();
    assert!(item.evidence(&f.0).is_err());
}

#[tokio::test]
async fn storage_dream_loopback_blocks_unowned_evidence_and_stale_candidates() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let f = Fixture::new();
    let items = snapshot(&f.0).unwrap();
    let pairs = candidates(&items);
    assert!(!pairs.is_empty());
    let (a, b) = pairs[0];
    for mode in ["owned", "wrong-session", "stale"] {
        f.index(2, "相同的合成测试记忆");
        f.raw(
            1,
            if mode == "wrong-session" {
                "other-session"
            } else {
                "s"
            },
            "1",
            "EVIDENCE_MARKER",
        );
        if mode == "stale" {
            f.index(2, "STALE_CANDIDATE_MARKER");
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = crate::config::default_config();
        cfg.models[0].url = format!("http://{}", listener.local_addr().unwrap());
        let client = crate::llm::LlmClient::new(
            reqwest::Client::builder().no_proxy().build().unwrap(),
            cfg.models[0].clone(),
            cfg.llm,
        );
        let work = super::super::analyze(&client, &f.0, [&items[a], &items[b]]);
        tokio::pin!(work);
        let mut seen = Vec::new();
        let server = async {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(socket);
                let mut line = String::new();
                let mut length = 0;
                reader.read_line(&mut line).await.unwrap();
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':') {
                        if key.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse::<usize>().unwrap();
                        }
                    }
                }
                assert!(length < 256 * 1024);
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).await.unwrap();
                seen.push(serde_json::from_slice::<serde_json::Value>(&bytes).unwrap());
                let (name, args) = if seen.len() == 1 {
                    // Pair order is deterministic but select the member backed by raw block 1.
                    let selected = if items[a].raw[0] == 1 { "A" } else { "B" };
                    ("read_memory_evidence", json!({"item": selected}))
                } else {
                    (
                        "keep_memories_separate",
                        json!({"reason":"synthetic control"}),
                    )
                };
                let delta = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call","type":"function","function":{"name":name,"arguments":args.to_string()}}]},"finish_reason":"tool_calls"}]});
                let payload = format!("data: {delta}\n\ndata: [DONE]\n\n");
                let mut socket = reader.into_inner();
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",payload.len()).as_bytes()).await.unwrap();
            }
        };
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! { result = &mut work => result, _ = server => unreachable!() }
        })
        .await
        .unwrap();
        match mode {
            "owned" => {
                assert!(result.is_ok());
                assert_eq!(seen.len(), 2);
                assert!(!seen[0].to_string().contains("EVIDENCE_MARKER"));
                assert!(seen[1]["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| m["role"] == "tool"
                        && m["content"].as_str().unwrap().contains("EVIDENCE_MARKER")));
            }
            "wrong-session" => {
                assert!(result.is_err());
                assert_eq!(seen.len(), 1);
            }
            _ => {
                assert!(result.is_err());
                assert!(seen.is_empty());
            }
        }
        assert!(
            load(&f.0).unwrap().is_empty(),
            "failed/analysis-only groups cannot publish folds"
        );
    }
}

#[tokio::test]
async fn storage_dream_cancel_during_request_preserves_decision_ledger() {
    struct NoIndex;
    impl crate::vector::MemoryIndex for NoIndex {
        fn search(
            &self,
            _: &str,
            _: crate::config::SearchMode,
            _: usize,
            _: &str,
        ) -> Result<Vec<MemoryHit>> {
            panic!("cancelled work must not verify or fold")
        }
        fn get(&self, _: &str) -> Result<Option<crate::vector::MemoryDoc>> {
            panic!("cancelled work must not read index")
        }
        fn rebuild(&self) -> Result<crate::vector::RebuildStats> {
            panic!("dream must not rebuild index")
        }
    }
    let f = Fixture::new();
    save(&f.0, &[]).unwrap();
    let original = fs::read(ledger(&f.0)).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = crate::config::default_config();
    cfg.models[0].url = format!("http://{}", listener.local_addr().unwrap());
    let client = crate::llm::LlmClient::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        cfg.models[0].clone(),
        cfg.llm,
    );
    let worker = super::super::WorkerState::default();
    let (tx, mut rx) = tokio::sync::watch::channel(false);
    let run = async {
        tokio::select! {
            biased;
            _ = rx.changed() => Ok(()),
            result = super::super::process(&f.0, "synthetic", "cancelled", client, &worker, &NoIndex) => result,
        }
    };
    let cancel = async {
        let (socket, _) = listener.accept().await.unwrap();
        tx.send(true).unwrap();
        socket
    };
    let (result, socket) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(run, cancel)
    })
    .await
    .unwrap();
    result.unwrap();
    drop(socket);
    assert_eq!(fs::read(ledger(&f.0)).unwrap(), original);
    assert_eq!(worker.lock().unwrap().progress.folded, 0);
}
