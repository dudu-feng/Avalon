//! 业务消息持久领取。领取后即使崩溃、结果未知或记录损坏，也不能自动重做。
//! 不保存正文、密钥或明文账号。当前不删除历史记录；容量满时暂停新领取。
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

const MAX_CLAIMS: usize = 100_000;
// 同进程多个处理器共用容量检查；跨进程同键的唯一性由 create_new 保证。
static CLAIM_LOCK: Mutex<()> = Mutex::new(());

pub(crate) struct InboundStore {
    root: PathBuf,
    capacity: usize,
    legacy_candidates: Option<Vec<PathBuf>>,
}

#[derive(PartialEq, serde::Serialize, serde::Deserialize)]
struct Layout {
    version: u32,
    data_root: PathBuf,
    legacy_launch_roots: Vec<PathBuf>,
    legacy_inbound_present: Vec<bool>,
}

fn layout_path(data_root: &Path) -> PathBuf {
    data_root.join("channels/inbound-layout-v2.json")
}

fn read_layout(data_root: &Path) -> Result<Option<Layout>> {
    let path = layout_path(data_root);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("无法读取渠道去重位置记录"),
    };
    anyhow::ensure!(
        meta.is_file() && meta.len() <= 65536,
        "渠道去重位置记录类型或大小异常"
    );
    let layout: Layout =
        serde_json::from_slice(&fs::read(path)?).context("渠道去重位置记录损坏，原件已保留")?;
    anyhow::ensure!(
        layout.version == 2 && layout.data_root == data_root,
        "渠道去重位置记录版本或归属不符"
    );
    anyhow::ensure!(
        layout.legacy_launch_roots.len() <= 32
            && layout.legacy_launch_roots.iter().all(|p| p.is_absolute())
            && layout.legacy_inbound_present.len() == layout.legacy_launch_roots.len(),
        "旧渠道去重位置记录不完整"
    );
    Ok(Some(layout))
}

fn record_directory_exists(path: &Path) -> Result<bool> {
    match fs::metadata(path) {
        Ok(meta) => {
            anyhow::ensure!(
                meta.is_dir(),
                "渠道去重记录目录类型异常: {}",
                path.display()
            );
            // 元数据可见不代表目录可读；只探测首项，不遍历整份历史记录。
            fs::read_dir(path)
                .and_then(|mut entries| entries.next().transpose())
                .with_context(|| format!("无法读取渠道去重记录目录: {}", path.display()))?;
            Ok(true)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("无法访问渠道去重记录: {}", path.display())),
    }
}

/// 仅查已知位置，不搜索整盘。缺少旧记录是正常情况；曾有记录的位置丢失则停止。
fn resolve_layout(data_root: &Path, candidates: &[PathBuf]) -> Result<(Layout, bool)> {
    anyhow::ensure!(data_root.is_absolute(), "数据根必须为绝对路径");
    record_directory_exists(&data_root.join("channels/inbound-v1"))?;
    let previous = read_layout(data_root)?;
    let mut roots = Vec::new();
    let current = data_root
        .canonicalize()
        .unwrap_or_else(|_| data_root.to_owned());
    let mut add = |root: &Path, required: bool| -> Result<()> {
        let present = record_directory_exists(&root.join("channels/inbound-v1"))?;
        anyhow::ensure!(
            !required || present,
            "已知旧渠道去重记录目录缺失: {}",
            root.display()
        );
        if present {
            let root = root.canonicalize().context("无法定位旧渠道去重记录目录")?;
            if root != current && !roots.contains(&root) {
                roots.push(root);
            }
        }
        Ok(())
    };
    if let Some(old) = &previous {
        for (root, present) in old
            .legacy_launch_roots
            .iter()
            .zip(&old.legacy_inbound_present)
        {
            add(root, *present)?;
        }
    }
    for root in candidates {
        anyhow::ensure!(root.is_absolute(), "旧渠道自动查找位置必须为绝对路径");
        add(root, false)?;
    }
    anyhow::ensure!(roots.len() <= 32, "旧渠道去重位置超过自动接续上限");
    roots.sort();
    let layout = Layout {
        version: 2,
        data_root: data_root.to_owned(),
        legacy_inbound_present: vec![true; roots.len()],
        legacy_launch_roots: roots,
    };
    let changed = previous.as_ref() != Some(&layout);
    Ok((layout, changed))
}

