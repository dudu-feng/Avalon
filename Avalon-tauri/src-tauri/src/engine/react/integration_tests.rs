use std::{path::PathBuf, sync::Arc};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::Notify,
};

use super::*;
use crate::{
    config::default_config, embedding::EmbedderHandle, file::FileStore, session::FileSessionStore,
    soul::SoulRegistry, vector,
};

struct Fixture {
    config: ConfigStore,
    llm: LlmState,
    prompt: PromptAssembler,
    session: Arc<FileSessionStore>,
    usage: Arc<UsageStore>,
    vision: VisionService,
    contacts: ContactStore,
    root: PathBuf,
}

impl Fixture {
    fn new(provider: &TcpListener) -> Self {
        Self::with_config(provider, |_| {})
    }

    fn with_config(
        provider: &TcpListener,
        customize: impl FnOnce(&mut crate::config::AppConfig),
    ) -> Self {
        let root =
            std::env::temp_dir().join(format!("avalon-react-{:032x}", rand::random::<u128>()));
        std::fs::create_dir(&root).unwrap();
        let mut cfg = default_config();
        cfg.paths.data_root = root.clone();
        cfg.paths.file_root = root.join("files");
        cfg.config_path = root.join("Avalon-config.toml");
        cfg.tool_execution.parallel_enabled = true;
        cfg.tool_execution.max_parallel = 2;
        cfg.models[0].url = format!("http://{}", provider.local_addr().unwrap());
        cfg.models[0].key = "fixture".into();
        cfg.active_model = cfg.models[0].name.clone();
        customize(&mut cfg);

        let config = ConfigStore::from_config(cfg.clone());
        let llm = LlmState::new(5);
        let (vector, _) = vector::build(&cfg, EmbedderHandle::new(cfg.clone())).unwrap();
        let session = FileSessionStore::new(config.clone(), llm.clone(), vector);
        session.init_session().unwrap();
        let soul = Arc::new(SoulRegistry::new(root.join("soul")));
        soul.init().unwrap();
        let usage = Arc::new(UsageStore::new(root.join("usage.json")));
        let vision = VisionService::new(
            config.clone(),
            llm.clone(),
            Arc::new(FileStore::new(cfg.paths.file_root)),
            usage.clone(),
            None,
        );
        let contacts = ContactStore::new(root.join("contacts.json"));
        Self {
            config,
            llm,
            prompt: PromptAssembler::new(soul),
            session: Arc::new(session),
            usage,
            vision,
            contacts,
            root,
        }
    }

    async fn run(
        &self,
        tools: &dyn ToolRegistry,
        cancel: &mut watch::Receiver<bool>,
        mut on_event: impl FnMut(EngineEvent) + Send,
    ) -> Result<RunOutcome> {
        run_loop(
            UserInput::plain("fixture question"),
            &RunContext::desktop("fixture"),
            &self.config,
            &self.llm,
            &self.prompt,
            tools,
            self.session.as_ref(),
            &self.usage,
            &self.vision,
            &self.contacts,
            cancel,
            &mut on_event,
        )
        .await
    }

    fn on_disk(&self) -> SessionData {
        let path = self.config.get().session_path().join("current/main.json");
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[derive(Default)]
struct FixtureTools {
    finish_slow: Notify,
    large_result: Option<&'static str>,
}

#[async_trait::async_trait]
impl ToolRegistry for FixtureTools {
    fn get_tools_schema(&self, _: &ToolContext) -> Vec<Value> {
        vec![json!({"type": "function", "function": {"name": "read_file"}})]
    }

    async fn invoke_tool_result(
        &self,
        _: &ToolContext,
        _: &str,
        args: &Value,
    ) -> Result<String, String> {
        match args["path"].as_str() {
            Some("slow") => {
                self.finish_slow.notified().await;
                Ok("slow result".into())
            }
            Some("fast") => Ok("fast result".into()),
            Some("large") => Ok(self.large_result.unwrap().repeat(4_096)),
            other => panic!("unexpected invocation: {other:?}"),
        }
    }
}

async fn read_request(listener: &TcpListener) -> (TcpStream, Value) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    assert_eq!(line.trim_end(), "POST /chat/completions HTTP/1.1");
    let mut length = None;
    loop {
        line.clear();
        assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse().unwrap());
            }
        }
    }
    let mut body = vec![0; length.unwrap()];
    stream.read_exact(&mut body).await.unwrap();
    (stream.into_inner(), serde_json::from_slice(&body).unwrap())
}

async fn respond(mut stream: TcpStream, status: &str, mime: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
    stream.shutdown().await.unwrap();
}

