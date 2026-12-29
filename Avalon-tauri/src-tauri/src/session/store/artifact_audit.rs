use std::collections::BTreeMap;
use std::fs::{self, DirEntry, Metadata, ReadDir};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use anyhow::{ensure, Result};
use serde::{de::DeserializeOwned, Deserialize};

use super::recall::{
    checked_metadata, is_redirect, read_file, MAX_ARTIFACT_BYTES, MAX_RECORD_FILE,
};
use super::{FileSessionStore, RawChunkContent, ACTIVE_SESSION_KEY};
use crate::session::{artifact::is_safe_id, ArtifactRef, Message, SessionStatus};

#[derive(Default)]
pub(crate) struct ArtifactAudit {
    pub files: usize,
    pub bytes: u64,
    pub references: usize,
    pub missing: usize,
    pub mismatch: usize,
    pub duplicate: usize,
    pub orphan_candidates: usize,
    pub incomplete: usize,
}

struct Budget {
    entries: usize,
    files: usize,
    bytes: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            entries: 4_096,
            files: 1_024,
            bytes: 32 * 1024 * 1024,
        }
    }
}

#[derive(Deserialize)]
struct SessionRecord {
    id: String,
    status: SessionStatus,
    compress_round: Option<usize>,
    #[serde(default, alias="turns", deserialize_with="super::turns::deserialize_messages")]
    messages: Vec<Message>,
}

type References = BTreeMap<PathBuf, Vec<ArtifactRef>>;
// 归档索引及 raw 目录在首次扫描时的元数据，用于复核孤立候选。
type Archives = BTreeMap<String, (Metadata, Option<Metadata>)>;

impl FileSessionStore {
    pub(crate) fn audit_artifacts(&self) -> ArtifactAudit {
        audit(&self.session_path(), Budget::default())
    }
}

fn audit(root: &Path, budget: Budget) -> ArtifactAudit {
    let root = match fs::symlink_metadata(root) {
        Ok(meta) if meta.is_dir() && !is_redirect(&meta) => root.canonicalize(),
        Err(error) if error.kind() == ErrorKind::NotFound => return ArtifactAudit::default(),
        _ => {
            return ArtifactAudit {
                incomplete: 1,
                ..Default::default()
            }
        }
    };
    let Ok(root) = root else {
        return ArtifactAudit {
            incomplete: 1,
            ..Default::default()
        };
    };
    let mut scan = Scan {
        root,
        budget,
        report: ArtifactAudit::default(),
    };
    let mut refs = References::new();
    let archived = scan.collect_references(&mut refs);
    for (path, references) in &refs {
        scan.report.duplicate += usize::from(references.len() > 1);
        if let Err(error) = scan.check_reference(path, references) {
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == ErrorKind::InvalidData)
            {
                scan.report.mismatch += 1;
            } else {
                scan.report.incomplete += 1;
            }
        }
    }
    scan.collect_orphans(&refs, &archived);
    if scan.report.orphan_candidates > 0 && scan.report.incomplete == 0 {
        scan.recheck_archives(&archived);
    }
    if scan.report.incomplete > 0 {
        scan.report.orphan_candidates = 0;
    }
    scan.report
}

struct Scan {
    root: PathBuf,
    budget: Budget,
    report: ArtifactAudit,
}

