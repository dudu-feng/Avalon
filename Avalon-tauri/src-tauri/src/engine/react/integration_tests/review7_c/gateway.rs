use super::*;
use crate::channel::{
    common::lifecycle::ChannelInstance, common::MAX_WAITING, pairing::ChannelPairing,
};

#[tokio::test]
async fn binding_and_pending_images_do_not_start_a_turn() {
    let site = Site::new().await;
    let f = Fixture::with_config(&site.listener, |cfg| {
        cfg.feishu.image_ack_text = "image-ack".into();
    });
    let e = engine(&f);
    let pairing = Arc::new(ChannelPairing::new());
    let code = pairing.issue().code.unwrap();
    let handler = fs::handler::MessageHandler::new(
        e.clone(),
        site.fa.clone(),
        f.config.get().feishu,
        String::new(),
        f.contacts.clone(),
    )
    .with_pairing(pairing);
    let work = async {
        for (id, kind, content) in [
            ("om_bind", "text", json!({"text": format!("/bind {code}")})),
            ("om_image1", "image", json!({"image_key":"img_one"})),
            ("om_image2", "image", json!({"image_key":"img_two"})),
        ] {
            let mut payload: Value = serde_json::from_slice(&fe(id, id, "oc_chat")).unwrap();
            let msg = &mut payload["event"]["message"];
            msg["message_type"] = json!(kind);
            msg["content"] = json!(content.to_string());
            handler.handle(serde_json::to_vec(&payload).unwrap()).await;
        }
    };
    let (_, log) = site
        .serve(work, |path, body, n| {
            if path.contains("/resources/") {
                Reply::Png
            } else {
                answer(path, body, n)
            }
        })
        .await;
    assert!(f.contacts.is_owner("feishu", "ou_A"));
    assert_eq!(model_count(&log), 0);
    assert_eq!(
        log.iter()
            .filter(|(p, _)| p.contains("/resources/"))
            .count(),
        2
    );
    assert_eq!(
        log.iter()
            .filter(|(_, b)| b.to_string().contains("image-ack"))
            .count(),
        1
    );
    assert!(f.on_disk().messages.is_empty());
    assert!(e.active_runs().is_empty());
    assert_eq!(e.pending_count(), 0);
}

#[tokio::test]
async fn busy_qq_reply_never_enters_engine_or_replays() {
    let site = Site::new().await;
    let f = Fixture::new(&site.listener);
    let e = engine(&f);
    let instance = ChannelInstance::new();
    let h = Handler::new(Kind::Qq, &f, &site, e.clone(), "app").with_instance(instance.clone());
    let permit = e.queue.acquire(0).await;
    // 第一条持有局部槽位等待初始化，后面恰好填满等待上限。
    let ids: Vec<_> = (0..=MAX_WAITING).map(|i| format!("msg{i}")).collect();
    let mut queued = Vec::new();
    for id in &ids {
        let mut message = Box::pin(h.handle(Kind::Qq, id, id, "U1"));
        assert!(futures_util::poll!(message.as_mut()).is_pending());
        queued.push(message);
    }
    let (_, log) = site
        .serve(h.handle(Kind::Qq, "overflow", "busy", "U1"), answer)
        .await;
    assert_eq!(log.len(), 1);
    assert!(log[0].1.to_string().contains("排队"));
    assert!(e.active_runs().is_empty());
    instance.cancel();
    drop(permit);
    let reopened = Handler::new(Kind::Qq, &f, &site, e.clone(), "app");
    let (_, log) = site
        .serve(
            async {
                futures_util::future::join_all(queued).await;
                reopened.handle(Kind::Qq, "retry", "busy", "U1").await;
            },
            answer,
        )
        .await;
    assert!(log.is_empty());
    assert!(f.on_disk().messages.is_empty());
    assert_eq!(e.pending_count(), 0);
}