async fn serve_tool_calls(provider: &TcpListener, ids: &[&str]) {
    let (stream, request) = read_request(provider).await;
    assert_eq!(request["stream"], true);
    let calls: Vec<_> = ids
        .iter()
        .enumerate()
        .map(|(index, id)| {
            json!({"index": index, "id": id, "type": "function", "function": {
                "name": "read_file", "arguments": json!({"path": id}).to_string()
            }})
        })
        .collect();
    respond_sse(stream, json!({"tool_calls": calls}), "tool_calls").await;
}

async fn respond_sse(stream: TcpStream, delta: Value, finish_reason: &str) {
    let chunk = json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}]});
    respond(
        stream,
        "200 OK",
        "text/event-stream",
        &format!("data: {chunk}\n\ndata: [DONE]\n\n"),
    )
    .await;
}

fn assert_batch(messages: &[Message], expected: &[(&str, ToolExecutionStatus)]) {
    assert_eq!(messages.len(), 2 + expected.len());
    assert!(matches!(&messages[0], Message::User { content, .. } if content == "fixture question"));
    let Message::Assistant {
        tool_calls: Some(calls),
        ..
    } = &messages[1]
    else {
        panic!("expected assistant tool calls");
    };
    assert_eq!(calls.len(), expected.len());
    for ((call, message), &(id, expected_status)) in calls.iter().zip(&messages[2..]).zip(expected)
    {
        assert_eq!(call.id, id);
        assert!(
            matches!(message, Message::Tool { tool_call_id, status: Some(status), .. }
            if tool_call_id == id && *status == expected_status)
        );
    }
}

#[tokio::test]
async fn tool_batch_is_on_disk_in_model_order_before_failed_second_request() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::new(&provider);
    let tools = FixtureTools::default();
    let (_stop, mut cancel) = watch::channel(false);
    let mut completions = Vec::new();
    let run = fixture.run(&tools, &mut cancel, |event| {
        if let EngineEvent::ToolResult { id, .. } = event {
            if id == "fast" {
                tools.finish_slow.notify_one();
            }
            completions.push(id);
        }
    });
    let expected = [
        ("slow", ToolExecutionStatus::Success),
        ("fast", ToolExecutionStatus::Success),
    ];
    let mock_provider = async {
        serve_tool_calls(&provider, &["slow", "fast"]).await;
        let (stream, request) = read_request(&provider).await;
        assert_batch(&fixture.on_disk().messages, &expected);
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages[messages.len() - 3]["tool_calls"][0]["id"], "slow");
        assert_eq!(messages[messages.len() - 2]["tool_call_id"], "slow");
        assert_eq!(messages[messages.len() - 1]["tool_call_id"], "fast");
        respond(
            stream,
            "500 Internal Server Error",
            "text/plain",
            "fixture provider failure",
        )
        .await;
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(run, mock_provider)
    })
    .await
    .expect("ReAct fixture timed out");
    let Err(error) = result else {
        panic!("expected second request to fail");
    };
    assert!(error.to_string().contains("fixture provider failure"));
    assert_eq!(completions, ["fast", "slow"]);
    assert_batch(&fixture.on_disk().messages, &expected);
}

#[tokio::test]
async fn stopping_a_tool_batch_persists_paired_results_without_another_request() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::new(&provider);
    let tools = FixtureTools::default();
    let (stop, mut cancel) = watch::channel(false);
    let mut rounds = 0;
    let run = fixture.run(&tools, &mut cancel, |event| match event {
        EngineEvent::RoundStart => rounds += 1,
        EngineEvent::ToolResult { id, .. } if id == "fast" => {
            stop.send(true).unwrap();
            tools.finish_slow.notify_one();
        }
        _ => {}
    });
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            run,
            serve_tool_calls(&provider, &["slow", "fast", "unstarted"])
        )
    })
    .await
    .expect("ReAct stop fixture timed out");
    assert!(matches!(result.unwrap(), RunOutcome::Stopped));
    assert_eq!(rounds, 1);
    let data = fixture.on_disk();
    let (stopped_marker, batch) = data.messages.split_last().unwrap();
    assert_batch(
        batch,
        &[
            ("slow", ToolExecutionStatus::Success),
            ("fast", ToolExecutionStatus::Success),
            ("unstarted", ToolExecutionStatus::Cancelled),
        ],
    );
    assert!(
        matches!(stopped_marker, Message::Assistant { origin: Some(origin), .. }
        if origin.extra.get("run_status") == Some(&json!("stopped")))
    );
}

