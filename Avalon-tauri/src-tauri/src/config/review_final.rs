//! 最后一轮配置保全与运行快照回归；只使用独占临时目录和子进程环境。
use super::*;
use std::{fs, path::PathBuf};

struct Fixture {
    root: PathBuf,
    cfg: AppConfig,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "avalon-final-config-{:032x}",
            rand::random::<u128>()
        ));
        fs::create_dir(&root).unwrap();
        let mut cfg = default_config();
        cfg.config_path = root.join("config.toml");
        cfg.paths.data_root = root.join("a");
        cfg.models[0].key = "disk-key-a".into();
        let mut b = cfg.models[0].clone();
        b.name = "b".into();
        b.key = "disk-key-b".into();
        cfg.models.push(b);
        loader::save(&cfg).unwrap();
        Self { root, cfg }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn final_config_unknown_temp_is_preserved() {
    let f = Fixture::new();
    let tmp = f.cfg.config_path.with_extension("toml.tmp");
    fs::write(&tmp, b"unowned-marker").unwrap();
    loader::save(&f.cfg).unwrap();
    assert_eq!(fs::read(tmp).unwrap_or_default(), b"unowned-marker");
}

#[test]
fn final_config_bad_original_and_external_edits_block_save() {
    let f = Fixture::new();
    let store = ConfigStore::from_config(f.cfg.clone());
    fs::write(&f.cfg.config_path, b"broken = [").unwrap();
    assert!(store.save(f.cfg.clone()).is_err());
    assert_eq!(fs::read(&f.cfg.config_path).unwrap(), b"broken = [");
}

#[test]
fn final_config_paths_remain_in_startup_root_until_restart() {
    let f = Fixture::new();
    let store = ConfigStore::from_config(f.cfg.clone());
    let mut next = f.cfg.clone();
    next.paths.data_root = f.root.join("b");
    store.save(next.clone()).unwrap();
    assert_eq!(store.get().data_root(), f.cfg.data_root());
    let reopened: AppConfig =
        toml::from_str(&fs::read_to_string(&f.cfg.config_path).unwrap()).unwrap();
    assert_eq!(reopened.paths.data_root, next.paths.data_root);
}

#[test]
fn final_config_rejects_unimplemented_backend_and_invalid_references() {
    let f = Fixture::new();
    let store = ConfigStore::from_config(f.cfg.clone());
    let mut next = f.cfg.clone();
    next.vector.backend = VectorBackend::Sqlite;
    assert!(store.save(next).is_err());
    let mut next = f.cfg.clone();
    next.active_model = "missing".into();
    assert!(store.save(next).is_err());
    let mut next = f.cfg.clone();
    next.models[1].name = next.models[0].name.clone();
    assert!(store.save(next).is_err());
}

#[test]
fn final_config_missing_active_model_never_falls_back_to_other_service() {
    let f = Fixture::new();
    let mut cfg = f.cfg.clone();
    cfg.active_model = "missing".into();
    assert!(cfg.active_model_config().is_none());
}

#[test]
fn final_config_legacy_owner_survives_unrelated_save_until_retired() {
    let f = Fixture::new();
    let mut old = f.cfg.clone();
    old.qq.owner_open_id = "legacy-owner".into();
    // 模拟确实存在旧字段的配置；普通序列化旧版本会跳过它。
    let mut text = toml::to_string_pretty(&old).unwrap();
    text = text.replace("[qq]\n", "[qq]\nowner_open_id = \"legacy-owner\"\n");
    fs::write(&old.config_path, &text).unwrap();
    let store = ConfigStore::load_at_for_test(&old.config_path).unwrap();
    let mut next = store.editable();
    next.llm.timeout_secs += 1;
    store.save(next).unwrap();
    let raw: AppConfig = toml::from_str(&fs::read_to_string(&old.config_path).unwrap()).unwrap();
    assert_eq!(raw.qq.owner_open_id, "legacy-owner");
    assert!(store.editable().qq.owner_open_id.is_empty());
    store.retire_legacy_owner("qq");
    store.save(store.editable()).unwrap();
    assert!(!fs::read_to_string(&old.config_path)
        .unwrap()
        .contains("legacy-owner"));
}

