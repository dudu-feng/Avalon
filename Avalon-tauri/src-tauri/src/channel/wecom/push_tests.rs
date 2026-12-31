use super::*;
use crate::{
    channel::wecom::{Target, WecomHandle},
    tool::{DeliveryFailure, ToolContext, ToolRegistry, ToolSet},
};

const TOOL: &str = "wecom_send_to";

impl Mock {
    fn handle(&self) -> Arc<WecomHandle> {
        let handle = Arc::new(WecomHandle::default());
        *handle.runtime.lock().unwrap() = Some(self.runtime.clone());
        handle
    }
    fn tools(&self) -> Arc<ToolSet> {
        Arc::new(
            ToolSet::new()
                .with_contacts(self.runtime.contacts.clone())
                .with_wecom(self.handle()),
        )
    }
    async fn ready(&mut self) {
        self.auth().await;
        timeout(Duration::from_secs(2), async {
            while !self.runtime.online.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    async fn next_push(&mut self) -> Value {
        let frame = timeout(Duration::from_secs(2), self.received.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frame["cmd"], "aibot_send_msg");
        assert!(frame["headers"]["req_id"]
            .as_str()
            .unwrap()
            .starts_with("wecom_send_"));
        frame
    }
}

#[tokio::test]
async fn owner_push_without_callback_and_passive_reply_have_independent_receipts() {
    let mut m = Mock::new().await;
    let tools = m.tools();
    let ctx = ToolContext::owner_desktop();
    let args = json!({"text":"**通知**"});
    assert!(tools
        .invoke_tool_result(&ctx, TOOL, &args)
        .await
        .unwrap_err()
        .contains("尚未就绪"));
    m.ready().await;
    let send = tools.invoke_tool_result(&ctx, TOOL, &args);
    let platform = async {
        let frame = m.next_push().await;
        assert_eq!(
            frame["body"],
            json!({"chatid":"user","chat_type":1,"msgtype":"markdown","markdown":{"content":"**通知**"}})
        );
        let client = m.callback().await;
        let passive = tokio::spawn(async move {
            client
                .send(
                    proto::stream("callback", "s", "答复", true),
                    Arc::new(|| Ok(())),
                )
                .await
        });
        let reply = m.received.recv().await.unwrap();
        assert_eq!(reply["cmd"], "aibot_respond_msg");
        assert_eq!(reply["headers"]["req_id"], "callback");
        m.ack(&reply, 0).await;
        passive.await.unwrap().unwrap();
        m.ack(&frame, 0).await;
    };
    let (result, ()) = tokio::join!(send, platform);
    assert!(result.unwrap().contains("平台已接收 1 项"));
    let explicit = json!({"chat_id":"user","chat_type":"single","text":"**通知**"});
    assert!(tools
        .invoke_tool_result(&ctx, TOOL, &explicit)
        .await
        .unwrap_err()
        .contains("阻断"));
    assert!(m.received.try_recv().is_err());
    m.close().await;
    assert!(tools
        .invoke_tool_result(&ctx, TOOL, &args)
        .await
        .unwrap_err()
        .contains("未运行"));
}

#[tokio::test]
async fn member_group_and_opaque_owner_use_exact_scoped_targets() {
    let mut m = Mock::new().await;
    m.ready().await;
    m.runtime.contacts.unbind_wecom_owner().unwrap();
    m.runtime
        .contacts
        .bind_wecom_owner(&m.runtime.config.bot_id, "qq:用户:一")
        .unwrap();
    let ctx = ToolContext::owner_desktop();
    let tools = m.tools();
    let mut ids = HashSet::new();
    for (args, kind, id) in [
        (json!({"text":"通知"}), 1, "qq:用户:一"),
        (
            json!({"text":"通知","chat_type":"single","chat_id":"member"}),
            1,
            "member",
        ),
        (
            json!({"text":"通知","chat_type":"group","chat_id":"room"}),
            2,
            "room",
        ),
    ] {
        let (sent, ()) = tokio::join!(tools.invoke_tool_result(&ctx, TOOL, &args), async {
            let frame = m.next_push().await;
            assert_eq!(frame["body"]["chat_type"], kind);
            assert_eq!(frame["body"]["chatid"], id);
            assert!(ids.insert(frame["headers"]["req_id"].as_str().unwrap().to_owned()));
            m.ack(&frame, 0).await;
        });
        sent.unwrap();
    }
    m.close().await;
}

#[tokio::test]
async fn explicit_targets_do_not_require_contact_binding_or_a_default_owner() {
    let mut m = Mock::new().await;
    m.ready().await;
    let tools = m.tools();
    let ctx = ToolContext::owner_desktop();
    // 无需联系人绑定或接收名单。相同原始 ID 的单聊、群聊是不同投递目标。
    for (kind, code) in [("single", 1), ("group", 2)] {
        if kind == "group" {
            m.runtime.unbind().unwrap();
        }
        let args = json!({"text":"通知","chat_type":kind,"chat_id":"new:recipient"});
        let (sent, ()) = tokio::join!(tools.invoke_tool_result(&ctx, TOOL, &args), async {
            let frame = m.next_push().await;
            assert_eq!(frame["body"]["chat_type"], code);
            assert_eq!(frame["body"]["chatid"], "new:recipient");
            m.ack(&frame, 0).await;
        });
        sent.unwrap();
    }
    let args = json!({"text":"私聊","chat_type":"single","chat_id":"qq:new:user"});
    let (sent, ()) = tokio::join!(tools.invoke_tool_result(&ctx, TOOL, &args), async {
        let frame = m.next_push().await;
        assert_eq!(frame["body"]["chatid"], "qq:new:user");
        m.ack(&frame, 0).await;
    });
    sent.unwrap();
    assert!(tools
        .invoke_tool_result(&ctx, TOOL, &json!({"text":"默认目标"}))
        .await
        .unwrap_err()
        .contains("绑定主人"));
    assert!(m.received.try_recv().is_err());
    m.close().await;
}

#[tokio::test]
async fn invalid_parameters_never_fall_back_to_owner() {
    let mut m = Mock::new().await;
    m.ready().await;
    let ctx = ToolContext::owner_desktop();
    let tools = m.tools();
    for args in [
        json!({"text":" "}),
        json!({"text":"中".repeat(6827)}),
        json!({"text":"x","chat_id":""}),
        json!({"text":"x","chat_type":"single"}),
        json!({"text":"x","chat_id":null,"chat_type":"group"}),
        json!({"text":"x","chat_id":"room\nname","chat_type":"group"}),
        json!({"text":"x","chat_id":"a".repeat(257),"chat_type":"single"}),
        json!({"text":"x","chat_id":"wecom:5:other:user","chat_type":"single"}),
        json!({"text":"x","chat_id":" member","chat_type":"single"}),
        json!({"text":"x","chat_id":"user","chat_type":"c2c"}),
        json!({"text":"x","quote_message_id":"quoted"}),
        json!({"text":"x","attachments":[{"file_path":"ignored"}]}),
        json!({"text":"x","userid":"other"}),
    ] {
        assert!(timeout(
            Duration::from_secs(1),
            tools.invoke_tool_result(&ctx, TOOL, &args)
        )
        .await
        .unwrap()
        .is_err());
    }
    assert!(m.received.try_recv().is_err());
    m.close().await;
}

#[tokio::test]
async fn rejection_releases_claim_but_timeout_and_late_ack_block_duplicates() {
    let mut m = Mock::new().await;
    m.ready().await;
    let tools = m.tools();
    let ctx = ToolContext::owner_desktop();
    let args = json!({"text":"中".repeat(6826)+"ab"});
    let (_stop, cancel) = watch::channel(false);
    let invoke = || tools.invoke_scheduled(&ctx, TOOL, &args, &cancel, None);
    let (rejected, ()) = tokio::join!(invoke(), async {
        let frame = m.next_push().await;
        assert_eq!(
            frame["body"]["markdown"]["content"].as_str().unwrap().len(),
            proto::MAX_CONTENT
        );
        m.ack(&frame, 40001).await;
    });
    let error = rejected.unwrap().result.unwrap_err();
    assert!(error.contains("40001") && !error.contains("synthetic response"));
    let (unknown, frame) = tokio::join!(invoke(), async {
        let frame = m.next_push().await;
        assert_eq!(
            invoke().await.unwrap().delivery_failure,
            Some(DeliveryFailure::Blocked)
        );
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(11)).await;
        frame
    });
    tokio::time::resume();
    assert_eq!(
        unknown.unwrap().delivery_failure,
        Some(DeliveryFailure::Unconfirmed)
    );
    m.ack(&frame, 0).await;
    assert_eq!(
        invoke().await.unwrap().delivery_failure,
        Some(DeliveryFailure::Blocked)
    );
    assert!(m.received.try_recv().is_err());
    m.close().await;
}

#[tokio::test]
async fn replacement_after_submission_returns_unknown_and_revokes_the_handle() {
    let mut m = Mock::new().await;
    m.ready().await;
    let tools = m.tools();
    let ctx = ToolContext::owner_desktop();
    let args = json!({"text":"已写入但未确认"});
    let (_stop, cancel) = watch::channel(false);
    let (sent, ()) = tokio::join!(
        tools.invoke_scheduled(&ctx, TOOL, &args, &cancel, None),
        async {
            m.next_push().await;
            m.output.send(json!({"cmd":"aibot_event_callback","body":{"aibotid":"bot","event":{"eventtype":"disconnected_event"}}})).await.unwrap();
        }
    );
    assert_eq!(
        sent.unwrap().delivery_failure,
        Some(DeliveryFailure::Unconfirmed)
    );
    assert!(matches!(
        m.task.await.unwrap(),
        Err(ConnectionError::Fatal(_))
    ));
    assert!(tools
        .invoke_tool_result(&ctx, TOOL, &args)
        .await
        .unwrap_err()
        .contains("未运行"));
    m.server.abort();
    let _ = std::fs::remove_dir_all(m.root);
}

#[tokio::test]
async fn queued_push_rechecks_source_cancellation_and_binding_at_write_time() {
    let mut m = Mock::new().await;
    m.ready().await;
    let (client, mut requests, _alive) = Client::test_channel();
    let client = Arc::new(client);
    *m.runtime.client.lock().unwrap() = Arc::downgrade(&client);
    let tools = m.tools();
    let ctx = ToolContext::owner_desktop();
    for action in ["停止来源", "取消调用", "重新绑定", "丢弃调用"] {
        let source = ChannelInstance::new();
        let (stop, cancel) = watch::channel(false);
        let args = json!({"text":action});
        let mut send =
            Box::pin(source.scope(tools.invoke_scheduled(&ctx, TOOL, &args, &cancel, None)));
        let request = tokio::select! {
            r = requests.recv() => r.unwrap(),
            _ = &mut send => panic!("应等待 writer 处理"),
        };
        assert!((request.check)().is_ok());
        match action {
            "停止来源" => source.cancel(),
            "取消调用" => {
                stop.send_replace(true);
            }
            "重新绑定" => {
                m.runtime.unbind().unwrap();
                m.runtime.contacts.bind_wecom_owner("bot", "user").unwrap();
            }
            _ => drop(send),
        }
        assert!((request.check)().is_err(), "{action}");
    }
    m.close().await;
}

#[tokio::test]
async fn push_shares_reply_quota_and_cannot_follow_rebinding_or_disconnect() {
    let mut m = Mock::new().await;
    m.ready().await;
    let handle = m.handle();
    let prepare = || handle.prepare(Target::Owner, Arc::new(|| Ok(()))).unwrap();
    let stale = prepare();
    m.runtime.unbind().unwrap();
    m.runtime.contacts.bind_wecom_owner("bot", "user").unwrap();
    assert!(stale.send("撤权").await.is_err());
    let key = proto::Route::from("user").key("bot");
    for _ in 0..28 {
        assert!(m.runtime.rates.reserve(&key, false).is_none());
    }
    assert!(prepare()
        .send("额度")
        .await
        .unwrap_err()
        .to_string()
        .contains("频率"));
    assert!(m.runtime.rates.reserve(&key, true).is_none());
    assert!(m.received.try_recv().is_err());
    let stale = prepare();
    m.server.abort();
    assert!(m.task.await.unwrap().is_err());
    assert!(handle.prepare(Target::Owner, Arc::new(|| Ok(()))).is_err());
    assert!(stale
        .send("断开")
        .await
        .unwrap_err()
        .to_string()
        .contains("断开"));
    let _ = std::fs::remove_dir_all(m.root);
}

impl Mock {
    async fn upload_frame(&mut self, cmd: &str, body: Value) -> Value {
        let request = timeout(Duration::from_secs(4), self.received.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(request["cmd"], cmd);
        self.output
            .send(json!({"headers":request["headers"], "errcode":0, "body":body}))
            .await
            .unwrap();
        request["body"].clone()
    }
}

#[tokio::test]
async fn group_text_and_chunked_attachment_are_acknowledged_and_deduplicated() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let mut m = Mock::new().await;
    m.ready().await;
    let tools = m.tools();
    let mut ctx = ToolContext::owner_desktop();
    let files = Arc::new(crate::file::DesktopDeliveryRun::default());
    let content = "a".repeat(512 * 1024) + "结尾";
    let receipt: Value = serde_json::from_str(
        &files
            .create_file(&json!({"name":"报告.txt","content":content}))
            .unwrap(),
    )
    .unwrap();
    ctx.desktop_delivery = Some(files);
    let args = json!({"text":"附上报告","chat_id":"room","chat_type":"group","attachments":[{"artifact_id":receipt["artifact_id"]}]});
    let mut duplicate = args.clone();
    duplicate["attachments"] = json!([args["attachments"][0], args["attachments"][0]]);
    assert!(tools
        .invoke_tool_result(&ctx, TOOL, &duplicate)
        .await
        .unwrap_err()
        .contains("相同附件"));
    assert!(m.received.try_recv().is_err());
    let platform = async {
        let first = m.next_push().await;
        assert_eq!(first["body"]["chatid"], "room");
        m.ack(&first, 0).await;
        let init = m
            .upload_frame("aibot_upload_media_init", json!({"upload_id":"up"}))
            .await;
        assert_eq!(init["total_chunks"], 2);
        assert_eq!(init["total_size"], content.len());
        assert_eq!(init["filename"], "报告.txt");
        assert_eq!(init["type"], "file");
        assert_eq!(init["md5"].as_str().unwrap().len(), 32);
        for (i, chunk) in content.as_bytes().chunks(512 * 1024).enumerate() {
            let body = m.upload_frame("aibot_upload_media_chunk", json!({})).await;
            assert_eq!(body["upload_id"], "up");
            assert_eq!(body["chunk_index"], i);
            assert_eq!(
                STANDARD
                    .decode(body["base64_data"].as_str().unwrap())
                    .unwrap(),
                chunk
            );
        }
        let end = m
            .upload_frame(
                "aibot_upload_media_finish",
                json!({"media_id":"media","type":"file"}),
            )
            .await;
        assert_eq!(end["upload_id"], "up");
        let file = m.next_push().await;
        assert_eq!(
            file["body"],
            json!({"chatid":"room","chat_type":2,"msgtype":"file","file":{"media_id":"media"}})
        );
        m.ack(&file, 0).await;
    };
    let (result, ()) = tokio::join!(tools.invoke_tool_result(&ctx, TOOL, &args), platform);
    assert!(result.unwrap().contains("平台已接收 2 项"));
    assert!(tools.invoke_tool_result(&ctx, TOOL, &args).await.is_err());
    assert!(m.received.try_recv().is_err());
    m.close().await;
}

#[tokio::test]
async fn image_only_checks_receipt_and_owner_between_upload_and_send() {
    let mut m = Mock::new().await;
    m.ready().await;
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let (file, bytes) = crate::file::validate_channel_file("photo.png", png.into_inner()).unwrap();
    for mode in ["ok", "missing", "revoked"] {
        let push = m
            .handle()
            .prepare(Target::Owner, Arc::new(|| Ok(())))
            .unwrap();
        let platform = async {
            let init = m
                .upload_frame("aibot_upload_media_init", json!({"upload_id":"u"}))
                .await;
            assert_eq!(init["type"], "image");
            m.upload_frame("aibot_upload_media_chunk", json!({})).await;
            let end = m.received.recv().await.unwrap();
            assert_eq!(end["cmd"], "aibot_upload_media_finish");
            if mode == "revoked" {
                m.runtime.unbind().unwrap();
            }
            let body = if mode == "missing" {
                json!({})
            } else {
                json!({"media_id":"image_id"})
            };
            m.output
                .send(json!({"headers":end["headers"],"errcode":0,"body":body}))
                .await
                .unwrap();
            if mode == "ok" {
                let f = m.next_push().await;
                assert_eq!(f["body"]["image"]["media_id"], "image_id");
                assert_eq!(f["body"]["chatid"], "user");
                m.ack(&f, 0).await;
            }
        };
        let (result, ()) = tokio::join!(push.send_attachment(&file, &bytes), platform);
        assert_eq!(result.is_ok(), mode == "ok");
        assert!(m.received.try_recv().is_err());
    }
    m.close().await;
}
