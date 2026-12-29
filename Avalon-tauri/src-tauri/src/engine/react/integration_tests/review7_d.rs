//! T7：在实际目标和内容解析后阻断重复发送，保留逐项回执与合法剩余。
//! 只使用临时目录、假凭据和回环 HTTP；旧实现应在等价调用的 Blocked 断言处失败。

use super::*;
use crate::channel::{feishu as fs, qq::official as qq, FeishuHandle, QqHandle};
use crate::tool::registry::ToolSet;
use std::future::Future;
use ToolExecutionStatus::{Blocked, Failed, Success, Uncertain};

struct Request {
    method: String,
    path: String,
    body: Value,
    bytes: Vec<u8>,
}

impl Request {
    fn is_message(&self) -> bool {
        self.method == "POST" && self.path.contains("/messages")
    }

    fn is_attachment(&self) -> bool {
        self.body["msg_type"] == "image" || self.body["msg_type"] == 7
    }
}

struct Site {
    listener: TcpListener,
    feishu: Arc<FeishuHandle>,
    qq: Arc<QqHandle>,
}

impl Site {
    async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let feishu = Arc::new(FeishuHandle::new());
        feishu.set(fs::api::FeishuApi::new(
            http.clone(),
            &base,
            Arc::new(fs::token::TokenProvider::new(
                http.clone(),
                &base,
                "fixture",
                "fixture",
            )),
        ));
        let qq = Arc::new(QqHandle::new());
        qq.set(qq::QqApi::new(
            http.clone(),
            &base,
            Arc::new(qq::TokenProvider::new(
                http,
                &format!("{base}/token"),
                "fixture",
                "fixture",
            )),
        ));
        Self {
            listener,
            feishu,
            qq,
        }
    }

    fn tools(&self, f: &Fixture) -> ToolSet {
        f.contacts.set_owner("feishu", "ou_A", "fixture").unwrap();
        f.contacts.set_owner("qq", "U_A", "fixture").unwrap();
        ToolSet::new()
            .with_config(f.config.clone())
            .with_contacts(f.contacts.clone())
            .with_feishu(self.feishu.clone())
            .with_qq(self.qq.clone())
    }

    async fn serve<F: Future>(
        &self,
        work: F,
        mut route: impl FnMut(&Request) -> Reply,
    ) -> (F::Output, Vec<Request>) {
        let mut seen = Vec::new();
        tokio::pin!(work);
        let server = async {
            loop {
                let socket = self.listener.accept().await.unwrap().0;
                let mut reader = BufReader::new(socket);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap().to_owned();
                let path = parts.next().unwrap().to_owned();
                let mut length = 0;
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':') {
                        if key.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                }
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).await.unwrap();
                let body = if bytes.is_empty() || path.ends_with("/images") {
                    Value::Null
                } else {
                    serde_json::from_slice(&bytes).expect("合成 JSON 请求或飞书图片 multipart")
                };
                let request = Request {
                    method,
                    path,
                    body,
                    bytes,
                };
                let reply = if request.path.contains("token") {
                    Reply::Json(
                        json!({"code":0,"tenant_access_token":"fixture","expire":7200,
                        "access_token":"fixture","expires_in":7200}),
                    )
                } else {
                    let reply = route(&request);
                    seen.push(request);
                    reply
                };
                let socket = reader.into_inner();
                match reply {
                    Reply::Model(calls) if calls.is_empty() => {
                        respond_sse(socket, json!({"content":"fixture done"}), "stop").await;
                    }
                    Reply::Model(calls) => {
                        respond_sse(socket, json!({"tool_calls":calls}), "tool_calls").await;
                    }
                    Reply::Json(body) => {
                        respond(socket, "200 OK", "application/json", &body.to_string()).await;
                    }
                    Reply::Drop => drop(socket),
                }
            }
        };
        let output = tokio::time::timeout(Duration::from_secs(12), async {
            tokio::select! { output = &mut work => output, _ = server => unreachable!() }
        })
        .await
        .expect("T7 回环夹具超时，不能算旧实现红灯");
        (output, seen)
    }
}

