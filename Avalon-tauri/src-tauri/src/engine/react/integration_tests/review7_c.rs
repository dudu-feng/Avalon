use super::*;
use crate::channel::{
    feishu as fs,
    handle::{HandleGuard, QqHandleGuard},
    qq::official as qq,
    FeishuHandle, QqHandle,
};
use crate::engine::Engine;
use crate::tool::registry::ToolSet;
use std::future::Future;

// 只使用当前测试独占的数据根和回环 HTTP，服务循环与客户端同时推进。
struct Site {
    listener: TcpListener,
    fa: fs::api::FeishuApi,
    qa: qq::QqApi,
}
impl Site {
    async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let fa = fs::api::FeishuApi::new(
            http.clone(),
            &base,
            Arc::new(fs::token::TokenProvider::new(
                http.clone(),
                &base,
                "test",
                "fixture",
            )),
        );
        let qa = qq::QqApi::new(
            http.clone(),
            &base,
            Arc::new(qq::TokenProvider::new(
                http,
                &format!("{base}/token"),
                "test",
                "fixture",
            )),
        );
        Self { listener, fa, qa }
    }
    fn handles(&self) -> (Arc<FeishuHandle>, Arc<QqHandle>) {
        let fh = Arc::new(FeishuHandle::new());
        let qh = Arc::new(QqHandle::new());
        fh.set(self.fa.clone());
        qh.set(self.qa.clone());
        (fh, qh)
    }
    async fn serve<F: Future>(
        &self,
        work: F,
        mut route: impl FnMut(&str, &Value, usize) -> Reply,
    ) -> (F::Output, Vec<(String, Value)>) {
        let mut seen = vec![];
        tokio::pin!(work);
        let server = async {
            loop {
                let socket = self.listener.accept().await.unwrap().0;
                let mut r = BufReader::new(socket);
                let mut line = String::new();
                r.read_line(&mut line).await.unwrap();
                let path = line.split_whitespace().nth(1).unwrap().to_owned();
                let mut n = 0;
                loop {
                    line.clear();
                    assert!(r.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((key, len)) = line.split_once(':') {
                        if key.eq_ignore_ascii_case("content-length") {
                            n = len.trim().parse().unwrap();
                        }
                    }
                }
                let mut body = vec![0; n];
                r.read_exact(&mut body).await.unwrap();
                let value = if body.is_empty() {
                    Value::Null // 图片下载 GET
                } else {
                    serde_json::from_slice(&body).unwrap()
                };
                let socket = r.into_inner();
                let reply = if path.contains("token") {
                    Reply::Json(
                        json!({"code":0,"tenant_access_token":"test","expire":7200,"access_token":"test","expires_in":7200}),
                    )
                } else {
                    let reply = route(&path, &value, seen.len());
                    seen.push((path, value));
                    reply
                };
                match reply {
                    Reply::Png => {
                        let mut png = std::io::Cursor::new(Vec::new());
                        image::DynamicImage::new_rgb8(2, 2)
                            .write_to(&mut png, image::ImageFormat::Png)
                            .unwrap();
                        let mut socket = socket;
                        let header = format!("HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", png.get_ref().len());
                        socket.write_all(header.as_bytes()).await.unwrap();
                        socket.write_all(png.get_ref()).await.unwrap();
                        socket.shutdown().await.unwrap();
                    }
                    Reply::Model(delta, reason) => respond_sse(socket, delta, reason).await,
                    Reply::Json(v) => {
                        respond(socket, "200 OK", "application/json", &v.to_string()).await
                    }
                }
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::select! { v=&mut work=>v, _=server=>unreachable!() }
        })
        .await
        .expect("回环服务或被测任务未完成");
        (result, seen)
    }
}
mod gateway;

