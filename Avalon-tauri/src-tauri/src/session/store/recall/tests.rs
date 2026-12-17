use std::path::PathBuf;

use serde_json::json;

use super::*;
use crate::session::{ArtifactRef, MessageOrigin, MessageSource, TrustLevel};

const SESSION: &str = "main_test";
const ACTIVE: &str = "current/main.json";
const INDEX: &str = "history/main_test/index.json";
const RAW: &str = "history/main_test/raw";

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("avalon-recall-{:032x}", rand::random::<u128>()));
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

    fn session(&self, path: &str, status: SessionStatus, round: usize, messages: Vec<Value>) {
        self.json(
            path,
            json!({
                "id": SESSION, "status": status, "compress_round": round, "messages": messages,
            }),
        );
    }

    fn artifact(&self, id: &str, text: &str) -> ArtifactRef {
        artifact::write(&self.0, SESSION, id, text).unwrap()
    }

    fn read(&self, target: RecallTarget<'_>, access: RecallAccess<'_>) -> Result<String> {
        super::read(&self.0, SESSION, target, access)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tool(origin: impl serde::Serialize, artifact: Option<&ArtifactRef>) -> Value {
    json!({
        "role": "tool", "time": "", "tool_call_id": "call/1", "name": "read_file",
        "arguments": {"path": "文件📄"}, "success": true, "content": "preview",
        "artifact": artifact, "origin": origin,
    })
}

fn args(run_id: Option<&str>) -> RecallTarget<'_> {
    RecallTarget::Arguments {
        tool_call_id: "call/1",
        run_id,
    }
}

#[test]
fn active_model_reads_only_its_own_session_and_origin() {
    let fs = Fixture::new();
    let reference = fs.artifact("call_1", "原文📄\r\n终");
    let mut origin = MessageOrigin::new(MessageSource::Feishu, TrustLevel::Owner);
    origin.sender_id = Some("alice".into());
    origin.chat_id = Some("group_a".into());
    origin.run_id = Some("saved_run".into());
    fs.session(
        ACTIVE,
        SessionStatus::Active,
        0,
        vec![tool(&origin, Some(&reference))],
    );
    // The backup may hold an older copy of the same active messages.
    fs.session(
        INDEX,
        SessionStatus::Active,
        0,
        vec![tool(&origin, Some(&reference))],
    );
    let mut current = origin.clone();
    current.run_id = Some("new_run".into());
    assert_eq!(
        fs.read(
            RecallTarget::Artifact("call_1"),
            RecallAccess::Model(&current)
        )
        .unwrap(),
        "原文📄\r\n终"
    );
    assert_eq!(
        fs.read(args(Some("saved_run")), RecallAccess::Model(&current))
            .unwrap(),
        r#"{"path":"文件📄"}"#
    );
    current.chat_id = Some("group_b".into());
    assert!(fs.read(args(None), RecallAccess::Model(&current)).is_err());
    current = origin.clone();
    current.sender_id = Some("bob".into());
    assert!(fs.read(args(None), RecallAccess::Model(&current)).is_err());
    current = origin.clone();
    current.source = MessageSource::Qq;
    assert!(fs.read(args(None), RecallAccess::Model(&current)).is_err());
    assert!(super::read(&fs.0, "other", args(None), RecallAccess::Model(&origin)).is_err());
}

#[test]
fn desktop_can_read_a_known_sender_but_model_cannot_recall_as_them() {
    let fs = Fixture::new();
    let origin = MessageOrigin::from_value(json!({
        "trust": "known", "sender_id": "qq:somebody", "chat_id": "group_a",
    }));
    assert!(recall_origin_matches(&origin, &origin));
    fs.session(
        ACTIVE,
        SessionStatus::Active,
        0,
        vec![tool(
            json!({
                "trust": "known", "sender_id": "qq:somebody", "chat_id": "group_a",
            }),
            None,
        )],
    );
    assert!(fs.read(args(None), RecallAccess::Desktop).is_ok());
    assert!(fs.read(args(None), RecallAccess::Model(&origin)).is_err());
}

