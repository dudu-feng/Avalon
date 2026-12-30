//! 桌面回复附件的单轮登记与持久快照。

use std::io::Read;
use std::sync::Mutex;

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{FileSource, FileStore, SaveRequest, StoredFile};

const MAX_ATTACHMENTS: usize = 4;
const MAX_FILE_BYTES: usize = 10 * 1024 * 1024;
const MAX_CANDIDATES: usize = 2 * MAX_ATTACHMENTS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DesktopAttachmentKind {
    Image,
    File,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopAttachment {
    pub id: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub kind: DesktopAttachmentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopDelivery {
    pub message_id: String,
    pub attachments: Vec<DesktopAttachment>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DesktopDeliveryEvent {
    #[serde(flatten)]
    pub metadata: DesktopDelivery,
    pub content: String,
    pub thought: String,
}

struct Candidate {
    input_path: Option<String>,
    metadata: DesktopAttachment,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Draft {
    candidates: Vec<Candidate>,
    selected: Vec<(usize, Option<String>)>,
    forward_only: bool,
}

/// 随单次 run 创建和销毁。工具只能引用本实例签发的 ID。
#[derive(Default)]
pub(crate) struct DesktopDeliveryRun(Mutex<Draft>);

impl DesktopDeliveryRun {
    pub(crate) fn has_selected(&self) -> bool {
        !self.0.lock().unwrap().selected.is_empty()
    }

    pub(crate) fn from_uploads(store: &FileStore, paths: &[String]) -> Result<Self> {
        if paths.len() > MAX_ATTACHMENTS {
            bail!("每次最多选择 {MAX_ATTACHMENTS} 份交付文件");
        }
        let mut candidates = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for path in paths.iter().filter(|path| seen.insert(path.as_str())) {
            candidates.push(upload_candidate(store, path, FileSource::Upload)?);
        }
        Ok(Self(Mutex::new(Draft {
            candidates,
            ..Draft::default()
        })))
    }

    pub(crate) fn from_channel_files(
        store: &FileStore,
        paths: &[String],
        source: FileSource,
        target: Option<&crate::channel::delivery::Target>,
    ) -> Self {
        let mut seen = std::collections::HashSet::new();
        let candidates = paths
            .iter()
            .take(MAX_ATTACHMENTS)
            .filter(|path| seen.insert(path.as_str()))
            .filter_map(|path| upload_candidate(store, path, source).ok())
            // 企微还接收文件。即使关闭附件回复，主人仍可按本轮引用主动转发。
            .filter(|file| {
                source == FileSource::Wecom || file.metadata.kind == DesktopAttachmentKind::Image
            })
            .collect();
        Self(Mutex::new(Draft {
            candidates,
            forward_only: target.is_none(),
            ..Draft::default()
        }))
    }

    pub(crate) fn reply_allowed(&self) -> bool {
        !self.0.lock().unwrap().forward_only
    }

    /// 只记录通过来源及内容检查的输入，不能按临时交付 ID 反推路径。
    pub(crate) fn input_paths(&self) -> Vec<String> {
        self.0.lock().unwrap().candidates.iter()
            .filter_map(|item| item.input_path.clone()).collect()
    }

    pub(crate) fn input_files(&self) -> Vec<DesktopAttachment> {
        self.0
            .lock()
            .unwrap()
            .candidates
            .iter()
            .map(|item| item.metadata.clone())
            .collect()
    }

    pub(crate) fn create_file(&self, args: &Value) -> Result<String> {
        let name = required_string(args, "name")?;
        let content = required_string(args, "content")?;
        if !matches!(extension(name), Some(ref ext) if matches!(ext.as_str(), "csv" | "md" | "txt"))
        {
            bail!("生成文件须使用 .csv、.md 或 .txt 扩展名");
        }
        validate_size(content.len())?;
        self.register(candidate(name, content.as_bytes().to_vec())?)
    }

    /// 调用方须先用工作区沙箱解析路径。读取原件，不修改工作区文件。
    pub(crate) fn import_image(&self, path: &std::path::Path) -> Result<String> {
        if !matches!(
            path.extension()
                .and_then(|ext| ext.to_str())
                .map(str::to_ascii_lowercase)
                .as_deref(),
            Some("png" | "jpg" | "jpeg")
        ) {
            bail!("仅可导入 PNG 或 JPEG 图片");
        }
        self.register(read_workspace_candidate(path)?)
    }

    pub(crate) fn import_file(&self, path: &std::path::Path) -> Result<String> {
        self.register(read_workspace_candidate(path)?)
    }

    pub(crate) fn attachment_bytes(&self, id: &str) -> Result<(DesktopAttachment, Vec<u8>)> {
        let draft = self.0.lock().unwrap();
        let item = draft
            .candidates
            .iter()
            .find(|candidate| candidate.metadata.id == id)
            .context("找不到本轮签发的文件引用")?;
        Ok((item.metadata.clone(), item.bytes.clone()))
    }

    fn register(&self, item: Candidate) -> Result<String> {
        let mut draft = self.0.lock().unwrap();
        if draft.candidates.len() >= MAX_CANDIDATES {
            bail!("本轮已达到可登记文件数量上限");
        }
        let receipt = json!({"artifact_id": item.metadata.id, "name": item.metadata.name});
        draft.candidates.push(item);
        Ok(receipt.to_string())
    }

    pub(crate) fn attach(&self, args: &Value) -> Result<String> {
        let id = required_string(args, "artifact_id")?;
        let caption = match args.get("caption") {
            Some(Value::String(text)) if text.chars().count() <= 200 => {
                let text = text.trim();
                (!text.is_empty()).then(|| text.to_owned())
            }
            Some(_) => bail!("caption 须为不超过 200 字的文本"),
            None => None,
        };
        let mut draft = self.0.lock().unwrap();
        let index = draft
            .candidates
            .iter()
            .position(|item| item.metadata.id == id)
            .context("找不到本轮签发的文件引用")?;
        if !draft.selected.iter().any(|(saved, _)| *saved == index) {
            if draft.selected.len() >= MAX_ATTACHMENTS {
                bail!("每条回复最多包含 {MAX_ATTACHMENTS} 份附件");
            }
            draft.selected.push((index, caption));
        }
        Ok(json!({"status":"attached", "artifact_id": id,
            "name": draft.candidates[index].metadata.name})
        .to_string())
    }

    pub(crate) fn snapshot<'a>(
        &self,
        store: &'a FileStore,
        session_id: &str,
    ) -> Result<DesktopSnapshots<'a>> {
        let draft = self.0.lock().unwrap();
        let mut snapshots = DesktopSnapshots {
            store,
            metadata: DesktopDelivery {
                message_id: format!("desktop-{:032x}", rand::random::<u128>()),
                attachments: Vec::new(),
            },
            saved: Vec::new(),
            committed: false,
        };
        for (index, caption) in &draft.selected {
            let item = &draft.candidates[*index];
            let file = store.save(SaveRequest {
                bytes: &item.bytes,
                original_name: &item.metadata.name,
                declared_mime: Some(&item.metadata.mime),
                source: FileSource::Generated,
                session_id: Some(session_id),
                message_id: Some(&snapshots.metadata.message_id),
            })?;
            snapshots.metadata.attachments.push(DesktopAttachment {
                id: URL_SAFE_NO_PAD.encode(serde_json::to_vec(&(session_id, &file.path))?),
                caption: caption.clone(),
                ..item.metadata.clone()
            });
            snapshots.saved.push(file);
        }
        Ok(snapshots)
    }
}

pub(crate) struct DesktopSnapshots<'a> {
    store: &'a FileStore,
    pub(crate) metadata: DesktopDelivery,
    saved: Vec<StoredFile>,
    committed: bool,
}

impl DesktopSnapshots<'_> {
    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for DesktopSnapshots<'_> {
    fn drop(&mut self) {
        if !self.committed {
            for file in &self.saved {
                self.store.discard_snapshot(file);
            }
        }
    }
}

