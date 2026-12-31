use super::*;
use serde_json::json;
use std::fs;

struct Fixture {
    root: PathBuf,
    soul: SoulRegistry,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "avalon-upgrade-soul-{:032x}",
            rand::random::<u128>()
        ));
        fs::create_dir(&root).unwrap();
        let soul = SoulRegistry::new(root.join("prompt"));
        Self { root, soul }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn contains_original(dir: &std::path::Path, original: &[u8]) -> bool {
    fs::read_dir(dir).unwrap().filter_map(|e| e.ok()).any(|e| {
        if e.file_type().unwrap().is_dir() {
            contains_original(&e.path(), original)
        } else {
            fs::read(e.path()).is_ok_and(|v| v == original)
        }
    })
}
fn legacy(id: &str, kind: &str, body: &str, order: usize) -> serde_json::Value {
    json!({"id":id,"kind":kind,"category":"soul","title":id,"content":body,"order":order,"enabled":false})
}
fn put_index(s: &SoulRegistry, value: serde_json::Value) {
    fs::create_dir_all(&s.prompt_dir).unwrap();
    fs::write(&s.path, serde_json::to_vec(&value).unwrap()).unwrap();
}
#[test]
fn old_markdown_keeps_exact_original_for_both_documents() {
    for file in [LEGACY_SOUL_FILE, LEGACY_PROFILE_FILE] {
        for text in [
            "## 正文\noldmarker",
            "oldmarker",
            "oldmarker\n## 标题\n正文",
            "## 空节\n\n",
        ] {
            let f = Fixture::new();
            fs::create_dir_all(&f.soul.prompt_dir).unwrap();
            fs::write(f.soul.prompt_dir.join(file), text).unwrap();
            let first = f.soul.init();
            assert!(
                contains_original(&f.soul.prompt_dir, text.as_bytes()),
                "旧正文必须可逐字找回"
            );
            if first.is_ok() {
                f.soul.init().unwrap();
            } else {
                assert!(f.soul.init().is_err());
            }
            assert!(contains_original(&f.soul.prompt_dir, text.as_bytes()));
            if text == "## 正文\noldmarker" {
                assert!(first.is_ok());
                assert!(f.soul.list_visible().unwrap().iter().any(|e| f
                    .soul
                    .get(&e.id)
                    .unwrap()
                    .content
                    == "oldmarker"));
            }
        }
    }
}
#[test]
fn unreadable_legacy_prevents_partial_initialization() {
    let f = Fixture::new();
    fs::create_dir_all(&f.soul.prompt_dir).unwrap();
    fs::write(f.soul.prompt_dir.join(LEGACY_SOUL_FILE), "## 正文\nvalid").unwrap();
    let bad = [0xff, 0xfe, 0x80];
    fs::write(f.soul.prompt_dir.join(LEGACY_PROFILE_FILE), bad).unwrap();
    assert!(f.soul.init().is_err());
    assert!(!f.soul.path.exists());
    assert_eq!(
        fs::read(f.soul.prompt_dir.join(LEGACY_PROFILE_FILE)).unwrap(),
        bad
    );
    assert_eq!(
        fs::read_to_string(f.soul.prompt_dir.join(LEGACY_SOUL_FILE)).unwrap(),
        "## 正文\nvalid"
    );
    let diary = crate::diary::DiaryRegistry::new(f.root.join("diary"));
    diary.init().unwrap();
}
#[test]
fn missing_core_index_cannot_overwrite_or_create_empty_registry() {
    let f = Fixture::new();
    f.soul.init().unwrap();
    let user = f
        .soul
        .create(EntryCategory::Profile, "custom", "custom-original", false)
        .unwrap()
        .value;
    let seed = f.soul.prompt_dir.join("entries/seed-soul-1.md");
    fs::write(&seed, "seed-original").unwrap();
    fs::remove_file(&f.soul.path).unwrap();
    let r = SoulRegistry::new(f.soul.prompt_dir.clone());
    assert!(r.init().is_err());
    assert!(r.list().is_err());
    assert!(r
        .create(EntryCategory::Soul, "new", "new body", false)
        .is_err());
    assert!(!r.path.exists());
    assert_eq!(fs::read(seed).unwrap(), b"seed-original");
    assert_eq!(
        fs::read(f.soul.content_path(&user.content_file)).unwrap(),
        b"custom-original"
    );
}
#[test]
fn mixed_index_preserves_external_content_and_index_bytes() {
    let f = Fixture::new();
    f.soul.init().unwrap();
    let user = f
        .soul
        .create_disabled_copy(
            EntryCategory::Profile,
            "旧自定义",
            "第一行🙂\r\n\r\n保持原文",
        )
        .unwrap()
        .value;
    let mut value: serde_json::Value =
        serde_json::from_slice(&fs::read(&f.soul.path).unwrap()).unwrap();
    value
        .as_array_mut()
        .unwrap()
        .push(legacy("legacy", "user", "oldmarker", 18));
    put_index(&f.soul, value);
    let before = fs::read(&f.soul.path).unwrap();
    assert!(f.soul.init().is_err());
    assert_eq!(fs::read(&f.soul.path).unwrap(), before);
    assert_eq!(
        fs::read(f.soul.content_path(&user.content_file)).unwrap(),
        "第一行🙂\r\n\r\n保持原文".as_bytes()
    );
    assert!(SoulRegistry::new(f.soul.prompt_dir.clone()).init().is_err());
}
#[test]
fn inline_upgrade_preflights_conflicting_second_content() {
    let f = Fixture::new();
    put_index(
        &f.soul,
        json!([
            legacy("one", "seed", "first", 0),
            legacy("two", "user", "second", 1)
        ]),
    );
    let dir = f.soul.prompt_dir.join("entries");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("two.md"), "onlyoriginal").unwrap();
    let before = fs::read(&f.soul.path).unwrap();
    assert!(f.soul.init().is_err());
    assert!(!dir.join("one.md").exists());
    assert_eq!(fs::read(dir.join("two.md")).unwrap(), b"onlyoriginal");
    assert_eq!(fs::read(&f.soul.path).unwrap(), before);
}
#[test]
fn inline_upgrade_reuses_identical_content_and_preserves_old_permissions() {
    let f = Fixture::new();
    let mut user = legacy("user", "user", "用户正文", 3);
    user["agent_editable"] = json!(true);
    put_index(
        &f.soul,
        json!([
            legacy("system-basic", "system", "系统正文", 0),
            legacy("seed", "seed", "种子正文", 1),
            user
        ]),
    );
    let dir = f.soul.prompt_dir.join("entries");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("seed.md"), "种子正文").unwrap();
    f.soul.init().unwrap();
    f.soul.init().unwrap();
    // 从迁移结果核对隐藏条目，管理接口不可读取其详情。
    let core = f
        .soul
        .list()
        .unwrap()
        .into_iter()
        .find(|entry| entry.id == "system-basic")
        .unwrap();
    assert!(!core.enabled && !core.agent_editable);
    assert_eq!(f.soul.read_content(&core.content_file).unwrap(), "系统正文");
    assert!(f.soul.get(&core.id).is_err());
    assert!(f.soul.assemble().unwrap()[1].ends_with("系统正文"));
    for (id, editable, body) in [("seed", true, "种子正文"), ("user", true, "用户正文")] {
        let got = f.soul.get(id).unwrap();
        assert_eq!(got.content, body);
        assert_eq!(got.entry.agent_editable, editable);
        assert!(!got.entry.enabled);
    }
}
#[test]
fn duplicate_inline_ids_are_rejected_before_writes() {
    let f = Fixture::new();
    put_index(
        &f.soul,
        json!([
            legacy("one", "user", "first", 0),
            legacy("one", "user", "second", 1)
        ]),
    );
    let before = fs::read(&f.soul.path).unwrap();
    assert!(f.soul.init().is_err());
    assert_eq!(fs::read(&f.soul.path).unwrap(), before);
    assert!(!f.soul.prompt_dir.join("entries/one.md").exists());
}
#[test]
fn blocked_second_content_is_detected_before_first_write() {
    let f = Fixture::new();
    put_index(
        &f.soul,
        json!([
            legacy("one", "user", "first", 0),
            legacy("two", "user", "second", 1)
        ]),
    );
    fs::create_dir_all(f.soul.prompt_dir.join("entries/two.md")).unwrap();
    assert!(f.soul.init().is_err());
    assert!(!f.soul.prompt_dir.join("entries/one.md").exists());
    fs::remove_dir(f.soul.prompt_dir.join("entries/two.md")).unwrap();
    f.soul.init().unwrap();
    assert_eq!(f.soul.get("two").unwrap().content, "second");
}
#[cfg(windows)]
#[test]
fn inline_index_publish_failure_can_retry_without_overwriting_content() {
    use std::os::windows::fs::OpenOptionsExt;
    let f = Fixture::new();
    put_index(&f.soul, json!([legacy("one", "user", "first", 0)]));
    let before = fs::read(&f.soul.path).unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&f.soul.path)
        .unwrap();
    assert!(f.soul.init().is_err());
    assert_eq!(fs::read(&f.soul.path).unwrap(), before);
    drop(lock);
    let content = f.soul.prompt_dir.join("entries/one.md");
    let written = fs::read(&content).unwrap();
    f.soul.init().unwrap();
    assert_eq!(fs::read(content).unwrap(), written);
    assert_eq!(f.soul.get("one").unwrap().content, "first");
}
#[test]
fn corrupt_registry_is_reported_without_reinitializing() {
    let f = Fixture::new();
    fs::create_dir_all(&f.soul.prompt_dir).unwrap();
    fs::write(&f.soul.path, "{").unwrap();
    assert!(f.soul.init().is_err());
    assert_eq!(fs::read(&f.soul.path).unwrap(), b"{");
    assert!(!f.soul.prompt_dir.join("entries").exists());
}
#[test]
fn registry_temporary_file_prevents_fresh_seed_initialization() {
    let f = Fixture::new();
    fs::create_dir_all(&f.soul.prompt_dir).unwrap();
    let temporary = f.soul.path.with_extension("json.tmp");
    fs::write(&temporary, "onlyoriginal").unwrap();
    assert!(f.soul.init().is_err());
    assert!(!f.soul.path.exists());
    assert_eq!(fs::read(temporary).unwrap(), b"onlyoriginal");
}
#[test]
fn inline_upgrade_preserves_unknown_temporary_index_before_any_body_write() {
    let f = Fixture::new();
    put_index(&f.soul, json!([legacy("one", "user", "first", 0)]));
    let before = fs::read(&f.soul.path).unwrap();
    let temporary = f.soul.path.with_extension("json.tmp");
    fs::write(&temporary, "onlyoriginal").unwrap();
    assert!(f.soul.init().is_err());
    assert_eq!(fs::read(&f.soul.path).unwrap(), before);
    assert_eq!(fs::read(&temporary).unwrap(), b"onlyoriginal");
    assert!(!f.soul.prompt_dir.join(ENTRIES_DIR).exists());
}