#[test]
fn archived_recall_checks_envelopes_legacy_chunks_and_call_ambiguity() {
    let fs = Fixture::new();
    let reference = fs.artifact("call_1", "raw body");
    let mut origin = MessageOrigin::desktop_owner();
    origin.run_id = Some("first".into());
    fs.json(
        &format!("{RAW}/1.json"),
        json!({
            "kind": "messages", "session_id": SESSION, "chunk": "1",
            "messages": [tool(&origin, Some(&reference))],
        }),
    );
    origin.run_id = Some("second".into());
    let mut second = tool(&origin, None);
    second["arguments"] = json!({});
    fs.json(&format!("{RAW}/2.json"), json!([second]));
    fs.write(&format!("{RAW}/merged_1_2.json"), b"ignored summary");
    fs.session(INDEX, SessionStatus::Archived, 2, vec![]);
    assert_eq!(
        fs.read(RecallTarget::Artifact("call_1"), RecallAccess::Desktop)
            .unwrap(),
        "raw body"
    );
    assert_eq!(
        fs.read(args(Some("second")), RecallAccess::Desktop)
            .unwrap(),
        "{}"
    );
    assert!(fs.read(args(None), RecallAccess::Desktop).is_err());
    assert!(fs
        .read(args(Some("second")), RecallAccess::Model(&origin))
        .is_err());

    fs.json(
        &format!("{RAW}/2.json"),
        json!([tool(Value::Null, Some(&reference))]),
    );
    assert!(fs
        .read(RecallTarget::Artifact("call_1"), RecallAccess::Desktop)
        .is_err());
    fs.json(
        &format!("{RAW}/2.json"),
        json!({ "kind": "messages", "session_id": "other", "chunk": "2" }),
    );
    assert!(fs
        .read(RecallTarget::Artifact("call_1"), RecallAccess::Desktop)
        .is_err());
}

#[test]
fn rejects_unverifiable_origins_missing_arguments_and_invalid_artifacts() {
    let fs = Fixture::new();
    let mut reference = fs.artifact("call_1", "文📄");
    let caller = MessageOrigin::desktop_owner();
    assert!(fs
        .read(RecallTarget::Artifact("call_1"), RecallAccess::Desktop)
        .is_err());
    for origin in [
        Value::Null,
        json!({}),
        json!({"source":"invalid"}),
        json!({"source":"desktop", "trust":"invalid"}),
    ] {
        fs.session(
            ACTIVE,
            SessionStatus::Active,
            0,
            vec![tool(origin, Some(&reference))],
        );
        assert!(fs
            .read(
                RecallTarget::Artifact("call_1"),
                RecallAccess::Model(&caller)
            )
            .is_err());
        assert!(fs.read(args(None), RecallAccess::Desktop).is_err());
    }

    let mut record = tool(&caller, Some(&reference));
    record.as_object_mut().unwrap().remove("arguments");
    fs.session(ACTIVE, SessionStatus::Active, 0, vec![record]);
    assert!(fs.read(args(None), RecallAccess::Desktop).is_err());
    assert!(fs
        .read(RecallTarget::Artifact("../call_1"), RecallAccess::Desktop)
        .is_err());
    assert!(super::read(&fs.0, "../main_test", args(None), RecallAccess::Desktop).is_err());
    fs.write("artifacts/main_test/call_1.txt", &[0xff; 7]);
    assert!(fs
        .read(RecallTarget::Artifact("call_1"), RecallAccess::Desktop)
        .is_err());
    fs.write("artifacts/main_test/call_1.txt", b"changed length");
    assert!(fs
        .read(RecallTarget::Artifact("call_1"), RecallAccess::Desktop)
        .is_err());
    reference.bytes = MAX_ARTIFACT_BYTES + 1;
    fs.session(
        ACTIVE,
        SessionStatus::Active,
        0,
        vec![tool(&caller, Some(&reference))],
    );
    assert!(fs
        .read(RecallTarget::Artifact("call_1"), RecallAccess::Desktop)
        .is_err());
}

#[test]
fn reads_a_full_artifact_at_the_byte_limit() {
    let fs = Fixture::new();
    let body = "x".repeat(MAX_ARTIFACT_BYTES);
    let reference = fs.artifact("call_1", &body);
    fs.session(
        ACTIVE,
        SessionStatus::Active,
        0,
        vec![tool(MessageOrigin::desktop_owner(), Some(&reference))],
    );
    assert_eq!(
        fs.read(RecallTarget::Artifact("call_1"), RecallAccess::Desktop)
            .unwrap(),
        body
    );
}

