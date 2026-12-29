use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{ErrorKind, Read};
use std::path::Path;

use anyhow::{ensure, Result};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use super::{RawChunkContent, ACTIVE_SESSION_KEY};
use crate::session::{
    artifact, recall_origin_matches, Message, RecallAccess, RecallTarget, SessionStatus, TrustLevel,
};

const MAX_RAW_CHUNKS: usize = 64;
const MAX_RAW_ENTRIES: usize = 256;
pub(super) const MAX_RECORD_FILE: usize = 8 * 1024 * 1024;
pub(super) const MAX_SCAN_BYTES: usize = 32 * 1024 * 1024;
pub(super) const MAX_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;
const UNAVAILABLE: &str = "工具记录不可用或无法验证访问权限";

pub(super) fn read(
    root: &Path,
    session_id: &str,
    target: RecallTarget<'_>,
    access: RecallAccess<'_>,
) -> Result<String> {
    recall(root, session_id, target, access).map_err(|_| anyhow::anyhow!(UNAVAILABLE))
}

fn recall(
    root: &Path,
    session_id: &str,
    target: RecallTarget<'_>,
    access: RecallAccess<'_>,
) -> Result<String> {
    match &target {
        RecallTarget::Artifact(id) => ensure!(artifact::is_safe_id(id)),
        RecallTarget::Arguments {
            tool_call_id,
            run_id,
        } => {
            // 调用和运行 ID 只用于匹配磁盘记录，可以包含非文件名字符。
            ensure!(!tool_call_id.trim().is_empty());
            ensure!(run_id.is_none_or(|id| !id.trim().is_empty()));
        }
    }

    let (root, records) = records(root,session_id,&access)?;
    let mut found=None;
    find_record(records,&target,&mut found)?;

    let Some(RecallMessage {
        has_identifiable_source: true,
        message:
            Message::Tool {
                origin: Some(saved),
                arguments,
                artifact,
                ..
            },
    }) = found
    else {
        anyhow::bail!(UNAVAILABLE);
    };
    let current = match access {
        RecallAccess::Model(current) => current,
        RecallAccess::Desktop => &saved,
    };
    ensure!(recall_origin_matches(current, &saved));

    match target {
        RecallTarget::Arguments { .. } => {
            ensure!(!arguments.is_null());
            Ok(serde_json::to_string(&arguments)?)
        }
        RecallTarget::Artifact(id) => {
            let reference = artifact.ok_or_else(|| anyhow::anyhow!(UNAVAILABLE))?;
            ensure!(reference.bytes <= MAX_ARTIFACT_BYTES);
            let path = Path::new("artifacts")
                .join(session_id)
                .join(format!("{id}.txt"));
            let text = read_file(&root, &path, reference.bytes)?
                .ok_or_else(|| anyhow::anyhow!(UNAVAILABLE))?;
            ensure!(text.len() == reference.bytes && text.chars().count() == reference.chars);
            Ok(text)
        }
    }
}

fn records(root: &Path, session_id: &str, access: &RecallAccess<'_>) -> Result<(std::path::PathBuf, Vec<RecallMessage>)> {
    ensure!(artifact::is_safe_id(session_id));
    if let RecallAccess::Model(current) = &access {
        ensure!(current.trust == TrustLevel::Owner);
    }

    let root = root.canonicalize()?;
    let history = Path::new("history").join(session_id);
    let current_path = Path::new("current").join(format!("{ACTIVE_SESSION_KEY}.json"));
    let mut budget = MAX_SCAN_BYTES;
    let current: Option<RecallSession> = read_record_file(&root, &current_path, &mut budget)?
        .map(|text| serde_json::from_str(&text))
        .transpose()?;
    let session = match current {
        Some(data) if data.id == session_id && data.status == SessionStatus::Active => data,
        _ => {
            ensure!(matches!(access, RecallAccess::Desktop));
            let index = read_record_file(&root, &history.join("index.json"), &mut budget)?
                .ok_or_else(|| anyhow::anyhow!(UNAVAILABLE))?;
            let data: RecallSession = serde_json::from_str(&index)?;
            ensure!(data.id == session_id && data.status == SessionStatus::Archived);
            data
        }
    };

    let mut records = session.messages;
    let raw = history.join("raw");
    let chunks = raw_chunks(&root, &raw)?;
    if let Some(round) = session.compress_round {
        // 压缩先写 raw，再提交尾部。缺块或多出未提交的块都无法证明唯一性。
        ensure!(chunks.iter().copied().eq(1..=round));
    }
    for n in chunks {
        let chunk = n.to_string();
        let text = read_record_file(&root, &raw.join(format!("{chunk}.json")), &mut budget)?
            .ok_or_else(|| anyhow::anyhow!(UNAVAILABLE))?;
        let raw: RawChunkContent<RecallMessage> = serde_json::from_str(&text)?;
        if let RawChunkContent::Envelope(file) = &raw {
            ensure!(
                file.kind == "messages" && file.session_id == session_id && file.chunk == chunk
            );
        }
        records.extend(raw.into_messages());
    }

    Ok((root,records))
}

