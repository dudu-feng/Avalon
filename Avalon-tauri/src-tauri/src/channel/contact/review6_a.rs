use super::*;
use std::fs;

struct Fixture {
    root: PathBuf,
    path: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "avalon-review6-a-{}-{stamp}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        Self {
            path: root.join("contacts.json"),
            root,
        }
    }

    fn store(&self) -> ContactStore {
        ContactStore::new(self.path.clone())
    }

    fn original_bytes(&self, bytes: &[u8]) -> bool {
        fs::read_dir(&self.root)
            .unwrap()
            .flatten()
            .any(|e| fs::read(e.path()).ok().as_deref() == Some(bytes))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn inject(store: &ContactStore, point: Option<TestFailure>) {
    *store.failure.lock().unwrap() = point;
}

#[test]
fn save_owner() {
    for point in [
        TestFailure::BeforeWrite,
        TestFailure::Write,
        TestFailure::Sync,
        TestFailure::Rename,
    ] {
        let f = Fixture::new();
        let c = f.store();
        for (channel, old, new) in [("feishu", "ou_old", "ou_new"), ("qq", "old", "new")] {
            c.set_owner(channel, old, "old").unwrap();
            let bytes = fs::read(&f.path).unwrap();
            inject(&c, Some(point));
            assert!(c.set_owner(channel, new, "new").is_err());
            assert_eq!(fs::read(&f.path).unwrap(), bytes);
            assert_eq!(c.owner_open_id(channel).as_deref(), Some(old));
            assert!(c.is_owner(channel, old));
            assert!(!c.is_owner(channel, new));
            assert!(f.store().is_owner(channel, old));
            inject(&c, None);
            c.record(&format!("{channel}:friend"), "friend", "")
                .unwrap();
            assert!(f.store().is_owner(channel, old));
        }
    }
}

#[test]
fn save_auto_and_member() {
    for point in [
        TestFailure::BeforeWrite,
        TestFailure::Write,
        TestFailure::Sync,
        TestFailure::Rename,
    ] {
        let f = Fixture::new();
        let c = f.store();
        inject(&c, Some(point));
        assert!(c.record_owner("qq", "first", "first").is_err());
        assert!(!c.is_owner("qq", "first"));
        assert!(c.record("qq:friend", "friend", "").is_err());
        assert!(c.get("qq:friend").is_none());
        assert!(!f.path.exists());
        inject(&c, None);
        c.record("qq:other", "other", "").unwrap();
        assert!(f.store().owner("qq").is_none());
        assert!(f.store().get("qq:friend").is_none());
    }
}

#[test]
fn member_validation() {
    let f = Fixture::new();
    let c = f.store();
    let old = c.record("qq:member", "old", "profile").unwrap();
    let bytes = fs::read(&f.path).unwrap();
    assert!(c
        .update("qq:member", Some("new"), Some(&"x".repeat(4001)))
        .is_err());
    assert_eq!(c.get("qq:member"), Some(old.clone()));
    assert_eq!(fs::read(&f.path).unwrap(), bytes);
    c.record("qq:other", "other", "").unwrap();
    assert_eq!(f.store().get("qq:member"), Some(old));
}

#[test]
fn store_recovery() {
    let f = Fixture::new();
    assert!(f.store().record_owner("qq", "old", "").unwrap());
    fs::write(&f.path, b"{").unwrap();
    for _ in 0..3 {
        let c = f.store();
        assert!(c.owner("qq").is_none());
        assert!(c.record_owner("qq", "next", "").is_err());
        assert!(c.set_owner("feishu", "ou_next", "").is_err());
        assert!(c.record("qq:member", "member", "").is_err());
        assert!(f.original_bytes(b"{"));
    }
}

#[test]
fn unreadable_store() {
    let f = Fixture::new();
    let bytes = [0xff, 0xfe, 0xfa];
    fs::write(&f.path, bytes).unwrap();
    for _ in 0..3 {
        let c = f.store();
        assert_eq!(c.len(), 0);
        assert!(c.record("qq:sample", "member", "profile").is_err());
        assert!(c.record_owner("qq", "next", "").is_err());
        assert!(f.original_bytes(&bytes));
    }
}

#[test]
fn failed_nickname_update_and_delete_keep_committed_snapshot() {
    for point in [
        TestFailure::BeforeWrite,
        TestFailure::Write,
        TestFailure::Sync,
        TestFailure::Rename,
    ] {
        let f = Fixture::new();
        let c = f.store();
        c.record_owner("qq", "owner", "").unwrap();
        let original = c.record("qq:member", "old", "profile").unwrap();
        let bytes = fs::read(&f.path).unwrap();
        inject(&c, Some(point));
        assert!(c.record_owner("qq", "owner", "new nickname").is_err());
        assert_eq!(c.owner("qq").unwrap().name, "");
        assert!(c.update("qq:member", Some("new"), Some("changed")).is_err());
        assert!(c.delete("qq:member").is_err());
        assert_eq!(c.get("qq:member"), Some(original.clone()));
        assert_eq!(fs::read(&f.path).unwrap(), bytes);
        assert_eq!(f.store().get("qq:member"), Some(original.clone()));
        assert_eq!(
            fs::read_dir(&f.root).unwrap().count(),
            1,
            "only our temporary files may be removed"
        );
        inject(&c, None);
        c.record("qq:other", "other", "").unwrap();
        let reopened = f.store();
        assert_eq!(reopened.owner("qq").unwrap().name, "");
        assert_eq!(reopened.get("qq:member"), Some(original));
        assert!(!c.record_owner("qq", "owner", "filled").unwrap());
        assert_eq!(f.store().owner("qq").unwrap().name, "filled");
        assert!(!c.record_owner("qq", "other", "ignored").unwrap());
    }
}

#[test]
fn unknown_temporary_files_are_preserved() {
    let f = Fixture::new();
    let legacy_tmp = f.path.with_extension("json.tmp");
    let unknown_tmp = f.root.join("contacts.json.tmp-unknown");
    fs::write(&legacy_tmp, b"old temporary material").unwrap();
    fs::create_dir(&unknown_tmp).unwrap();
    fs::write(unknown_tmp.join("draft"), b"unknown draft").unwrap();
    let c = f.store();
    c.set_owner("qq", "owner", "").unwrap();
    inject(&c, Some(TestFailure::Rename));
    assert!(c.set_owner("qq", "other", "").is_err());
    assert_eq!(fs::read(legacy_tmp).unwrap(), b"old temporary material");
    assert_eq!(
        fs::read(unknown_tmp.join("draft")).unwrap(),
        b"unknown draft"
    );
    assert_eq!(fs::read_dir(&f.root).unwrap().count(), 3);
}

#[test]
fn legacy_bad_without_main_stays_blocked_but_valid_main_wins() {
    let f = Fixture::new();
    let bad = f.root.join("contacts.json.bad-20200101-000000");
    fs::write(&bad, b"legacy bytes").unwrap();
    for _ in 0..3 {
        let c = f.store();
        assert!(c.view(None, 10).status.recovery_required);
        assert!(c.record_owner("qq", "stranger", "").is_err());
        assert!(c.reload().is_err());
    }
    fs::write(
        &f.path,
        br#"{"owners":{"qq":{"id":"qq:repaired","name":"owner"}},"users":[]}"#,
    )
    .unwrap();
    let c = f.store();
    assert!(!c.view(None, 10).status.recovery_required);
    assert!(c.is_owner("qq", "repaired"));
    c.record("qq:friend", "friend", "").unwrap();
    assert_eq!(fs::read(bad).unwrap(), b"legacy bytes");
}

#[test]
fn explicit_reload_requires_a_valid_main_and_preserves_original() {
    let f = Fixture::new();
    fs::write(&f.path, b"broken").unwrap();
    let c = f.store();
    assert!(c.view(None, 10).status.recovery_required);
    assert!(c.reload().is_err());
    fs::write(&f.path, b"still broken").unwrap();
    assert!(c.reload().is_err());
    assert!(f.original_bytes(b"broken"));
    assert!(f.original_bytes(b"still broken"));
    fs::write(&f.path, br#"{"owners":{"feishu":{"id":"feishu:ou_fixed","name":"fixed"}},"users":[{"id":"qq:friend","name":"friend","profile":"preserved"}]}"#).unwrap();
    c.reload().unwrap();
    assert!(!c.view(None, 10).status.recovery_required);
    assert_eq!(c.owner_open_id("feishu").as_deref(), Some("ou_fixed"));
    assert!(
        c.owner("qq").is_none(),
        "never guess an owner from ordinary profiles"
    );
    assert_eq!(c.get("qq:friend").unwrap().profile, "preserved");
    assert!(!c.record_owner("feishu", "ou_other", "").unwrap());
    c.record("qq:other", "other", "").unwrap();
    assert!(f.store().is_owner("feishu", "ou_fixed"));
    assert!(f.original_bytes(b"broken"));
}

#[test]
fn quarantine_failure_keeps_main_and_blocks_after_reopen() {
    let f = Fixture::new();
    let c = f.store();
    c.set_owner("qq", "old", "").unwrap();
    fs::write(&f.path, b"damaged raw bytes").unwrap();
    inject(&c, Some(TestFailure::Quarantine));
    assert!(c.reload().is_err());
    assert_eq!(fs::read(&f.path).unwrap(), b"damaged raw bytes");
    assert_eq!(fs::read_dir(&f.root).unwrap().count(), 1);
    assert!(!c.is_owner("qq", "old"));
    assert!(c.owner_open_id("qq").is_none());
    assert!(c.update("qq:member", Some("x"), None).is_err());
    assert!(c.delete("qq:member").is_err());
    for _ in 0..3 {
        let reopened = f.store();
        assert!(reopened.record_owner("qq", "new", "").is_err());
        assert!(f.original_bytes(b"damaged raw bytes"));
    }
}

#[test]
fn read_io_error_does_not_accept_writes_or_destroy_material() {
    let f = Fixture::new();
    fs::create_dir(&f.path).unwrap();
    let material = f.path.join("material");
    fs::write(&material, b"unreadable store material").unwrap();
    for _ in 0..3 {
        let c = f.store();
        assert!(c.view(None, 10).status.recovery_required);
        assert!(c.record_owner("qq", "new", "").is_err());
        assert!(c.record("qq:member", "member", "").is_err());
        assert_eq!(fs::read(&material).unwrap(), b"unreadable store material");
    }
}

#[test]
fn entire_snapshot_is_validated_before_any_write() {
    let f = Fixture::new();
    let c = f.store();
    c.record("qq:member", "member", "profile").unwrap();
    let bytes = fs::read(&f.path).unwrap();
    // A corrupt candidate in an otherwise unrelated field must never be published.
    let mut candidate = c.lock().clone();
    candidate.users.push(candidate.users[0].clone());
    let mut current = c.lock();
    assert!(c.commit(&mut current, candidate).is_err());
    assert_eq!(current.users.len(), 1);
    drop(current);
    assert_eq!(fs::read(&f.path).unwrap(), bytes);
    assert_eq!(fs::read_dir(&f.root).unwrap().count(), 1);
    assert!(c.set_owner("qq", "feishu:ou_wrong", "").is_err());
    assert!(c.set_owner("qq", "qq:", "").is_err());
}

#[test]
fn recovery_default_targets_do_not_reach_channel_substitutes() {
    // Local sender substitutes receive only the same owner_open_id used by the notifier.
    // No real handles or network services are created.
    let f = Fixture::new();
    fs::write(&f.path, b"damaged").unwrap();
    let mut deliveries = [Vec::new(), Vec::new()];
    for _ in 0..3 {
        let c = f.store();
        for (i, channel) in OWNER_CHANNELS.iter().enumerate() {
            assert!(c
                .record_owner(channel, if *channel == "qq" { "new" } else { "ou_new" }, "")
                .is_err());
            if let Some(id) = c.owner_open_id(channel) {
                deliveries[i].push(id);
            }
            assert!(!c.is_owner(channel, "new"));
        }
    }
    assert!(deliveries.iter().all(Vec::is_empty));
    fs::write(&f.path, br#"{"owners":{"qq":{"id":"qq:fixed","name":""},"feishu":{"id":"feishu:ou_fixed","name":""}}}"#).unwrap();
    let c = f.store();
    for (i, channel) in OWNER_CHANNELS.iter().enumerate() {
        if let Some(id) = c.owner_open_id(channel) {
            deliveries[i].push(id);
        }
    }
    assert_eq!(deliveries[0], ["ou_fixed"]);
    assert_eq!(deliveries[1], ["fixed"]);
}

#[test]
fn owner_and_member() {
    for auto in [true, false] {
        let f = Fixture::new();
        let c = f.store();
        let original = c.record("qq:member", "member", "profile").unwrap();
        if auto {
            assert!(c.record_owner("qq", "member", "owner").unwrap());
        } else {
            c.set_owner("qq", "member", "owner").unwrap();
        }
        for c in [&c, &f.store()] {
            assert!(c.is_owner("qq", "member"));
            assert!(c.get("qq:member").is_none());
            assert!(c.find_by_name("member").is_empty());
            assert!(c.list(Some("profile"), 10).is_empty());
            assert_eq!(c.len(), 0);
            assert!(c.update("qq:member", Some("changed"), None).is_err());
            assert!(c.delete("qq:member").is_err());
        }
        c.set_owner("qq", "next", "").unwrap();
        assert_eq!(c.get("qq:member"), Some(original.clone()));
        assert_eq!(f.store().get("qq:member"), Some(original));
        assert_eq!(c.len(), 1);
    }
}
