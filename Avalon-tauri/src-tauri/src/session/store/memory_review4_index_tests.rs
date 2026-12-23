mod memory_review4_d {
    include!("memory_review4_d_tests.rs");
}
use super::*;
use crate::config::SearchMode;
use crate::embedding::Embedder;
use crate::tool::memory_tools::{read_memory_chunk, search_session_memory};
use std::sync::{mpsc, Mutex};
use std::time::Duration;
pub(super) struct Emb(pub(super) Option<(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>)>);
impl Embedder for Emb {
    fn dim(&self) -> usize {
        512
    }
    fn doc_embedding(&self, text: &str) -> Result<Vec<f32>> {
        if let Some((tx, rx)) = &self.0 {
            tx.send(()).unwrap();
            rx.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(8))
                .unwrap();
        }
        if text.contains("FAILENCODE") {
            anyhow::bail!("模拟编码失败")
        };
        let mut v = vec![0.; 512];
        v[0] = 1.;
        Ok(v)
    }
    fn query_embedding(&self, text: &str) -> Result<Vec<f32>> {
        self.doc_embedding(text)
    }
    fn batch_doc_embedding(&self, _: &[String]) -> Result<Vec<Vec<f32>>> {
        unreachable!()
    }
}
pub(super) fn open(f: &Fixture, emb: Emb) -> (FileSessionStore, Arc<dyn vector::MemoryIndex>) {
    let cfg = f.store.config.get();
    let (v, m) = vector::build(&cfg, EmbedderHandle::from_embedder(Arc::new(emb))).unwrap();
    (
        FileSessionStore::new(f.store.config.clone(), f.store.llm.clone(), v),
        m,
    )
}
pub(super) fn chunk(n: usize, s: &str) -> CompressedChunk {
    serde_json::from_value(json!({"schema_version":2,"chunk":n,"summary":[s]})).unwrap()
}
pub(super) fn archive(s: &FileSessionStore, id: &str, t: &str) -> SessionData {
    let mut a = SessionData::new_active(id.into());
    a.status = SessionStatus::Archived;
    a.compress_round = 1;
    a.compressed = vec![chunk(1, t)];
    s.write_session_index(&a).unwrap();
    s.write_raw_chunk(id, 1, &[message(t)]).unwrap();
    a
}
fn query(m: &dyn vector::MemoryIndex) -> String {
    search_session_memory(
        &json!({"query":"fourmarker","mode":"keyword"}),
        m,
        SearchMode::Keyword,
        None,
    )
}
const A: &str = "main_2024-01-01-01_02_03";
const AD: &str = "main_2024-01-01-01_02_03_chunk_1";
pub(super) fn make_engine(f: &Fixture, session: Arc<FileSessionStore>) -> Arc<crate::engine::Engine> {
    use crate::{
        channel::contact::ContactStore, engine::Engine, file::FileStore, prompt::PromptAssembler,
        soul::SoulRegistry, usage::UsageStore, vision::VisionService,
    };
    let cfg = f.store.config.get();
    let soul = Arc::new(SoulRegistry::new(f.root.join("soul")));
    soul.init().unwrap();
    let usage = Arc::new(UsageStore::new(f.root.join("usage.json")));
    let vision = Arc::new(VisionService::new(
        f.store.config.clone(),
        f.store.llm.clone(),
        Arc::new(FileStore::new(cfg.paths.file_root)),
        usage.clone(),
        None,
    ));
    Arc::new(Engine::new(
        f.store.config.clone(),
        f.store.llm.clone(),
        Arc::new(PromptAssembler::new(soul)),
        Arc::new(crate::tool::ToolSet::new()),
        session,
        usage,
        vision,
        Arc::new(ContactStore::new(f.root.join("contacts.json"))),
    ))
}

