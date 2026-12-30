//! 第七轮 E：只使用合成事件、假凭据和回环 HTTP 的永久正确性回归。
use super::*;
use std::{future::Future, sync::Arc};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::JoinSet,
};

pub(crate) struct Request {
    pub path: String,
    pub body: Value,
    pub raw: Vec<u8>,
}

pub(crate) enum Reply {
    Json(Value),
    Model(Value, &'static str),
    FinalAfter {
        ready: Arc<Notify>,
        input_tokens: u32,
    },
    Drop,
    Hold {
        entered: Arc<Notify>,
        release: Arc<Notify>,
        body: Value,
    },
}

pub(crate) struct Site {
    pub listener: TcpListener,
    pub api: FeishuApi,
}

impl Site {
    pub async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let token = Arc::new(super::super::token::TokenProvider::new(
            http.clone(),
            &base,
            "test",
            "fixture",
        ));
        Self {
            listener,
            api: FeishuApi::new(http, &base, token),
        }
    }

    pub async fn serve<F: Future>(
        &self,
        work: F,
        mut route: impl FnMut(&Request) -> Reply,
    ) -> (F::Output, Vec<Request>) {
        let mut seen = Vec::new();
        let mut responses = JoinSet::new();
        tokio::pin!(work);
        let server = async {
            loop {
                tokio::select! {
                    accepted = self.listener.accept() => {
                        let mut reader = BufReader::new(accepted.unwrap().0);
                        let mut line = String::new();
                        reader.read_line(&mut line).await.unwrap();
                        let path = line.split_whitespace().nth(1).unwrap().to_string();
                        let mut length = 0;
                        loop {
                            line.clear();
                            assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                            if line == "\r\n" { break; }
                            if let Some((name, value)) = line.split_once(':') {
                                if name.eq_ignore_ascii_case("content-length") {
                                    length = value.trim().parse().unwrap();
                                }
                            }
                        }
                        let mut raw = vec![0; length];
                        reader.read_exact(&mut raw).await.unwrap();
                        let request = Request {
                            path,
                            body: serde_json::from_slice(&raw).unwrap_or(Value::Null),
                            raw,
                        };
                        let reply = if request.path.contains("token") {
                            Reply::Json(json!({"code":0,"tenant_access_token":"fixture","expire":7200}))
                        } else {
                            let reply = route(&request);
                            seen.push(request);
                            reply
                        };
                        responses.spawn(send_reply(reader.into_inner(), reply));
                    }
                    result = responses.join_next(), if !responses.is_empty() => {
                        result.unwrap().unwrap();
                    }
                }
            }
        };
        let output = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::select! { output = &mut work => output, _ = server => unreachable!() }
        })
        .await
        .expect("回环服务或被测任务未能完成；这不是产品正确性断言");
        (output, seen)
    }
}

