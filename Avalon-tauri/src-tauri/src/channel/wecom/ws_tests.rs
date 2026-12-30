//! 真实本地 WebSocket 往返，凭据和消息均为合成内容。
use super::*;
use crate::{
    channel::{common::lifecycle::ChannelInstance, contact::ContactStore, ChannelKind},
    config::WecomConfig,
};

#[path = "push_tests.rs"]
mod push_tests;

struct Mock {
    runtime: Arc<Runtime>,
    received: mpsc::Receiver<Value>,
    output: mpsc::Sender<Value>,
    inbox: mpsc::Receiver<IncomingMessage>,
    task: tokio::task::JoinHandle<Result<(), ConnectionError>>,
    server: tokio::task::JoinHandle<()>,
    root: std::path::PathBuf,
}
impl Mock {
    async fn new() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (output, mut outgoing) = mpsc::channel::<Value>(32);
        let (seen, received) = mpsc::channel(32);
        let server = tokio::spawn(async move {
            let (io, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(io).await.unwrap();
            loop {
                tokio::select! {
                    Some(frame)=outgoing.recv()=>{if socket.send(Message::Text(frame.to_string().into())).await.is_err(){break;}},
                    frame=socket.next()=>match frame {Some(Ok(Message::Text(s)))=>{let _=seen.send(serde_json::from_str(&s).unwrap()).await;},Some(Ok(Message::Ping(p)))=>{let _=socket.send(Message::Pong(p)).await;},_=>break}
                }
            }
        });
        let root =
            std::env::temp_dir().join(format!("avalon-wecom-ws-{:x}", rand::random::<u128>()));
        let contacts = Arc::new(ContactStore::new(root.join("contacts.json")));
        contacts.bind_wecom_owner("bot", "user").unwrap();
        let runtime = Runtime::new(
            WecomConfig {
                enabled: true,
                bot_id: "bot".into(),
                secret: "synthetic_secret".into(),
                show_thinking: true,
                reply_attachments: true,
            },
            ChannelInstance::new(),
            contacts,
            Arc::new(Rates::default()),
        );
        let (incoming, inbox) = mpsc::channel(32);
        let r = runtime.clone();
        let status = Arc::new(StatusCell::new(ChannelKind::Wecom, None));
        let task = tokio::spawn(async move { connection(&url, r, status, incoming).await });
        Self {
            runtime,
            received,
            output,
            inbox,
            task,
            server,
            root,
        }
    }
    async fn auth(&mut self) {
        let frame = self.received.recv().await.unwrap();
        assert_eq!(frame["cmd"], "aibot_subscribe");
        assert_eq!(frame["body"]["secret"], "synthetic_secret");
        self.ack(&frame, 0).await;
    }
    async fn ack(&self, frame: &Value, code: i64) {
        self.output
            .send(json!({"headers":frame["headers"],"errcode":code,"errmsg":"synthetic response"}))
            .await
            .unwrap();
    }
    async fn callback(&mut self) -> Client {
        self.output.send(json!({"cmd":"aibot_msg_callback","headers":{"req_id":"callback"},"body":{"aibotid":"bot","msgid":"message","chattype":"single","from":{"userid":"user"},"msgtype":"text","text":{"content":"synthetic request"}}})).await.unwrap();
        self.inbox.recv().await.unwrap().client
    }
    async fn close(self) {
        self.runtime.shutdown();
        assert!(self.task.await.unwrap().is_ok());
        self.server.abort();
        let _ = std::fs::remove_dir_all(self.root);
    }
}

#[tokio::test]
async fn same_request_is_serial_and_callback_is_not_a_receipt() {
    let mut m = Mock::new().await;
    m.auth().await;
    let client = m.callback().await;
    let check: Check = Arc::new(|| Ok(()));
    let c = client.clone();
    let auth = check.clone();
    let first = tokio::spawn(async move {
        c.send(proto::stream("callback", "stream", "一", false), auth)
            .await
    });
    let frame = m.received.recv().await.unwrap();
    assert_eq!(frame["body"]["stream"]["content"], "一");
    let duplicate = client
        .send(
            proto::stream("callback", "stream", "不应抢发", false),
            check.clone(),
        )
        .await;
    assert!(matches!(duplicate, Err(SendError::NotSent)));
    assert!(!first.is_finished());
    m.ack(&frame, 0).await;
    assert!(first.await.unwrap().is_ok());
    let final_send = tokio::spawn(async move {
        client
            .send(proto::stream("callback", "stream", "一二", true), check)
            .await
    });
    let end = m.received.recv().await.unwrap();
    assert_eq!(end["headers"], frame["headers"]);
    assert_eq!(end["body"]["stream"]["finish"], true);
    m.ack(&end, 0).await;
    assert!(final_send.await.unwrap().is_ok());
    m.close().await;
}