#[test]
fn final_config_unknown_fields_and_write_lock_are_preserved() {
    let f = Fixture::new();
    let mut text = fs::read_to_string(&f.cfg.config_path).unwrap();
    text.push_str("\n[extension_future]\nkeep = 'unknown-marker'\n");
    fs::write(&f.cfg.config_path, text).unwrap();
    let store = ConfigStore::load_at_for_test(&f.cfg.config_path).unwrap();
    let lock = f.cfg.config_path.with_extension("toml.lock");
    fs::write(&lock, b"unowned-lock").unwrap();
    assert!(store.save(store.editable()).is_err());
    assert_eq!(fs::read(&lock).unwrap(), b"unowned-lock");
    fs::remove_file(&lock).unwrap(); // 仅本测试建立的占位。
    store.save(store.editable()).unwrap();
    assert!(fs::read_to_string(&f.cfg.config_path)
        .unwrap()
        .contains("unknown-marker"));
}

#[test]
fn final_config_recovery_requires_explicit_reload_and_restart() {
    let f = Fixture::new();
    let store = ConfigStore::build_for_test_recovery(f.cfg.clone());
    assert!(store.ensure_ready().is_err());
    assert!(store.save(store.editable()).is_err());
    assert!(store.set_active_model("b").is_err());
    assert_ne!(store.get().data_root(), f.cfg.data_root());
    store.reload().unwrap();
    assert!(store.ensure_ready().is_err());
    assert!(store.editable().runtime_status.unwrap().restart_required);
}

#[test]
fn final_config_relative_paths_use_config_directory_and_pending_root_survives_switch() {
    let f = Fixture::new();
    let mut cfg = f.cfg.clone();
    cfg.paths.data_root = "relative-a".into();
    loader::save(&cfg).unwrap();
    let store = ConfigStore::load_at_for_test(&cfg.config_path).unwrap();
    assert_eq!(store.get().data_root(), f.root.join("relative-a"));
    let mut next = store.editable();
    next.paths.data_root = "relative-b".into();
    store.save(next).unwrap();
    store.set_active_model("b").unwrap();
    assert_eq!(store.get().data_root(), f.root.join("relative-a"));
    assert_eq!(
        store.editable().paths.data_root,
        PathBuf::from("relative-b")
    );
}

#[test]
#[cfg(windows)]
fn final_config_locked_original_load_never_authorizes_default_save() {
    use std::os::windows::fs::OpenOptionsExt;
    let f = Fixture::new();
    let original = fs::read(&f.cfg.config_path).unwrap();
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&f.cfg.config_path)
        .unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "config::review_final::final_config_locked_child",
            "--nocapture",
        ])
        .env("AVALON_FINAL_LOCKED_CHILD", "1")
        .env("AVALON_CONFIG_PATH", &f.cfg.config_path)
        .env_remove("AVALON_LOCAL_TESTS")
        .env_remove("AVALON_SESSION_SAMPLE")
        .env_remove("AVALON_LLM_API_KEY")
        .env_remove("AVALON_FEISHU_APP_SECRET")
        .env_remove("AVALON_QQ_APP_SECRET")
        .env_remove("AVALON_QQ_ONEBOT_TOKEN")
        .env_remove("ANYSEARCH_API_KEY")
        .output()
        .unwrap();
    drop(held);
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(&f.cfg.config_path).unwrap(), original);
    assert!(!f.cfg.data_root().exists());
}

#[test]
#[cfg(windows)]
fn final_config_locked_child() {
    if std::env::var_os("AVALON_FINAL_LOCKED_CHILD").is_none() {
        return;
    }
    let error = match ConfigStore::load() {
        Err(e) => e,
        Ok(_) => panic!("独占配置不得作为已加载配置使用"),
    };
    let store = ConfigStore::recovery(error.to_string());
    let mut next = store.editable();
    next.llm.timeout_secs += 1;
    assert!(store.save(next).is_err());
    assert!(store
        .set_active_model(&store.editable().active_model)
        .is_err());
    assert!(store.ensure_ready().is_err());
}

