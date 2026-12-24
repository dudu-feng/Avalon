use super::*;
use std::fs;
struct Fixture {
    root: PathBuf,
    store: TaskStore,
}
impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("avalon-review7-a-{:032x}", rand::random::<u128>()));
        fs::create_dir(&root).unwrap();
        let store = TaskStore::new(root.join("tasks.json"));
        Self { root, store }
    }
    fn create(&self) -> Result<ScheduledTask> {
        self.store.create(
            TaskSource::User,
            "原任务",
            "运行",
            super::super::parse_schedule("once", "2020-01-01 10:00")?,
            TaskNotifyChannel::Qq,
            Some("A"),
        )
    }
    fn block(&self) {
        fs::create_dir(self.root.join("tasks.json.tmp")).unwrap();
    }
    fn unblock(&self) {
        fs::remove_dir(self.root.join("tasks.json.tmp")).unwrap();
    }
    fn disk(&self) -> Vec<u8> {
        fs::read(self.root.join("tasks.json")).unwrap()
    }
    fn reopen(&self) -> TaskStore {
        TaskStore::new(self.root.join("tasks.json"))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap()
    }
}
#[test]
fn failed_create_cannot_be_scanned_or_later_saved() {
    let f = Fixture::new();
    f.block();
    assert!(f.create().is_err());
    assert!(f.store.due_tasks().is_empty());
    assert!(f.store.list().is_empty());
    f.unblock();
    let t = f.create().unwrap();
    assert_eq!(f.reopen().list().len(), 1);
    assert!(f.store.claim_run(&t.id, None).unwrap().is_some());
}
#[test]
fn failed_edit_keeps_original_content_and_destination() {
    let f = Fixture::new();
    let t = f.create().unwrap();
    let before = f.disk();
    f.block();
    assert!(f
        .store
        .update(
            &t.id,
            "新名",
            "新内容",
            t.schedule,
            TaskNotifyChannel::Qq,
            Some("B")
        )
        .is_err());
    assert_eq!(f.disk(), before);
    assert_eq!(f.store.list()[0].notify_target.as_deref(), Some("A"));
    f.unblock();
    f.store.toggle(&t.id, true).unwrap();
    assert_eq!(f.reopen().list()[0].prompt, "运行");
}
#[test]
fn failed_toggle_and_delete_preserve_task() {
    let f = Fixture::new();
    let t = f.create().unwrap();
    f.block();
    assert!(f.store.toggle(&t.id, false).is_err());
    assert!(f.store.list()[0].enabled);
    assert!(f.store.delete(&t.id).is_err());
    assert_eq!(f.store.list().len(), 1);
    f.unblock();
    f.store.mark_read(&t.id).unwrap();
    assert!(f.reopen().list()[0].enabled);
}
#[test]
fn failed_finish_preserves_running() {
    let f = Fixture::new();
    let t = f.create().unwrap();
    let (_, i) = f.store.claim_run(&t.id, None).unwrap().unwrap();
    f.block();
    assert!(f.store.finish_run(&t.id, i, RunStatus::Succeeded).is_err());
    assert_eq!(f.store.list()[0].runs[i].status, RunStatus::Running);
    f.unblock();
    assert_eq!(f.reopen().list()[0].runs[i].status, RunStatus::Running);
}
#[test]
fn failed_recovery_keeps_running() {
    let f = Fixture::new();
    let t = f.create().unwrap();
    f.store.claim_run(&t.id, None).unwrap().unwrap();
    f.block();
    assert!(f.store.recover_interrupted().is_err());
    assert_eq!(f.store.list()[0].runs[0].status, RunStatus::Running);
    f.unblock();
    f.store.recover_interrupted().unwrap();
    assert_eq!(f.reopen().list()[0].runs[0].status, RunStatus::Interrupted);
}
#[test]
fn damaged_data_never_accepts_creation() {
    for data in [b"[broken".as_slice(), b"\xffold", br#"[{"id":"old"}]"#] {
        let f = Fixture::new();
        fs::write(f.root.join("tasks.json"), data).unwrap();
        for _ in 0..2 {
            let s = f.reopen();
            assert!(s
                .create(
                    TaskSource::User,
                    "新任务",
                    "运行",
                    super::super::parse_schedule("once", "2020-01-01").unwrap(),
                    TaskNotifyChannel::None,
                    None
                )
                .is_err());
            assert!(s.due_tasks().is_empty());
            assert_eq!(f.disk(), data);
        }
    }
}
#[test]
fn duplicate_id_never_deleted_or_claimed() {
    let f = Fixture::new();
    let a = f.create().unwrap();
    let mut b = a.clone();
    b.name = "另一任务".into();
    let bytes = serde_json::to_vec(&vec![a.clone(), b]).unwrap();
    fs::write(f.root.join("tasks.json"), &bytes).unwrap();
    let s = f.reopen();
    assert!(s.delete(&a.id).is_err());
    assert!(s.claim_run(&a.id, None).is_err());
    assert!(s.due_tasks().is_empty());
    assert_eq!(f.disk(), bytes);
}
#[test]
fn missing_execution_is_an_error() {
    let f = Fixture::new();
    let a = f.create().unwrap();
    assert!(f.store.finish_run(&a.id, 2, RunStatus::Succeeded).is_err());
    assert!(f
        .store
        .record_notify_error("missing", 0, "err".into())
        .is_err());
}