/// 解析定位信息。调用方须核对会话中已提交的附件 ID 后才能读取。
pub(crate) fn delivery_locator(id: &str) -> Result<(String, String)> {
    if id.len() > 1024 {
        bail!("附件 ID 无效");
    }
    let bytes = URL_SAFE_NO_PAD.decode(id).context("附件 ID 无效")?;
    let (session, path): (String, String) =
        serde_json::from_slice(&bytes).context("附件 ID 无效")?;
    Ok((session, path))
}

/// 调用方须先通过工作区沙箱校验路径。
pub(crate) fn read_workspace_attachment(
    path: &std::path::Path,
) -> Result<(DesktopAttachment, Vec<u8>)> {
    let item = read_workspace_candidate(path)?;
    Ok((item.metadata, item.bytes))
}

fn read_workspace_candidate(path: &std::path::Path) -> Result<Candidate> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("找不到有效的附件文件名")?;
    let metadata = path.metadata().context("无法读取工作区附件信息")?;
    if !metadata.is_file() {
        bail!("该路径不是普通文件");
    }
    if !(1..=MAX_FILE_BYTES as u64).contains(&metadata.len()) {
        bail!("附件须非空且不超过 10 MiB");
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .context("无法打开工作区附件")?
        .take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    candidate_with_formats(name, bytes, true)
}

