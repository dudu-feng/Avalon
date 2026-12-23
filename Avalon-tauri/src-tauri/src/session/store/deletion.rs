// 合法删除的持久意图：索引先落盘，重开只清理已确认且未变化的剩余材料。
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{files::ensure_safe_session_id, FileSessionStore};
use crate::{
    maintenance::backup::ensure_safe_path,
    session::{CompressedChunk, SessionStatus},
};

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    directory: bool,
    bytes: u64,
    sha256: Option<String>,
    created: Option<i128>,
    modified: Option<i128>,
}

#[derive(Serialize, Deserialize)]
struct DeleteIntent {
    version: u32,
    session_id: String,
    entries: BTreeMap<PathBuf, Entry>,
}

impl FileSessionStore {
    pub(super) fn delete_intent_path(&self, id: &str) -> PathBuf {
        self.session_path()
            .join(".delete-intents")
            .join(format!("{id}.json"))
    }

    pub(super) fn delete_archived_session(&self, id: &str) -> Result<()> {
        ensure_safe_session_id(id)?;
        ensure!(self.read_current()?.id != id, "当前会话不能删除");
        let root = self.session_path().canonicalize()?;
        let relative = PathBuf::from(".delete-intents").join(format!("{id}.json"));
        let path = root.join(&relative);
        ensure_safe_path(&root, &relative)?;
        let (intent, original) = if path.try_exists()? {
            let original = fs::read(&path).context("读取删除意图失败，剩余材料已保留")?;
            let intent: DeleteIntent =
                serde_json::from_slice(&original).context("删除意图损坏，无法确认剩余清理范围")?;
            (intent, original)
        } else {
            let index = self.history_dir().join(id).join("index.json");
            let data = self
                .read_session_file(&index)
                .context("会话非可信归档，无法删除")?;
            ensure!(
                data.id == id && data.status == SessionStatus::Archived,
                "会话非可信归档，无法删除"
            );
            // 保留原有坏摘要拒绝删除的保护，不能靠删除意图绕过。
            let chunks = self.history_dir().join(id).join("chunks");
            if chunks.try_exists()? {
                for item in fs::read_dir(chunks)? {
                    let file = item?.path();
                    if file.extension().is_some_and(|e| e == "json") {
                        let _: CompressedChunk = serde_json::from_slice(&fs::read(file)?)?;
                    }
                }
            }
            let intent = DeleteIntent {
                version: 1,
                session_id: id.into(),
                entries: snapshot(&root, id)?,
            };
            let bytes = serde_json::to_vec_pretty(&intent)?;
            publish_intent(&root, &path, &bytes)?;
            (intent, bytes)
        };
        validate_intent(&intent, id)?;
        // 缺失条目可能是上次已清理的材料；新增或任何原件变化均拒绝。
        for (relative, current) in snapshot(&root, id)? {
            ensure!(
                intent.entries.get(&relative) == Some(&current),
                "删除剩余材料已变化或包含同 ID 新数据，已保留: {}",
                relative.display()
            );
        }
        self.vector
            .delete_session(id)
            .context("记忆索引清理失败，会话原件已保留，请重试")?;
        for relative in scopes(id) {
            let dir = root.join(relative);
            if dir.try_exists()? {
                fs::remove_dir_all(&dir)
                    .with_context(|| format!("删除会话剩余目录失败，请重试: {}", dir.display()))?;
            }
        }
        ensure!(
            fs::read(&path)? == original,
            "删除意图在清理期间变化，已保留凭据"
        );
        fs::remove_file(&path).context("会话材料已清理，删除意图清理失败，请重试")?;
        Ok(())
    }
}

fn scopes(id: &str) -> [PathBuf; 2] {
    [
        PathBuf::from("history").join(id),
        PathBuf::from("artifacts").join(id),
    ]
}

fn validate_intent(intent: &DeleteIntent, id: &str) -> Result<()> {
    ensure!(
        intent.version == 1 && intent.session_id == id,
        "删除意图归属或版本不符"
    );
    let [history, artifacts] = scopes(id);
    ensure!(
        intent.entries.get(&history).is_some_and(|e| e.directory)
            && intent
                .entries
                .get(&history.join("index.json"))
                .is_some_and(|e| !e.directory && e.sha256.is_some()),
        "删除意图缺少原可信归档依据"
    );
    for relative in intent.entries.keys() {
        ensure!(
            relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
                && (relative.starts_with(&history) || relative.starts_with(&artifacts)),
            "删除意图超出会话范围"
        );
    }
    Ok(())
}

fn publish_intent(root: &Path, path: &Path, bytes: &[u8]) -> Result<()> {
    let relative = path.strip_prefix(root)?;
    ensure_safe_path(root, relative)?;
    fs::create_dir_all(path.parent().context("删除意图缺少父目录")?)?;
    let temp = super::files::temp_path(path);
    let result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        // 同目录独占发布，不接管现存凭据；不支持硬链接时安全失败。
        fs::hard_link(&temp, path).context("发布删除意图失败，原件已保留")?;
        Ok(())
    })();
    let _ = fs::remove_file(temp);
    result
}

fn snapshot(root: &Path, id: &str) -> Result<BTreeMap<PathBuf, Entry>> {
    let mut entries = BTreeMap::new();
    for relative in scopes(id) {
        collect(root, &relative, &mut entries)?;
    }
    Ok(entries)
}

fn collect(root: &Path, relative: &Path, entries: &mut BTreeMap<PathBuf, Entry>) -> Result<()> {
    ensure_safe_path(root, relative)?;
    let path = root.join(relative);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).context("核对删除材料失败"),
    };
    ensure!(
        !metadata.file_type().is_symlink() && (metadata.is_file() || metadata.is_dir()),
        "删除材料类型无法确认"
    );
    let created = timestamp(metadata.created());
    let mut entry = Entry {
        directory: metadata.is_dir(),
        bytes: 0,
        sha256: None,
        created,
        modified: None,
    };
    if metadata.is_dir() {
        for child in fs::read_dir(&path)? {
            collect(root, &relative.join(child?.file_name()), entries)?;
        }
    } else {
        let modified = timestamp(metadata.modified());
        let mut hash = Sha256::new();
        let mut file = fs::File::open(&path)?;
        let mut buffer = [0u8; 64 * 1024];
        let mut bytes = 0u64;
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
            bytes += count as u64;
        }
        let after = file.metadata()?;
        ensure!(
            bytes == metadata.len()
                && bytes == after.len()
                && timestamp(after.modified()) == modified
                && timestamp(after.created()) == created,
            "删除材料在核对期间变化，已保留"
        );
        entry.bytes = bytes;
        entry.modified = modified;
        entry.sha256 = Some(format!("{:x}", hash.finalize()));
    }
    entries.insert(relative.to_path_buf(), entry);
    Ok(())
}

fn timestamp(value: std::io::Result<SystemTime>) -> Option<i128> {
    value
        .ok()
        .map(|time| match time.duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_nanos() as i128,
            Err(error) => -(error.duration().as_nanos() as i128),
        })
}
