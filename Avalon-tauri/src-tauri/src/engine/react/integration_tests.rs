mod gateway;
mod memory_review4;
mod memory_review4_b;
mod memory_review4_e;
mod memory_review4_f;
mod recovery;
mod review6_b;
mod review6_d;
mod review6_f;
mod review6_f_admission;
mod review7_b;
mod review7_b_network;
mod review7_c;
mod review7_d;
mod review7_e;
mod review7_f;
mod wecom;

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

#[tokio::test]
async fn wecom_local_model_tools_preserve_scoped_history_and_cross_bot_recall_is_denied() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Fixture::with_config(&provider, |cfg| {
        cfg.wecom.enabled = true;
        cfg.wecom.bot_id = "synthetic-bot".into();
        cfg.wecom.secret = "synthetic-secret-marker".into();
    });
    f.contacts
        .bind_wecom_owner("synthetic-bot", "user")
        .unwrap();
    let origin = MessageOrigin::from_value(
        json!({"source":"wecom","trust":"owner","bot_id":"synthetic-bot",
        "chat_type":"single","chat_id":"user","sender_id":"user","message_id":"msg"}),
    );
    let run = RunContext::new(
        "wecom-local",
        origin.clone(),
        super::super::ReplyTarget::Wecom {
            bot_id: "synthetic-bot".into(),
            chat_type: "single".into(),
            chat_id: "user".into(),
            message_id: "msg".into(),
        },
    );
    let tools = FixtureTools::default();
    let (_stop, mut cancel) = watch::channel(false);
    let mut done = None;
    let mut thoughts = Vec::new();
    let mut event = |event| match event {
        EngineEvent::ThoughtDelta { delta } => thoughts.push(delta),
        EngineEvent::Done { result, .. } => done = Some(result.message),
        _ => {}
    };
    let work = run_loop(
        UserInput::plain("合成问题"),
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
        for (delta, finish) in [
            (
                json!({"reasoning":"合成首段思考", "tool_calls":[sse_tool_call(0,"first","read_file",json!({"path":"fast"}))]}),
                "tool_calls",
            ),
            (
                json!({"content":"第二段", "tool_calls":[sse_tool_call(0,"second","read_file",json!({"path":"fast"}))]}),
                "tool_calls",
            ),
            (json!({"content":"最终正文"}), "stop"),
        ] {
            let (stream, request) = read_request(&provider).await;
            let wire = request.to_string();
            assert!(!wire.contains("合成首段思考"));
            for private in ["req_id", "stream_id", "synthetic-secret-marker"] {
                assert!(!wire.contains(private), "模型请求不能包含渠道私有字段");
            }
            respond_sse(stream, delta, finish).await;
        }
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(work, serve) })
            .await
            .unwrap();
    assert_eq!(result.unwrap(), RunOutcome::Completed);
    assert_eq!(done.as_deref(), Some("第二段最终正文"));
    assert_eq!(thoughts, ["合成首段思考"]);
    let disk = f.on_disk();
    assert_eq!(disk.messages.len(), 6);
    assert!(matches!(&disk.messages[1], Message::Assistant {
        reasoning_content: Some(text), content, tool_calls: Some(_), ..
    } if text == "合成首段思考" && content.is_empty()));
    let turn_wire =
        std::fs::read_to_string(f.config.get().session_path().join("current/main.json")).unwrap();
    assert!(
        !turn_wire.contains("req_id")
            && !turn_wire.contains("stream_id")
            && !turn_wire.contains("synthetic-secret-marker")
    );
    let target = || crate::session::RecallTarget::Arguments {
        tool_call_id: "first",
        run_id: Some("wecom-local"),
    };
    assert_eq!(
        f.session
            .recall_tool_record(
                &disk.id,
                target(),
                crate::session::RecallAccess::Model(&origin)
            )
            .unwrap(),
        r#"{"path":"fast"}"#
    );
    let mut other = origin;
    other.bot_id = Some("other-bot".into());
    assert!(f
        .session
        .recall_tool_record(
            &disk.id,
            target(),
            crate::session::RecallAccess::Model(&other)
        )
        .is_err());
}

#[tokio::test]
async fn wecom_queued_revocation_rejects_without_model_calls_or_downgraded_history() {
    for cancel in [false, true] {
        for revoke in ["unbind", "switch_bot", "disable"] {
            let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let f = Fixture::with_config(&provider, |cfg| {
                cfg.wecom.enabled = true;
                cfg.wecom.bot_id = "synthetic-bot".into();
                cfg.wecom.secret = "fixture".into();
            });
            f.contacts
                .bind_wecom_owner("synthetic-bot", "user")
                .unwrap();
            let engine = review7_b::engine(&f);
            let origin = MessageOrigin::from_value(json!({"source":"wecom","trust":"owner",
                "bot_id":"synthetic-bot","chat_type":"single","chat_id":"user","sender_id":"user","message_id":"msg"}));
            let run = RunContext::new(
                "wecom-revoked",
                origin,
                super::super::ReplyTarget::Wecom {
                    bot_id: "synthetic-bot".into(),
                    chat_type: "single".into(),
                    chat_id: "user".into(),
                    message_id: "msg".into(),
                },
            );
            let permit = engine.queue.acquire(0).await;
            let mut waiting = std::pin::pin!(engine.run_with_input(
                UserInput::plain("合成输入"),
                run.clone(),
                |_| {}
            ));
            assert!(futures_util::poll!(waiting.as_mut()).is_pending());
            if cancel {
                engine.stop_chat(&run.run_id);
                assert!(futures_util::poll!(waiting.as_mut()).is_pending());
            }
            match revoke {
                "unbind" => f.contacts.unbind_wecom_owner().unwrap(),
                _ => {
                    let mut next = f.config.editable();
                    if revoke == "switch_bot" {
                        next.wecom.bot_id = "other-bot".into();
                    } else {
                        next.wecom.enabled = false;
                    }
                    f.config.save(next).unwrap();
                }
            }
            drop(permit);
            let error = tokio::time::timeout(Duration::from_secs(2), waiting)
                .await
                .unwrap()
                .unwrap_err();
            assert!(
                error.to_string().contains("授权已失效"),
                "{revoke}: {error}"
            );
            assert!(f.on_disk().messages.is_empty());
            assert!(
                tokio::time::timeout(Duration::from_millis(25), provider.accept())
                    .await
                    .is_err()
            );
            assert!(engine.active_runs().is_empty());
            assert_eq!(engine.pending_count(), 0);
        }
    }
}

#[tokio::test]
async fn review8_desktop_expected_session_is_checked_after_both_queue_permits() {
    for cancel in [false, true] {
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let f = Fixture::new(&provider);
        let engine = review7_b::engine(&f);
        let before = f.on_disk();
        let desktop = crate::gateway::MessageGateway::new(engine.clone()).desktop();
        let id = format!("review8-queued-{cancel}");
        let permit = engine.queue.acquire(0).await;
        let mut waiting = std::pin::pin!(desktop.submit(
            UserInput::plain("synthetic desktop input"),
            Some(id.clone()),
            before.id.clone(),
            |_| {},
        ));
        assert!(futures_util::poll!(waiting.as_mut()).is_pending());
        if cancel {
            desktop.stop(&id);
            assert!(futures_util::poll!(waiting.as_mut()).is_pending());
        }
        let changed = f.session.create_session().await.unwrap();
        assert_ne!(before.id, changed.id);
        drop(permit);
        let error = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.to_string().contains("当前会话已变化"));
        assert!(f.on_disk().messages.is_empty(), "不向新会话补记旧输入");
        assert_eq!(f.on_disk().id, changed.id);
        assert!(
            tokio::time::timeout(Duration::from_millis(25), provider.accept())
                .await
                .is_err(),
            "身份冲突必须零模型请求"
        );
        assert!(engine.active_runs().is_empty());
        assert_eq!(engine.pending_count(), 0);

        let work = desktop.submit(
            UserInput::plain("synthetic retry"),
            Some("  ".into()),
            changed.id,
            |_| {},
        );
        let serve = async {
            let (stream, _) = read_request(&provider).await;
            respond_sse(stream, json!({"content":"synthetic reply"}), "stop").await;
        };
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(work, serve) })
                .await
                .unwrap();
        assert_eq!(result.unwrap(), RunOutcome::Completed);
        let saved = f.on_disk();
        assert_eq!(saved.messages.len(), 2);
        assert!(
            matches!(&saved.messages[0], Message::User { meta: Some(origin), .. }
            if origin.run_id.as_deref().is_some_and(|id| id.starts_with("desktop_")))
        );
    }
}

fn desktop_input(text: &str, time: &str) -> Message {
    let mut origin = MessageOrigin::desktop_owner();
    origin.run_id = Some(format!("test_{:032x}", rand::random::<u128>()));
    history::user_entry(text, Some(origin), time)
}

