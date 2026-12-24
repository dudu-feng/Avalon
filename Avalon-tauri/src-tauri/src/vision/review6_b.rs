use super::*;
use crate::channel::contact::ContactStore;
use crate::config::{default_config, ConfigStore};
use crate::session::{MessageOrigin, MessageSource, TrustLevel};
use crate::tool::{registry::ToolSet, ToolContext, ToolRegistry};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

struct Fixture {
    root: PathBuf,
    contacts: Arc<ContactStore>,
    vision: Arc<VisionService>,
    tools: ToolSet,
    path: String,
}

impl Fixture {
    fn new(provider: &TcpListener) -> Self {
        let root = std::env::temp_dir().join(format!(
            "avalon-vision-review6-b-{:032x}",
            rand::random::<u128>()
        ));
        std::fs::create_dir(&root).unwrap();
        let mut cfg = default_config();
        cfg.paths.data_root = root.clone();
        cfg.paths.file_root = root.join("files");
        cfg.config_path = root.join("config.toml");
        cfg.models.truncate(1);
        cfg.models[0].url = format!("http://{}", provider.local_addr().unwrap());
        cfg.models[0].key = "fixture".into();
        cfg.models[0].supports_vision = true;
        cfg.active_model = cfg.models[0].name.clone();
        cfg.vision.enabled = true;
        cfg.vision.model.clear();
        cfg.vision.concurrency = 1;
        let config = ConfigStore::from_config(cfg.clone());
        let vision = Arc::new(VisionService::new(
            config.clone(),
            LlmState::new(5),
            Arc::new(FileStore::new(cfg.paths.file_root)),
            Arc::new(UsageStore::new(root.join("usage.json"))),
            None,
        ));
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let path = vision
            .files
            .save(crate::file::SaveRequest {
                bytes: png.get_ref(),
                original_name: "sample.png",
                declared_mime: Some("image/png"),
                source: crate::file::FileSource::Upload,
                session_id: None,
                message_id: None,
            })
            .unwrap()
            .path;
        let contacts = Arc::new(ContactStore::new(root.join("contacts.json")));
        let tools = ToolSet::new()
            .with_config(config)
            .with_contacts(contacts.clone())
            .with_vision(vision.clone());
        Self {
            root,
            contacts,
            vision,
            tools,
            path,
        }
    }

    fn owner(&self, channel: &str) -> ToolContext {
        self.contacts.set_owner(channel, "ou_old", "").unwrap();
        // 提供已绑定的合成主人及规范化渠道 ID，不使用真实渠道或用户资料。
        assert!(self.contacts.is_owner(channel, "ou_old"));
        let mut origin = MessageOrigin::new(
            if channel == "qq" {
                MessageSource::Qq
            } else {
                MessageSource::Feishu
            },
            TrustLevel::Owner,
        );
        origin.sender_id = Some(format!("{channel}:ou_old"));
        origin.chat_id = Some("private".into());
        origin.chat_type = Some(if channel == "qq" { "c2c" } else { "p2p" }.into());
        ToolContext::from_origin(&origin)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn read_request(provider: &TcpListener) -> (TcpStream, Value) {
    let (socket, _) = provider.accept().await.unwrap();
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert_eq!(line.trim_end(), "POST /chat/completions HTTP/1.1");
    let mut length = None;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse().unwrap());
            }
        }
    }
    let mut body = vec![0; length.unwrap()];
    reader.read_exact(&mut body).await.unwrap();
    (reader.into_inner(), serde_json::from_slice(&body).unwrap())
}

async fn respond(mut socket: TcpStream, reject: bool) {
    let (status, body) = if reject {
        ("400 Bad Request", "json mode unsupported".to_string())
    } else {
        ("200 OK", json!({"choices":[{"message":{"content":"synthetic_private_observation"},"finish_reason":"stop"}]}).to_string())
    };
    socket.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    socket.shutdown().await.unwrap();
}

async fn drive(
    invocation: impl std::future::Future<Output = Result<String, String>>,
    provider: &TcpListener,
    reject_first: bool,
    revoke: Option<(&ContactStore, &str)>,
) -> (Result<String, String>, usize) {
    tokio::pin!(invocation);
    let mut requests = 0;
    let result = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            tokio::select! {
                result = &mut invocation => break result,
                (socket, body) = read_request(provider) => {
                    requests += 1;
                    assert!(body["messages"].to_string().contains("data:image/"));
                    assert_eq!(body.get("response_format").is_some(), requests == 1);
                    if requests == 1 {
                        if let Some((contacts, channel)) = revoke { contacts.set_owner(channel, "ou_new", "").unwrap(); }
                    }
                    respond(socket, reject_first && requests == 1).await;
                }
            }
        }
    }).await.expect("本机视觉请求应完成");
    assert!(
        tokio::time::timeout(Duration::from_millis(35), provider.accept())
            .await
            .is_err(),
        "工具完成后不能遗留外发连接"
    );
    (result, requests)
}

