//! 主动推送和回调共用已认证连接、会话额度与回执处理。
use super::{proto, ws, WecomHandle};
use crate::{
    channel::{common::lifecycle::ExecutionAuthorization, delivery::Unconfirmed},
    engine::Engine,
};
use anyhow::{ensure, Result};
use serde_json::json;
use std::sync::Arc;

pub(crate) enum Target {
    Owner,
    Single(String),
    Group(String),
}

/// 目标解析后固定在原连接，默认收件人还需固定绑定代次。
pub(crate) struct Push {
    client: ws::Client,
    chat_id: String,
    kind: &'static str,
    key: String,
    rates: Arc<ws::Rates>,
    check: ExecutionAuthorization,
}

impl WecomHandle {
    pub(crate) fn prepare(&self, target: Target, auth: ExecutionAuthorization) -> Result<Push> {
        let runtime = self
            .runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .filter(|r| r.instance.is_current())
            .ok_or_else(|| anyhow::anyhow!("企业微信渠道未运行，请先连接机器人"))?;
        let client = runtime
            .client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade()
            .filter(|c| c.is_live())
            .ok_or_else(|| anyhow::anyhow!("企业微信连接尚未就绪，请等待认证成功"))?;
        let bot = &runtime.config.bot_id;
        // 与飞书、QQ 一致，只有省略目标时才依赖通讯录。接收名单不限制主动发送。
        let (kind, chat_id, binding) = match target {
            Target::Owner => {
                let ticket = runtime.cancel_receiver();
                let owner = runtime.contacts.wecom_owner_user_id(bot).ok_or_else(|| {
                    anyhow::anyhow!("请先为当前企业微信机器人绑定主人，或指定 chat_id 和 chat_type")
                })?;
                ("single", owner.clone(), Some((owner, ticket)))
            }
            Target::Single(id) => ("single", id, None),
            Target::Group(id) => ("group", id, None),
        };
        ensure!(
            proto::valid_id(&chat_id),
            "企业微信目标 ID 无效，请填写原始 userid 或 chatid"
        );
        let key = proto::chat_key(bot, kind, &chat_id);
        let rates = runtime.rates.clone();
        let check: ExecutionAuthorization = Arc::new(move || {
            auth()?;
            runtime.instance.ensure_current()?;
            if let Some((owner, ticket)) = &binding {
                ensure!(
                    runtime
                        .contacts
                        .is_wecom_owner(&runtime.config.bot_id, owner)
                        && !*ticket.borrow(),
                    "企业微信主人绑定已变更"
                );
            }
            Ok(())
        });
        check()?;
        Ok(Push {
            client: (*client).clone(),
            chat_id,
            kind,
            key,
            rates,
            check,
        })
    }
}

impl Push {
    pub(crate) fn kind(&self) -> &'static str {
        self.kind
    }
    pub(crate) fn key(&self) -> &str {
        &self.key
    }
    pub(crate) async fn send(&self, text: &str) -> Result<String> {
        ensure!(
            !text.trim().is_empty() && text.len() <= proto::MAX_CONTENT,
            "企业微信正文须非空且不超过 20480 个 UTF-8 字节"
        );
        self.send_body(json!({"msgtype": "markdown", "markdown": {"content": text}}))
            .await
    }

    pub(crate) async fn send_attachment(
        &self,
        file: &crate::file::DesktopAttachment,
        bytes: &[u8],
    ) -> Result<String> {
        let body = super::upload::upload(&self.client, file, bytes, self.check.clone()).await?;
        self.send_body(body).await
    }

    async fn send_body(&self, mut body: serde_json::Value) -> Result<String> {
        (self.check)()?;
        ensure!(self.client.is_live(), "企业微信连接已断开，本次未发送");
        ensure!(
            self.rates.reserve(&self.key, false).is_none(),
            "企业微信当前会话发送频率已达上限，本次未发送"
        );
        let req_id = Engine::new_run_id("wecom_send");
        body["chatid"] = json!(self.chat_id);
        body["chat_type"] = json!(if self.kind == "group" { 2 } else { 1 });
        let frame = proto::command("aibot_send_msg", &req_id, body);
        let result = self.client.send(frame, self.check.clone()).await;
        match result {
            Ok(()) => Ok(req_id),
            Err(ws::SendError::Unknown) => Err(Unconfirmed.into()),
            Err(error) => Err(error.into()),
        }
    }
}
