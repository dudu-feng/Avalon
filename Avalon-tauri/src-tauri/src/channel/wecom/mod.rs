//! 企业微信 P0：一个长连接机器人，只接受配对主人的私聊文字。
mod handler;
mod proto;
mod stream;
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

pub(crate) struct Runtime {
    pub config: WecomConfig,
    pub instance: ChannelInstance,
    pub contacts: Arc<ContactStore>,
    pub online: AtomicBool,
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
            config,
            instance,
            contacts,
            online: AtomicBool::new(false),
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
    pub fn capture_authorization(&self, user: &str) -> Result<watch::Receiver<bool>> {
        let runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        self.authorize(user)?;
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
    pub fn authorize(&self, user: &str) -> Result<()> {
        self.instance.ensure_current()?;
        if !self.contacts.is_wecom_owner(&self.config.bot_id, user) {
            bail!("企业微信主人授权已失效");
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
    fn pairing_is_scoped_single_use_and_revocable() {
        let root =
            std::env::temp_dir().join(format!("avalon-wecom-pair-{:x}", rand::random::<u128>()));
        let contacts = Arc::new(ContactStore::new(root.join("contacts.json")));
        let r = Runtime::new(
            WecomConfig {
                enabled: true,
                bot_id: "bot".into(),
                secret: "test".into(),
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
        assert!(r.authorize("u").is_ok());
        assert!(r.authorize("v").is_err());
        assert!(r.pair().is_err());
        assert!(r.capture_authorization("v").is_err());
        let mut cancel = r.capture_authorization("u").unwrap();
        r.unbind().unwrap();
        assert!(*cancel.borrow_and_update());
        assert!(r.authorize("u").is_err());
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
