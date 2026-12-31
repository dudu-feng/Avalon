use super::*;
use crate::scheduler::notifier::ChannelTaskNotifier;
use crate::{
    channel::{feishu, qq::official as qq, FeishuHandle, QqHandle},
    engine::Engine,
    scheduler::{parse_schedule, TaskNotifier, TaskNotifyChannel as Ch, TaskSource, TaskStore},
};
use std::future::Future;

pub(super) enum Reply {
    Json(Value),
    Drop,
}
pub(super) struct Site {
    pub listener: TcpListener,
    pub feishu: Arc<FeishuHandle>,
    pub qq: Arc<QqHandle>,
}
impl Site {
    pub async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let fa = feishu::api::FeishuApi::new(
            http.clone(),
            &base,
            Arc::new(feishu::token::TokenProvider::new(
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
        let fh = Arc::new(FeishuHandle::new());
        fh.set(fa);
        let qh = Arc::new(QqHandle::new());
        qh.set(qa);
        Self {
            listener,
            feishu: fh,
            qq: qh,
        }
    }
    pub fn notifier(&self, f: &Fixture) -> Arc<dyn TaskNotifier> {
        Arc::new(ChannelTaskNotifier::new(
            self.feishu.clone(),
            self.qq.clone(),
            f.contacts.clone(),
        ))
    }
    pub async fn serve<F: Future>(
        &self,
        work: F,
        mut route: impl FnMut(&str, &Value) -> Reply,
    ) -> (F::Output, Vec<(String, Value)>) {
        let mut seen = vec![];
        tokio::pin!(work);
        let result = {
            let server = async {
                loop {
                    let socket = self.listener.accept().await.unwrap().0;
                    let mut r = BufReader::new(socket);
                    let mut line = String::new();
                    r.read_line(&mut line).await.unwrap();
                    let path = line.split_whitespace().nth(1).unwrap().to_owned();
                    let mut len = 0;
                    loop {
                        line.clear();
                        assert!(r.read_line(&mut line).await.unwrap() > 0);
                        if line == "\r\n" {
                            break;
                        }
                        if let Some((k, n)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                len = n.trim().parse().unwrap();
                            }
                        }
                    }
                    let mut body = vec![0; len];
                    r.read_exact(&mut body).await.unwrap();
                    let data = serde_json::from_slice(&body).unwrap();
                    let socket = r.into_inner();
                    let reply = route(&path, &data);
                    seen.push((path.clone(), data));
                    if path.ends_with("completions") {
                        respond_sse(socket, json!({"content":"result"}), "stop").await;
                    } else {
                        match reply {
                            Reply::Drop => drop(socket),
                            Reply::Json(v) => {
                                respond(socket, "200 OK", "application/json", &v.to_string()).await
                            }
                        }
                    }
                }
            };
            tokio::pin!(server);
            tokio::time::timeout(Duration::from_secs(10), async {
                tokio::select! {r=&mut work=>r,()=&mut server=>unreachable!()}
            })
            .await
            .unwrap()
        };
        (result, seen)
    }
}
pub(super) fn good() -> Reply {
    Reply::Json(
        json!({"code":0,"data":{"message_id":"om_sent"},"id":"sent","tenant_access_token":"test","access_token":"test","expire":7200,"expires_in":7200}),
    )
}

#[tokio::test]
async fn notification_authorization_is_rechecked_after_token_and_before_fallback() {
    for ch in [Ch::Feishu, Ch::Qq] {
        for stage in ["token", "fallback", "receipt", "owner"] {
            let site = Site::new().await;
            let f = Fixture::new(&site.listener);
            let s = Arc::new(TaskStore::new(f.root.join("tasks.json")));
            let platform = if ch == Ch::Feishu { "feishu" } else { "qq" };
            let a = if ch == Ch::Feishu { "ou_A" } else { "A" };
            f.contacts.set_owner(platform, a, "A").unwrap();
            let t = s
                .create(
                    TaskSource::User,
                    "通知",
                    "运行",
                    parse_schedule("once", "2020-01-01").unwrap(),
                    ch,
                    if stage == "owner" { None } else { Some(a) },
                )
                .unwrap();
            let (t, i) = s.claim_run(&t.id, None).unwrap().unwrap();
            let e = super::review7_b::engine(&f);
            let mut messages = 0;
            let (r, seen) = site
                .serve(
                    crate::scheduler::scheduler::execute_claimed(
                        crate::gateway::MessageGateway::new(e.clone()).task(),
                        s.clone(),
                        site.notifier(&f),
                        &t,
                        i,
                    ),
                    |path, _| {
                        if path.contains("token") && matches!(stage, "token" | "owner") {
                            if stage == "owner" {
                                f.contacts
                                    .set_owner(
                                        platform,
                                        if ch == Ch::Feishu { "ou_B" } else { "B" },
                                        "B",
                                    )
                                    .unwrap();
                            } else {
                                s.update(&t.id, "通知", "运行", t.schedule.clone(), ch, Some("B"))
                                    .unwrap();
                            }
                        }
                        if path.contains("/messages") {
                            messages += 1;
                            if stage == "fallback" || stage == "receipt" {
                                s.update(&t.id, "通知", "运行", t.schedule.clone(), ch, Some("B"))
                                    .unwrap();
                                if stage == "fallback" {
                                    return Reply::Json(
                                        json!({"code":230001,"message":"explicit reject"}),
                                    );
                                }
                            }
                        }
                        good()
                    },
                )
                .await;
            r.unwrap();
            let saved = serde_json::to_value(&s.list()[0]).unwrap();
            assert_eq!(saved["runs"][i]["notify_destination"], a);
            assert_eq!(
                saved["runs"][i]["notify_status"],
                if stage == "receipt" {
                    "confirmed"
                } else {
                    "cancelled"
                }
            );
            assert_eq!(e.pending_count(), 0);
            assert_eq!(
                messages,
                usize::from(matches!(stage, "fallback" | "receipt")),
                "{ch:?}/{stage}: {seen:?}"
            );
        }
    }
}
#[tokio::test]
async fn deleted_before_execution_starts_never_enters_engine() {
    let site = Site::new().await;
    let f = Fixture::new(&site.listener);
    let s = Arc::new(TaskStore::new(f.root.join("tasks.json")));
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
    s.delete(&t.id).unwrap();
    let e: Arc<Engine> = super::review7_b::engine(&f);
    let (r, seen) = site
        .serve(
            crate::scheduler::scheduler::execute_claimed(
                crate::gateway::MessageGateway::new(e.clone()).task(),
                s,
                site.notifier(&f),
                &t,
                i,
            ),
            |_, _| good(),
        )
        .await;
    assert_eq!(r.unwrap(), crate::scheduler::RunStatus::Stopped);
    assert!(seen.is_empty());
    assert!(f.on_disk().messages.is_empty());
    assert_eq!(e.pending_count(), 0);
}
