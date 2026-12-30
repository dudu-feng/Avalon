//! 长连接回调中的临时资源凭证只在本模块内消费，不进入会话、文件元数据或日志。
use aes::cipher::{block_padding::NoPadding, BlockDecryptMut, KeyIvInit};
use anyhow::{ensure, Result};
use base64::{
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
    Engine as _,
};
use reqwest::{Client, Url};
use std::time::Duration;
use tokio::sync::{watch, Semaphore};

use crate::{
    file::{FileSource, FileStore, SaveRequest},
    vision::ChatAttachment,
};

const HOST: &str = "ww-aibot-img-1258476243.cos.ap-guangzhou.myqcloud.com";
const MAX_BYTES: usize = 10 * 1024 * 1024;
static DOWNLOADS: Semaphore = Semaphore::const_new(2);
// FileStore 按秒和内容哈希选路径。同一图片并发到达时，串行分配文件和元数据。
static SAVE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) struct Resource {
    file: bool,
    url: Url,
    key: [u8; 32],
}

impl Resource {
    pub fn parse(value: &serde_json::Value) -> Option<Self> {
        let raw = value["url"].as_str()?;
        if raw.len() > 8192 || raw.chars().any(char::is_whitespace) {
            return None;
        }
        let url = Url::parse(raw).ok()?;
        if url.scheme() != "https"
            || url.host_str() != Some(HOST)
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        let encoded = value["aeskey"].as_str()?;
        if !(43..=44).contains(&encoded.len()) {
            return None;
        }
        let key = STANDARD
            .decode(encoded)
            .or_else(|_| STANDARD_NO_PAD.decode(encoded))
            .ok()?
            .try_into()
            .ok()?;
        Some(Self {
            url,
            key,
            file: false,
        })
    }

    pub fn file(value: &serde_json::Value) -> Option<Self> {
        Some(Self {
            file: true,
            ..Self::parse(value)?
        })
    }

    async fn download(self, client: &Client) -> Result<(Vec<u8>, Option<String>)> {
        let mut response = client
            .get(self.url)
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("附件下载失败"))?;
        ensure!(
            response.status() == reqwest::StatusCode::OK
                && response
                    .content_length()
                    .is_none_or(|n| n <= (MAX_BYTES + 32) as u64),
            "附件响应无效"
        );
        let name = response
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|header| std::str::from_utf8(header.as_bytes()).ok())
            .and_then(filename);
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("附件接收中断"))?
        {
            ensure!(bytes.len() + chunk.len() <= MAX_BYTES + 32, "附件过大");
            bytes.extend_from_slice(&chunk);
        }
        tokio::task::spawn_blocking(move || {
            decrypt(&mut bytes, &self.key)?;
            if !self.file {
                crate::vision::decode_checked(&bytes)?;
            }
            Ok((bytes, name))
        })
        .await?
    }
}

// 企微 SDK 使用密钥前 16 字节作 IV，按 32 字节填充。
fn decrypt(bytes: &mut Vec<u8>, key: &[u8; 32]) -> Result<()> {
    ensure!(
        !bytes.is_empty() && bytes.len().is_multiple_of(32),
        "附件数据无效"
    );
    cbc::Decryptor::<aes::Aes256>::new(key.into(), (&key[..16]).into())
        .decrypt_padded_mut::<NoPadding>(bytes)
        .map_err(|_| anyhow::anyhow!("附件数据无效"))?;
    let padding = bytes[bytes.len() - 1] as usize;
    ensure!(
        (1..=32).contains(&padding)
            && bytes[bytes.len() - padding..]
                .iter()
                .all(|&b| b as usize == padding),
        "附件数据无效"
    );
    bytes.truncate(bytes.len() - padding);
    ensure!((1..=MAX_BYTES).contains(&bytes.len()), "附件大小无效");
    Ok(())
}

// 文件名只作为元数据。路径段、控制字符和不匹配的扩展名还会由交付模块拒绝。
fn filename(disposition: &str) -> Option<String> {
    let mut plain = None;
    for part in disposition.split(';').skip(1) {
        let Some((key, value)) = part.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"');
        let decoded = |s: &str| {
            percent_encoding::percent_decode_str(s)
                .decode_utf8()
                .ok()
                .map(|s| s.into_owned())
        };
        if key.trim().eq_ignore_ascii_case("filename*") {
            if let Some((_, name)) = value.split_once("''") {
                return decoded(name);
            }
        } else if key.trim().eq_ignore_ascii_case("filename") {
            plain = decoded(value);
        }
    }
    plain
}