enum Reply {
    Png,
    Model(Value, &'static str),
    Json(Value),
}
fn good() -> Reply {
    Reply::Json(json!({"code":0,"id":"reply","data":{"message_id":"om_reply","card_id":"card"}}))
}
fn answer(path: &str, _: &Value, _: usize) -> Reply {
    if path.ends_with("completions") {
        Reply::Model(json!({"content":"fixture reply"}), "stop")
    } else {
        good()
    }
}
fn engine(f: &Fixture) -> Arc<Engine> {
    engine_with(
        f,
        Arc::new(
            ToolSet::new()
                .with_config(f.config.clone())
                .with_contacts(f.contacts.clone()),
        ),
        f.session.clone(),
        f.contacts.clone(),
    )
}
fn engine_with(
    f: &Fixture,
    tools: Arc<dyn ToolRegistry>,
    session: Arc<FileSessionStore>,
    contacts: Arc<ContactStore>,
) -> Arc<Engine> {
    Arc::new(Engine::new(
        f.config.clone(),
        f.llm.clone(),
        Arc::new(PromptAssembler::new(Arc::new(SoulRegistry::new(
            f.root.join("soul"),
        )))),
        tools,
        session,
        f.usage.clone(),
        Arc::new(f.vision.snapshot(f.config.get())),
        contacts,
    ))
}
fn reopened_engine(f: &Fixture) -> Arc<Engine> {
    let cfg = f.config.get();
    let (index, _) = vector::build(&cfg, EmbedderHandle::new(cfg.clone())).unwrap();
    let session = Arc::new(FileSessionStore::new(
        f.config.clone(),
        f.llm.clone(),
        index,
    ));
    let contacts = Arc::new(ContactStore::new(f.root.join("contacts.json")));
    engine_with(
        f,
        Arc::new(
            ToolSet::new()
                .with_config(f.config.clone())
                .with_contacts(contacts.clone()),
        ),
        session,
        contacts,
    )
}
#[derive(Clone, Copy, Debug)]
enum Kind {
    Feishu,
    Qq,
    Group,
}
enum Handler {
    Feishu(fs::handler::MessageHandler),
    Qq(qq::MessageHandler),
}
impl Handler {
    fn new(kind: Kind, f: &Fixture, site: &Site, engine: Arc<Engine>, app: &str) -> Self {
        match kind {
            Kind::Feishu => {
                let mut cfg = f.config.get().feishu;
                cfg.app_id = app.into();
                cfg.processing_reaction.clear();
                cfg.queued_reaction.clear();
                cfg.done_reaction.clear();
                cfg.failed_reaction.clear();
                Self::Feishu(fs::handler::MessageHandler::new(
                    engine,
                    site.fa.clone(),
                    cfg,
                    String::new(),
                    f.contacts.clone(),
                ))
            }
            _ => {
                let mut cfg = f.config.get().qq;
                cfg.official.app_id = app.into();
                cfg.official.stream_c2c = false;
                Self::Qq(qq::MessageHandler::new(
                    engine,
                    site.qa.clone(),
                    cfg,
                    f.contacts.clone(),
                ))
            }
        }
    }
    fn with_instance(self, instance: crate::channel::common::lifecycle::ChannelInstance) -> Self {
        match self {
            Self::Feishu(h) => Self::Feishu(h.with_instance(instance)),
            Self::Qq(h) => Self::Qq(h.with_instance(instance)),
        }
    }
    async fn handle(&self, kind: Kind, event: &str, message: &str, chat: &str) {
        match self {
            Self::Feishu(h) => h.handle(fe(event, message, chat)).await,
            Self::Qq(h) => {
                h.handle(qe(event, message, chat, matches!(kind, Kind::Group)))
                    .await
            }
        }
    }
}
fn fe(event: &str, message: &str, chat: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({"header":{"event_type":"im.message.receive_v1","event_id":event},"event":{"sender":{"sender_type":"user","sender_id":{"open_id":"ou_A"}},"message":{"message_id":message,"chat_id":chat,"chat_type":"p2p","message_type":"text","content":"{\"text\":\"fixture accepted\"}"}}})).unwrap()
}
fn qe(event: &str, message: &str, chat: &str, group: bool) -> qq::proto::GatewayEvent {
    qq::proto::GatewayEvent {
        id: Some(event.into()),
        t: if group {
            "GROUP_AT_MESSAGE_CREATE"
        } else {
            "C2C_MESSAGE_CREATE"
        }
        .into(),
        d: json!({"id":message,"author":{"user_openid":chat,"member_openid":"U1"},"group_openid":chat,"content":"fixture accepted"}),
    }
}
fn model_count(log: &[(String, Value)]) -> usize {
    log.iter()
        .filter(|(p, _)| p.ends_with("completions"))
        .count()
}
fn user_count(f: &Fixture) -> usize {
    f.on_disk()
        .messages
        .iter()
        .filter(|m| matches!(m, Message::User { .. }))
        .count()
}