impl Scan {
    fn collect_references(&mut self, refs: &mut References) -> Archives {
        let path = Path::new("current").join(format!("{ACTIVE_SESSION_KEY}.json"));
        let active = match self.record::<SessionRecord>(&path) {
            Ok(Some((record, _)))
                if record.status == SessionStatus::Active && is_safe_id(&record.id) =>
            {
                self.collect_messages(&record.id, record.messages, refs);
                self.collect_raw(&record.id, record.compress_round, refs);
                Some(record.id)
            }
            Ok(None) => None,
            Ok(Some((record, _)))
                if record.status == SessionStatus::Inactive
                    && record.id.is_empty()
                    && record.messages.is_empty() =>
            {
                None
            }
            _ => {
                self.report.incomplete += 1;
                None
            }
        };

        let mut archived = Archives::new();
        let history = Path::new("history");
        let Some((mut entries, _)) = self.entries(history) else {
            return archived;
        };
        while let Some(entry) = self.next_entry(&mut entries) {
            let name = entry.file_name();
            let Some(id) = name.to_str().filter(|id| is_safe_id(id)) else {
                continue;
            };
            // 活跃会话的 index 是占位副本，raw 已经随 current 扫描。
            if active.as_deref() == Some(id) {
                continue;
            }
            let dir = history.join(id);
            if !self.is_directory(&dir) {
                continue;
            }
            match self.record::<SessionRecord>(&dir.join("index.json")) {
                Ok(Some((record, index)))
                    if record.id == id && record.status == SessionStatus::Archived =>
                {
                    self.collect_messages(id, record.messages, refs);
                    let raw = self.collect_raw(id, record.compress_round, refs);
                    archived.insert(id.to_owned(), (index, raw));
                }
                index => {
                    if !matches!(index, Ok(None)) {
                        self.report.incomplete += 1;
                    }
                    self.collect_raw(id, None, refs);
                }
            }
        }
        archived
    }