#[tokio::test]
async fn timeout_freezes_request_and_late_ack_cannot_confirm_next_frame() {
    let mut m = Mock::new().await;
    m.auth().await;
    let client = m.callback().await;
    let c = client.clone();
    let send = tokio::spawn(async move {
        c.send(
            proto::stream("callback", "s", "可能送达", false),
            Arc::new(|| Ok(())),
        )
        .await
    });
    let frame = m.received.recv().await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(11)).await;
    assert!(matches!(send.await.unwrap(), Err(SendError::Unknown)));
    tokio::time::resume();
    m.ack(&frame, 0).await;
    let next = client
        .send(
            proto::stream("callback", "s", "不应重试", true),
            Arc::new(|| Ok(())),
        )
        .await;
    assert!(matches!(next, Err(SendError::NotSent)));
    m.close().await;
}

#[tokio::test]
async fn revoked_owner_cannot_send_even_after_same_user_is_rebound() {
    let mut m = Mock::new().await;
    m.auth().await;
    let client = m.callback().await;
    let reply = Reply::new(
        client,
        m.runtime.clone(),
        "callback".into(),
        "user".into(),
        true,
    );
    m.runtime.cancel_runs();
    m.runtime.contacts.unbind_wecom_owner().unwrap();
    m.runtime.contacts.bind_wecom_owner("bot", "user").unwrap();
    assert!(matches!(
        reply.markdown("旧运行的内容").await,
        Err(SendError::NotSent)
    ));
    m.close().await;
}

#[tokio::test]
async fn subscription_rejection_never_publishes_running_state() {
    let mut m = Mock::new().await;
    let subscribe = m.received.recv().await.unwrap();
    m.ack(&subscribe, 401).await;
    assert!(matches!(
        m.task.await.unwrap(),
        Err(ConnectionError::Fatal(_))
    ));
    assert!(!m.runtime.online.load(Ordering::Acquire));
    m.server.abort();
    let _ = std::fs::remove_dir_all(m.root);
}

#[tokio::test]
async fn missing_heartbeat_receipt_disconnects_instead_of_silently_staying_online() {
    let mut m = Mock::new().await;
    m.auth().await;
    let _ = m.callback().await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    let ping = m.received.recv().await.unwrap();
    assert_eq!(ping["cmd"], "ping");
    tokio::time::advance(Duration::from_secs(11)).await;
    assert!(matches!(
        m.task.await.unwrap(),
        Err(ConnectionError::Temporary)
    ));
    assert!(!m.runtime.online.load(Ordering::Acquire));
    tokio::time::resume();
    m.server.abort();
    let _ = std::fs::remove_dir_all(m.root);
}

