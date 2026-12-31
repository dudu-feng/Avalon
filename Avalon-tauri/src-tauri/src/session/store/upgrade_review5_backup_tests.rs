use super::super::memory_review4_index::{archive, chunk, make_engine, open, Emb};
use super::*;
use crate::maintenance::{
    types::{RunMaintenanceRequest, RunStatus},
    MaintenanceService,
};

mod memory {
    include!("upgrade_review5_memory_tests.rs");
}
mod consistency {
    include!("upgrade_review5_consistency_tests.rs");
}

const BACK: &str = "session.chunks_v2_backfill";
// 旧紧凑化行为仍做回归验证，不再向桌面注册这一有损操作。
const LEGACY_COMPACT: crate::maintenance::registry::StepDef =
    crate::maintenance::registry::StepDef {
        id: "session.chunks_v2_compact",
        needs_backup: true,
        check: crate::maintenance::steps::session::chunks_compact_check,
        apply: crate::maintenance::steps::session::compact_apply,
    };
fn service(f: &Fixture, s: &Arc<FileSessionStore>) -> Arc<MaintenanceService> {
    let contacts = Arc::new(crate::channel::contact::ContactStore::new(
        s.config.get().channel_contacts_path(),
    ));
    Arc::new(MaintenanceService::new(
        s.config.clone(),
        s.clone(),
        s.vector.clone(),
        make_engine(f, s.clone()),
        contacts,
    ))
}
fn setup() -> (Fixture, Arc<FileSessionStore>, Arc<MaintenanceService>) {
    let f = Fixture::new();
    let (s, _) = open(&f, Emb(None));
    let s = Arc::new(s);
    let svc = service(&f, &s);
    (f, s, svc)
}
fn req(action: &str) -> RunMaintenanceRequest {
    RunMaintenanceRequest {
        action_ids: vec![action.into()],
        backup: Some(true),
    }
}
fn legacy_contacts(s: &FileSessionStore) -> (PathBuf, Vec<u8>) {
    let path = s.config.get().channel_contacts_path();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let bytes = serde_json::to_vec_pretty(&serde_json::json!({
        "version": 1, "owners": {"feishu": {"id": "feishu:ou_owner", "name": ""}},
        "users": [{"id":"feishu:ou_1", "name":"", "profile":"负责校对"}]
    }))
    .unwrap();
    fs::write(&path, &bytes).unwrap();
    (path, bytes)
}

#[tokio::test]
async fn contacts_conversion_archives_exact_original_and_is_idempotent() {
    use crate::channel::contact::ContactStore;
    use crate::maintenance::{backup, registry::CONTACTS};
    let f = Fixture::new();
    let s = Arc::new(open(&f, Emb(None)).0);
    let (path, bytes) = legacy_contacts(&s);
    let contacts = Arc::new(ContactStore::new(path.clone()));
    let svc = Arc::new(MaintenanceService::new(
        s.config.clone(),
        s.clone(),
        s.vector.clone(),
        make_engine(&f, s.clone()),
        contacts.clone(),
    ));
    let plan = svc.plan(&[CONTACTS.into()], None).unwrap();
    assert!(plan.can_run && plan.will_backup);
    assert_eq!(
        (plan.files, plan.items, plan.bytes),
        (1, 2, bytes.len() as u64)
    );
    let mut refuse = req(CONTACTS);
    refuse.backup = Some(false);
    assert!(svc.run(refuse, |_| {}).await.is_err());
    assert!(svc.backups().is_empty());
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(contacts.view("feishu", None).status.legacy_version, Some(1));
    let report = svc.run(req(CONTACTS), |_| {}).await.unwrap();
    assert_eq!(report.status, RunStatus::Ok);
    assert_eq!(report.steps[0].changed, 1);
    let dir = Path::new(report.backup_path.as_ref().unwrap());
    let archive = dir.join("channel/contacts.json");
    assert_eq!(fs::read(&archive).unwrap(), bytes);
    assert_eq!(svc.backups()[0].run_id, report.run_id);
    assert!(backup::validate(dir).is_err());
    assert_eq!(
        contacts.owner_open_id("feishu").as_deref(),
        Some("ou_owner")
    );
    contacts.reload().unwrap();
    let view = contacts.view("feishu", None);
    assert!(view.bound && view.owner_private.is_none());
    assert_eq!(view.users[0].remark, "负责校对");
    assert!(view.users[0].name.starts_with("用户-"));
    let saved = fs::read(&path).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&saved).unwrap()["version"],
        2
    );
    assert!(!svc.plan(&[CONTACTS.into()], None).unwrap().can_run);
    let again = svc.run(req(CONTACTS), |_| {}).await.unwrap();
    assert!(again.backup_path.is_none());
    assert_eq!(again.steps[0].changed, 0);
    assert_eq!(fs::read(&path).unwrap(), saved);
    assert_eq!(svc.history(10).len(), 1);
    assert_eq!(svc.backups().len(), 1);
    old(&s);
    svc.run(req(BACK), |_| {}).await.unwrap();
    backup::prune(dir.parent().unwrap(), 1, 0, "");
    assert_eq!(svc.backups().len(), 2);
    fs::write(&archive, b"{}").unwrap();
    assert!(!svc
        .backups()
        .iter()
        .any(|entry| entry.run_id == report.run_id));
}