#[tokio::test]
async fn review8_renamed_model_reopens_on_the_same_service() {
    let a = Site::new().await;
    let b = Site::new().await;
    let f = Fixture::with_config(&a.listener, |cfg| {
        let mut second = cfg.models[0].clone();
        second.name = "B".into();
        second.url = format!("http://{}", b.listener.local_addr().unwrap());
        cfg.models.push(second);
        cfg.active_model = "B".into();
        cfg.vision.model = "B".into();
    });
    let mut edited = f.config.editable();
    edited.models[1].name = "B2".into();
    edited.active_model = "B2".into();
    edited.vision.model = "B2".into();
    f.config.save(edited).unwrap();
    let path = f.config.get().config_path;
    let mut saved: crate::config::AppConfig =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    saved.config_path = path;
    let reopened = crate::config::ConfigStore::from_config(saved);
    assert_eq!(reopened.get().active_model_config().unwrap().name, "B2");
    assert_eq!(reopened.get().vision.model, "B2");
    let cfg = reopened.get();
    let (index, _) = vector::build(&cfg, EmbedderHandle::new(cfg.clone())).unwrap();
    let session = Arc::new(FileSessionStore::new(
        reopened.clone(),
        f.llm.clone(),
        index,
    ));
    let runner = Engine::new(
        reopened.clone(),
        f.llm.clone(),
        Arc::new(PromptAssembler::new(Arc::new(SoulRegistry::new(
            f.root.join("soul"),
        )))),
        Arc::new(
            ToolSet::new()
                .with_config(reopened)
                .with_contacts(f.contacts.clone()),
        ),
        session,
        f.usage.clone(),
        Arc::new(f.vision.snapshot(cfg)),
        f.contacts.clone(),
    );
    let (result, calls) = b
        .serve(
            runner.run_with_input(
                UserInput::plain("synthetic rename"),
                RunContext::desktop("review8-rename"),
                |_| {},
            ),
            answer,
        )
        .await;
    assert_eq!(result.unwrap(), RunOutcome::Completed);
    assert_eq!(model_count(&calls), 1);
    assert!(
        tokio::time::timeout(Duration::from_millis(30), a.listener.accept())
            .await
            .is_err()
    );
    println!("review8 rename reopen: service A=0, service B2=1, vision=B2");
}

// 仅子进程改变启动目录与开发根，父测试及并行测试的环境不变。
#[tokio::test]
async fn review8_inbound_launch_child() {
    let Some(root) = std::env::var_os("AVALON_REVIEW8_CHILD_ROOT") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let provider = std::env::var("AVALON_REVIEW8_CHILD_PROVIDER").unwrap();
    let kind = if std::env::var("AVALON_REVIEW8_CHILD_KIND").unwrap() == "feishu" {
        Kind::Feishu
    } else {
        Kind::Qq
    };
    let unused = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Fixture::with_config(&unused, |cfg| {
        cfg.config_path = root.join("synthetic.toml");
        cfg.paths.data_root = if std::env::var("AVALON_REVIEW8_CHILD_LAYOUT").unwrap() == "default"
        {
            Default::default()
        } else {
            "data".into()
        };
        cfg.paths.file_root = root.join("files");
        cfg.models[0].url = provider.clone();
    });
    assert_eq!(f.config.get().data_root(), root.join("data"));
    let site = Site::new().await;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let endpoint = Site {
        listener: site.listener,
        fa: fs::api::FeishuApi::new(
            http.clone(),
            &provider,
            Arc::new(fs::token::TokenProvider::new(
                http.clone(),
                &provider,
                "test",
                "fixture",
            )),
        ),
        qa: qq::QqApi::new(
            http.clone(),
            &provider,
            Arc::new(qq::TokenProvider::new(
                http,
                &format!("{provider}/token"),
                "test",
                "fixture",
            )),
        ),
    };
    Handler::new(kind, &f, &endpoint, reopened_engine(&f), "synthetic-app")
        .handle(
            kind,
            "synthetic-event",
            "synthetic-message",
            "synthetic-chat",
        )
        .await;
}

