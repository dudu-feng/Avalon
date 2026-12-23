use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[test]
fn source_scan_revision_covers_progress_callback() {
    let f = Fixture::new();
    let (s, m) = open(&f, Emb(None));
    archive(&s, A, "fourmarker");
    s.rebuild_index(&|_| {}).unwrap();
    assert!(s.rebuild_index(&|_| s.delete_session(A).unwrap()).is_err());
    assert!(m.get(AD).unwrap().is_none());
    assert!(open(&f, Emb(None)).1.get(AD).unwrap().is_none());
}

#[test]
fn missing_root_keeps_old_index_but_valid_empty_root_can_publish() {
    let f = Fixture::new();
    let (s, m) = open(&f, Emb(None));
    archive(&s, A, "fourmarker");
    s.rebuild_index(&|_| {}).unwrap();
    let root = s.session_path();
    let backup = root.with_extension("review4-held");
    fs::rename(&root, &backup).unwrap();
    let stats = s.rebuild_index(&|_| {}).unwrap();
    assert!(!stats.cleared && !stats.errors.is_empty());
    assert!(m.get(AD).unwrap().is_some());
    let cfg = s.config.get();
    let (_, again) =
        vector::build(&cfg, EmbedderHandle::from_embedder(Arc::new(Emb(None)))).unwrap();
    assert!(again.get(AD).unwrap().is_some());
    fs::create_dir(&root).unwrap();
    assert!(s.rebuild_index(&|_| {}).unwrap().cleared);
    assert!(m.get(AD).unwrap().is_none());
    fs::remove_dir(&root).unwrap();
    fs::rename(backup, root).unwrap();
}

#[test]
fn legacy_current_conflict_keeps_old_index_and_main_stays_authoritative() {
    let f = Fixture::new();
    let (s, m) = open(&f, Emb(None));
    let mut a = archive(&s, A, "fourmarker authoritative");
    s.rebuild_index(&|_| {}).unwrap();
    a.status = SessionStatus::Active;
    a.compressed = vec![chunk(1, "stale")];
    let legacy = s.session_path().join("current/qq.json");
    fs::write(&legacy, serde_json::to_vec(&a).unwrap()).unwrap();
    let stats = s.rebuild_index(&|_| {}).unwrap();
    assert!(!stats.cleared && !stats.errors.is_empty());
    assert!(query(m.as_ref()).contains(AD));
    assert!(query(open(&f, Emb(None)).1.as_ref()).contains(AD));
    fs::remove_file(legacy).unwrap();
    s.write_current(&a).unwrap();
    let stats = s.rebuild_index(&|_| {}).unwrap();
    assert!(stats.cleared && stats.errors.is_empty());
    assert!(m.get(AD).unwrap().unwrap().description.contains("stale"));
}

#[tokio::test]
async fn aborted_rebuild_keeps_permit_until_worker_finishes() {
    let f = Fixture::new();
    let (s, _) = open(&f, Emb(None));
    archive(&s, A, "fourmarker");
    let s = Arc::new(s);
    let engine = make_engine(&f, s.clone());
    let (entered, wait) = tokio::sync::oneshot::channel();
    let (release, blocked) = mpsc::channel();
    let mut entered = Some(entered);
    let blocked = Mutex::new(blocked);
    let sender = Mutex::new(entered.take());
    let other = engine.clone();
    let task = tokio::spawn(async move {
        other
            .rebuild_memory_index(move |_| {
                if let Some(tx) = sender.lock().unwrap().take() {
                    let _ = tx.send(());
                    blocked
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(8))
                        .unwrap();
                }
            })
            .await
    });
    wait.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let mut deleting = std::pin::pin!(engine.delete_session(A));
    let first = futures_util::poll!(deleting.as_mut());
    let waited = first.is_pending();
    release.send(()).unwrap();
    if waited {
        deleting.await.unwrap();
    } else {
        let _ = first.map(|r| r.unwrap());
    }
    // 再取得一次许可，确保已启动的阻塞工作真正结束后才独立重开。
    engine.run_maintenance(|| Ok(())).await.unwrap();
    assert!(waited, "等待者取消后，阻塞工作仍须持有许可");
    assert!(open(&f, Emb(None)).1.get(AD).unwrap().is_none());
    assert!(!s.history_dir().join(A).exists());
}

#[test]
fn missing_stage_source_keeps_old_index() {
    let f = Fixture::new();
    let (s, m) = open(&f, Emb(None));
    let mut a = archive(&s, A, "fourmarker");
    s.rebuild_index(&|_| {}).unwrap();
    a.compressed = vec![chunk(2, "recent")];
    a.super_compressed = serde_json::from_value(
        json!({"chunk":"merged_1_1","overview":["stage"],"merged_from_chunks":["1"]}),
    )
    .unwrap();
    s.write_session_index(&a).unwrap();
    let stats = s.rebuild_index(&|_| {}).unwrap();
    assert!(!stats.cleared && !stats.errors.is_empty());
    assert!(m.get(AD).unwrap().is_some());
    let (_, again) = open(&f, Emb(None));
    assert!(query(again.as_ref()).contains(AD));
    s.delete_session(A).unwrap();
    assert!(m.get(AD).unwrap().is_none());
}