    fn collect_raw(
        &mut self,
        id: &str,
        round: Option<usize>,
        refs: &mut References,
    ) -> Option<Metadata> {
        let dir = Path::new("history").join(id).join("raw");
        let mut count = 0;
        let mut last = 0;
        let mut raw_dir = None;
        if let Some((mut entries, meta)) = self.entries(&dir) {
            raw_dir = Some(meta);
            while let Some(entry) = self.next_entry(&mut entries) {
                let name = entry.file_name();
                let Some(stem) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
                    continue;
                };
                if stem.is_empty() || !stem.bytes().all(|byte| byte.is_ascii_digit()) {
                    continue;
                }
                let Ok(n) = stem.parse::<usize>() else {
                    self.report.incomplete += 1;
                    continue;
                };
                if n == 0 || stem != n.to_string() {
                    self.report.incomplete += 1;
                    continue;
                }
                count += 1;
                last = last.max(n);
                match self.record::<RawChunkContent>(&dir.join(&name)) {
                    Ok(Some((raw, _))) if raw_matches(&raw, id, stem) => {
                        self.collect_messages(id, raw.into_messages(), refs);
                    }
                    _ => self.report.incomplete += 1,
                }
            }
        }
        if round.is_some_and(|round| count != round || last != round) {
            self.report.incomplete += 1;
        }
        raw_dir
    }

    fn recheck_archives(&mut self, archived: &Archives) {
        for (id, (index, raw)) in archived {
            let dir = Path::new("history").join(id);
            for (path, before) in [
                (dir.join("index.json"), Some(index)),
                (dir.join("raw"), raw.as_ref()),
            ] {
                match (before, checked_metadata(&self.root, &path)) {
                    (None, Ok(None)) => {}
                    (Some(before), Ok(Some(after))) if same_metadata(before, &after) => {}
                    _ => self.report.incomplete += 1,
                }
            }
        }
    }

    fn collect_messages(&mut self, id: &str, messages: Vec<Message>, refs: &mut References) {
        let dir = Path::new("artifacts").join(id);
        for message in messages {
            if let Message::Tool {
                artifact: Some(reference),
                ..
            } = message
            {
                self.report.references += 1;
                if is_safe_id(&reference.id) {
                    let path = dir.join(format!("{}.txt", reference.id));
                    refs.entry(path).or_default().push(reference);
                } else {
                    self.report.incomplete += 1;
                }
            }
        }
    }

    fn check_reference(&mut self, path: &Path, refs: &[ArtifactRef]) -> Result<()> {
        let Some(meta) = self.file_metadata(path)? else {
            self.report.missing += 1;
            return Ok(());
        };
        if refs
            .iter()
            .any(|reference| reference.bytes as u64 != meta.len())
        {
            self.report.mismatch += 1;
        } else {
            let text = self.read_text(path, &meta, MAX_ARTIFACT_BYTES)?;
            let chars = text.chars().count();
            if refs
                .iter()
                .any(|reference| reference.bytes != text.len() || reference.chars != chars)
            {
                self.report.mismatch += 1;
            }
        }
        Ok(())
    }

    fn collect_orphans(&mut self, refs: &References, archived: &Archives) {
        let artifacts = Path::new("artifacts");
        let Some((mut sessions, _)) = self.entries(artifacts) else {
            return;
        };
        while let Some(entry) = self.next_entry(&mut sessions) {
            let name = entry.file_name();
            let Some(id) = name.to_str().filter(|id| is_safe_id(id)) else {
                continue;
            };
            let dir = artifacts.join(id);
            if !self.is_directory(&dir) {
                continue;
            }
            let Some((mut entries, _)) = self.entries(&dir) else {
                continue;
            };
            while let Some(entry) = self.next_entry(&mut entries) {
                let name = entry.file_name();
                if !name
                    .to_str()
                    .and_then(|name| name.strip_suffix(".txt"))
                    .is_some_and(is_safe_id)
                {
                    continue;
                }
                let path = dir.join(&name);
                if !refs.contains_key(&path) {
                    match self.file_metadata(&path) {
                        // 活跃会话可能先写结果文件，再提交含引用的消息。
                        Ok(Some(_)) => {
                            self.report.orphan_candidates += usize::from(archived.contains_key(id))
                        }
                        _ => self.report.incomplete += 1,
                    }
                }
            }
        }
    }

    fn is_directory(&mut self, path: &Path) -> bool {
        match checked_metadata(&self.root, path) {
            Ok(Some(meta)) => meta.is_dir(),
            _ => {
                self.report.incomplete += 1;
                false
            }
        }
    }

    fn entries(&mut self, path: &Path) -> Option<(ReadDir, Metadata)> {
        match checked_metadata(&self.root, path) {
            Ok(Some(meta)) if meta.is_dir() => {
                if let Ok(entries) = fs::read_dir(self.root.join(path)) {
                    return Some((entries, meta));
                }
            }
            Ok(None) => return None,
            _ => {}
        }
        self.report.incomplete += 1;
        None
    }

    fn next_entry(&mut self, entries: &mut ReadDir) -> Option<DirEntry> {
        for entry in entries {
            if self.budget.entries == 0 {
                self.report.incomplete += 1;
                return None;
            }
            self.budget.entries -= 1;
            match entry {
                Ok(entry) => return Some(entry),
                Err(_) => self.report.incomplete += 1,
            }
        }
        None
    }

    fn file_metadata(&mut self, path: &Path) -> Result<Option<Metadata>> {
        ensure!(self.budget.files > 0);
        self.budget.files -= 1;
        let meta = checked_metadata(&self.root, path)?;
        if let Some(meta) = &meta {
            ensure!(meta.is_file());
            self.report.files += 1;
        }
        Ok(meta)
    }

    fn record<T: DeserializeOwned>(&mut self, path: &Path) -> Result<Option<(T, Metadata)>> {
        let Some(meta) = self.file_metadata(path)? else {
            return Ok(None);
        };
        let text = self.read_text(path, &meta, MAX_RECORD_FILE)?;
        Ok(Some((serde_json::from_str(&text)?, meta)))
    }

    fn read_text(&mut self, path: &Path, meta: &Metadata, max: usize) -> Result<String> {
        let len = usize::try_from(meta.len())?;
        ensure!(len <= max && len < self.budget.bytes);
        // 有界读取最多多读一个字节。读取失败时保守扣除整次读取的预算。
        self.budget.bytes -= len + 1;
        let text =
            read_file(&self.root, path, len)?.ok_or_else(|| anyhow::anyhow!("审计文件已消失"))?;
        self.budget.bytes += len + 1 - text.len();
        self.report.bytes += text.len() as u64;
        Ok(text)
    }
}

