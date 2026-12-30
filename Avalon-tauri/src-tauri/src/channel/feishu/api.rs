// 飞书开放平台 REST 封装
//
// 全部走普通 HTTP，用项目已有的 reqwest —— 这也是「不需要飞书 SDK」的底气所在：
// 真正私有的只有长连接那一段（见 ws.rs），发消息这边就是标准 JSON API。
//
// 飞书的响应统一是 {"code":0,"msg":"...","data":{...}}，HTTP 200 不代表业务成功，
// 必须查 code。token 过期（99991663 等）会自动清缓存重试一次。

use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use reqwest::multipart::{Form, Part};
use reqwest::StatusCode;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::token::TokenProvider;
use crate::channel::delivery::Outcome;
use crate::file::{DesktopAttachment, DesktopAttachmentKind};

pub(crate) fn valid_message_id(id: &str) -> bool {
    id.len() <= 256
        && id.strip_prefix("om_").is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
}

/// 飞书 reply 的 uuid 最长 50 字符，同值一小时内至多成功回复一次。
/// 以原消息和已提交附件为身份，不使用每次上传都会变的资源 key。
fn attachment_uuid(message_id: &str, id: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(message_id);
    hash.update([0]);
    hash.update(id);
    hash.finalize()[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 线上成功必须同时有 HTTP、业务码和资源/消息回执；响应缺失不等于拒绝。
fn attachment_receipt(status: StatusCode, body: &Value, field: &str) -> Result<String, Outcome> {
    let code = body.get("code").and_then(Value::as_i64);
    if let Some(code) = code.filter(|&code| code != 0) {
        log::warn!(target: "feishu", "附件接口响应：HTTP {status}, code={code}, expected={field}");
        if code == 99991672 && matches!(field, "image_key" | "file_key") {
            log::warn!(target: "feishu", "附件上传缺少应用权限：在飞书开放平台为当前机器人开通「获取与上传图片或文件资源」（im:resource），并发布新版使权限生效。");
        }
        // 正在发送（230049）或服务端异常并不能确认消息没有送达。
        if code != 230049 && (status.is_success() || status.is_client_error()) {
            return Err(Outcome::Failed);
        }
    }
    if status.is_success() && code == Some(0) {
        if let Some(receipt) = body
            .get("data")
            .and_then(|data| data.get(field))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_whitespace))
            .filter(|s| field != "message_id" || valid_message_id(s))
        {
            return Ok(receipt.to_owned());
        }
    }
    Err(Outcome::Unknown)
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Rejected(String);

#[derive(Debug, thiserror::Error)]
#[error("飞书认证失败，本次请求未发送")]
pub(crate) struct NotAttempted;

fn message_error(error: anyhow::Error) -> anyhow::Error {
    if error.is::<Rejected>()
        || error.is::<NotAttempted>()
        || error.is::<crate::channel::common::lifecycle::AuthorizationCancelled>()
    {
        error
    } else {
        error.context(crate::channel::delivery::Unconfirmed)
    }
}

fn message_receipt(data: &Value) -> Result<String> {
    data.get("message_id")
        .and_then(Value::as_str)
        .filter(|id| valid_message_id(id))
        .map(str::to_owned)
        .ok_or_else(|| crate::channel::delivery::Unconfirmed.into())
}

/// token 失效类错误码，遇到就刷新重试
fn is_token_error(code: i64) -> bool {
    matches!(code, 99991661 | 99991663 | 99991664 | 99991668)
}

/// 把常见飞书业务错误码翻译成可操作提示。
///
/// 这里只覆盖发送消息最常撞上的几个码；未知码不猜测，原样保留给模型与用户，
/// 避免把「可能的原因」说成「确定的原因」。返回的是给人看的下一步动作，
/// 不是错误码的官方定义。
pub fn error_hint(raw: &str) -> Option<&'static str> {
    const CODES: &[(&str, &str)] = &[
        (
            "code=230001",
            "请求参数不合法：确认收件人 id 属于当前应用（ou_ 开头），\
             且没有把用户 id 当成会话 id 使用",
        ),
        (
            "code=230002",
            "机器人不在目标会话中：群聊场景需要先把机器人拉进群",
        ),
        (
            "code=230006",
            "机器人能力未开启或被停用：到飞书开放平台检查机器人能力与版本发布状态",
        ),
        (
            "code=230012",
            "消息内容超过飞书长度限制：把长文拆成多条，或精简后再发",
        ),
        (
            "code=230013",
            "用户不在机器人可用范围内：在开放平台「应用可用范围」里加入该用户",
        ),
        (
            "code=230014",
            "触发飞书发送频率限制：降低发送频率，或把多条合并成一条",
        ),
        (
            "code=230025",
            "接收者不存在或 receive_id 无效：open_id 按应用隔离，\
             更换 AppID 后需要让用户重新私聊机器人以获取新的 open_id",
        ),
        (
            "code=99991661",
            "应用凭证失效且刷新未成功：检查 App ID / App Secret 是否与当前应用一致",
        ),
        (
            "code=99991663",
            "应用凭证失效且刷新未成功：检查 App ID / App Secret 是否与当前应用一致",
        ),
        (
            "code=99991664",
            "应用凭证失效且刷新未成功：检查 App ID / App Secret 是否与当前应用一致",
        ),
        (
            "code=99991668",
            "应用凭证失效且刷新未成功：检查 App ID / App Secret 是否与当前应用一致",
        ),
    ];

    CODES
        .iter()
        .find_map(|(code, hint)| raw.contains(code).then_some(*hint))
}

