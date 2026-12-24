//! 桌面图片发送计划：列出可能接收图片的服务，确认身份不暴露凭证。
use crate::config::{AppConfig, ModelConfig, ObserveMode};
use serde::Serialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize)]
pub struct ImageRecipient {
    pub id: String,
    pub name: String,
    pub model: String,
    pub service: String,
}

pub(super) fn resolve_model(cfg: &AppConfig) -> Option<ModelConfig> {
    if !cfg.vision.enabled {
        return None;
    }
    let name = cfg.vision.model.trim();
    if name.is_empty() {
        cfg.active_model_config()
            .filter(|m| m.supports_vision)
            .cloned()
    } else {
        cfg.models.iter().find(|m| m.name == name).cloned()
    }
}

pub(crate) fn image_send_plan(cfg: &AppConfig) -> Vec<ImageRecipient> {
    if !cfg.vision.enabled {
        return Vec::new();
    }
    let mut models = Vec::new();
    let active = cfg.active_model_config();
    let inline = active.is_some_and(|model| model.supports_vision);
    if let Some(model) = active.filter(|_| inline) {
        models.push(model.clone());
    }
    if !inline || cfg.vision.observe_mode == ObserveMode::Always {
        if let Some(model) = resolve_model(cfg) {
            models.push(model);
        }
    }
    let mut recipients = Vec::<ImageRecipient>::new();
    for model in models {
        // 地址、模型和账号任一变化都要求重新确认；只公开摘要，不公开密钥或敏感 URL。
        let identity = serde_json::to_vec(&(
            model.url.trim_end_matches('/'),
            &model.modelname,
            &model.key,
        ))
        .expect("字符串元组可序列化");
        let id = hex::encode(Sha256::digest(identity));
        if recipients.iter().any(|recipient| recipient.id == id) {
            continue;
        }
        let service = url::Url::parse(&model.url)
            .ok()
            .map(|url| url.origin().ascii_serialization())
            .unwrap_or_else(|| "自定义服务".into());
        recipients.push(ImageRecipient {
            id,
            name: model.name,
            model: model.modelname,
            service,
        });
    }
    recipients
}

pub(crate) fn verify_image_acknowledgements(
    cfg: &AppConfig,
    acknowledgements: &[String],
) -> anyhow::Result<()> {
    if cfg.vision.confirm_before_send
        && image_send_plan(cfg)
            .iter()
            .any(|recipient| !acknowledgements.contains(&recipient.id))
    {
        anyhow::bail!("图片接收方尚未确认或已变化，请重新确认后发送；输入和附件已保留");
    }
    Ok(())
}