#[test]
fn unrecognized_text_is_never_promoted_to_core_instructions() {
    for file in [LEGACY_SOUL_FILE, LEGACY_PROFILE_FILE] {
        for text in ["未识别标记", "未识别标记\r\n## 明确节\r\n已识别正文\r\n"] {
            let f = Fixture::new();
            fs::create_dir_all(&f.soul.prompt_dir).unwrap();
            fs::write(f.soul.prompt_dir.join(file), text).unwrap();
            let result = f.soul.init();
            if let Err(error) = result {
                assert!(format!("{error:#}").contains("原字节仍在"));
                assert!(!f.soul.path.exists());
                assert!(!f.soul.prompt_dir.join(ENTRIES_DIR).exists());
                assert!(f.soul.list().is_err());
            } else {
                let prompt = f.soul.assemble().unwrap().join("\n");
                assert!(!prompt.contains("未识别标记"));
                assert!(prompt.contains("已识别正文"));
                assert_eq!(
                    fs::read(f.soul.prompt_dir.join("legacy-originals").join(file)).unwrap(),
                    text.as_bytes()
                );
                assert!(!f.soul.prompt_dir.join(file).exists());
            }
            assert!(contains_original(&f.soul.prompt_dir, text.as_bytes()));
        }
    }
}

#[test]
fn legacy_read_error_prevents_seeding_both_documents() {
    let f = Fixture::new();
    fs::create_dir_all(f.soul.prompt_dir.join(LEGACY_PROFILE_FILE)).unwrap();
    fs::write(f.soul.prompt_dir.join(LEGACY_SOUL_FILE), "## 节\nvalid").unwrap();
    assert!(f.soul.init().is_err());
    assert!(!f.soul.prompt_dir.join(ENTRIES_DIR).exists());
    assert!(!f.soul.prompt_dir.join("legacy-originals").exists());
    assert!(!f.soul.path.exists());
    assert_eq!(
        fs::read(f.soul.prompt_dir.join(LEGACY_SOUL_FILE)).unwrap(),
        "## 节\nvalid".as_bytes()
    );
}