#[tokio::test]
async fn request_preflight_compresses_only_history_and_rebuilds_the_tool_tail_once() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::with_config(&provider, |cfg| {
        cfg.models[0].context_window = Some(16_000);
        cfg.models[0].max_output_tokens = Some(512);
        cfg.session_memory.safety_margin_ratio = 0.0;
        cfg.session_memory.compress_threshold = 0;
        cfg.session_memory.compress_trigger_ratio = 1.0;
        cfg.session_memory.preserve_recent_rounds = 0;
    });
    let old_input = "x".repeat(28_000);
    fixture
        .session
        .update_current_session(&[history::user_entry(&old_input, None, "")])
        .unwrap();
    let tools = FixtureTools::default();
    let (_stop, mut cancel) = watch::channel(false);
    let run = fixture.run(&tools, &mut cancel, |_| {});
    let mock_provider = async {
        let (stream, request) = read_request(&provider).await;
        assert_eq!(request["stream"], true);
        let args = json!({"path": "fast", "padding": "y".repeat(24_500)}).to_string();
        respond_sse(
            stream,
            json!({"tool_calls": [{"index": 0, "id": "fast", "type": "function",
            "function": {"name": "read_file", "arguments": args}}]}),
            "tool_calls",
        )
        .await;

        let (stream, request) = read_request(&provider).await;
        assert_eq!(request["stream"], false);
        let input = request["messages"][1]["content"].as_str().unwrap();
        assert!(input.contains(&old_input[..100]));
        assert!(!input.contains("fixture question"));
        let summary = json!({"choices": [{"message": {"content":
            json!({"title": "Earlier history", "summary": ["Original round"]}).to_string()
        }}]});
        respond(stream, "200 OK", "application/json", &summary.to_string()).await;

        let (stream, request) = read_request(&provider).await;
        assert_eq!(request["stream"], true);
        let messages = request["messages"].as_array().unwrap();
        let roles: Vec<_> = messages
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["system", "system", "user", "assistant", "tool"]);
        assert_eq!(messages.last().unwrap()["tool_call_id"], "fast");
        let disk = fixture.on_disk();
        assert_eq!(disk.compress_round, 1);
        assert_batch(&disk.messages, &[("fast", ToolExecutionStatus::Success)]);
        respond_sse(stream, json!({"content": "answer"}), "stop").await;
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(run, mock_provider)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap(), RunOutcome::Completed);
    assert_eq!(fixture.on_disk().messages.len(), 4);
}

#[tokio::test]
async fn reused_provider_call_ids_keep_separate_tool_artifacts() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::new(&provider);
    for payload in ["a", "b"] {
        let tools = FixtureTools {
            large_result: Some(payload),
            ..FixtureTools::default()
        };
        let (_stop, mut cancel) = watch::channel(false);
        let mock_provider = async {
            serve_tool_calls(&provider, &["large"]).await;
            let (stream, _) = read_request(&provider).await;
            respond_sse(stream, json!({"content": "done"}), "stop").await;
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(fixture.run(&tools, &mut cancel, |_| {}), mock_provider)
        })
        .await
        .expect("ReAct artifact fixture timed out");
        assert!(matches!(result.unwrap(), RunOutcome::Completed));
    }

    let session = fixture.on_disk();
    let refs: Vec<_> = session
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::Tool {
                tool_call_id,
                artifact,
                ..
            } => {
                assert_eq!(tool_call_id, "large");
                Some(
                    artifact
                        .as_ref()
                        .expect("large output should have an artifact"),
                )
            }
            _ => None,
        })
        .collect();
    assert_eq!(refs.len(), 2);
    assert_ne!(refs[0].id, refs[1].id);
    for (artifact, payload) in refs.into_iter().zip(["a", "b"]) {
        let full = fixture
            .session
            .read_tool_artifact(&artifact.id, 0, 4_096)
            .unwrap();
        assert_eq!(full.content, payload.repeat(4_096));
    }
}

