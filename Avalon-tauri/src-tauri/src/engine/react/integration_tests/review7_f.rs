use super::*;
use crate::channel::{delivery::Unconfirmed, qq::official as qq};
use crate::scheduler::{
    parse_schedule, TaskNotifier, TaskNotifyChannel as Ch, TaskSource, TaskStore,
};

struct SaveLostNotice(std::path::PathBuf);
#[async_trait::async_trait]
impl TaskNotifier for SaveLostNotice {
    async fn notify(&self, _: Ch, _: Option<&str>, _: &str, _: &str) -> anyhow::Result<()> {
        std::fs::create_dir(&self.0).unwrap();
        Ok(())
    }
}

struct UnknownNotice;
#[async_trait::async_trait]
impl TaskNotifier for UnknownNotice {
    async fn notify(&self, _: Ch, _: Option<&str>, _: &str, _: &str) -> anyhow::Result<()> {
        Err(Unconfirmed.into())
    }
}
#[tokio::test]
async fn notification_unknown_receipt_survives_restart_as_unknown() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Fixture::new(&server);
    let path = f.root.join("tasks.json");
    let s = Arc::new(TaskStore::new(path.clone()));
    let t = s
        .create(
            TaskSource::User,
            "通知",
            "运行",
            parse_schedule("once", "2020-01-01").unwrap(),
            Ch::Qq,
            Some("A"),
        )
        .unwrap();
    let (t, i) = s.claim_run(&t.id, None).unwrap().unwrap();
    let e = super::review7_b::engine(&f);
    let work = crate::scheduler::scheduler::execute_claimed(
        crate::gateway::MessageGateway::new(e.clone()).task(),
        s.clone(),
        Arc::new(UnknownNotice),
        &t,
        i,
    );
    let reply = async {
        let (stream, _) = read_request(&server).await;
        respond_sse(stream, json!({"content":"result"}), "stop").await;
    };
    let (result, ()) = tokio::join!(work, reply);
    result.unwrap();
    assert_eq!(e.pending_count(), 0);
    let reopened = TaskStore::new(path);
    let task = serde_json::to_value(&reopened.list()[0]).unwrap();
    assert_eq!(
        task["runs"][i]["notify_status"], "unconfirmed",
        "缺回执不能展示为明确失败"
    );
    assert!(reopened.due_tasks().is_empty());
}
#[tokio::test]
async fn confirmed_receipt_save_failure_keeps_persisted_unknown_without_reexecution() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Fixture::new(&server);
    let path = f.root.join("tasks.json");
    let tmp = path.with_extension("json.tmp");
    let s = Arc::new(TaskStore::new(path.clone()));
    let t = s
        .create(
            TaskSource::User,
            "任务",
            "运行",
            parse_schedule("once", "2020-01-01").unwrap(),
            Ch::Qq,
            Some("A"),
        )
        .unwrap();
    let (t, i) = s.claim_run(&t.id, None).unwrap().unwrap();
    let e = super::review7_b::engine(&f);
    let work = crate::scheduler::scheduler::execute_claimed(
        crate::gateway::MessageGateway::new(e.clone()).task(),
        s,
        Arc::new(SaveLostNotice(tmp.clone())),
        &t,
        i,
    );
    let reply = async {
        let (socket, _) = read_request(&server).await;
        respond_sse(socket, json!({"content":"done"}), "stop").await;
    };
    let (result, ()) = tokio::join!(work, reply);
    assert!(result.is_err());
    std::fs::remove_dir(tmp).unwrap();
    let reopened = TaskStore::new(path);
    assert_eq!(
        serde_json::to_value(&reopened.list()[0]).unwrap()["runs"][i]["notify_status"],
        "unconfirmed"
    );
    assert!(reopened.due_tasks().is_empty());
    assert_eq!(e.pending_count(), 0);
    assert_eq!(f.on_disk().messages.len(), 2);
}
#[tokio::test]
async fn channel_notification_receipts_classify_actual_network_outcomes() {
    use super::review7_b_network::{good, Reply, Site};
    for ch in [Ch::Feishu, Ch::Qq] {
        for case in ["normal", "missing", "disconnect", "rejected", "offline"] {
            let site = Site::new().await;
            let f = Fixture::new(&site.listener);
            let path = f.root.join("tasks.json");
            let s = Arc::new(TaskStore::new(path.clone()));
            let t = s
                .create(
                    TaskSource::User,
                    "通知",
                    "运行",
                    parse_schedule("once", "2020-01-01").unwrap(),
                    ch,
                    Some(if ch == Ch::Feishu { "ou_A" } else { "A" }),
                )
                .unwrap();
            let (t, i) = s.claim_run(&t.id, None).unwrap().unwrap();
            let e = super::review7_b::engine(&f);
            let (result, seen) = site
                .serve(
                    crate::scheduler::scheduler::execute_claimed(
                        crate::gateway::MessageGateway::new(e.clone()).task(),
                        s,
                        site.notifier(&f),
                        &t,
                        i,
                    ),
                    |path, _| {
                        if path.ends_with("completions") && case == "offline" {
                            site.feishu.clear();
                            site.qq.clear();
                        }
                        if path.contains("/messages") {
                            match case {
                                "missing" => return Reply::Json(json!({"code":0,"data":{}})),
                                "disconnect" => return Reply::Drop,
                                "rejected" => {
                                    return Reply::Json(
                                        json!({"code":230001,"message":"explicit reject"}),
                                    )
                                }
                                _ => {}
                            }
                        }
                        good()
                    },
                )
                .await;
            result.unwrap();
            let reopened = TaskStore::new(path);
            let saved = serde_json::to_value(&reopened.list()[0]).unwrap();
            let expected = match case {
                "normal" => "confirmed",
                "rejected" => "failed",
                "offline" => "not_attempted",
                _ => "unconfirmed",
            };
            assert_eq!(
                saved["runs"][i]["notify_status"], expected,
                "{ch:?}/{case}: {seen:?}"
            );
            if matches!(case, "missing" | "disconnect") {
                assert_eq!(
                    seen.iter().filter(|(p, _)| p.contains("/messages")).count(),
                    1
                );
            }
            assert!(reopened.due_tasks().is_empty());
            assert_eq!(e.pending_count(), 0);
        }
    }
}
#[test]
fn legacy_notification_json_keeps_unrecorded_status() {
    let run: crate::scheduler::TaskRunMeta = serde_json::from_value(
        json!({"triggered_at":"old","status":"succeeded","read":true,"notify_error":"old"}),
    )
    .unwrap();
    assert!(run.notify_status.is_none());
    assert!(run.id.is_empty());
}
#[tokio::test]
async fn qq_expired_engine_and_unsupported_attachment_hint_never_post() {
    for expired in [false, true] {
        for hint in [false, true] {
            let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let f = Fixture::new(&server);
            let http = reqwest::Client::builder().no_proxy().build().unwrap();
            let base = format!("http://{}", server.local_addr().unwrap());
            let token = Arc::new(qq::TokenProvider::new(
                http.clone(),
                &format!("{base}/token"),
                "test",
                "fixture",
            ));
            let api = qq::QqApi::new(http, &base, token);
            let mut cfg = f.config.get().qq;
            cfg.official.stream_c2c = false;
            cfg.official.app_id = "test".into();
            let h =
                qq::MessageHandler::new(super::review7_b::engine(&f), api, cfg, f.contacts.clone());
            let event = qq::proto::GatewayEvent {
                t: "C2C_MESSAGE_CREATE".into(),
                id: Some("event".into()),
                d: json!({"id":"message","author":{"user_openid":"U1"},"content":if hint {""} else {"hello"},"timestamp":if expired {"2020-01-01T00:00:00Z".to_owned()}else{chrono::Utc::now().to_rfc3339()},"attachments":if hint {json!([{"content_type":"audio/mp3"}])}else{json!([])}}),
            };
            let mut posts = 0;
            let mut models = 0;
            {
                let work = h.handle(event);
                tokio::pin!(work);
                let serve = async {
                    loop {
                        let (socket, _) = server.accept().await.unwrap();
                        let mut r = BufReader::new(socket);
                        let mut line = String::new();
                        r.read_line(&mut line).await.unwrap();
                        let path = line.split_whitespace().nth(1).unwrap().to_owned();
                        let mut len = 0;
                        loop {
                            line.clear();
                            r.read_line(&mut line).await.unwrap();
                            if line == "\r\n" {
                                break;
                            }
                            if let Some((name, n)) = line.split_once(':') {
                                if name.eq_ignore_ascii_case("content-length") {
                                    len = n.trim().parse().unwrap();
                                }
                            }
                        }
                        let mut body = vec![0; len];
                        r.read_exact(&mut body).await.unwrap();
                        let socket = r.into_inner();
                        if path.ends_with("completions") {
                            models += 1;
                            respond_sse(socket, json!({"content":"ok"}), "stop").await;
                        } else {
                            let data = if path.contains("token") {
                                json!({"access_token":"test","expires_in":7200})
                            } else {
                                posts += 1;
                                json!({"id":"sent"})
                            };
                            respond(socket, "200 OK", "application/json", &data.to_string()).await;
                        }
                    }
                };
                tokio::pin!(serve);
                tokio::time::timeout(Duration::from_secs(10), async {
                    tokio::select! {()=&mut work=>{},()=&mut serve=>unreachable!()}
                })
                .await
                .unwrap();
            }
            assert_eq!(models, usize::from(!hint));
            assert_eq!(
                posts,
                usize::from(!expired),
                "expired={expired},hint={hint}"
            );
        }
    }
}
