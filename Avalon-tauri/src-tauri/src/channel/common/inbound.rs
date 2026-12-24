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
}
impl InboundStore {
    pub(crate) fn new(data_root: &Path) -> Self {
        Self {
            root: data_root.join("channels/inbound-v1"),
            capacity: MAX_CLAIMS,
        }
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
        fs::create_dir_all(&self.root).context("无法打开入站领取记录，已暂停处理")?;
        let path = self.root.join(format!("{digest}.json"));
        match fs::symlink_metadata(&path) {
            Ok(_) => return Ok(false), // 包括空文件、损坏记录和未知目录，均保全并挡重。
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("无法核对入站领取记录，已暂停处理"),
        }
        let mut count = 0;
        for entry in fs::read_dir(&self.root).context("无法核对入站领取容量")? {
            entry.context("入站领取目录读取失败，已暂停处理")?;
            count += 1;
            if count >= self.capacity {
                bail!("入站领取记录已满，需人工核对，未删除旧记录");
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
