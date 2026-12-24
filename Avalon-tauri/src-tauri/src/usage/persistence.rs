//! 增量先提交到独立文件，再以 ID 合并。累计文件的 applied_deltas 与累计值同次提交，
//! 因而替换成功但清理失败、重启或重复回收均不会重复计数。
use super::{CacheUsage, ModelUsage, TokenUsage, UsageFile, UsageState};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize)]
pub(super) struct Delta {
    id: String,
    date: String,
    model: String,
    usage: ModelUsage,
}
impl Delta {
    pub(super) fn new(model: &str, usage: &TokenUsage, date: &str) -> Self {
        Self {
            id: format!("{:032x}", rand::random::<u128>()),
            date: date.into(),
            model: model.into(),
            usage: ModelUsage {
                input_tokens: usage.input_tokens as u64,
                output_tokens: usage.output_tokens as u64,
                total_tokens: usage.total_tokens as u64,
                reasoning_tokens: usage.reasoning_tokens as u64,
                cached_tokens: usage.cached_tokens as u64,
                cache_usage: usage.cache_usage,
                requests: 1,
                ..Default::default()
            },
        }
    }
    pub(super) fn apply(&self, file: &mut UsageFile) {
        if !file.applied_deltas.insert(self.id.clone()) {
            return;
        }
        let target = file
            .daily
            .entry(self.date.clone())
            .or_default()
            .entry(self.model.clone())
            .or_default();
        target.input_tokens += self.usage.input_tokens;
        target.output_tokens += self.usage.output_tokens;
        target.total_tokens += self.usage.total_tokens;
        target.reasoning_tokens += self.usage.reasoning_tokens;
        target.cached_tokens += self.usage.cached_tokens;
        CacheUsage::add_sample_totals(&mut target.cache_usage, self.usage.cache_usage);
        target.requests += self.usage.requests;
    }
}

fn read_original(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).context("读取用量原件失败，保留原件"),
    }
}

pub(super) fn recover(path: &Path, state: &mut UsageState) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).context("创建用量目录失败")?;
    let journal = path.with_extension("pending-v1");
    if !state.unsaved.is_empty() {
        fs::create_dir_all(&journal)?;
        while let Some(delta) = state.unsaved.last() {
            let dest = journal.join(format!("{}.json", delta.id));
            let bytes = serde_json::to_vec(delta)?;
            if dest.try_exists()? {
                ensure!(fs::read(&dest)? == bytes, "用量增量身份冲突，保留原件");
            } else {
                // 先写独占临时件，避免崩溃后的半个 JSON 冒充已提交增量。
                replace(&dest, &bytes, None)?;
            }
            state.unsaved.pop();
        }
    }
    // 增量保全不等待合并锁；即使另一个实例正在恢复，本次样本也已独立提交。
    // OS 锁随进程退出释放；与内存锁配合，覆盖多个实例和重启恢复。
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("usage-v1.lock"))?;
    lock.try_lock().context("用量合并正忙，增量已保全待重试")?;
    let original = read_original(path)?;
    let mut file: UsageFile = match &original {
        Some(bytes) => serde_json::from_slice(bytes).context("用量原件格式无效，增量已独立保全")?,
        None => UsageFile::default(),
    };
    let mut pending: Vec<PathBuf> = match fs::read_dir(&journal) {
        Ok(entries) => entries
            .map(|entry| entry.map(|e| e.path()))
            .collect::<std::io::Result<_>>()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    pending.retain(|p| p.extension().is_some_and(|s| s == "json"));
    pending.sort();
    let mut changed = false;
    for entry in &pending {
        ensure!(entry.symlink_metadata()?.is_file(), "用量增量类型异常");
        let delta: Delta = serde_json::from_slice(&fs::read(entry)?)?;
        ensure!(
            delta.id.len() == 32
                && delta.id.bytes().all(|b| b.is_ascii_hexdigit())
                && entry.file_stem().and_then(|s| s.to_str()) == Some(&delta.id),
            "用量增量身份异常"
        );
        changed |= !file.applied_deltas.contains(&delta.id);
        delta.apply(&mut file);
    }
    if changed {
        replace(
            path,
            &serde_json::to_vec_pretty(&file)?,
            original.as_deref(),
        )?;
    }
    state.view = file;
    // 只清理由已提交累计文件确认的增量。删除失败留待下次；其 ID 已在累计文件中。
    for entry in pending {
        if let Err(e) = fs::remove_file(entry) {
            log::warn!(target: "usage", "已合并用量增量暂无法清理，将按身份去重: {e}");
        }
    }
    Ok(())
}

fn replace(path: &Path, bytes: &[u8], expected: Option<&[u8]>) -> Result<()> {
    let tmp = path.with_extension(format!("{:032x}.tmp", rand::random::<u128>()));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        ensure!(
            read_original(path)?.as_deref() == expected,
            "用量原件已被外部修改，保留增量待重试"
        );
        fs::rename(&tmp, path).context("提交用量失败，保留原件和增量")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
