use super::*;
#[test]
fn final_inbound_known_legacy_layouts_block_both_platform_replays() {
    let root = std::env::temp_dir().join(format!(
        "avalon-inbound-final-{:032x}",
        rand::random::<u128>()
    ));
    fs::create_dir(&root).unwrap();
    let data = root.join("data");
    let launch = root.join("old-launch");
    fs::create_dir(&launch).unwrap();
    let legacy = InboundStore::new(&launch);
    for channel in ["qq", "feishu"] {
        assert!(legacy
            .claim(channel, "app", "private", "chat", "old")
            .unwrap());
    }
    let protected = InboundStore::with_continuity(&data, true);
    assert!(protected
        .claim("qq", "app", "private", "chat", "old")
        .is_err());
    assert!(!data.join("channels/inbound-v1").exists());
    confirm_layout(&data, std::slice::from_ref(&launch)).unwrap();
    for channel in ["qq", "feishu"] {
        assert!(!protected
            .claim(channel, "app", "private", "chat", "old")
            .unwrap());
        assert!(protected
            .claim(channel, "app", "private", "chat", "new")
            .unwrap());
        let reopen = InboundStore::with_continuity(&data, true);
        assert!(!reopen
            .claim(channel, "app", "private", "chat", "new")
            .unwrap());
        assert!(reopen
            .claim(channel, "new-app", "private", "chat", "old")
            .unwrap());
    }
    assert!(confirm_layout(&data, &[]).is_err());
    assert_eq!(
        fs::read_dir(launch.join("channels/inbound-v1"))
            .unwrap()
            .count(),
        2
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn final_inbound_unknown_confirmation_and_missing_legacy_directory_pause() {
    let root = std::env::temp_dir().join(format!(
        "avalon-inbound-final-{:032x}",
        rand::random::<u128>()
    ));
    fs::create_dir(&root).unwrap();
    let data = root.join("data");
    let launch = root.join("launch");
    fs::create_dir(&launch).unwrap();
    confirm_layout(&data, std::slice::from_ref(&launch)).unwrap();
    fs::remove_dir(&launch).unwrap();
    assert!(InboundStore::with_continuity(&data, true)
        .claim("qq", "app", "private", "chat", "new")
        .is_err());
    let marker = data.join("channels/inbound-layout-v2.json");
    fs::write(&marker, b"unknown-marker").unwrap();
    assert!(confirm_layout(&data, &[]).is_err());
    assert_eq!(fs::read(marker).unwrap(), b"unknown-marker");
    fs::remove_dir_all(root).unwrap();
}