enum Reply {
    Model(Vec<Value>),
    Json(Value),
    Drop,
}

fn accepted() -> Reply {
    Reply::Json(
        json!({"code":0,"id":"received","data":{"message_id":"om_received",
        "image_key":"fixture_image"},"file_info":"fixture_media","ttl":300}),
    )
}

fn tool(feishu: bool) -> &'static str {
    if feishu {
        "feishu_send_to"
    } else {
        "qq_send_to"
    }
}

fn explicit(feishu: bool, text: &str, other: bool) -> Value {
    if feishu {
        json!({"text":text,"chat_id":if other { "ou_B" } else { "ou_A" }})
    } else {
        json!({"text":text,"chat_id":if other { "U_B" } else { "U_A" },"chat_type":"c2c"})
    }
}

fn calls(feishu: bool, batch: usize, args: Vec<Value>) -> Vec<Value> {
    args.into_iter()
        .enumerate()
        .map(|(index, args)| sse_tool_call(index, &format!("b{batch}_{index}"), tool(feishu), args))
        .collect()
}

enum Terminal {
    Completed,
    AllBlocked,
}

async fn exercise(
    f: &Fixture,
    site: &Site,
    tools: &ToolSet,
    context: &RunContext,
    terminal: Terminal,
    mut model: impl FnMut(usize, &Value) -> Vec<Value>,
    mut channel: impl FnMut(&Request) -> Reply,
) -> (Vec<EngineEvent>, Vec<Request>) {
    let (_stop, mut cancel) = watch::channel(false);
    let mut events = Vec::new();
    let mut on_event = |event| events.push(event);
    let work = run_loop(
        UserInput::plain("fixture question"),
        context,
        &f.config,
        &f.llm,
        &f.prompt,
        tools,
        f.session.as_ref(),
        &f.usage,
        &f.vision,
        &f.contacts,
        &f.history_projection,
        &mut cancel,
        &mut on_event,
    );
    let mut batch = 0;
    let (result, requests) = site
        .serve(work, |request| {
            if request.path.ends_with("/completions") {
                let reply = Reply::Model(model(batch, &request.body));
                batch += 1;
                reply
            } else {
                channel(request)
            }
        })
        .await;
    match terminal {
        Terminal::Completed => assert_eq!(result.unwrap(), RunOutcome::Completed),
        Terminal::AllBlocked => {
            // 引擎既有规则：完整保存全阻断批次后停止，不再请求模型收尾。
            let diagnostic = "本轮工具调用均已被阻止，请查看工具结果并核对上次执行情况。";
            assert_eq!(result.unwrap_err().to_string(), diagnostic);
            let errors: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    EngineEvent::Error { code, message } => Some((*code, message.as_str())),
                    _ => None,
                })
                .collect();
            assert_eq!(errors, [(1, diagnostic)]);
            assert!(!events
                .iter()
                .any(|event| matches!(event, EngineEvent::Done { .. })));
        }
    }
    (events, requests)
}