#[derive(Default)]
pub(super) struct Received {
    pub images: Vec<ChatAttachment>,
    pub paths: Vec<String>,
    pub document: Option<String>,
}

pub(super) async fn receive(
    resources: Vec<Resource>,
    files: &FileStore,
    message_id: &str,
    mut revoked: watch::Receiver<bool>,
    authorize: impl Fn() -> Result<()>,
) -> Result<Received> {
    if resources.is_empty() {
        return Ok(Received::default());
    }
    let work = async {
        let _permit = DOWNLOADS.acquire().await?;
        let client = Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()?;
        store_resources(resources, files, message_id, &client, authorize).await
    };
    tokio::select! {
        biased;
        _ = revoked.changed() => anyhow::bail!("企微授权已撤销"),
        result = tokio::time::timeout(Duration::from_secs(90), work) => result?,
    }
}

async fn store_resources(
    resources: Vec<Resource>,
    files: &FileStore,
    message_id: &str,
    client: &Client,
    authorize: impl Fn() -> Result<()>,
) -> Result<Received> {
    let mut received = Received::default();
    for resource in resources {
        authorize()?;
        let file = resource.file;
        let (bytes, name) = resource.download(client).await?;
        authorize()?;
        let (bytes, metadata) = if file {
            let (metadata, bytes, preview) =
                tokio::task::spawn_blocking(move || super::document::prepare(name, bytes))
                    .await??;
            received.document = Some(preview);
            (bytes, Some(metadata))
        } else {
            (bytes, None)
        };
        let _save = SAVE.lock().await;
        authorize()?;
        let request = SaveRequest {
            bytes: &bytes,
            original_name: metadata.as_ref().map_or("", |m| m.name.as_str()),
            declared_mime: metadata.as_ref().map(|m| m.mime.as_str()),
            source: FileSource::Wecom,
            session_id: None,
            message_id: Some(message_id),
        };
        let stored = if file {
            files.save(request)?
        } else {
            files.save_image(request)?
        };
        if !file || metadata.is_some_and(|m| m.kind == crate::file::DesktopAttachmentKind::Image) {
            received.images.push(ChatAttachment {
                path: stored.path.clone(),
            });
        }
        received.paths.push(stored.path);
    }
    Ok(received)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn only_official_https_resources_with_32_byte_keys_are_accepted() {
        let key = STANDARD.encode([9; 32]);
        let url = format!("https://{HOST}/image?sig=test");
        assert!(Resource::parse(&json!({"url":url,"aeskey":key})).is_some());
        for raw in [
            format!("http://{HOST}/x"),
            format!("https://{HOST}.example.org/x"),
            format!("https://user@{HOST}/x"),
            format!("https://{HOST}:888/x"),
            "https://127.0.0.1/x".into(),
        ] {
            assert!(Resource::parse(&json!({"url":raw,"aeskey":key})).is_none());
        }
        assert!(Resource::parse(&json!({"url":url})).is_none());
        assert!(Resource::parse(&json!({"url":url,"aeskey":STANDARD.encode([2;31])})).is_none());
    }

    fn encrypt(mut bytes: Vec<u8>) -> Vec<u8> {
        let n = 32 - bytes.len() % 32;
        bytes.resize(bytes.len() + n, n as u8);
        encrypt_blocks(bytes)
    }

    fn encrypt_blocks(mut bytes: Vec<u8>) -> Vec<u8> {
        use aes::cipher::BlockEncryptMut;
        let len = bytes.len();
        cbc::Encryptor::<aes::Aes256>::new(&[7; 32].into(), &[7; 16].into())
            .encrypt_padded_mut::<NoPadding>(&mut bytes, len)
            .unwrap();
        bytes
    }

    #[test]
    fn sdk_padding_checked_including_full_block_and_invalid_input() {
        for len in [1, 16, 31, 32, 63] {
            let mut buf = encrypt(vec![9; len]);
            decrypt(&mut buf, &[7; 32]).unwrap();
            assert_eq!(buf, vec![9; len]);
        }
        let mut invalid_padding = vec![9; 32];
        invalid_padding[31] = 2;
        for mut buf in [
            vec![],
            vec![1; 16],
            encrypt_blocks(invalid_padding),
            encrypt_blocks(vec![0; 32]),
            encrypt_blocks(vec![33; 32]),
            encrypt(vec![]),
        ] {
            assert!(decrypt(&mut buf, &[7; 32]).is_err());
        }
    }

    #[tokio::test]
    async fn authorized_download_validates_and_saves_without_temporary_credentials() {
        let root = std::env::temp_dir().join(format!("wecom-media-{:x}", rand::random::<u128>()));
        let files = FileStore::new(root.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let image = || Resource {
            file: false,
            url: Url::parse(&format!(
                "http://{}/photo?temp_marker",
                listener.local_addr().unwrap()
            ))
            .unwrap(),
            key: [7; 32],
        };
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .unwrap();
        assert!(
            store_resources(vec![image()], &files, "msg", &client, || anyhow::bail!(
                "撤权"
            ))
            .await
            .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(25), listener.accept())
                .await
                .is_err()
        );
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let serve = async {
            let photo = encrypt(png.into_inner());
            let size = photo.len();
            for (status, body, size) in [
                ("302 Found", vec![], 0),
                ("200 OK", vec![], MAX_BYTES + 33),
                ("200 OK", encrypt(vec![1, 2, 3]), 32),
                ("200 OK", photo, size),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0; 1024];
                let _ = socket.read(&mut request).await.unwrap();
                socket.write_all(format!("HTTP/1.1 {status}\r\nLocation: /other\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            }
        };
        let receive = async {
            for _ in 0..3 {
                assert!(
                    store_resources(vec![image()], &files, "msg", &client, || Ok(()))
                        .await
                        .is_err()
                );
            }
            let stored = store_resources(vec![image()], &files, "msg", &client, || Ok(()))
                .await
                .unwrap();
            let meta = files.read_sidecar(&stored.images[0].path).unwrap().unwrap();
            assert_eq!(meta.source, FileSource::Wecom);
            assert_eq!(meta.message_id.as_deref(), Some("msg"));
            let json = serde_json::to_string(&meta).unwrap();
            assert!(!json.contains("temp_marker") && !json.contains(&STANDARD.encode([7; 32])));
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(serve, receive)
        })
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn encrypted_document_uses_disposition_and_can_be_registered_for_this_turn() {
        assert_eq!(
            filename("attachment; filename=plain.txt; filename*=UTF-8''%E6%8A%A5%E5%91%8A.txt")
                .as_deref(),
            Some("报告.txt")
        );
        let root = std::env::temp_dir().join(format!("wecom-file-{:x}", rand::random::<u128>()));
        let files = FileStore::new(root.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let resource = Resource {
            file: true,
            key: [7; 32],
            url: Url::parse(&format!(
                "http://{}/fixture",
                listener.local_addr().unwrap()
            ))
            .unwrap(),
        };
        let client = Client::builder().no_proxy().build().unwrap();
        let serve = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            socket.read(&mut request).await.unwrap();
            let bytes = encrypt(b"item,total\nreport,2".to_vec());
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Disposition: attachment; filename=report.csv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",bytes.len()).as_bytes()).await.unwrap();
            socket.write_all(&bytes).await.unwrap();
        };
        let (result, ()) = tokio::join!(
            store_resources(vec![resource], &files, "msg", &client, || Ok(())),
            serve
        );
        let received = result.unwrap();
        assert!(received.images.is_empty());
        assert!(received.document.unwrap().contains("report,2"));
        let run = crate::file::DesktopDeliveryRun::from_channel_files(
            &files,
            &received.paths,
            FileSource::Wecom,
            None,
        );
        assert!(!run.reply_allowed());
        let refs = run.input_files();
        assert_eq!(refs[0].name, "report.csv");
        assert_eq!(
            run.attachment_bytes(&refs[0].id).unwrap().1,
            b"item,total\nreport,2"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