/// 取正文首行前若干字符作为卡片摘要，供会话列表预览
fn summarize(text: &str) -> String {
    const MAX: usize = 40;
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if line.chars().count() > MAX {
        format!("{}…", line.chars().take(MAX).collect::<String>())
    } else {
        line.to_string()
    }
}

/// 发送目标。飞书用 receive_id_type 决定 receive_id 怎么解释，
/// 用枚举代替裸字符串，避免把 chat_id 配上 open_id 类型这种静默错发
#[derive(Debug, Clone)]
pub enum Target {
    /// 某个会话：群聊，或与某人的私聊会话（oc_ 开头）
    Chat(String),
    /// 某个人：飞书会自动落到与他的私聊会话（ou_ 开头）
    User(String),
}

impl Target {
    fn id_type(&self) -> &'static str {
        match self {
            Target::Chat(_) => "chat_id",
            Target::User(_) => "open_id",
        }
    }

    fn id(&self) -> &str {
        match self {
            Target::Chat(id) | Target::User(id) => id,
        }
    }
}

/// 内联卡片的 content 字符串。
///
/// 飞书要求 content 是「JSON 的字符串形式」而不是嵌套对象，所以这里统一编码；
/// 普通发送与回复共用同一份卡片结构，避免两处 summary 文案慢慢走样。
fn markdown_card_content(text: &str) -> Result<String> {
    let card = json!({
        "schema": "2.0",
        "config": { "summary": { "content": summarize(text) } },
        "body": { "elements": [{ "tag": "markdown", "content": text }] },
    });
    serde_json::to_string(&card).context("序列化正文卡片失败")
}

fn card_entity_content(card_id: &str) -> Result<String> {
    serde_json::to_string(&json!({
        "type": "card",
        "data": { "card_id": card_id },
    }))
    .context("序列化卡片消息内容失败")
}

enum AttachmentTarget<'a> {
    Reply(&'a str),
    To { target: &'a Target, run_id: &'a str },
}

#[derive(Clone)]
pub struct FeishuApi {
    http: reqwest::Client,
    attachment_http: Option<reqwest::Client>,
    base_url: String,
    token: Arc<TokenProvider>,
    authorization: crate::channel::common::lifecycle::Authorization,
}

