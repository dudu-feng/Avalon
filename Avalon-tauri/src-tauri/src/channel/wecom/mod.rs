//! 企业微信长连接。按机器人与发言人识别主人，按会话路由回复。
mod document;
mod handler;
mod media;
mod proto;
mod push;
pub(crate) use push::Target;
mod stream;
mod upload;
mod ws;
pub(crate) use ws::Rates;

use anyhow::{bail, Result};
use rand::Rng;
use serde::Serialize;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use tokio::sync::watch;

use crate::{
    channel::{common::lifecycle::ChannelInstance, contact::ContactStore, StatusCell},
    config::WecomConfig,
    engine::Engine,
};

#[derive(Serialize)]
pub struct WecomBinding {
    pub bound: bool,
    pub owner_id: Option<String>,
    pub code: Option<String>,
    pub expires_in: u64,
}

struct Pairing {
    code: String,
    until: Instant,
    attempts: u8,
}

/// 读回调、实际发送与引擎排队使用同一路由校验。主人身份单独按联系人绑定复核。
pub(crate) fn allowed(config: &WecomConfig, kind: &str, chat: &str, user: &str) -> bool {
    if !config.is_ready() || !proto::valid_id(user) || !proto::valid_id(chat) {
        return false;
    }
    match kind {
        "single" => chat == user,
        "group" => true,
        _ => false,
    }
}

/// 与渠道管理器共享当前实例。工具层只能通过已认证连接投递。
#[derive(Default)]
pub(crate) struct WecomHandle {
    pub(super) runtime: Mutex<Option<Arc<Runtime>>>,
}

pub(crate) struct Runtime {
    client: Mutex<std::sync::Weak<ws::Client>>,
    pub config: WecomConfig,
    pub instance: ChannelInstance,
    pub contacts: Arc<ContactStore>,
    pub online: AtomicBool,
    pub show_thinking: AtomicBool,
    pairing: Mutex<Option<Pairing>>,
    runs: Mutex<watch::Sender<bool>>,
    pub rates: Arc<ws::Rates>,
    pub tail: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    pub slots: crate::channel::common::slot::SlotRegistry,
}