fn assert_results(f: &Fixture, events: &[EngineEvent], expected: &[ToolExecutionStatus]) {
    let starts: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::ToolCall { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    let results: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::ToolResult {
                id,
                status,
                success,
                result,
                ..
            } => {
                assert_eq!(*success, *status == Success, "{id}: {result}");
                if *status == Blocked {
                    assert!(!result.trim().is_empty(), "阻断必须说明原因");
                }
                Some((id.as_str(), *status))
            }
            _ => None,
        })
        .collect();
    // 先验证所有调用均有配对结果，再比较正确性断言，红灯不会隐藏配对问题。
    assert_eq!(
        starts,
        results.iter().map(|(id, _)| *id).collect::<Vec<_>>()
    );
    let disk = f.on_disk();
    let mut paired = Vec::new();
    let mut pending = std::collections::VecDeque::new();
    for message in &disk.messages {
        match message {
            Message::Assistant {
                tool_calls: Some(calls),
                ..
            } => {
                assert!(pending.is_empty(), "上一批工具必须先收尾");
                pending.extend(calls.iter().map(|call| call.id.as_str()));
            }
            Message::Tool {
                tool_call_id,
                status: Some(status),
                success,
                ..
            } => {
                assert_eq!(pending.pop_front(), Some(tool_call_id.as_str()));
                assert_eq!(*success, *status == Success);
                paired.push((tool_call_id.as_str(), *status));
            }
            _ => assert!(pending.is_empty(), "不得在未配对工具之间插入消息"),
        }
    }
    assert!(pending.is_empty());
    assert_eq!(
        paired, results,
        "事件与重新解码的持久历史须保持同序、同状态"
    );
    assert_eq!(
        results
            .iter()
            .map(|(_, status)| *status)
            .collect::<Vec<_>>(),
        expected
    );
}

fn messages(requests: &[Request]) -> Vec<&Request> {
    requests
        .iter()
        .filter(|request| request.is_message())
        .collect()
}

fn image(f: &Fixture, name: &str, width: u32) -> PathBuf {
    let workspace = f.config.get().workspace_path();
    std::fs::create_dir_all(&workspace).unwrap();
    let path = workspace.join(name);
    image::DynamicImage::new_rgb8(width, 2).save(&path).unwrap();
    path
}

#[tokio::test]
async fn equivalent_calls_block_default_explicit_and_aliases_across_batches() {
    for feishu in [true, false] {
        for explicit_first in [false, true] {
            for drop_receipt in [false, true] {
                let site = Site::new().await;
                let f = Fixture::new(&site.listener);
                let tools = site.tools(&f);
                let default = json!({"text":"same"});
                let target = explicit(feishu, "same", false);
                let (first, equivalent) = if explicit_first {
                    (target, default)
                } else {
                    (default, target)
                };
                let alias = if feishu {
                    json!({"content":" same ","open_id":" ou_A ","reply_to":" ","attachments":[],"ignored":true})
                } else {
                    json!({"msg":" same ","user_openid":"U_A","type":"private","quote_id":"","attachments":[],"ignored":true})
                };
                let (events, requests) = exercise(
                    &f,
                    &site,
                    &tools,
                    &RunContext::desktop("equivalent"),
                    Terminal::AllBlocked,
                    |batch, _| match batch {
                        0 => calls(
                            feishu,
                            batch,
                            vec![
                                first.clone(),
                                first.clone(),
                                equivalent.clone(),
                                json!({"text":"different"}),
                            ],
                        ),
                        1 => calls(feishu, batch, vec![alias.clone()]),
                        _ => vec![],
                    },
                    |request| {
                        assert!(request.is_message());
                        if drop_receipt {
                            Reply::Drop
                        } else {
                            Reply::Json(json!({"code":0,"data":{}}))
                        }
                    },
                )
                .await;
                assert_results(
                    &f,
                    &events,
                    &[Uncertain, Blocked, Blocked, Uncertain, Blocked],
                );
                let sent = messages(&requests);
                assert_eq!(
                    sent.len(),
                    2,
                    "{feishu}/{explicit_first}/{drop_receipt}: 原文和异文各一次"
                );
                assert_eq!(sent[0].path, sent[1].path);
                assert_ne!(sent[0].body, sent[1].body);
                assert!(sent[0].body.to_string().contains("same"));
                assert!(sent[1].body.to_string().contains("different"));
                let model_requests: Vec<_> = requests
                    .iter()
                    .filter(|r| r.path.ends_with("/completions"))
                    .collect();
                assert_eq!(model_requests.len(), 2, "全阻断批次落盘后不得再请求模型");
                assert_eq!(
                    model_requests[1].body["messages"]
                        .as_array()
                        .unwrap()
                        .last()
                        .unwrap()["tool_call_id"],
                    "b0_3"
                );
                let saved = f.on_disk();
                let (end, batch) = saved.messages.split_last().unwrap();
                assert!(matches!(end, Message::Assistant { origin: Some(o), .. }
                    if o.run_error().is_some_and(|s| s.contains("均已被阻止"))));
                assert!(matches!(batch.last(), Some(Message::Tool {
                    tool_call_id, status: Some(Blocked), success: false, ..
                }) if tool_call_id == "b1_0"));
            }
        }
    }
}