struct Fixture {
    run_count: std::sync::atomic::AtomicUsize,
    config: ConfigStore,
    llm: LlmState,
    prompt: PromptAssembler,
    session: Arc<FileSessionStore>,
    history_projection: Mutex<history_projection::HistoryProjection>,
    usage: Arc<UsageStore>,
    vision: VisionService,
    contacts: Arc<ContactStore>,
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
        // 入站领取以稳定机器人账号隔离，测试也提供合成应用身份。
        cfg.feishu.app_id = "fixture-feishu".into();
        cfg.qq.official.app_id = "fixture-qq".into();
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
        let contacts = Arc::new(ContactStore::new(root.join("contacts.json")));
        Self {
            run_count: Default::default(),
            config,
            llm,
            prompt: PromptAssembler::new(soul),
            session: Arc::new(session),
            history_projection: Mutex::default(),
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
        let n = self
            .run_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let id = if n == 0 {
            "fixture".into()
        } else {
            format!("fixture-{n}")
        };
        run_loop(
            UserInput::plain("fixture question"),
            &RunContext::desktop(id),
            &self.config,
            &self.llm,
            &self.prompt,
            tools,
            self.session.as_ref(),
            &self.usage,
            &self.vision,
            &self.contacts,
            &self.history_projection,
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
    read_post(listener, "/chat/completions").await
}

async fn read_post(listener: &TcpListener, path: &str) -> (TcpStream, Value) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    assert_eq!(line.trim_end(), format!("POST {path} HTTP/1.1"));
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

#[tokio::test]
async fn desktop_turn_uses_last_request_usage_and_keeps_reasoning_off_wire() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Fixture::new(&provider);
    let tools = FixtureTools::default();
    let (_stop, mut cancel) = watch::channel(false);
    let path = f.config.get().session_path().join("current/main.json");
    let disk = || serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap();
    let serve = async {
        for (delta, reason, usage) in [
            (
                json!({"reasoning_content":"私有推理标记","tool_calls":[sse_tool_call(0,"same","read_file",json!({"path":"fast"}))]}),
                "tool_calls",
                json!({"prompt_tokens":820,"completion_tokens":72,"total_tokens":892}),
            ),
            (
                json!({"content":"完成"}),
                "stop",
                json!({"prompt_tokens":942,"completion_tokens":16,"total_tokens":958}),
            ),
            (
                json!({"content":"继续"}),
                "stop",
                json!({"total_tokens":30}),
            ),
        ] {
            let (stream, request) = read_request(&provider).await;
            assert!(!request["messages"].to_string().contains("私有推理标记"));
            let chunk =
                json!({"choices":[{"index":0,"delta":delta,"finish_reason":reason}],"usage":usage});
            respond(
                stream,
                "200 OK",
                "text/event-stream",
                &format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            )
            .await;
        }
    };
    let work = async {
        f.run(&tools, &mut cancel, |_| {}).await.unwrap();
        let first = disk();
        let turn = &first["turns"][0];
        assert_eq!(first.as_object().unwrap().len(), 8);
        assert_eq!(first["turns"].as_array().unwrap().len(), 1);
        assert_eq!(turn.as_object().unwrap().len(), 5);
        assert_eq!(turn["source"], "desktop");
        assert_eq!(turn["status"], "completed");
        assert_eq!(turn["messages"][0].as_object().unwrap().len(), 3);
        assert_eq!(turn["messages"][1]["reasoning_content"], "私有推理标记");
        assert_eq!(
            turn["messages"][1]["token_usage"],
            json!({"input_tokens":820,"output_tokens":72})
        );
        assert_eq!(
            turn["messages"][3]["token_usage"],
            json!({"input_tokens":942,"output_tokens":16})
        );
        assert_eq!(first["stats"]["last_input_tokens"], 942);
        assert_eq!(first["stats"]["last_output_tokens"], 16);
        f.run(&tools, &mut cancel, |_| {}).await.unwrap();
        let second = disk();
        assert_eq!(
            second["turns"][1]["messages"][1]["token_usage"],
            json!({"total_tokens":30})
        );
        assert_eq!(second["stats"]["last_input_tokens"], 0);
        assert_eq!(second["stats"]["last_output_tokens"], 0);
        for key in ["last_model", "last_request_at"] {
            assert!(!first["stats"][key].as_str().unwrap().is_empty());
            assert_eq!(second["stats"][key], first["stats"][key]);
        }
    };
    tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(work, serve) })
        .await
        .unwrap();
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

/// 重新从磁盘读取，检查模型上下文与后续压缩都保留失败事实。
fn assert_failed_reply(fixture: &Fixture, body: &str, diagnostic: &str) {
    let disk = fixture.on_disk();
    let Some(Message::Assistant {
        content,
        tool_calls: None,
        origin: Some(origin),
        ..
    }) = disk.messages.last()
    else {
        panic!("缺少失败的最终助手消息");
    };
    assert_eq!(content, body);
    assert_eq!(origin.extra["run_status"], "failed");
    assert!(origin.run_error().unwrap().contains(diagnostic));
    assert!(!origin.extra.contains_key("desktop_delivery"));
    assert!(!origin.extra.contains_key("channel_delivery_at"));
    let projected = build_history_messages(&disk);
    let last = projected.last().unwrap()["content"].as_str().unwrap();
    assert!(last.contains(body));
    assert!(last.contains("本轮失败"));
    assert!(last.contains(diagnostic));
    let transcript = crate::session::compress::build_transcript(&disk.messages);
    assert!(transcript.contains(diagnostic));
}

#[derive(Clone, Copy)]
enum DeliveryFailureCase {
    Snapshot,
    Disconnect,
    ReadTimeout,
    TruncatedTool(Option<&'static str>),
}

async fn failed_delivery(case: DeliveryFailureCase) {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let marker = "REVIEW3_PATH_567";
    let mut fixture = Fixture::with_config(&provider, |cfg| {
        if matches!(case, DeliveryFailureCase::Snapshot) {
            cfg.paths.file_root = cfg.paths.data_root.join(marker);
        }
    });
    if matches!(case, DeliveryFailureCase::ReadTimeout) {
        fixture.llm = LlmState::new(1);
    }
    let tools = crate::tool::registry::ToolSet::new().with_config(fixture.config.clone());
    let (_stop, mut cancel) = watch::channel(false);
    let text_seen = Notify::new();
    let run_finished = Notify::new();
    let mut streamed = String::new();
    let mut tool_calls = vec![];
    let mut errors = vec![];
    let run = async {
        let result = fixture
            .run(&tools, &mut cancel, |event| match event {
                EngineEvent::MessageDelta { delta } => {
                    streamed.push_str(&delta);
                    text_seen.notify_one();
                }
                EngineEvent::ToolCall { tool_name, .. } => tool_calls.push(tool_name),
                EngineEvent::Error { message, .. } => errors.push(message),
                EngineEvent::Done { .. } => panic!("失败后不得发布 Done"),
                _ => {}
            })
            .await;
        run_finished.notify_one();
        result
    };
    let service = async {
        let (stream, _) = read_request(&provider).await;
        respond_sse(stream, json!({"tool_calls":[sse_tool_call(0,"prepare","create_reply_file",json!({"name":"report.txt","content":"report body"}))]}), "tool_calls").await;
        let (stream, request) = read_request(&provider).await;
        let receipt: Value = serde_json::from_str(
            request["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let delta = json!({"content":"开始登记报告", "tool_calls":[sse_tool_call(0,"attach","attach_file",json!({"artifact_id":receipt["artifact_id"]}))]});
        if let DeliveryFailureCase::TruncatedTool(reason) = case {
            let chunk = json!({"choices":[{"delta":delta,"finish_reason":reason}]});
            respond(
                stream,
                "200 OK",
                "text/event-stream",
                &format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            )
            .await;
            return;
        }
        respond_sse(stream, delta, "tool_calls").await;
        text_seen.notified().await;
        let (mut stream, _) = read_request(&provider).await;
        match case {
            DeliveryFailureCase::Snapshot => {
                let root = fixture.vision.file_store().root();
                assert!(!root.exists());
                std::fs::write(root, b"fixture obstruction").unwrap();
                respond_sse(stream, json!({"content":"已附上报告"}), "stop").await;
            }
            DeliveryFailureCase::Disconnect | DeliveryFailureCase::ReadTimeout => {
                let delta = json!({"choices":[{"delta":{"content":"报告开头","reasoning_content":"正在核对"},"finish_reason":null}]});
                let part = format!("data: {delta}\n\n");
                let header = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",part.len()+1000);
                stream.write_all(header.as_bytes()).await.unwrap();
                stream.write_all(part.as_bytes()).await.unwrap();
                stream.flush().await.unwrap();
                text_seen.notified().await;
                if matches!(case, DeliveryFailureCase::ReadTimeout) {
                    run_finished.notified().await;
                }
                stream.shutdown().await.unwrap();
            }
            DeliveryFailureCase::TruncatedTool(_) => unreachable!(),
        }
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(run, service)
    })
    .await
    .unwrap();
    assert!(result.is_err());
    assert_eq!(errors.len(), 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(25), provider.accept())
            .await
            .is_err(),
        "失败后不得继续请求模型"
    );
    let (body, diagnostic) = match case {
        DeliveryFailureCase::Snapshot => ("已附上报告", "附件保存失败"),
        DeliveryFailureCase::Disconnect | DeliveryFailureCase::ReadTimeout => {
            ("报告开头", "附件未发送")
        }
        DeliveryFailureCase::TruncatedTool(_) => ("开始登记报告", "本轮调用未执行"),
    };
    assert!(streamed.ends_with(body));
    assert_failed_reply(&fixture, body, diagnostic);
    if matches!(case, DeliveryFailureCase::Snapshot) {
        assert!(format!("{:#}", result.unwrap_err()).contains(marker));
        assert!(!errors.join(" ").contains(marker));
        let disk = fixture.on_disk();
        assert!(!serde_json::to_string(&disk).unwrap().contains(marker));
        assert!(!crate::session::compress::build_transcript(&disk.messages).contains(marker));
        let next_tools = FixtureTools::default();
        let next = fixture.run(&next_tools, &mut cancel, |_| {});
        let service = async {
            let (stream, request) = read_request(&provider).await;
            respond_sse(stream, json!({"content":"继续回复"}), "stop").await;
            request
        };
        let (outcome, request) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(next, service)
        })
        .await
        .unwrap();
        outcome.unwrap();
        let messages = request["messages"].to_string();
        assert!(messages.contains("附件保存失败"));
        assert!(messages.contains("附件未发送"));
        assert!(!messages.contains(marker));
    }
    if matches!(case, DeliveryFailureCase::TruncatedTool(_)) {
        assert_eq!(tool_calls, ["create_reply_file"]);
        let disk = fixture.on_disk();
        assert!(!disk
            .messages
            .iter()
            .any(|m| matches!(m, Message::Tool { name, .. } if name == "attach_file")));
        assert!(!fixture.vision.file_store().root().exists());
    } else {
        assert_eq!(tool_calls, ["create_reply_file", "attach_file"]);
    }
    if matches!(
        case,
        DeliveryFailureCase::Disconnect | DeliveryFailureCase::ReadTimeout
    ) {
        assert!(
            matches!(fixture.on_disk().messages.last(),Some(Message::Assistant {reasoning_content:Some(thought),..}) if thought=="正在核对")
        );
        assert!(fixture
            .vision
            .file_store()
            .root()
            .read_dir()
            .map_or(true, |mut entries| entries.next().is_none()));
    }
}