// model_wait=false 占满全部额度，卡在预处理前；true 先放行预处理，
// 再利用信号量的 FIFO 排队抢占它释放的最后一份额度，卡在模型调用前。
async fn queued_case(channel: &str, model_wait: bool, cached: bool, revoke: bool) {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Fixture::new(&provider);
    let ctx = f.owner(channel);
    let args = json!({"path":f.path});
    if cached {
        let (result, requests) = drive(
            f.tools.invoke_tool_result(&ctx, "view_image", &args),
            &provider,
            false,
            None,
        )
        .await;
        assert!(result.unwrap().contains("synthetic_private_observation"));
        assert_eq!(requests, 1);
    }
    let occupied = f
        .vision
        .semaphore
        .acquire_many(if model_wait { 7 } else { 8 })
        .await
        .unwrap();
    let invocation = f.tools.invoke_tool_result(&ctx, "view_image", &args);
    tokio::pin!(invocation);
    assert!(futures_util::poll!(&mut invocation).is_pending());
    let model_gate = if model_wait {
        let gate = f.vision.semaphore.acquire();
        tokio::pin!(gate);
        assert!(
            futures_util::poll!(&mut gate).is_pending(),
            "预处理必须已经占用最后一份额度"
        );
        Some(
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::select! {
                    permit = &mut gate => permit.unwrap(),
                    result = &mut invocation => panic!("模型信号量放行前不应完成: {result:?}"),
                }
            })
            .await
            .unwrap(),
        )
    } else {
        None
    };
    if revoke {
        f.contacts.set_owner(channel, "ou_new", "").unwrap();
    }
    drop(model_gate);
    drop(occupied);
    let (result, requests) = drive(invocation, &provider, false, None).await;
    assert_eq!(
        requests,
        if revoke || cached { 0 } else { 1 },
        "撤销后不得发出图片，合法缓存不得重复请求"
    );
    if revoke {
        assert!(
            result.unwrap_err().starts_with("权限不足"),
            "撤销必须返回结构化权限拒绝"
        );
        if !model_wait && !cached {
            let sidecar = f.vision.files.read_sidecar(&f.path).unwrap().unwrap();
            assert!(sidecar.image.is_none(), "撤销后不得补写图片元数据");
            assert!(sidecar.derived.is_none(), "撤销后不得发布派生文件指针");
            let thumbs = f.vision.files.cache_dir(crate::file::CacheKind::Thumb);
            assert!(
                !thumbs.exists() || std::fs::read_dir(thumbs).unwrap().next().is_none(),
                "撤销后不得生成缩略图"
            );
        }
    } else {
        assert!(result.unwrap().contains("synthetic_private_observation"));
    }
}

#[tokio::test]
async fn queued_preparation_rechecks_revoked_owner_before_image_request() {
    for channel in ["qq", "feishu"] {
        queued_case(channel, false, false, true).await;
    }
}

#[tokio::test]
async fn queued_model_rechecks_revoked_owner_before_image_request() {
    for channel in ["qq", "feishu"] {
        queued_case(channel, true, false, true).await;
    }
}

#[tokio::test]
async fn queued_cached_observation_is_not_returned_to_revoked_owner() {
    for channel in ["qq", "feishu"] {
        queued_case(channel, false, true, true).await;
    }
}

#[tokio::test]
async fn compatibility_retry_rechecks_revoked_owner_before_second_image_request() {
    for channel in ["qq", "feishu"] {
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let f = Fixture::new(&provider);
        let ctx = f.owner(channel);
        let args = json!({"path":f.path});
        let (result, requests) = drive(
            f.tools.invoke_tool_result(&ctx, "view_image", &args),
            &provider,
            true,
            Some((&f.contacts, channel)),
        )
        .await;
        assert_eq!(requests, 1, "撤销后不得再发送兼容重试图片");
        assert!(result.unwrap_err().starts_with("权限不足"));
    }
}

#[tokio::test]
async fn current_owner_preserves_queued_cache_and_compatibility_retry_behavior() {
    for channel in ["qq", "feishu"] {
        queued_case(channel, false, false, false).await;
        queued_case(channel, true, false, false).await;
        queued_case(channel, false, true, false).await;
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let f = Fixture::new(&provider);
        let ctx = f.owner(channel);
        let args = json!({"path":f.path});
        let (result, requests) = drive(
            f.tools.invoke_tool_result(&ctx, "view_image", &args),
            &provider,
            true,
            None,
        )
        .await;
        assert_eq!(requests, 2);
        assert!(result.unwrap().contains("synthetic_private_observation"));
    }
}