#[tokio::test]
async fn contacts_conversion_stops_on_cancel_or_changed_source() {
    use crate::maintenance::{registry::CONTACTS, types::ProgressPhase};
    for cancel in [true, false] {
        let f = Fixture::new();
        let s = Arc::new(open(&f, Emb(None)).0);
        let (path, original) = legacy_contacts(&s);
        let svc = service(&f, &s);
        let control = svc.clone();
        let source = path.clone();
        let mut replacement = original.clone();
        replacement.push(b' ');
        let expected = if cancel { &original } else { &replacement };
        let changed = replacement.clone();
        let report = svc
            .run(req(CONTACTS), move |event| {
                if event.phase == ProgressPhase::Apply {
                    if cancel {
                        assert!(control.cancel_current());
                    } else {
                        fs::write(&source, &changed).unwrap();
                    }
                }
            })
            .await
            .unwrap();
        assert_eq!(
            report.status,
            if cancel {
                RunStatus::Cancelled
            } else {
                RunStatus::Failed
            }
        );
        assert_eq!(&fs::read(path).unwrap(), expected);
        assert_eq!(
            fs::read(Path::new(&report.backup_path.unwrap()).join("channel/contacts.json"))
                .unwrap(),
            original
        );
    }
}

fn old(s: &FileSessionStore) {
    let mut d = s.read_current().unwrap();
    d.compress_round = 1;
    d.compressed = vec![chunk(1, "before")];
    d.compressed[0].schema_version = 1;
    s.write_raw_chunk(&d.id, 1, &[message("rawmarker")])
        .unwrap();
    s.write_current(&d).unwrap();
}
#[tokio::test]
async fn restore_twice_has_distinct_exact_safety_backups() {
    let (f, s, svc) = setup();
    old(&s);
    let id = svc.run(req(BACK), |_| {}).await.unwrap().run_id;
    let relative = s
        .current_file()
        .strip_prefix(&f.root)
        .unwrap()
        .to_path_buf();
    let mut dirs = Vec::new();
    for marker in ["version1", "version2"] {
        s.update_current_session(&[message(marker)]).unwrap();
        let before = fs::read(s.current_file()).unwrap();
        let restored = service(&f, &s).restore(&id).await.unwrap();
        assert!(restored.errors.is_empty());
        let safety = restored.safety_backup.expect("每次覆盖必须有本次安全备份");
        assert_eq!(
            fs::read(Path::new(&safety).join(&relative)).unwrap(),
            before
        );
        dirs.push(safety);
    }
    assert_ne!(dirs[0], dirs[1]);
    assert_eq!(svc.backups().len(), 3);
    let name = Path::new(&dirs[1]).file_name().unwrap().to_str().unwrap();
    assert!(svc.restore(name).await.unwrap().errors.is_empty());
    assert!(fs::read_to_string(s.current_file())
        .unwrap()
        .contains("version2"));
}
#[tokio::test]
async fn damaged_backup_is_rejected_before_overwrite() {
    for equal_length in [false, true] {
        let (f, s, svc) = setup();
        old(&s);
        let report = svc.run(req(BACK), |_| {}).await.unwrap();
        let source = Path::new(report.backup_path.as_ref().unwrap())
            .join(s.current_file().strip_prefix(&f.root).unwrap());
        if equal_length {
            let bytes = fs::read_to_string(&source).unwrap();
            assert!(bytes.contains("before"));
            fs::write(&source, bytes.replacen("before", "BROKEN", 1)).unwrap();
        } else {
            fs::write(source, "{").unwrap();
        }
        let before = fs::read(s.current_file()).unwrap();
        let restored = svc.restore(&report.run_id).await;
        assert!(restored.is_err() || !restored.unwrap().errors.is_empty());
        assert_eq!(fs::read(s.current_file()).unwrap(), before);
        assert!(!svc.backups().iter().any(|b| b.run_id == report.run_id));
    }
}
#[tokio::test]
async fn empty_backup_is_not_successfully_restored() {
    let (f, s, svc) = setup();
    let root = f.root.join("maintenance/backups/empty-run");
    fs::create_dir_all(root).unwrap();
    let before = fs::read(s.current_file()).unwrap();
    assert!(svc.restore("empty-run").await.is_err());
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
    assert!(!svc.backups().iter().any(|b| b.run_id == "empty-run"));
}
#[tokio::test]
async fn missing_backup_file_is_rejected() {
    let (f, s, svc) = setup();
    old(&s);
    let report = svc.run(req(BACK), |_| {}).await.unwrap();
    let source = Path::new(report.backup_path.as_ref().unwrap())
        .join(s.current_file().strip_prefix(&f.root).unwrap());
    fs::remove_file(source).unwrap();
    let before = fs::read(s.current_file()).unwrap();
    assert!(svc.restore(&report.run_id).await.is_err());
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
}
#[tokio::test]
async fn backup_refusal_control() {
    let (f, s, svc) = setup();
    old(&s);
    let before = fs::read(s.current_file()).unwrap();
    let p = f.root.join("maintenance/backups");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, "blocked").unwrap();
    assert_eq!(
        svc.run(req(BACK), |_| {}).await.unwrap().status,
        RunStatus::Failed
    );
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
    fs::remove_file(p).unwrap();
    assert_eq!(
        svc.run(req(BACK), |_| {}).await.unwrap().status,
        RunStatus::Ok
    );
}
#[tokio::test]
async fn valid_legacy_backup_can_restore_after_preflight() {
    let (f, s, svc) = setup();
    let mut old = s.read_current().unwrap();
    old.title = "old title".into();
    let source = f
        .root
        .join("maintenance/backups/legacy-run")
        .join(s.current_file().strip_prefix(&f.root).unwrap());
    write(&source, json!(old));
    let restored = svc.restore("legacy-run").await.unwrap();
    assert!(restored.errors.is_empty());
    assert_eq!(s.read_current().unwrap().title, "old title");
    assert!(restored.safety_backup.is_some());
    assert!(!f.root.join("manifest.json").exists());
}
#[test]
fn writer_does_not_reuse_existing_backup_directory() {
    let (f, s, _) = setup();
    let root = f.root.join("maintenance/backups/collision");
    let relative = s
        .current_file()
        .strip_prefix(&f.root)
        .unwrap()
        .to_path_buf();
    let dest = root.join(&relative);
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(&dest, "previous").unwrap();
    let mut writer = crate::maintenance::backup::BackupWriter::new(root, f.root.clone());
    assert!(writer.backup(&s.current_file()).is_err());
    assert_eq!(fs::read(dest).unwrap(), b"previous");
}
#[cfg(windows)]
#[test]
fn failed_atomic_restore_preserves_target_bytes() {
    let (f, s, _) = setup();
    let source = f.root.join("replacement.json");
    fs::write(&source, "replacement").unwrap();
    let before = fs::read(s.current_file()).unwrap();
    let lock = hold(&s.current_file());
    assert!(crate::maintenance::backup::copy_verified(&source, &s.current_file()).is_err());
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
    drop(lock);
}

