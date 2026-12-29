//! 企业微信长连接协议。平台回调标识只在渠道内使用。
use serde_json::{json, Value};

pub(super) const ENDPOINT: &str = "wss://openws.work.weixin.qq.com";
pub(super) const MAX_CONTENT: usize = 20_480;

#[derive(Clone)]
pub(super) struct Incoming {
    pub req_id: String,
    pub message_id: String,
    pub user_id: String,
    pub text: String,
    pub quote: Option<String>,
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
        if body["aibotid"].as_str()? != bot
            || body["chattype"] != "single"
            || body.get("compat_info").is_some()
            || body["msgtype"] != "text"
        {
            return None;
        }
        let req_id = frame["headers"]["req_id"].as_str()?;
        let message_id = body["msgid"].as_str()?;
        let user_id = body["from"]["userid"].as_str()?;
        if ![req_id, message_id, user_id].into_iter().all(valid_id) {
            return None;
        }
        let text = body["text"]["content"].as_str()?;
        if text.len() > 128 * 1024 || text.trim().is_empty() {
            return None;
        }
        let quote = (body["quote"]["msgtype"] == "text")
            .then(|| body["quote"]["text"]["content"].as_str().map(str::to_owned))
            .flatten()
            .filter(|s| s.len() <= 20_480 && !s.trim().is_empty());
        Some(Self {
            req_id: req_id.into(),
            message_id: message_id.into(),
            user_id: user_id.into(),
            text: text.into(),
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
    fn only_regular_private_text_is_accepted() {
        let f = frame();
        let m = Incoming::parse(&f, "b").unwrap();
        assert_eq!(m.user_id, "u");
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
        assert_eq!(Incoming::parse(&opaque, "b").unwrap().user_id, "qq:u");
    }
}