#[cfg(windows)]
#[test]
fn publish_failure_keeps_old_index() {
    let f = Fixture::new();
    let (s, m) = open(&f, Emb(None));
    archive(&s, A, "fourmarker");
    s.rebuild_index(&|_| {}).unwrap();
    let bin = s.config.get().vector_db_path().join("memory.bin");
    let before = fs::read(&bin).unwrap();
    let index = s.history_dir().join(A).join("index.json");
    let mut a = s.read_session_file(&index).unwrap();
    a.compressed[0] = chunk(1, "changed");
    s.write_session_index(&a).unwrap();
    let held = hold(&bin);
    assert!(s.rebuild_index(&|_| {}).is_err());
    drop(held);
    assert_eq!(fs::read(&bin).unwrap(), before);
    assert!(query(m.as_ref()).contains(AD));
    let (_, again) = open(&f, Emb(None));
    assert!(query(again.as_ref()).contains(AD));
    s.rebuild_index(&|_| {}).unwrap();
    assert!(!query(m.as_ref()).contains(AD));
}

#[test]
fn old_candidate_cannot_restore_deleted_document() {
    let f = Fixture::new();
    let (tx1, rx1) = mpsc::channel();
    let (tx2, rx2) = mpsc::channel();
    let (s, m) = open(&f, Emb(Some((tx1, Mutex::new(rx2)))));
    archive(&s, A, "fourmarker");
    std::thread::scope(|scope| {
        let rebuilding = scope.spawn(|| s.rebuild_index(&|_| {}));
        rx1.recv_timeout(Duration::from_secs(8)).unwrap();
        s.delete_session(A).unwrap();
        tx2.send(()).unwrap();
        assert!(rebuilding.join().unwrap().is_err());
    });
    assert!(m.get(AD).unwrap().is_none());
    assert!(open(&f, Emb(None)).1.get(AD).unwrap().is_none());
}

#[test]
fn rebuild_failure() {
    for broken in [false, true] {
        let f = Fixture::new();
        let (s, m) = open(&f, Emb(None));
        archive(&s, A, "fourmarker");
        let mut d = s.read_current().unwrap();
        d.compressed = vec![chunk(1, "fourmarker second")];
        d.compress_round = 1;
        s.write_raw_chunk(&d.id, 1, &[message("tail")]).unwrap();
        s.write_current(&d).unwrap();
        let key = format!("{}_chunk_1", d.id);
        assert_eq!(s.rebuild_index(&|_| {}).unwrap().total_chunks, 2);
        assert!(query(m.as_ref()).contains(&key));
        let flag = AtomicBool::new(true);
        assert!(
            s.rebuild_index_cancellable(&|_| {}, Some(&flag))
                .unwrap()
                .cancelled
        );
        assert_eq!(s.vector.len(), 2);
        flag.store(false, Ordering::Relaxed);
        let late = s
            .rebuild_index_cancellable(&|_| flag.store(true, Ordering::Relaxed), Some(&flag))
            .unwrap();
        assert!(!late.cancelled);
        assert_eq!(late.total_chunks, 2);
        if broken {
            fs::write(s.current_file(), "{bad").unwrap();
            let result = s.rebuild_index(&|_| {});
            assert!(result.is_err() || !result.unwrap().errors.is_empty());
        } else {
            d.compressed = vec![chunk(1, "FAILENCODE")];
            s.write_current(&d).unwrap();
            assert!(s.rebuild_index(&|_| {}).is_err());
        }
        let (_, again) = open(&f, Emb(None));
        assert!(query(again.as_ref()).contains(AD));
        assert!(query(again.as_ref()).contains(&key));
        assert!(m.get(&key).unwrap().is_some());
        println!("R4 重建：parse_error={broken}，失败后重开仍保留两条旧文档，提前取消保留旧库，晚取消完整结束");
    }
}
#[test]
fn scan_vs_rebuild() {
    let f = Fixture::new();
    let (s, m) = open(&f, Emb(None));
    let mut d = s.read_current().unwrap();
    d.compressed = vec![chunk(2, "later")];
    d.compress_round = 2;
    d.super_compressed = serde_json::from_value(
        json!({"chunk":"merged_1_1","overview":["stage"],"merged_from_chunks":["1"]}),
    )
    .unwrap();
    s.write_current(&d).unwrap();
    for n in 1..=2 {
        s.write_raw_chunk(&d.id, n, &[message("original")]).unwrap();
    }
    let dir = s.history_dir().join(&d.id).join("chunks");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("1.json"),
        serde_json::to_vec(&chunk(1, "fourmarker")).unwrap(),
    )
    .unwrap();
    let files = crate::file::FileStore::new(f.root.join("files"));
    let check = || {
        crate::maintenance::steps::vector::check(&crate::maintenance::types::MaintenanceCtx::new(
            &s.config,
            &s,
            s.vector.as_ref(),
            &files,
        ))
    };
    assert_eq!(s.rebuild_index(&|_| {}).unwrap().total_chunks, 2);
    let c = check();
    println!("R4 check after rebuild: {}", c.detail);
    assert!(!c.detail.contains("建议重建"), "{}", c.detail);
    let key = format!("{}_chunk_1", d.id);
    assert!(query(m.as_ref()).contains(&key));
    s.vector.delete(&key).unwrap();
    assert!(!query(m.as_ref()).contains(&key));
    let c = check();
    println!("R4 check after missing doc: {}", c.detail);
    assert!(c.detail.contains("建议重建"), "{}", c.detail);
}
#[test]
fn misfiled_index() {
    let f = Fixture::new();
    let (s, m) = open(&f, Emb(None));
    archive(&s, A, "fourmarker");
    let other = s.history_dir().join("other");
    fs::rename(s.history_dir().join(A), other).unwrap();
    assert!(!s.list_sessions().unwrap().iter().any(|v| v.id == A));
    assert!(s.read_session_raw_messages(A).is_err());
    let stats = s.rebuild_index(&|_| {}).unwrap();
    assert!(!stats.errors.is_empty());
    assert!(!query(m.as_ref()).contains(AD));
    println!("R4 归属：错放索引报告错误，不发布内部 ID 对应摘要");
}