#[tokio::test]
async fn review8_both_channels_replay_across_launch_directories_and_default_relative_roots() {
    for layout in ["default", "relative"] {
        let site = Site::new().await;
        let f = Fixture::new(&site.listener);
        std::fs::create_dir_all(f.root.join("app/src-tauri")).unwrap();
        for launch in ["launch1", "launch2"] {
            std::fs::create_dir(f.root.join(launch)).unwrap();
        }
        for kind in ["feishu", "qq"] {
            let mut counts = Vec::new();
            for launch in ["launch1", "launch1", "launch2"] {
                let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
                command
                    .args([
                        "--exact",
                        "engine::react::integration_tests::review7_c::review8_inbound_launch_child",
                        "--nocapture",
                    ])
                    .current_dir(f.root.join(launch))
                    .env("AVALON_REVIEW8_CHILD_ROOT", &f.root)
                    .env(
                        "AVALON_REVIEW8_CHILD_PROVIDER",
                        format!("http://{}", site.listener.local_addr().unwrap()),
                    )
                    .env("AVALON_REVIEW8_CHILD_KIND", kind)
                    .env("AVALON_REVIEW8_CHILD_LAYOUT", layout)
                    .env("CARGO_MANIFEST_DIR", f.root.join("app/src-tauri"));
                for key in [
                    "AVALON_LOCAL_TESTS",
                    "AVALON_SESSION_SAMPLE",
                    "AVALON_CONFIG_PATH",
                    "AVALON_LLM_API_KEY",
                    "AVALON_FEISHU_APP_SECRET",
                    "AVALON_QQ_APP_SECRET",
                    "AVALON_QQ_ONEBOT_TOKEN",
                    "ANYSEARCH_API_KEY",
                ] {
                    command.env_remove(key);
                }
                let (output, calls) = site.serve(command.output(), answer).await;
                let output = output.unwrap();
                assert!(
                    output.status.success(),
                    "child failed: {} {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(
                    String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                    "子测试必须真实命中"
                );
                counts.push((model_count(&calls), calls.len() - model_count(&calls)));
            }
            assert_eq!(counts[0].0, 1, "{kind}/{layout}: 首次正常执行");
            assert!(counts[0].1 > 0, "{kind}/{layout}: 首次确有业务 POST");
            assert_eq!(
                &counts[1..],
                &[(0, 0), (0, 0)],
                "{kind}/{layout}: 重开及换启动目录均无业务副作用"
            );
            println!("review8 {kind}/{layout}: (model, business POST) = {counts:?}");
        }
    }
}

#[tokio::test]
async fn auto_inbound_legacy_claims_do_not_reach_either_channel_model_or_delivery() {
    let site = Site::new().await;
    let f = Fixture::with_config(&site.listener, |cfg| {
        cfg.paths.data_root = cfg.config_path.parent().unwrap().join("data");
    });
    let legacy = crate::channel::common::inbound::InboundStore::new(&f.root);
    for (channel, chat_type, kind) in [("feishu", "p2p", Kind::Feishu), ("qq", "c2c", Kind::Qq)] {
        assert!(legacy
            .claim(channel, "app-A", chat_type, "chat-A", "old")
            .unwrap());
        let h = Handler::new(kind, &f, &site, reopened_engine(&f), "app-A");
        let (_, calls) = site
            .serve(h.handle(kind, "redelivered", "old", "chat-A"), answer)
            .await;
        assert!(calls.is_empty(), "旧消息不能触发模型或渠道业务请求");
    }
    assert_eq!(user_count(&f), 0);
}

async fn replay(kind: Kind) {
    let site = Site::new().await;
    let f = Fixture::new(&site.listener);
    let e = engine(&f);
    let h = Handler::new(kind, &f, &site, e.clone(), "app-A");
    let (_, first) = site
        .serve(h.handle(kind, "event-a", "om_one", "chat-A"), answer)
        .await;
    assert_eq!(model_count(&first), 1);
    let (_, duplicate) = site
        .serve(
            async {
                h.handle(kind, "event-a", "om_one", "chat-A").await;
                h.handle(kind, "event-b", "om_one", "chat-A").await;
                h.handle(kind, "", "om_one", "chat-A").await;
                let rebuilt = reopened_engine(&f);
                Handler::new(kind, &f, &site, rebuilt.clone(), "app-A")
                    .handle(kind, "event-c", "om_one", "chat-A")
                    .await;
                assert_eq!(rebuilt.pending_count(), 0);
            },
            answer,
        )
        .await;
    assert_eq!(
        model_count(&duplicate),
        0,
        "{kind:?}: 同一业务消息换事件和重开不得执行"
    );
    assert!(duplicate.is_empty(), "重放不得引起任何外发");
    assert_eq!(user_count(&f), 1);
    // 正文相同、真实消息不同，必须仍然正常执行。
    let (_, fresh) = site
        .serve(h.handle(kind, "event-a", "om_two", "chat-A"), answer)
        .await;
    assert_eq!(model_count(&fresh), 1, "不能把事件 ID 或正文当业务键");
    assert_eq!(user_count(&f), 2);
    assert_eq!(e.pending_count(), 0);
}
#[tokio::test]
async fn feishu_replay_survives_changed_event_and_reopen() {
    replay(Kind::Feishu).await;
}
#[tokio::test]
async fn qq_replay_survives_changed_event_and_reopen() {
    replay(Kind::Qq).await;
}
#[tokio::test]
async fn qq_group_replay_survives_changed_event_and_reopen() {
    replay(Kind::Group).await;
}