#[tokio::test]
async fn truncated_tool_calls_never_execute_or_publish_delivery() {
    for reason in [
        Some("length"),
        None,
        Some("content_filter"),
        Some("unknown"),
        Some("stop"),
    ] {
        failed_delivery(DeliveryFailureCase::TruncatedTool(reason)).await;
    }
}

#[tokio::test]
async fn snapshot_failure_preserves_final_reply_and_failure_history() {
    failed_delivery(DeliveryFailureCase::Snapshot).await;
}

#[tokio::test]
async fn stream_disconnect_preserves_partial_reply_and_failure_history() {
    failed_delivery(DeliveryFailureCase::Disconnect).await;
}

#[tokio::test]
async fn stream_read_timeout_preserves_partial_reply_and_failure_history() {
    failed_delivery(DeliveryFailureCase::ReadTimeout).await;
}

#[tokio::test]
async fn model_stream_mixed_line_endings_preserve_first_thought_and_done_ends_read() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Fixture::new(&provider);
    let tools = FixtureTools::default();
    let (_stop, mut cancel) = watch::channel(false);
    let mut thoughts = Vec::new();
    let run = f.run(&tools, &mut cancel, |event| {
        if let EngineEvent::ThoughtDelta { delta } = event {
            thoughts.push(delta);
        }
    });
    let service = async {
        let (mut stream, _) = read_request(&provider).await;
        let frame = |delta: Value, finish: Value| json!({"choices":[{"delta":delta,"finish_reason":finish}]});
        let role = frame(json!({"role":"assistant"}), Value::Null);
        let thought = frame(
            json!({"reasoning_content":"首段", "reasoning":"重复字段"}),
            Value::Null,
        );
        let text = frame(json!({"content":"答复"}), json!("stop"));
        let body =
            format!("data: {role}\r\n\r\ndata: {thought}\n\ndata: {text}\r\n\r\ndata: [DONE]\n\n");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        // 保持连接，客户端必须识别协议终点，不能等待 EOF。
        stream
    };
    let (outcome, _open) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, service) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), RunOutcome::Completed);
    assert_eq!(thoughts, ["首段"]);
    assert!(matches!(&f.on_disk().messages[1], Message::Assistant {
        content, reasoning_content: Some(t), ..
    } if content == "答复" && t == "首段"));
}

#[test]
fn model_request_failure_classes_are_public_and_drop_private_details() {
    for (status, expected) in [
        (401, "授权"),
        (429, "限流"),
        (504, "超时"),
        (503, "异常"),
        (400, "未接受"),
    ] {
        let error = anyhow::Error::new(crate::llm::client::ModelHttpStatus(status));
        let (reason, code) = model_request_failure(&error);
        assert_eq!(code, Some(status));
        assert!(reason.contains(expected));
        assert_eq!(
            MessageOrigin::public_run_error(&format!("{reason} private")),
            reason
        );
    }
}

#[tokio::test]
async fn first_response_disconnect_keeps_streamed_content_and_question() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::new(&provider);
    let tools = FixtureTools::default();
    let (_stop, mut cancel) = watch::channel(false);
    let text_seen = Notify::new();
    let run = fixture.run(&tools, &mut cancel, |event| match event {
        EngineEvent::MessageDelta { .. } => text_seen.notify_one(),
        EngineEvent::Done { .. } | EngineEvent::ToolCall { .. } => {
            panic!("失败响应不能执行工具或完成")
        }
        _ => {}
    });
    let service = async {
        let (mut stream, _) = read_request(&provider).await;
        let delta = json!({"choices":[{"delta":{"content":"尚未完成的回答","reasoning_content":"分析中"},"finish_reason":null}]});
        let part = format!("data: {delta}\n\n");
        let header = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",part.len()+1000);
        stream.write_all(header.as_bytes()).await.unwrap();
        stream.write_all(part.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        text_seen.notified().await;
        stream.shutdown().await.unwrap();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(run, service)
    })
    .await
    .unwrap();
    assert!(format!("{:#}", result.unwrap_err()).contains("读取流失败"));
    let disk = fixture.on_disk();
    assert_eq!(disk.messages.len(), 2);
    assert!(matches!(&disk.messages[0],Message::User {content,..} if content=="fixture question"));
    assert!(
        matches!(&disk.messages[1],Message::Assistant {reasoning_content:Some(thought),..} if thought=="分析中")
    );
    assert_failed_reply(&fixture, "尚未完成的回答", "模型请求失败，读取响应流时中断");
}

#[tokio::test]
async fn failed_first_model_request_keeps_the_question_and_failure() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::new(&provider);
    let tools = FixtureTools::default();
    let (_stop, mut cancel) = watch::channel(false);
    let run = fixture.run(&tools, &mut cancel, |event| {
        assert!(!matches!(
            event,
            EngineEvent::Done { .. } | EngineEvent::ToolCall { .. }
        ));
    });
    let service = async {
        let (stream, _) = read_request(&provider).await;
        respond(
            stream,
            "500 Internal Server Error",
            "text/plain",
            "fixture initial failure",
        )
        .await;
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(run, service)
    })
    .await
    .unwrap();
    let diagnostic = format!("{:#}", result.unwrap_err());
    assert!(diagnostic.contains("LLM 请求失败（HTTP 500）"));
    assert!(diagnostic.contains("模型服务暂时异常"));
    assert!(!diagnostic.contains("fixture initial failure"));
    let disk = fixture.on_disk();
    assert_eq!(disk.messages.len(), 2);
    assert!(matches!(&disk.messages[0],Message::User {content,..} if content=="fixture question"));
    assert_failed_reply(&fixture, "", "模型请求失败");
}

#[tokio::test]
async fn desktop_delivery_commits_and_survives_compression() {
    file_delivery(false, false, Some("stop")).await;
}

#[tokio::test]
async fn feishu_delivery_commits_original_private_anchor() {
    file_delivery(true, true, Some("stop")).await;
}

#[tokio::test]
async fn desktop_workspace_image_commits_and_survives_compression() {
    file_delivery(false, true, Some("stop")).await;
}

#[tokio::test]
async fn incomplete_response_does_not_commit_desktop_or_channel_attachments() {
    file_delivery(true, true, Some("length")).await;
    file_delivery(false, false, None).await;
}

