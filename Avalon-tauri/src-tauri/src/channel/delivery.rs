//! 主人渠道附件：目标校验与持久化的单次投递状态。

use std::{
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    config::{AppConfig, QqBackend},
    engine::{Engine, ReplyTarget},
    file::{DesktopAttachment, DesktopAttachmentKind},
    session::{MessageOrigin, MessageSource, TrustLevel},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    Feishu {
        chat_id: String,
        message_id: String,
    },
    Qq {
        chat_id: String,
        message_id: String,
    },
    Wecom {
        bot_id: String,
        chat_type: String,
        chat_id: String,
        message_id: String,
    },
}

impl Target {
    pub(crate) fn from_reply(reply: &ReplyTarget) -> Option<Self> {
        match reply {
            ReplyTarget::Feishu {
                chat_id,
                message_id: Some(message_id),
            } => Some(Self::Feishu {
                chat_id: chat_id.clone(),
                message_id: message_id.clone(),
            }),
            ReplyTarget::Qq {
                chat_id,
                message_id: Some(message_id),
                ..
            } => Some(Self::Qq {
                chat_id: chat_id.clone(),
                message_id: message_id.clone(),
            }),
            ReplyTarget::Wecom {
                bot_id,
                chat_type,
                chat_id,
                message_id,
            } => Some(Self::Wecom {
                bot_id: bot_id.clone(),
                chat_type: chat_type.clone(),
                chat_id: chat_id.clone(),
                message_id: message_id.clone(),
            }),
            _ => None,
        }
    }

    pub(crate) fn allowed(&self, cfg: &AppConfig, origin: &MessageOrigin) -> bool {
        let enabled = match self {
            Self::Wecom {
                bot_id,
                chat_type,
                chat_id,
                ..
            } => {
                cfg.wecom.reply_attachments
                    && &cfg.wecom.bot_id == bot_id
                    && origin.platform_sender().is_some_and(|user| {
                        super::wecom::allowed(&cfg.wecom, chat_type, chat_id, user)
                    })
            }
            Self::Feishu { .. } => cfg.feishu.enabled && cfg.feishu.reply_attachments,
            Self::Qq { .. } => {
                cfg.qq.enabled
                    && cfg.qq.backend == QqBackend::Official
                    && cfg.qq.official.reply_attachments
            }
        };
        enabled && self.matches_origin(origin)
    }

    pub(crate) fn matches_origin(&self, origin: &MessageOrigin) -> bool {
        let (source, chat_type, chat_id, message_id) = match self {
            Self::Wecom {
                bot_id,
                chat_type,
                chat_id,
                message_id,
            } => {
                return origin.trust == TrustLevel::Owner
                    && origin.source == MessageSource::Wecom
                    && origin.bot_id.as_ref() == Some(bot_id)
                    && !bot_id.trim().is_empty()
                    && origin.chat_type.as_ref() == Some(chat_type)
                    && origin.chat_id.as_ref() == Some(chat_id)
                    && !chat_id.trim().is_empty()
                    && origin.message_id.as_ref() == Some(message_id)
                    && !message_id.trim().is_empty()
                    && origin
                        .platform_sender()
                        .is_some_and(|user| match chat_type.as_str() {
                            "single" => user == chat_id,
                            "group" => true,
                            _ => false,
                        });
            }
            Self::Feishu {
                chat_id,
                message_id,
            } => (MessageSource::Feishu, "p2p", chat_id, message_id),
            Self::Qq {
                chat_id,
                message_id,
            } => (MessageSource::Qq, "c2c", chat_id, message_id),
        };
        let safe_id = |id: &str| {
            !id.is_empty()
                && id.len() <= 256
                && id
                    .bytes()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-'))
        };
        origin.trust == TrustLevel::Owner
            && origin.source == source
            && origin.chat_type.as_deref() == Some(chat_type)
            && origin.chat_id.as_deref() == Some(chat_id)
            && origin.message_id.as_deref() == Some(message_id)
            && safe_id(chat_id)
            && match self {
                Self::Wecom { .. } => false,
                Self::Feishu { .. } => {
                    message_id
                        .strip_prefix("om_")
                        .is_some_and(|key| !key.is_empty())
                        && safe_id(message_id)
                }
                Self::Qq { .. } => {
                    !message_id.is_empty()
                        && message_id.len() <= 512
                        && !message_id.chars().any(char::is_control)
                }
            }
    }

    pub(crate) fn accepts(&self, file: &DesktopAttachment) -> bool {
        match self {
            Self::Wecom { .. } => (1..=10 * 1024 * 1024).contains(&file.size),
            Self::Feishu { .. } => {
                file.kind != DesktopAttachmentKind::Image || file.size <= 10 * 1024 * 1024
            }
            Self::Qq { .. } => {
                file.kind == DesktopAttachmentKind::Image && file.size < 5 * 1024 * 1024
            }
        }
    }
}

/// 已尝试发送但拿不到可靠回执。调用方不得换格式重发。
#[derive(Debug, thiserror::Error)]
#[error("消息送达未确认，请核对渠道，勿自动重发")]
pub(crate) struct Unconfirmed;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Pending,
    Sent,
    Failed,
    Unknown,
}

/// 单独落盘，避免回执和下一轮会话写入相互覆盖。领取文件用独占创建；
/// 只有领取者可写最终状态。崩溃、超时或回执损坏一律视为未知。
#[derive(Clone)]
pub(crate) struct Receipt(PathBuf);

impl Receipt {
    pub(crate) fn new(dir: &Path, id: &str) -> Self {
        Self(dir.join(hex::encode(Sha256::digest(id.as_bytes()))))
    }