#[test]
fn wecom_old_config_is_disabled_and_validation_checks_only_enabled_credentials() {
    let mut old: toml::Value = toml::from_str(loader::DEFAULT_TEMPLATE).unwrap();
    old.as_table_mut().unwrap().remove("wecom");
    let mut cfg: AppConfig = old.try_into().unwrap();
    assert_eq!(cfg.wecom, WecomConfig::default());
    assert!(!cfg.wecom.is_ready());
    assert!(!loader::validate(&cfg)
        .iter()
        .any(|warning| warning.contains("企业微信")));
    cfg.wecom.enabled = true;
    assert_eq!(
        loader::validate(&cfg)
            .iter()
            .filter(|warning| warning.contains("企业微信"))
            .count(),
        2
    );
    cfg.wecom.bot_id = "bot".into();
    cfg.wecom.secret = " ".into();
    assert!(!cfg.wecom.is_ready());
    cfg.wecom.secret = "synthetic-secret".into();
    assert!(cfg.wecom.is_ready());
    assert!(!loader::validate(&cfg)
        .iter()
        .any(|warning| warning.contains("企业微信")));
}

#[test]
fn wecom_display_setting_defaults_off_round_trips_and_legacy_scope_fields_are_ignored() {
    let old: WecomConfig = serde_json::from_value(serde_json::json!({
        "enabled": true, "bot_id": "synthetic_bot", "secret": "synthetic_secret"
    }))
    .unwrap();
    assert!(!old.show_thinking);
    let legacy: WecomConfig = toml::from_str(
        r#"
enabled = true
bot_id = "synthetic_bot"
secret = "synthetic_secret"
access_bot_id = "synthetic_bot"
allowed_users = ["member"]
allowed_groups = ["room"]
"#,
    )
    .unwrap();
    assert_eq!(legacy, old);
    let serialized = toml::to_string(&legacy).unwrap();
    assert!(!serialized.contains("access_bot_id"));
    assert!(!serialized.contains("allowed_users"));
    assert!(!serialized.contains("allowed_groups"));
    let mut next = old.clone();
    next.show_thinking = true;
    assert!(!old.reply_attachments);
    next.reply_attachments = true;
    assert!(old.same_connection(&next));
    let restored: WecomConfig = toml::from_str(&toml::to_string(&next).unwrap()).unwrap();
    assert!(restored.show_thinking && restored.reply_attachments);
    next.bot_id.push_str("_other");
    assert!(!old.same_connection(&next));
    next = old.clone();
    next.secret.push_str("_other");
    assert!(!old.same_connection(&next));
    next = old.clone();
    next.enabled = false;
    assert!(!old.same_connection(&next));
}

#[test]
fn feishu_display_setting_defaults_off_and_round_trips() {
    let old: FeishuConfig =
        serde_json::from_value(serde_json::json!({"enabled": true, "app_id": "cli_fixture"}))
            .unwrap();
    assert!(!old.show_thinking);
    let mut next = old.clone();
    next.show_thinking = true;
    let restored: FeishuConfig =
        serde_json::from_str(&serde_json::to_string(&next).unwrap()).unwrap();
    assert!(restored.show_thinking);
    let serialized = toml::to_string(&restored).unwrap();
    assert!(serialized.contains("show_thinking = true"));
}

#[test]
fn final_config_environment_child() {
    if std::env::var_os("AVALON_FINAL_CONFIG_CHILD").is_none() {
        return;
    }
    let store = ConfigStore::load().unwrap();
    assert_eq!(
        store.get().active_model_config().unwrap().key,
        "ENV_LLM_MARKER"
    );
    assert_eq!(store.get().feishu.app_secret, "ENV_FEISHU_MARKER");
    assert_eq!(store.get().qq.official.app_secret, "ENV_QQ_MARKER");
    assert_eq!(store.get().qq.onebot.access_token, "ENV_ONEBOT_MARKER");
    assert_eq!(store.get().wecom.secret, "ENV_WECOM_MARKER");
    assert_ne!(store.editable().wecom.secret, "ENV_WECOM_MARKER");
    assert_eq!(store.get().search.api_key, "ENV_SEARCH_MARKER");
    let edit = store.editable();
    assert!(!serde_json::to_string(&edit)
        .unwrap()
        .contains("ENV_LLM_MARKER"));
    let mut edit = edit;
    edit.llm.timeout_secs += 1;
    store.save(edit).unwrap();
    store.set_active_model("b").unwrap();
    assert_eq!(
        store.get().active_model_config().unwrap().key,
        "ENV_LLM_MARKER"
    );
    let text = fs::read_to_string(store.get().config_path).unwrap();
    for marker in [
        "ENV_LLM_MARKER",
        "ENV_FEISHU_MARKER",
        "ENV_QQ_MARKER",
        "ENV_ONEBOT_MARKER",
        "ENV_WECOM_MARKER",
        "ENV_SEARCH_MARKER",
    ] {
        assert!(!text.contains(marker), "环境凭据不得落盘");
    }
    let raw: AppConfig = toml::from_str(&text).unwrap();
    assert_eq!(raw.models[0].key, "disk-key-a");
    assert_eq!(raw.models[1].key, "disk-key-b");
}