async fn file_delivery(feishu: bool, image: bool, finish: Option<&str>) {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::with_config(&provider, |cfg| {
        cfg.session_memory.preserve_recent_rounds = 0;
        cfg.feishu.enabled = feishu;
        cfg.feishu.reply_attachments = feishu;
    });
    let context = if feishu {
        fixture
            .contacts
            .set_owner("feishu", "ou_owner", "主人")
            .unwrap();
        let mut origin = MessageOrigin::new(MessageSource::Feishu, TrustLevel::External);
        origin.chat_type = Some("p2p".into());
        origin.chat_id = Some("oc_private".into());
        origin.message_id = Some("om_request".into());
        origin.sender_id = Some("feishu:ou_owner".into());
        RunContext::new(
            "feishu-fixture",
            origin,
            super::super::ReplyTarget::Feishu {
                chat_id: "oc_private".into(),
                message_id: Some("om_request".into()),
            },
        )
    } else {
        RunContext::desktop("desktop-fixture")
    };
    let (filename, expected_bytes, tool, args) = if image {
        let workspace = fixture.config.get().workspace_path();
        std::fs::create_dir_all(&workspace).unwrap();
        let filename = "原件.jpg";
        let path = workspace.join(filename);
        image::DynamicImage::new_rgb8(3, 3).save(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        (
            filename,
            bytes,
            "import_reply_image",
            json!({"file_path": path}),
        )
    } else {
        let filename = "report.csv";
        let body = "item,total\nexample,2\n";
        (
            filename,
            body.as_bytes().to_vec(),
            "create_reply_file",
            json!({"name": filename, "content": body}),
        )
    };
    let tools = crate::tool::registry::ToolSet::new()
        .with_config(fixture.config.clone())
        .with_contacts(fixture.contacts.clone());
    if image {
        let mut tool_context =
            ToolContext::from_origin(&resolve_origin(context.origin.clone(), &fixture.contacts));
        assert!(tools
            .invoke_tool_result(&tool_context, tool, &args)
            .await
            .is_err());
        tool_context.desktop_delivery = Some(Arc::new(crate::file::DesktopDeliveryRun::default()));
        let outside = fixture.root.join("outside.jpg");
        std::fs::write(&outside, &expected_bytes).unwrap();
        let result = tools
            .invoke_tool_result(&tool_context, tool, &json!({"file_path": outside}))
            .await;
        assert!(result.unwrap_err().contains("不在工作区内"));
        let disguised = fixture.config.get().workspace_path().join("disguised.jpg");
        std::fs::write(&disguised, b"not a JPEG").unwrap();
        let result = tools
            .invoke_tool_result(&tool_context, tool, &json!({"file_path": disguised}))
            .await;
        assert!(result.unwrap_err().contains("内容与扩展名不匹配"));
    }
    let (_stop, mut cancel) = watch::channel(false);
    let mut delivered = None;
    let mut on_event = |event| {
        if let EngineEvent::Done { delivery, .. } = event {
            delivered = delivery;
        }
    };
    let run = run_loop(
        UserInput::plain(if image {
            "请把工作区的原件.jpg 作为附件回复"
        } else {
            "生成一份 CSV 并作为附件回复"
        }),
        &context,
        &fixture.config,
        &fixture.llm,
        &fixture.prompt,
        &tools,
        fixture.session.as_ref(),
        &fixture.usage,
        &fixture.vision,
        &fixture.contacts,
        &fixture.history_projection,
        &mut cancel,
        &mut on_event,
    );
    let mock_provider = async {
        let (stream, request) = read_request(&provider).await;
        let schema = request["tools"].as_array().unwrap();
        assert!(schema
            .iter()
            .any(|tool| tool["function"]["name"] == "attach_file"));
        assert!(schema
            .iter()
            .any(|tool| tool["function"]["name"] == "import_reply_image"));
        respond_sse(
            stream,
            json!({"tool_calls": [sse_tool_call(0, "prepare", tool, args.clone())]}),
            "tool_calls",
        )
        .await;

        let (stream, request) = read_request(&provider).await;
        let receipt: Value = serde_json::from_str(
            request["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        respond_sse(
            stream,
            json!({"tool_calls": [sse_tool_call(0, "attach", "attach_file", json!({
                "artifact_id": receipt["artifact_id"], "caption": "汇总结果"
            }))]}),
            "tool_calls",
        )
        .await;

        let (stream, _) = read_request(&provider).await;
        if let Some(reason) = finish {
            let delta = if reason == "stop" {
                json!({})
            } else {
                json!({"content":"已附上报告"})
            };
            respond_sse(stream, delta, reason).await;
        } else {
            respond(
                stream,
                "200 OK",
                "text/event-stream",
                "data: [DONE]

",
            )
            .await;
        }
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(run, mock_provider)
    })
    .await
    .unwrap();
    if finish != Some("stop") {
        assert!(result.unwrap_err().to_string().contains("附件未发送"));
        assert!(delivered.is_none());
        assert_failed_reply(
            &fixture,
            if finish.is_some() {
                "已附上报告"
            } else {
                ""
            },
            "附件未发送",
        );
        let (_stop, mut followup_cancel) = watch::channel(false);
        let followup = fixture.run(&tools, &mut followup_cancel, |_| {});
        let service = async {
            let (stream, request) = read_request(&provider).await;
            let messages = request["messages"].as_array().unwrap();
            let previous_reply = &messages[messages.len() - 2]["content"];
            assert!(previous_reply.as_str().unwrap().contains("附件未发送"));
            respond_sse(stream, json!({"content":"上次附件未交付"}), "stop").await;
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(followup, service)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap(), RunOutcome::Completed);
        return;
    }
    assert_eq!(result.unwrap(), RunOutcome::Completed);
    let delivered = delivered.unwrap();
    assert!(delivered.content.is_empty());
    let disk = fixture.on_disk();
    let Message::Assistant {
        origin: Some(origin),
        content,
        ..
    } = disk.messages.last().unwrap()
    else {
        panic!("缺少持久化的助手附件回复");
    };
    assert!(content.is_empty());
    if feishu {
        let target = crate::channel::delivery::Target::from_reply(&context.reply).unwrap();
        assert!(target.allowed(&fixture.config.get(), origin));
        assert!(origin.extra["channel_delivery_at"].is_i64());
        fixture
            .contacts
            .set_owner("feishu", "ou_replacement", "新主人")
            .unwrap();
        assert!(crate::channel::delivery::verify_owner(
            origin,
            fixture.contacts.owner_open_id("feishu"),
        )
        .is_err());
    }
    assert_eq!(
        origin.extra["desktop_delivery"],
        serde_json::to_value(&delivered.metadata).unwrap()
    );
    assert_eq!(delivered.metadata.attachments.len(), 1);
    let entry = &delivered.metadata.attachments[0];
    assert_eq!(entry.name, filename);
    if image {
        assert_eq!(entry.mime, "image/jpeg");
        assert_eq!(entry.kind, crate::file::DesktopAttachmentKind::Image);
    }
    let (session_id, relative) = crate::file::delivery_locator(&entry.id).unwrap();
    assert_eq!(disk.id, session_id);
    assert_eq!(
        fixture.vision.file_store().read(&relative).unwrap(),
        expected_bytes
    );
    let projected = serde_json::to_string(&build_history_messages(&disk)).unwrap();
    assert!(projected.contains(filename));
    assert!(!projected.contains("example,2"));
    assert!(!projected.contains(&entry.id));

    let mock_compression = async {
        let (stream, request) = read_request(&provider).await;
        let transcript = request["messages"][1]["content"].as_str().unwrap();
        assert!(transcript.contains(filename));
        assert!(!transcript.contains("example,2"));
        let summary = json!({"choices": [{"message": {"content": json!({
            "title": "File delivered", "summary": ["A report was delivered."]
        }).to_string()}}]});
        respond(stream, "200 OK", "application/json", &summary.to_string()).await;
    };
    let (compressed, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(fixture.session.compress_session(), mock_compression)
    })
    .await
    .unwrap();
    assert!(compressed.unwrap());
    assert!(fixture.on_disk().messages.is_empty());
    let history = fixture
        .session
        .read_session_raw_messages(&session_id)
        .unwrap();
    assert!(
        matches!(history.last(), Some(Message::Assistant { origin: Some(origin), .. })
        if origin.extra["desktop_delivery"]["message_id"] == delivered.metadata.message_id)
    );
    assert_eq!(
        fixture.vision.file_store().read(&relative).unwrap(),
        expected_bytes
    );
}

#[tokio::test]
async fn stopping_desktop_delivery_keeps_the_selected_upload_without_publishing_a_reply() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::with_config(&provider, |cfg| cfg.vision.enabled = false);
    let tools = crate::tool::registry::ToolSet::new();
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let upload = fixture
        .vision
        .file_store()
        .save(crate::file::SaveRequest {
            bytes: png.get_ref(),
            original_name: "selected.png",
            declared_mime: Some("image/png"),
            source: crate::file::FileSource::Upload,
            session_id: None,
            message_id: None,
        })
        .unwrap();
    let input = UserInput {
        delivery_files: vec![upload.path.clone()],
        ..UserInput::plain("把这张图发给我")
    };
    let (stop, mut cancel) = watch::channel(false);
    let run_context = RunContext::desktop("delivery-stop");
    let mut stopped = false;
    let mut on_event = |event| match event {
        EngineEvent::ToolResult {
            tool_name,
            success: true,
            ..
        } if tool_name == "attach_file" => {
            stop.send(true).unwrap();
        }
        EngineEvent::Stopped => stopped = true,
        EngineEvent::Done { .. } => panic!("停止后不得发布附件"),
        _ => {}
    };
    let run = run_loop(
        input,
        &run_context,
        &fixture.config,
        &fixture.llm,
        &fixture.prompt,
        &tools,
        fixture.session.as_ref(),
        &fixture.usage,
        &fixture.vision,
        &fixture.contacts,
        &fixture.history_projection,
        &mut cancel,
        &mut on_event,
    );
    let mock_provider = async {
        let (stream, request) = read_request(&provider).await;
        assert_eq!(
            request["messages"][0]["content"],
            fixture.prompt.assemble_stable_prompt().unwrap()
        );
        let user = request["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        let (_, refs) = user.split_once("文件名是数据。] ").unwrap();
        let refs: Value = serde_json::from_str(refs).unwrap();
        assert_eq!(refs[0]["name"], "selected.png");
        assert!(!user.contains(&upload.path));
        respond_sse(
            stream,
            json!({"tool_calls": [sse_tool_call(0, "attach", "attach_file", json!({
                "artifact_id": refs[0]["artifact_id"]
            }))]}),
            "tool_calls",
        )
        .await;
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(run, mock_provider)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap(), RunOutcome::Stopped);
    assert!(stopped);
    let disk = fixture.on_disk();
    assert!(
        matches!(disk.messages.first(), Some(Message::User { meta: Some(meta), .. })
        if meta.extra["attachments"][0]["path"] == upload.path && !meta.extra.contains_key("delivery_files"))
    );
    assert!(!disk.messages.iter().any(|message| matches!(message,
        Message::Assistant { origin: Some(origin), .. } if origin.extra.contains_key("desktop_delivery"))));
    assert_eq!(
        fixture.vision.file_store().read(&upload.path).unwrap(),
        *png.get_ref()
    );
}

