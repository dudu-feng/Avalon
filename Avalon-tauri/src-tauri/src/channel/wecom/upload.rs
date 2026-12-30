//! 经已认证的长连接上传临时素材。上传回执只用于本次发送，不写入日志或会话。
use super::ws::{Check, Client, SendError};
use crate::{engine::Engine, file::DesktopAttachment};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use md5::{Digest, Md5};
use serde_json::{json, Value};

const CHUNK: usize = 512 * 1024;

fn receipt_id<'a>(body: &'a Value, field: &str) -> Result<&'a str, SendError> {
    body[field]
        .as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 2048
                && !s.chars().any(|c| c.is_whitespace() || c.is_control())
        })
        .ok_or(SendError::Upload)
}

pub(super) async fn upload(
    client: &Client,
    file: &DesktopAttachment,
    bytes: &[u8],
    check: Check,
) -> Result<Value, SendError> {
    if !(1..=10 * 1024 * 1024).contains(&bytes.len()) || bytes.len() as u64 != file.size {
        return Err(SendError::Upload);
    }
    let kind = match file.mime.as_str() {
        "image/png" | "image/jpeg" => "image",
        "video/mp4" => "video",
        _ => "file",
    };
    let request = |cmd, body| {
        let frame = super::proto::command(cmd, &Engine::new_run_id("wecom_upload"), body);
        client.request(frame, check.clone())
    };
    // 素材上传不产生聊天消息。此阶段没有取得有效凭证时，明确标为未投递。
    let init = request(
        "aibot_upload_media_init",
        json!({
            "type": kind, "filename": file.name, "total_size": bytes.len(),
            "total_chunks": bytes.len().div_ceil(CHUNK), "md5": hex::encode(Md5::digest(bytes))
        }),
    )
    .await
    .map_err(|_| SendError::Upload)?;
    let id = receipt_id(&init, "upload_id")?;
    for (index, part) in bytes.chunks(CHUNK).enumerate() {
        request(
            "aibot_upload_media_chunk",
            json!({
                "upload_id": id, "chunk_index": index, "base64_data": STANDARD.encode(part)
            }),
        )
        .await
        .map_err(|_| SendError::Upload)?;
    }
    let result = request("aibot_upload_media_finish", json!({"upload_id": id}))
        .await
        .map_err(|_| SendError::Upload)?;
    if result.get("type").is_some_and(|t| t != kind) {
        return Err(SendError::Upload);
    }
    let media_id = receipt_id(&result, "media_id")?;
    Ok(json!({"msgtype":kind, (kind):{"media_id":media_id}}))
}