/// 设置只读查询真实异常，打开设置不创建去重目录或登记文件。
pub(crate) fn storage_error(data_root: &Path, candidates: &[PathBuf]) -> Option<String> {
    resolve_layout(data_root, candidates)
        .err()
        .map(|e| format!("{e:#}"))
}

/// 第一条渠道消息前自动登记旧位置，原件不搬移。跨进程锁避免并发漏掉已发现的位置。
fn prepare_layout(data_root: &Path, candidates: &[PathBuf]) -> Result<(Layout, fs::File)> {
    resolve_layout(data_root, candidates)?;
    let path = layout_path(data_root);
    fs::create_dir_all(path.parent().context("渠道数据目录无效")?)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(data_root.join("channels/inbound-layout.lock"))?;
    lock.lock().context("无法锁定渠道去重位置记录")?;
    let (layout, changed) = resolve_layout(data_root, candidates)?;
    if changed {
        let body = serde_json::to_vec_pretty(&layout)?;
        anyhow::ensure!(body.len() <= 65536, "渠道去重位置记录超过大小限制");
        let tmp = path.with_extension(format!("{:032x}.tmp", rand::random::<u128>()));
        let result = (|| -> Result<()> {
            let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            file.write_all(&body)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, &path).context("保存渠道去重位置记录失败")?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result?;
    }
    Ok((layout, lock))
}
impl InboundStore {
    pub(crate) fn new(data_root: &Path) -> Self {
        Self {
            root: data_root.join("channels/inbound-v1"),
            capacity: MAX_CLAIMS,
            legacy_candidates: None,
        }
    }
    pub(crate) fn with_auto_layout(data_root: &Path, candidates: Vec<PathBuf>) -> Self {
        let mut store = Self::new(data_root);
        store.legacy_candidates = Some(candidates);
        store
    }
    pub(crate) fn claim(
        &self,
        channel: &str,
        app: &str,
        chat_type: &str,
        chat: &str,
        message: &str,
    ) -> Result<bool> {
        // 缺可靠业务锚点时拒绝，不能用正文或外层事件推测一条新指令。
        if channel.is_empty()
            || app.is_empty()
            || chat_type.is_empty()
            || chat.is_empty()
            || message.is_empty()
        {
            bail!("入站缺少可靠的账号或业务消息锚点，已暂停处理");
        }
        let encoded = serde_json::to_vec(&(1u8, channel, app, chat_type, chat, message))?;
        let digest = hex::encode(Sha256::digest(encoded));
        let _lock = CLAIM_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut roots = vec![self.root.clone()];
        let _layout_lock = if let Some(candidates) = &self.legacy_candidates {
            let data_root = self
                .root
                .parent()
                .and_then(Path::parent)
                .context("入站根无效")?;
            let (layout, lock) = prepare_layout(data_root, candidates)
                .context("渠道消息去重记录暂不可用，已暂停收信")?;
            for launch_root in layout.legacy_launch_roots {
                roots.push(launch_root.join("channels/inbound-v1"));
            }
            Some(lock)
        } else {
            None
        };
        // 已知旧位置直接参与查询，保留原字节，未知占位同样挡重。
        for root in &roots {
            match fs::symlink_metadata(root.join(format!("{digest}.json"))) {
                Ok(_) => return Ok(false),
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e).context("旧入站记录无法核对，已暂停处理"),
            }
        }
        fs::create_dir_all(&self.root).context("无法打开入站领取记录，已暂停处理")?;
        let path = self.root.join(format!("{digest}.json"));
        match fs::symlink_metadata(&path) {
            Ok(_) => return Ok(false), // 包括空文件、损坏记录和未知目录，均保全并挡重。
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("无法核对入站领取记录，已暂停处理"),
        }
        let mut count = 0;
        for root in &roots {
            let entries = match fs::read_dir(root) {
                Ok(entries) => entries,
                Err(e) if e.kind() == ErrorKind::NotFound && root != &self.root => continue,
                Err(e) => return Err(e).context("无法核对入站领取容量"),
            };
            for entry in entries {
                entry.context("入站领取目录读取失败，已暂停处理")?;
                count += 1;
                if count >= self.capacity {
                    bail!("入站领取记录已满，需人工核对，未删除旧记录");
                }
            }
        }
        let mut record = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(false),
            Err(e) => return Err(e).context("入站领取写入失败，已暂停处理"),
        };
        // 写失败保留占位，不撤销领取，避免未知提交在重试时产生副作用。
        let body = serde_json::to_vec(&serde_json::json!({
            "version": 1, "key": digest, "claimed_at": chrono::Utc::now().to_rfc3339(),
            "state": "claimed_do_not_replay",
        }))?;
        record
            .write_all(&body)
            .context("入站领取记录写入未完成，未执行消息")?;
        record
            .sync_all()
            .context("入站领取记录同步失败，未执行消息")?;
        Ok(true)
    }
}