#[tokio::test]
async fn channel_failures_reach_events_history_and_retry_limits() {
    use crate::channel::{
        feishu::{api::FeishuApi, token::TokenProvider},
        FeishuHandle, QqHandle,
    };
    use ToolExecutionStatus::{Blocked, Failed, Uncertain};
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::new(&provider);
    let workspace = fixture.config.get().workspace_path();
    std::fs::create_dir_all(&workspace).unwrap();
    let path = workspace.join("report.txt");
    std::fs::write(&path, "report").unwrap();
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let handle = Arc::new(FeishuHandle::new());
    handle.set(FeishuApi::new(
        http.clone(),
        &base,
        Arc::new(TokenProvider::new(http, &base, "app", "secret")),
    ));
    let tools = crate::tool::registry::ToolSet::new()
        .with_config(fixture.config.clone())
        .with_feishu(handle)
        .with_qq(Arc::new(QqHandle::new()));
    let (_stop, mut cancel) = watch::channel(false);
    let mut events = vec![];
    let run = fixture.run(&tools, &mut cancel, |event| {
        if let EngineEvent::ToolResult {
            status,
            success,
            result,
            ..
        } = event
        {
            assert!(!success, "{result}");
            events.push(status);
        }
    });
    let expected = [
        ("a", Uncertain),
        ("b", Blocked),
        ("q0", Failed),
        ("q1", Failed),
        ("q2", Failed),
        ("q3", Failed),
        ("q4", Failed),
        ("q5", Blocked),
    ];
    let service = async {
        let (stream, _) = read_request(&provider).await;
        let report = json!({"chat_id":"ou_user","text":"报告","attachments":[{"file_path":path}]});
        let offline = json!({"chat_id":"U1","chat_type":"c2c","text":"离线"});
        let calls: Vec<_> = expected
            .iter()
            .enumerate()
            .map(|(index, (id, _))| {
                if index < 2 {
                    sse_tool_call(index, id, "feishu_send_to", report.clone())
                } else {
                    sse_tool_call(index, id, "qq_send_to", offline.clone())
                }
            })
            .collect();
        respond_sse(stream, json!({"tool_calls":calls}), "tool_calls").await;
        let (token, _) =
            read_post(&server, "/open-apis/auth/v3/tenant_access_token/internal").await;
        respond(
            token,
            "200 OK",
            "application/json",
            r#"{"code":0,"tenant_access_token":"token"}"#,
        )
        .await;
        let (text, _) =
            read_post(&server, "/open-apis/im/v1/messages?receive_id_type=open_id").await;
        respond(
            text,
            "200 OK",
            "application/json",
            r#"{"code":0,"data":{}}"#,
        )
        .await;
        let (stream, _) = tokio::select! {
            request = read_request(&provider) => request,
            _ = server.accept() => panic!("未确认时禁止重发正文或继续上传附件"),
        };
        let disk = fixture.on_disk();
        assert_batch(&disk.messages, &expected);
        assert!(
            matches!(&disk.messages[2],Message::Tool {content, success: false,..} if content.contains("未确认 1 项") && content.contains("未发送 1 项"))
        );
        respond_sse(stream, json!({"content":"请先核实"}), "stop").await;
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(run, service)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap(), RunOutcome::Completed);
    assert_eq!(events, expected.map(|(_, status)| status));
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
    let diagnostic = format!("{error:#}");
    assert!(diagnostic.contains("LLM 请求失败（HTTP 500）"));
    assert!(!diagnostic.contains("fixture provider failure"));
    assert_eq!(completions, ["fast", "slow"]);
    let disk = fixture.on_disk();
    assert_batch(&disk.messages[..disk.messages.len() - 1], &expected);
    assert_failed_reply(&fixture, "", "模型请求失败");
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
        .update_current_session(&[desktop_input(&old_input, "")])
        .unwrap();
    let tools = FixtureTools::default();
    let (_stop, mut cancel) = watch::channel(false);
    let run = fixture.run(&tools, &mut cancel, |_| {});
    let mock_provider = async {
        let (stream, request) = read_request(&provider).await;
        assert_eq!(request["stream"], true);
        let stable = fixture.prompt.assemble_stable_prompt().unwrap();
        assert_eq!(request["messages"][0]["content"], stable);
        assert_eq!(request["messages"][1]["role"], "user");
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
        assert_eq!(messages[0]["content"], stable);
        assert!(messages[1]["content"]
            .as_str()
            .unwrap()
            .contains("Original round"));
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
async fn context_usage_estimates_after_compression_until_new_model_usage_arrives() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::with_config(&provider, |cfg| {
        cfg.session_memory.preserve_recent_rounds = 1;
    });
    let mut cfg = fixture.config.get();
    let model = cfg.models[0].modelname.clone();
    let old_usage = TokenUsage {
        input_tokens: 12_000,
        output_tokens: 100,
        ..Default::default()
    };
    let tools = FixtureTools::default();
    fixture
        .session
        .update_current_session(&[
            desktop_input(&"old history ".repeat(2_000), ""),
            desktop_input("recent question", ""),
            Message::Assistant {
                time: String::new(),
                content: "recent answer".into(),
                reasoning_content: None,
                tool_calls: None,
                token_usage: old_usage.clone(),
                model: model.clone(),
                origin: None,
            },
        ])
        .unwrap();
    fixture
        .session
        .record_request_usage(&model, &old_usage)
        .unwrap();

    let before = context_usage(&fixture.on_disk(), &cfg, &fixture.prompt, &tools).unwrap();
    assert!(!before.estimated);
    assert_eq!(before.used_tokens, 12_100);

    let mock_provider = async {
        let (stream, request) = read_request(&provider).await;
        assert_eq!(request["stream"], false);
        let summary = json!({"choices": [{"message": {"content":
            json!({"title": "Earlier history", "summary": ["Old conversation summary"]}).to_string()
        }}]});
        respond(stream, "200 OK", "application/json", &summary.to_string()).await;
    };
    let (compressed, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(fixture.session.compress_session(), mock_provider)
    })
    .await
    .unwrap();
    assert!(compressed.unwrap());
    let disk = fixture.on_disk();
    assert_eq!(disk.compress_round, 1);
    assert!(
        matches!(&disk.messages[1], Message::Assistant { token_usage, .. }
        if token_usage.input_tokens == old_usage.input_tokens)
    );

    let after = context_usage(&disk, &cfg, &fixture.prompt, &tools).unwrap();
    assert!(after.estimated);
    assert_eq!(after.threshold, before.threshold);
    assert!(after.used_tokens < before.used_tokens);
    let mut baseline = vec![json!({"role": "system", "content":
        fixture.prompt.assemble_stable_prompt().unwrap()
    })];
    let budget = ContextBudget::from_config(cfg.active_model_config(), &cfg.session_memory);
    let memory = render_memory_block_with_budget(
        &disk,
        cfg.session_memory.context_chunks,
        budget.memory_tokens,
    );
    assert!(memory.contains("Old conversation summary"));
    baseline.push(json!({"role": "system", "content": memory}));
    baseline.extend(build_history_messages(&disk));
    assert_eq!(
        after.used_tokens,
        estimate_messages_tokens(&baseline)
            + estimate_tools_tokens(&tools.get_tools_schema(&ToolContext::owner_desktop()))
    );

    let new_usage = TokenUsage {
        input_tokens: 2_000,
        output_tokens: 80,
        ..Default::default()
    };
    fixture
        .session
        .record_request_usage(&model, &new_usage)
        .unwrap();
    let disk = fixture.on_disk();
    let measured = context_usage(&disk, &cfg, &fixture.prompt, &tools).unwrap();
    assert!(!measured.estimated);
    assert_eq!(measured.used_tokens, 2_080);

    cfg.models[0].modelname = "different-model".into();
    let switched = context_usage(&disk, &cfg, &fixture.prompt, &tools).unwrap();
    assert!(switched.estimated);
    assert_eq!(switched.used_tokens, after.used_tokens);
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

#[tokio::test]
async fn p3_only_explicit_model_recall_appends_a_bounded_page() {
    use crate::session::{RecallAccess, RecallTarget};

    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::with_config(&provider, |cfg| {
        cfg.tools.workspace_roots = Some(vec![cfg.paths.data_root.display().to_string()]);
    });
    let path = fixture.root.join("recall.txt");
    let prefix = "前面的正文\n".repeat(800);
    let secret = "桌面查看过的中间证据";
    let text = format!("{prefix}{secret}\n{}", "后面的正文\n".repeat(800));
    std::fs::write(&path, &text).unwrap();
    let tools = crate::tool::ToolSet::new()
        .with_config(fixture.config.clone())
        .with_session(fixture.session.clone());
    let (_stop, mut cancel) = watch::channel(false);
    let mut live_reference = None;
    let run = fixture.run(&tools, &mut cancel, |event| {
        if let EngineEvent::ToolResult {
            artifact: Some(reference),
            session_id: Some(session_id),
            ..
        } = event
        {
            assert!(fixture
                .session
                .recall_tool_record(
                    &session_id,
                    RecallTarget::Artifact(&reference.id),
                    RecallAccess::Desktop,
                )
                .is_err());
            live_reference = Some((session_id, reference.id));
        }
    });
    let mock = async {
        let (stream, _) = read_request(&provider).await;
        let arguments = json!({"file_path": path}).to_string();
        respond_sse(
            stream,
            json!({"tool_calls": [{
                "index":0, "id":"source", "type":"function",
                "function":{"name":"read_file", "arguments": arguments}
            }]}),
            "tool_calls",
        )
        .await;
        let (stream, request) = read_request(&provider).await;
        assert!(!request["messages"].to_string().contains(secret));
        respond_sse(stream, json!({"content":"ok"}), "stop").await;
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, mock) })
            .await
            .unwrap();
    assert_eq!(result.unwrap(), RunOutcome::Completed);
    let (session_id, artifact_id) = live_reference.unwrap();
    let desktop_text = fixture
        .session
        .recall_tool_record(
            &session_id,
            RecallTarget::Artifact(&artifact_id),
            RecallAccess::Desktop,
        )
        .unwrap();
    assert_eq!(desktop_text, text);

    let run = fixture.run(&tools, &mut cancel, |_| {});
    let mock = async {
        let (stream, request) = read_request(&provider).await;
        assert!(!request["messages"].to_string().contains(secret));
        let calls = [
            ("page", json!({"mode":"lines", "artifact_id":artifact_id, "start_line":801, "line_count":1})),
            ("args", json!({"mode":"arguments", "tool_call_id":"source", "run_id":"fixture"})),
        ].into_iter().enumerate().map(|(index,(id,args))| json!({
            "index":index, "id":id, "type":"function",
            "function":{"name":"read_tool_result", "arguments":args.to_string()}
        })).collect::<Vec<_>>();
        respond_sse(stream, json!({"tool_calls":calls}), "tool_calls").await;
        let (stream, request) = read_request(&provider).await;
        let messages = request["messages"].as_array().unwrap();
        let page = messages[messages.len() - 2]["content"].as_str().unwrap();
        assert!(page.contains(secret), "{page}");
        assert!(!page.contains("前面的正文") && !page.contains("后面的正文"));
        let arguments = messages.last().unwrap()["content"].as_str().unwrap();
        assert!(
            arguments.contains("file_path") && arguments.contains("recall.txt"),
            "{arguments}"
        );
        respond_sse(stream, json!({"content":"ok"}), "stop").await;
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, mock) })
            .await
            .unwrap();
    assert_eq!(result.unwrap(), RunOutcome::Completed);
    let saved = fixture.on_disk();
    assert!(saved
        .messages
        .iter()
        .filter(
            |message| matches!(message, Message::Tool { name, .. } if name == "read_tool_result")
        )
        .all(|message| matches!(message, Message::Tool { artifact: None, .. })));
}