#[test]
fn final_config_environment_never_persists_and_switch_recomputes() {
    let f = Fixture::new();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "config::review_final::final_config_environment_child",
            "--nocapture",
        ])
        .env("AVALON_FINAL_CONFIG_CHILD", "1")
        .env("AVALON_CONFIG_PATH", &f.cfg.config_path)
        .env("AVALON_LLM_API_KEY", "ENV_LLM_MARKER")
        .env("AVALON_FEISHU_APP_SECRET", "ENV_FEISHU_MARKER")
        .env("AVALON_QQ_APP_SECRET", "ENV_QQ_MARKER")
        .env("AVALON_QQ_ONEBOT_TOKEN", "ENV_ONEBOT_MARKER")
        .env("AVALON_WECOM_SECRET", "ENV_WECOM_MARKER")
        .env("ANYSEARCH_API_KEY", "ENV_SEARCH_MARKER")
        .env_remove("AVALON_LOCAL_TESTS")
        .env_remove("AVALON_SESSION_SAMPLE")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn review_console_reload_unchanged_should_remain_ready() {
    let f = Fixture::new();
    let mut cfg = f.cfg.clone();
    cfg.paths.data_root = "relative-data".into();
    loader::save(&cfg).unwrap();
    let store = ConfigStore::load_at_for_test(&cfg.config_path).unwrap();
    let status = store.editable().runtime_status.unwrap();
    assert!(status.inbound_storage_error.is_none() && status.message.is_empty());
    assert!(!status.recovery_required && !status.restart_required);
    store.ensure_ready().unwrap();
    let original = fs::read(&cfg.config_path).unwrap();
    store.reload().unwrap();
    assert_eq!(original, fs::read(&cfg.config_path).unwrap());
    let status = store.editable().runtime_status.unwrap();
    store.ensure_ready().unwrap();
    assert!(!status.restart_required && status.inbound_storage_error.is_none());
    assert!(!status.isolated_boot);
}

#[test]
fn auto_inbound_config_directory_is_discovered_without_settings_writes() {
    let f = Fixture::new();
    let legacy = crate::channel::common::inbound::InboundStore::new(&f.root);
    assert!(legacy
        .claim("qq", "test-app", "private", "chat", "old")
        .unwrap());
    let mut cfg = f.cfg.clone();
    cfg.qq.enabled = true;
    let store = ConfigStore::from_config(cfg);
    let data = store.get().data_root();
    assert!(store
        .editable()
        .runtime_status
        .unwrap()
        .inbound_storage_error
        .is_none());
    assert!(!data.join("channels").exists());
    assert!(!store
        .inbound_store()
        .claim("qq", "test-app", "private", "chat", "old")
        .unwrap());
    assert!(data.join("channels/inbound-layout-v2.json").is_file());
    assert!(store
        .inbound_store()
        .claim("qq", "test-app", "private", "chat", "new")
        .unwrap());
    store.ensure_ready().unwrap();
}

#[test]
fn auto_inbound_storage_problem_stays_in_channel_status() {
    let f = Fixture::new();
    let data = f.cfg.data_root();
    fs::create_dir_all(data.join("channels")).unwrap();
    let path = data.join("channels/inbound-layout-v2.json");
    fs::write(&path, b"damaged").unwrap();
    let mut cfg = f.cfg.clone();
    cfg.qq.enabled = true;
    let status = ConfigStore::from_config(cfg.clone())
        .editable()
        .runtime_status
        .unwrap();
    assert!(status.inbound_storage_error.unwrap().contains("损坏"));
    assert!(!status.recovery_required && status.message.is_empty());
    cfg.qq.enabled = false;
    cfg.feishu.enabled = false;
    let store = ConfigStore::from_config(cfg);
    assert!(store
        .editable()
        .runtime_status
        .unwrap()
        .inbound_storage_error
        .is_none());
    store.ensure_ready().unwrap();
    assert_eq!(fs::read(path).unwrap(), b"damaged");
}