impl Runtime {
    pub fn new(
        config: WecomConfig,
        instance: ChannelInstance,
        contacts: Arc<ContactStore>,
        rates: Arc<ws::Rates>,
    ) -> Arc<Self> {
        let (runs, _) = watch::channel(false);
        Arc::new(Self {
            show_thinking: AtomicBool::new(config.show_thinking),
            config,
            instance,
            contacts,
            online: AtomicBool::new(false),
            client: Mutex::default(),
            pairing: Mutex::new(None),
            runs: Mutex::new(runs),
            rates,
            slots: Default::default(),
            tail: Mutex::new(None),
        })
    }
    pub fn binding(&self) -> WecomBinding {
        let owner = self
            .contacts
            .owner("wecom")
            .filter(|o| o.bot_id.as_deref() == Some(self.config.bot_id.as_str()));
        let mut slot = self.pairing.lock().unwrap_or_else(|e| e.into_inner());
        if slot.as_ref().is_some_and(|p| p.until <= Instant::now()) || !self.instance.is_current() {
            *slot = None;
        }
        WecomBinding {
            bound: owner.is_some(),
            owner_id: owner.map(|o| o.id),
            code: slot.as_ref().map(|p| p.code.clone()),
            expires_in: slot
                .as_ref()
                .map(|p| p.until.saturating_duration_since(Instant::now()).as_secs())
                .unwrap_or(0),
        }
    }
    pub fn pair(&self) -> Result<WecomBinding> {
        self.instance.ensure_current()?;
        if !self.online.load(Ordering::Acquire) {
            bail!("请先连接企业微信机器人");
        }
        if self.binding().bound {
            bail!("请先解除当前主人绑定");
        }
        *self.pairing.lock().unwrap_or_else(|e| e.into_inner()) = Some(Pairing {
            code: format!("{:08}", rand::rng().random_range(0..100_000_000u32)),
            until: Instant::now() + Duration::from_secs(300),
            attempts: 0,
        });
        Ok(self.binding())
    }
    pub fn cancel_runs(&self) {
        {
            let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
            runs.send_replace(true);
            *runs = watch::channel(false).0;
        }
        // bind 持有 pairing 后取得 runs；清理配对前必须先释放 runs。
        *self.pairing.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    pub fn unbind(&self) -> Result<()> {
        // 与 bind 保持 pairing -> runs 的锁顺序，同时作废未使用的配对码。
        let mut pairing = self.pairing.lock().unwrap_or_else(|e| e.into_inner());
        let result = {
            let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
            runs.send_replace(true);
            let result = self.contacts.unbind_wecom_owner();
            *runs = watch::channel(false).0;
            result
        };
        *pairing = None;
        result?;
        Ok(())
    }
    pub fn update_owner(
        &self,
        user: &str,
        name: &str,
    ) -> Result<crate::channel::contact::OwnerContact> {
        let mut pairing = self.pairing.lock().unwrap_or_else(|e| e.into_inner());
        let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        let previous = self.contacts.owner("wecom");
        let owner = self
            .contacts
            .update_wecom_owner(&self.config.bot_id, user, name)?;
        if previous.as_ref().is_none_or(|old| old.id != owner.id) {
            runs.send_replace(true);
            *runs = watch::channel(false).0;
            *pairing = None;
        }
        Ok(owner)
    }
    pub(super) fn reload_contacts(&self) -> Result<()> {
        let mut pairing = self.pairing.lock().unwrap_or_else(|e| e.into_inner());
        let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        let owner_id = || self.contacts.owner("wecom").map(|o| (o.bot_id, o.id));
        let before = owner_id();
        let result = self.contacts.reload();
        if result.is_err() || before != owner_id() {
            runs.send_replace(true);
            *runs = watch::channel(false).0;
            *pairing = None;
        }
        result
    }

    fn check_ticket(&self, route: &proto::Route, ticket: &watch::Receiver<bool>) -> Result<()> {
        // 更换主人时，旧主人可能仍在成员名单里，身份与代次必须一起复核。
        let _runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        if *ticket.borrow() {
            bail!("企业微信授权已撤销");
        }
        self.authorize(route)
    }

    fn capture_authorization(&self, route: &proto::Route) -> Result<watch::Receiver<bool>> {
        let runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        self.authorize(route)?;
        Ok(runs.subscribe())
    }
    pub fn shutdown(&self) {
        self.instance.cancel();
        self.online.store(false, Ordering::Release);
        self.cancel_runs();
    }
    pub fn cancel_receiver(&self) -> watch::Receiver<bool> {
        self.runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .subscribe()
    }
    fn authorize(&self, route: &proto::Route) -> Result<()> {
        self.instance.ensure_current()?;
        if !allowed(&self.config, route.kind(), route.chat_id(), &route.user_id) {
            bail!("企业微信授权已失效");
        }
        Ok(())
    }
    fn bind(&self, user: &str, code: &str) -> Result<bool> {
        self.instance.ensure_current()?;
        let mut slot = self.pairing.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pair) = slot.as_mut() else {
            return Ok(false);
        };
        if pair.until <= Instant::now() || pair.attempts >= 5 {
            *slot = None;
            return Ok(false);
        }
        pair.attempts += 1;
        if pair.code != code {
            if pair.attempts >= 5 {
                *slot = None;
            }
            return Ok(false);
        }
        let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        self.instance.ensure_current()?;
        self.contacts.bind_wecom_owner(&self.config.bot_id, user)?;
        // 通用通讯录删除后重新绑定同一用户，也不能复用删除前的票据。
        runs.send_replace(true);
        *runs = watch::channel(false).0;
        *slot = None;
        Ok(true)
    }
}