#[tokio::test]
async fn p22_pressure_freezes_only_old_tool_bodies_across_requests() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::with_config(&provider, |cfg| {
        cfg.models[0].context_window = Some(20_000);
        cfg.models[0].max_output_tokens = Some(512);
        cfg.session_memory.safety_margin_ratio = 0.0;
        cfg.session_memory.compress_threshold = 0;
        cfg.session_memory.compress_trigger_ratio = 1.0;
        cfg.session_memory.tool_context_mode = ToolContextMode::Auto;
        cfg.tools.workspace_roots = Some(vec![cfg.paths.data_root.display().to_string()]);
    });
    let original = "旧文件内容".repeat(500);
    let mut history = Vec::new();
    let session_id = fixture.session.get_current_session().unwrap().id;
    for index in 0..9 {
        let mut origin = MessageOrigin::desktop_owner();
        origin.run_id = Some(format!("old_run_{index}"));
        let call = crate::llm::ToolCall {
            id: "old_call".into(),
            name: "read_file".into(),
            arguments: json!({"file_path": format!("archive_{index}.txt")}),
        };
        let id = format!("archive_ref_{index}");
        let reference = fixture
            .session
            .write_tool_artifact(&session_id, &id, &original)
            .unwrap();
        let preview = build_preview(&id, &original).unwrap();
        let mut tool = history::tool_entry(
            &call.id,
            &call.name,
            call.arguments.clone(),
            true,
            &preview,
            Some(reference),
            &origin,
        );
        if let Message::Tool { status, .. } = &mut tool {
            *status = Some(ToolExecutionStatus::Success);
        }
        let response = |message: &str, tool_calls| ChatResult {
            message: message.into(),
            thought: String::new(),
            tool_calls,
            usage: Default::default(),
            model: String::new(),
        };
        history.extend([
            history::user_entry("检查文件", Some(origin.clone()), ""),
            history::assistant_entry(&response("", vec![call]), &origin),
            tool,
            history::assistant_entry(&response("检查完成", Vec::new()), &origin),
        ]);
    }
    fixture.session.update_current_session(&history).unwrap();
    let tools = crate::tool::ToolSet::new()
        .with_config(fixture.config.clone())
        .with_session(fixture.session.clone());
    // 根据当前固定说明与工具定义设置预算，保持高水位场景，避免文案增长将其变成硬预算测试。
    let mut baseline = build_history_messages(&fixture.on_disk());
    baseline.insert(
        0,
        json!({"role":"system","content":fixture.prompt.assemble_stable_prompt().unwrap()}),
    );
    baseline.push(json!({"role":"user","content":"fixture question"}));
    let request_tokens = estimate_messages_tokens(&baseline)
        + estimate_tools_tokens(&tools.get_tools_schema(&ToolContext::owner_desktop()));
    let mut cfg = fixture.config.get();
    let budget = ContextBudget::from_config(Some(&cfg.models[0]), &cfg.session_memory);
    cfg.models[0].context_window =
        Some(request_tokens * 10 / 9 + budget.max_output_tokens + budget.safety_margin);
    fixture.config.save(cfg).unwrap();
    let live = fixture.root.join("live.txt");
    std::fs::write(&live, "本轮内容").unwrap();
    let (_stop, mut cancel) = watch::channel(false);
    let old_results = |request: &Value| -> Vec<Value> {
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["tool_call_id"] == "old_call")
            .cloned()
            .collect()
    };
    let mut frozen = Vec::new();
    let mut saved = 0;
    let run = fixture.run(&tools, &mut cancel, |_| {});
    let mock = async {
        let (stream, first) = read_request(&provider).await;
        frozen = old_results(&first);
        assert_eq!(frozen.len(), 9);
        assert!(frozen[..6].iter().any(|message| message["content"]
            .as_str()
            .unwrap()
            .starts_with("历史读取成功")));
        assert!(frozen[6..].iter().all(|message| message["content"]
            .as_str()
            .unwrap()
            .starts_with("旧文件内容")));
        let baseline_results: Vec<_> = build_history_messages(&fixture.on_disk())
            .into_iter()
            .filter(|message| message["tool_call_id"] == "old_call")
            .collect();
        saved = estimate_messages_tokens(&baseline_results) - estimate_messages_tokens(&frozen);
        respond_sse(
            stream,
            json!({"tool_calls": [{"index": 0, "id": "live", "type": "function", "function": {
                "name": "read_file", "arguments": json!({"file_path": live}).to_string()
            }}]}),
            "tool_calls",
        )
        .await;
        let (stream, second) = read_request(&provider).await;
        let first = first["messages"].as_array().unwrap();
        let second = second["messages"].as_array().unwrap();
        assert_eq!(&second[..first.len()], first);
        assert_eq!(second.last().unwrap()["content"], "本轮内容");
        respond_sse(stream, json!({"content": "ok"}), "stop").await;
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, mock) })
            .await
            .unwrap();
    assert_eq!(result.unwrap(), RunOutcome::Completed);
    assert!(saved > 1_000);
    println!("P2.2 历史工具结果估算节省：{saved} token");
    assert_eq!(
        fixture
            .session
            .read_tool_artifact("archive_ref_5", 0, 20_000)
            .unwrap()
            .content,
        original
    );
    let disk = fixture.on_disk();
    assert!(disk.messages[..history.len()]
        .iter()
        .zip(&history)
        .all(|(a, b)| serde_json::to_value(a).unwrap() == serde_json::to_value(b).unwrap()));

    let run = fixture.run(&tools, &mut cancel, |_| {});
    let mock = async {
        let (stream, request) = read_request(&provider).await;
        assert_eq!(old_results(&request), frozen);
        respond_sse(stream, json!({"content": "ok"}), "stop").await;
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, mock) })
            .await
            .unwrap();
    assert_eq!(result.unwrap(), RunOutcome::Completed);

    std::fs::remove_file(
        fixture
            .config
            .get()
            .session_path()
            .join("artifacts")
            .join(&session_id)
            .join("archive_ref_5.txt"),
    )
    .unwrap();
    let run = fixture.run(&tools, &mut cancel, |_| {});
    let mock = async {
        let (stream, request) = read_request(&provider).await;
        let restored = old_results(&request);
        assert!(frozen[5]["content"]
            .as_str()
            .unwrap()
            .starts_with("历史读取成功"));
        let preview = restored[5]["content"].as_str().unwrap();
        assert!(preview.starts_with("旧文件内容"));
        assert!(!preview.contains("artifact:archive_ref_5"));
        assert_eq!(&restored[..5], &frozen[..5]);
        respond_sse(stream, json!({"content": "ok"}), "stop").await;
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, mock) })
            .await
            .unwrap();
    assert_eq!(result.unwrap(), RunOutcome::Completed);
}

fn sse_tool_call(index: usize, id: &str, name: &str, arguments: Value) -> Value {
    json!({"index": index, "id": id, "type": "function", "function": {
        "name": name, "arguments": arguments.to_string()
    }})
}