#[tokio::test]
async fn unpublished_batch_is_hidden_and_cannot_restore_until_published() {
    let (f, s, svc) = setup();
    let root = f.root.join("maintenance/backups/unpublished");
    let before = fs::read(s.current_file()).unwrap();
    let mut writer = crate::maintenance::backup::BackupWriter::new(root.clone(), f.root.clone());
    writer.backup(&s.current_file()).unwrap();
    assert!(svc.restore("unpublished").await.is_err());
    assert!(!svc.backups().iter().any(|b| b.run_id == "unpublished"));
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
    writer.publish().unwrap();
    assert!(svc.backups().iter().any(|b| b.run_id == "unpublished"));
    assert!(svc.restore("unpublished").await.unwrap().errors.is_empty());
    for control in ["manifest.json", ".incomplete", ".avalon-backup-v1"] {
        assert!(!f.root.join(control).exists());
    }
    assert!(root.join("manifest.json").is_file());
}

#[test]
fn exclusive_directory_collision_retries_without_touching_prior_backup() {
    let (f, s, _) = setup();
    let root = f.root.join("maintenance/backups/preferred");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("prior"), "keep exact").unwrap();
    let mut writer = crate::maintenance::backup::BackupWriter::new(root.clone(), f.root.clone());
    writer.reserve_unique().unwrap();
    assert_ne!(writer.path(), root);
    assert!(writer.path().file_name().unwrap().to_string_lossy().len() < 64);
    assert_eq!(fs::read(root.join("prior")).unwrap(), b"keep exact");
    writer.backup(&s.current_file()).unwrap();
    writer.publish().unwrap();
    assert!(crate::maintenance::backup::validate(writer.path()).is_ok());
}

