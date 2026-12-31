// 渠道对接层
//
// 让 Engine 的能力不再局限于桌面窗口：外部渠道收到消息后，用与 scheduler
// 相同的方式驱动同一个 Engine。ChannelManager 只负责「每个渠道启停一个后台
// 任务」这一层，与具体协议无关；协议细节在 feishu/ 与 qq/ 里。
//
// 飞书与 QQ 各自维护独立的运行句柄与状态：一个挂了不影响另一个，
// 托盘与设置页也分别展示。

pub mod common;
pub mod contact;
pub(crate) mod delivery;
pub mod feishu;
pub mod handle;
pub mod pairing;
pub mod qq;
pub mod wecom;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::channel::contact::ContactStore;
use crate::channel::pairing::{ChannelBinding, ChannelPairing};
use crate::config::{FeishuConfig, QqConfig, WecomConfig};
use crate::engine::Engine;
use crate::heart::{EventLevel, Heart, HeartEventKind};
use common::lifecycle::ChannelInstance;

pub use feishu::api::Target;
pub use handle::{FeishuHandle, QqHandle};

/// 渠道标识，用于命令参数与前端展示
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelKind {
    Feishu,
    Qq,
    Wecom,
}

impl ChannelKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Feishu => "feishu",
            Self::Qq => "qq",
            Self::Wecom => "wecom",
        }
    }
}

/// 渠道运行状态，直接序列化给前端
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ChannelStatus {
    /// 未启用或凭证不全
    Disabled,
    /// 已停止
    Stopped,
    /// 正在建立连接
    Connecting,
    /// 连接正常，可收发消息
    Running,
    /// 断线重连中
    Reconnecting,
    /// 因致命错误停止（凭证错误、连接数超限等），不会自动恢复
    Error { message: String },
}

impl ChannelStatus {
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            ChannelStatus::Connecting | ChannelStatus::Running | ChannelStatus::Reconnecting
        )
    }
}

/// 共享的渠道状态单元
///
/// 状态原本有两条更新路径（ChannelManager 与 ws / gateway 内部），现在都
/// 收敛到 `set()`：内容变化时才发布 Heart 事件，避免重连循环刷屏。
pub struct StatusCell {
    kind: ChannelKind,
    status: Arc<Mutex<ChannelStatus>>,
    instance: Option<ChannelInstance>,
    heart: Option<Arc<Heart>>,
}

impl StatusCell {
    pub fn new(kind: ChannelKind, heart: Option<Arc<Heart>>) -> Self {
        Self {
            kind,
            status: Arc::new(Mutex::new(ChannelStatus::Disabled)),
            instance: None,
            heart,
        }
    }

    fn for_instance(&self, instance: ChannelInstance) -> Arc<Self> {
        Arc::new(Self {
            kind: self.kind,
            status: self.status.clone(),
            instance: Some(instance),
            heart: self.heart.clone(),
        })
    }

    pub fn get(&self) -> ChannelStatus {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set(&self, next: ChannelStatus) {
        let changed = {
            let mut current = self.status.lock().unwrap_or_else(|e| e.into_inner());
            if self
                .instance
                .as_ref()
                .is_some_and(|instance| !instance.is_current())
            {
                return;
            }
            if *current == next {
                false
            } else {
                *current = next.clone();
                true
            }
        };
        if !changed {
            return;
        }

        if let Some(heart) = &self.heart {
            let level = if matches!(next, ChannelStatus::Error { .. }) {
                EventLevel::Warn
            } else {
                EventLevel::Info
            };
            // 复用序列化的 tag 形状，保证事件里的 state 与前端看到的一致
            let state = serde_json::to_value(&next)
                .ok()
                .and_then(|v| v.get("state").and_then(|s| s.as_str()).map(str::to_string))
                .unwrap_or_else(|| "unknown".to_string());
            heart.publish(
                level,
                None,
                HeartEventKind::ChannelState {
                    channel: self.kind.as_str().to_string(),
                    state,
                },
            );
        }
    }
}

/// 正在运行的渠道句柄
struct Running {
    stop: Arc<AtomicBool>,
    instance: ChannelInstance,
    task: tauri::async_runtime::JoinHandle<()>,
}

/// 单个渠道的可变状态
struct ChannelState {
    transition: Mutex<()>,
    running: Mutex<Option<Running>>,
    status: Arc<StatusCell>,
}

impl ChannelState {
    fn new(kind: ChannelKind, heart: Arc<Heart>) -> Self {
        Self {
            transition: Mutex::new(()),
            running: Mutex::new(None),
            status: Arc::new(StatusCell::new(kind, Some(heart))),
        }
    }

    fn set_status(&self, s: ChannelStatus) {
        self.status.set(s);
    }

    fn status(&self) -> ChannelStatus {
        self.status.get()
    }

