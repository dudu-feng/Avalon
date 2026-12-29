// 分块历史：只读取已提交范围，写入失败或进程中断的额外块需隔离后再重试。

use anyhow::{Context, Result};

use super::{dedup_keep_order, FileSessionStore, RawChunkContent, RawChunkFile};
use crate::session::types::Message;

impl FileSessionStore {
    pub(super) fn write_raw_chunk(
        &self,
        session_id: &str,
        chunk: usize,
        messages: &[Message],
    ) -> Result<()> {
        let raw_dir = self.history_dir().join(session_id).join("raw");
        std::fs::create_dir_all(&raw_dir)?;
        let path = raw_dir.join(format!("{chunk}.json"));
        anyhow::ensure!(!path.try_exists()?, "原始块已存在，拒绝覆盖未确认的数据");
        self.write_atomic(&path, &super::turns::encode_raw(messages)?)
    }

    pub(super) fn write_legacy_raw_chunk(
        &self,
        session_id: &str,
        chunk: usize,
        messages: &[Message],
    ) -> Result<()> {
        let path = self.history_dir().join(session_id).join("raw").join(format!("{chunk}.json"));
        anyhow::ensure!(!path.try_exists()?, "原始块已存在，拒绝覆盖未确认的数据");
        // 未执行维护的旧会话可能仍有无法分轮的早期消息，原样归档，不推断身份。
        let mut artifact_ids: Vec<String> = messages
            .iter()
            .filter_map(|m| match m {
                Message::Tool {
                    artifact: Some(a), ..
                } => Some(a.id.clone()),
                _ => None,
            })
            .collect();
        dedup_keep_order(&mut artifact_ids);
        let raw = RawChunkFile {
            kind: "messages".into(),
            session_id: session_id.into(),
            chunk: chunk.to_string(),
            created_at: chrono::Local::now().to_rfc3339(),
            messages: messages.to_vec(),
            artifact_ids,
        };
        self.write_atomic(&path, &serde_json::to_vec_pretty(&raw)?)
    }

    /// 只接受规范数字 .json；临时文件和非块文件不参与编号。
    pub(super) fn raw_chunk_nums(&self, id: &str) -> Result<Vec<u64>> {
        let raw_dir = self.history_dir().join(id).join("raw");
        let entries = match std::fs::read_dir(&raw_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).context("读取原始历史目录失败"),
        };
        let mut nums = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".json")) else {
                continue;
            };
            if let Ok(n) = stem.parse::<u64>() {
                anyhow::ensure!(
                    n > 0 && n.to_string() == stem && entry.file_type()?.is_file(),
                    "原始历史块文件名或类型异常"
                );
                nums.push(n);
            }
        }
        nums.sort_unstable();
        Ok(nums)
    }

    pub(super) fn committed_chunk_nums(&self, id: &str, round: usize) -> Result<Vec<u64>> {
        let mut nums = self.raw_chunk_nums(id)?;
        nums.retain(|&n| n <= round as u64);
        for (index, &n) in nums.iter().enumerate() {
            anyhow::ensure!(
                n == index as u64 + 1,
                crate::session::SessionStructureError(format!("原始历史缺失块 {}", index + 1))
            );
        }
        anyhow::ensure!(
            nums.len() == round,
            crate::session::SessionStructureError(format!("原始历史缺失块 {}", nums.len() + 1))
        );
        Ok(nums)
    }

    pub(super) fn read_raw_chunk(&self, id: &str, n: u64) -> Result<Vec<Message>> {
        let root = self
            .history_dir()
            .parent()
            .context("历史目录无效")?
            .to_owned();
        let mut budget = super::recall::MAX_SCAN_BYTES;
        Self::read_owned_raw(&root, id, n, &mut budget)
    }

    /// 普通历史与梦境取证共用限额、路径和信封归属规则。
    pub(crate) fn read_owned_raw(
        root: &std::path::Path,
        id: &str,
        n: u64,
        budget: &mut usize,
    ) -> Result<Vec<Message>> {
        super::files::ensure_safe_session_id(id)?;
        anyhow::ensure!(n > 0, "原始历史块号无效");
        let path = std::path::Path::new("history")
            .join(id)
            .join("raw")
            .join(format!("{n}.json"));
        let content = Self::read_bounded_record(root, &path, budget)?;
        let raw: RawChunkContent = serde_json::from_str(&content).context(
            crate::session::SessionStructureError("解析原始历史块失败".into()),
        )?;
        if let RawChunkContent::Envelope(file) = &raw {
            anyhow::ensure!(
                file.kind == "messages" && file.session_id == id && file.chunk == n.to_string(),
                crate::session::SessionStructureError("原始历史块归属不符".into())
            );
        }
        let messages = raw.into_messages();
        anyhow::ensure!(!messages.is_empty(), crate::session::SessionStructureError("原始历史块为空".into()));
        Ok(messages)
    }

    pub(crate) fn read_bounded_record(
        root: &std::path::Path,
        relative: &std::path::Path,
        budget: &mut usize,
    ) -> Result<String> {
        let root = root.canonicalize()?;
        let text =
            super::recall::read_file(&root, relative, super::recall::MAX_RECORD_FILE.min(*budget))?
                .context("历史文件不可用")?;
        *budget -= text.len();
        Ok(text)
    }

    /// 校验整个已提交范围；不读取写入后尚未提交的额外块。
    pub(crate) fn check_committed_raw(
        root: &std::path::Path,
        id: &str,
        round: usize,
    ) -> Result<()> {
        super::files::ensure_safe_session_id(id)?;
        anyhow::ensure!(round <= 4096, "已提交历史范围超出预检上限");
        let root = root.canonicalize()?;
        for n in 1..=round {
            let relative = std::path::Path::new("history")
                .join(id)
                .join("raw")
                .join(format!("{n}.json"));
            let meta =
                super::recall::checked_metadata(&root, &relative)?.context("原始历史缺失块")?;
            anyhow::ensure!(
                meta.is_file() && meta.len() <= super::recall::MAX_RECORD_FILE as u64,
                "原始历史块类型或大小异常"
            );
        }
        Ok(())
    }

    pub(super) fn load_history_chunk(
        &self,
        id: &str,
        before_chunk: Option<u64>,
    ) -> Result<(Option<u64>, Vec<Message>, bool)> {
        let data = self.locate_session(id)?;
        let nums = self.committed_chunk_nums(id, data.compress_round)?;
        let target = nums
            .iter()
            .rev()
            .find(|&&n| before_chunk.is_none_or(|b| n < b))
            .copied();
        let Some(n) = target else {
            return Ok((None, Vec::new(), false));
        };
        Ok((Some(n), self.read_raw_chunk(id, n)?, n > 1))
    }

    /// 仅写者调用。额外文件保存在隔离目录，不覆盖，也不把它计入已提交历史。
    pub(super) fn recover_uncommitted_raw(&self, id: &str, round: usize) -> Result<()> {
        self.committed_chunk_nums(id, round)?;
        for n in self
            .raw_chunk_nums(id)?
            .into_iter()
            .filter(|&n| n > round as u64)
        {
            let path = self
                .history_dir()
                .join(id)
                .join("raw")
                .join(format!("{n}.json"));
            self.preserve_file(&path, "uncommitted", true)?;
        }
        Ok(())
    }
}