#[tokio::test]
async fn different_targets_quotes_and_content_remain_sendable() {
    for feishu in [true, false] {
        let site = Site::new().await;
        let f = Fixture::new(&site.listener);
        let tools = site.tools(&f);
        let quoted = if feishu {
            json!({"chat_id":"oc_room","text":"same","quote_message_id":"om_first"})
        } else {
            json!({"chat_id":"G_room","chat_type":"group","text":"same","quote_message_id":"REFIDX_first"})
        };
        let mut alias = quoted.clone();
        alias.as_object_mut().unwrap().remove("text");
        alias["message"] = json!(" same ");
        let mut other_quote = quoted.clone();
        other_quote["quote_message_id"] = json!(if feishu { "om_second" } else { "REFIDX_second" });
        let mut other_text = quoted.clone();
        other_text["text"] = json!("different");
        let (events, requests) = exercise(
            &f,
            &site,
            &tools,
            &RunContext::desktop("targets"),
            Terminal::Completed,
            |batch, _| {
                if batch == 0 {
                    calls(
                        feishu,
                        batch,
                        vec![
                            quoted.clone(),
                            alias.clone(),
                            other_quote.clone(),
                            explicit(feishu, "same", true),
                            other_text.clone(),
                        ],
                    )
                } else {
                    vec![]
                }
            },
            |request| {
                if request.method == "GET" {
                    Reply::Json(json!({"code":0,"data":{"items":[{"chat_id":"oc_room"}]}}))
                } else {
                    assert!(request.is_message());
                    Reply::Json(json!({"code":0,"data":{}}))
                }
            },
        )
        .await;
        assert_results(
            &f,
            &events,
            &[Uncertain, Blocked, Uncertain, Uncertain, Uncertain],
        );
        let sent = messages(&requests);
        assert_eq!(sent.len(), 4);
        if feishu {
            assert!(sent[0].path.ends_with("/om_first/reply"));
            assert!(sent[1].path.ends_with("/om_second/reply"));
            assert_eq!(sent[2].body["receive_id"], "ou_B");
        } else {
            assert_eq!(
                sent[0].body["message_reference"]["message_id"],
                "REFIDX_first"
            );
            assert_eq!(
                sent[1].body["message_reference"]["message_id"],
                "REFIDX_second"
            );
            assert_eq!(sent[2].path, "/v2/users/U_B/messages");
        }
    }
}

#[tokio::test]
async fn default_owner_change_uses_the_new_resolved_target() {
    for feishu in [true, false] {
        let site = Site::new().await;
        let f = Fixture::new(&site.listener);
        let tools = site.tools(&f);
        let (events, requests) = exercise(
            &f,
            &site,
            &tools,
            &RunContext::desktop("owner-change"),
            Terminal::Completed,
            |batch, _| match batch {
                0 => calls(feishu, batch, vec![json!({"text":"same"})]),
                1 => {
                    f.contacts
                        .set_owner(
                            if feishu { "feishu" } else { "qq" },
                            if feishu { "ou_B" } else { "U_B" },
                            "fixture",
                        )
                        .unwrap();
                    calls(
                        feishu,
                        batch,
                        vec![
                            json!({"text":"same"}),
                            explicit(feishu, "same", false),
                            explicit(feishu, "same", true),
                        ],
                    )
                }
                _ => vec![],
            },
            |_| Reply::Json(json!({"code":0,"data":{}})),
        )
        .await;
        assert_results(&f, &events, &[Uncertain, Uncertain, Blocked, Blocked]);
        let sent = messages(&requests);
        assert_eq!(sent.len(), 2);
        if feishu {
            assert_eq!(sent[0].body["receive_id"], "ou_A");
            assert_eq!(sent[1].body["receive_id"], "ou_B");
        } else {
            assert_eq!(sent[0].path, "/v2/users/U_A/messages");
            assert_eq!(sent[1].path, "/v2/users/U_B/messages");
        }
    }
}