    fn status_cell(&self) -> Arc<StatusCell> {
        self.status.clone()
    }
}

/// 渠道生命周期管理器。放进 Tauri State，由托盘菜单与前端命令驱动
pub struct ChannelManager {
    feishu: ChannelState,
    qq: ChannelState,
    wecom: ChannelState,
    wecom_handle: Arc<wecom::WecomHandle>,
    wecom_rates: Arc<wecom::Rates>,
    wecom_closing: Mutex<Option<Running>>,
    http: reqwest::Client,
    /// 工具层共享的飞书发送句柄。渠道跑起来时填入 api，停止时清空
    handle: Arc<FeishuHandle>,
    /// 工具层共享的 QQ 发送句柄，生命周期与飞书一致
    qq_handle: Arc<QqHandle>,
    /// 通讯录句柄，供 handler 自动登记与主人绑定
    contacts: Arc<ContactStore>,
    /// 飞书、QQ 当前连接实例的限时配对码；启动、停止和断开时作废旧码
    feishu_pairing: Arc<ChannelPairing>,
    qq_pairing: Arc<ChannelPairing>,
}

impl ChannelManager {
    pub fn new(
        handle: Arc<FeishuHandle>,
        qq_handle: Arc<QqHandle>,
        wecom_handle: Arc<wecom::WecomHandle>,
        contacts: Arc<ContactStore>,
        heart: Arc<Heart>,
    ) -> Self {
        // 长连接自己走 tokio-tungstenite，这个 client 只用于 REST 调用与凭证测试
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_default();

        Self {
            feishu: ChannelState::new(ChannelKind::Feishu, heart.clone()),
            qq: ChannelState::new(ChannelKind::Qq, heart.clone()),
            wecom: ChannelState::new(ChannelKind::Wecom, heart),
            wecom_handle,
            wecom_rates: Arc::new(Default::default()),
            wecom_closing: Mutex::new(None),
            http,
            handle,
            qq_handle,
            contacts,
            feishu_pairing: Arc::new(ChannelPairing::new()),
            qq_pairing: Arc::new(ChannelPairing::new()),
        }
    }

    fn state(&self, kind: ChannelKind) -> &ChannelState {
        match kind {
            ChannelKind::Feishu => &self.feishu,
            ChannelKind::Qq => &self.qq,
            ChannelKind::Wecom => &self.wecom,
        }
    }

    pub fn status(&self, kind: ChannelKind) -> ChannelStatus {
        self.state(kind).status()
    }

    pub fn is_running(&self, kind: ChannelKind) -> bool {
        self.state(kind).status().is_active()
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// 启动飞书渠道。已在运行时先停掉旧的（配置改动后重启即走这条路）
    pub fn start_feishu(&self, config: FeishuConfig, engine: Arc<Engine>) -> Result<(), String> {
        // 先停旧连接再判断配置：配置被禁用 / 清空凭证时，旧长连接也必须立即断开，
        // 否则状态显示“未启用”但 WebSocket 仍在收消息并回复，用户无法从界面停掉。
        let _transition = self
            .feishu
            .transition
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.stop_locked(ChannelKind::Feishu);
        if !config.is_ready() {
            self.feishu.set_status(ChannelStatus::Disabled);
            return Err("飞书渠道未启用或 app_id / app_secret 未填写".to_string());
        }

        let stop = Arc::new(AtomicBool::new(false));
        let instance = ChannelInstance::new();
        let task_instance = instance.clone();
        let status = self.feishu.status_cell().for_instance(instance.clone());
        self.feishu.set_status(ChannelStatus::Connecting);

        let http = self.http.clone();
        let task_stop = stop.clone();
        let handle = self.handle.clone();
        let contacts = self.contacts.clone();
        let pairing = self.feishu_pairing.clone();
        pairing.reset();
        let task = tauri::async_runtime::spawn(async move {
            feishu::run(
                http,
                config,
                engine,
                task_stop,
                status,
                handle,
                contacts,
                pairing,
                task_instance,
            )
            .await;
        });

        *self
            .feishu
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Running {
            stop,
            instance,
            task,
        });
        Ok(())
    }