#[test]
fn incomplete_or_oversized_scan_fails_closed_and_preserves_files() {
    let fs = Fixture::new();
    let origin = MessageOrigin::desktop_owner();
    fs.session(ACTIVE, SessionStatus::Active, 1, vec![tool(&origin, None)]);
    assert!(fs.read(args(None), RecallAccess::Desktop).is_err());
    fs.write(&format!("{RAW}/1.json"), b"broken raw");
    assert!(fs.read(args(None), RecallAccess::Desktop).is_err());
    let raw_file = fs.0.join(RAW).join("1.json");
    assert_eq!(std::fs::read(&raw_file).unwrap(), b"broken raw");
    File::options()
        .write(true)
        .open(&raw_file)
        .unwrap()
        .set_len(MAX_RECORD_FILE as u64 + 1)
        .unwrap();
    assert!(fs.read(args(None), RecallAccess::Desktop).is_err());

    fs.write(ACTIVE, b"broken current");
    assert_eq!(
        fs.read(args(None), RecallAccess::Desktop)
            .unwrap_err()
            .to_string(),
        UNAVAILABLE
    );
    assert_eq!(std::fs::read(fs.0.join(ACTIVE)).unwrap(), b"broken current");
    assert_eq!(std::fs::read_dir(fs.0.join("current")).unwrap().count(), 1);
}

#[test]
fn scan_limits_count_raw_and_non_raw_entries_and_total_bytes() {
    let fs = Fixture::new();
    let origin = MessageOrigin::desktop_owner();
    fs.session(
        ACTIVE,
        SessionStatus::Active,
        MAX_RAW_CHUNKS + 1,
        vec![tool(&origin, None)],
    );
    for n in 1..=MAX_RAW_CHUNKS + 1 {
        fs.json(&format!("{RAW}/{n}.json"), json!([]));
    }
    assert!(fs.read(args(None), RecallAccess::Desktop).is_err());
    std::fs::remove_dir_all(fs.0.join(RAW)).unwrap();
    fs.session(ACTIVE, SessionStatus::Active, 0, vec![tool(&origin, None)]);
    for n in 0..=MAX_RAW_ENTRIES {
        fs.write(&format!("{RAW}/ignored_{n}"), b"");
    }
    assert!(fs.read(args(None), RecallAccess::Desktop).is_err());
    std::fs::remove_dir_all(fs.0.join(RAW)).unwrap();
    fs.session(ACTIVE, SessionStatus::Active, 4, vec![tool(&origin, None)]);
    let mut full_chunk = vec![b' '; MAX_RECORD_FILE];
    full_chunk[..2].copy_from_slice(b"[]");
    for n in 1..=4 {
        fs.write(&format!("{RAW}/{n}.json"), &full_chunk);
    }
    assert!(fs.read(args(None), RecallAccess::Desktop).is_err());
}

#[test]
fn caller_scope_requires_identifiers_for_external_and_task_origins() {
    let desktop = MessageOrigin::desktop_owner();
    let mut task = MessageOrigin::task_owner(Some("task_a".into()), None);
    let saved_task = task.clone();
    task.run_id = Some("new_run".into());
    assert!(recall_origin_matches(&task, &saved_task));
    task.task_id = Some("task_b".into());
    assert!(!recall_origin_matches(&task, &saved_task));
    assert!(!recall_origin_matches(&desktop, &saved_task));
    let incomplete = MessageOrigin::new(MessageSource::Qq, TrustLevel::Owner);
    assert!(!recall_origin_matches(&incomplete, &incomplete));
}

#[cfg(unix)]
#[test]
fn rejects_redirected_artifact_files_and_raw_directories() {
    use std::os::unix::fs::symlink;

    let fs = Fixture::new();
    let origin = MessageOrigin::desktop_owner();
    let reference = fs.artifact("call_1", "body");
    fs.session(
        ACTIVE,
        SessionStatus::Active,
        0,
        vec![tool(&origin, Some(&reference))],
    );
    let path = fs.0.join("artifacts/main_test/call_1.txt");
    std::fs::rename(&path, fs.0.join("external.txt")).unwrap();
    symlink(fs.0.join("external.txt"), &path).unwrap();
    assert!(fs
        .read(RecallTarget::Artifact("call_1"), RecallAccess::Desktop)
        .is_err());
    fs.json("elsewhere/1.json", json!([]));
    std::fs::create_dir_all(fs.0.join("history/main_test")).unwrap();
    symlink(fs.0.join("elsewhere"), fs.0.join(RAW)).unwrap();
    assert!(fs.read(args(None), RecallAccess::Desktop).is_err());
}