#[tokio::test]
async fn concurrent_handlers_claim_only_one_business_message() {
    for kind in [Kind::Feishu, Kind::Qq, Kind::Group] {
        let site = Site::new().await;
        let f = Fixture::new(&site.listener);
        let e = engine(&f);
        let a = Handler::new(kind, &f, &site, e.clone(), "app-A");
        let b = Handler::new(kind, &f, &site, e.clone(), "app-A");
        let (_, log) = site
            .serve(
                async {
                    tokio::join!(
                        a.handle(kind, "a", "om_one", "chat-A"),
                        b.handle(kind, "b", "om_one", "chat-A")
                    );
                },
                answer,
            )
            .await;
        assert_eq!(model_count(&log), 1, "{kind:?}: 跨 handler 独占领取");
        assert_eq!(user_count(&f), 1);
        assert_eq!(e.pending_count(), 0);
    }
}
#[tokio::test]
async fn business_key_separates_accounts_chats_and_message_ids() {
    for kind in [Kind::Feishu, Kind::Qq, Kind::Group] {
        let site = Site::new().await;
        let f = Fixture::new(&site.listener);
        let e = engine(&f);
        let a = Handler::new(kind, &f, &site, e.clone(), "app-A");
        let b = Handler::new(kind, &f, &site, e.clone(), "app-B");
        let (_, log) = site
            .serve(
                async {
                    a.handle(kind, "same-event", "om_one", "chat-A").await;
                    a.handle(kind, "same-event", "om_two", "chat-A").await;
                    a.handle(kind, "same-event", "om_one", "chat-B").await;
                    b.handle(kind, "same-event", "om_one", "chat-A").await;
                },
                answer,
            )
            .await;
        assert_eq!(model_count(&log), 4, "{kind:?}: 四个不同业务键均须处理");
        assert_eq!(user_count(&f), 4);
        assert_eq!(e.pending_count(), 0);
    }
}
#[tokio::test]
async fn delayed_old_guards_leave_replacement_handles_online() {
    let old = Site::new().await;
    let new = Site::new().await;
    let (fh, qh) = old.handles();
    let fg = HandleGuard::new(fh.clone());
    let qg = QqHandleGuard::new(qh.clone());
    fh.clear();
    qh.clear();
    fh.set(new.fa.clone());
    qh.set(new.qa.clone());
    drop(fg);
    drop(qg);
    assert!(fh.is_online(), "旧飞书 guard 不得清新槽位");
    assert!(qh.is_online(), "旧 QQ guard 不得清新槽位");
    let ((a, b), log) = new
        .serve(
            async {
                (
                    fh.send(&fs::api::Target::User("ou_A".into()), "notice")
                        .await,
                    qh.send_to(
                        &qq::proto::Target::new(qq::proto::ChatType::C2c, "U1"),
                        "notice",
                        None,
                    )
                    .await,
                )
            },
            |_, _, _| good(),
        )
        .await;
    assert!(a.is_ok() && b.is_ok());
    assert_eq!(log.len(), 2);
    assert!(
        tokio::time::timeout(Duration::from_millis(30), old.listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn detached_old_handler_cannot_reply_after_parent_stops() {
    let site = Site::new().await;
    let f = Fixture::new(&site.listener);
    let e = engine(&f);
    let instance = crate::channel::common::lifecycle::ChannelInstance::new();
    let old = match Handler::new(Kind::Feishu, &f, &site, e.clone(), "app-A") {
        Handler::Feishu(h) => Handler::Feishu(h.with_instance(instance.clone())),
        _ => unreachable!(),
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let parent = tokio::spawn(async move {
        let _guard = instance.guard();
        let child =
            tokio::spawn(async move { old.handle(Kind::Feishu, "old", "om_one", "chat-A").await });
        tx.send(child).unwrap();
        std::future::pending::<()>().await;
    });
    let child = rx.await.unwrap();
    let (first, _) = tokio::time::timeout(Duration::from_secs(5), read_request(&site.listener))
        .await
        .unwrap();
    parent.abort();
    let _ = parent.await;
    let (_, log) = site
        .serve(
            async {
                respond_sse(first, json!({"content":"late old"}), "stop").await;
                child.await.unwrap();
            },
            answer,
        )
        .await;
    assert!(
        log.is_empty(),
        "停止后旧任务不得开始回复或过程卡片提交: {log:?}"
    );
    assert_eq!(e.pending_count(), 0);
    assert!(e.active_runs().is_empty());
}

#[tokio::test]
async fn replay_does_not_repeat_cross_channel_tool_and_new_message_rechecks_owner() {
    let site = Site::new().await;
    let f = Fixture::new(&site.listener);
    let mut total_posts = 0;
    for pass in 0..3 {
        let cfg = f.config.get();
        let (index, _) = vector::build(&cfg, EmbedderHandle::new(cfg.clone())).unwrap();
        let session = Arc::new(FileSessionStore::new(
            f.config.clone(),
            f.llm.clone(),
            index,
        ));
        let contacts = Arc::new(ContactStore::new(f.root.join("contacts.json")));
        if contacts.owner_open_id("feishu").is_none() {
            contacts
                .bind_owner("feishu", None, "ou_A", "oc_chat-A", None, None)
                .unwrap();
        }
        let (_, qh) = site.handles();
        let tools = Arc::new(
            ToolSet::new()
                .with_config(f.config.clone())
                .with_contacts(contacts.clone())
                .with_qq(qh),
        );
        let e = engine_with(&f, tools, session, contacts.clone());
        let mut config = cfg.feishu;
        config.app_id = "app-A".into();
        config.processing_reaction.clear();
        config.queued_reaction.clear();
        config.done_reaction.clear();
        config.failed_reaction.clear();
        let h = fs::handler::MessageHandler::new(
            e.clone(),
            site.fa.clone(),
            config,
            String::new(),
            contacts.clone(),
        );
        // 撤权必须用全新业务锚点，否则去重会把 P3 回归隐藏。
        let message = if pass == 2 { "om_new" } else { "om_one" };
        let mut rounds = 0;
        let (_, log) = site.serve(h.handle(fe("event", message, "chat-A")), |path, _, _| {
            if path.ends_with("completions") {
                rounds += 1;
                if rounds == 1 {
                    assert!(contacts.is_owner("feishu", "ou_A"));
                    if pass == 2 {
                        contacts.unbind_owner("feishu", None).unwrap();
                        contacts
                            .bind_owner("feishu", None, "ou_B", "oc_chat-B", Some("B"), None)
                            .unwrap();
                    }
                    Reply::Model(json!({"tool_calls":[sse_tool_call(0,"send","qq_send_to",json!({"chat_type":"c2c","chat_id":"U1","text":"duplicate action"}))]}), "tool_calls")
                } else { answer(path, &Value::Null, 0) }
            } else { good() }
        }).await;
        let posts = log
            .iter()
            .filter(|(p, _)| p == "/v2/users/U1/messages")
            .count();
        assert_eq!(
            posts,
            usize::from(pass == 0),
            "pass={pass}: 重放与撤权都不得再次外发"
        );
        assert_eq!(rounds, if pass == 1 { 0 } else { 2 });
        total_posts += posts;
        assert_eq!(e.pending_count(), 0);
        assert!(e.active_runs().is_empty());
    }
    assert_eq!(total_posts, 1);
    assert_eq!(user_count(&f), 2);
}

async fn wait_until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("未到达测试屏障");
}

#[tokio::test]
async fn stopped_instance_cancels_slot_waiters_and_reopened_inflight_message() {
    for kind in [Kind::Feishu, Kind::Qq, Kind::Group] {
        let site = Site::new().await;
        let f = Fixture::new(&site.listener);
        let e = engine(&f);
        let instance = crate::channel::common::lifecycle::ChannelInstance::new();
        let h = Arc::new(
            Handler::new(kind, &f, &site, e.clone(), "app-A").with_instance(instance.clone()),
        );
        let first_handler = h.clone();
        let first = tokio::spawn(async move {
            first_handler
                .handle(kind, "first", "om_first", "chat-A")
                .await
        });
        let (held_model, _) =
            tokio::time::timeout(Duration::from_secs(5), read_request(&site.listener))
                .await
                .unwrap();
        let second_handler = h.clone();
        let second = tokio::spawn(async move {
            second_handler
                .handle(kind, "second", "om_second", "chat-A")
                .await
        });
        // 两个持久占位写完才撤销，第二条此时在 handler 的 slot 等待。
        wait_until(|| {
            std::fs::read_dir(f.root.join("channels/inbound-v1"))
                .unwrap()
                .count()
                == 2
        })
        .await;
        instance.cancel();
        let rebuilt = reopened_engine(&f);
        let new = Handler::new(kind, &f, &site, rebuilt.clone(), "app-A");
        let (_, log) = site
            .serve(
                async {
                    tokio::try_join!(first, second).unwrap();
                    new.handle(kind, "replayed-a", "om_first", "chat-A").await;
                    new.handle(kind, "replayed-b", "om_second", "chat-A").await;
                },
                answer,
            )
            .await;
        drop(held_model);
        assert!(
            log.is_empty(),
            "{kind:?}: 已撤销和处理中重开均不能新提交: {log:?}"
        );
        assert_eq!(e.pending_count(), 0);
        assert!(e.active_runs().is_empty());
        assert_eq!(rebuilt.pending_count(), 0);
        // 新实例的新消息仍可工作，取消不扩散到未来生命周期。
        let (_, log) = site
            .serve(new.handle(kind, "fresh", "om_fresh", "chat-A"), answer)
            .await;
        assert_eq!(model_count(&log), 1);
    }
}

#[tokio::test]
async fn external_cancel_removes_engine_queue_ticket_without_stopping_desktop() {
    let site = Site::new().await;
    let f = Fixture::new(&site.listener);
    let e = engine(&f);
    let desktop_engine = e.clone();
    let desktop = tokio::spawn(async move {
        desktop_engine
            .run_with_input(
                UserInput::plain("desktop work"),
                RunContext::desktop("desktop-held"),
                |_| {},
            )
            .await
    });
    let (held, _) = read_request(&site.listener).await;
    let instance = crate::channel::common::lifecycle::ChannelInstance::new();
    let queued_engine = e.clone();
    let receiver = instance.cancelled();
    let queued = tokio::spawn(async move {
        queued_engine
            .run_with_input_cancelled(
                UserInput::plain("queued channel work"),
                RunContext::desktop("channel-queued"),
                receiver,
                |_| {},
            )
            .await
    });
    wait_until(|| e.active_runs().len() == 2 && e.pending_count() == 2).await;
    instance.cancel();
    // 等候票据被释放，但停止历史仍需等待桌面轮次的单写者锁。
    wait_until(|| e.pending_count() <= 2).await;
    let ((desktop_result, channel_result), log) = site
        .serve(
            async {
                respond_sse(held, json!({"content":"desktop finished"}), "stop").await;
                (desktop.await.unwrap(), queued.await.unwrap())
            },
            answer,
        )
        .await;
    assert!(matches!(desktop_result.unwrap(), RunOutcome::Completed));
    assert!(matches!(channel_result.unwrap(), RunOutcome::Stopped));
    assert!(log.is_empty(), "排队取消不得请求模型");
    assert_eq!(e.pending_count(), 0);
    assert!(e.active_runs().is_empty());
    assert_eq!(user_count(&f), 2, "已进入Engine的取消输入须保留");
}

#[tokio::test]
async fn cancellation_keeps_started_tool_result_pair_and_cleans_run() {
    let site = Site::new().await;
    let f = Fixture::new(&site.listener);
    let tools = Arc::new(FixtureTools::default());
    let e = engine_with(&f, tools.clone(), f.session.clone(), f.contacts.clone());
    let instance = crate::channel::common::lifecycle::ChannelInstance::new();
    let running = e.clone();
    let receiver = instance.cancelled();
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = events.clone();
    let task = tokio::spawn(async move {
        running
            .run_with_input_cancelled(
                UserInput::plain("fixture question"),
                RunContext::desktop("slow-channel"),
                receiver,
                move |ev| captured.lock().unwrap().push(ev),
            )
            .await
    });
    let (request, _) = read_request(&site.listener).await;
    respond_sse(
        request,
        json!({"tool_calls":[sse_tool_call(0,"slow","read_file",json!({"path":"slow"}))]}),
        "tool_calls",
    )
    .await;
    wait_until(|| {
        events
            .lock()
            .unwrap()
            .iter()
            .any(|ev| matches!(ev, EngineEvent::ToolCall { id, .. } if id == "slow"))
    })
    .await;
    instance.cancel();
    tools.finish_slow.notify_one();
    let (result, log) = site.serve(task, answer).await;
    assert!(matches!(result.unwrap().unwrap(), RunOutcome::Stopped));
    assert!(log.is_empty());
    let saved = f.on_disk();
    let assistant = saved.messages.iter().filter(|m| matches!(m, Message::Assistant { tool_calls: Some(calls), .. } if calls.iter().any(|call| call.id == "slow"))).count();
    let results = saved
        .messages
        .iter()
        .filter(|m| matches!(m, Message::Tool { tool_call_id, .. } if tool_call_id == "slow"))
        .count();
    assert_eq!(assistant, 1);
    assert_eq!(results, 1);
    assert_eq!(e.pending_count(), 0);
    assert!(e.active_runs().is_empty());
}

#[tokio::test]
async fn authorization_cancellation_after_token_wait_starts_no_business_post() {
    use crate::channel::common::lifecycle::{AuthorizationCancelled, ChannelInstance};
    for feishu in [true, false] {
        let site = Site::new().await;
        let (fh, qh) = site.handles();
        let source = ChannelInstance::new();
        let scoped = source.clone();
        let work = tokio::spawn(async move {
            scoped
                .scope(async {
                    if feishu {
                        fh.send(&fs::api::Target::User("ou_A".into()), "must not send")
                            .await
                    } else {
                        qh.send_to(
                            &qq::proto::Target::new(qq::proto::ChatType::C2c, "U1"),
                            "must not send",
                            None,
                        )
                        .await
                    }
                })
                .await
        });
        // HTTP令牌请求完整读取后再撤销源实例，随后返回成功令牌。
        let (socket, path, _) = next_http(&site.listener).await;
        assert!(path.contains("token"));
        source.cancel();
        let (result, log) = site.serve(async {
            respond(socket, "200 OK", "application/json", r#"{"code":0,"tenant_access_token":"test","expire":7200,"access_token":"test","expires_in":7200}"#).await;
            work.await.unwrap()
        }, answer).await;
        assert!(result.unwrap_err().is::<AuthorizationCancelled>());
        assert!(log.is_empty());
    }
}

async fn next_http(listener: &TcpListener) -> (TcpStream, String, Value) {
    let socket = listener.accept().await.unwrap().0;
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let path = line.split_whitespace().nth(1).unwrap().to_owned();
    let mut size = 0;
    loop {
        line.clear();
        assert!(reader.read_line(&mut line).await.unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                size = value.trim().parse().unwrap();
            }
        }
    }
    let mut body = vec![0; size];
    reader.read_exact(&mut body).await.unwrap();
    (
        reader.into_inner(),
        path,
        serde_json::from_slice(&body).unwrap(),
    )
}

#[tokio::test]
async fn late_cancelled_install_and_owned_guard_cannot_touch_new_slot() {
    use crate::channel::common::lifecycle::ChannelInstance;
    let old = Site::new().await;
    let new = Site::new().await;
    let fh = Arc::new(FeishuHandle::new());
    let qh = Arc::new(QqHandle::new());
    let old_instance = ChannelInstance::new();
    old_instance.cancel();
    let new_instance = ChannelInstance::new();
    fh.set_owned(new.fa.clone(), new_instance.clone());
    qh.set_owned(new.qa.clone(), new_instance.clone());
    fh.set_owned(old.fa.clone(), old_instance.clone());
    qh.set_owned(old.qa.clone(), old_instance.clone());
    drop(HandleGuard::owned(fh.clone(), &old_instance));
    drop(QqHandleGuard::owned(qh.clone(), &old_instance));
    assert!(fh.is_online() && qh.is_online());
    assert!(new_instance.is_current());
    let ((a, b), log) = new
        .serve(
            async {
                (
                    fh.send(&fs::api::Target::User("ou_A".into()), "current")
                        .await,
                    qh.send_to(
                        &qq::proto::Target::new(qq::proto::ChatType::C2c, "U1"),
                        "current",
                        None,
                    )
                    .await,
                )
            },
            |_, _, _| good(),
        )
        .await;
    assert!(a.is_ok() && b.is_ok());
    assert_eq!(log.len(), 2);
}

#[tokio::test]
async fn execution_revocation_blocks_fallback_but_keeps_submitted_receipt() {
    use crate::channel::common::lifecycle::{AuthorizationCancelled, ExecutionAuthorization};
    use std::sync::atomic::{AtomicBool, Ordering};
    for feishu in [true, false] {
        for reject in [true, false] {
            let site = Site::new().await;
            let (fh, qh) = site.handles();
            let allowed = Arc::new(AtomicBool::new(true));
            let check = allowed.clone();
            let auth: ExecutionAuthorization = Arc::new(move || {
                if check.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    anyhow::bail!("execution revoked")
                }
            });
            let (result, log) = site
                .serve(
                    async {
                        if feishu {
                            fh.send_authorized(
                                &fs::api::Target::User("ou_A".into()),
                                "notice",
                                auth,
                            )
                            .await
                        } else {
                            qh.send_to_authorized(
                                &qq::proto::Target::new(qq::proto::ChatType::C2c, "U1"),
                                "notice",
                                None,
                                auth,
                            )
                            .await
                        }
                    },
                    |_, _, _| {
                        allowed.store(false, Ordering::SeqCst);
                        if reject {
                            Reply::Json(
                                json!({"code":230001,"message":"rejected","msg":"rejected"}),
                            )
                        } else {
                            good()
                        }
                    },
                )
                .await;
            assert_eq!(log.len(), 1, "首次明确拒绝后撤权不能再降级");
            if reject {
                let error = result.unwrap_err();
                assert!(error.is::<AuthorizationCancelled>(), "{error:#}");
                assert!(!error.is::<crate::channel::delivery::Unconfirmed>());
            } else {
                assert!(result.is_ok(), "已提交且成功回执不得因随后撤权改判");
            }
        }
    }
}