async fn send_reply(mut socket: TcpStream, reply: Reply) {
    let (mime, body) = match reply {
        Reply::Drop => return,
        Reply::Json(body) => ("application/json", body.to_string()),
        Reply::Model(delta, reason) => {
            let chunk = json!({"choices":[{"index":0,"delta":delta,"finish_reason":reason}]});
            (
                "text/event-stream",
                format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            )
        }
        Reply::FinalAfter {
            ready,
            input_tokens,
        } => {
            ready.notified().await;
            let chunk = json!({
                "choices":[{"index":0,"delta":{"content":"attachment ready"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":input_tokens,"completion_tokens":1,"total_tokens":input_tokens + 1}
            });
            (
                "text/event-stream",
                format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            )
        }
        Reply::Hold {
            entered,
            release,
            body,
        } => {
            entered.notify_one();
            release.notified().await;
            ("application/json", body.to_string())
        }
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
    socket.shutdown().await.unwrap();
}

pub(crate) fn good() -> Reply {
    Reply::Json(
        json!({"code":0,"data":{"message_id":"om_reply","card_id":"card_one","file_key":"file_one"}}),
    )
}

fn done(text: &str) -> EngineEvent {
    EngineEvent::Done {
        result: crate::llm::ChatResult {
            message: text.into(),
            thought: String::new(),
            tool_calls: vec![],
            usage: Default::default(),
            model: String::new(),
        },
        delivery: None,
    }
}

async fn pump_events(site: &Site, events: Vec<EngineEvent>) -> PumpResult {
    let (tx, rx) = mpsc::unbounded_channel();
    for event in events {
        tx.send(event).unwrap();
    }
    drop(tx);
    pump(site.api.clone(), "oc_private".into(), None, false, rx).await
}

fn text_posts(log: &[Request]) -> Vec<&Request> {
    log.iter()
        .filter(|r| r.path.contains("/messages?"))
        .collect()
}

#[tokio::test]
async fn attempted_tool_round_is_not_repeated_by_cumulative_done() {
    let site = Site::new().await;
    let events = vec![
        EngineEvent::RoundStart,
        EngineEvent::MessageDelta {
            delta: "already attempted".into(),
        },
        EngineEvent::ToolCall {
            id: "read".into(),
            tool_name: "list_session_history".into(),
            arguments: json!({}),
        },
        EngineEvent::RoundStart,
        done("already attempted"),
    ];
    let (result, log) = site.serve(pump_events(&site, events), |_| good()).await;
    assert!(result.sent_any);
    let posts = text_posts(&log);
    assert_eq!(posts.len(), 1, "累计 Done 不应重发工具前已提交的正文");
    assert!(posts[0].body["content"]
        .as_str()
        .unwrap()
        .contains("already attempted"));
}

#[tokio::test]
async fn equal_text_from_two_real_rounds_is_delivered_twice() {
    let site = Site::new().await;
    let events = vec![
        EngineEvent::RoundStart,
        EngineEvent::MessageDelta {
            delta: "same text".into(),
        },
        EngineEvent::RoundStart,
        EngineEvent::MessageDelta {
            delta: "same text".into(),
        },
        done("same textsame text"),
    ];
    let (result, log) = site.serve(pump_events(&site, events), |_| good()).await;
    assert!(result.sent_any);
    let posts = text_posts(&log);
    assert_eq!(posts.len(), 2, "必须按轮次跟踪，不能按相同正文全局去重");
    assert_eq!(posts[0].body["content"], posts[1].body["content"]);
}

#[tokio::test]
async fn done_only_final_text_is_still_delivered() {
    let site = Site::new().await;
    let (result, log) = site
        .serve(pump_events(&site, vec![done("final only")]), |_| good())
        .await;
    assert!(result.sent_any);
    assert_eq!(text_posts(&log).len(), 1);
}

#[tokio::test]
async fn interrupted_stream_flushes_its_last_text_once() {
    let site = Site::new().await;
    let events = vec![EngineEvent::MessageDelta {
        delta: "partial text".into(),
    }];
    let (result, log) = site.serve(pump_events(&site, events), |_| good()).await;
    assert!(result.sent_any);
    assert_eq!(text_posts(&log).len(), 1);
}

#[tokio::test]
async fn cumulative_done_delivers_only_the_unobserved_final_suffix() {
    let site = Site::new().await;
    let events = vec![
        EngineEvent::MessageDelta {
            delta: "first round".into(),
        },
        EngineEvent::RoundStart,
        done("first roundfinal round"),
    ];
    let (result, log) = site.serve(pump_events(&site, events), |_| good()).await;
    assert_eq!(result.text.confirmed, 2);
    let posts = text_posts(&log);
    assert_eq!(posts.len(), 2);
    assert!(posts[1].body["content"]
        .as_str()
        .unwrap()
        .contains("final round"));
    assert!(!posts[1].body["content"]
        .as_str()
        .unwrap()
        .contains("first round"));
}

#[tokio::test]
async fn text_progress_distinguishes_rejection_unknown_and_confirmed() {
    for receipt in ["confirmed", "rejected", "unknown"] {
        let site = Site::new().await;
        let (result, log) = site
            .serve(pump_events(&site, vec![done("body")]), |_| match receipt {
                "rejected" => Reply::Json(json!({"code":999,"msg":"fixture rejection"})),
                "unknown" => Reply::Json(json!({"code":0,"data":{}})),
                _ => good(),
            })
            .await;
        assert!(result.text.produced);
        assert_eq!(result.text.confirmed, usize::from(receipt == "confirmed"));
        assert_eq!(result.text.rejected, usize::from(receipt == "rejected"));
        assert_eq!(result.text.unknown, usize::from(receipt == "unknown"));
        assert_eq!(result.text.not_attempted, 0);
        assert_eq!(text_posts(&log).len(), 1);
    }
}

#[tokio::test]
async fn unknown_process_card_submission_never_creates_or_submits_again() {
    for drop_receipt in [false, true] {
        let site = Site::new().await;
        let mut card = ProcessCard::new(site.api.clone(), "oc_private".into());
        let work = async {
            for text in ["one", "two", "three", "four"] {
                let _ = card.push(text).await;
            }
            let _ = card.finish("final").await;
        };
        let (_, log) = site
            .serve(work, |request| {
                if request.path.contains("/messages?") {
                    if drop_receipt {
                        Reply::Drop
                    } else {
                        Reply::Json(json!({"code":0,"data":{}}))
                    }
                } else {
                    good()
                }
            })
            .await;
        assert_eq!(text_posts(&log).len(), 1, "无回执不允许重新向聊天提交卡片");
        assert_eq!(
            log.iter()
                .filter(|r| r.path.ends_with("/cardkit/v1/cards"))
                .count(),
            1,
            "首次聊天提交未知后必须保留原卡片资源"
        );
    }
}

#[tokio::test]
async fn explicitly_rejected_card_creation_can_recover_before_chat_submission() {
    let site = Site::new().await;
    let mut card = ProcessCard::new(site.api.clone(), "oc_private".into());
    let mut creates = 0;
    let work = async {
        assert!(card.push("first").await.is_err());
        card.push("second").await.unwrap();
        card.finish("final").await.unwrap();
    };
    let (_, log) = site
        .serve(work, |request| {
            if request.path.ends_with("/cardkit/v1/cards") {
                creates += 1;
                if creates == 1 {
                    return Reply::Json(json!({"code":999,"msg":"fixture rejection"}));
                }
            }
            good()
        })
        .await;
    assert_eq!(creates, 2);
    assert_eq!(text_posts(&log).len(), 1);
    assert_eq!(
        log.iter().filter(|r| r.path.ends_with("/settings")).count(),
        1,
        "确认卡片只关闭流式一次"
    );
}
