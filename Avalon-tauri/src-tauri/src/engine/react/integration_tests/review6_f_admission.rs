use super::*;
use crate::tool::registry::ToolSet;

struct Capture(std::sync::Mutex<Vec<String>>);
static LOGS: Capture = Capture(std::sync::Mutex::new(Vec::new()));
impl log::Log for Capture {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        matches!(metadata.target(), "feishu" | "qq") && metadata.level() <= log::Level::Info
    }
    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            self.0
                .lock()
                .unwrap()
                .push(format!("{} {}", record.target(), record.args()));
        }
    }
    fn flush(&self) {}
}
#[tokio::test]
async fn admission_denials_do_not_log_accounts_or_trigger_any_downstream_action() {
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| {
        log::set_logger(&LOGS).unwrap();
        log::set_max_level(log::LevelFilter::Info);
    });
    LOGS.0.lock().unwrap().clear();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Fixture::new(&listener);
    let cfg = f.config.get();
    let vision = Arc::new(VisionService::new(
        f.config.clone(),
        f.llm.clone(),
        Arc::new(FileStore::new(cfg.paths.file_root.clone())),
        f.usage.clone(),
        None,
    ));
    let prompt = Arc::new(PromptAssembler::new(Arc::new(SoulRegistry::new(
        f.root.join("soul"),
    ))));
    let engine = Arc::new(crate::engine::Engine::new(
        f.config.clone(),
        f.llm.clone(),
        prompt,
        Arc::new(ToolSet::new()),
        f.session.clone(),
        f.usage.clone(),
        vision,
        f.contacts.clone(),
    ));
    let base = format!("http://{}", listener.local_addr().unwrap());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut feishu = cfg.feishu;
    feishu.allow_users = vec!["ou_allowed".into()];
    let api = crate::channel::feishu::api::FeishuApi::new(
        http.clone(),
        &base,
        Arc::new(crate::channel::feishu::token::TokenProvider::new(
            http.clone(),
            &base,
            "fixture",
            "fixture",
        )),
    );
    let handler = crate::channel::feishu::handler::MessageHandler::new(
        engine.clone(),
        api,
        feishu,
        String::new(),
        f.contacts.clone(),
    );
    let event = json!({"header":{"event_type":"im.message.receive_v1","event_id":"blocked-feishu"},"event":{"sender":{"sender_type":"user","sender_id":{"open_id":"ou_review6_private_account"}},"message":{"message_id":"om_blocked","chat_id":"oc_private","chat_type":"p2p","message_type":"text","content":"{\"text\":\"review6_private_body\"}"}}});
    handler.handle(serde_json::to_vec(&event).unwrap()).await;
    let mut image_event = event;
    image_event["header"]["event_id"] = json!("blocked-feishu-image");
    image_event["event"]["message"]["message_id"] = json!("om_blocked_image");
    image_event["event"]["message"]["message_type"] = json!("image");
    image_event["event"]["message"]["content"] = json!("{\"image_key\":\"img_fixture\"}");
    handler
        .handle(serde_json::to_vec(&image_event).unwrap())
        .await;
    let mut qq = cfg.qq;
    qq.allow_users = vec!["allowed".into()];
    let api = crate::channel::qq::official::api::QqApi::new(
        http.clone(),
        &base,
        Arc::new(crate::channel::qq::official::token::TokenProvider::new(
            http, &base, "fixture", "fixture",
        )),
    );
    let handler = crate::channel::qq::official::handler::MessageHandler::new(
        engine.clone(),
        api,
        qq,
        f.contacts.clone(),
    );
    handler.handle(crate::channel::qq::official::proto::GatewayEvent{id:Some("blocked-qq".into()),t:"C2C_MESSAGE_CREATE".into(),d:json!({"id":"message","author":{"user_openid":"review6_private_account"},"content":"review6_private_body"})}).await;
    handler.handle(crate::channel::qq::official::proto::GatewayEvent{id:Some("blocked-qq-image".into()),t:"C2C_MESSAGE_CREATE".into(),d:json!({"id":"message-image","author":{"user_openid":"review6_private_account"},"content":"","attachments":[{"content_type":"image/png","url":format!("{base}/fixture.png"),"filename":"fixture.png"}]})}).await;
    assert!(f.contacts.owner("feishu").is_none());
    assert!(f.contacts.owner("qq").is_none());
    assert_eq!(engine.pending_count(), 0);
    assert!(f.on_disk().messages.is_empty());
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(40), listener.accept())
            .await
            .is_err()
    );
    let logs = LOGS.0.lock().unwrap().join("\n");
    assert!(logs.contains("feishu") && logs.contains("qq") && logs.contains("白名单"));
    assert!(!logs.contains("review6_private_account"));
    assert!(!logs.contains("review6_private_body"));
}

