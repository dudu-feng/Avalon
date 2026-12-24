use super::*;

struct Fixture {
    root: PathBuf,
    registry: SkillRegistry,
}
impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("avalon-review6-e-{:032x}", rand::random::<u128>()));
        std::fs::create_dir(&root).unwrap();
        let registry = SkillRegistry::new(root.join("skills"));
        Self { root, registry }
    }
    fn reopen(&self) -> SkillRegistry {
        SkillRegistry::new(self.root.join("skills"))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
#[test]
fn unknown_directories_are_preserved_for_every_mutation() {
    for operation in 0..4 {
        let f = Fixture::new();
        let dir = f.root.join("skills/sample");
        std::fs::create_dir_all(dir.join("references")).unwrap();
        std::fs::write(dir.join("draft"), "unknown").unwrap();
        std::fs::write(dir.join("references/a.md"), "original").unwrap();
        let r = &f.registry;
        assert!(r.list().unwrap().is_empty());
        let rejected = match operation {
            0 => r.create("sample", "description", "new").is_err(),
            1 => r
                .install(
                    "sample",
                    "description",
                    "new",
                    &[("a.md".into(), "changed".into())],
                )
                .is_err(),
            2 => r.update("sample", "description", "new").is_err(),
            _ => r.delete("sample").is_err(),
        };
        assert!(rejected, "operation {operation}");
        assert_eq!(
            std::fs::read_to_string(dir.join("draft")).unwrap(),
            "unknown"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("references/a.md")).unwrap(),
            "original"
        );
        assert!(f.reopen().list().unwrap().is_empty());
        assert!(r.read_reference("sample", "a.md").is_err());
    }
}
#[test]
fn invalid_later_reference_never_publishes_a_partial_skill() {
    let f = Fixture::new();
    let r = &f.registry;
    assert!(r
        .install(
            "sample",
            "description",
            "body",
            &[
                ("a.md".into(), "first".into()),
                ("../bad.md".into(), "bad".into())
            ]
        )
        .is_err());
    assert!(f.reopen().list().unwrap().is_empty());
    assert!(!f.root.join("skills/sample").exists());
    r.install(
        "sample",
        "description",
        "body",
        &[("a.md".into(), "first".into())],
    )
    .unwrap();
    assert_eq!(r.read_reference("sample", "a.md").unwrap(), "first");
}
#[test]
fn reference_file_directory_conflict_leaves_nothing_visible_and_can_retry() {
    let f = Fixture::new();
    let r = &f.registry;
    assert!(r
        .install(
            "sample",
            "description",
            "body",
            &[
                ("a.md".into(), "first".into()),
                ("a.md/child.txt".into(), "second".into())
            ]
        )
        .is_err());
    assert!(r.list().unwrap().is_empty());
    assert!(f.reopen().list().unwrap().is_empty());
    assert!(!f.root.join("skills/sample").exists());
    r.install(
        "sample",
        "description",
        "body",
        &[("a.md".into(), "first".into())],
    )
    .unwrap();
}
#[test]
fn normalized_reference_collisions_are_rejected_before_publication() {
    for names in [["a.md", "./a.md"], ["a.md", "A.md"]] {
        let f = Fixture::new();
        assert!(f
            .registry
            .install(
                "sample",
                "",
                "body",
                &[
                    (names[0].into(), "first".into()),
                    (names[1].into(), "second".into())
                ]
            )
            .is_err());
        assert!(f.reopen().list().unwrap().is_empty());
    }
}
#[test]
fn legacy_nested_reference_is_readable_without_overwriting_conflicts() {
    let f = Fixture::new();
    f.registry.create("sample", "description", "body").unwrap();
    let dir = f.root.join("skills/sample/references");
    std::fs::create_dir_all(dir.join("references")).unwrap();
    std::fs::write(dir.join("references/auth.md"), "legacy").unwrap();
    assert_eq!(
        f.registry.read_reference("sample", "auth.md").unwrap(),
        "legacy"
    );
    assert_eq!(
        f.registry
            .read_reference("sample", "references/auth.md")
            .unwrap(),
        "legacy"
    );
    std::fs::write(dir.join("auth.md"), "current").unwrap();
    assert!(f.registry.read_reference("sample", "auth.md").is_err());
    assert_eq!(
        std::fs::read_to_string(dir.join("auth.md")).unwrap(),
        "current"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("references/auth.md")).unwrap(),
        "legacy"
    );
}