fn upload_candidate(store: &FileStore, path: &str, source: FileSource) -> Result<Candidate> {
    let sidecar = store
        .read_sidecar(path)?
        .context("找不到交付文件的上传记录")?;
    if sidecar.source != source || sidecar.size > MAX_FILE_BYTES as u64 {
        bail!("交付文件来源不符或超过 10 MiB");
    }
    let name = match sidecar.original_name {
        Some(name) => name,
        None if matches!(source, FileSource::Feishu | FileSource::Qq | FileSource::Wecom) => {
            match sidecar.mime.as_str() {
                "image/png" => "图片.png".to_owned(),
                "image/jpeg" => "图片.jpg".to_owned(),
                _ => bail!("交付图片格式不支持"),
            }
        }
        None => bail!("交付文件缺少文件名"),
    };
    let mut bytes = Vec::new();
    std::fs::File::open(store.resolve(path)?)?
        .take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let mut item = candidate_with_formats(&name, bytes, source == FileSource::Wecom)?;
    item.input_path = Some(path.to_owned());
    Ok(item)
}

fn required_string<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("缺少字符串参数 {key}"))
}

fn extension(name: &str) -> Option<String> {
    std::path::Path::new(name)
        .extension()?
        .to_str()
        .map(str::to_ascii_lowercase)
}

fn validate_size(bytes: usize) -> Result<()> {
    if bytes == 0 || bytes > MAX_FILE_BYTES {
        bail!("交付文件须非空且不超过 10 MiB");
    }
    Ok(())
}

pub(crate) fn validate_channel_file(
    name: &str,
    bytes: Vec<u8>,
) -> Result<(DesktopAttachment, Vec<u8>)> {
    let item = candidate_with_formats(name, bytes, true)?;
    Ok((item.metadata, item.bytes))
}

fn candidate(name: &str, bytes: Vec<u8>) -> Result<Candidate> {
    candidate_with_formats(name, bytes, false)
}