/// 批量预检复用与真实回读相同的来源、唯一性和扫描上限。
/// 正文核验也有总预算，放不下时保留预览，不提供无法保证的精简入口。
pub(super) fn available(root: &Path, session_id: &str, origin: &crate::session::MessageOrigin, pending: &[Message]) -> Result<std::collections::HashSet<String>> {
    let (root, mut saved) = records(root,session_id,&RecallAccess::Model(origin))?;
    for message in pending {
        saved.push(serde_json::from_value(serde_json::to_value(message)?)?);
    }
    let mut counts=std::collections::HashMap::new();
    for record in &saved {
        if let Message::Tool {artifact:Some(a),..}=&record.message {*counts.entry(a.id.as_str()).or_insert(0usize)+=1;}
    }
    let mut allowed=std::collections::HashSet::new();
    let mut bytes=MAX_SCAN_BYTES;
    for record in &saved {
        let Message::Tool {artifact:Some(a),origin:Some(saved_origin),..}=&record.message else {continue;};
        if !record.has_identifiable_source || counts.get(a.id.as_str())!=Some(&1) || !recall_origin_matches(origin,saved_origin)
            || !artifact::is_safe_id(&a.id) || a.bytes>MAX_ARTIFACT_BYTES || a.bytes>bytes {continue;}
        bytes-=a.bytes;
        let path=Path::new("artifacts").join(session_id).join(format!("{}.txt",a.id));
        if let Ok(Some(text))=read_file(&root,&path,a.bytes) {
            if text.len()==a.bytes && text.chars().count()==a.chars {allowed.insert(a.id.clone());}
        }
    }
    Ok(allowed)
}

#[derive(Deserialize)]
struct RecallSession {
    id: String,
    status: SessionStatus,
    compress_round: Option<usize>,
    #[serde(default, alias="turns", deserialize_with="super::turns::deserialize_messages")]
    messages: Vec<RecallMessage>,
}

struct RecallMessage {
    has_identifiable_source: bool,
    message: Message,
}

// 仅用于已验证轮次的展开视图；旧 JSON 仍从原始字段核实来源。
impl From<Message> for RecallMessage {
    fn from(message: Message) -> Self {
        let has_identifiable_source = matches!(&message, Message::Tool { origin: Some(o), .. } if o.trust != TrustLevel::Unknown);
        Self { message, has_identifiable_source }
    }
}

impl<'de> Deserialize<'de> for RecallMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        // MessageOrigin 的旧格式解码会把无法识别的来源或可信级别回退为默认值。
        // 回读需要验证磁盘记录的来源，不能把回退值当作证据。
        let has_identifiable_source = value.get("origin").is_some_and(identifiable_source);
        let message = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
        Ok(Self {
            has_identifiable_source,
            message,
        })
    }
}

pub(super) fn identifiable_source(origin: &Value) -> bool {
    fn source(raw: &str) -> Option<&'static str> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "desktop" | "app" => Some("desktop"),
            "task" | "scheduler" => Some("task"),
            "feishu" => Some("feishu"),
            "qq" => Some("qq"),
            "wecom" => Some("wecom"),
            _ => None,
        }
    }
    if let Some(trust) = origin.get("trust") {
        if !trust.as_str().is_some_and(|trust| {
            matches!(
                trust.trim().to_ascii_lowercase().as_str(),
                "owner" | "known" | "external" | "non_owner" | "non-owner" | "unknown"
            )
        }) {
            return false;
        }
    }
    let field = |key| {
        origin
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let mut identified = None;
    if let Some(raw) = origin.get("source") {
        let Some(parsed) = raw.as_str().and_then(source) else {
            return false;
        };
        identified = Some(parsed);
    }
    // 显式来源、旧 sender 与任务标识之间不得冲突；扩展字段不能替代这些证据。
    for key in ["sender_id", "sender"] {
        // 显式企微来源的裸 ID 可以包含冒号，不能再按其他渠道前缀推断。
        if identified == Some("wecom") && origin.get("source").is_some() { break; }
        if let Some(parsed) = field(key)
            .and_then(|id| id.split_once(':'))
            .and_then(|(prefix, _)| source(prefix))
        {
            if identified.is_some_and(|prior| prior != parsed) {
                return false;
            }
            identified = Some(parsed);
        }
    }
    if field("task_id").is_some() {
        if identified.is_some_and(|prior| prior != "task") {
            return false;
        }
        identified = Some("task");
    }
    if identified == Some("wecom") {
        let Some(bot) = field("bot_id") else { return false; };
        if origin.get("bot_id").and_then(Value::as_str) != Some(bot)
            || !matches!(field("chat_type"), Some("single" | "group"))
            || field("chat_id").is_none()
            || !field("sender_id").or_else(|| field("sender")).is_some_and(|sender| {
                crate::channel::contact::raw_sender_id("wecom", sender)
                    .is_some_and(|user| crate::channel::contact::wecom_contact_id(bot, user).is_some())
            }) {
            return false;
        }
    } else if origin.get("bot_id").is_some() {
        return false;
    }
    let legacy_channel = field("sender_id")
        .or_else(|| field("sender"))
        .and_then(|id| id.split_once(':'))
        .is_some_and(|(prefix, _)| matches!(source(prefix), Some("feishu" | "qq" | "wecom")));
    identified.is_some()
        && (origin.get("source").is_some() || legacy_channel || field("task_id").is_some())
}