#[test]
fn invalid_inline_shapes_and_colliding_paths_leave_the_whole_batch_untouched() {
    for bad in [
        json!({"id":"two", "kind":"user", "category":"soul", "title":"two", "order":1}),
        json!({"id":"two", "kind":"user", "category":"soul", "title":"two", "content":null, "order":1}),
        json!({"id":"two", "kind":"user", "category":"soul", "title":"two", "content":"body", "content_file":"entries/two.md", "order":1}),
        legacy("../escape", "user", "body", 1),
        legacy("ONE", "user", "body", 1),
    ] {
        let f = Fixture::new();
        put_index(&f.soul, json!([legacy("one", "seed", "first", 0), bad]));
        let before = fs::read(&f.soul.path).unwrap();
        assert!(f.soul.init().is_err());
        assert_eq!(fs::read(&f.soul.path).unwrap(), before);
        assert!(!f.soul.prompt_dir.join(ENTRIES_DIR).exists());
    }
}

#[test]
fn external_index_requires_unique_canonical_paths() {
    for path in ["../outside.md", "entries/other.md", "entries/one.md"] {
        let f = Fixture::new();
        let entry = json!({"id":"one", "kind":"user", "category":"profile", "title":"one", "content_file":path, "order":0,"enabled":true});
        put_index(
            &f.soul,
            if path == "entries/one.md" {
                json!([entry.clone(), entry])
            } else {
                json!([entry])
            },
        );
        let before = fs::read(&f.soul.path).unwrap();
        assert!(f.soul.init().is_err());
        assert_eq!(fs::read(&f.soul.path).unwrap(), before);
        assert!(!f.soul.prompt_dir.join(ENTRIES_DIR).exists());
    }
}

