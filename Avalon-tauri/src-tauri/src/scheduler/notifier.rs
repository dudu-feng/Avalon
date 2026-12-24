// 结果通知复用渠道句柄；授权在实际请求和降级前复核。
use super::TaskNotifyChannel;
use crate::channel::contact::ContactStore;
use crate::channel::feishu::api::Target as FeishuTarget;
use crate::channel::qq::official::proto::{ChatType, Target as QqTarget};
use crate::channel::{FeishuHandle, QqHandle};
use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use std::sync::Arc;
use tauri::{AppHandle, Emitter};

pub type NotificationAuthorization = Arc<dyn Fn() -> Result<()> + Send + Sync>;
#[async_trait]
pub trait TaskNotifier: Send + Sync {
    fn resolve_target(&self, _: TaskNotifyChannel, target: Option<&str>) -> Result<Option<String>> {
        Ok(target.map(str::to_owned))
    }
    async fn notify(
        &self,
        channel: TaskNotifyChannel,
        target: Option<&str>,
        title: &str,
        body: &str,
    ) -> Result<()>;
    async fn notify_authorized(
        &self,
        channel: TaskNotifyChannel,
        target: Option<&str>,
        title: &str,
        body: &str,
        authorization: NotificationAuthorization,
    ) -> Result<()> {
        authorization()?;
        self.notify(channel, target, title, body).await
    }
}

pub struct DefaultTaskNotifier {
    app: AppHandle,
    channels: ChannelTaskNotifier,
}
impl DefaultTaskNotifier {
    pub fn new(
        app: AppHandle,
        feishu: Arc<FeishuHandle>,
        qq: Arc<QqHandle>,
        contacts: Arc<ContactStore>,
    ) -> Self {
        Self {
            app,
            channels: ChannelTaskNotifier::new(feishu, qq, contacts),
        }
    }
}

// 与桌面事件分开，模拟网络测试直接覆盖正式目标解析和发送实现。
pub(crate) struct ChannelTaskNotifier {
    feishu: Arc<FeishuHandle>,
    qq: Arc<QqHandle>,
    contacts: Arc<ContactStore>,
}
impl ChannelTaskNotifier {
    pub(crate) fn new(
        feishu: Arc<FeishuHandle>,
        qq: Arc<QqHandle>,
        contacts: Arc<ContactStore>,
    ) -> Self {
        Self {
            feishu,
            qq,
            contacts,
        }
    }
    async fn send(
        &self,
        channel: TaskNotifyChannel,
        target: Option<&str>,
        body: &str,
        authorization: NotificationAuthorization,
    ) -> Result<()> {
        authorization()?;
        let explicit = target.map(str::trim).filter(|s| !s.is_empty());
        let channel_name = match channel {
            TaskNotifyChannel::Feishu => "feishu",
            TaskNotifyChannel::Qq => "qq",
            _ => bail!("此通知需要渠道目标"),
        };
        let raw = self
            .resolve_target(channel, target)?
            .ok_or_else(|| anyhow!("通知目标不存在"))?;
        let auth = if explicit.is_none() {
            let contacts = self.contacts.clone();
            let owner = raw.clone();
            Arc::new(move || {
                authorization()?;
                if contacts.owner_open_id(channel_name).as_deref() != Some(owner.as_str()) {
                    bail!("通知主人已变化，取消尚未发出的请求");
                }
                Ok(())
            }) as NotificationAuthorization
        } else {
            authorization
        };
        match channel {
            TaskNotifyChannel::Feishu => {
                let target = if raw.starts_with("oc_") {
                    FeishuTarget::Chat(raw)
                } else {
                    FeishuTarget::User(strip_prefix(&raw, "feishu:"))
                };
                self.feishu
                    .send_authorized(&target, body, auth)
                    .await
                    .map(|_| ())
            }
            TaskNotifyChannel::Qq => {
                let (chat_type, id) = match raw.strip_prefix("group:") {
                    Some(id) => (ChatType::Group, id.to_owned()),
                    None => (ChatType::C2c, strip_prefix(&raw, "qq:")),
                };
                if id.is_empty() {
                    bail!("QQ 通知目标为空");
                }
                self.qq
                    .send_to_authorized(&QqTarget::new(chat_type, id), body, None, auth)
                    .await
                    .map(|_| ())
            }
            _ => unreachable!(),
        }
    }
}
#[async_trait]
impl TaskNotifier for ChannelTaskNotifier {
    fn resolve_target(
        &self,
        channel: TaskNotifyChannel,
        target: Option<&str>,
    ) -> Result<Option<String>> {
        if let Some(target) = target.map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(Some(target.to_owned()));
        }
        let channel = match channel {
            TaskNotifyChannel::Feishu => "feishu",
            TaskNotifyChannel::Qq => "qq",
            _ => return Ok(None),
        };
        self.contacts
            .owner_open_id(channel)
            .map(Some)
            .ok_or_else(|| anyhow!("通讯录没有有效主人，通知未发起"))
    }
    async fn notify(
        &self,
        channel: TaskNotifyChannel,
        target: Option<&str>,
        _: &str,
        body: &str,
    ) -> Result<()> {
        self.send(channel, target, body, Arc::new(|| Ok(()))).await
    }
    async fn notify_authorized(
        &self,
        channel: TaskNotifyChannel,
        target: Option<&str>,
        _: &str,
        body: &str,
        authorization: NotificationAuthorization,
    ) -> Result<()> {
        self.send(channel, target, body, authorization).await
    }
}
#[async_trait]
impl TaskNotifier for DefaultTaskNotifier {
    fn resolve_target(
        &self,
        channel: TaskNotifyChannel,
        target: Option<&str>,
    ) -> Result<Option<String>> {
        self.channels.resolve_target(channel, target)
    }
    async fn notify(
        &self,
        channel: TaskNotifyChannel,
        target: Option<&str>,
        title: &str,
        body: &str,
    ) -> Result<()> {
        self.notify_authorized(channel, target, title, body, Arc::new(|| Ok(())))
            .await
    }
    async fn notify_authorized(
        &self,
        channel: TaskNotifyChannel,
        target: Option<&str>,
        title: &str,
        body: &str,
        authorization: NotificationAuthorization,
    ) -> Result<()> {
        authorization()?;
        match channel {
            TaskNotifyChannel::None => Ok(()),
            TaskNotifyChannel::Desktop => self
                .app
                .emit(
                    "task-notification",
                    serde_json::json!({"title":title,"body":body}),
                )
                .map_err(|e| anyhow!("发送桌面通知失败: {e}")),
            _ => {
                self.channels
                    .send(channel, target, body, authorization)
                    .await
            }
        }
    }
}
pub(crate) fn failure_status(error: &anyhow::Error) -> super::NotifyStatus {
    use crate::channel::{common::lifecycle::AuthorizationCancelled, delivery::Unconfirmed};
    if error.is::<Unconfirmed>() {
        super::NotifyStatus::Unconfirmed
    } else if error.is::<AuthorizationCancelled>() {
        super::NotifyStatus::Cancelled
    } else if error.is::<crate::channel::feishu::api::Rejected>()
        || error.is::<crate::channel::qq::official::api::Rejected>()
    {
        super::NotifyStatus::Failed
    } else {
        super::NotifyStatus::NotAttempted
    }
}

fn strip_prefix(raw: &str, prefix: &str) -> String {
    raw.strip_prefix(prefix).unwrap_or(raw).to_string()
}