fn candidate_with_formats(name: &str, bytes: Vec<u8>, expanded: bool) -> Result<Candidate> {
    validate_size(bytes.len())?;
    if name.trim() != name
        || name.chars().count() > 160
        || name.is_empty()
        || name
            .chars()
            .any(|ch| ch.is_control() || "/\\:*?\"<>|".contains(ch))
        || name.ends_with('.')
    {
        bail!("交付文件名不合法");
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    if stem.is_empty()
        || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|suffix| {
                matches!(
                    suffix,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
    {
        bail!("交付文件名不合法");
    }
    let ext = extension(name).unwrap_or_default();
    let detected = infer::get(&bytes).map(|kind| kind.mime_type());
    let (mime, kind) = match (ext.as_str(), detected) {
        ("png", Some("image/png")) => ("image/png", DesktopAttachmentKind::Image),
        ("jpg" | "jpeg", Some("image/jpeg")) => ("image/jpeg", DesktopAttachmentKind::Image),
        ("pdf", Some("application/pdf")) => ("application/pdf", DesktopAttachmentKind::File),
        ("txt" | "csv" | "md", None)
            if !bytes.contains(&0) && std::str::from_utf8(&bytes).is_ok() =>
        {
            let mime = match ext.as_str() {
                "csv" => "text/csv",
                "md" => "text/markdown",
                _ => "text/plain",
            };
            (mime, DesktopAttachmentKind::File)
        }
        _ if expanded
            && !matches!(
                ext.as_str(),
                "png" | "jpg" | "jpeg" | "pdf" | "txt" | "csv" | "md"
            ) =>
        {
            (
                workspace_file_mime(&ext, detected, &bytes)?,
                DesktopAttachmentKind::File,
            )
        }
        _ => bail!("交付文件格式不支持，或内容与扩展名不匹配"),
    };
    Ok(Candidate {
        input_path: None,
        metadata: DesktopAttachment {
            id: format!("a{:032x}", rand::random::<u128>()),
            name: name.to_owned(),
            mime: mime.to_owned(),
            size: bytes.len() as u64,
            kind,
            caption: None,
        },
        bytes,
    })
}

// 企微入站文件和工作区附件共用格式及内容校验。
fn workspace_file_mime(ext: &str, detected: Option<&str>, bytes: &[u8]) -> Result<&'static str> {
    let mime = match ext {
        "json" => "application/json",
        "yaml" | "yml" | "toml" | "log" => "text/plain",
        "xml" => "application/xml",
        "html" | "htm" => "text/html",
        "svg" => "image/svg+xml",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "doc" => "application/msword",
        "xls" => "application/vnd.ms-excel",
        "ppt" => "application/vnd.ms-powerpoint",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "mp4" => "video/mp4",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "silk" => "audio/silk",
        _ => bail!("附件格式不支持；支持常见图片、PDF、Office 文档、文本、归档和音视频文件"),
    };
    let valid = match ext {
        "json" | "yaml" | "yml" | "toml" | "log" | "xml" | "html" | "htm" | "svg" => {
            !bytes.contains(&0)
                && std::str::from_utf8(bytes)
                    .is_ok_and(|text| ext != "svg" || text.contains("<svg"))
        }
        "silk" => {
            let payload = bytes.strip_prefix(&[2]).unwrap_or(bytes);
            payload.starts_with(b"#!SILK_V3") && payload.len() > b"#!SILK_V3".len()
        }
        "docx" | "xlsx" | "pptx" => detected == Some(mime) || detected == Some("application/zip"),
        "rar" => matches!(
            detected,
            Some("application/vnd.rar" | "application/x-rar-compressed")
        ),
        "wav" => matches!(detected, Some("audio/wav" | "audio/x-wav")),
        "flac" => matches!(detected, Some("audio/flac" | "audio/x-flac")),
        _ => detected == Some(mime),
    };
    if !valid {
        bail!("附件内容与扩展名不匹配");
    }
    Ok(mime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn workspace_send_accepts_documents_and_supported_qq_media() {
        for (name, bytes, mime) in [
            ("report.json", &b"{\"result\":42}"[..], "application/json"),
            (
                "clip.mp4",
                &b"\0\0\0\x18ftypisom\0\0\x02\0isomiso2"[..],
                "video/mp4",
            ),
            ("voice.silk", &b"\x02#!SILK_V3\x01\0\x01"[..], "audio/silk"),
        ] {
            let file = candidate_with_formats(name, bytes.to_vec(), true).unwrap();
            assert_eq!(file.metadata.mime, mime);
            assert_eq!(file.metadata.kind, DesktopAttachmentKind::File);
        }
        assert!(candidate_with_formats("fake.mp4", b"not video".to_vec(), true).is_err());
        assert!(candidate_with_formats("tool.exe", b"MZ binary".to_vec(), true).is_err());
        assert!(candidate("report.json", b"{}".to_vec()).is_err());
        assert!(workspace_file_mime("xls", Some("application/msword"), b"document").is_err());
        assert!(
            workspace_file_mime("doc", Some("application/x-ole-storage"), b"installer").is_err()
        );
    }

    #[test]
    fn channel_images_can_be_forwarded_without_automatic_reply_or_qq_image_capacity() {
        let root = std::env::temp_dir().join(format!(
            "avalon-forward-files-{:032x}",
            rand::random::<u128>()
        ));
        let store = FileStore::new(&root);
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        let mut bytes = cursor.into_inner();
        for source in [FileSource::Feishu, FileSource::Qq] {
            let target = if source == FileSource::Qq {
                bytes.resize(5 * 1024 * 1024, 0);
                Some(crate::channel::delivery::Target::Qq {
                    chat_id: "owner".into(),
                    message_id: "original".into(),
                })
            } else {
                None
            };
            let saved = store
                .save(SaveRequest {
                    bytes: &bytes,
                    original_name: "received.png",
                    declared_mime: Some("image/png"),
                    source,
                    session_id: None,
                    message_id: None,
                })
                .unwrap();
            let run = DesktopDeliveryRun::from_channel_files(
                &store,
                &[saved.path],
                source,
                target.as_ref(),
            );
            let files = run.input_files();
            assert_eq!(files.len(), 1);
            assert_eq!(run.reply_allowed(), target.is_some());
            if let Some(target) = target {
                assert!(!target.accepts(&files[0]));
            }
            assert_eq!(run.attachment_bytes(&files[0].id).unwrap().1, bytes);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn desktop_delivery_checks_format_size_and_name() {
        assert!(candidate("数字.csv", b"item,total\nexample,2\n".to_vec()).is_ok());
        assert!(candidate("../report.txt", b"data".to_vec()).is_err());
        assert!(candidate("NUL.txt", b"data".to_vec()).is_err());
        assert!(candidate("report.png", b"pretend image".to_vec()).is_err());
        assert!(candidate("report.txt", b"binary\0".to_vec()).is_err());
        assert!(candidate("report.csv", Vec::new()).is_err());
        assert!(validate_size(MAX_FILE_BYTES + 1).is_err());
    }

    #[test]
    fn desktop_delivery_accepts_selected_uploads_and_discards_uncommitted_snapshots() {
        let root =
            std::env::temp_dir().join(format!("avalon-delivery-{:032x}", rand::random::<u128>()));
        let store = FileStore::new(&root);
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        let bytes = cursor.into_inner();
        let upload = store
            .save(SaveRequest {
                bytes: &bytes,
                original_name: "selected.png",
                declared_mime: Some("image/png"),
                source: FileSource::Upload,
                session_id: None,
                message_id: None,
            })
            .unwrap();
        let run =
            DesktopDeliveryRun::from_uploads(&store, &[upload.path.clone(), upload.path.clone()])
                .unwrap();
        let files = run.input_files();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].kind, DesktopAttachmentKind::Image);
        let args = json!({"artifact_id": files[0].id, "caption": "已选图片"});
        assert!(DesktopDeliveryRun::default().attach(&args).is_err());
        run.attach(&args).unwrap();
        run.attach(&args).unwrap();
        let snapshot = run.snapshot(&store, "main_example").unwrap();
        assert_eq!(snapshot.metadata.attachments.len(), 1);
        let (_, path) = delivery_locator(&snapshot.metadata.attachments[0].id).unwrap();
        assert_eq!(store.read(&path).unwrap(), bytes);
        assert!(DesktopDeliveryRun::from_uploads(&store, std::slice::from_ref(&path)).is_err());
        drop(snapshot);
        assert!(store.resolve(&path).is_err());
        assert_eq!(store.read(&upload.path).unwrap(), bytes);
        std::fs::remove_dir_all(root).unwrap();
    }
}