    /// 启动 QQ 渠道。同样先停旧的再起新的
    pub fn start_qq(&self, config: QqConfig, engine: Arc<Engine>) -> Result<(), String> {
        // 同飞书：配置不再可用时，旧连接必须先断开
        let _transition = self.qq.transition.lock().unwrap_or_else(|e| e.into_inner());
        self.stop_locked(ChannelKind::Qq);
        if !config.is_ready() {
            self.qq.set_status(ChannelStatus::Disabled);
            if config.enabled && config.backend == crate::config::QqBackend::Onebot {
                return Err("QQ 渠道的 OneBot 后端尚未实现，请选择 official".to_string());
            }
            return Err("QQ 渠道未启用或 AppID / AppSecret 未填写".to_string());
        }

        let stop = Arc::new(AtomicBool::new(false));
        let instance = ChannelInstance::new();
        let task_instance = instance.clone();
        let status = self.qq.status_cell().for_instance(instance.clone());
        self.qq.set_status(ChannelStatus::Connecting);

        let task_stop = stop.clone();
        let contacts = self.contacts.clone();
        let qq_handle = self.qq_handle.clone();
        let pairing = self.qq_pairing.clone();
        pairing.reset();
        let task = tauri::async_runtime::spawn(async move {
            qq::run(
                config,
                engine,
                task_stop,
                status,
                contacts,
                qq_handle,
                pairing,
                task_instance,
            )
            .await;
        });

        *self.qq.running.lock().unwrap_or_else(|e| e.into_inner()) = Some(Running {
            stop,
            instance,
            task,
        });
        Ok(())
    }

    /// 同配置在线时幂等，凭据变更时先等旧 socket 关闭，再建立新连接。
    pub fn start_wecom(&self, config: WecomConfig, engine: Arc<Engine>) -> Result<(), String> {
        let _transition = self
            .wecom
            .transition
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut slot = self
            .wecom_handle
            .runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(runtime) = slot.as_ref() {
            runtime
                .show_thinking
                .store(config.show_thinking, Ordering::Release);
        }
        if slot
            .as_ref()
            .is_some_and(|r| r.config.same_connection(&config) && r.instance.is_current())
            && self.wecom.status().is_active()
        {
            return Ok(());
        }
        if let Some(old) = slot.take() {
            old.shutdown();
        }
        let old = self
            .wecom
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .or_else(|| {
                self.wecom_closing
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
            });
        if !config.is_ready() {
            *self.wecom_closing.lock().unwrap_or_else(|e| e.into_inner()) = old;
            self.wecom.set_status(ChannelStatus::Disabled);
            return Err("企业微信未启用或 Bot ID / Secret 未填写".into());
        }
        let instance = ChannelInstance::new();
        let runtime = wecom::Runtime::new(
            config,
            instance.clone(),
            self.contacts.clone(),
            self.wecom_rates.clone(),
        );
        let status = self.wecom.status_cell().for_instance(instance.clone());
        *slot = Some(runtime.clone());
        drop(slot);
        self.wecom.set_status(ChannelStatus::Connecting);
        let task = tauri::async_runtime::spawn(async move {
            if let Some(old) = old {
                if tokio::time::timeout(std::time::Duration::from_secs(15), old.task)
                    .await
                    .is_err()
                {
                    status.set(ChannelStatus::Error {
                        message: "旧企业微信连接尚未关闭，请停止后重试".into(),
                    });
                    runtime.shutdown();
                    return;
                }
            }
            if runtime.instance.is_current() {
                wecom::run(runtime, engine, status).await;
            }
        });
        *self.wecom.running.lock().unwrap_or_else(|e| e.into_inner()) = Some(Running {
            stop: Arc::new(AtomicBool::new(false)),
            instance,
            task,
        });
        Ok(())
    }