pub(crate) async fn run(runtime: Arc<Runtime>, engine: Arc<Engine>, status: Arc<StatusCell>) {
    let _guard = runtime.instance.guard();
    ws::run(runtime.clone(), engine, status).await;
    runtime.online.store(false, Ordering::Release);
    runtime.cancel_runs();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routes_follow_connection_and_owner_changes_still_revoke_tickets() {
        let root =
            std::env::temp_dir().join(format!("avalon-wecom-access-{:x}", rand::random::<u128>()));
        let path = root.join("contacts.json");
        let contacts = Arc::new(ContactStore::new(path.clone()));
        let mut cfg = WecomConfig {
            enabled: true,
            bot_id: "bot".into(),
            secret: "fixture".into(),
            ..Default::default()
        };
        contacts.bind_wecom_owner("bot", "owner").unwrap();
        assert!(allowed(&cfg, "single", "owner", "owner"));
        assert!(allowed(&cfg, "single", "member", "member"));
        assert!(allowed(&cfg, "group", "room", "owner"));
        assert!(allowed(&cfg, "group", "room", "member"));
        assert!(!allowed(&cfg, "single", "room", "member"));
        assert!(!allowed(&cfg, "group", "room", "bad user"));
        assert!(!allowed(&cfg, "file", "room", "owner"));
        cfg.enabled = false;
        assert!(!allowed(&cfg, "single", "owner", "owner"));
        cfg.enabled = true;
        let runtime = Runtime::new(
            cfg,
            ChannelInstance::new(),
            contacts,
            Arc::new(ws::Rates::default()),
        );
        let route = "owner".into();
        let member = "member".into();
        let ticket = runtime.capture_authorization(&route).unwrap();
        let member_ticket = runtime.capture_authorization(&member).unwrap();
        let edited = ContactStore::new(path);
        edited.update_wecom_owner("bot", "owner", "更名").unwrap();
        runtime.reload_contacts().unwrap();
        runtime.check_ticket(&route, &ticket).unwrap();
        runtime.check_ticket(&member, &member_ticket).unwrap();
        edited.update_wecom_owner("bot", "new", "新主人").unwrap();
        runtime.reload_contacts().unwrap();
        assert!(runtime.check_ticket(&route, &ticket).is_err());
        assert!(runtime.check_ticket(&member, &member_ticket).is_err());
        let fresh = runtime.capture_authorization(&member).unwrap();
        assert!(runtime.check_ticket(&member, &fresh).is_ok());
        runtime.unbind().unwrap();
        assert!(runtime.check_ticket(&member, &fresh).is_err());
        assert!(runtime.capture_authorization(&member).is_ok());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn contact_owner_changes_revoke_old_tickets_but_nickname_changes_do_not() {
        let root =
            std::env::temp_dir().join(format!("avalon-wecom-edit-{:x}", rand::random::<u128>()));
        let contacts = Arc::new(ContactStore::new(root.join("contacts.json")));
        contacts.bind_wecom_owner("bot", "old").unwrap();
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
            Arc::new(ws::Rates::default()),
        );
        let old_ticket = runtime.capture_authorization(&"old".into()).unwrap();
        let renamed = runtime.update_owner("old", "主人昵称").unwrap();
        assert_eq!(renamed.name, "主人昵称");
        assert!(!*old_ticket.borrow());
        assert!(runtime.update_owner("invalid user", "昵称").is_err());
        assert!(!*old_ticket.borrow());
        runtime.update_owner("qq:new:opaque", "新主人").unwrap();
        assert!(*old_ticket.borrow());
        assert!(runtime.check_ticket(&"old".into(), &old_ticket).is_err());
        let new_ticket = runtime
            .capture_authorization(&"qq:new:opaque".into())
            .unwrap();
        runtime.update_owner("old", "主人昵称").unwrap();
        assert!(*new_ticket.borrow());
        assert!(*old_ticket.borrow());
        let fresh_old = runtime.capture_authorization(&"old".into()).unwrap();
        assert!(!*fresh_old.borrow());
        runtime.show_thinking.store(true, Ordering::Release);
        assert!(runtime.show_thinking.load(Ordering::Acquire));
        assert!(runtime.instance.is_current());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn pairing_is_scoped_single_use_and_revocable() {
        let root =
            std::env::temp_dir().join(format!("avalon-wecom-pair-{:x}", rand::random::<u128>()));
        let contacts = Arc::new(ContactStore::new(root.join("contacts.json")));
        let r = Runtime::new(
            WecomConfig {
                enabled: true,
                bot_id: "bot".into(),
                secret: "test".into(),
                show_thinking: false,
                ..Default::default()
            },
            ChannelInstance::new(),
            contacts.clone(),
            Arc::new(ws::Rates::default()),
        );
        assert!(r.pair().is_err());
        r.online.store(true, Ordering::Release);
        let code = r.pair().unwrap().code.unwrap();
        assert!(!r.bind("u", "wrong").unwrap());
        assert!(r.bind("u", &code).unwrap());
        assert!(!r.bind("v", &code).unwrap());
        assert!(r.authorize(&"u".into()).is_ok());
        assert!(r.authorize(&"v".into()).is_ok());
        assert!(r.pair().is_err());
        let mut cancel = r.capture_authorization(&"u".into()).unwrap();
        let mut other = r.capture_authorization(&"v".into()).unwrap();
        r.unbind().unwrap();
        assert!(*cancel.borrow_and_update());
        assert!(*other.borrow_and_update());
        assert!(r.check_ticket(&"u".into(), &cancel).is_err());
        assert!(r.authorize(&"u".into()).is_ok());
        let next_code = r.pair().unwrap().code.unwrap();
        for _ in 0..5 {
            assert!(!r.bind("u", "bad").unwrap());
        }
        assert!(r.binding().code.is_none());
        assert!(!r.bind("u", &next_code).unwrap());
        r.pair().unwrap();
        r.pairing.lock().unwrap().as_mut().unwrap().until = Instant::now() - Duration::from_secs(1);
        assert!(r.binding().code.is_none());
        let _ = std::fs::remove_dir_all(root);
    }
}

/// 引擎集成测试走正式回调入口，只替换网络对端。
#[cfg(test)]
pub(crate) async fn test_attachment_callback(
    engine: Arc<Engine>,
    config: WecomConfig,
    contacts: Arc<ContactStore>,
    frame: serde_json::Value,
    lose_receipt: Option<&str>,
) -> Vec<serde_json::Value> {
    use serde_json::{json, Value};
    let message = proto::Incoming::parse(&frame, &config.bot_id).unwrap();
    let runtime = Runtime::new(
        config,
        ChannelInstance::new(),
        contacts,
        Arc::new(ws::Rates::default()),
    );
    let (client, mut requests, _live) = ws::Client::test_channel();
    let authorization = Some(runtime.capture_authorization(&message.route).unwrap());
    handler::receive(
        runtime.clone(),
        engine,
        ws::IncomingMessage {
            message,
            client,
            authorization,
        },
    )
    .await;
    let mut finished = runtime.tail.lock().unwrap().take().unwrap();
    let mut frames = vec![];
    loop {
        tokio::select! {
            _ = &mut finished => break,
            Some(r) = requests.recv() => {
                let body = match r.frame["cmd"].as_str().unwrap() {
                    "aibot_upload_media_init" => Ok(json!({"upload_id":"upload"})),
                    "aibot_upload_media_finish" => Ok(json!({"media_id":"media"})),
                    "aibot_respond_msg" if lose_receipt.is_some_and(|kind| r.frame["body"]["msgtype"] == kind
                        && (kind != "stream" || r.frame["body"]["stream"]["finish"] == true)) => Err(ws::SendError::Unknown),
                    _ => Ok(Value::Null),
                };
                frames.push(r.frame);
                r.reply.send(body).unwrap();
            }
        }
    }
    frames
}
