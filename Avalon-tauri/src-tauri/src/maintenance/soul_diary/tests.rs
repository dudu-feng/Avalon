use super::*;
use std::cell::Cell;

mod upgrade_review5 {
    include!("upgrade_review5_tests.rs");
}

const BODY: &str = "第一行🙂\r\n\r\n保持原文";

struct Fixture {
    root: PathBuf,
    soul: SoulRegistry,
    diary: DiaryRegistry,
    migration: SoulDiaryMigration,
    history: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("avalon-soul-diary-{}", unique_token()));
        let history = root.join("soul_history.md");
        let soul = SoulRegistry::new(root.join("memory/prompt")).with_history(history.clone());
        let diary = DiaryRegistry::new(root.join("memory/diary"));
        soul.init().unwrap();
        diary.init().unwrap();
        let migration = SoulDiaryMigration::new(root.clone());
        Self {
            root,
            soul,
            diary,
            migration,
            history,
        }
    }

    fn create(&self, title: &str, enabled: bool) -> SoulEntry {
        let entry = self
            .soul
            .create(EntryCategory::Profile, title, BODY, false)
            .unwrap()
            .value;
        self.soul.set_enabled(&entry.id, enabled).unwrap().value
    }

    fn execute(
        &self,
        ids: &[String],
        enabled: bool,
        refresh: impl Fn(),
    ) -> Result<MigrationResult> {
        let token = self.migration.preview(&self.soul)?.snapshot;
        self.migration
            .execute((&self.soul, &self.diary), &token, ids, enabled, refresh)
    }

    fn resume(
        &self,
        backup_id: &str,
        restore: bool,
        refresh: impl Fn(),
    ) -> Result<MigrationResult> {
        self.migration
            .resume((&self.soul, &self.diary), backup_id, restore, refresh)
    }

    // 模拟日记已复制、但尚未提交核心索引时的进程中断。
    fn interrupted(&self, source: &SoulEntry) -> Journal {
        let mut diary = self.diary.lock_import().unwrap();
        let target = diary.plan(&source.title, &source.id);
        let raw = fs::read(self.soul.migration_index_path()).unwrap();
        let journal = Journal {
            version: 1,
            backup_id: format!("soul-diary-{}", unique_token()),
            created_at: Utc::now().to_rfc3339(),
            status: Status::Pending,
            index_digest: digest(&raw),
            items: vec![Plan {
                source: source.clone(),
                content_digest: digest(BODY.as_bytes()),
                target: target.clone(),
                reused: false,
            }],
        };
        self.migration.back_up(&journal, &raw, &[BODY]).unwrap();
        diary.insert(&target, BODY).unwrap();
        journal
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn preview_defaults_and_migrates_only_selected_custom_entries() {
    let fixture = Fixture::new();
    let enabled = fixture.create("启用", true);
    let ids: Vec<_> = (0..7)
        .map(|i| fixture.create(&format!("停用{i}"), false).id)
        .collect();
    let original = fixture.soul.list().unwrap();
    assert_eq!(original.len(), 17);
    assert!(fixture.diary.lock_import().unwrap().entries().is_empty());
    let preview = fixture.migration.preview(&fixture.soul).unwrap();
    assert_eq!(preview.entries.len(), 16);
    assert_eq!(
        preview
            .entries
            .iter()
            .filter(|item| item.recommended)
            .count(),
        7
    );
    assert_eq!(
        preview.entries.iter().filter(|item| !item.eligible).count(),
        8
    );
    let active = preview
        .entries
        .iter()
        .find(|entry| entry.id == enabled.id)
        .unwrap();
    assert!(active.enabled && active.eligible && !active.recommended);
    assert_eq!(active.char_count, BODY.chars().count());
    assert!(active.impact.contains("退出常驻上下文"));
    assert!(fixture
        .execute(&[enabled.id.clone()], false, || {})
        .is_err());
    for entry in original
        .iter()
        .filter(|entry| entry.kind != EntryKind::User)
    {
        assert!(fixture.execute(&[entry.id.clone()], true, || {}).is_err());
    }
    let history = fs::read(&fixture.history).unwrap();
    let stable = fixture.soul.assemble().unwrap();
    let result = fixture
        .execute(&ids, false, || panic!("停用项无需刷新提示词"))
        .unwrap();
    assert_eq!(fixture.soul.list().unwrap().len(), 10);
    assert_eq!(fixture.soul.assemble().unwrap(), stable);
    assert_eq!(fs::read(&fixture.history).unwrap(), history);
    assert_eq!(result.migrated.len(), 7);
    let diary = fixture.diary.lock_import().unwrap();
    for entry in diary.entries() {
        assert!(ids.contains(entry.source_soul_id.as_ref().unwrap()));
        assert!(entry.created_at.is_none() && entry.imported_at.is_some());
        assert_eq!(diary.read(&entry.id).unwrap(), BODY);
    }
    drop(diary);
    assert!(fixture.execute(&ids, false, || {}).is_err());
    assert_eq!(
        fixture.migration.list().unwrap()[0].status,
        Status::Completed
    );
    let backup_dir = fixture.migration.root.join(&result.backup_id);
    let backed_index: Vec<SoulEntry> =
        serde_json::from_slice(&fs::read(backup_dir.join("registry.json")).unwrap()).unwrap();
    assert_eq!(backed_index, original);
    assert_eq!(
        fs::read(backup_dir.join("bodies").join(format!("{}.md", ids[0]))).unwrap(),
        BODY.as_bytes()
    );
}

#[test]
fn stale_snapshot_and_failed_backup_do_not_write_live_copies() {
    let fixture = Fixture::new();
    let source = fixture.create("旧条目", false);
    let token = fixture.migration.preview(&fixture.soul).unwrap().snapshot;
    fixture
        .soul
        .update(&source.id, None, Some("字符数相同不代表正文相同"))
        .unwrap();
    assert!(fixture
        .migration
        .execute(
            (&fixture.soul, &fixture.diary),
            &token,
            &[source.id.clone()],
            false,
            || {}
        )
        .unwrap_err()
        .to_string()
        .contains("重新预览"));
    fs::create_dir_all(fixture.migration.root.parent().unwrap()).unwrap();
    fs::write(&fixture.migration.root, "模拟备份目录不可创建").unwrap();
    let error = fixture
        .execute(&[source.id.clone()], false, || {})
        .unwrap_err();
    assert!(format!("{error:#}").contains("未改动"));
    assert_eq!(
        fixture.soul.get(&source.id).unwrap().content,
        "字符数相同不代表正文相同"
    );
    assert!(fixture.diary.lock_import().unwrap().entries().is_empty());
}

#[test]
fn resumes_copy_before_removal_without_duplicates_then_restores() {
    let fixture = Fixture::new();
    let source = fixture.create("启用项", true);
    let journal = fixture.interrupted(&source);
    assert_eq!(fixture.migration.list().unwrap()[0].status, Status::Pending);
    let refresh_count = Cell::new(0);
    let refresh = || refresh_count.set(refresh_count.get() + 1);
    let result = fixture.resume(&journal.backup_id, false, refresh).unwrap();
    assert!(fixture.soul.get(&source.id).is_err());
    assert_eq!(result.migrated[0].diary_id, journal.items[0].target.id);
    fixture.resume(&journal.backup_id, false, refresh).unwrap();
    assert_eq!(fixture.diary.lock_import().unwrap().entries().len(), 1);
    assert_eq!(refresh_count.get(), 1);
    let unrelated = fixture.create("迁移后新增", false);
    fixture.resume(&journal.backup_id, true, refresh).unwrap();
    fixture.resume(&journal.backup_id, true, refresh).unwrap();
    assert_eq!(fixture.soul.get(&source.id).unwrap().entry, source);
    assert_eq!(fixture.soul.get(&source.id).unwrap().content, BODY);
    assert!(fixture.soul.get(&unrelated.id).is_ok());
    assert!(fixture.diary.lock_import().unwrap().entries().is_empty());
    assert_eq!(refresh_count.get(), 2);
    assert_eq!(
        fixture.migration.list().unwrap()[0].status,
        Status::Restored
    );
}

#[test]
fn restore_preserves_reused_preexisting_diary() {
    let fixture = Fixture::new();
    let source = fixture.create("已存在相同日记", false);
    let target = {
        let mut diary = fixture.diary.lock_import().unwrap();
        let target = diary.plan(&source.title, &source.id);
        diary.insert(&target, BODY).unwrap();
        target
    };
    let result = fixture.execute(&[source.id.clone()], false, || {}).unwrap();
    assert_eq!(result.migrated[0].diary_id, target.id);
    fixture.resume(&result.backup_id, true, || {}).unwrap();
    assert_eq!(fixture.soul.get(&source.id).unwrap().content, BODY);
    let diary = fixture.diary.lock_import().unwrap();
    assert_eq!(diary.entries(), &[target.clone()]);
    assert_eq!(diary.read(&target.id).unwrap(), BODY);
}

#[test]
fn edited_or_deleted_targets_are_never_overwritten() {
    let fixture = Fixture::new();
    let source = fixture.create("中断时存在的条目", false);
    let journal = fixture.interrupted(&source);
    let id = &journal.items[0].target.id;
    fixture
        .diary
        .update(id, 1, None, Some("较新的日记版本"))
        .unwrap();
    assert!(fixture.resume(&journal.backup_id, false, || {}).is_err());
    assert!(fixture.resume(&journal.backup_id, true, || {}).is_err());
    assert_eq!(fixture.soul.get(&source.id).unwrap().content, BODY);
    assert_eq!(
        fixture.diary.lock_import().unwrap().read(id).unwrap(),
        "较新的日记版本"
    );
    fixture.diary.delete(id, 2).unwrap();
    assert!(fixture.resume(&journal.backup_id, false, || {}).is_err());
    assert!(fixture.diary.lock_import().unwrap().entries().is_empty());
    assert_eq!(fixture.soul.get(&source.id).unwrap().content, BODY);
    fixture.resume(&journal.backup_id, true, || {}).unwrap();
}

#[test]
fn resumes_after_core_commit_and_then_after_partial_restore() {
    let fixture = Fixture::new();
    let source = fixture.create("两次中断", false);
    let mut journal = fixture.interrupted(&source);
    let (raw, mut core) = load_core(&fixture.soul).unwrap();
    core.retain(|entry| entry.id != source.id);
    replace_core(&fixture.soul, &raw, &core, false, || {}).unwrap();
    let source_path = core_body_path(&fixture.soul, &source).unwrap();
    assert!(source_path.exists());
    fixture.resume(&journal.backup_id, false, || {}).unwrap();
    assert!(!source_path.exists());
    assert_eq!(fixture.diary.lock_import().unwrap().entries().len(), 1);

    journal.status = Status::Restoring;
    fixture.migration.save(&journal).unwrap();
    let (raw, mut core) = load_core(&fixture.soul).unwrap();
    atomic_write(&source_path, BODY.as_bytes()).unwrap();
    core.push(source.clone());
    replace_core(&fixture.soul, &raw, &core, false, || {}).unwrap();
    fixture
        .diary
        .lock_import()
        .unwrap()
        .remove(&journal.items[0].target)
        .unwrap();
    fixture.resume(&journal.backup_id, false, || {}).unwrap();
    assert_eq!(
        fixture.migration.list().unwrap()[0].status,
        Status::Restored
    );
    assert_eq!(fixture.soul.get(&source.id).unwrap().content, BODY);
}

#[test]
fn completed_batch_refuses_restore_if_one_target_was_edited() {
    let fixture = Fixture::new();
    let first = fixture.create("未修改", false);
    let second = fixture.create("已修改", false);
    let result = fixture
        .execute(&[first.id.clone(), second.id.clone()], false, || {})
        .unwrap();
    fixture
        .diary
        .update(&result.migrated[1].diary_id, 1, Some("新标题"), None)
        .unwrap();
    assert!(fixture.resume(&result.backup_id, true, || {}).is_err());
    assert!(fixture.soul.get(&first.id).is_err() && fixture.soul.get(&second.id).is_err());
    assert_eq!(fixture.diary.lock_import().unwrap().entries().len(), 2);
    assert_eq!(
        fixture.migration.list().unwrap()[0].status,
        Status::Completed
    );
}

#[test]
fn interrupted_restore_never_overwrites_newer_core_body() {
    let fixture = Fixture::new();
    let source = fixture.create("后续改动", false);
    let result = fixture.execute(&[source.id.clone()], false, || {}).unwrap();
    let mut journal = fixture.migration.load(&result.backup_id).unwrap().unwrap();
    journal.status = Status::Restoring;
    fixture.migration.save(&journal).unwrap();
    let path = core_body_path(&fixture.soul, &source).unwrap();
    fs::write(&path, "其他核心副本").unwrap();
    assert!(fixture.resume(&result.backup_id, false, || {}).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "其他核心副本");
    assert_eq!(
        fixture
            .diary
            .lock_import()
            .unwrap()
            .read(&result.migrated[0].diary_id)
            .unwrap(),
        BODY
    );
}
