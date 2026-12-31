//! 飞书 E 批：通过正式 handler 验证正文回执和 Done 后附件交付。
use super::*;
use crate::{
    channel::{
        delivery::{self, Outcome, Target},
        feishu::{
            handler::MessageHandler,
            stream::review7_e::{good, Reply, Request, Site},
        },
    },
    engine::Engine,
    file::{DesktopDeliveryEvent, DesktopDeliveryRun},
    tool::registry::ToolSet,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

fn engine(f: &Fixture) -> Arc<Engine> {
    Arc::new(Engine::new(
        f.config.clone(),
        f.llm.clone(),
        Arc::new(PromptAssembler::new(Arc::new(SoulRegistry::new(
            f.root.join("soul"),
        )))),
        Arc::new(
            ToolSet::new()
                .with_config(f.config.clone())
                .with_contacts(f.contacts.clone())
                .with_session(f.session.clone()),
        ),
        f.session.clone(),
        f.usage.clone(),
        Arc::new(f.vision.snapshot(f.config.get())),
        f.contacts.clone(),
    ))
}

fn handler(f: &Fixture, site: &Site, engine: Arc<Engine>) -> MessageHandler {
    let mut cfg = f.config.get().feishu;
    cfg.processing_reaction.clear();
    cfg.queued_reaction.clear();
    cfg.done_reaction.clear();
    cfg.failed_reaction.clear();
    MessageHandler::new(
        engine,
        site.api.clone(),
        cfg,
        String::new(),
        f.contacts.clone(),
    )
}

fn event() -> Vec<u8> {
    serde_json::to_vec(&json!({
        "header":{"event_type":"im.message.receive_v1","event_id":"event_one"},
        "event":{
            "sender":{"sender_type":"user","sender_id":{"open_id":"ou_owner"}},
            "message":{"message_id":"om_request","chat_id":"oc_private","chat_type":"p2p", "message_type":"text", "content":"{\"text\":\"synthetic request\"}"}
        }
    })).unwrap()
}

fn messages(log: &[Request]) -> Vec<&Request> {
    log.iter()
        .filter(|r| r.path.contains("/messages?"))
        .collect()
}

fn group_event() -> Vec<u8> {
    serde_json::to_vec(&json!({
        "header":{"event_type":"im.message.receive_v1","event_id":"event_group"},
        "event":{
            "sender":{"sender_type":"user","sender_id":{"open_id":"ou_owner"}},
            "message":{
                "message_id":"om_group_request","chat_id":"oc_group","chat_type":"group",
                "message_type":"text","content":"{\"text\":\"@_user_1 synthetic group request\"}",
                "mentions":[{"key":"@_user_1","id":{"open_id":"ou_bot"}}]
            }
        }
    }))
    .unwrap()
}

#[tokio::test]
async fn feishu_group_process_card_is_shown_to_non_owner_when_enabled() {
    let site = Site::new().await;
    let f = Fixture::new(&site.listener);
    let e = engine(&f);
    let mut cfg = f.config.get().feishu;
    cfg.processing_reaction.clear();
    cfg.queued_reaction.clear();
    cfg.done_reaction.clear();
    cfg.failed_reaction.clear();
    cfg.group_require_mention = true;
    cfg.show_thinking = true;
    let h = MessageHandler::new(
        e.clone(),
        site.api.clone(),
        cfg,
        "ou_bot".into(),
        f.contacts.clone(),
    );
    let event = serde_json::to_vec(&json!({
        "header":{"event_type":"im.message.receive_v1","event_id":"event_group_guest"},
        "event":{
            "sender":{"sender_type":"user","sender_id":{"open_id":"ou_guest"}},
            "message":{
                "message_id":"om_group_request","chat_id":"oc_group","chat_type":"group",
                "message_type":"text","content":"{\"text\":\"@_user_1 synthetic group request\"}",
                "mentions":[{"key":"@_user_1","id":{"open_id":"ou_bot"}}]
            }
        }
    }))
    .unwrap();
    assert!(!f.contacts.is_owner("feishu", "ou_guest"));
    let (_, log) = site
        .serve(h.handle(event), |request| {
            if request.path.ends_with("completions") {
                Reply::Model(
                    json!({"reasoning_content":"guest thought","content":"guest reply"}),
                    "stop",
                )
            } else {
                good()
            }
        })
        .await;
    assert!(messages(&log).is_empty());
    assert!(log
        .iter()
        .any(|request| request.path.ends_with("/cardkit/v1/cards")));
    let replies: Vec<_> = log
        .iter()
        .filter(|r| r.path == "/open-apis/im/v1/messages/om_group_request/reply")
        .collect();
    assert_eq!(replies.len(), 2, "过程卡片与正文都引用同一条触发消息");
    assert!(replies.iter().any(|request| request.body["content"]
        .as_str()
        .is_some_and(|content| content.contains("card_id"))));
    assert!(replies.iter().any(|request| request.body["content"]
        .as_str()
        .is_some_and(|content| content.contains("guest reply"))));
    assert_eq!(e.pending_count(), 0);
}

#[tokio::test]
async fn feishu_group_reply_quotes_the_triggering_message() {
    let site = Site::new().await;
    let f = Fixture::new(&site.listener);
    let e = engine(&f);
    let mut cfg = f.config.get().feishu;
    cfg.processing_reaction.clear();
    cfg.queued_reaction.clear();
    cfg.done_reaction.clear();
    cfg.failed_reaction.clear();
    cfg.group_require_mention = true;
    cfg.show_thinking = false;
    let h = MessageHandler::new(
        e.clone(),
        site.api.clone(),
        cfg,
        "ou_bot".into(),
        f.contacts.clone(),
    );
    let (_, log) = site
        .serve(h.handle(group_event()), |request| {
            if request.path.ends_with("completions") {
                Reply::Model(json!({"content":"group reply"}), "stop")
            } else {
                good()
            }
        })
        .await;
    assert!(messages(&log).is_empty(), "群聊不应再按 chat_id 直接发消息");
    let replies: Vec<_> = log
        .iter()
        .filter(|r| r.path == "/open-apis/im/v1/messages/om_group_request/reply")
        .collect();
    assert_eq!(replies.len(), 1);
    assert!(replies[0].body["content"]
        .as_str()
        .is_some_and(|content| content.contains("group reply")));
    assert!(replies[0].body.get("receive_id").is_none());
    assert_eq!(e.pending_count(), 0);
}

#[tokio::test]
async fn feishu_empty_last_round_does_not_repeat_tool_round_text() {
    let site = Site::new().await;
    let f = Fixture::new(&site.listener);
    f.contacts
        .bind_owner("feishu", None, "ou_owner", "oc_private", None, None)
        .unwrap();
    let e = engine(&f);
    let h = handler(&f, &site, e.clone());
    let mut rounds = 0;
    let (_, log) = site.serve(h.handle(event()), |request| {
        if request.path.ends_with("completions") {
            rounds += 1;
            if rounds == 1 {
                Reply::Model(json!({"content":"already sent", "tool_calls":[sse_tool_call(0,"read","list_session_history",json!({}))]}), "tool_calls")
            } else { Reply::Model(json!({"content":""}), "stop") }
        } else { good() }
    }).await;
    assert_eq!(rounds, 2);
    let posts: Vec<_> = messages(&log)
        .into_iter()
        .filter(|r| r.body["content"].as_str().unwrap().contains("already sent"))
        .collect();
    assert_eq!(posts.len(), 1, "工具前正文不能被累计 Done 补发");
    assert!(!messages(&log)
        .iter()
        .any(|r| r.body.to_string().contains("没有产出内容")));
    assert_eq!(e.pending_count(), 0);
}

#[tokio::test]
async fn feishu_missing_receipt_does_not_claim_empty_output_or_retry() {
    for receipt in ["confirmed", "missing_id", "disconnect"] {
        let site = Site::new().await;
        let f = Fixture::new(&site.listener);
        let e = engine(&f);
        let h = handler(&f, &site, e.clone());
        let (_, log) = site
            .serve(h.handle(event()), |request| {
                if request.path.ends_with("completions") {
                    Reply::Model(json!({"content":"fixture reply"}), "stop")
                } else if request.body["content"]
                    .as_str()
                    .unwrap_or("")
                    .contains("fixture reply")
                {
                    match receipt {
                        "disconnect" => Reply::Drop,
                        "missing_id" => Reply::Json(json!({"code":0,"data":{}})),
                        _ => good(),
                    }
                } else {
                    good()
                }
            })
            .await;
        let posts = messages(&log);
        assert_eq!(
            posts.len(),
            1,
            "已尝试正文回执未知时，不能重发或发送空产出提示"
        );
        assert!(posts[0].body.to_string().contains("fixture reply"));
        assert_eq!(e.pending_count(), 0);
    }
}

#[tokio::test]
async fn feishu_unknown_text_receipt_does_not_mark_done_or_failed() {
    for receipt in ["confirmed", "rejected", "unknown"] {
        let site = Site::new().await;
        let f = Fixture::new(&site.listener);
        let e = engine(&f);
        let mut cfg = f.config.get().feishu;
        cfg.processing_reaction.clear();
        cfg.queued_reaction.clear();
        cfg.done_reaction = "DONE".into();
        cfg.failed_reaction = "FAILED".into();
        let h = MessageHandler::new(
            e.clone(),
            site.api.clone(),
            cfg,
            String::new(),
            f.contacts.clone(),
        );
        let (_, log) = site
            .serve(h.handle(event()), |request| {
                if request.path.ends_with("completions") {
                    Reply::Model(json!({"content":"fixture reply"}), "stop")
                } else if request.path.contains("/messages?") {
                    match receipt {
                        "unknown" => Reply::Json(json!({"code":0,"data":{}})),
                        "rejected" => Reply::Json(json!({"code":999,"msg":"fixture rejection"})),
                        _ => good(),
                    }
                } else {
                    good()
                }
            })
            .await;
        assert_eq!(messages(&log).len(), 1);
        let reactions: Vec<_> = log
            .iter()
            .filter(|r| r.path.ends_with("/reactions"))
            .collect();
        assert_eq!(reactions.len(), usize::from(receipt != "unknown"));
        if let Some(reaction) = reactions.first() {
            assert_eq!(
                reaction.body["reaction_type"]["emoji_type"],
                if receipt == "confirmed" {
                    "DONE"
                } else {
                    "FAILED"
                }
            );
        }
        assert_eq!(e.pending_count(), 0);
    }
}

#[tokio::test]
async fn feishu_genuinely_empty_reply_keeps_one_empty_output_hint() {
    let site = Site::new().await;
    let f = Fixture::new(&site.listener);
    let e = engine(&f);
    let h = handler(&f, &site, e.clone());
    let (_, log) = site
        .serve(h.handle(event()), |request| {
            if request.path.ends_with("completions") {
                Reply::Model(json!({"content":""}), "stop")
            } else {
                good()
            }
        })
        .await;
    let posts = messages(&log);
    assert_eq!(posts.len(), 1);
    assert!(posts[0].body.to_string().contains("没有产出内容"));
    assert_eq!(e.pending_count(), 0);
}

/// 屏障保持真实后置压缩或卡片 HTTP 未返回。观察截止只用于释放屏障，
/// 让旧实现也能正常返回；产品红灯落在屏障前上传次数，而不是夹具超时。
async fn delivery_before_blocked_maintenance(compression: bool, unknown_receipt: bool) {
    let site = Site::new().await;
    let f = Fixture::with_config(&site.listener, |cfg| {
        cfg.feishu.enabled = true;
        cfg.feishu.show_thinking = true;
        cfg.feishu.reply_attachments = true;
        cfg.models[0].context_window = Some(100_000);
        cfg.models[0].max_output_tokens = Some(512);
        cfg.session_memory.compress_threshold = 80_000;
        cfg.session_memory.compress_trigger_ratio = 1.0;
        cfg.session_memory.preserve_recent_rounds = 0;
    });
    f.contacts
        .set_owner("feishu", "ou_owner", "synthetic owner")
        .unwrap();
    let e = engine(&f);
    let h = handler(&f, &site, e.clone());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let final_ready = Arc::new(Notify::new());
    if compression {
        final_ready.notify_one();
    }
    let uploaded = Arc::new(Notify::new());
    let gate_open = AtomicBool::new(false);
    let uploads_before_release = AtomicUsize::new(0);
    let mut rounds = 0;
    let work = async {
        let run = h.handle(event());
        let probe = async {
            entered.notified().await;
            let _ = tokio::time::timeout(Duration::from_secs(1), uploaded.notified()).await;
            gate_open.store(true, Ordering::SeqCst);
            release.notify_one();
        };
        tokio::join!(run, probe);
    };
    let (_, log) = site.serve(work, |request| {
        if request.path.ends_with("completions") {
            if request.body["stream"] == false {
                assert!(compression, "慢卡片对照不应触发压缩");
                return Reply::Hold {
                    entered: entered.clone(), release: release.clone(),
                    body: json!({"choices":[{"message":{"content":json!({"title":"synthetic summary", "summary":["report generated"]}).to_string()}}]}),
                };
            }
            rounds += 1;
            return match rounds {
                1 => Reply::Model(json!({"tool_calls":[sse_tool_call(0,"prepare","create_reply_file",json!({"name":"report.txt", "content":"synthetic report"}))]}), "tool_calls"),
                2 => {
                    let receipt: Value = serde_json::from_str(request.body["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap()).unwrap();
                    assert!(receipt["artifact_id"].is_string(), "附件创建必须成功");
                    Reply::Model(json!({"tool_calls":[sse_tool_call(0,"attach","attach_file",json!({"artifact_id":receipt["artifact_id"]}))]}), "tool_calls")
                }
                3 => Reply::FinalAfter { ready: final_ready.clone(), input_tokens: if compression { 90_000 } else { 100 } },
                _ => panic!("不应额外执行模型轮次"),
            };
        }
        if !compression && request.path.ends_with("/cardkit/v1/cards") {
            final_ready.notify_one();
            return Reply::Hold {
                entered: entered.clone(), release: release.clone(),
                body: json!({"code":0,"data":{"card_id":"card_one"}}),
            };
        }
        if unknown_receipt && request.path.ends_with("/messages/om_request/reply") {
            return Reply::Json(json!({"code":0,"data":{}}));
        }
        if request.path.ends_with("/im/v1/files") {
            assert!(String::from_utf8_lossy(&request.raw).contains("synthetic report"));
            if !gate_open.load(Ordering::SeqCst) { uploads_before_release.fetch_add(1, Ordering::SeqCst); }
            uploaded.notify_one();
        }
        good()
    }).await;
    assert_eq!(rounds, 3);
    assert_eq!(
        uploads_before_release.load(Ordering::SeqCst),
        1,
        "收到 Done 后必须在{}屏障释放前上传已提交附件",
        if compression {
            "后置压缩"
        } else {
            "慢卡片"
        }
    );
    assert_eq!(
        log.iter()
            .filter(|r| r.path.ends_with("/im/v1/files"))
            .count(),
        1,
        "收尾不得重复上传"
    );
    assert_eq!(
        log.iter()
            .filter(|r| r.path.ends_with("/messages/om_request/reply"))
            .count(),
        1,
        "唯一附件交付入口只回复一次"
    );
    let delivery = f
        .on_disk()
        .messages
        .iter()
        .filter_map(|message| {
            if let Message::Assistant {
                origin: Some(origin),
                ..
            } = message
            {
                origin.extra.get("desktop_delivery").cloned()
            } else {
                None
            }
        })
        .next_back()
        .map(|value| serde_json::from_value::<crate::file::DesktopDelivery>(value).unwrap());
    // 后置压缩可移走当前消息，慢卡片对照则直接核对持久收据。
    if let Some(delivery) = delivery {
        assert_eq!(
            e.attachment_receipt(&delivery.attachments[0].id).status(),
            if unknown_receipt {
                Outcome::Unknown
            } else {
                Outcome::Sent
            }
        );
    }
    assert_eq!(e.pending_count(), 0);
}

#[tokio::test]
async fn done_attachment_is_delivered_while_post_run_compression_is_blocked() {
    delivery_before_blocked_maintenance(true, false).await;
}

#[tokio::test]
async fn done_attachment_is_delivered_while_an_earlier_card_request_is_blocked() {
    delivery_before_blocked_maintenance(false, false).await;
}

#[tokio::test]
async fn done_attachment_unknown_receipt_is_not_resubmitted_during_finalization() {
    delivery_before_blocked_maintenance(false, true).await;
}

fn committed(f: &Fixture, e: &Engine, age: i64) -> DesktopDeliveryEvent {
    let draft = DesktopDeliveryRun::default();
    let receipt: Value = serde_json::from_str(
        &draft
            .create_file(&json!({"name":"report.txt","content":"synthetic report"}))
            .unwrap(),
    )
    .unwrap();
    draft.attach(&receipt).unwrap();
    let snapshot = draft.snapshot(e.file_store(), &f.on_disk().id).unwrap();
    let metadata = snapshot.metadata.clone();
    snapshot.commit();
    let mut origin = MessageOrigin::new(MessageSource::Feishu, TrustLevel::Owner);
    origin.chat_type = Some("p2p".into());
    origin.chat_id = Some("oc_private".into());
    origin.message_id = Some("om_request".into());
    origin.sender_id = Some("feishu:ou_owner".into());
    origin.run_id = Some(format!("delivery-{}", metadata.message_id));
    let user = history::user_entry("生成报告", Some(origin.clone()), "2026-12-23 10:00:00");
    origin
        .extra
        .insert("desktop_delivery".into(), json!(metadata));
    origin.extra.insert(
        "channel_delivery_at".into(),
        json!(chrono::Utc::now().timestamp() - age),
    );
    f.session
        .update_current_session(&[
            user,
            Message::Assistant {
                time: "2026-12-23 10:00:00".into(),
                content: String::new(),
                reasoning_content: None,
                tool_calls: None,
                token_usage: Default::default(),
                model: "fixture".into(),
                origin: Some(origin),
            },
        ])
        .unwrap();
    DesktopDeliveryEvent {
        metadata,
        content: String::new(),
        thought: String::new(),
    }
}

#[tokio::test]
async fn attachment_window_and_persisted_exclusive_unknown_receipt_stay_enforced() {
    let site = Site::new().await;
    let f = Fixture::with_config(&site.listener, |cfg| {
        cfg.feishu.enabled = true;
        cfg.feishu.reply_attachments = true;
    });
    f.contacts
        .set_owner("feishu", "ou_owner", "synthetic owner")
        .unwrap();
    let e = engine(&f);
    let target = Target::Feishu {
        chat_id: "oc_private".into(),
        message_id: "om_request".into(),
    };
    let now = 1_800_000_000_i64;
    for age in [0, 299, 300, 301, -10] {
        let mut origin = MessageOrigin::new(MessageSource::Feishu, TrustLevel::Owner);
        origin
            .extra
            .insert("channel_delivery_at".into(), json!(now - age));
        assert_eq!(
            crate::engine::delivery_is_fresh_at(&origin, now),
            (0..300).contains(&age),
            "age={age}，不得扩大 300 秒窗口或允许未来时间"
        );
    }
    // 实际授权与持久领取使用远离边界的样本；边界只由上面的确定性时钟验证。
    for age in [0, 600, -600] {
        let snapshot = committed(&f, &e, age);
        let id = &snapshot.metadata.attachments[0].id;
        let allowed = age == 0;
        assert_eq!(e.authorize_channel_attachment(&target, id).is_ok(), allowed);
        let mut calls = 0;
        let first = delivery::deliver(&e, &target, id, |_, _| {
            calls += 1;
            async { Outcome::Unknown }
        })
        .await;
        assert_eq!(calls, usize::from(allowed));
        assert_eq!(
            first,
            if allowed {
                Outcome::Unknown
            } else {
                Outcome::Failed
            }
        );
        let reopened = engine(&f);
        assert_eq!(
            delivery::deliver(&reopened, &target, id, |_, _| async {
                panic!("持久独占收据阻止重开后的第二次网络提交")
            })
            .await,
            first
        );
    }
}

#[tokio::test]
async fn committed_attachment_still_requires_current_owner_opt_in_and_exact_target() {
    let site = Site::new().await;
    let f = Fixture::with_config(&site.listener, |cfg| {
        cfg.feishu.enabled = true;
        cfg.feishu.reply_attachments = true;
    });
    f.contacts
        .set_owner("feishu", "ou_owner", "synthetic owner")
        .unwrap();
    let e = engine(&f);
    let snapshot = committed(&f, &e, 0);
    let id = &snapshot.metadata.attachments[0].id;
    let target = Target::Feishu {
        chat_id: "oc_private".into(),
        message_id: "om_request".into(),
    };
    assert!(e.authorize_channel_attachment(&target, id).is_ok());
    for wrong in [
        Target::Feishu {
            chat_id: "oc_other".into(),
            message_id: "om_request".into(),
        },
        Target::Feishu {
            chat_id: "oc_private".into(),
            message_id: "om_other".into(),
        },
    ] {
        assert!(e.authorize_channel_attachment(&wrong, id).is_err());
    }
    f.contacts
        .set_owner("feishu", "ou_replacement", "replacement")
        .unwrap();
    assert!(e.authorize_channel_attachment(&target, id).is_err());
    f.contacts
        .set_owner("feishu", "ou_owner", "synthetic owner")
        .unwrap();
    let mut cfg = f.config.get();
    cfg.feishu.reply_attachments = false;
    f.config.save(cfg).unwrap();
    assert!(e.authorize_channel_attachment(&target, id).is_err());
    assert_eq!(
        e.attachment_receipt(id).status(),
        Outcome::Pending,
        "授权检查不能提前领取附件"
    );
}