#[tokio::test]
async fn failed_partial_batch_never_publishes_or_deduplicates_intruder() {
    let (f, s, svc) = setup();
    let root = f.root.join("maintenance/backups/partial-batch");
    let other = f.root.join("memory/session/current/other.json");
    fs::write(&other, fs::read(s.current_file()).unwrap()).unwrap();
    let mut writer = crate::maintenance::backup::BackupWriter::new(root.clone(), f.root.clone());
    writer.backup(&s.current_file()).unwrap();
    let intruder = root.join(other.strip_prefix(&f.root).unwrap());
    fs::write(&intruder, "prior").unwrap();
    assert!(writer.backup(&other).is_err());
    assert_eq!(writer.files(), 1);
    assert_eq!(fs::read(&intruder).unwrap(), b"prior");
    assert!(writer.publish().is_err());
    assert!(svc.restore("partial-batch").await.is_err());
    assert!(!svc.backups().iter().any(|b| b.run_id == "partial-batch"));
}

#[test]
fn batch_publication_failure_precedes_all_business_writes() {
    let (_f, s, _) = setup();
    old(&s);
    let before = fs::read(s.current_file()).unwrap();
    let backed = std::cell::RefCell::new(Vec::new());
    let result = s.migrate_chunks(
        crate::session::store::ChunkMigrationMode::Backfill,
        None,
        &|_| {},
        &mut |path| {
            backed.borrow_mut().push(path.to_path_buf());
            Ok(())
        },
        &mut || {
            assert_eq!(backed.borrow().len(), 1);
            anyhow::bail!("injected publication failure")
        },
    );
    assert!(result.is_err());
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
}