#[test]
fn second_reference_io_failure_is_invisible_and_retryable_after_reopen() {
    let f = Fixture::new();
    let root = f.root.clone();
    *f.registry.checkpoint.lock().unwrap() = Some(Box::new(move |phase, path| {
        if phase == "reference" && path.file_name().unwrap() == "second.md" {
            // 让实际 create_new 遇到目录，确定在第一份写入成功后触发 I/O 失败。
            assert_eq!(
                std::fs::read_to_string(path.with_file_name("first.md")).unwrap(),
                "first"
            );
            assert!(SkillRegistry::new(root.join("skills")).list()?.is_empty());
            std::fs::create_dir(path)?;
        }
        Ok(())
    }));
    let refs = [
        ("first.md".into(), "first".into()),
        ("second.md".into(), "second".into()),
    ];
    assert!(f.registry.install("sample", "", "body", &refs).is_err());
    assert!(!f.root.join("skills/sample").exists());
    assert!(f.reopen().list().unwrap().is_empty());
    let reopened = f.reopen();
    reopened.install("sample", "", "body", &refs).unwrap();
    assert_eq!(
        f.reopen().get("sample").unwrap().references,
        vec!["first.md", "second.md"]
    );
}

#[test]
fn publish_never_overwrites_a_target_created_after_preflight() {
    for occupied_by_file in [false, true] {
        let f = Fixture::new();
        let target = f.root.join("skills/sample");
        let observed = target.clone();
        *f.registry.checkpoint.lock().unwrap() = Some(Box::new(move |phase, _| {
            if phase == "publish" {
                if occupied_by_file {
                    std::fs::write(&observed, "unknown")?;
                } else {
                    std::fs::create_dir(&observed)?;
                }
            }
            Ok(())
        }));
        assert!(f.registry.create("sample", "", "body").is_err());
        if occupied_by_file {
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "unknown");
            std::fs::remove_file(&target).unwrap();
        } else {
            assert!(target.is_dir());
            assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
            std::fs::remove_dir(&target).unwrap();
        }
        assert!(f.reopen().list().unwrap().is_empty());
        f.reopen().create("sample", "", "body").unwrap();
        assert_eq!(f.reopen().get("sample").unwrap().content, "body");
    }
}

#[test]
fn complete_staging_is_outside_scans_and_unknown_staging_survives_reopen() {
    let f = Fixture::new();
    let unknown = f.root.join(".avalon-skill-stage-unknown");
    std::fs::create_dir(&unknown).unwrap();
    std::fs::write(unknown.join("SKILL.md"), "unknown draft").unwrap();
    let root = f.root.clone();
    *f.registry.checkpoint.lock().unwrap() = Some(Box::new(move |phase, staging| {
        if phase == "entry_written" {
            assert!(staging.join("SKILL.md").is_file());
            assert_eq!(staging.parent().unwrap(), root);
            let reopened = SkillRegistry::new(root.join("skills"));
            assert!(reopened.list()?.is_empty());
            assert!(reopened.get("sample").is_err());
        }
        Ok(())
    }));
    f.registry
        .install("sample", "", "body", &[("a.md".into(), "a".into())])
        .unwrap();
    assert_eq!(f.reopen().list().unwrap().len(), 1);
    assert_eq!(
        std::fs::read_to_string(unknown.join("SKILL.md")).unwrap(),
        "unknown draft"
    );
    assert_eq!(std::fs::read_dir(&f.root).unwrap().count(), 2);
}