#[tokio::test]
async fn p23_active_pressure_shortens_only_old_batch_and_reuses_it_next_turn() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::with_config(&provider, |cfg| {
        cfg.models[0].context_window = Some(28_000);
        cfg.models[0].max_output_tokens = Some(512);
        cfg.session_memory.safety_margin_ratio = 0.0;
        cfg.session_memory.compress_threshold = 18_000;
        cfg.session_memory.compress_trigger_ratio = 1.0;
        cfg.session_memory.tool_context_mode = ToolContextMode::Auto;
        cfg.session_memory.tool_context_max_tokens = 1_000;
        cfg.tools.workspace_roots = Some(vec![cfg.paths.data_root.display().to_string()]);
    });
    let cfg = fixture.config.get();
    let budget = ContextBudget::from_config(cfg.active_model_config(), &cfg.session_memory);
    let small = fixture.root.join("small.txt");
    std::fs::write(&small, "短文件").unwrap();
    let old_paths = [
        fixture.root.join("old-a.txt"),
        fixture.root.join("old-b.txt"),
    ];
    let recent = fixture.root.join("recent.txt");
    let original = format!("{}正文中段{}", "原".repeat(1_300), "尾".repeat(1_500));
    for path in old_paths.iter().chain(std::iter::once(&recent)) {
        std::fs::write(path, &original).unwrap();
    }
    let tools = crate::tool::ToolSet::new()
        .with_config(fixture.config.clone())
        .with_session(fixture.session.clone());
    let (_stop, mut cancel) = watch::channel(false);
    let mut event_results = Vec::new();
    let run = fixture.run(&tools, &mut cancel, |event| {
        if let EngineEvent::ToolResult { id, result, .. } = event {
            event_results.push((id, result));
        }
    });
    let mock = async {
        let (mut stream, mut request) = read_request(&provider).await;
        assert!(request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "read_tool_result"));
        let schema_tokens = estimate_tools_tokens(request["tools"].as_array().unwrap());
        let base_len = request["messages"].as_array().unwrap().len();
        let old_ids = ["old-a", "old-b"];
        let old_batch = old_ids
            .iter()
            .zip(&old_paths)
            .enumerate()
            .map(|(index, (id, path))| {
                sse_tool_call(index, id, "read_file", json!({"file_path": path}))
            })
            .collect::<Vec<_>>();
        for index in 0..11 {
            let calls = if index == 8 {
                old_batch.clone()
            } else {
                let path = if index < 8 { &small } else { &recent };
                vec![sse_tool_call(
                    0,
                    &format!("read-{index}"),
                    "read_file",
                    json!({"file_path": path}),
                )]
            };
            respond_sse(stream, json!({"tool_calls": calls}), "tool_calls").await;
            let (next, received) = read_request(&provider).await;
            assert_eq!(received["stream"], true);
            let prev = request["messages"].as_array().unwrap();
            let sent = received["messages"].as_array().unwrap();
            assert_eq!(sent.len(), prev.len() + 1 + calls.len());
            assert_eq!(&sent[..prev.len()], prev);
            stream = next;
            request = received;
        }

        // 旧批仍在三批窗口内。新增一个真实文件预览，把未改写请求推过自定义高压线。
        let before = request["messages"].as_array().unwrap();
        let before_tokens = estimate_messages_tokens(before) + schema_tokens;
        let padding_tokens = budget
            .trigger_tokens
            .checked_sub(before_tokens + 1_250)
            .unwrap();
        let call = sse_tool_call(
            0,
            "recent",
            "read_file",
            json!({
                "file_path": recent, "padding": "x".repeat(padding_tokens * 7 / 2)
            }),
        );
        let before_pressure = serde_json::to_value(fixture.on_disk().messages).unwrap();
        respond_sse(stream, json!({"tool_calls": [call]}), "tool_calls").await;
        let (stream, pressured) = read_request(&provider).await;
        assert_eq!(pressured["stream"], true);
        let sent = pressured["messages"].as_array().unwrap();
        assert_eq!(sent.len(), before.len() + 2);
        let mut restored = sent.clone();
        let mut shortened = Vec::new();
        for id in old_ids {
            let index = before.iter().position(|m| m["tool_call_id"] == id).unwrap();
            let body = sent[index]["content"].as_str().unwrap();
            assert!(body.starts_with("历史读取成功"), "{id} was not shortened");
            assert!(
                estimate_message_tokens(&sent[index]) < estimate_message_tokens(&before[index])
            );
            shortened.push(sent[index].clone());
            restored[index]["content"] = before[index]["content"].clone();
        }
        assert_eq!(&restored[..before.len()], before);
        let baseline_tokens = estimate_messages_tokens(&restored) + schema_tokens;
        assert!((budget.trigger_tokens..=budget.input_budget).contains(&baseline_tokens));
        let saved = baseline_tokens - estimate_messages_tokens(sent) - schema_tokens;
        println!("P2.3 同轮工具结果缩短 1 批，估算节省 {saved} token");

        let disk = fixture.on_disk();
        let persisted = serde_json::to_value(&disk.messages).unwrap();
        assert_eq!(
            &persisted.as_array().unwrap()[..before_pressure.as_array().unwrap().len()],
            before_pressure.as_array().unwrap()
        );
        assert_eq!(&restored[base_len..], &build_history_messages(&disk)[1..]);
        let Message::Tool {
            artifact: Some(reference),
            ..
        } = disk.messages.last().unwrap()
        else {
            panic!("recent result must have a real artifact");
        };
        let call = sse_tool_call(
            0,
            "reread",
            "read_tool_result",
            json!({
                "artifact_id": reference.id, "offset": 1_300, "limit": 4
            }),
        );
        respond_sse(stream, json!({"tool_calls": [call]}), "tool_calls").await;
        let (stream, reread) = read_request(&provider).await;
        assert_eq!(reread["stream"], true);
        let replayed = reread["messages"].as_array().unwrap();
        assert_eq!(replayed.len(), sent.len() + 2);
        assert_eq!(&replayed[..sent.len()], sent);
        let page = replayed.last().unwrap();
        assert_eq!(page["tool_call_id"], "reread");
        assert!(page["content"]
            .as_str()
            .unwrap()
            .contains("\n\n正文中段\n\n"));
        assert_eq!(
            &replayed[sent.len()..],
            &build_history_messages(&fixture.on_disk())[disk.messages.len()..]
        );
        let disk_before_finish = serde_json::to_value(fixture.on_disk().messages).unwrap();
        respond_sse(stream, json!({"content": "answer"}), "stop").await;
        (shortened, disk_before_finish)
    };
    let (result, (shortened, disk_before_finish)) =
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, mock) })
            .await
            .expect("P2.3 SSE fixture timed out");
    assert_eq!(result.unwrap(), RunOutcome::Completed);
    let disk = fixture.on_disk();
    assert_eq!(disk.compress_round, 0);
    let (answer, previous) = disk.messages.split_last().unwrap();
    assert!(matches!(answer, Message::Assistant { content, .. } if content == "answer"));
    assert_eq!(serde_json::to_value(previous).unwrap(), disk_before_finish);
    for message in &disk.messages {
        if let Message::Tool {
            tool_call_id,
            content,
            artifact,
            model_projection,
            status,
            ..
        } = message
        {
            assert_eq!(*status, Some(ToolExecutionStatus::Success));
            assert!(event_results
                .iter()
                .any(|(id, result)| id == tool_call_id && result == content));
            assert!(model_projection.is_none());
            if let Some(reference) = artifact {
                assert_eq!(*content, build_preview(&reference.id, &original).unwrap());
                assert_eq!(
                    fixture
                        .session
                        .read_tool_artifact(&reference.id, 0, 20_000)
                        .unwrap()
                        .content,
                    original
                );
            }
        }
    }

    // 提高压力线。如果本轮未晋升已发送的正文，P2.2 在低压下也不会重新生成。
    let mut cfg = cfg;
    cfg.session_memory.compress_threshold = 0;
    cfg.models[0].context_window = Some(64_000);
    let budget = ContextBudget::from_config(cfg.active_model_config(), &cfg.session_memory);
    let _ = fixture.config.save(cfg).unwrap();
    let run = fixture.run(&tools, &mut cancel, |_| {});
    let mock = async {
        let (stream, request) = read_request(&provider).await;
        assert_eq!(request["stream"], true);
        let messages = request["messages"].as_array().unwrap();
        let mut expected = build_history_messages(&disk);
        let schema = estimate_tools_tokens(request["tools"].as_array().unwrap());
        let baseline_tokens = schema
            + estimate_messages_tokens(&expected)
            + estimate_message_tokens(&messages[0])
            + estimate_message_tokens(messages.last().unwrap());
        assert!(baseline_tokens < budget.input_budget * 85 / 100);
        for frozen in shortened {
            let original = expected
                .iter_mut()
                .find(|message| message["tool_call_id"] == frozen["tool_call_id"])
                .unwrap();
            *original = frozen;
        }
        assert_eq!(&messages[1..messages.len() - 1], &expected);
        respond_sse(stream, json!({"content": "next answer"}), "stop").await;
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, mock) })
            .await
            .expect("P2.3 replay fixture timed out");
    assert_eq!(result.unwrap(), RunOutcome::Completed);
}

#[tokio::test]
async fn p23_hard_budget_rebuilds_once_then_rejects_oversized_protected_arguments() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::with_config(&provider, |cfg| {
        cfg.models[0].context_window = Some(24_000);
        cfg.models[0].max_output_tokens = Some(512);
        cfg.session_memory.safety_margin_ratio = 0.0;
        cfg.session_memory.compress_threshold = 0;
        cfg.session_memory.compress_trigger_ratio = 1.0;
        cfg.session_memory.preserve_recent_rounds = 0;
        cfg.session_memory.tool_context_mode = ToolContextMode::Auto;
        cfg.tools.workspace_roots = Some(vec![cfg.paths.data_root.display().to_string()]);
    });
    let cfg = fixture.config.get();
    let budget = ContextBudget::from_config(cfg.active_model_config(), &cfg.session_memory);
    let marker = "earlier history to summarize";
    let old_input = format!("{marker}\n{}", "h".repeat(16_000));
    fixture
        .session
        .update_current_session(&[desktop_input(&old_input, "")])
        .unwrap();
    let path = fixture.root.join("protected.txt");
    let original = "受保护的文件正文".repeat(600);
    std::fs::write(&path, &original).unwrap();
    let tools = crate::tool::ToolSet::new()
        .with_config(fixture.config.clone())
        .with_session(fixture.session.clone());
    let (_stop, mut cancel) = watch::channel(false);
    let mut rounds = 0;
    let mut compressions = 0;
    let mut completed_compressions = 0;
    let run = fixture.run(&tools, &mut cancel, |event| match event {
        EngineEvent::RoundStart => rounds += 1,
        EngineEvent::CompressStart => compressions += 1,
        EngineEvent::CompressDone { success: true, .. } => completed_compressions += 1,
        _ => {}
    });
    let mock = async {
        let (stream, request) = read_request(&provider).await;
        assert_eq!(request["stream"], true);
        let schema = estimate_tools_tokens(request["tools"].as_array().unwrap());
        let before = estimate_messages_tokens(request["messages"].as_array().unwrap()) + schema;
        // 参数用尽余量后，受保护的文件预览会使请求超限。压缩旧历史足以释放容量。
        let padding_tokens = budget.input_budget.checked_sub(before).unwrap();
        let call = sse_tool_call(
            0,
            "protected",
            "read_file",
            json!({
                "file_path": path, "padding": "x".repeat(padding_tokens * 7 / 2)
            }),
        );
        respond_sse(stream, json!({"tool_calls": [call]}), "tool_calls").await;

        let (stream, request) = read_request(&provider).await;
        assert_eq!(request["stream"], false);
        let input = request["messages"][1]["content"].as_str().unwrap();
        assert!(input.contains(marker));
        assert!(!input.contains("fixture question"));
        assert!(!input.contains("protected.txt"));
        let summary = json!({"choices": [{"message": {"content":
            json!({"title": "Earlier history", "summary": [marker]}).to_string()
        }}]});
        respond(stream, "200 OK", "application/json", &summary.to_string()).await;

        let (stream, request) = read_request(&provider).await;
        assert_eq!(request["stream"], true);
        let rebuilt = request["messages"].as_array().unwrap();
        assert!(estimate_messages_tokens(rebuilt) + schema <= budget.input_budget);
        let disk = fixture.on_disk();
        assert_eq!(disk.compress_round, 1);
        assert_batch(
            &disk.messages,
            &[("protected", ToolExecutionStatus::Success)],
        );
        assert_eq!(rebuilt.len(), disk.messages.len() + 2);
        assert_eq!(&rebuilt[2..], &build_history_messages(&disk));
        let call = sse_tool_call(
            0,
            "oversized",
            "read_file",
            json!({
                "file_path": path, "padding": "x".repeat(100_000)
            }),
        );
        respond_sse(stream, json!({"tool_calls": [call]}), "tool_calls").await;

        let (_, unexpected) = read_request(&provider).await;
        panic!(
            "preflight sent an extra request with stream={}",
            unexpected["stream"]
        );
    };
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::select! {
            biased;
            _ = mock => unreachable!(),
            result = run => result,
        }
    })
    .await
    .expect("P2.3 hard budget fixture timed out");
    let Err(error) = result else {
        panic!("protected tool arguments must exceed the hard input budget");
    };
    assert!(error.to_string().contains("超过模型输入预算"));
    assert_eq!((rounds, compressions, completed_compressions), (2, 1, 1));
    let disk = fixture.on_disk();
    assert_eq!(disk.compress_round, 1);
    assert_eq!(disk.messages.len(), 6);
    assert_failed_reply(&fixture, "", "超出模型输入预算");
    let path = fixture
        .config
        .get()
        .session_path()
        .join("current/main.json");
    let raw: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(raw["turns"].as_array().unwrap().len(), 1);
    assert_eq!(raw["turns"][0]["status"], "failed");
    assert_eq!(raw["turns"][0]["messages"].as_array().unwrap().len(), 5);
    assert_batch(
        &disk.messages[..3],
        &[("protected", ToolExecutionStatus::Success)],
    );
    assert!(
        matches!(&disk.messages[3], Message::Assistant { tool_calls: Some(calls), .. }
        if calls.len() == 1 && calls[0].id == "oversized")
    );
    for (id, index) in [("protected", 2), ("oversized", 4)] {
        let Message::Tool {
            artifact: Some(reference),
            content,
            model_projection: None,
            status: Some(ToolExecutionStatus::Success),
            tool_call_id,
            ..
        } = &disk.messages[index]
        else {
            panic!("{id} must retain its original artifact preview");
        };
        assert_eq!(tool_call_id, id);
        assert_eq!(*content, build_preview(&reference.id, &original).unwrap());
        assert_eq!(
            fixture
                .session
                .read_tool_artifact(&reference.id, 0, 20_000)
                .unwrap()
                .content,
            original
        );
    }
}