#[test]
fn every_precommit_failure_preserves_memory_disk_and_next_save() {
    for point in 1..=3 {
        let f = Fixture::new();
        let t = f.create().unwrap();
        let before = f.disk();
        f.store
            .failure
            .store(point, std::sync::atomic::Ordering::Relaxed);
        assert!(f.store.toggle(&t.id, false).is_err());
        assert!(f.store.list()[0].enabled);
        assert_eq!(f.disk(), before);
        assert!(f.reopen().list()[0].enabled);
        assert_eq!(fs::read_dir(&f.root).unwrap().count(), 1);
        f.store
            .failure
            .store(0, std::sync::atomic::Ordering::Relaxed);
        f.store.mark_read(&t.id).unwrap();
        assert!(f.reopen().list()[0].enabled);
    }
}
#[test]
fn post_publish_uncertainty_pauses_until_reload() {
    let f = Fixture::new();
    let t = f.create().unwrap();
    f.store
        .failure
        .store(4, std::sync::atomic::Ordering::Relaxed);
    assert!(f.store.toggle(&t.id, false).is_err());
    assert!(!f.store.list()[0].enabled);
    assert!(!f.reopen().list()[0].enabled);
    assert!(f.store.checked_list().is_err());
    assert!(f.store.toggle(&t.id, true).is_err());
    f.store
        .failure
        .store(0, std::sync::atomic::Ordering::Relaxed);
    f.store.reload().unwrap();
    assert!(!f.store.list()[0].enabled);
}
#[test]
fn repair_requires_valid_original_and_repeated_restart_preserves_unknown_temp() {
    let f = Fixture::new();
    let t = f.create().unwrap();
    let original = f.disk();
    fs::write(f.root.join("tasks.json"), b"bad").unwrap();
    let s = f.reopen();
    assert!(s.checked_list().is_err());
    assert!(s.reload().is_err());
    fs::write(f.root.join("tasks.json"), &original).unwrap();
    s.reload().unwrap();
    assert_eq!(s.checked_list().unwrap()[0].id, t.id);
    fs::write(f.root.join("tasks.json.tmp"), b"unknown").unwrap();
    for _ in 0..2 {
        let s = f.reopen();
        assert!(s.checked_list().is_err());
        assert!(s.reload().is_err());
        assert!(s.recover_interrupted().is_err());
        assert_eq!(f.disk(), original);
    }
    assert_eq!(fs::read(f.root.join("tasks.json.tmp")).unwrap(), b"unknown");
}
#[test]
fn reload_does_not_reclassify_a_live_execution() {
    let f = Fixture::new();
    let t = f.create().unwrap();
    let (_, i) = f.store.claim_run(&t.id, None).unwrap().unwrap();
    assert!(f.store.reload().is_err());
    assert_eq!(f.store.list()[0].runs[i].status, RunStatus::Running);
    assert!(f.store.claim_run(&t.id, Some(i)).unwrap().is_none());
    f.store.finish_run(&t.id, i, RunStatus::Succeeded).unwrap();
    f.store.reload().unwrap();
    assert_eq!(f.store.list()[0].runs[i].status, RunStatus::Succeeded);
}
#[test]
fn external_edits_are_preserved_until_explicit_reload() {
    let f = Fixture::new();
    let t = f.create().unwrap();
    let mut changed = f.store.list();
    changed[0].name = "人工修复".into();
    let bytes = serde_json::to_vec(&changed).unwrap();
    fs::write(f.root.join("tasks.json"), &bytes).unwrap();
    assert!(f.store.toggle(&t.id, false).is_err());
    assert_eq!(f.disk(), bytes);
    assert!(f.store.checked_list().is_err());
    f.store.reload().unwrap();
    assert_eq!(f.store.checked_list().unwrap()[0].name, "人工修复");
}
#[test]
fn id_generation_retries_colliding_candidate() {
    let f = Fixture::new();
    let t = f.create().unwrap();
    let mut ids = vec![t.id.clone(), t.id.clone(), "task_unique".into()].into_iter();
    assert_eq!(
        unique_id(&f.store.list(), || ids.next().unwrap()),
        "task_unique"
    );
}
#[test]
fn failed_read_and_notify_updates_are_not_published() {
    let f = Fixture::new();
    let t = f.create().unwrap();
    let (_, i) = f.store.claim_run(&t.id, None).unwrap().unwrap();
    f.store.finish_run(&t.id, i, RunStatus::Succeeded).unwrap();
    f.store
        .failure
        .store(3, std::sync::atomic::Ordering::Relaxed);
    assert!(f.store.mark_read(&t.id).is_err());
    assert_eq!(f.store.unread_count(), 1);
    assert_eq!(f.reopen().unread_count(), 1);
    assert!(f
        .store
        .record_notify_error(&t.id, i, "fixture".into())
        .is_err());
    assert!(f.store.list()[0].runs[i].notify_error.is_none());
}