#[tokio::test]
async fn empty_and_matching_allowlists_dispatch_bound_owner_for_both_channels() {
    for channel in ["feishu", "qq"] {
        for unrestricted in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let f = Fixture::new(&listener);
            let cfg = f.config.get();
            let engine = Arc::new(crate::engine::Engine::new(
                f.config.clone(),
                f.llm.clone(),
                Arc::new(PromptAssembler::new(Arc::new(SoulRegistry::new(
                    f.root.join("soul"),
                )))),
                Arc::new(ToolSet::new()),
                f.session.clone(),
                f.usage.clone(),
                Arc::new(f.vision.snapshot(cfg.clone())),
                f.contacts.clone(),
            ));
            let base = format!("http://{}", listener.local_addr().unwrap());
            let http = reqwest::Client::builder().no_proxy().build().unwrap();
            let id = if channel == "feishu" {
                "ou_allowed"
            } else {
                "allowed"
            };
            let allowed = if unrestricted {
                vec![]
            } else {
                vec![id.into()]
            };
            let private_chat = if channel == "feishu" {
                "oc_fixture"
            } else {
                id
            };
            f.contacts
                .bind_owner(channel, None, id, private_chat, None, None)
                .unwrap();
            let contacts = f.contacts.clone();
            let work = async {
                if channel == "feishu" {
                    let mut config = cfg.feishu.clone();
                    config.allow_users = allowed;
                    config.processing_reaction.clear();
                    config.done_reaction.clear();
                    config.failed_reaction.clear();
                    let api = crate::channel::feishu::api::FeishuApi::new(
                        http.clone(),
                        &base,
                        Arc::new(crate::channel::feishu::token::TokenProvider::new(
                            http.clone(),
                            &base,
                            "fixture",
                            "fixture",
                        )),
                    );
                    let handler = crate::channel::feishu::handler::MessageHandler::new(
                        engine.clone(),
                        api,
                        config,
                        String::new(),
                        contacts,
                    );
                    let event = json!({"header":{"event_type":"im.message.receive_v1","event_id":"allowed-feishu"},"event":{"sender":{"sender_type":"user","sender_id":{"open_id":id}},"message":{"message_id":"om_allowed","chat_id":"oc_fixture","chat_type":"p2p","message_type":"text","content":"{\"text\":\"fixture accepted\"}"}}});
                    handler.handle(serde_json::to_vec(&event).unwrap()).await;
                } else {
                    let mut config = cfg.qq.clone();
                    config.allow_users = allowed;
                    config.official.stream_c2c = false;
                    let api = crate::channel::qq::official::api::QqApi::new(
                        http.clone(),
                        &base,
                        Arc::new(crate::channel::qq::official::token::TokenProvider::new(
                            http.clone(),
                            &format!("{base}/token"),
                            "fixture",
                            "fixture",
                        )),
                    );
                    let handler = crate::channel::qq::official::handler::MessageHandler::new(
                        engine.clone(),
                        api,
                        config,
                        contacts,
                    );
                    handler.handle(crate::channel::qq::official::proto::GatewayEvent{id:Some("allowed-qq".into()),t:"C2C_MESSAGE_CREATE".into(),d:json!({"id":"message-allowed","author":{"user_openid":id},"content":"fixture accepted"})}).await;
                }
            };
            tokio::pin!(work);
            let mut counts = [0usize; 3];
            tokio::time::timeout(Duration::from_secs(8), async {
                loop { tokio::select! {
                    () = &mut work => break,
                    (socket, path) = read_any_request(&listener) => {
                        if path.ends_with("/chat/completions") {
                            counts[0] += 1;
                            respond_sse(socket, json!({"content":"fixture reply"}), "stop").await;
                        } else if path.contains("token") {
                            counts[1] += 1;
                            respond(socket, "200 OK", "application/json", r#"{"code":0,"tenant_access_token":"fixture","expire":7200,"access_token":"fixture","expires_in":7200}"#).await;
                        } else {
                            counts[2] += 1;
                            respond(socket, "200 OK", "application/json", r#"{"code":0,"id":"reply","data":{"message_id":"om_reply","card_id":"fixture","reaction_id":"fixture"}}"#).await;
                        }
                    }
                }}
            }).await.unwrap();
            assert_eq!(counts[0], 1, "{channel} unrestricted={unrestricted}");
            assert_eq!(counts[1], 1);
            assert!(counts[2] >= 1);
            assert!(f.contacts.is_owner(channel, id));
            let saved = f.on_disk();
            assert_eq!(saved.messages.len(), 2);
            let Message::User {
                content,
                meta: Some(origin),
                ..
            } = &saved.messages[0]
            else {
                panic!("缺少渠道用户来源");
            };
            assert_eq!(content, "fixture accepted");
            assert_eq!(origin.source.channel_prefix(), Some(channel));
            assert_eq!(origin.sender_id.as_deref(), Some(id));
            assert_eq!(origin.trust, TrustLevel::Owner);
            assert!(origin.run_id.is_some());
            assert!(origin.sender_name.is_none());
            assert!(!origin.extra.contains_key("sender"));
            assert!(!origin.extra.contains_key("content_type"));
            assert_eq!(engine.pending_count(), 0);
        }
    }
}

async fn read_any_request(listener: &TcpListener) -> (TcpStream, String) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let path = line.split_whitespace().nth(1).unwrap().to_string();
    let mut size = 0;
    loop {
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                size = value.trim().parse::<usize>().unwrap();
            }
        }
    }
    let mut body = vec![0; size];
    reader.read_exact(&mut body).await.unwrap();
    (reader.into_inner(), path)
}