fn same_metadata(before: &Metadata, after: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if before.dev() != after.dev() || before.ino() != after.ino() {
            return false;
        }
    }
    before.is_file() == after.is_file()
        && before.is_dir() == after.is_dir()
        && before.len() == after.len()
        && before
            .modified()
            .is_ok_and(|time| after.modified().is_ok_and(|later| time == later))
}

fn raw_matches(raw: &RawChunkContent, id: &str, chunk: &str) -> bool {
    match raw {
        RawChunkContent::Envelope(file) => {
            file.kind == "messages" && file.session_id == id && file.chunk == chunk
        }
        RawChunkContent::Legacy(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("avalon-audit-{:032x}", rand::random::<u128>()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn write(&self, path: &str, content: &[u8]) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        fn json(&self, path: &str, value: Value) {
            self.write(path, &serde_json::to_vec(&value).unwrap());
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tool(id: &str, bytes: usize, chars: usize) -> Value {
        json!({
            "role": "tool", "time": "", "tool_call_id": id, "name": "read_file",
            "arguments": {}, "success": true, "content": "preview",
            "artifact": {"id": id, "bytes": bytes, "chars": chars}
        })
    }

    #[test]
    fn inventories_active_archive_and_raw_only_references() {
        let fs = Fixture::new();
        let current = json!({"id": "active", "status": "active", "compress_round": 1,
            "messages": [tool("good", 3, 1), tool("duplicate", 0, 0)]});
        fs.json("current/main.json", current.clone());
        fs.json("history/active/index.json", current);
        fs.json(
            "history/active/raw/1.json",
            json!({"kind": "messages", "session_id": "active",
            "chunk": "1", "messages": [tool("duplicate", 0, 0)]}),
        );
        fs.json(
            "history/archived/index.json",
            json!({"id": "archived", "status": "archived",
            "compress_round": 0, "messages": [tool("good", 1, 1), tool("chars", 3, 3),
            tool("bytes", 2, 2), tool("encoding", 1, 1), tool("missing", 1, 1)]}),
        );
        fs.json("history/raw_only/raw/1.json", json!([tool("raw", 1, 1)]));
        fs.write("artifacts/active/good.txt", "字".as_bytes());
        fs.write("artifacts/active/duplicate.txt", b"");
        fs.write("artifacts/archived/good.txt", b"x");
        fs.write("artifacts/archived/chars.txt", "字".as_bytes());
        fs.write("artifacts/archived/bytes.txt", b"x");
        fs.write("artifacts/archived/encoding.txt", &[0xff]);
        fs.write("artifacts/raw_only/raw.txt", b"x");
        fs.write("artifacts/archived/orphan.txt", b"untouched");
        fs.write("artifacts/active/inflight.txt", b"pending commit");
        fs.write("artifacts/untracked/unknown_session.txt", b"unclassified");

        let result = audit(&fs.0, Budget::default());
        assert_eq!(result.references, 9);
        assert_eq!(result.missing, 1);
        assert_eq!(result.mismatch, 3);
        assert_eq!(result.duplicate, 1);
        assert_eq!(result.orphan_candidates, 1);
        assert_eq!(result.incomplete, 0);
        assert_eq!(
            std::fs::read(fs.0.join("artifacts/archived/orphan.txt")).unwrap(),
            b"untouched"
        );
    }

    #[test]
    fn corrupt_records_and_missing_chunks_leave_a_partial_inventory() {
        let fs = Fixture::new();
        fs.write("current/main.json", b"broken current");
        fs.json(
            "history/archived/index.json",
            json!({"id": "archived", "status": "archived",
            "compress_round": 3, "messages": [tool("../unsafe", 1, 1)]}),
        );
        fs.json(
            "history/archived/raw/1.json",
            json!({"kind": "messages", "session_id": "wrong",
            "chunk": "1", "messages": [tool("wrong", 1, 1)]}),
        );
        fs.json("history/archived/raw/3.json", json!([tool("known", 1, 1)]));
        fs.json(
            "history/healthy/index.json",
            json!({"id": "healthy", "status": "archived"}),
        );
        fs.write("artifacts/healthy/orphan.txt", b"x");

        let result = audit(&fs.0, Budget::default());
        assert_eq!(result.incomplete, 4);
        assert_eq!(result.references, 2);
        assert_eq!(result.missing, 1);
        assert_eq!(result.orphan_candidates, 0);
        assert_eq!(
            std::fs::read(fs.0.join("current/main.json")).unwrap(),
            b"broken current"
        );
        assert_eq!(std::fs::read_dir(fs.0.join("current")).unwrap().count(), 1);
    }

    #[test]
    fn shares_entry_file_and_read_budgets_across_sources() {
        let fs = Fixture::new();
        fs.json(
            "current/main.json",
            json!({"id": "active", "status": "active", "messages": [tool("ok", 1, 1)]}),
        );
        fs.json("history/raw_only/raw/1.json", json!([]));
        fs.write("artifacts/active/ok.txt", b"x");
        fs.write("artifacts/untracked/orphan.txt", b"x");
        let current_len = std::fs::metadata(fs.0.join("current/main.json"))
            .unwrap()
            .len();

        let limited = audit(
            &fs.0,
            Budget {
                entries: 1,
                ..Budget::default()
            },
        );
        assert!(limited.incomplete > 0);
        assert_eq!(limited.orphan_candidates, 0);
        let limited = audit(
            &fs.0,
            Budget {
                files: 3,
                ..Budget::default()
            },
        );
        assert!(limited.incomplete > 0);
        assert_eq!(limited.orphan_candidates, 0);
        assert_eq!(limited.files, 2);
        let limited = audit(
            &fs.0,
            Budget {
                bytes: current_len as usize + 1,
                ..Budget::default()
            },
        );
        assert!(limited.incomplete > 0);
        assert_eq!(limited.bytes, current_len);
        assert_eq!(limited.missing, 0);
    }

    #[test]
    fn detects_archive_activation_and_new_raw_directory_before_reporting_candidates() {
        let fs = Fixture::new();
        fs.json(
            "history/old/index.json",
            json!({"id": "old", "status": "archived"}),
        );
        fs.write("artifacts/old/orphan.txt", b"x");
        let mut scan = Scan {
            root: fs.0.canonicalize().unwrap(),
            budget: Budget::default(),
            report: ArtifactAudit::default(),
        };
        let mut refs = References::new();
        let archived = scan.collect_references(&mut refs);
        scan.collect_orphans(&refs, &archived);
        assert_eq!(scan.report.orphan_candidates, 1);

        fs.json(
            "history/old/index.json",
            json!({"id": "old", "status": "active"}),
        );
        fs.json("history/old/raw/1.json", json!([]));
        scan.recheck_archives(&archived);
        assert_eq!(scan.report.incomplete, 2);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn rejects_redirected_artifact_directories() {
        let fs = Fixture::new();
        fs.json(
            "current/main.json",
            json!({"id": "active", "status": "active", "messages": [tool("ok", 1, 1)]}),
        );
        fs.write("outside/active/ok.txt", b"x");
        fs.write("outside/active/unreferenced.txt", b"x");
        #[cfg(unix)]
        std::os::unix::fs::symlink(fs.0.join("outside"), fs.0.join("artifacts")).unwrap();
        #[cfg(windows)]
        {
            let output = std::process::Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J", "artifacts", "outside"])
                .current_dir(&fs.0)
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output);
        }

        let result = audit(&fs.0, Budget::default());
        assert!(result.incomplete > 0);
        assert_eq!(result.files, 1);
        assert_eq!(
            result.missing + result.mismatch + result.orphan_candidates,
            0
        );
    }
}
