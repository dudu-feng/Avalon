use super::*;

struct Root(PathBuf);
impl Root {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "avalon-inbound-auto-{:032x}",
            rand::random::<u128>()
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn saved_layout(data: &Path, roots: &[PathBuf], present: Vec<bool>) -> Vec<u8> {
    let body = serde_json::to_vec(&Layout {
        version: 2,
        data_root: data.to_owned(),
        legacy_launch_roots: roots.to_vec(),
        legacy_inbound_present: present,
    })
    .unwrap();
    fs::create_dir_all(data.join("channels")).unwrap();
    fs::write(layout_path(data), &body).unwrap();
    body
}

#[test]
fn auto_inbound_without_old_records_starts_without_confirmation() {
    let root = Root::new();
    let data = root.0.join("data");
    assert!(storage_error(&data, std::slice::from_ref(&root.0)).is_none());
    assert!(!data.exists(), "读取设置不能创建目录");
    let store = InboundStore::with_auto_layout(&data, vec![root.0.clone()]);
    assert!(store.claim("qq", "app", "private", "chat", "new").unwrap());
    assert!(read_layout(&data)
        .unwrap()
        .unwrap()
        .legacy_launch_roots
        .is_empty());
    let before = fs::read(layout_path(&data)).unwrap();
    assert!(!InboundStore::with_auto_layout(&data, vec![])
        .claim("qq", "app", "private", "chat", "new")
        .unwrap());
    assert_eq!(fs::read(layout_path(&data)).unwrap(), before);
}

#[test]
fn auto_inbound_discovers_and_remembers_old_records_for_both_channels() {
    let root = Root::new();
    let data = root.0.join("data");
    let launch = root.0.join("old-launch");
    let legacy = InboundStore::new(&launch);
    for channel in ["qq", "feishu"] {
        assert!(legacy
            .claim(channel, "app", "private", "chat", "old")
            .unwrap());
    }
    let original: Vec<_> = fs::read_dir(&legacy.root)
        .unwrap()
        .map(|e| {
            let path = e.unwrap().path();
            (path.clone(), fs::read(path).unwrap())
        })
        .collect();
    let store = InboundStore::with_auto_layout(&data, vec![launch.clone(), launch.join(".")]);
    for channel in ["qq", "feishu"] {
        assert!(!store
            .claim(channel, "app", "private", "chat", "old")
            .unwrap());
        assert!(store
            .claim(channel, "app", "private", "chat", "new")
            .unwrap());
        let reopened = InboundStore::with_auto_layout(&data, vec![]);
        assert!(!reopened
            .claim(channel, "app", "private", "chat", "old")
            .unwrap());
        assert!(!reopened
            .claim(channel, "app", "private", "chat", "new")
            .unwrap());
        assert!(reopened
            .claim(channel, "other-app", "private", "chat", "old")
            .unwrap());
    }
    assert_eq!(
        read_layout(&data).unwrap().unwrap().legacy_launch_roots,
        vec![launch.canonicalize().unwrap()]
    );
    for (path, before) in original {
        assert_eq!(fs::read(path).unwrap(), before);
    }
    assert_eq!(fs::read_dir(&legacy.root).unwrap().count(), 2);
}

#[test]
fn auto_inbound_extends_previous_layout_and_keeps_unknown_claims() {
    let root = Root::new();
    let data = root.0.join("data");
    let launch1 = root.0.join("launch1");
    let launch2 = root.0.join("launch2");
    let old = InboundStore::new(&launch1);
    old.claim("qq", "app", "private", "chat", "first").unwrap();
    for entry in fs::read_dir(&old.root).unwrap() {
        fs::write(entry.unwrap().path(), b"unknown").unwrap();
    }
    saved_layout(&data, std::slice::from_ref(&launch1), vec![true]);
    InboundStore::new(&launch2)
        .claim("qq", "app", "private", "chat", "second")
        .unwrap();
    let store = InboundStore::with_auto_layout(&data, vec![launch2.clone()]);
    for message in ["first", "second"] {
        assert!(!store
            .claim("qq", "app", "private", "chat", message)
            .unwrap());
    }
    let old_layout = read_layout(&data).unwrap().unwrap();
    assert_eq!(old_layout.legacy_launch_roots.len(), 2);
    assert!(old_layout
        .legacy_launch_roots
        .contains(&launch1.canonicalize().unwrap()));
    assert!(old_layout
        .legacy_launch_roots
        .contains(&launch2.canonicalize().unwrap()));
    let mut limited = InboundStore::with_auto_layout(&data, vec![]);
    limited.capacity = 2;
    assert!(limited
        .claim("qq", "app", "private", "chat", "new")
        .is_err());
}

#[test]
fn auto_inbound_missing_empty_launch_is_normal_but_missing_records_pause() {
    let root = Root::new();
    let data = root.0.join("data");
    let missing = root.0.join("unused-launch");
    saved_layout(&data, std::slice::from_ref(&missing), vec![false]);
    assert!(storage_error(&data, &[]).is_none());
    assert!(InboundStore::with_auto_layout(&data, vec![])
        .claim("qq", "app", "private", "chat", "new")
        .unwrap());
    let known = root.0.join("known-launch");
    let before = saved_layout(&data, &[known], vec![true]);
    assert!(storage_error(&data, &[]).unwrap().contains("缺失"));
    assert!(InboundStore::with_auto_layout(&data, vec![])
        .claim("qq", "app", "private", "chat", "next")
        .is_err());
    assert_eq!(fs::read(layout_path(&data)).unwrap(), before);
}

#[test]
fn auto_inbound_bad_layout_or_candidate_never_overwrites_evidence() {
    let root = Root::new();
    let data = root.0.join("data");
    fs::create_dir_all(data.join("channels")).unwrap();
    fs::write(layout_path(&data), b"unknown-marker").unwrap();
    let store = InboundStore::with_auto_layout(&data, vec![]);
    assert!(storage_error(&data, &[]).is_some());
    assert!(store.claim("qq", "app", "private", "chat", "new").is_err());
    assert_eq!(fs::read(layout_path(&data)).unwrap(), b"unknown-marker");
    assert!(!store.root.exists());
    fs::remove_file(layout_path(&data)).unwrap();
    let launch = root.0.join("launch");
    fs::create_dir_all(launch.join("channels")).unwrap();
    fs::write(launch.join("channels/inbound-v1"), b"blocked").unwrap();
    assert!(InboundStore::with_auto_layout(&data, vec![launch.clone()])
        .claim("qq", "app", "private", "chat", "new")
        .is_err());
    assert!(!layout_path(&data).exists());
    assert_eq!(
        fs::read(launch.join("channels/inbound-v1")).unwrap(),
        b"blocked"
    );
}

#[test]
fn auto_inbound_concurrent_child() {
    let Some(root) = std::env::var_os("AVALON_AUTO_INBOUND_CHILD_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let launch = root.join(std::env::var("AVALON_AUTO_INBOUND_CHILD_LAUNCH").unwrap());
    let claimed = InboundStore::with_auto_layout(&root.join("data"), vec![launch])
        .claim("qq", "app", "private", "chat", "shared")
        .unwrap();
    println!("AUTO_CLAIM={claimed}");
}

#[test]
fn auto_inbound_concurrent_processes_preserve_both_roots_and_one_claim() {
    let root = Root::new();
    let mut children = Vec::new();
    for launch in ["one", "two"] {
        let path = root.0.join(launch);
        InboundStore::new(&path)
            .claim("qq", "app", "private", "chat", launch)
            .unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "channel::common::inbound::review8::auto_inbound_concurrent_child",
                "--nocapture",
            ])
            .env("AVALON_AUTO_INBOUND_CHILD_ROOT", &root.0)
            .env("AVALON_AUTO_INBOUND_CHILD_LAUNCH", launch)
            .env_remove("AVALON_LOCAL_TESTS")
            .env_remove("AVALON_SESSION_SAMPLE")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        children.push(child);
    }
    let mut claimed = 0;
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("1 passed"), "{stdout}");
        claimed += usize::from(stdout.contains("AUTO_CLAIM=true"));
    }
    assert_eq!(claimed, 1);
    let data = root.0.join("data");
    assert_eq!(
        read_layout(&data)
            .unwrap()
            .unwrap()
            .legacy_launch_roots
            .len(),
        2
    );
    let reopened = InboundStore::with_auto_layout(&data, vec![]);
    for message in ["one", "two", "shared"] {
        assert!(!reopened
            .claim("qq", "app", "private", "chat", message)
            .unwrap());
    }
}

#[test]
fn auto_inbound_failed_layout_publication_does_not_claim_message() {
    let root = Root::new();
    let data = root.0.join("data");
    fs::create_dir_all(data.join("channels/inbound-layout.lock")).unwrap();
    let store = InboundStore::with_auto_layout(&data, vec![]);
    assert!(store.claim("qq", "app", "private", "chat", "new").is_err());
    assert!(!store.root.exists());
    assert!(!layout_path(&data).exists());
    fs::remove_dir(data.join("channels/inbound-layout.lock")).unwrap();
    assert!(store.claim("qq", "app", "private", "chat", "new").unwrap());
}