    fn claim(&self) -> io::Result<bool> {
        if let Some(dir) = self.0.parent() {
            fs::create_dir_all(dir)?;
        }
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.0)
        {
            Ok(file) => {
                file.sync_all()?;
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn finish(&self, outcome: Outcome) -> Outcome {
        let saved = serde_json::to_vec(&outcome)
            .ok()
            .is_some_and(|bytes| fs::write(self.0.with_extension("result"), bytes).is_ok());
        if saved {
            outcome
        } else {
            Outcome::Unknown
        }
    }

    pub(crate) fn status(&self) -> Outcome {
        if !self.0.is_file() {
            return Outcome::Pending;
        }
        fs::read(self.0.with_extension("result"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Outcome::Unknown)
    }
}

pub(crate) async fn deliver<F, Fut>(engine: &Engine, target: &Target, id: &str, send: F) -> Outcome
where
    F: FnOnce(DesktopAttachment, Vec<u8>) -> Fut,
    Fut: Future<Output = Outcome>,
{
    let Ok((file, relative)) = engine.authorize_channel_attachment(target, id) else {
        return fail(engine, target, id);
    };
    let receipt = engine.attachment_receipt(id);
    match receipt.claim() {
        Ok(false) => return receipt.status(),
        Err(_) => return Outcome::Unknown,
        Ok(true) => {}
    }
    let bytes = engine.file_store().read(&relative);
    let outcome = match bytes {
        Ok(bytes) if bytes.len() as u64 == file.size => send(file, bytes).await,
        _ => Outcome::Failed,
    };
    let outcome = receipt.finish(outcome);
    log::info!(target: "attachment_delivery", "渠道附件投递状态: {outcome:?}");
    outcome
}

pub(crate) fn fail(engine: &Engine, target: &Target, id: &str) -> Outcome {
    if !engine.matches_committed_attachment_target(target, id) {
        return Outcome::Failed;
    }
    let receipt = engine.attachment_receipt(id);
    match receipt.claim() {
        Ok(true) => receipt.finish(Outcome::Failed),
        Ok(false) => receipt.status(),
        Err(_) => Outcome::Unknown,
    }
}

pub(crate) fn verify_current_owner(
    origin: &MessageOrigin,
    contacts: &super::contact::ContactStore,
) -> Result<()> {
    let owner = match origin.source {
        MessageSource::Wecom => origin
            .bot_id
            .as_deref()
            .and_then(|bot| contacts.wecom_owner_user_id(bot)),
        _ => contacts.owner_open_id(origin.source.channel_prefix().unwrap_or_default()),
    };
    verify_owner(origin, owner)
}

pub(crate) fn verify_owner(origin: &MessageOrigin, current_owner: Option<String>) -> Result<()> {
    if origin.trust == TrustLevel::Owner
        && current_owner
            .as_deref()
            .is_some_and(|owner| origin.platform_sender() == Some(owner))
    {
        return Ok(());
    }
    bail!("附件的原始发送者不是当前渠道主人")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_survives_restart_and_is_never_acquired_twice() {
        let dir =
            std::env::temp_dir().join(format!("avalon-delivery-{:032x}", rand::random::<u128>()));
        let receipt = Receipt::new(&dir, "attachment");
        assert_eq!(receipt.status(), Outcome::Pending);
        assert!(receipt.claim().unwrap());
        let restarted = Receipt::new(&dir, "attachment");
        assert!(!restarted.claim().unwrap());
        assert_eq!(restarted.status(), Outcome::Unknown);
        assert_eq!(receipt.finish(Outcome::Sent), Outcome::Sent);
        assert_eq!(restarted.status(), Outcome::Sent);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn owner_check_accepts_raw_and_matching_legacy_ids_only() {
        for (source, prefix, other) in [
            (MessageSource::Feishu, "feishu", "qq"),
            (MessageSource::Qq, "qq", "feishu"),
        ] {
            let mut origin = MessageOrigin::new(source, TrustLevel::Owner);
            let owner = Some("ou_a".to_string());
            for id in ["ou_a".to_string(), format!("{prefix}:ou_a")] {
                origin.sender_id = Some(id);
                assert!(verify_owner(&origin, owner.clone()).is_ok());
                assert!(verify_owner(&origin, Some("ou_b".into())).is_err());
                assert!(verify_owner(&origin, None).is_err());
            }
            for id in [format!("{other}:ou_a"), format!("{prefix}:{prefix}:ou_a")] {
                origin.sender_id = Some(id);
                assert!(verify_owner(&origin, owner.clone()).is_err());
            }
            origin.sender_id = Some("ou_a".into());
            origin.trust = TrustLevel::External;
            assert!(verify_owner(&origin, owner).is_err());
        }
    }

    #[test]
    fn reply_targets_require_opt_in_and_exact_owner_private_anchor() {
        let mut cfg = crate::config::default_config();
        let mut origin = MessageOrigin::new(MessageSource::Feishu, TrustLevel::Owner);
        origin.chat_type = Some("p2p".into());
        origin.chat_id = Some("oc_test".into());
        origin.message_id = Some("om_test".into());
        let target = Target::Feishu {
            chat_id: "oc_test".into(),
            message_id: "om_test".into(),
        };
        assert!(!target.allowed(&cfg, &origin));
        cfg.feishu.enabled = true;
        cfg.feishu.reply_attachments = true;
        assert!(target.allowed(&cfg, &origin));
        for invalid in [None, Some("group".into())] {
            origin.chat_type = invalid;
            assert!(!target.allowed(&cfg, &origin));
        }
        origin.chat_type = Some("p2p".into());
        origin.message_id = Some("om_other".into());
        assert!(!target.allowed(&cfg, &origin));
        origin.message_id = Some("om_test".into());
        origin.trust = TrustLevel::External;
        assert!(!target.allowed(&cfg, &origin));
    }
}