#[tokio::test]
async fn race() {
    let f = Fixture::new();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = mpsc::channel();
    // 编码器使用同步屏障；通知桥只负责让异步测试不阻塞 runtime。
    let (tx, rx) = mpsc::channel();
    let (s, _) = open(&f, Emb(Some((tx, Mutex::new(release_rx)))));
    archive(&s, A, "fourmarker");
    let s = Arc::new(s);
    let engine = make_engine(&f, s.clone());
    let task_engine = engine.clone();
    let rebuilding = tokio::spawn(async move { task_engine.rebuild_memory_index(|_| {}).await });
    tokio::task::spawn_blocking(move || {
        rx.recv_timeout(Duration::from_secs(8)).unwrap();
        let _ = entered_tx.send(());
    });
    tokio::time::timeout(Duration::from_secs(10), entered_rx)
        .await
        .unwrap()
        .unwrap();
    let mut deleting = std::pin::pin!(engine.delete_session(A));
    let polled = futures_util::poll!(deleting.as_mut());
    let waited = polled.is_pending();
    release_tx.send(()).unwrap();
    rebuilding.await.unwrap().unwrap();
    if waited {
        deleting.await.unwrap();
    } else {
        let _ = polled.map(|r| r.unwrap());
    }
    assert!(waited, "删除必须等待重建持有的许可");
    let (_, m) = open(&f, Emb(None));
    assert!(!query(m.as_ref()).contains(AD));
    assert!(!s.history_dir().join(A).exists());
}

#[tokio::test]
async fn rebuild_rejects_busy_maintenance() {
    let f = Fixture::new();
    let engine = make_engine(&f, Arc::new(f.reopen()));
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (release, wait) = mpsc::channel();
    let other = engine.clone();
    let busy = tokio::spawn(async move {
        other
            .run_maintenance(move || {
                let _ = tx.send(());
                wait.recv_timeout(Duration::from_secs(8)).unwrap();
                Ok(())
            })
            .await
    });
    rx.await.unwrap();
    let result = engine.rebuild_memory_index(|_| {}).await;
    release.send(()).unwrap();
    busy.await.unwrap().unwrap();
    assert!(result.is_err());
    engine.rebuild_memory_index(|_| {}).await.unwrap();
}

#[test]
fn delete_matches_full_session() {
    for id in [A, "legacy_chunk_mid-000001"] {
        let f = Fixture::new();
        let (s, m) = open(&f, Emb(None));
        archive(&s, id, "fourmarker");
        let removed = format!("{id}_chunk_7");
        let controls = [
            format!("{id}-000001_chunk_7"),
            format!("{id}_more_chunk_7"),
            "unrelated_chunk_7".into(),
        ];
        for key in std::iter::once(&removed).chain(controls.iter()) {
            s.vector
                .insert(key, "fourmarker", &[], "2024-01-01-01_02_03")
                .unwrap();
        }
        s.delete_session(id).unwrap();
        let (_, again) = open(&f, Emb(None));
        for reader in [m.as_ref(), again.as_ref()] {
            assert!(reader.get(&removed).unwrap().is_none());
            for key in &controls {
                assert!(reader.get(key).unwrap().is_some());
            }
        }
    }
}

#[test]
fn orphan_delete() {
    let f = Fixture::new();
    let (s, m) = open(&f, Emb(None));
    let mut a = archive(&s, A, "fourmarker");
    a.compressed = vec![chunk(2, "recent")];
    a.compress_round = 2;
    a.super_compressed = serde_json::from_value(
        json!({"chunk":"merged_1_1","overview":["stage"],"merged_from_chunks":["1"]}),
    )
    .unwrap();
    s.write_session_index(&a).unwrap();
    s.write_raw_chunk(A, 2, &[message("recent")]).unwrap();
    s.vector
        .insert(AD, "fourmarker", &[], "2024-01-01-01_02_03")
        .unwrap();
    assert!(query(m.as_ref()).contains(AD));
    s.delete_session(A).unwrap();
    assert!(!s.history_dir().join(A).exists());
    let (_, again) = open(&f, Emb(None));
    assert!(!query(again.as_ref()).contains(AD));
    assert!(!read_memory_chunk(&json!({"doc_id":AD}), again.as_ref(), None).contains("fourmarker"));
    println!("R4 删除：源块缺失时仍清除全部目标索引，关键词与详情均不可查");
}