fn find_record(
    messages: Vec<RecallMessage>,
    target: &RecallTarget<'_>,
    found: &mut Option<RecallMessage>,
) -> Result<()> {
    for record in messages {
        let Message::Tool {
            tool_call_id,
            origin,
            artifact,
            ..
        } = &record.message
        else {
            continue;
        };
        let matches = match target {
            RecallTarget::Artifact(id) => artifact.as_ref().is_some_and(|a| a.id == *id),
            RecallTarget::Arguments {
                tool_call_id: id,
                run_id,
            } => {
                tool_call_id == id
                    && run_id.is_none_or(|id| {
                        origin.as_ref().and_then(|origin| origin.run_id.as_deref()) == Some(id)
                    })
            }
        };
        if matches {
            // 同名记录即使来自不同来源或缺参数，也不能用于证明唯一性。
            ensure!(found.is_none());
            *found = Some(record);
        }
    }
    Ok(())
}

fn raw_chunks(root: &Path, path: &Path) -> Result<Vec<usize>> {
    let Some(meta) = checked_metadata(root, path)? else {
        return Ok(Vec::new());
    };
    ensure!(meta.is_dir());
    let mut chunks = Vec::new();
    for (index, entry) in fs::read_dir(root.join(path))?.enumerate() {
        ensure!(index < MAX_RAW_ENTRIES);
        let name = entry?.file_name();
        let Some(stem) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
            continue;
        };
        if !stem.is_empty() && stem.bytes().all(|byte| byte.is_ascii_digit()) {
            let number: usize = stem.parse()?;
            ensure!(stem == number.to_string() && chunks.len() < MAX_RAW_CHUNKS);
            chunks.push(number);
        }
    }
    chunks.sort_unstable();
    Ok(chunks)
}

fn read_record_file(root: &Path, path: &Path, budget: &mut usize) -> Result<Option<String>> {
    let text = read_file(root, path, MAX_RECORD_FILE.min(*budget))?;
    if let Some(text) = &text {
        *budget -= text.len();
    }
    Ok(text)
}

pub(super) fn read_file(root: &Path, path: &Path, limit: usize) -> Result<Option<String>> {
    let Some(meta) = checked_metadata(root, path)? else {
        return Ok(None);
    };
    ensure!(meta.is_file() && meta.len() <= limit as u64);
    let path = root.join(path);
    let file = open_file(&path)?;
    let opened = file.metadata()?;
    ensure!(opened.is_file() && !is_redirect(&opened) && opened.len() <= limit as u64);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(opened.dev() == meta.dev() && opened.ino() == meta.ino());
    }
    let mut text = String::new();
    file.take(limit as u64 + 1).read_to_string(&mut text)?;
    ensure!(text.len() <= limit);
    Ok(Some(text))
}

fn open_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    options.open(path)
}

pub(super) fn checked_metadata(root: &Path, path: &Path) -> Result<Option<Metadata>> {
    let mut full = root.to_path_buf();
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        ensure!(matches!(component, std::path::Component::Normal(_)));
        full.push(component);
        let meta = match full.symlink_metadata() {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure!(!is_redirect(&meta));
        if components.peek().is_none() {
            ensure!(full.canonicalize()? == full);
            return Ok(Some(meta));
        }
        ensure!(meta.is_dir());
    }
    anyhow::bail!(UNAVAILABLE)
}

pub(super) fn is_redirect(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

#[cfg(test)]
mod tests;