#[tokio::test]
async fn partial_delivery_preserves_items_and_allows_only_the_requested_legal_remainder() {
    for feishu in [true, false] {
        for unknown in [false, true] {
            let site = Site::new().await;
            let f = Fixture::new(&site.listener);
            let tools = site.tools(&f);
            let first = image(&f, "first.png", 2);
            let remaining = image(&f, "remaining.png", 3);
            let batch_args = json!({"text":"report","attachments":[{"file_path":first},{"file_path":remaining}]});
            let mut alias = explicit(feishu, "report", false);
            alias["attachments"] = batch_args["attachments"].clone();
            let mut image_sends = 0;
            let (events, requests) = exercise(
                &f,
                &site,
                &tools,
                &RunContext::desktop("partial"),
                Terminal::Completed,
                |batch, _| match batch {
                    0 => calls(feishu, batch, vec![batch_args.clone()]),
                    1 => calls(
                        feishu,
                        batch,
                        vec![
                            alias.clone(),
                            json!({"content":" report "}),
                            json!({"attachments":[{"file_path":remaining}]}),
                            json!({"attachments":[{"file_path":first}]}),
                        ],
                    ),
                    _ => vec![],
                },
                |request| {
                    if request.is_attachment() {
                        image_sends += 1;
                        if image_sends == 1 {
                            return if unknown {
                                Reply::Json(json!({"code":0,"data":{}}))
                            } else {
                                Reply::Json(json!({"code":230001}))
                            };
                        }
                    }
                    accepted()
                },
            )
            .await;
            assert_results(
                &f,
                &events,
                &[
                    if unknown { Uncertain } else { Failed },
                    Blocked,
                    Blocked,
                    Success,
                    if unknown { Blocked } else { Success },
                ],
            );
            let sent = messages(&requests);
            assert_eq!(sent.len(), if unknown { 3 } else { 4 });
            assert_eq!(image_sends, if unknown { 2 } else { 3 });
            let first_result = events
                .iter()
                .find_map(|event| match event {
                    EngineEvent::ToolResult { result, .. } => Some(result),
                    _ => None,
                })
                .unwrap();
            assert!(first_result.contains("已接收 1 项"));
            assert!(first_result.contains("未发送 1 项"));
            // 剩余附件确实发送；不得只跳过重复正文后偷偷发送整批中的后续文件。
            let uploads: Vec<_> = requests
                .iter()
                .filter(|r| r.path.ends_with("/images") || r.path.ends_with("/files"))
                .collect();
            assert_eq!(uploads.len(), image_sends);
            if feishu {
                assert!(String::from_utf8_lossy(&uploads[1].bytes).contains("remaining.png"));
            } else {
                assert_ne!(uploads[0].body["file_data"], uploads[1].body["file_data"]);
            }
        }
    }
}