#[tokio::test]
async fn p4_replaces_complete_old_write_and_recalls_saved_arguments() {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = Fixture::with_config(&provider, |cfg| {
        cfg.models[0].context_window = Some(18_000);
        cfg.models[0].max_output_tokens = Some(512);
        cfg.models[0].tool_context_chain_merge = true;
        cfg.session_memory.safety_margin_ratio = 0.0;
        cfg.session_memory.compress_threshold = 0;
        cfg.session_memory.compress_trigger_ratio = 1.0;
        cfg.session_memory.preserve_recent_rounds = 5;
        cfg.session_memory.tool_context_mode = ToolContextMode::Auto;
    });
    let original = "旧写入内容".repeat(4_000);
    let args = json!({"file_path":"previous.txt", "content":original});
    let receipt = format!(
        "文件 {} 写入成功",
        fixture.root.join("previous.txt").display()
    );
    let cfg = fixture.config.get();
    let budget = ContextBudget::from_config(cfg.active_model_config(), &cfg.session_memory);
    let marker = "重组测试的旧消息";
    let old_text = format!("{marker}\n{}", "早".repeat(4_000));
    let mut history = vec![desktop_input(&old_text, "")];
    for index in 0..4 {
        let mut origin = MessageOrigin::desktop_owner();
        origin.run_id = Some(format!("stored_run_{index}"));
        let (name, arguments, output) = if index == 0 {
            ("write_file", args.clone(), receipt.as_str())
        } else {
            ("list_scheduled_tasks", json!({}), "当前无定时任务")
        };
        let call = crate::llm::ToolCall {
            id: format!("stored_call_{index}"),
            name: name.into(),
            arguments,
        };
        let mut result = history::tool_entry(
            &call.id,
            name,
            call.arguments.clone(),
            true,
            output,
            None,
            &origin,
        );
        if let Message::Tool { status, .. } = &mut result {
            *status = Some(ToolExecutionStatus::Success);
        }
        let response = |message: &str, tool_calls| ChatResult {
            message: message.into(),
            thought: String::new(),
            tool_calls,
            usage: Default::default(),
            model: String::new(),
        };
        let mut done = origin.clone();
        done.extra.insert("run_status".into(), json!("completed"));
        history.extend([
            history::user_entry("处理上一项工作", Some(origin.clone()), ""),
            history::assistant_entry(&response("执行之前的说明", vec![call]), &origin),
            result,
            history::assistant_entry(&response("上一项工作完成", Vec::new()), &done),
        ]);
    }
    fixture.session.update_current_session(&history).unwrap();
    let tools = crate::tool::ToolSet::new()
        .with_config(fixture.config.clone())
        .with_session(fixture.session.clone());
    let (_stop, mut cancel) = watch::channel(false);
    let mut work = String::new();
    let run = fixture.run(&tools, &mut cancel, |_| {});
    let mock = async {
        let (stream, first) = read_request(&provider).await;
        let messages = first["messages"].as_array().unwrap();
        let record = messages
            .iter()
            .find(|message| {
                message["role"] == "assistant"
                    && message["content"]
                        .as_str()
                        .is_some_and(|content| content.contains("stored_call_0"))
            })
            .expect("缺少已合并工作记录");
        let native = build_history_messages(&fixture.on_disk());
        let saved_tokens =
            estimate_messages_tokens(&native[2..4]) - estimate_message_tokens(record);
        assert!(saved_tokens > 10_000);
        println!("P4 单批旧写入估算节省 {saved_tokens} token");
        work = record["content"].as_str().unwrap().to_owned();
        assert!(
            work.contains("执行之前的说明")
                && work.contains("previous.txt")
                && work.contains("stored_run_0")
        );
        assert!(!first.to_string().contains("旧写入内容"));
        assert_eq!(
            messages
                .iter()
                .filter(|message| message["content"] == "上一项工作完成")
                .count(),
            4
        );
        assert!(!messages
            .iter()
            .any(|message| message["tool_call_id"] == "stored_call_0"));
        for id in ["stored_call_1", "stored_call_2", "stored_call_3"] {
            let at = messages
                .iter()
                .position(|message| message["tool_calls"][0]["id"] == id)
                .unwrap();
            assert_eq!(messages[at + 1]["tool_call_id"], id);
        }
        respond_sse(stream, json!({"content":"已完成"}), "stop").await;
    };
    let (outcome, ()) =
        tokio::time::timeout(Duration::from_secs(15), async { tokio::join!(run, mock) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), RunOutcome::Completed);
    let saved = fixture.on_disk();
    assert_eq!(
        serde_json::to_value(&saved.messages[..history.len()]).unwrap(),
        serde_json::to_value(history).unwrap()
    );
    let Some(Message::Assistant {
        origin: Some(final_origin),
        ..
    }) = saved.messages.last()
    else {
        panic!("缺少最后的助手答复");
    };
    assert_eq!(final_origin.extra["run_status"], "completed");

    let run = fixture.run(&tools, &mut cancel, |_| {});
    let mock = async {
        let (stream, request) = read_request(&provider).await;
        let messages = request["messages"].as_array().unwrap();
        let repeated = messages
            .iter()
            .filter(|message| message["content"] == work)
            .count();
        assert_eq!(repeated, 1);
        let schema = estimate_tools_tokens(request["tools"].as_array().unwrap());
        let before = estimate_messages_tokens(messages) + schema;
        let padding = "填".repeat(budget.input_budget.checked_sub(before).unwrap() + 500);
        let recall = json!({"mode":"arguments", "tool_call_id":"stored_call_0", "run_id":"stored_run_0", "limit":64, "padding":padding});
        respond_sse(
            stream,
            json!({"tool_calls":[{
                "index":0,"id":"recalled", "type":"function",
                "function":{"name":"read_tool_result", "arguments":recall.to_string()}
            }]}),
            "tool_calls",
        )
        .await;
        let (stream, compression) = read_request(&provider).await;
        assert_eq!(compression["stream"], false);
        let transcript = compression["messages"][1]["content"].as_str().unwrap();
        assert!(transcript.contains(marker));
        assert!(!transcript.contains("previous.txt"));
        let summary = json!({"choices":[{"message":{"content":json!({"title":"旧历史", "summary":[marker]}).to_string()}}]});
        respond(stream, "200 OK", "application/json", &summary.to_string()).await;
        let (stream, second) = read_request(&provider).await;
        let after = second["messages"].as_array().unwrap();
        assert_eq!(second["stream"], true);
        assert!(estimate_messages_tokens(after) + schema <= budget.input_budget);
        assert_eq!(
            after
                .iter()
                .filter(|message| message["content"] == work)
                .count(),
            1
        );
        assert_eq!(
            after
                .iter()
                .filter(|message| message["tool_calls"][0]["id"] == "recalled")
                .count(),
            1
        );
        assert_eq!(
            after
                .iter()
                .filter(|message| message["tool_call_id"] == "recalled")
                .count(),
            1
        );
        assert_eq!(after.last().unwrap()["tool_call_id"], "recalled");
        assert!(after.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("旧写入内容"));
        respond_sse(stream, json!({"content":"已回读"}), "stop").await;
    };
    let (outcome, ()) =
        tokio::time::timeout(Duration::from_secs(15), async { tokio::join!(run, mock) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), RunOutcome::Completed);
}