#[test]
fn inline_upgrade_preserves_defaults_categories_order_and_system_readonly() {
    let f = Fixture::new();
    let mut system = legacy("sys", "system", "系统", 7);
    system["agent_editable"] = json!(true);
    system.as_object_mut().unwrap().remove("enabled");
    let mut seed = legacy("seed", "seed", "种子", 2);
    seed["category"] = json!("profile");
    seed["agent_editable"] = json!(false);
    let mut user = legacy("usr", "user", "自定义", 9);
    user.as_object_mut().unwrap().remove("enabled");
    put_index(&f.soul, json!([system, seed, user]));
    f.soul.init().unwrap();
    let entries = f.soul.list().unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|e| (e.id.as_str(), e.order))
            .collect::<Vec<_>>(),
        vec![("seed", 2), ("sys", 7), ("usr", 9)]
    );
    assert_eq!(entries[0].category, EntryCategory::Profile);
    assert!(!entries[0].agent_editable);
    assert!(!entries[0].enabled);
    assert!(entries[1].enabled);
    assert!(!entries[1].agent_editable);
    assert!(entries[2].enabled);
    assert!(!entries[2].agent_editable);
    assert!(f.soul.update("sys", None, Some("不可写")).is_err());
    f.soul.init().unwrap();
}

#[cfg(windows)]
#[test]
fn inline_retry_refuses_content_changed_after_index_publish_failure() {
    use std::os::windows::fs::OpenOptionsExt;
    let f = Fixture::new();
    put_index(&f.soul, json!([legacy("one", "user", "first", 0)]));
    let before = fs::read(&f.soul.path).unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(&f.soul.path)
        .unwrap();
    assert!(f.soul.init().is_err());
    drop(lock);
    let content = f.soul.prompt_dir.join("entries/one.md");
    fs::write(&content, "用户已修改").unwrap();
    assert!(f.soul.init().is_err());
    assert_eq!(fs::read(&f.soul.path).unwrap(), before);
    assert_eq!(fs::read(&content).unwrap(), "用户已修改".as_bytes());
}

#[test]
fn fresh_directory_still_initializes_normally() {
    let f = Fixture::new();
    f.soul.init().unwrap();
    f.soul.init().unwrap();
    let entries = f.soul.list().unwrap();
    assert!(entries.iter().any(|e| e.kind == EntryKind::System));
    assert!(entries.iter().any(|e| e.kind == EntryKind::Seed));
}
