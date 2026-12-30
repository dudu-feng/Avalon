//! 企业微信长连接协议。平台回调标识只在渠道内使用。
use serde_json::{json, Value};

pub(super) const ENDPOINT: &str = "wss://openws.work.weixin.qq.com";
pub(super) const MAX_CONTENT: usize = 20_480;

/// 群聊按 chatid 回复和计额，发送人另用于授权。
#[derive(Clone)]
pub(super) struct Route {
    pub user_id: String,
    pub group: Option<String>,
}

#[cfg(test)]
impl From<&str> for Route {
    fn from(user_id: &str) -> Self {
        Self {
            user_id: user_id.into(),
            group: None,
        }
    }
}

impl Route {
    pub fn kind(&self) -> &'static str {
        if self.group.is_some() {
            "group"
        } else {
            "single"
        }
    }
    pub fn chat_id(&self) -> &str {
        self.group.as_deref().unwrap_or(&self.user_id)
    }
    pub fn key(&self, bot: &str) -> String {
        chat_key(bot, self.kind(), self.chat_id())
    }
}

pub(super) fn chat_key(bot: &str, kind: &str, id: &str) -> String {
    format!("{}:{bot}:{kind}:{id}", bot.len())
}

pub(super) struct Incoming {
    pub req_id: String,
    pub message_id: String,
    pub route: Route,
    pub text: String,
    pub quote: Option<String>,
    pub resources: Vec<super::media::Resource>,
}

pub(super) fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.trim() == value
        && !value.chars().any(|c| c.is_control() || c.is_whitespace())
}

impl Incoming {
    pub fn parse(frame: &Value, bot: &str) -> Option<Self> {
        if frame["cmd"] != "aibot_msg_callback" {
            return None;
        }
        let body = &frame["body"];
        if body["aibotid"].as_str()? != bot || body.get("compat_info").is_some() {
            return None;
        }
        let req_id = frame["headers"]["req_id"].as_str()?;
        let message_id = body["msgid"].as_str()?;
        let user_id = body["from"]["userid"].as_str()?;
        if ![req_id, message_id, user_id].into_iter().all(valid_id) {
            return None;
        }
        // 官方群聊回调仅在 @ 机器人时触发，正文中的 @ 不能作为鉴权依据。
        let group = match body["chattype"].as_str()? {
            "single" => None,
            "group" => Some(
                body["chatid"]
                    .as_str()
                    .filter(|id| valid_id(id))?
                    .to_owned(),
            ),
            _ => return None,
        };
        let mut resources = Vec::new();
        let kind = body["msgtype"].as_str()?;
        let mut text = match kind {
            "text" => body["text"]["content"].as_str()?.to_owned(),
            "voice" if group.is_none() => body["voice"]["content"].as_str()?.to_owned(),
            "image" if group.is_none() => {
                resources.push(super::media::Resource::parse(&body["image"])?);
                String::new()
            }
            "file" => {
                resources.push(super::media::Resource::file(&body["file"])?);
                "请简要概述所附文件。若无法读取正文，请说明。".into()
            }
            "mixed" => {
                let mut parts = Vec::new();
                for item in body["mixed"]["msg_item"].as_array()? {
                    match item["msgtype"].as_str()? {
                        "text" => parts.push(item["text"]["content"].as_str()?),
                        "image" if resources.len() < crate::vision::MAX_ATTACHMENTS_PER_MESSAGE => {
                            resources.push(super::media::Resource::parse(&item["image"])?);
                        }
                        _ => return None,
                    }
                }
                parts.join("\n")
            }
            _ => return None,
        };
        if text.len() > 128 * 1024 {
            return None;
        }
        if text.trim().is_empty() {
            if resources.is_empty() {
                return None;
            }
            text = "请描述这条消息中的图片。".into();
        }
        // 非私聊文字中的配对命令也不转给模型或写进历史。
        if (group.is_some() || kind != "text")
            && text.split_whitespace().any(|part| part == "/bind")
        {
            return None;
        }
        // 以当前消息的发言人与路由为准，引用只补充本轮附件。
        if kind == "text" && !text.trim().starts_with("/bind ") {
            match body["quote"]["msgtype"].as_str() {
                Some("file") => {
                    resources.push(super::media::Resource::file(&body["quote"]["file"])?)
                }
                Some("image") => {
                    resources.push(super::media::Resource::parse(&body["quote"]["image"])?)
                }
                _ => {}
            }
        }
        let quote = (body["quote"]["msgtype"] == "text")
            .then(|| body["quote"]["text"]["content"].as_str().map(str::to_owned))
            .flatten()
            .filter(|s| s.len() <= 20_480 && !s.trim().is_empty());
        Some(Self {
            req_id: req_id.into(),
            message_id: message_id.into(),
            route: Route {
                user_id: user_id.into(),
                group,
            },
            resources,
            text,
            quote,
        })
    }
}

pub(super) fn command(cmd: &str, req_id: &str, body: Value) -> Value {
    json!({"cmd":cmd,"headers":{"req_id":req_id},"body":body})
}

