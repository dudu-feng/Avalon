use super::*;
#[test]
fn final_owner_failed_first_binding_cannot_be_taken_by_another_identity() {
    let root = std::env::temp_dir().join(format!(
        "avalon-owner-final-{:032x}",
        rand::random::<u128>()
    ));
    std::fs::create_dir(&root).unwrap();
    let store = ContactStore::new(root.join("contacts.json"));
    *store.failure.lock().unwrap() = Some(TestFailure::Rename);
    assert!(store.record_owner("qq", "old-owner", "").is_err());
    *store.failure.lock().unwrap() = None;
    assert!(store.record_owner("qq", "other-owner", "").is_err());
    assert!(store.owner("qq").is_none());
    assert!(store.record_owner("qq", "old-owner", "").unwrap());
    assert_eq!(
        ContactStore::new(root.join("contacts.json"))
            .owner_open_id("qq")
            .as_deref(),
        Some("old-owner")
    );
    // 某渠道待迁移不阻断另一个渠道。
    assert!(store.record_owner("feishu", "ou_owner", "").unwrap());
    std::fs::remove_dir_all(root).unwrap();
}
