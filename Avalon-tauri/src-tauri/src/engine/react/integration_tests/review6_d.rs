use super::*;
use crate::config::ObserveMode;
use crate::tool::registry::ToolSet;

async fn images(
    inline: bool,
    lazy: bool,
    fail: bool,
    confirm: bool,
    enabled: bool,
    delivery: bool,
    acknowledgement: &str,
) {
    let a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Fixture::with_config(&a, |cfg| {
        cfg.models.truncate(1);
        cfg.models[0].name = "chatA".into();
        cfg.models[0].modelname = "modelA".into();
        cfg.models[0].supports_vision = inline;
        cfg.active_model = "chatA".into();
        let mut second = cfg.models[0].clone();
        second.name = "observeB".into();
        second.modelname = "modelB".into();
        second.url = format!("http://{}", b.local_addr().unwrap());
        second.supports_vision = true;
        cfg.models.push(second);
        cfg.vision.model = "observeB".into();
        cfg.vision.enabled = enabled;
        cfg.vision.confirm_before_send = confirm;
        cfg.vision.observe_mode = if lazy {
            ObserveMode::Lazy
        } else {
            ObserveMode::Always
        };
    });
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let file = f
        .vision
        .file_store()
        .save(crate::file::SaveRequest {
            bytes: png.get_ref(),
            original_name: "sample.png",
            declared_mime: Some("image/png"),
            source: crate::file::FileSource::Upload,
            session_id: None,
            message_id: None,
        })
        .unwrap();
    let path = file.path.clone();
    let mut input = UserInput::plain("sample");
    if delivery {
        input.delivery_files.push(file.path);
    } else {
        input
            .attachments
            .push(crate::vision::ChatAttachment { path: file.path });
    }
    if acknowledgement == "snapshot" {
        let mut second_png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(3, 4)
            .write_to(&mut second_png, image::ImageFormat::Png)
            .unwrap();
        let second = f
            .vision
            .file_store()
            .save(crate::file::SaveRequest {
                bytes: second_png.get_ref(),
                original_name: "second.png",
                declared_mime: Some("image/png"),
                source: crate::file::FileSource::Upload,
                session_id: None,
                message_id: None,
            })
            .unwrap();
        input
            .attachments
            .push(crate::vision::ChatAttachment { path: second.path });
    }
    let recipients = f.vision.capability().recipients;
    input.image_acknowledgements = recipients
        .iter()
        .take(if acknowledgement == "one" {
            1
        } else if acknowledgement == "none" {
            0
        } else {
            usize::MAX
        })
        .map(|recipient| recipient.id.clone())
        .collect();
    if acknowledgement.starts_with("stale_") {
        let mut cfg = f.config.get();
        if acknowledgement == "stale_url" {
            cfg.models[0].url.push_str("/changed");
        } else {
            cfg.models[0].modelname.push_str("-changed");
        }
        f.config.save(cfg).unwrap();
    }
    let should_reject = confirm
        && enabled
        && !delivery
        && matches!(
            acknowledgement,
            "none" | "one" | "stale_url" | "stale_model"
        );
    let tools = ToolSet::new();
    let (_stop, mut cancel) = watch::channel(false);
    let context = RunContext::desktop("images");
    let mut event = |_| {};
    let run = run_loop(
        input,
        &context,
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
    tokio::pin!(run);
    let mut counts = [0, 0];
    let result=tokio::time::timeout(std::time::Duration::from_secs(8),async {
        loop {tokio::select! {
            result=&mut run=>break result,
            (socket,body)=read_request(&a)=> {
                counts[0]+=1;let content=body["messages"].to_string();
                assert!(!content.contains("synthetic_private_detail"));
                assert_eq!(content.contains("data:image/"),inline&&enabled&&!delivery);
                respond_sse(socket,json!({"content":"done"}),"stop").await;
            },
            (socket,body)=read_request(&b)=> {
                counts[1]+=1;assert!(body["messages"].to_string().contains("data:image/"));
                if acknowledgement=="snapshot" && counts[1]==1 {let mut changed=f.config.get();for model in &mut changed.models {model.url="http://127.0.0.1:1".into();}f.config.save(changed).unwrap();}
                if fail {respond(socket,"400 Bad Request","text/plain","synthetic_private_detail").await;}else{respond(socket,"200 OK","application/json",r#"{"choices":[{"message":{"content":"sample observation"},"finish_reason":"stop"}]}"#).await;}
            }
        }}
    }).await.unwrap();
    if should_reject {
        assert!(result.is_err(), "未确认的图片必须拒绝");
        assert_eq!(counts, [0, 0]);
    } else {
        result.unwrap();
        assert!(matches!(f.on_disk().messages.first(), Some(Message::User {
            meta: Some(origin), ..
        }) if origin.extra["attachments"][0]["path"] == path));
        assert_eq!(
            counts,
            [
                1,
                if enabled && !delivery && (!inline || !lazy) {
                    if fail || acknowledgement == "snapshot" {
                        2
                    } else {
                        1
                    }
                } else {
                    0
                }
            ]
        );
    }
}
#[tokio::test]
async fn unconfirmed_image_reaches_no_service() {
    images(true, false, false, true, true, false, "none").await;
}
#[tokio::test]
async fn failure_body_is_not_sent_to_chat() {
    images(false, false, true, false, true, false, "none").await;
}
#[tokio::test]
async fn normal_modes_and_disabled_confirmation() {
    images(true, false, false, false, true, false, "none").await;
    images(true, true, false, false, true, false, "none").await;
    images(false, false, false, false, true, false, "none").await;
    images(true, false, false, true, false, false, "none").await;
    images(true, false, false, true, true, true, "none").await;
}
#[tokio::test]
async fn both_recipients_are_required_and_full_confirmation_preserves_modes() {
    images(true, false, false, true, true, false, "one").await;
    images(true, false, false, true, true, false, "all").await;
    images(true, false, false, true, true, false, "snapshot").await;
    images(true, true, false, true, true, false, "all").await;
    images(false, false, false, true, true, false, "all").await;
}
#[tokio::test]
async fn same_name_changed_address_or_model_rejects_before_any_request() {
    images(true, false, false, true, true, false, "stale_url").await;
    images(true, false, false, true, true, false, "stale_model").await;
}
#[tokio::test]
async fn queued_image_rechecks_configuration_and_honors_cancellation() {
    for stop in [false, true] {
        let a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let f = Fixture::with_config(&a, |cfg| {
            cfg.vision.enabled = true;
            cfg.models[0].supports_vision = true;
            cfg.vision.model.clear();
            cfg.vision.confirm_before_send = true;
        });
        let cfg = f.config.get();
        let engine = crate::engine::Engine::new(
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
        );
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let file = f
            .vision
            .file_store()
            .save(crate::file::SaveRequest {
                bytes: png.get_ref(),
                original_name: "sample.png",
                declared_mime: Some("image/png"),
                source: crate::file::FileSource::Upload,
                session_id: None,
                message_id: None,
            })
            .unwrap();
        let mut input = UserInput::plain("second");
        let text = f
            .vision
            .file_store()
            .save(crate::file::SaveRequest {
                bytes: b"fixture",
                original_name: "report.txt",
                declared_mime: Some("text/plain"),
                source: crate::file::FileSource::Upload,
                session_id: None,
                message_id: None,
            })
            .unwrap();
        input.delivery_files = vec![file.path.clone(), text.path.clone()];
        input.attachments.push(crate::vision::ChatAttachment {
            path: file.path.clone(),
        });
        input.image_acknowledgements = f
            .vision
            .capability()
            .recipients
            .into_iter()
            .map(|recipient| recipient.id)
            .collect();
        let first = engine.run_with_input(
            UserInput::plain("first"),
            RunContext::desktop("first"),
            |_| {},
        );
        let driver = async {
            let (socket, _) = read_request(&a).await;
            let second = engine.run_with_input(input, RunContext::desktop("second"), |_| {});
            tokio::pin!(second);
            assert!(futures_util::poll!(&mut second).is_pending());
            assert_eq!(engine.pending_count(), 2);
            if stop {
                engine.stop_chat("second");
            } else {
                let mut changed = f.config.get();
                changed.models[0].modelname.push_str("-changed");
                f.config.save(changed).unwrap();
            }
            respond_sse(socket, json!({"content":"done"}), "stop").await;
            let result = second.await;
            if stop {
                result.unwrap();
                let saved = f.on_disk();
                let origin = saved
                    .messages
                    .iter()
                    .find_map(|message| match message {
                        Message::User {
                            meta: Some(origin), ..
                        } if origin.run_id.as_deref() == Some("second") => Some(origin),
                        _ => None,
                    })
                    .unwrap();
                assert_eq!(
                    origin.extra["attachments"],
                    json!([
                        {"path":file.path}, {"path":text.path}
                    ])
                );
            } else {
                assert!(result.unwrap_err().to_string().contains("图片接收方"));
            }
        };
        let (result, _) = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            tokio::join!(first, driver)
        })
        .await
        .unwrap();
        result.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(35), a.accept())
                .await
                .is_err()
        );
    }
}
#[tokio::test]
async fn provider_error_chain_excludes_response_body() {
    let a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Fixture::new(&a);
    let (_stop, mut cancel) = watch::channel(false);
    let tools = ToolSet::new();
    let mut public = Vec::new();
    let run = f.run(&tools, &mut cancel, |event| {
        if let EngineEvent::Error { message, .. } = event {
            public.push(message)
        }
    });
    let server = async {
        let (s, _) = read_request(&a).await;
        respond(
            s,
            "400 Bad Request",
            "text/plain",
            "synthetic_private_detail",
        )
        .await;
    };
    let (result, _) = tokio::time::timeout(std::time::Duration::from_secs(8), async {
        tokio::join!(run, server)
    })
    .await
    .unwrap();
    let error = result.unwrap_err();
    assert_eq!(public.len(), 1);
    assert!(!public[0].contains("synthetic_private_detail"));
    assert!(!format!("{error:#}").contains("synthetic_private_detail"));
    assert!(!json!(f.on_disk())
        .to_string()
        .contains("synthetic_private_detail"));
}