#[tokio::test]
async fn write_backpressure_does_not_block_another_requests_success_receipt() {
    use tokio_tungstenite::{tungstenite::protocol::Role, WebSocketStream};
    let root = std::env::temp_dir().join(format!(
        "avalon-wecom-backpressure-{:x}",
        rand::random::<u128>()
    ));
    let contacts = Arc::new(ContactStore::new(root.join("contacts.json")));
    contacts.bind_wecom_owner("bot", "user").unwrap();
    let runtime = Runtime::new(
        WecomConfig {
            enabled: true,
            bot_id: "bot".into(),
            secret: "synthetic".into(),
            show_thinking: false,
            ..Default::default()
        },
        ChannelInstance::new(),
        contacts,
        Arc::new(Rates::default()),
    );
    let (a, b) = tokio::io::duplex(128);
    let socket = WebSocketStream::from_raw_socket(a, Role::Client, None).await;
    let mut peer = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
    let (incoming, mut inbox) = mpsc::channel(16);
    let r = runtime.clone();
    let transport = tokio::spawn(transport(
        socket,
        r,
        Arc::new(StatusCell::new(ChannelKind::Wecom, None)),
        incoming,
    ));
    peer.send(Message::Text(json!({"cmd":"aibot_msg_callback","headers":{"req_id":"callback"},"body":{"aibotid":"bot","msgid":"message","chattype":"single","from":{"userid":"user"},"msgtype":"text","text":{"content":"synthetic request"}}}).to_string().into())).await.unwrap();
    let client = inbox.recv().await.unwrap().client;
    let c = client.clone();
    let mut first = tokio::spawn(async move {
        c.send(
            proto::stream("r1", "one", "first", false),
            Arc::new(|| Ok(())),
        )
        .await
    });
    let frame = peer.next().await.unwrap().unwrap().into_text().unwrap();
    let frame: Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(frame["headers"]["req_id"], "r1");
    let blocked = tokio::spawn(async move {
        client
            .send(
                proto::stream("r2", "two", &"x".repeat(256 * 1024), false),
                Arc::new(|| Ok(())),
            )
            .await
    });
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert!(!blocked.is_finished());
    // 不读取 r2，128 字节双工缓冲确保 writer 停在刷新等待；反方向回执仍须及时读取。
    peer.send(Message::Text(
        json!({"headers":{"req_id":"r1"},"errcode":0})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    assert!(timeout(Duration::from_secs(1), &mut first)
        .await
        .unwrap()
        .unwrap()
        .is_ok());
    runtime.shutdown();
    assert!(transport.await.unwrap().is_ok());
    assert!(matches!(
        blocked.await.unwrap(),
        Err(SendError::Unknown) | Err(SendError::NotSent)
    ));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn buffered_callback_keeps_its_original_authorization_after_rebinding() {
    let mut m = Mock::new().await;
    m.auth().await;
    m.output
        .send(json!({
            "cmd":"aibot_msg_callback","headers":{"req_id":"old_callback"},
            "body":{"aibotid":"bot","msgid":"old_message","chattype":"single",
                "from":{"userid":"user"},"msgtype":"text",
                "text":{"content":"synthetic request"}}
        }))
        .await
        .unwrap();
    let message = timeout(Duration::from_secs(3), m.inbox.recv())
        .await
        .unwrap()
        .unwrap();
    let ticket = message.authorization.unwrap();
    assert!(!*ticket.borrow());
    m.runtime.unbind().unwrap();
    let code = m.runtime.pair().unwrap().code.unwrap();
    assert!(m.runtime.bind("user", &code).unwrap());
    assert!(*ticket.borrow());
    assert!(!*m
        .runtime
        .capture_authorization(&"user".into())
        .unwrap()
        .borrow());
    let reply = Reply::new(
        message.client,
        m.runtime.clone(),
        "old_callback".into(),
        "user".into(),
        true,
    )
    .with_revocation(ticket);
    assert!(matches!(
        reply.markdown("旧消息不得发送").await,
        Err(SendError::NotSent)
    ));
    assert!(m.received.try_recv().is_err());
    m.close().await;
}

#[tokio::test]
async fn full_incoming_queue_stops_connection_and_revokes_buffered_work() {
    let mut m = Mock::new().await;
    m.auth().await;
    let ticket = m.runtime.capture_authorization(&"user".into()).unwrap();
    // Mock 的业务队列容量为 32，故意不取出消息。
    for index in 0..33 {
        m.output
            .send(json!({
                "cmd":"aibot_msg_callback",
                "headers":{"req_id":format!("callback_{index}")},
                "body":{"aibotid":"bot","msgid":format!("message_{index}"),
                    "chattype":"single","from":{"userid":"user"},
                    "msgtype":"text","text":{"content":"synthetic request"}}
            }))
            .await
            .unwrap();
    }
    assert!(matches!(
        timeout(Duration::from_secs(3), &mut m.task)
            .await
            .unwrap()
            .unwrap(),
        Err(ConnectionError::Fatal(_))
    ));
    assert!(!m.runtime.instance.is_current());
    assert!(*ticket.borrow());
    assert!(m.inbox.try_recv().is_ok());
    assert!(m.runtime.capture_authorization(&"user".into()).is_err());
    m.server.abort();
    let _ = std::fs::remove_dir_all(m.root);
}

#[tokio::test]
async fn invalid_callbacks_do_not_fill_the_business_queue() {
    let mut m = Mock::new().await;
    m.auth().await;
    for index in 0..40 {
        let mut body = json!({
            "aibotid":"bot","msgid":format!("invalid_{index}"),
            "chattype":"single","from":{"userid":"stranger"},
            "msgtype":"text","text":{"content":"synthetic request"}
        });
        match index % 3 {
            0 => body["aibotid"] = json!("other"),
            1 => body["msgtype"] = json!("file"),
            _ => body["chattype"] = json!("group"),
        }
        m.output
            .send(json!({
                "cmd":"aibot_msg_callback",
                "headers":{"req_id":format!("invalid_{index}")},
                "body":body
            }))
            .await
            .unwrap();
    }
    let client = timeout(Duration::from_secs(3), m.callback()).await.unwrap();
    assert!(client.is_live());
    assert!(m.inbox.try_recv().is_err());
    m.close().await;
}

#[tokio::test]
async fn replacement_event_is_fatal_and_wrong_bot_cannot_replace_connection() {
    let mut m = Mock::new().await;
    m.auth().await;
    m.output.send(json!({"cmd":"aibot_event_callback","body":{"aibotid":"other","event":{"eventtype":"disconnected_event"}}})).await.unwrap();
    let _ = m.callback().await;
    let ticket = m.runtime.capture_authorization(&"user".into()).unwrap();
    m.output.send(json!({"cmd":"aibot_event_callback","body":{"aibotid":"bot","event":{"eventtype":"disconnected_event"}}})).await.unwrap();
    assert!(matches!(
        m.task.await.unwrap(),
        Err(ConnectionError::Fatal(_))
    ));
    assert!(!m.runtime.instance.is_current());
    assert!(*ticket.borrow());
    assert!(m.runtime.capture_authorization(&"user".into()).is_err());
    m.server.abort();
    let _ = std::fs::remove_dir_all(m.root);
}

#[tokio::test]
async fn group_and_member_callbacks_are_accepted_and_follow_thinking_for_owner() {
    let mut m = Mock::new().await;
    m.auth().await;
    for (user, kind, chat) in [
        ("user", "group", "closed"),
        ("outsider", "group", "room"),
        ("outsider", "single", "outsider"),
        ("user", "group", "room"),
        ("member", "group", "room"),
        ("member", "single", "member"),
    ] {
        let req = format!("{user}-{kind}-{chat}");
        m.output
            .send(
                json!({"cmd":"aibot_msg_callback","headers":{"req_id":req},"body":{
            "aibotid":"bot","msgid":req,"chattype":kind,"chatid":chat,"from":{"userid":user},
            "msgtype":"text","text":{"content":"@机器人 合成消息"}}}),
            )
            .await
            .unwrap();
        let incoming = timeout(Duration::from_secs(3), m.inbox.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(incoming.message.req_id, req);
        assert_eq!(incoming.message.route.chat_id(), chat);
        let reply = Reply::new(
            incoming.client,
            m.runtime.clone(),
            req.clone(),
            incoming.message.route,
            true,
        )
        .with_revocation(incoming.authorization.unwrap());
        let owner = user == "user";
        // 主人群聊与私聊一样跟随展示开关，普通成员始终不展示。
        assert_eq!(reply.show_thinking(), owner);
        if owner {
            m.runtime.show_thinking.store(false, Ordering::Release);
            assert!(!reply.show_thinking());
            m.runtime.show_thinking.store(true, Ordering::Release);
            assert!(reply.show_thinking());
        }
        let sending = tokio::spawn(async move { reply.markdown("原会话回复").await });
        let frame = m.received.recv().await.unwrap();
        assert_eq!(frame["cmd"], "aibot_respond_msg");
        assert_eq!(frame["headers"]["req_id"], req);
        m.ack(&frame, 0).await;
        sending.await.unwrap().unwrap();
    }
    m.close().await;
}

#[tokio::test]
async fn group_quota_is_shared_between_senders_and_unbind_interrupts_wait() {
    let mut m = Mock::new().await;
    m.auth().await;
    let _ = m.callback().await;
    let route = |user: &str| proto::Route {
        group: Some("room".into()),
        user_id: user.into(),
    };
    for _ in 0..30 {
        assert!(m
            .runtime
            .rates
            .reserve(&route("user").key("bot"), true)
            .is_none());
    }
    let (client, mut requests, _alive) = Client::test_channel();
    let reply = Reply::new(
        client,
        m.runtime.clone(),
        "callback".into(),
        route("member"),
        true,
    );
    let mut waiting = std::pin::pin!(reply.markdown("不应发出"));
    assert!(futures_util::poll!(waiting.as_mut()).is_pending());
    assert!(requests.try_recv().is_err());
    m.runtime.unbind().unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(1), waiting).await,
        Ok(Err(SendError::NotSent))
    ));
    assert!(requests.try_recv().is_err());
    m.close().await;
}