#[test]
fn update_write_validation_and_publish_failure_preserve_old_bytes() {
    for phase_to_fail in ["update_ready", "update_publish"] {
        let f = Fixture::new();
        f.registry
            .create("sample", "old description", "old body")
            .unwrap();
        let entry = f.root.join("skills/sample/SKILL.md");
        let original = std::fs::read(&entry).unwrap();
        let root = f.root.clone();
        *f.registry.checkpoint.lock().unwrap() = Some(Box::new(move |phase, path| {
            assert_eq!(SkillRegistry::new(root.join("skills")).get("sample")?.content, "old body");
            if phase == phase_to_fail {
                if phase == "update_ready" {
                    // 模拟写入不完整，核对确实阻止旧入口替换。
                    std::fs::write(path, "partial")?;
                } else {
                    // 让临时来源消失，确定触发实际 rename 的 I/O 失败。
                    std::fs::remove_file(path)?;
                }
            }
            Ok(())
        }));
        assert!(f.registry.update("sample", "new", "new body").is_err());
        assert_eq!(std::fs::read(&entry).unwrap(), original);
        assert_eq!(f.reopen().get("sample").unwrap().content, "old body");
        assert_eq!(
            std::fs::read_dir(entry.parent().unwrap()).unwrap().count(),
            1
        );
        f.reopen().update("sample", "new", "new body").unwrap();
        assert_eq!(f.reopen().get("sample").unwrap().content, "new body");
    }
}

#[test]
fn unreadable_or_non_file_entries_do_not_authorize_mutations() {
    for entry_is_directory in [false, true] {
        let f = Fixture::new();
        let dir = f.root.join("skills/sample");
        std::fs::create_dir_all(dir.join("references")).unwrap();
        let entry = dir.join("SKILL.md");
        if entry_is_directory {
            std::fs::create_dir(&entry).unwrap();
        } else {
            std::fs::write(&entry, [0xff, 0xfe]).unwrap();
        }
        std::fs::write(dir.join("references/a.md"), "original").unwrap();
        assert!(f.registry.list().unwrap().is_empty());
        assert!(f.registry.get("sample").is_err());
        assert!(f.registry.list_references("sample").is_err());
        assert!(f.registry.read_reference("sample", "a.md").is_err());
        assert!(f.registry.update("sample", "", "replacement").is_err());
        assert!(f.registry.delete("sample").is_err());
        assert_eq!(
            std::fs::read(dir.join("references/a.md")).unwrap(),
            b"original"
        );
        if !entry_is_directory {
            assert_eq!(std::fs::read(entry).unwrap(), [0xff, 0xfe]);
        }
    }
}

#[test]
fn occupied_empty_directories_and_files_are_not_claimed() {
    for is_file in [false, true] {
        let f = Fixture::new();
        std::fs::create_dir_all(f.root.join("skills")).unwrap();
        let target = f.root.join("skills/sample");
        if is_file {
            std::fs::write(&target, "unknown").unwrap();
        } else {
            std::fs::create_dir(&target).unwrap();
        }
        assert!(f.registry.create("sample", "", "body").is_err());
        assert!(f.registry.install("sample", "", "body", &[]).is_err());
        assert!(f.registry.delete("sample").is_err());
        if is_file {
            assert_eq!(std::fs::read(target).unwrap(), b"unknown");
        } else {
            assert_eq!(std::fs::read_dir(target).unwrap().count(), 0);
        }
    }
}

#[test]
fn legal_lifecycle_including_legacy_without_frontmatter_survives_reopen() {
    let f = Fixture::new();
    let legacy = f.root.join("skills/legacy");
    std::fs::create_dir_all(legacy.join("references")).unwrap();
    std::fs::write(legacy.join("SKILL.md"), "old plain body\n").unwrap();
    std::fs::write(legacy.join("references/a.md"), "legacy reference").unwrap();
    assert_eq!(f.reopen().get("legacy").unwrap().content, "old plain body");
    assert_eq!(
        f.registry.read_reference("legacy", "a.md").unwrap(),
        "legacy reference"
    );
    f.registry
        .update("legacy", "description", "updated")
        .unwrap();
    assert_eq!(f.reopen().get("legacy").unwrap().description, "description");
    assert_eq!(
        f.reopen().read_reference("legacy", "a.md").unwrap(),
        "legacy reference"
    );
    f.reopen().delete("legacy").unwrap();
    f.reopen()
        .install(
            "legacy",
            "",
            "new body",
            &[("sub/a.md".into(), "new reference".into())],
        )
        .unwrap();
    assert_eq!(
        f.reopen().get("legacy").unwrap().references,
        vec!["sub/a.md"]
    );
    assert_eq!(
        f.reopen().read_reference("legacy", "sub/a.md").unwrap(),
        "new reference"
    );
    f.reopen().delete("legacy").unwrap();
    assert!(f.reopen().list().unwrap().is_empty());
}