#[cfg(test)]
#[path = "inbound_review8.rs"]
mod review8;

#[cfg(test)]
mod review7_c {
    use super::*;
    struct Root(PathBuf);
    impl Root {
        fn new() -> Self {
            let root = std::env::temp_dir()
                .join(format!("avalon-inbound-{:032x}", rand::random::<u128>()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn claims_survive_reopen_corruption_and_cache_capacity() {
        let root = Root::new();
        let store = InboundStore::new(&root.0);
        for i in 0..1030 {
            assert!(store
                .claim("qq", "app", "group", "chat", &format!("m{i}"))
                .unwrap());
        }
        let reopened = InboundStore::new(&root.0);
        assert!(!reopened.claim("qq", "app", "group", "chat", "m0").unwrap());
        for entry in fs::read_dir(&store.root).unwrap() {
            fs::write(entry.unwrap().path(), b"damaged").unwrap();
        }
        assert!(!reopened.claim("qq", "app", "group", "chat", "m0").unwrap());
        assert!(!reopened
            .claim("qq", "app", "group", "chat", "m1029")
            .unwrap());
    }
    #[test]
    fn tuple_encoding_separates_chat_types_and_delimiters() {
        let root = Root::new();
        let store = InboundStore::new(&root.0);
        assert!(store.claim("qq", "app", "c2c", "a:b", "c").unwrap());
        assert!(store.claim("qq", "app", "c2c", "a", "b:c").unwrap());
        assert!(store.claim("qq", "app", "group", "a:b", "c").unwrap());
        assert!(store.claim("qq", "other", "c2c", "a:b", "c").unwrap());
    }
    #[test]
    fn capacity_and_write_errors_preserve_claims_and_pause_new_work() {
        let root = Root::new();
        let mut store = InboundStore::new(&root.0);
        store.capacity = 1;
        assert!(store.claim("qq", "app", "c2c", "chat", "m1").unwrap());
        assert!(store.claim("qq", "app", "c2c", "chat", "m2").is_err());
        assert!(!store.claim("qq", "app", "c2c", "chat", "m1").unwrap());
        fs::remove_dir_all(&store.root).unwrap();
        fs::write(root.0.join("channels"), b"blocked").unwrap_err();
        // 以同名文件阻断存储根，普通消息不能越过领取失败执行。
        fs::remove_dir(root.0.join("channels")).unwrap();
        fs::write(root.0.join("channels"), b"blocked").unwrap();
        assert!(store.claim("qq", "app", "c2c", "chat", "m2").is_err());
        assert_eq!(fs::read(root.0.join("channels")).unwrap(), b"blocked");
    }
}