#[tokio::test]
async fn batch_observation_preserves_model_projection_and_persisted_order() {
    let mut projections = Vec::new();
    for mode in [
        crate::config::ToolContextMode::Observe,
        crate::config::ToolContextMode::Off,
    ] {
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fixture =
            Fixture::with_config(&provider, |cfg| cfg.session_memory.tool_context_mode = mode);
        let tools = FixtureTools::default();
        let (_stop, mut cancel) = watch::channel(false);
        let run = fixture.run(&tools, &mut cancel, |event| {
            if matches!(event, EngineEvent::ToolResult { id, .. } if id == "fast") {
                tools.finish_slow.notify_one();
            }
        });
        let mock_provider = async {
            serve_tool_calls(&provider, &["slow", "fast"]).await;
            let (stream, request) = read_request(&provider).await;
            let messages = request["messages"].as_array().unwrap();
            // 比较本轮工具链。用户消息含实际时间戳。
            projections.push(messages[messages.len() - 3..].to_vec());
            assert_batch(
                &fixture.on_disk().messages,
                &[
                    ("slow", ToolExecutionStatus::Success),
                    ("fast", ToolExecutionStatus::Success),
                ],
            );
            respond_sse(stream, json!({"content": "answer"}), "stop").await;
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(run, mock_provider)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap(), RunOutcome::Completed);
    }
    assert_eq!(projections[0], projections[1]);
}

#[tokio::test]
async fn verified_file_duplicate_preserves_preview_and_replays_until_artifact_is_missing() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::with_config(&provider, |cfg| {
        cfg.session_memory.tool_context_mode = ToolContextMode::Auto;
        cfg.tools.workspace_roots = Some(vec![cfg.paths.data_root.display().to_string()]);
    });
    let path = fixture.root.join("source.txt");
    let original = "完整文件正文\n".repeat(1_000);
    std::fs::write(&path, &original).unwrap();
    let tools = crate::tool::ToolSet::new()
        .with_config(fixture.config.clone())
        .with_session(fixture.session.clone());
    let (_stop, mut cancel) = watch::channel(false);
    let mut event_results = Vec::new();
    let mut projection = String::new();
    let run = fixture.run(&tools, &mut cancel, |event| {
        if let EngineEvent::ToolResult { id, result, .. } = event {
            event_results.push((id, result));
        }
    });
    let mock = async {
        let (stream, first) = read_request(&provider).await;
        assert!(first["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "read_tool_result"));
        let arguments = json!({"file_path": path}).to_string();
        let calls = ["first", "repeat"].into_iter().enumerate().map(|(index, id)| json!({
            "index": index, "id": id, "type": "function", "function": {"name": "read_file", "arguments": arguments}
        })).collect::<Vec<_>>();
        respond_sse(stream, json!({"tool_calls": calls}), "tool_calls").await;
        let (stream, second) = read_request(&provider).await;
        let baseline = first["messages"].as_array().unwrap();
        let sent = second["messages"].as_array().unwrap();
        assert_eq!(&sent[..baseline.len()], baseline);
        assert_eq!(sent[sent.len() - 2]["tool_call_id"], "first");
        assert_eq!(sent[sent.len() - 1]["tool_call_id"], "repeat");
        projection = sent[sent.len() - 1]["content"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(projection.contains("相同文件快照"));
        respond_sse(stream, json!({"content": "ok"}), "stop").await;
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, mock) })
            .await
            .unwrap();
    assert_eq!(result.unwrap(), RunOutcome::Completed);
    let saved = fixture.on_disk();
    let Message::Tool {
        artifact: Some(reference),
        model_projection: Some(persisted),
        content,
        ..
    } = &saved.messages[3]
    else {
        panic!("missing persisted projection and preview");
    };
    assert_eq!(&projection, persisted);
    assert_eq!(event_results.len(), 2);
    assert_eq!(event_results[1], ("repeat".into(), content.clone()));
    assert!(estimate_message_tokens(&json!(projection)) < estimate_message_tokens(&json!(content)));
    assert_eq!(
        fixture
            .session
            .read_tool_artifact(&reference.id, 0, 20_000)
            .unwrap()
            .content,
        original
    );

    for available in [true, false] {
        if !available {
            let artifact_path = fixture
                .config
                .get()
                .session_path()
                .join("artifacts")
                .join(&saved.id)
                .join(format!("{}.txt", reference.id));
            std::fs::remove_file(artifact_path).unwrap();
        }
        let run = fixture.run(&tools, &mut cancel, |_| {});
        let mock = async {
            let (stream, request) = read_request(&provider).await;
            let tool = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|message| message["tool_call_id"] == "repeat")
                .unwrap()["content"]
                .as_str()
                .unwrap();
            if available {
                assert_eq!(tool, projection);
            } else {
                let suffix = format!("\n\n[完整结果: artifact:{}]", reference.id);
                assert_eq!(tool, content.strip_suffix(&suffix).unwrap());
            }
            respond_sse(stream, json!({"content": "ok"}), "stop").await;
        };
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, mock) })
                .await
                .unwrap();
        assert_eq!(result.unwrap(), RunOutcome::Completed);
    }
}
