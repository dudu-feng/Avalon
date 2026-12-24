// QQ 官方机器人 REST 封装
//
// 获取网关、发文本、C2C 流式帧、下载图片及单聊/群聊附件发送。
//
// QQ 的错误响应可能是 HTTP 200 + 业务 code，也可能直接非 2xx，两条路径都要检查。
// request_raw 在 token 失效时重试一次；post_once 用于消息和附件，不自动重试。

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use reqwest::StatusCode;
use serde_json::{json, Value};

use crate::file::{DesktopAttachment, DesktopAttachmentKind};

use super::proto::{ChatType, Target};
use super::token::TokenProvider;

/// 单张图片下载上限，与飞书一致
const MAX_DOWNLOAD: u64 = 32 * 1024 * 1024;
/// 图片下载超时
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// 官方 Node SDK 对 >=5 MiB 本地媒体改走分块；本接口只实现小文件 file_data 直传。
const DIRECT_UPLOAD_LIMIT: u64 = 5 * 1024 * 1024;

/// Failed 表示消息未发送或已明确拒绝；Unknown 表示发送已尝试但无可靠回执，不可重试。
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum AttachmentError {
    #[error("{0}")]
    Failed(&'static str),
    #[error("QQ 附件发送未收到可靠回执，不可重试")]
    Unknown,
}

#[derive(Debug, thiserror::Error)]
#[error("QQ 正文发送未发起")]
pub(crate) struct NotAttempted;
#[derive(Debug, thiserror::Error)]
#[error("QQ 拒绝正文（HTTP {status}，业务码 {code}）")]
pub(crate) struct Rejected {
    status: StatusCode,
    code: i64,
}

/// QQ 的 token 失效错误码。不同版本用不同数字，宁多勿漏
fn is_token_error(status: reqwest::StatusCode, code: i64) -> bool {
    status == reqwest::StatusCode::UNAUTHORIZED || matches!(code, 11244 | 11245)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PostError {
    NotAttempted,
    Rejected { status: StatusCode, code: i64 },
    Unconfirmed,
}

pub(super) struct UploadedImage {
    file_info: String,
    expires_at: Option<Instant>,
}

impl UploadedImage {
    pub(super) fn send_deadline(&self, reply_deadline: Instant) -> Instant {
        self.expires_at
            .map_or(reply_deadline, |expiry| expiry.min(reply_deadline))
    }
}

#[derive(Clone)]
pub struct QqApi {
    http: reqwest::Client,
    /// 媒体内容不可被重定向；被动发送的请求不可由 HTTP client 自动重试。
    single_attempt: Option<reqwest::Client>,
    base_url: String,
    token: Arc<TokenProvider>,
    authorization: crate::channel::common::lifecycle::Authorization,
}

impl QqApi {
    pub fn new(http: reqwest::Client, base_url: &str, token: Arc<TokenProvider>) -> Self {
        let single_attempt = reqwest::Client::builder()
            .timeout(DOWNLOAD_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .ok();

        Self {
            http,
            single_attempt,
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

    /// 取当前 access_token。WebSocket Identify/Resume 需要明文 token
    pub async fn token(&self) -> Result<String> {
        self.token.get().await
    }

    /// 获取 WebSocket 网关地址。
    ///
    /// 官方文档同时出现 `/gateway` 与 `/gateway/bot` 两种路径，不同账号权限下
    /// 可用的那个不一样：先试前者，失败再试后者。
    pub async fn get_gateway(&self) -> Result<String> {
        let first = self
            .request_raw(reqwest::Method::GET, "/gateway", None)
            .await;
        let raw = match first {
            Ok(v) if gateway_url(&v).is_some() => v,
            Ok(_) => self
                .request_raw(reqwest::Method::GET, "/gateway/bot", None)
                .await
                .context("QQ 网关接口未返回 url")?,
            Err(first_err) => self
                .request_raw(reqwest::Method::GET, "/gateway/bot", None)
                .await
                .with_context(|| format!("QQ 网关接口调用失败：{first_err:#}"))?,
        };

        gateway_url(&raw).context("QQ 网关接口未返回 url")
    }

    /// 主动消息没有可去重的回复序号。只有明确拒绝时才能换格式发送。
    pub async fn send_text(
        &self,
        target: &Target,
        text: &str,
        msg_id: &str,
        msg_seq: u32,
        quote_message_id: Option<&str>,
    ) -> Result<String> {
        let path = message_path(target);
        let deadline = Instant::now() + DOWNLOAD_TIMEOUT;
        let markdown = markdown_body(text, msg_id, msg_seq, quote_message_id);
        let mut response = self.post_once(&path, &markdown, deadline).await;
        // post_once 已使失效的 token 作废，明确鉴权拒绝后允许重新取一次。
        if matches!(response, Err(PostError::Rejected { status, code }) if is_token_error(status, code))
        {
            response = self.post_once(&path, &markdown, deadline).await;
        }
        if matches!(response, Err(PostError::Rejected {status, code})
            if !is_token_error(status, code) && status != StatusCode::TOO_MANY_REQUESTS)
        {
            response = self
                .post_once(
                    &path,
                    &plain_body(text, msg_id, msg_seq, quote_message_id),
                    deadline,
                )
                .await;
        }
        match response.and_then(|data| receipt_id(&data).map(str::to_owned)) {
            Ok(id) => Ok(id),
            Err(PostError::Unconfirmed) => Err(crate::channel::delivery::Unconfirmed.into()),
            Err(PostError::NotAttempted) => {
                self.check_authorization()?;
                Err(NotAttempted.into())
            }
            Err(PostError::Rejected { status, code }) => Err(Rejected { status, code }.into()),
        }
    }

    /// 只在收到明确拒绝后降级；无回执时不能重发。
    pub(super) async fn passive_text(
        &self,
        target: &Target,
        text: &str,
        msg_id: &str,
        seq: u32,
        deadline: Instant,
    ) -> Result<(), PostError> {
        let path = message_path(target);
        let response = match self
            .post_once(&path, &markdown_body(text, msg_id, seq, None), deadline)
            .await
        {
            Err(PostError::Rejected { .. }) => {
                self.post_once(&path, &plain_body(text, msg_id, seq, None), deadline)
                    .await
            }
            result => result,
        }?;
        receipt_id(&response).map(|_| ())
    }

    /// 首帧需要 stream_msg_id；续帧/结束帧只需成功响应。
    pub(super) async fn stream_c2c(
        &self,
        user_openid: &str,
        body: &Value,
        deadline: Instant,
    ) -> Result<Value, PostError> {
        self.post_once(
            &format!("/v2/users/{user_openid}/stream_messages"),
            body,
            deadline,
        )
        .await
    }

    /// 主动向指定单聊/群聊发送本地附件；引用使用 REFIDX msg_idx，不作为被动 msg_id。
    ///
    /// 官方 qqbot-nodejs 的 media.ts 使用 file_data 直传；bot-docs 的 rich-media.md
    /// 限定 PNG/JPEG、MP4、SILK，并仍标注 file_type=4 暂不开放，故不发送普通文件。
    /// 仅上传一次并发送一次；无最终消息回执返回 Unknown，调用方不可自动重试。
    pub(crate) async fn send_attachment(
        &self,
        target: &Target,
        file: &DesktopAttachment,
        bytes: Vec<u8>,
        quote_msg_idx: Option<&str>,
    ) -> Result<String, AttachmentError> {
        let file_type = attachment_file_type(file, &bytes)?;
        if target.chat_id.is_empty()
            || target.chat_id.len() > 256
            || !target
                .chat_id
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-'))
        {
            return Err(AttachmentError::Failed("QQ 附件目标 openid 非法"));
        }
        let deadline = Instant::now() + DOWNLOAD_TIMEOUT * 2;
        let upload = self
            .upload_media(target, file_type, &bytes, deadline)
            .await
            // srv_send_msg=false，上传即使无回执也没有发送消息。
            .map_err(|_| AttachmentError::Failed("QQ 附件上传失败，未发送消息"))?;
        let mut body = json!({
            "msg_type": 7,
            "content": " ",
            "media": { "file_info": upload.file_info },
        });
        attach_reply(&mut body, "", 0, quote_msg_idx);
        let data = self
            .post_once(&message_path(target), &body, upload.send_deadline(deadline))
            .await
            .map_err(|error| match error {
                PostError::Unconfirmed => AttachmentError::Unknown,
                PostError::NotAttempted => AttachmentError::Failed("QQ 附件发送未发起"),
                PostError::Rejected { .. } => AttachmentError::Failed("QQ 附件发送被平台拒绝"),
            })?;
        receipt_id(&data)
            .map(str::to_owned)
            .map_err(|_| AttachmentError::Unknown)
    }

    /// 腾讯 qqbot-nodejs 的小文件直传协议。只提交字节，不提交 URL，也不让上传隐式发消息。
    pub(super) async fn upload_c2c_image(
        &self,
        openid: &str,
        bytes: &[u8],
        deadline: Instant,
    ) -> Result<UploadedImage, PostError> {
        self.upload_media(&Target::new(ChatType::C2c, openid), 1, bytes, deadline)
            .await
    }

    async fn upload_media(
        &self,
        target: &Target,
        file_type: u8,
        bytes: &[u8],
        deadline: Instant,
    ) -> Result<UploadedImage, PostError> {
        let started = Instant::now();
        let path = match target.chat_type {
            ChatType::C2c => format!("/v2/users/{}/files", target.chat_id),
            ChatType::Group => format!("/v2/groups/{}/files", target.chat_id),
        };
        let mut body = image_body(bytes);
        body["file_type"] = json!(file_type);
        let data = self.post_once(&path, &body, deadline).await?;
        let file_info = nonempty_string(&data, "file_info").ok_or(PostError::Unconfirmed)?;
        let ttl = data
            .get("ttl")
            .and_then(Value::as_u64)
            .ok_or(PostError::Unconfirmed)?;
        let expires_at = if ttl == 0 {
            None
        } else {
            Some(
                started
                    .checked_add(Duration::from_secs(ttl))
                    .ok_or(PostError::Unconfirmed)?,
            )
        };
        Ok(UploadedImage {
            file_info: file_info.to_owned(),
            expires_at,
        })
    }

    pub(super) async fn send_c2c_image(
        &self,
        openid: &str,
        msg_id: &str,
        seq: u32,
        upload: &UploadedImage,
        deadline: Instant,
    ) -> Result<(), PostError> {
        if msg_id.trim().is_empty() || seq == 0 {
            return Err(PostError::NotAttempted);
        }
        let data = self
            .post_once(
                &format!("/v2/users/{openid}/messages"),
                &media_body(msg_id, seq, &upload.file_info),
                upload.send_deadline(deadline),
            )
            .await?;
        receipt_id(&data).map(|_| ())
    }

    /// 单次请求，且不记录正文、附件、地址、令牌或远端返回的字符串。
    async fn post_once(
        &self,
        path: &str,
        body: &Value,
        deadline: Instant,
    ) -> Result<Value, PostError> {
        let http = self
            .single_attempt
            .as_ref()
            .ok_or(PostError::NotAttempted)?;
        self.check_authorization()
            .map_err(|_| PostError::NotAttempted)?;
        let remaining = time_left(deadline)?;
        let token = tokio::time::timeout(remaining, self.token.get())
            .await
            .map_err(|_| PostError::NotAttempted)?
            .map_err(|_| PostError::NotAttempted)?;
        self.check_authorization()
            .map_err(|_| PostError::NotAttempted)?;
        let response = http
            .post(format!("{}{path}", self.base_url))
            .header("Authorization", format!("QQBot {token}"))
            .timeout(time_left(deadline)?.min(DOWNLOAD_TIMEOUT))
            .json(body)
            .send()
            .await
            .map_err(|error| {
                if error.is_builder() {
                    PostError::NotAttempted
                } else {
                    PostError::Unconfirmed
                }
            })?;
        let status = response.status();
        let parsed = response.json::<Value>().await.ok();
        let code = parsed
            .as_ref()
            .and_then(|v| v.get("code"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if is_token_error(status, code) {
            // 下次逻辑发送重新取 token；不自动重试本次请求。
            self.token.invalidate();
        }
        classify_response(status, parsed)
    }

    /// 下载 QQ 图片附件。
    ///
    /// URL 来自外部事件，按不可信输入处理：只允许 https、只允许腾讯媒体域名、
    /// 禁止重定向、限制大小。日志与错误信息里不出现带签名的完整 URL。
    pub async fn download_image(&self, url: &str) -> Result<Vec<u8>> {
        let parsed = url::Url::parse(url).context("图片 URL 格式非法")?;
        let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();

        if parsed.scheme() != "https" {
            bail!("QQ 图片只允许 https，收到 {}://{host}", parsed.scheme());
        }
        if !is_allowed_media_host(&host) {
            bail!("QQ 图片域名不在白名单内: {host}");
        }

        self.check_authorization()?;
        let resp = self
            .single_attempt
            .as_ref()
            .context("无法创建无重定向的 QQ HTTP client")?
            .get(parsed)
            .send()
            .await
            .with_context(|| format!("下载 QQ 图片失败: {host}"))?;

        let status = resp.status();
        if !status.is_success() {
            bail!("下载 QQ 图片失败: HTTP {status}（{host}）");
        }
        if resp.url().host_str().map(|h| h.to_ascii_lowercase()) != Some(host.clone()) {
            bail!("QQ 图片下载被重定向到非原主机，已拒绝");
        }
        if let Some(len) = resp.content_length() {
            if len > MAX_DOWNLOAD {
                bail!("QQ 图片超过上限 {} MB", MAX_DOWNLOAD / 1024 / 1024);
            }
        }

        let bytes = resp
            .bytes()
            .await
            .with_context(|| format!("读取 QQ 图片响应失败: {host}"))?;
        if bytes.is_empty() {
            bail!("QQ 返回空图片（{host}）");
        }
        if bytes.len() as u64 > MAX_DOWNLOAD {
            bail!("QQ 图片超过上限 {} MB", MAX_DOWNLOAD / 1024 / 1024);
        }
        Ok(bytes.to_vec())
    }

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
            let token = self.token.get().await?;
            self.check_authorization()?;
            let mut req = self
                .http
                .request(method.clone(), &url)
                .header("Authorization", format!("QQBot {token}"))
                .header("Content-Type", "application/json; charset=utf-8");
            if let Some(b) = body {
                req = req.json(b);
            }

            let resp = req
                .send()
                .await
                .with_context(|| format!("请求 QQ 接口失败: {path}"))?;
            let status = resp.status();
            let text = resp
                .text()
                .await
                .with_context(|| format!("读取 QQ 响应失败: {path}"))?;

            // 部分错误返回空 body（如 401），不能强制按 JSON 解析
            let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let code = parsed.get("code").and_then(Value::as_i64).unwrap_or(0);

            if status.is_success() && code == 0 {
                return Ok(parsed);
            }

            let msg = parsed
                .get("message")
                .or_else(|| parsed.get("msg"))
                .and_then(Value::as_str)
                .unwrap_or("未知错误");
            last_err = format!("code={code} msg={msg} (HTTP {status})");

            if is_token_error(status, code) && attempt == 0 {
                self.token.invalidate();
                continue;
            }
            break;
        }

        bail!("QQ 接口 {path} 调用失败：{last_err}")
    }
}

/// 供调用方在发送正文之前预检整批附件；本函数不访问网络。
pub(crate) fn validate_attachment(
    file: &DesktopAttachment,
    bytes: &[u8],
) -> Result<(), AttachmentError> {
    attachment_file_type(file, bytes).map(|_| ())
}

fn attachment_file_type(file: &DesktopAttachment, bytes: &[u8]) -> Result<u8, AttachmentError> {
    if file.size != bytes.len() as u64 || !(1..DIRECT_UPLOAD_LIMIT).contains(&file.size) {
        return Err(AttachmentError::Failed(
            "QQ 附件大小须与字节一致，且大于 0、小于 5 MiB",
        ));
    }
    let detected = infer::get(bytes);
    let matches_mime = detected.is_some_and(|format| format.mime_type() == file.mime);
    match (file.kind, file.mime.as_str()) {
        (DesktopAttachmentKind::Image, "image/png" | "image/jpeg") if matches_mime => Ok(1),
        (DesktopAttachmentKind::File, "video/mp4") if matches_mime => Ok(2),
        (DesktopAttachmentKind::File, "audio/silk" | "audio/x-silk") => {
            // QQ SILK 可带腾讯的 0x02 前缀；不把 MP3/WAV 等音频冒充 SILK，也不转码。
            let silk = bytes.strip_prefix(&[0x02]).unwrap_or(bytes);
            if silk.starts_with(b"#!SILK_V3") && silk.len() > b"#!SILK_V3".len() {
                Ok(3)
            } else {
                Err(AttachmentError::Failed("QQ 语音附件须为 SILK 格式"))
            }
        }
        (DesktopAttachmentKind::File, mime)
            if !mime.starts_with("video/") && !mime.starts_with("audio/") =>
        {
            Err(AttachmentError::Failed(
                "QQ 官方 file_type=4 普通文件能力尚未确认开放，不能发送该附件",
            ))
        }
        _ => Err(AttachmentError::Failed(
            "QQ 附件仅支持格式与 MIME 一致的 PNG/JPEG、MP4 视频或 SILK 语音",
        )),
    }
}

fn time_left(deadline: Instant) -> Result<Duration, PostError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        Err(PostError::NotAttempted)
    } else {
        Ok(remaining)
    }
}

fn classify_response(status: StatusCode, parsed: Option<Value>) -> Result<Value, PostError> {
    let code = parsed.as_ref().and_then(|v| v.get("code"));
    let business_error = code.and_then(Value::as_i64).filter(|code| *code != 0);
    if (status.is_client_error() && status != StatusCode::REQUEST_TIMEOUT)
        || (status.is_success() && business_error.is_some())
    {
        return Err(PostError::Rejected {
            status,
            code: business_error.unwrap_or(0),
        });
    }
    if status.is_success() && (code.is_none() || code.and_then(Value::as_i64) == Some(0)) {
        if let Some(data) = parsed.filter(Value::is_object) {
            return Ok(data);
        }
    }
    Err(PostError::Unconfirmed)
}

fn nonempty_string<'a>(data: &'a Value, field: &str) -> Option<&'a str> {
    data.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

pub(super) fn receipt_id(data: &Value) -> Result<&str, PostError> {
    nonempty_string(data, "id").ok_or(PostError::Unconfirmed)
}

fn image_body(bytes: &[u8]) -> Value {
    json!({"file_type": 1, "file_data": STANDARD.encode(bytes), "srv_send_msg": false})
}

fn media_body(msg_id: &str, seq: u32, file_info: &str) -> Value {
    json!({"msg_type": 7, "content": " ", "media": {"file_info": file_info},
        "msg_id": msg_id, "msg_seq": seq})
}

fn gateway_url(raw: &Value) -> Option<String> {
    raw.get("url")
        .or_else(|| raw.pointer("/data/url"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.is_empty())
}

/// Markdown 消息体。填了 markdown 后顶层 content 必须为空
fn markdown_body(text: &str, msg_id: &str, msg_seq: u32, quote_message_id: Option<&str>) -> Value {
    let mut body = json!({
        "msg_type": 2,
        "markdown": { "content": text },
    });
    attach_reply(&mut body, msg_id, msg_seq, quote_message_id);
    body
}

fn plain_body(text: &str, msg_id: &str, msg_seq: u32, quote_message_id: Option<&str>) -> Value {
    let mut body = json!({
        "msg_type": 0,
        "content": text,
    });
    attach_reply(&mut body, msg_id, msg_seq, quote_message_id);
    body
}

/// 被动回复带 msg_id；主动消息 msg_id 为空。
///
/// 引用气泡是另一回事：`message_reference.message_id` 要的是入站事件
/// `message_scene.ext` 里的 `msg_idx`（REFIDX_ 开头），不是 message.id
/// （ROBOT1.0_ 开头）。调用方传什么就原样带上，平台不支持时由服务端拒绝。
fn attach_reply(body: &mut Value, msg_id: &str, msg_seq: u32, quote_message_id: Option<&str>) {
    if !msg_id.is_empty() {
        body["msg_id"] = Value::String(msg_id.to_string());
        body["msg_seq"] = Value::Number(msg_seq.into());
    }
    if let Some(quote) = quote_message_id.map(str::trim).filter(|s| !s.is_empty()) {
        body["message_reference"] = json!({ "message_id": quote });
    }
}

fn message_path(target: &Target) -> String {
    match target.chat_type {
        ChatType::Group => format!("/v2/groups/{}/messages", target.chat_id),
        ChatType::C2c => format!("/v2/users/{}/messages", target.chat_id),
    }
}

/// 腾讯媒体域名白名单。按后缀匹配，避免把 evi lqq.com.cn 之类的伪装域名放进来
fn is_allowed_media_host(host: &str) -> bool {
    const SUFFIXES: &[&str] = &["qpic.cn", "qq.com.cn", "qq.com"];
    SUFFIXES
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::timeout;

    async fn mock_api() -> (QqApi, TcpListener) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let token = Arc::new(TokenProvider::new(
            http.clone(),
            &format!("{base}/token"),
            "app",
            "secret",
        ));
        let mut api = QqApi::new(http, &base, token);
        api.single_attempt = Some(
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .build()
                .unwrap(),
        );
        (api, listener)
    }

    async fn read_request(listener: &TcpListener) -> (TcpStream, String, Value) {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        let mut request = String::new();
        stream.read_line(&mut request).await.unwrap();
        let mut len = None;
        loop {
            let mut header = String::new();
            assert_ne!(stream.read_line(&mut header).await.unwrap(), 0);
            if header == "\r\n" {
                break;
            }
            if let Some((key, value)) = header.split_once(':') {
                if key.eq_ignore_ascii_case("content-length") {
                    len = Some(value.trim().parse::<usize>().unwrap());
                }
            }
        }
        let mut body = vec![0; len.unwrap()];
        stream.read_exact(&mut body).await.unwrap();
        (
            stream.into_inner(),
            request,
            serde_json::from_slice(&body).unwrap(),
        )
    }

    async fn respond(mut socket: TcpStream, status: u16, body: Value) {
        let body = body.to_string();
        socket
            .write_all(
                format!(
                    "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    }

    async fn serve_token(listener: &TcpListener) {
        let (socket, request, body) = read_request(listener).await;
        assert!(request.starts_with("POST /token "));
        assert_eq!(body, json!({"appId": "app", "clientSecret": "secret"}));
        respond(socket, 200, json!({"access_token": "test-token"})).await;
    }

    fn attachment(mime: &str, bytes: &[u8]) -> DesktopAttachment {
        DesktopAttachment {
            id: "local-file".into(),
            name: "local-media".into(),
            mime: mime.into(),
            size: bytes.len() as u64,
            kind: if mime.starts_with("image/") {
                DesktopAttachmentKind::Image
            } else {
                DesktopAttachmentKind::File
            },
            caption: None,
        }
    }

    #[tokio::test]
    async fn proactive_text_only_retries_explicit_rejection() {
        for response in [
            None,
            Some((200, json!({}))),
            Some((200, json!({"id":" "}))),
            Some((502, json!({}))),
            Some((400, json!({"code": 1}))),
        ] {
            let (api, listener) = mock_api().await;
            let target = Target::new(ChatType::C2c, "U1");
            let rejected = matches!(response, Some((400, _)));
            let service = async {
                serve_token(&listener).await;
                let (socket, _, body) = read_request(&listener).await;
                assert_eq!(body["msg_type"], 2);
                if let Some((status, data)) = response {
                    respond(socket, status, data).await;
                } else {
                    drop(socket);
                }
                if rejected {
                    let (socket, _, body) = read_request(&listener).await;
                    assert_eq!(body["msg_type"], 0);
                    assert_eq!(body["message_reference"]["message_id"], "REFIDX_quote");
                    respond(socket, 200, json!({"id":"sent"})).await;
                }
            };
            let (result, ()) = timeout(Duration::from_secs(5), async {
                tokio::join!(
                    api.send_text(&target, "正文", "", 0, Some("REFIDX_quote")),
                    service
                )
            })
            .await
            .unwrap();
            if rejected {
                assert_eq!(result.unwrap(), "sent");
            } else {
                assert!(result
                    .unwrap_err()
                    .is::<crate::channel::delivery::Unconfirmed>());
            }
            assert!(timeout(Duration::from_millis(25), listener.accept())
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn legacy_owner_notification_ignores_destination_aliases() {
        use crate::channel::{contact::ContactStore, QqHandle};
        use crate::tool::{registry::ToolSet, ToolContext, ToolRegistry};
        let (api, listener) = mock_api().await;
        let path =
            std::env::temp_dir().join(format!("avalon-owner-{:032x}.json", rand::random::<u128>()));
        let contacts = Arc::new(ContactStore::new(path.clone()));
        contacts.set_owner("qq", "OWNER", "").unwrap();
        let handle = Arc::new(QqHandle::new());
        handle.set(api);
        let tools = ToolSet::new().with_qq(handle).with_contacts(contacts);
        let ctx = ToolContext::owner_desktop();
        let service = async {
            serve_token(&listener).await;
            for expected in ["users/OWNER", "groups/G1"] {
                let (socket, request, body) = read_request(&listener).await;
                assert!(request.starts_with(&format!("POST /v2/{expected}/messages ")));
                assert!(body.get("message_reference").is_none());
                respond(socket, 200, json!({"id":"sent"})).await;
            }
        };
        let calls = async {
            let legacy = json!({
                "text":"hi", "type":"group", "group_openid":"G1",
                "user_openid":"U2", "quote_id":"REFIDX_quote"
            });
            tools
                .invoke_tool_result(&ctx, "qq_notify_owner", &legacy)
                .await
                .unwrap();
            tools
                .invoke_tool_result(
                    &ctx,
                    "qq_send_to",
                    &json!({"text":"hi","chat_type":"group","chat_id":"G1"}),
                )
                .await
                .unwrap();
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(calls, service)
        })
        .await
        .unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn local_media_uploads_and_sends_once_to_both_chat_types() {
        for chat_type in [ChatType::C2c, ChatType::Group] {
            for (file_type, mime, bytes) in [
                (1, "image/png", &b"\x89PNG\r\n\x1a\n"[..]),
                (1, "image/jpeg", &b"\xff\xd8\xff\xdb"[..]),
                (2, "video/mp4", &b"\0\0\0\x18ftypisom\0\0\x02\0isomiso2"[..]),
                (3, "audio/silk", &b"\x02#!SILK_V3\x01\0\x01"[..]),
                (3, "audio/x-silk", &b"#!SILK_V3\x01\0\x01"[..]),
            ] {
                let (api, listener) = mock_api().await;
                let target = Target::new(chat_type, "OPEN1");
                let file = attachment(mime, bytes);
                let scope = if chat_type == ChatType::C2c {
                    "users"
                } else {
                    "groups"
                };
                let quote = (chat_type == ChatType::Group).then_some("REFIDX_quote");
                let service = async {
                    serve_token(&listener).await;
                    let (socket, request, body) = read_request(&listener).await;
                    assert!(request.starts_with(&format!("POST /v2/{scope}/OPEN1/files ")));
                    assert_eq!(
                        body,
                        json!({"file_type": file_type,
                        "file_data": STANDARD.encode(bytes), "srv_send_msg": false})
                    );
                    assert!(body.get("url").is_none());
                    respond(socket, 200, json!({"file_info": "opaque", "ttl": 60})).await;
                    let (socket, request, body) = read_request(&listener).await;
                    assert!(request.starts_with(&format!("POST /v2/{scope}/OPEN1/messages ")));
                    let mut expected = json!({"msg_type": 7, "content": " ",
                        "media": {"file_info": "opaque"}});
                    if let Some(quote) = quote {
                        expected["message_reference"] = json!({"message_id": quote});
                    }
                    assert_eq!(body, expected);
                    assert!(body.get("msg_id").is_none());
                    respond(socket, 200, json!({"id": "sent-media"})).await;
                };
                let (result, _) = timeout(Duration::from_secs(5), async {
                    tokio::join!(
                        api.send_attachment(&target, &file, bytes.to_vec(), quote),
                        service
                    )
                })
                .await
                .unwrap();
                assert_eq!(result, Ok("sent-media".into()));
                assert!(timeout(Duration::from_millis(25), listener.accept())
                    .await
                    .is_err());
            }
        }
    }

    #[tokio::test]
    async fn upload_rejection_or_missing_upload_receipt_never_sends_a_message() {
        for chat_type in [ChatType::C2c, ChatType::Group] {
            for (status, response) in [
                (400, Some(json!({"code": 1}))),
                (200, Some(json!({"code": 304082}))),
                (200, Some(json!({"ttl": 0}))),
                (200, Some(json!({"file_info": "opaque"}))),
                (200, None),
            ] {
                let (api, listener) = mock_api().await;
                let bytes = b"\x89PNG\r\n\x1a\n";
                let file = attachment("image/png", bytes);
                let target = Target::new(chat_type, "OPEN1");
                let service = async {
                    serve_token(&listener).await;
                    let (socket, request, body) = read_request(&listener).await;
                    assert!(request.contains("/files "));
                    assert_eq!(body["srv_send_msg"], false);
                    if let Some(response) = response {
                        respond(socket, status, response).await;
                    }
                };
                let (result, _) = timeout(Duration::from_secs(5), async {
                    tokio::join!(
                        api.send_attachment(&target, &file, bytes.to_vec(), None),
                        service
                    )
                })
                .await
                .unwrap();
                assert!(matches!(result, Err(AttachmentError::Failed(_))));
                assert!(timeout(Duration::from_millis(25), listener.accept())
                    .await
                    .is_err());
            }
        }
    }

    #[tokio::test]
    async fn media_rejection_is_failed_and_missing_receipt_is_unknown_without_retries() {
        for chat_type in [ChatType::C2c, ChatType::Group] {
            for (status, response, rejected) in [
                (400, Some(json!({"code": 1})), true),
                (401, Some(json!({"code": 11244})), true),
                (200, Some(json!({"code": 304082})), true),
                (200, Some(json!({})), false),
                (200, Some(json!({"id": "  "})), false),
                (503, Some(json!({})), false),
                (200, None, false),
            ] {
                let (api, listener) = mock_api().await;
                let bytes = b"\x89PNG\r\n\x1a\n";
                let file = attachment("image/png", bytes);
                let target = Target::new(chat_type, "OPEN1");
                let service = async {
                    serve_token(&listener).await;
                    let (socket, _, _) = read_request(&listener).await;
                    respond(socket, 200, json!({"file_info": "opaque", "ttl": 0})).await;
                    let (socket, request, body) = read_request(&listener).await;
                    assert!(request.contains("/messages "));
                    assert_eq!(body["msg_type"], 7);
                    if let Some(response) = response {
                        respond(socket, status, response).await;
                    }
                };
                let (result, _) = timeout(Duration::from_secs(5), async {
                    tokio::join!(
                        api.send_attachment(&target, &file, bytes.to_vec(), None),
                        service
                    )
                })
                .await
                .unwrap();
                if rejected {
                    assert!(matches!(result, Err(AttachmentError::Failed(_))));
                } else {
                    assert_eq!(result, Err(AttachmentError::Unknown));
                }
                assert!(timeout(Duration::from_millis(25), listener.accept())
                    .await
                    .is_err());
            }
        }
    }

    #[tokio::test]
    async fn invalid_local_media_is_rejected_before_any_http_request() {
        let (api, listener) = mock_api().await;
        let target = Target::new(ChatType::C2c, "OPEN1");
        for (mime, bytes) in [
            ("text/plain", &b"ordinary file"[..]),
            ("application/pdf", &b"%PDF-1.7"[..]),
            ("image/png", &b"ordinary file"[..]),
            ("image/gif", &b"GIF89a"[..]),
            ("video/mp4", &b"ordinary file"[..]),
            ("audio/mpeg", &b"ID3"[..]),
            ("audio/silk", &b"#!SILK_V3"[..]),
        ] {
            let result = api
                .send_attachment(&target, &attachment(mime, bytes), bytes.to_vec(), None)
                .await;
            assert!(matches!(result, Err(AttachmentError::Failed(_))));
            if matches!(mime, "text/plain" | "application/pdf") {
                assert!(result.unwrap_err().to_string().contains("file_type=4"));
            }
        }
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        let file = attachment("image/png", &bytes);
        assert!(matches!(
            api.send_attachment(&target, &file, Vec::new(), None).await,
            Err(AttachmentError::Failed(_))
        ));
        bytes.resize(DIRECT_UPLOAD_LIMIT as usize, 0);
        let file = attachment("image/png", &bytes);
        assert!(matches!(
            api.send_attachment(&target, &file, bytes, None).await,
            Err(AttachmentError::Failed(_))
        ));
        assert!(timeout(Duration::from_millis(25), listener.accept())
            .await
            .is_err());
    }

    #[test]
    fn image_upload_is_base64_only_and_media_is_passive() {
        let upload = image_body(&[0xff, 0xd8, 0xff]);
        assert_eq!(
            upload,
            json!({"file_type": 1, "file_data": "/9j/", "srv_send_msg": false})
        );
        let send = media_body("ROBOT1.0_+a/b=", 3, "opaque");
        assert_eq!(
            send,
            json!({"msg_type": 7, "msg_id": "ROBOT1.0_+a/b=", "msg_seq": 3,
            "content": " ", "media": {"file_info": "opaque"}})
        );
    }

    #[test]
    fn only_explicit_rejection_or_a_nonempty_message_id_resolves_an_attempt() {
        let body = Some(json!({"code": 304082, "message": "upload media info fail"}));
        assert_eq!(
            classify_response(StatusCode::OK, body),
            Err(PostError::Rejected {
                status: StatusCode::OK,
                code: 304082
            }),
        );
        assert!(matches!(
            classify_response(StatusCode::FORBIDDEN, None),
            Err(PostError::Rejected { .. })
        ));
        for status in [
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::BAD_GATEWAY,
            StatusCode::OK,
        ] {
            assert_eq!(classify_response(status, None), Err(PostError::Unconfirmed));
        }
        assert_eq!(receipt_id(&json!({})), Err(PostError::Unconfirmed));
        assert_eq!(
            receipt_id(&json!({"id": "  "})),
            Err(PostError::Unconfirmed)
        );
        assert_eq!(receipt_id(&json!({"id": "message"})), Ok("message"));
    }

    #[test]
    fn uploaded_file_info_never_extends_reply_window() {
        let now = Instant::now();
        let reply_expiry = now + Duration::from_secs(30);
        let mut upload = UploadedImage {
            file_info: "opaque".into(),
            expires_at: None,
        };
        assert_eq!(upload.send_deadline(reply_expiry), reply_expiry);
        upload.expires_at = Some(now);
        assert_eq!(
            time_left(upload.send_deadline(reply_expiry)),
            Err(PostError::NotAttempted)
        );
    }

    #[test]
    fn media_host_whitelist_matches_tencent_domains() {
        assert!(is_allowed_media_host("multimedia.nt.qq.com.cn"));
        assert!(is_allowed_media_host("gchat.qpic.cn"));
        assert!(is_allowed_media_host("qpic.cn"));
        assert!(is_allowed_media_host("example.qq.com"));
    }

    #[test]
    fn media_host_whitelist_rejects_lookalikes() {
        assert!(!is_allowed_media_host("evilqq.com.cn"));
        assert!(!is_allowed_media_host("qq.com.cn.evil.com"));
        assert!(!is_allowed_media_host("qpic.cn.evil.com"));
        assert!(!is_allowed_media_host("example.com"));
    }

    #[test]
    fn markdown_body_keeps_reply_anchor_and_has_no_top_level_content() {
        let body = markdown_body("**粗体**", "M1", 2, None);
        assert_eq!(body["msg_type"], 2);
        assert_eq!(body["markdown"]["content"], "**粗体**");
        assert_eq!(body["msg_id"], "M1");
        assert_eq!(body["msg_seq"], 2);
        // 官方要求：填了 markdown 后顶层 content 必须为空
        assert!(body.get("content").is_none());
    }

    #[test]
    fn plain_body_is_the_fallback_encoding() {
        let body = plain_body("**粗体**", "M1", 2, None);
        assert_eq!(body["msg_type"], 0);
        assert_eq!(body["content"], "**粗体**");
        assert_eq!(body["msg_id"], "M1");
        assert_eq!(body["msg_seq"], 2);
        assert!(body.get("markdown").is_none());
    }

    #[test]
    fn quote_adds_message_reference_without_touching_msg_id() {
        let body = markdown_body("hi", "", 0, Some("REFIDX_abc"));
        assert_eq!(body["message_reference"]["message_id"], "REFIDX_abc");
        // 主动消息没有 msg_id，引用不影响这个分支
        assert!(body.get("msg_id").is_none());

        let body = plain_body("hi", "M1", 1, Some("REFIDX_abc"));
        assert_eq!(body["msg_id"], "M1");
        assert_eq!(body["message_reference"]["message_id"], "REFIDX_abc");
    }

    #[test]
    fn empty_quote_is_ignored() {
        let body = plain_body("hi", "M1", 1, Some("   "));
        assert!(body.get("message_reference").is_none());
    }

    #[test]
    fn message_paths_follow_chat_type() {
        assert_eq!(
            message_path(&Target::new(ChatType::Group, "G1")),
            "/v2/groups/G1/messages"
        );
        assert_eq!(
            message_path(&Target::new(ChatType::C2c, "U1")),
            "/v2/users/U1/messages"
        );
    }
}
