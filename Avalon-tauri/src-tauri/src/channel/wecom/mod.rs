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
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tokio::sync::watch;

use crate::{
    channel::{
        common::lifecycle::ChannelInstance,
        contact::ContactStore,
        pairing::{ChannelPairing, PairingError},
        StatusCell,
    },
    config::WecomConfig,
    engine::Engine,
};

pub use crate::channel::pairing::ChannelBinding as WecomBinding;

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
    pairing: ChannelPairing,
    owner_seen: Mutex<Option<String>>,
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
        let owner_seen = contacts.wecom_owner_user_id(&config.bot_id);
        Arc::new(Self {
            show_thinking: AtomicBool::new(config.show_thinking),
            config,
            instance,
            contacts,
            online: AtomicBool::new(false),
            client: Mutex::default(),
            pairing: ChannelPairing::new(),
            owner_seen: Mutex::new(owner_seen),
            runs: Mutex::new(runs),
            rates,
            slots: Default::default(),
            tail: Mutex::new(None),
        })
    }
    pub fn binding(&self) -> WecomBinding {
        if !self.instance.is_current() {
            self.pairing.reset();
        }
        let owner_id = self.contacts.wecom_owner_user_id(&self.config.bot_id);
        let bound = owner_id.is_some();
        self.pairing.view(bound, owner_id)
    }
    pub fn pair(&self) -> Result<WecomBinding> {
        self.instance.ensure_current()?;
        if !self.online.load(Ordering::Acquire) {
            bail!("请先连接企业微信机器人");
        }
        if self
            .contacts
            .wecom_owner_user_id(&self.config.bot_id)
            .is_some()
        {
            bail!("请先解除当前主人绑定");
        }
        Ok(self.pairing.issue())
    }
    pub fn cancel_runs(&self) {
        {
            let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
            runs.send_replace(true);
            *runs = watch::channel(false).0;
        }
        self.pairing.reset();
    }
    pub fn unbind(&self) -> Result<()> {
        // 先与绑定串行（bind 持配对锁后再取 runs），再撤销旧票据并删除主人记录。
        self.pairing.reset();
        let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        runs.send_replace(true);
        let result = self
            .contacts
            .unbind_owner("wecom", Some(&self.config.bot_id));
        *self.owner_seen.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *runs = watch::channel(false).0;
        result
    }
    pub(super) fn reload_contacts(&self) -> Result<()> {
        let before = self
            .owner_seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let result = self.contacts.reload();
        let after = self.contacts.wecom_owner_user_id(&self.config.bot_id);
        *self.owner_seen.lock().unwrap_or_else(|e| e.into_inner()) = after.clone();
        if result.is_err() || before != after {
            {
                let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
                runs.send_replace(true);
                *runs = watch::channel(false).0;
            }
            self.pairing.reset();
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
    fn bind(&self, user: &str, code: &str) -> Result<(), PairingError> {
        self.instance
            .ensure_current()
            .map_err(|_| PairingError::Inactive)?;
        self.pairing.bind(code, || {
            self.instance.ensure_current()?;
            self.contacts
                .bind_owner("wecom", Some(&self.config.bot_id), user, user, None, None)?;
            *self.owner_seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(user.to_string());
            let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
            // 通用通讯录删除后重新绑定同一用户，也不能复用删除前的票据。
            runs.send_replace(true);
            *runs = watch::channel(false).0;
            Ok(())
        })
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
    use crate::channel::contact::ContactKind;
    fn repair_runtime(contacts: &Arc<ContactStore>, bot: &str) -> Arc<Runtime> {
        let runtime = Runtime::new(
            WecomConfig {
                enabled: true,
                bot_id: bot.into(),
                secret: "test".into(),
                show_thinking: false,
                ..Default::default()
            },
            ChannelInstance::new(),
            contacts.clone(),
            Arc::new(ws::Rates::default()),
        );
        runtime.online.store(true, Ordering::Release);
        runtime
    }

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
        contacts
            .bind_owner("wecom", Some("bot"), "owner", "owner", None, None)
            .unwrap();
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
        edited
            .update_contact(
                "wecom",
                Some("bot"),
                ContactKind::User,
                "owner",
                Some("更名"),
                None,
            )
            .unwrap();
        runtime.reload_contacts().unwrap();
        runtime.check_ticket(&route, &ticket).unwrap();
        runtime.check_ticket(&member, &member_ticket).unwrap();
        edited.unbind_owner("wecom", Some("bot")).unwrap();
        edited
            .bind_owner("wecom", Some("bot"), "new", "new", Some("新主人"), None)
            .unwrap();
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
        contacts
            .bind_owner("wecom", Some("bot"), "old", "old", None, None)
            .unwrap();
        let runtime = repair_runtime(&contacts, "bot");
        let old_ticket = runtime.capture_authorization(&"old".into()).unwrap();
        // 改名不撤销主人授权票据
        contacts
            .update_contact(
                "wecom",
                Some("bot"),
                ContactKind::User,
                "old",
                Some("主人昵称"),
                None,
            )
            .unwrap();
        runtime.reload_contacts().unwrap();
        assert!(!*old_ticket.borrow());
        assert!(runtime.check_ticket(&"old".into(), &old_ticket).is_ok());
        // 更换绑定撤销旧票据
        contacts.unbind_owner("wecom", Some("bot")).unwrap();
        contacts
            .bind_owner("wecom", Some("bot"), "new", "new", Some("新主人"), None)
            .unwrap();
        runtime.reload_contacts().unwrap();
        assert!(runtime.check_ticket(&"old".into(), &old_ticket).is_err());
        let new_ticket = runtime.capture_authorization(&"new".into()).unwrap();
        assert!(runtime.check_ticket(&"new".into(), &new_ticket).is_ok());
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
        assert_eq!(r.bind("u", "wrong"), Err(PairingError::Invalid));
        assert!(r.bind("u", &code).is_ok());
        assert_eq!(r.bind("v", &code), Err(PairingError::Inactive));
        assert!(r.authorize(&"u".into()).is_ok());
        assert!(r.authorize(&"v".into()).is_ok());
        assert!(r.pair().is_err());
        // 绑定后主人私聊与主人用户都建立，ID 均为平台原始 ID
        let (owner_user, owner_private) = r.contacts.owner_contacts("wecom", Some("bot"));
        assert_eq!(owner_user.unwrap().id, "u");
        assert_eq!(owner_private.unwrap().id, "u");
        let mut cancel = r.capture_authorization(&"u".into()).unwrap();
        let mut other = r.capture_authorization(&"v".into()).unwrap();
        r.unbind().unwrap();
        assert!(*cancel.borrow_and_update());
        assert!(*other.borrow_and_update());
        assert!(r.check_ticket(&"u".into(), &cancel).is_err());
        assert!(r.authorize(&"u".into()).is_ok());
        assert!(r.contacts.owner_contacts("wecom", Some("bot")).0.is_none());
        let next_code = r.pair().unwrap().code.unwrap();
        for _ in 0..5 {
            assert_eq!(r.bind("u", "bad"), Err(PairingError::Invalid));
        }
        assert!(r.binding().code.is_none());
        assert_eq!(r.bind("u", &next_code), Err(PairingError::Inactive));
        r.pair().unwrap();
        r.instance.cancel();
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