#[tokio::test]
async fn the_same_attachment_via_artifact_path_or_a_changed_batch_is_blocked() {
    for feishu in [true, false] {
        let site = Site::new().await;
        let f = Fixture::new(&site.listener);
        let tools = site.tools(&f);
        let path = image(&f, "same.png", 2);
        let (events, requests) = exercise(
            &f,
            &site,
            &tools,
            &RunContext::desktop("attachment-alias"),
            Terminal::Completed,
            |batch, request| match batch {
                0 => vec![sse_tool_call(
                    0,
                    "import",
                    "import_reply_image",
                    json!({"file_path":path}),
                )],
                1 => {
                    let result = request["messages"].as_array().unwrap().last().unwrap()["content"]
                        .as_str()
                        .unwrap();
                    let artifact: Value = serde_json::from_str(result).unwrap();
                    calls(
                        feishu,
                        batch,
                        vec![json!({"attachments":[{"artifact_id":artifact["artifact_id"]}]})],
                    )
                }
                2 => {
                    let mut other_target = explicit(feishu, "different", true);
                    other_target["attachments"] = json!([{"file_path":path}]);
                    calls(
                        feishu,
                        batch,
                        vec![
                            json!({"attachments":[{"file_path":path}]}),
                            json!({"text":"different","attachments":[{"file_path":path}]}),
                            other_target,
                        ],
                    )
                }
                _ => vec![],
            },
            |request| {
                if request.is_attachment() {
                    Reply::Json(json!({"code":0,"data":{}}))
                } else {
                    accepted()
                }
            },
        )
        .await;
        assert_results(
            &f,
            &events,
            &[Success, Uncertain, Blocked, Blocked, Uncertain],
        );
        assert_eq!(
            messages(&requests).len(),
            3,
            "首次附件、另一目标的正文和附件；被阻断整批不能先发异文"
        );
        assert_eq!(
            requests
                .iter()
                .filter(|r| r.path.ends_with("/images") || r.path.ends_with("/files"))
                .count(),
            2
        );
    }
}

#[tokio::test]
async fn revoking_source_owner_still_rejects_different_actions_and_remaining_files() {
    for source_feishu in [true, false] {
        let site = Site::new().await;
        let f = Fixture::new(&site.listener);
        let tools = site.tools(&f);
        let path = image(&f, "remaining.png", 2);
        let mut origin = MessageOrigin::new(
            if source_feishu {
                MessageSource::Feishu
            } else {
                MessageSource::Qq
            },
            TrustLevel::Owner,
        );
        origin.sender_id = Some(
            if source_feishu {
                "feishu:ou_A"
            } else {
                "qq:U_A"
            }
            .into(),
        );
        origin.chat_type = Some(if source_feishu { "p2p" } else { "c2c" }.into());
        origin.chat_id = Some(if source_feishu { "oc_private" } else { "U_A" }.into());
        let context = RunContext::new("revoked", origin, super::super::super::ReplyTarget::Desktop);
        let (events, requests) = exercise(
            &f,
            &site,
            &tools,
            &context,
            Terminal::Completed,
            |batch, _| match batch {
                0 => calls(
                    !source_feishu,
                    batch,
                    vec![json!({"text":"same","attachments":[{"file_path":path}]})],
                ),
                1 => {
                    f.contacts
                        .set_owner(
                            if source_feishu { "feishu" } else { "qq" },
                            if source_feishu { "ou_B" } else { "U_B" },
                            "fixture",
                        )
                        .unwrap();
                    calls(
                        !source_feishu,
                        batch,
                        vec![
                            json!({"text":"different"}),
                            json!({"attachments":[{"file_path":path}]}),
                        ],
                    )
                }
                _ => vec![],
            },
            |_| Reply::Json(json!({"code":0,"data":{}})),
        )
        .await;
        assert_results(&f, &events, &[Uncertain, Failed, Failed]);
        assert_eq!(messages(&requests).len(), 1);
        assert!(!requests
            .iter()
            .any(|r| r.path.ends_with("/images") || r.path.ends_with("/files")));
        for event in events
            .iter()
            .filter(|event| matches!(event, EngineEvent::ToolResult { status: Failed, .. }))
        {
            let EngineEvent::ToolResult { result, .. } = event else {
                unreachable!()
            };
            assert!(result.contains("主人身份已失效"), "{result}");
        }
    }
}