pub(super) fn stream(req_id: &str, id: &str, content: &str, finish: bool) -> Value {
    command(
        "aibot_respond_msg",
        req_id,
        json!({"msgtype":"stream","stream":{"id":id,"content":content,"finish":finish}}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn frame() -> Value {
        json!({"cmd":"aibot_msg_callback","headers":{"req_id":"r"},"body":{"aibotid":"b","msgid":"m","from":{"userid":"u"},"chattype":"single","msgtype":"text","text":{"content":"问题"},"quote":{"msgtype":"text","text":{"content":"被引用的文字"}}}})
    }
    #[test]
    fn regular_text_requires_matching_bot_and_complete_route() {
        let f = frame();
        let m = Incoming::parse(&f, "b").unwrap();
        assert_eq!(m.route.user_id, "u");
        assert_eq!(m.quote.as_deref(), Some("被引用的文字"));
        assert!(Incoming::parse(&f, "other").is_none());
        for (key, value) in [
            ("chattype", json!("group")),
            ("compat_info", json!({"source":"channel"})),
            ("msgtype", json!("image")),
        ] {
            let mut bad = f.clone();
            bad["body"][key] = value;
            assert!(Incoming::parse(&bad, "b").is_none());
        }
        let mut opaque = f;
        opaque["body"]["from"]["userid"] = json!("qq:u");
        assert_eq!(Incoming::parse(&opaque, "b").unwrap().route.user_id, "qq:u");
    }

    #[test]
    fn only_native_single_text_can_bind_and_voice_requires_transcription() {
        let mut f = frame();
        f["body"]["msgtype"] = json!("voice");
        for text in ["", "  ", "/bind 12345678"] {
            f["body"]["voice"] = json!({"content":text});
            assert!(Incoming::parse(&f, "b").is_none());
        }
        f["body"]["voice"] = json!({"content":"平台转写"});
        assert_eq!(Incoming::parse(&f, "b").unwrap().text, "平台转写");
        f["body"]["chattype"] = json!("group");
        f["body"]["chatid"] = json!("room");
        assert!(Incoming::parse(&f, "b").is_none());
        f["body"]["msgtype"] = json!("text");
        f["body"]["text"] = json!({"content":"/bind 12345678"});
        assert!(Incoming::parse(&f, "b").is_none());
    }

    #[test]
    fn image_and_mixed_validate_each_item_and_group_route() {
        use base64::Engine as _;
        let mut f = frame();
        let image = json!({"msgtype":"image","image":{
            "url":"https://ww-aibot-img-1258476243.cos.ap-guangzhou.myqcloud.com/resource",
            "aeskey":base64::engine::general_purpose::STANDARD_NO_PAD.encode([7;32])}});
        f["body"]["msgtype"] = json!("image");
        f["body"]["image"] = image["image"].clone();
        assert_eq!(Incoming::parse(&f, "b").unwrap().resources.len(), 1);
        f["body"]["chattype"] = json!("group");
        f["body"]["chatid"] = json!("room");
        assert!(Incoming::parse(&f, "b").is_none());
        f["body"]["msgtype"] = json!("mixed");
        let text = json!({"msgtype":"text","text":{"content":"@机器人 看图"}});
        f["body"]["mixed"] = json!({"msg_item":[text,image,text,image]});
        let msg = Incoming::parse(&f, "b").unwrap();
        assert_eq!(msg.text, "@机器人 看图\n@机器人 看图");
        assert_eq!(msg.resources.len(), 2);
        assert_eq!(msg.route.chat_id(), "room");
        let mut other = msg.route.clone();
        other.user_id = "other".into();
        assert_eq!(other.key("b"), msg.route.key("b"));
        assert_ne!(Route::from("room").key("b"), msg.route.key("b"));
        for items in [
            json!([]),
            json!([text,{"msgtype":"file"}]),
            json!([image, image, image, image, image]),
            json!([{"msgtype":"text","text":{"content":"/bind 123"}},image]),
            json!([text,{"msgtype":"image"}]),
        ] {
            f["body"]["mixed"]["msg_item"] = items;
            assert!(Incoming::parse(&f, "b").is_none());
        }
    }

    #[test]
    fn file_and_quoted_file_use_the_current_sender_and_route() {
        use base64::Engine as _;
        let mut f = frame();
        let body = &mut f["body"];
        body["msgtype"] = json!("file");
        body["file"] = json!({"url":"https://ww-aibot-img-1258476243.cos.ap-guangzhou.myqcloud.com/item",
            "aeskey":base64::engine::general_purpose::STANDARD.encode([5;32])});
        assert_eq!(Incoming::parse(&f, "b").unwrap().resources.len(), 1);
        let body = &mut f["body"];
        body["chattype"] = json!("group");
        body["chatid"] = json!("room");
        body["msgtype"] = json!("text");
        body["quote"] = json!({"msgtype":"file","file":body["file"],"from":{"userid":"other"}});
        let incoming = Incoming::parse(&f, "b").unwrap();
        assert_eq!(incoming.text, "问题");
        assert_eq!(incoming.route.user_id, "u");
        assert_eq!(incoming.route.chat_id(), "room");
        assert_eq!(incoming.resources.len(), 1);
        f["body"]["quote"]["file"]["url"] = json!("https://example.org/file");
        assert!(Incoming::parse(&f, "b").is_none());
    }
}