#[tokio::test]
async fn real_manifest_publication_failure_keeps_all_target_bytes() {
    let (f, s, svc) = setup();
    old(&s);
    let before = fs::read(s.current_file()).unwrap();
    let root = f.root.clone();
    let report = svc
        .run(req(BACK), move |progress| {
            if matches!(
                progress.phase,
                crate::maintenance::types::ProgressPhase::Backup
            ) {
                fs::create_dir(
                    root.join("maintenance/backups")
                        .join(&progress.run_id)
                        .join("manifest.json"),
                )
                .unwrap();
            }
        })
        .await
        .unwrap();
    assert_eq!(report.status, RunStatus::Failed);
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
    assert!(report.backup_path.is_none());
    assert!(svc.backups().is_empty());
    let root = f.root.join("maintenance/backups").join(report.run_id);
    assert!(root.join(".incomplete").is_file());
    assert!(!fs::read_dir(root)
        .unwrap()
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp")));
}

#[tokio::test]
async fn missing_malformed_or_mismatched_manifest_never_falls_back_to_legacy() {
    for damage in ["missing", "malformed", "duplicate", "owner", "extra"] {
        let (f, s, svc) = setup();
        old(&s);
        let report = svc.run(req(BACK), |_| {}).await.unwrap();
        let root = Path::new(report.backup_path.as_ref().unwrap());
        let manifest = root.join("manifest.json");
        match damage {
            "missing" => fs::remove_file(&manifest).unwrap(),
            "malformed" => fs::write(&manifest, "{").unwrap(),
            "extra" => fs::write(root.join("unexpected.json"), "{}").unwrap(),
            _ => {
                let mut value: serde_json::Value =
                    serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
                if damage == "owner" {
                    value["run_id"] = json!("another-run");
                } else {
                    let item = value["files"][0].clone();
                    value["files"].as_array_mut().unwrap().push(item);
                }
                fs::write(&manifest, serde_json::to_vec(&value).unwrap()).unwrap();
            }
        }
        let before = fs::read(s.current_file()).unwrap();
        assert!(svc.restore(&report.run_id).await.is_err(), "{damage}");
        assert_eq!(fs::read(s.current_file()).unwrap(), before);
        assert!(!svc.backups().iter().any(|b| b.run_id == report.run_id));
        assert!(root.is_dir());
        assert!(!f.root.join("manifest.json").exists());
    }
}

#[tokio::test]
async fn legacy_batch_is_fully_preflighted_before_any_overwrite() {
    let (f, s, svc) = setup();
    let root = f.root.join("maintenance/backups/legacy-invalid");
    let relative = s
        .current_file()
        .strip_prefix(&f.root)
        .unwrap()
        .to_path_buf();
    let mut replacement = s.read_current().unwrap();
    replacement.title = "must not publish".into();
    write(&root.join(relative), json!(replacement));
    write(
        &root.join("memory/session/history/other/index.json"),
        json!({"id":"other"}),
    );
    let before = fs::read(s.current_file()).unwrap();
    assert!(svc.restore("legacy-invalid").await.is_err());
    assert_eq!(fs::read(s.current_file()).unwrap(), before);
    assert!(root.is_dir());
}

#[tokio::test]
async fn prune_keeps_legacy_unpublished_and_damaged_directories() {
    let (f, s, svc) = setup();
    old(&s);
    let report = svc.run(req(BACK), |_| {}).await.unwrap();
    let backup_root = f.root.join("maintenance/backups");
    let legacy = backup_root.join("000-legacy");
    write(
        &legacy.join(s.current_file().strip_prefix(&f.root).unwrap()),
        json!(s.read_current().unwrap()),
    );
    let unpublished = backup_root.join("001-unpublished");
    let mut writer =
        crate::maintenance::backup::BackupWriter::new(unpublished.clone(), f.root.clone());
    writer.backup(&s.current_file()).unwrap();
    let damaged = Path::new(report.backup_path.as_ref().unwrap());
    fs::write(
        damaged.join(s.current_file().strip_prefix(&f.root).unwrap()),
        "{",
    )
    .unwrap();
    let unknown = backup_root.join("002-unknown");
    fs::create_dir_all(&unknown).unwrap();
    fs::write(unknown.join("only-copy"), "keep").unwrap();
    let result = crate::maintenance::backup::prune(&backup_root, 1, 0, "none");
    assert_eq!(result.removed, 0);
    for path in [&legacy, &unpublished, damaged, &unknown] {
        assert!(path.is_dir());
    }
}

#[cfg(windows)]
#[tokio::test]
async fn restore_reports_each_failed_replacement_and_keeps_exact_safety_copies() {
    let (f, s, svc) = setup();
    let archived = archive(&s, "backup_partial", "original history");
    let history = s.history_dir().join(&archived.id).join("index.json");
    let root = f.root.join("maintenance/backups/partial-restore");
    let current_relative = s
        .current_file()
        .strip_prefix(&f.root)
        .unwrap()
        .to_path_buf();
    let history_relative = history.strip_prefix(&f.root).unwrap().to_path_buf();
    let mut replacement = s.read_current().unwrap();
    replacement.title = "replacement current".into();
    write(&root.join(&current_relative), json!(replacement));
    let mut replacement_history = archived;
    replacement_history.title = "replacement history".into();
    write(&root.join(&history_relative), json!(replacement_history));
    let current_before = fs::read(s.current_file()).unwrap();
    let history_before = fs::read(&history).unwrap();
    let lock = hold(&s.current_file());
    let report = svc.restore("partial-restore").await.unwrap();
    assert_eq!(report.files, 1);
    assert_eq!(report.errors.len(), 1);
    assert!(report.errors[0].contains("main.json"));
    assert_eq!(fs::read(s.current_file()).unwrap(), current_before);
    assert!(fs::read_to_string(&history)
        .unwrap()
        .contains("replacement history"));
    let safety = PathBuf::from(report.safety_backup.unwrap());
    assert_eq!(
        fs::read(safety.join(current_relative)).unwrap(),
        current_before
    );
    assert_eq!(
        fs::read(safety.join(history_relative)).unwrap(),
        history_before
    );
    assert_eq!(svc.history(1)[0].status, RunStatus::Partial);
    assert!(!fs::read_dir(s.current_file().parent().unwrap())
        .unwrap()
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp")));
    drop(lock);
}

#[cfg(windows)]
#[tokio::test]
async fn failed_second_safety_copy_aborts_before_any_restore() {
    use std::os::windows::fs::OpenOptionsExt;
    let (f, s, svc) = setup();
    let archived = archive(&s, "backup_safety", "original history");
    let history = s.history_dir().join(&archived.id).join("index.json");
    let root = f.root.join("maintenance/backups/safety-failure");
    let mut current = s.read_current().unwrap();
    current.title = "replacement current".into();
    write(
        &root.join(s.current_file().strip_prefix(&f.root).unwrap()),
        json!(current),
    );
    write(
        &root.join(history.strip_prefix(&f.root).unwrap()),
        json!(archived),
    );
    let current_before = fs::read(s.current_file()).unwrap();
    let history_before = fs::read(&history).unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&history)
        .unwrap();
    assert!(svc.restore("safety-failure").await.is_err());
    assert_eq!(fs::read(s.current_file()).unwrap(), current_before);
    drop(lock);
    assert_eq!(fs::read(&history).unwrap(), history_before);
    assert_eq!(svc.backups().len(), 1);
    // 解除占用后可正常重试，并使用另一个独占安全目录。
    assert!(svc
        .restore("safety-failure")
        .await
        .unwrap()
        .errors
        .is_empty());
}