    pub fn wecom_binding(&self, bot: &str) -> wecom::WecomBinding {
        if let Some(runtime) = self
            .wecom_handle
            .runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|r| r.config.bot_id == bot)
        {
            return runtime.binding();
        }
        let owner_id = self.contacts.wecom_owner_user_id(bot);
        ChannelBinding {
            bound: owner_id.is_some(),
            owner_id,
            code: None,
            expires_in: 0,
        }
    }
    pub fn wecom_pair(&self, bot: &str) -> Result<wecom::WecomBinding, String> {
        let slot = self
            .wecom_handle
            .runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let runtime = slot
            .as_ref()
            .filter(|r| r.config.bot_id == bot)
            .ok_or("请先保存配置并连接企业微信")?;
        runtime.pair().map_err(|e| e.to_string())
    }
    pub fn wecom_show_thinking(&self, enabled: bool) {
        if let Some(runtime) = self
            .wecom_handle
            .runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            runtime.show_thinking.store(enabled, Ordering::Release);
        }
    }

    /// 渠道主人绑定状态（三个渠道统一入口）
    pub fn channel_binding(&self, kind: ChannelKind, bot: Option<&str>) -> ChannelBinding {
        match kind {
            ChannelKind::Wecom => self.wecom_binding(bot.unwrap_or_default()),
            ChannelKind::Feishu | ChannelKind::Qq => {
                let pairing = self.pairing_for(kind);
                let owner_id = self.contacts.owner_open_id(kind.as_str());
                pairing.view(owner_id.is_some(), owner_id)
            }
        }
    }

    /// 生成限时配对码：要求对应渠道当前连接在线且尚未绑定主人。
    pub fn channel_pair(
        &self,
        kind: ChannelKind,
        bot: Option<&str>,
    ) -> Result<ChannelBinding, String> {
        if kind == ChannelKind::Wecom {
            return self.wecom_pair(bot.unwrap_or_default());
        }
        if !matches!(self.status(kind), ChannelStatus::Running) {
            return Err("请先连接对应渠道机器人".into());
        }
        if self.contacts.owner_open_id(kind.as_str()).is_some() {
            return Err("请先解除当前主人绑定".into());
        }
        Ok(self.pairing_for(kind).issue())
    }

    /// 解绑：删除该渠道（企业微信为当前机器人范围）的主人用户和主人私聊。
    pub fn channel_unbind(&self, kind: ChannelKind, bot: Option<&str>) -> Result<(), String> {
        if kind == ChannelKind::Wecom {
            return self.wecom_unbind(bot);
        }
        let pairing = self.pairing_for(kind);
        pairing.reset();
        self.contacts
            .unbind_owner(kind.as_str(), None)
            .map_err(|_| "主人解绑失败，请检查通讯录状态".into())
    }

    fn pairing_for(&self, kind: ChannelKind) -> &Arc<ChannelPairing> {
        match kind {
            ChannelKind::Feishu => &self.feishu_pairing,
            ChannelKind::Qq => &self.qq_pairing,
            ChannelKind::Wecom => unreachable!("企业微信配对随运行时实例保存"),
        }
    }

    pub fn reload_contacts(&self) -> anyhow::Result<()> {
        let result = {
            let slot = self
                .wecom_handle
                .runtime
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match slot.as_ref() {
                Some(runtime) => runtime.reload_contacts(),
                None => self.contacts.reload(),
            }
        };
        // 重读后可能更换或清空主人，旧配对码一律作废。
        self.feishu_pairing.reset();
        self.qq_pairing.reset();
        result
    }

    pub fn wecom_unbind(&self, bot: Option<&str>) -> Result<(), String> {
        // 先撤销现有运行，重新绑定相同用户也不能复用旧票据。
        if let Some(runtime) = self
            .wecom_handle
            .runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|r| bot.is_none_or(|b| r.config.bot_id == b))
        {
            return runtime
                .unbind()
                .map_err(|_| "企业微信主人解绑失败，请检查通讯录状态".into());
        }
        self.contacts
            .unbind_owner("wecom", bot)
            .map_err(|_| "企业微信主人解绑失败，请检查通讯录状态".into())
    }

    /// 停止指定渠道。先置标志让循环自己收尾，再 abort 兜住卡在 await 上的情况
    pub fn stop(&self, kind: ChannelKind) {
        let _transition = self
            .state(kind)
            .transition
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.stop_locked(kind);
    }

    fn stop_locked(&self, kind: ChannelKind) {
        let state = self.state(kind);
        let Some(running) = state
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        else {
            return;
        };
        running.instance.cancel();
        running.stop.store(true, Ordering::Relaxed);
        if kind != ChannelKind::Wecom {
            running.task.abort();
        } else if let Some(runtime) = self
            .wecom_handle
            .runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            runtime.shutdown();
        }
        if kind == ChannelKind::Wecom {
            *self.wecom_closing.lock().unwrap_or_else(|e| e.into_inner()) = Some(running);
        }

        // abort 后 guard 何时跑取决于运行时调度，这里显式清空，
        // 避免停止后紧接着的工具调用仍以为渠道在线
        match kind {
            ChannelKind::Feishu => {
                self.feishu_pairing.reset();
                self.handle.clear();
            }
            ChannelKind::Qq => {
                self.qq_pairing.reset();
                self.qq_handle.clear();
            }
            ChannelKind::Wecom => {}
        }
        state.set_status(ChannelStatus::Stopped);
    }

    /// 退出应用时停止全部渠道
    pub fn stop_all(&self) {
        self.stop(ChannelKind::Feishu);
        self.stop(ChannelKind::Qq);
        self.stop(ChannelKind::Wecom);
    }
}

#[cfg(test)]
mod review7_c {
    use super::*;

    #[test]
    fn old_status_views_cannot_overwrite_new_instance() {
        for kind in [ChannelKind::Feishu, ChannelKind::Qq, ChannelKind::Wecom] {
            let status = StatusCell::new(kind, None);
            let old = ChannelInstance::new();
            let old_view = status.for_instance(old.clone());
            old_view.set(ChannelStatus::Running);
            old.cancel();
            let next = ChannelInstance::new();
            let current = status.for_instance(next);
            current.set(ChannelStatus::Connecting);
            old_view.set(ChannelStatus::Error {
                message: "old error".into(),
            });
            assert_eq!(status.get(), ChannelStatus::Connecting);
            current.set(ChannelStatus::Running);
            old_view.set(ChannelStatus::Stopped);
            assert_eq!(status.get(), ChannelStatus::Running);
        }
    }
}