impl FeishuApi {
    pub fn new(http: reqwest::Client, base_url: &str, token: Arc<TokenProvider>) -> Self {
        let attachment_http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|e| log::warn!(target: "feishu", "初始化附件 HTTP 客户端失败: {e}"))
            .ok();
        Self {
            http,
            attachment_http,
            base_url: base_url.trim_end_matches('/').to_string(),
            token,
            authorization: Default::default(),
        }
    }

    pub(crate) fn with_instance(
        mut self,
        instance: crate::channel::common::lifecycle::ChannelInstance,
    ) -> Self {
        self.authorization = self.authorization.with_instance(instance);
        self
    }
    pub(crate) fn with_execution_authorization(
        mut self,
        auth: crate::channel::common::lifecycle::ExecutionAuthorization,
    ) -> Self {
        self.authorization = self.authorization.with_execution(auth);
        self
    }
    pub(crate) fn check_authorization(&self) -> Result<()> {
        self.authorization.check()
    }

    /// 发一条消息，返回 message_id。
    ///
    /// receive_id_type 在 query string 里而不是 body，所以目标类型必须拼进 URL。
    /// content 的形状由调用方按 msg_type 决定 —— 飞书要求它是「JSON 的字符串形式」，
    /// 不是嵌套对象，双重编码。
    async fn send_message(&self, target: &Target, msg_type: &str, content: &str) -> Result<String> {
        let data = self
            .post(
                &format!(
                    "/open-apis/im/v1/messages?receive_id_type={}",
                    target.id_type()
                ),
                &json!({
                    "receive_id": target.id(),
                    "msg_type": msg_type,
                    "content": content,
                }),
            )
            .await
            .map_err(message_error)?;

        message_receipt(&data)
    }

    /// 发送纯文本到会话，返回 message_id
    pub async fn send_text(&self, chat_id: &str, text: &str) -> Result<String> {
        self.send_text_to(&Target::Chat(chat_id.to_string()), text)
            .await
    }

    /// 发送纯文本到任意目标（会话或用户），返回 message_id。
    ///
    /// 这是卡片发送失败时的兜底路径：text 消息不渲染 markdown，但送达率
    /// 比 interactive 卡片高，适合「内容能不能改天再看，先把话带到」的通知。
    pub async fn send_text_to(&self, target: &Target, text: &str) -> Result<String> {
        let content =
            serde_json::to_string(&json!({ "text": text })).context("序列化文本消息内容失败")?;
        self.send_message(target, "text", &content).await
    }

    /// 以内联卡片发一段 markdown 正文到会话，返回 message_id
    pub async fn send_markdown(&self, chat_id: &str, text: &str) -> Result<String> {
        self.send_markdown_to(&Target::Chat(chat_id.to_string()), text)
            .await
    }

    /// 以内联卡片发一段 markdown 正文到任意目标，返回 message_id。
    ///
    /// 不走 CardKit（不需要 cardkit 权限），卡片 JSON 直接塞进消息 content。
    /// 之所以不用纯文本消息：模型输出必然带 markdown，而飞书 text 消息不渲染，
    /// `**粗体**`、列表、代码块都会原样露出来。
    /// summary 决定会话列表里的预览文案，不设的话那里只会显示「[卡片]」。
    pub async fn send_markdown_to(&self, target: &Target, text: &str) -> Result<String> {
        let content = markdown_card_content(text)?;
        self.send_message(target, "interactive", &content).await
    }

    /// 回复某条消息，返回新 message_id。
    ///
    /// 飞书的「回复」与普通发送是两个端点：引用关系由 URL 里的 message_id 决定，
    /// body 里不需要 receive_id。卡片与纯文本都支持回复，降级时沿用同一个锚点。
    async fn reply_message(
        &self,
        message_id: &str,
        msg_type: &str,
        content: &str,
    ) -> Result<String> {
        let data = self
            .post(
                &format!("/open-apis/im/v1/messages/{message_id}/reply"),
                &json!({
                    "msg_type": msg_type,
                    "content": content,
                }),
            )
            .await
            .map_err(message_error)?;

        message_receipt(&data)
    }

    /// 以内联卡片回复指定消息，返回 message_id
    pub async fn reply_markdown_to(&self, message_id: &str, text: &str) -> Result<String> {
        let content = markdown_card_content(text)?;
        self.reply_message(message_id, "interactive", &content)
            .await
    }

    /// 以纯文本回复指定消息，返回 message_id。卡片被权限拦住时的兜底路径
    pub async fn reply_text_to(&self, message_id: &str, text: &str) -> Result<String> {
        let content =
            serde_json::to_string(&json!({ "text": text })).context("序列化文本回复内容失败")?;
        self.reply_message(message_id, "text", &content).await
    }

    /// 上传快照后，原生回复到对应消息。
    pub(super) async fn reply_attachment(
        &self,
        message_id: &str,
        file: &DesktopAttachment,
        bytes: Vec<u8>,
    ) -> Outcome {
        if !valid_message_id(message_id) {
            return Outcome::Failed;
        }
        self.send_attachment(AttachmentTarget::Reply(message_id), file, bytes)
            .await
    }

    pub(crate) async fn validate_reply_target(
        &self,
        target: &Target,
        message_id: &str,
    ) -> Result<()> {
        if !valid_message_id(message_id) {
            bail!("引用消息 ID 无效");
        }
        let Target::Chat(chat_id) = target else {
            bail!("引用消息时请指定 oc_ 开头的会话 ID");
        };
        let data = self
            .request(
                reqwest::Method::GET,
                &format!("/open-apis/im/v1/messages/{message_id}"),
                None,
            )
            .await?;
        if data.pointer("/items/0/chat_id").and_then(Value::as_str) != Some(chat_id.as_str()) {
            bail!("引用消息不属于指定的飞书会话，未发送");
        }
        Ok(())
    }

    pub(crate) async fn send_to_attachment(
        &self,
        target: &Target,
        quote: Option<&str>,
        run_id: &str,
        file: &DesktopAttachment,
        bytes: Vec<u8>,
    ) -> Outcome {
        if let Some(message_id) = quote {
            // 主动引用的去重键使用文件内容，避免重新解析路径时随机引用变化。
            let mut file = file.clone();
            file.id = attachment_uuid(
                &format!("{run_id}:{}", target.id()),
                &format!("{}:{}", file.name, hex::encode(Sha256::digest(&bytes))),
            );
            return self.reply_attachment(message_id, &file, bytes).await;
        }
        self.send_attachment(AttachmentTarget::To { target, run_id }, file, bytes)
            .await
    }

    async fn send_attachment(
        &self,
        target: AttachmentTarget<'_>,
        file: &DesktopAttachment,
        bytes: Vec<u8>,
    ) -> Outcome {
        let Some(http) = self.attachment_http.as_ref() else {
            return Outcome::Failed;
        };
        let (message_path, uuid, receive_id) = match target {
            AttachmentTarget::Reply(message_id) => (
                format!("/open-apis/im/v1/messages/{message_id}/reply"),
                attachment_uuid(message_id, &file.id),
                None,
            ),
            AttachmentTarget::To { target, run_id } => {
                let digest = hex::encode(Sha256::digest(&bytes));
                (
                    format!(
                        "/open-apis/im/v1/messages?receive_id_type={}",
                        target.id_type()
                    ),
                    attachment_uuid(
                        &format!("{run_id}:{}:{}", target.id_type(), target.id()),
                        &format!("{}:{digest}", file.name),
                    ),
                    Some(target.id()),
                )
            }
        };
        let part = match Part::bytes(bytes)
            .file_name(file.name.clone())
            .mime_str(&file.mime)
        {
            Ok(part) => part,
            Err(e) => {
                log::warn!(target: "feishu", "附件 MIME 无效: {e}");
                return Outcome::Failed;
            }
        };
        let (path, msg_type, key_field, form) = match file.kind {
            DesktopAttachmentKind::Image => (
                "/open-apis/im/v1/images",
                "image",
                "image_key",
                Form::new()
                    .text("image_type", "message")
                    .part("image", part),
            ),
            DesktopAttachmentKind::File => (
                "/open-apis/im/v1/files",
                "file",
                "file_key",
                Form::new()
                    .text("file_type", "stream")
                    .text("file_name", file.name.clone())
                    .part("file", part),
            ),
        };
        if self.check_authorization().is_err() {
            return Outcome::Failed;
        }
        let token = match self.token.get().await {
            Ok(token) => token,
            Err(e) => {
                log::warn!(target: "feishu", "获取附件发送凭证失败: {e}");
                return Outcome::Failed;
            }
        };
        let upload = http
            .post(format!("{}{}", self.base_url, path))
            .bearer_auth(&token)
            .multipart(form);
        let key = match self.send_attachment_request(upload, key_field).await {
            Ok(key) => key,
            // 上传没有可用回执就不能进入 reply；无论平台是否存了资源，都没有发送消息。
            Err(_) => return Outcome::Failed,
        };

        let mut body = json!({
            "msg_type": msg_type,
            "content": json!({ (key_field): key }).to_string(),
            "uuid": uuid,
        });
        if let Some(open_id) = receive_id {
            body["receive_id"] = json!(open_id);
        }
        let reply = http
            .post(format!("{}{}", self.base_url, message_path))
            .bearer_auth(&token)
            .json(&body);
        match self.send_attachment_request(reply, "message_id").await {
            Ok(_) => Outcome::Sent,
            Err(outcome) => outcome,
        }
    }

    async fn send_attachment_request(
        &self,
        req: reqwest::RequestBuilder,
        field: &str,
    ) -> Result<String, Outcome> {
        self.check_authorization().map_err(|_| Outcome::Failed)?;
        let resp = req.send().await.map_err(|e| {
            log::warn!(target: "feishu", "附件请求未取得响应：expected={field}, {e}");
            Outcome::Unknown
        })?;
        let status = resp.status();
        let body = resp.json::<Value>().await.map_err(|e| {
            log::warn!(target: "feishu", "附件响应不可读：HTTP {status}, expected={field}, {e}");
            Outcome::Unknown
        })?;
        if body
            .get("code")
            .and_then(Value::as_i64)
            .is_some_and(is_token_error)
        {
            self.token.invalidate();
        }
        let receipt = attachment_receipt(status, &body, field);
        if matches!(receipt, Err(Outcome::Unknown)) {
            log::warn!(target: "feishu", "附件请求缺少有效回执：HTTP {status}, expected={field}");
        }
        receipt
    }

    /// 下载消息里的图片资源。
    ///
    /// 这个端点成功时返回二进制，失败时返回 JSON —— 不能复用 request_raw
    /// 的「解析 JSON 再查 code」路径。按 Content-Type 分流，并保留 token 失效重试。
    pub async fn download_image(&self, message_id: &str, file_key: &str) -> Result<Vec<u8>> {
        /// 单张图片下载上限，防止异常资源把内存吃满
        const MAX_DOWNLOAD: u64 = 32 * 1024 * 1024;

        let path =
            format!("/open-apis/im/v1/messages/{message_id}/resources/{file_key}?type=image");
        let url = format!("{}{}", self.base_url, path);
        let mut last_err = String::new();

        for attempt in 0..2 {
            self.check_authorization()?;
            let token = self.token.get().await?;
            self.check_authorization()?;
            let resp = self
                .http
                .get(&url)
                .bearer_auth(&token)
                .send()
                .await
                .with_context(|| format!("请求飞书图片失败: {path}"))?;

            let status = resp.status();
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();

            // 成功响应是图片二进制；JSON 一律按错误体处理（HTTP 200 也可能是错误）
            if status.is_success() && !content_type.contains("application/json") {
                if let Some(len) = resp.content_length() {
                    if len > MAX_DOWNLOAD {
                        bail!("飞书图片超过上限 {} MB", MAX_DOWNLOAD / 1024 / 1024);
                    }
                }
                let bytes = resp
                    .bytes()
                    .await
                    .with_context(|| format!("读取飞书图片响应失败: {path}"))?;
                if bytes.is_empty() {
                    bail!("飞书返回空图片: {path}");
                }
                if bytes.len() as u64 > MAX_DOWNLOAD {
                    bail!("飞书图片超过上限 {} MB", MAX_DOWNLOAD / 1024 / 1024);
                }
                return Ok(bytes.to_vec());
            }

            let text = resp.text().await.unwrap_or_default();
            let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let code = parsed.get("code").and_then(Value::as_i64).unwrap_or(-1);
            let msg = parsed
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("非 JSON 错误响应");
            last_err = format!("code={code} msg={msg} (HTTP {status})");

            if is_token_error(code) && attempt == 0 {
                self.token.invalidate();
                continue;
            }
            break;
        }

        bail!("飞书图片下载失败：{last_err}")
    }

    /// 给消息加一个表情回应，返回 reaction_id（取消时要用）
    pub async fn add_reaction(&self, message_id: &str, emoji_type: &str) -> Result<String> {
        let data = self
            .post(
                &format!("/open-apis/im/v1/messages/{message_id}/reactions"),
                &json!({ "reaction_type": { "emoji_type": emoji_type } }),
            )
            .await?;

        Ok(data
            .get("reaction_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    /// 撤掉之前加的表情回应
    pub async fn remove_reaction(&self, message_id: &str, reaction_id: &str) -> Result<()> {
        self.request(
            reqwest::Method::DELETE,
            &format!("/open-apis/im/v1/messages/{message_id}/reactions/{reaction_id}"),
            None,
        )
        .await?;
        Ok(())
    }

    /// 全量替换卡片实体的内容（流式跑完后换成折叠面板用）
    pub async fn update_card(&self, card_id: &str, card: &Value, sequence: u32) -> Result<()> {
        let data = serde_json::to_string(card).context("序列化卡片结构失败")?;

        self.request(
            reqwest::Method::PUT,
            &format!("/open-apis/cardkit/v1/cards/{card_id}"),
            Some(&json!({
                "card": { "type": "card_json", "data": data },
                "sequence": sequence,
            })),
        )
        .await?;
        Ok(())
    }

    /// 查询机器人自身的 open_id —— 群聊里判断「有没有 @ 我」全靠它
    pub async fn get_bot_open_id(&self) -> Result<String> {
        // 这个接口的结果挂在顶层 bot 字段上，不在 data 里，故走 raw
        let raw = self
            .request_raw(reqwest::Method::GET, "/open-apis/bot/v3/info", None)
            .await?;

        raw.get("bot")
            .and_then(|b| b.get("open_id"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|s| !s.is_empty())
            .context("飞书未返回机器人 open_id")
    }

    /// 创建一张预分配卡片实体，返回 card_id。
    ///
    /// CardKit 的流式能力建立在「先建实体、再发引用」之上：卡片内容归 cardkit 管，
    /// 消息只持有一个 card_id，于是后续每次更新都不必重发消息。
    pub async fn create_card(&self, card: &Value) -> Result<String> {
        // data 与 im 消息的 content 一样是「JSON 的字符串形式」
        let data = serde_json::to_string(card).context("序列化卡片结构失败")?;

        let resp = self
            .post(
                "/open-apis/cardkit/v1/cards",
                &json!({ "type": "card_json", "data": data }),
            )
            .await?;

        resp.get("card_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|s| !s.is_empty())
            .context("飞书未返回 card_id")
    }

    /// 把已创建的卡片实体发到会话，返回 message_id
    pub async fn send_card(&self, chat_id: &str, card_id: &str) -> Result<String> {
        let content = card_entity_content(card_id)?;
        self.send_message(&Target::Chat(chat_id.to_string()), "interactive", &content)
            .await
    }

    /// 把已创建的卡片实体作为对指定消息的回复发送，返回 message_id
    pub async fn reply_card(&self, message_id: &str, card_id: &str) -> Result<String> {
        let content = card_entity_content(card_id)?;
        self.reply_message(message_id, "interactive", &content).await
    }

    /// 流式更新卡片中某个元素的内容（覆盖语义，传的是累积全文而非增量）。
    ///
    /// sequence 必须严格递增 —— 飞书据此丢弃乱序到达的旧内容，
    /// 否则网络抖动会让卡片上的文字凭空「倒退」。
    pub async fn update_card_element(
        &self,
        card_id: &str,
        element_id: &str,
        content: &str,
        sequence: u32,
    ) -> Result<()> {
        // 注意是 PUT 而非 POST —— CardKit 这几个端点的动词并不统一
        self.request(
            reqwest::Method::PUT,
            &format!("/open-apis/cardkit/v1/cards/{card_id}/elements/{element_id}/content"),
            Some(&json!({ "content": content, "sequence": sequence })),
        )
        .await?;
        Ok(())
    }

    /// 关闭流式态。不调用的话卡片会一直显示加载动画，看起来像永远没跑完。
    pub async fn finish_card_streaming(&self, card_id: &str, sequence: u32) -> Result<()> {
        let settings = serde_json::to_string(&json!({
            "config": { "streaming_mode": false },
        }))
        .context("序列化卡片配置失败")?;

        // 这个端点是 PATCH
        self.request(
            reqwest::Method::PATCH,
            &format!("/open-apis/cardkit/v1/cards/{card_id}/settings"),
            Some(&json!({ "settings": settings, "sequence": sequence })),
        )
        .await?;
        Ok(())
    }

    /// POST 一个 JSON 请求，返回 data 字段
    async fn post(&self, path: &str, body: &Value) -> Result<Value> {
        self.request(reqwest::Method::POST, path, Some(body)).await
    }

    /// 返回响应的 data 字段
    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        let raw = self.request_raw(method, path, body).await?;
        Ok(raw.get("data").cloned().unwrap_or(Value::Null))
    }

    /// 返回完整响应体（少数接口把结果挂在 data 之外）
    async fn request_raw(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        let url = format!("{}{}", self.base_url, path);
        let mut last_err = String::new();

        // 最多两轮：第一轮失败若是 token 问题，刷新后再来一次
        for attempt in 0..2 {
            self.check_authorization()?;
            let token = self.token.get().await.context(NotAttempted)?;
            let mut req = self
                .http
                .request(method.clone(), &url)
                .bearer_auth(&token)
                .header("Content-Type", "application/json; charset=utf-8");
            if let Some(b) = body {
                req = req.json(b);
            }

            self.check_authorization()?;
            let resp = req
                .send()
                .await
                .with_context(|| format!("请求飞书接口失败: {path}"))?;
            let status = resp.status();
            let text = resp
                .text()
                .await
                .with_context(|| format!("读取飞书响应失败: {path}"))?;

            let parsed: Value = serde_json::from_str(&text)
                .with_context(|| format!("飞书响应不是合法 JSON: {path} -> {text}"))?;
            let code = parsed.get("code").and_then(Value::as_i64).unwrap_or(-1);

            if status.is_success() && code == 0 {
                return Ok(parsed);
            }
            if code <= 0
                || code == 230049
                || status == StatusCode::REQUEST_TIMEOUT
                || !(status.is_success() || status.is_client_error())
            {
                bail!("飞书接口 {path} 未收到明确回执（HTTP {status}，业务码 {code}）");
            }

            let msg = parsed
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("未知错误");
            last_err = format!("code={code} msg={msg} (HTTP {status})");

            if is_token_error(code) && attempt == 0 {
                self.token.invalidate();
                continue;
            }
            break;
        }

        Err(Rejected(format!("飞书接口 {path} 调用失败：{last_err}")).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::timeout;

    async fn read_request(listener: &TcpListener) -> (TcpStream, String, Vec<u8>) {
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut headers = String::new();
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            headers.push_str(&line);
        }
        let length = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find_map(|(key, value)| {
                key.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap_or(0);
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await.unwrap();
        (reader.into_inner(), headers, body)
    }

    async fn respond(mut socket: TcpStream, body: Value) {
        let body = body.to_string();
        socket.write_all(format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        ).as_bytes()).await.unwrap();
    }

    #[tokio::test]
    async fn reply_fallback_requires_rejection_and_a_valid_final_receipt() {
        use crate::channel::{delivery::Unconfirmed, FeishuHandle};
        for first in [
            json!({"code": 0, "data":{"message_id":" "}}),
            json!({"code":230049}),
            json!({"code":230001}),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let http = reqwest::Client::builder().no_proxy().build().unwrap();
            let token = Arc::new(TokenProvider::new(http.clone(), &base, "test", "test"));
            let handle = FeishuHandle::new();
            handle.set(FeishuApi::new(http, &base, token));
            let service = async {
                let (socket, _, _) = read_request(&listener).await;
                respond(socket, json!({"code":0,"tenant_access_token":"token"})).await;
                let (socket, request, _) = read_request(&listener).await;
                assert!(request.starts_with("POST /open-apis/im/v1/messages/om_source/reply "));
                let rejected = first["code"] == 230001;
                respond(socket, first).await;
                if rejected {
                    let (socket, _, body) = read_request(&listener).await;
                    assert_eq!(
                        serde_json::from_slice::<Value>(&body).unwrap()["msg_type"],
                        "text"
                    );
                    respond(socket, json!({"code":0,"data":{}})).await;
                }
            };
            let (result, ()) = timeout(Duration::from_secs(5), async {
                tokio::join!(handle.send_reply("om_source", "正文"), service)
            })
            .await
            .unwrap();
            assert!(result.unwrap_err().is::<Unconfirmed>());
            assert!(handle.last_success().is_none());
            assert!(timeout(Duration::from_millis(25), listener.accept())
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn attachment_uses_official_multipart_and_native_reply() {
        for (kind, path, msg_type, key, name, mime, acknowledge, proactive) in [
            (
                DesktopAttachmentKind::File,
                "files",
                "file",
                "file_key",
                "report.txt",
                "text/plain",
                true,
                None,
            ),
            (
                DesktopAttachmentKind::Image,
                "images",
                "image",
                "image_key",
                "photo.png",
                "image/png",
                false,
                None,
            ),
            (
                DesktopAttachmentKind::Image,
                "images",
                "image",
                "image_key",
                "photo.png",
                "image/png",
                true,
                Some("ou_confirmed"),
            ),
            (
                DesktopAttachmentKind::File,
                "files",
                "file",
                "file_key",
                "report.txt",
                "text/plain",
                true,
                Some("oc_target"),
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let http = reqwest::Client::new();
            let token = Arc::new(TokenProvider::new(http.clone(), &base, "test", "test"));
            let api = FeishuApi::new(http, &base, token);
            let file = DesktopAttachment {
                id: "committed-attachment".into(),
                name: name.into(),
                mime: mime.into(),
                kind,
                size: 7,
                caption: None,
            };
            let service =
                async {
                    let (socket, headers, _) = read_request(&listener).await;
                    assert!(headers
                        .starts_with("POST /open-apis/auth/v3/tenant_access_token/internal "));
                    respond(
                        socket,
                        json!({"code": 0, "tenant_access_token": "test-token"}),
                    )
                    .await;

                    let (socket, headers, data) = read_request(&listener).await;
                    assert!(headers.starts_with(&format!("POST /open-apis/im/v1/{path} ")));
                    let headers = headers.to_ascii_lowercase();
                    assert!(headers.contains("content-type: multipart/form-data; boundary="));
                    assert!(headers.contains("authorization: bearer test-token"));
                    let body = String::from_utf8(data).unwrap();
                    assert!(body.contains(&format!("name=\"{msg_type}\"; filename=\"{name}\"")));
                    assert!(body.contains("\r\n\r\npayload\r\n"));
                    match kind {
                        DesktopAttachmentKind::Image => {
                            assert!(body.contains("name=\"image_type\"\r\n\r\nmessage\r\n"))
                        }
                        DesktopAttachmentKind::File => {
                            assert!(body.contains("name=\"file_type\"\r\n\r\nstream\r\n"));
                            assert!(body.contains("name=\"file_name\"\r\n\r\nreport.txt\r\n"));
                        }
                    }
                    respond(
                        socket,
                        json!({"code": 0, "data": { (key): "resource-key" }}),
                    )
                    .await;

                    let (socket, headers, data) = read_request(&listener).await;
                    let reply: Value = serde_json::from_slice(&data).unwrap();
                    assert_eq!(reply["msg_type"], msg_type);
                    if let Some(id) = proactive {
                        let id_type = if id.starts_with("ou_") {
                            "open_id"
                        } else {
                            "chat_id"
                        };
                        assert!(headers.starts_with(&format!(
                            "POST /open-apis/im/v1/messages?receive_id_type={id_type} "
                        )));
                        assert_eq!(reply["receive_id"], id);
                        let digest = hex::encode(Sha256::digest(b"payload"));
                        assert_eq!(
                            reply["uuid"],
                            attachment_uuid(
                                &format!("run-test:{id_type}:{id}"),
                                &format!("{name}:{digest}")
                            )
                        );
                    } else {
                        assert!(headers
                            .starts_with("POST /open-apis/im/v1/messages/om_original/reply "));
                        assert!(reply.get("receive_id").is_none());
                        assert_eq!(reply["uuid"], attachment_uuid("om_original", &file.id));
                    }
                    let content: Value =
                        serde_json::from_str(reply["content"].as_str().unwrap()).unwrap();
                    assert_eq!(content, json!({(key): "resource-key"}));
                    if acknowledge {
                        respond(
                            socket,
                            json!({"code": 0, "data": {"message_id": "om_reply"}}),
                        )
                        .await;
                    }
                    // 否则关闭连接不返回任何回执；客户端不能再提交一次 reply。
                };
            let (outcome, _) = timeout(Duration::from_secs(5), async {
                tokio::join!(
                    async {
                        if let Some(id) = proactive {
                            let target = if id.starts_with("ou_") {
                                Target::User(id.into())
                            } else {
                                Target::Chat(id.into())
                            };
                            api.send_to_attachment(
                                &target,
                                None,
                                "run-test",
                                &file,
                                b"payload".to_vec(),
                            )
                            .await
                        } else {
                            api.reply_attachment("om_original", &file, b"payload".to_vec())
                                .await
                        }
                    },
                    service
                )
            })
            .await
            .unwrap();
            assert_eq!(
                outcome,
                if acknowledge {
                    Outcome::Sent
                } else {
                    Outcome::Unknown
                }
            );
        }
    }

    #[tokio::test]
    async fn quoted_message_must_belong_to_explicit_target_chat() {
        for matches in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let http = reqwest::Client::builder().no_proxy().build().unwrap();
            let api = FeishuApi::new(
                http.clone(),
                &base,
                Arc::new(TokenProvider::new(http, &base, "test", "test")),
            );
            let target = Target::Chat("oc_target".into());
            let service = async {
                let (socket, _, _) = read_request(&listener).await;
                respond(socket, json!({"code":0,"tenant_access_token":"token"})).await;
                let (socket, headers, _) = read_request(&listener).await;
                assert!(headers.starts_with("GET /open-apis/im/v1/messages/om_quote "));
                respond(socket, json!({"code":0,"data":{"items":[{"chat_id":if matches {"oc_target"} else {"oc_other"}}]}})).await;
            };
            let (result, _) = timeout(Duration::from_secs(5), async {
                tokio::join!(api.validate_reply_target(&target, "om_quote"), service)
            })
            .await
            .unwrap();
            assert_eq!(result.is_ok(), matches);
            assert!(api
                .validate_reply_target(&Target::User("ou_owner".into()), "om_quote")
                .await
                .is_err());
        }
    }

    #[test]
    fn receipt_distinguishes_platform_rejection_from_missing_ack() {
        let check = |status, body| attachment_receipt(status, &body, "message_id");
        assert_eq!(
            check(StatusCode::BAD_REQUEST, json!({"code": 230027})),
            Err(Outcome::Failed)
        );
        assert_eq!(
            check(StatusCode::OK, json!({"code": 230027})),
            Err(Outcome::Failed)
        );
        assert_eq!(
            check(StatusCode::BAD_REQUEST, json!({"code": 230049})),
            Err(Outcome::Unknown)
        );
        assert_eq!(
            check(StatusCode::BAD_GATEWAY, json!({"code": 230027})),
            Err(Outcome::Unknown)
        );
        assert_eq!(
            check(StatusCode::OK, json!({"code": 0})),
            Err(Outcome::Unknown)
        );
        assert_eq!(
            check(
                StatusCode::OK,
                json!({"code": 0, "data": {"message_id": " "}})
            ),
            Err(Outcome::Unknown)
        );
        assert_eq!(
            check(StatusCode::OK, json!({"data": {"message_id": "om_reply"}})),
            Err(Outcome::Unknown)
        );
    }

    #[test]
    fn reply_uuid_fits_limit_and_is_scoped_to_attachment_and_anchor() {
        let uuid = attachment_uuid("om_original", "file-a");
        assert!(uuid.len() <= 50);
        assert_eq!(uuid, attachment_uuid("om_original", "file-a"));
        assert_ne!(uuid, attachment_uuid("om_original", "file-b"));
        assert_ne!(uuid, attachment_uuid("om_other", "file-a"));
    }

    #[test]
    fn 常见发送错误码有可操作提示() {
        let err = "飞书接口 /open-apis/im/v1/messages 调用失败：code=230013 msg=user not in scope (HTTP 400)";
        let hint = error_hint(err).expect("应命中 230013");
        assert!(hint.contains("可用范围"));
    }

    #[test]
    fn 未知错误码不猜测() {
        assert!(error_hint("code=230099 msg=whatever").is_none());
        assert!(error_hint("请求超时").is_none());
    }

    #[test]
    fn 卡片与纯文本使用同一目标类型() {
        let user = Target::User("ou_x".into());
        assert_eq!(user.id_type(), "open_id");
        assert_eq!(user.id(), "ou_x");
        let chat = Target::Chat("oc_x".into());
        assert_eq!(chat.id_type(), "chat_id");
    }
}
