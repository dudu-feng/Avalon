use super::*;
use std::fs;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "avalon-storage-usage-{:032x}",
            rand::random::<u128>()
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> PathBuf {
        self.0.join("usage.json")
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn sample(n: u32) -> TokenUsage {
    TokenUsage {
        input_tokens: n,
        ..Default::default()
    }
}
fn assert_totals(path: PathBuf, input: u64, requests: u64) {
    let rows = UsageStore::new(path).query_daily(1);
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].input_tokens, rows[0].requests), (input, requests));
}

#[test]
#[cfg(windows)]
fn storage_usage_read_failure_preserves_original_and_merges_once() {
    use std::os::windows::fs::OpenOptionsExt;
    let f = Fixture::new();
    let path = f.path();
    UsageStore::new(path.clone())
        .record_usage("m", &sample(100))
        .unwrap();
    let original = fs::read(&path).unwrap();
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&path)
        .unwrap();
    let store = UsageStore::new(path.clone());
    assert!(store.query_daily(1).is_empty());
    let _ = store.record_usage("m", &sample(7));
    drop(held);
    assert_eq!(fs::read(&path).unwrap(), original);
    drop(store);
    assert_totals(path.clone(), 107, 2);
    assert_totals(path, 107, 2);
}

#[test]
fn storage_usage_bad_json_keeps_delta_across_restart() {
    let f = Fixture::new();
    let path = f.path();
    UsageStore::new(path.clone())
        .record_usage("m", &sample(100))
        .unwrap();
    let original = fs::read(&path).unwrap();
    fs::write(&path, b"{bad json").unwrap();
    let store = UsageStore::new(path.clone());
    let _ = store.record_usage("m", &sample(7));
    assert_eq!(fs::read(&path).unwrap(), b"{bad json");
    drop(store);
    let _ = UsageStore::new(path.clone());
    assert_eq!(fs::read(&path).unwrap(), b"{bad json");
    fs::write(&path, &original).unwrap();
    assert_totals(path.clone(), 107, 2);
    assert_totals(path, 107, 2);
}

#[test]
fn storage_usage_external_changes_and_unknown_tmp_survive() {
    let f = Fixture::new();
    let path = f.path();
    let first = UsageStore::new(path.clone());
    first.record_usage("m", &sample(100)).unwrap();
    let stale = UsageStore::new(path.clone());
    first.record_usage("m", &sample(3)).unwrap();
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, b"unknown-original").unwrap();
    stale.record_usage("m", &sample(7)).unwrap();
    assert_eq!(fs::read(&tmp).unwrap(), b"unknown-original");
    assert_totals(path, 110, 3);
}

#[test]
fn storage_usage_replayed_delta_id_and_unknown_fields_survive() {
    let f = Fixture::new();
    let path = f.path();
    let date = chrono::Local::now().format("%Y-%m-%d").to_string();
    fs::write(&path, serde_json::to_vec(&serde_json::json!({
        "future_root":{"keep":true}, "daily": {date.clone(): {"m":{"input_tokens":100,"requests":1,"future_model":"keep"}}}
    })).unwrap()).unwrap();
    let delta = persistence::Delta::new("m", &sample(7), &date);
    let bytes = serde_json::to_vec(&delta).unwrap();
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let journal = path.with_extension("pending-v1");
    fs::create_dir(&journal).unwrap();
    let pending = journal.join(format!("{}.json", value["id"].as_str().unwrap()));
    fs::write(&pending, &bytes).unwrap();
    assert_totals(path.clone(), 107, 2);
    // 模拟累计已提交，但清理失败留下相同增量，或重启后再次发现它。
    fs::write(&pending, &bytes).unwrap();
    assert_totals(path.clone(), 107, 2);
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(saved["future_root"]["keep"], true);
    assert_eq!(saved["daily"][&date]["m"]["future_model"], "keep");
}

#[test]
fn storage_usage_busy_merge_still_preserves_delta_for_restart() {
    let f = Fixture::new();
    let path = f.path();
    UsageStore::new(path.clone())
        .record_usage("m", &sample(100))
        .unwrap();
    let store = UsageStore::new(path.clone());
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path.with_extension("usage-v1.lock"))
        .unwrap();
    lock.lock().unwrap();
    assert!(store.record_usage("m", &sample(7)).is_err());
    assert_eq!(
        fs::read_dir(path.with_extension("pending-v1"))
            .unwrap()
            .filter(|e| e
                .as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|s| s == "json"))
            .count(),
        1
    );
    drop(store);
    drop(lock);
    assert_totals(path.clone(), 107, 2);
    assert_totals(path, 107, 2);
}