#[test]
fn portable_reference_collisions_and_invalid_paths_are_all_preflighted() {
    for names in [
        ["a.md", "sub/../a.md"],
        ["sub/a.md", "sub\\a.md"],
        ["sub/a.md", "Sub/b.md"],
        ["A.md/child.txt", "a.md"],
        ["a.md", "C:/drive.md"],
        ["a.md", "nul.txt"],
        ["a.md", "trailing./b.md"],
        ["a.md", "."],
    ] {
        let f = Fixture::new();
        assert!(
            f.registry
                .install(
                    "sample",
                    "",
                    "body",
                    &[
                        (names[0].into(), "first".into()),
                        (names[1].into(), "second".into())
                    ]
                )
                .is_err(),
            "{names:?}"
        );
        assert!(
            !f.root.join("skills").exists(),
            "preflight must precede any writes"
        );
    }
}

#[cfg(any(unix, windows))]
fn directory_link(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    {
        // Junction 无需 Windows 开发者模式或符号链接权限，覆盖当前平台的逃逸。
        let link: PathBuf = link.components().collect();
        let target: PathBuf = target.components().collect();
        let output = std::process::Command::new("cmd")
            .args(["/D", "/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "junction fixture creation failed ({link:?}): {output:?}"
        );
        use std::os::windows::fs::MetadataExt;
        assert_ne!(std::fs::symlink_metadata(link).unwrap().file_attributes() & 0x400, 0);
    }
}

#[cfg(any(unix, windows))]
#[test]
fn linked_skill_root_entry_and_reference_cannot_escape() {
    for position in 0..4 {
        let f = Fixture::new();
        let outside = f.root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("SKILL.md"), "outside body").unwrap();
        std::fs::write(outside.join("a.md"), "outside reference").unwrap();
        let skills = f.root.join("skills");
        if position == 0 {
            directory_link(&outside, &skills);
        } else {
            std::fs::create_dir(&skills).unwrap();
            if position == 1 {
                directory_link(&outside, &skills.join("sample"));
            } else {
                std::fs::create_dir(skills.join("sample")).unwrap();
                if position == 2 {
                    directory_link(&outside, &skills.join("sample/SKILL.md"));
                } else {
                    std::fs::write(skills.join("sample/SKILL.md"), "local body").unwrap();
                    directory_link(&outside, &skills.join("sample/references"));
                }
            }
        }
        assert!(f.registry.get("sample").is_err());
        assert!(f.registry.read_reference("sample", "a.md").is_err());
        assert!(f.registry.delete("sample").is_err());
        if position < 3 {
            assert!(f.registry.create("sample", "", "replacement").is_err());
            assert!(f.registry.update("sample", "", "replacement").is_err());
        }
        assert_eq!(
            std::fs::read(outside.join("SKILL.md")).unwrap(),
            b"outside body"
        );
        assert_eq!(
            std::fs::read(outside.join("a.md")).unwrap(),
            b"outside reference"
        );
    }
}

#[cfg(unix)]
#[test]
fn linked_entry_and_reference_files_are_rejected() {
    let f = Fixture::new();
    f.registry.create("sample", "", "body").unwrap();
    let outside = f.root.join("outside.md");
    std::fs::write(&outside, "outside").unwrap();
    let entry = f.root.join("skills/sample/SKILL.md");
    std::fs::remove_file(&entry).unwrap();
    std::os::unix::fs::symlink(&outside, &entry).unwrap();
    assert!(f.registry.get("sample").is_err());
    assert!(f.registry.update("sample", "", "changed").is_err());
    assert!(f.registry.delete("sample").is_err());
    std::fs::remove_file(&entry).unwrap();
    std::fs::write(&entry, "local body").unwrap();
    let references = entry.parent().unwrap().join("references");
    std::fs::create_dir(&references).unwrap();
    std::os::unix::fs::symlink(&outside, references.join("a.md")).unwrap();
    assert!(f.registry.get("sample").is_err());
    assert!(f.registry.read_reference("sample", "a.md").is_err());
    assert!(f.registry.delete("sample").is_err());
    assert_eq!(std::fs::read(outside).unwrap(), b"outside");
}
