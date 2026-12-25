//! 持久配置、有效配置与本次启动路径分别保存。失败不得发布候选或覆盖未知原件。
use super::{loader, types::*};
use anyhow::{bail, Context, Result};
use std::{
    collections::HashSet,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
};

#[derive(Clone)]
pub struct ConfigStore {
    inner: Arc<Mutex<ConfigState>>,
}
struct ConfigState {
    persisted: AppConfig,
    original: Option<Vec<u8>>,
    runtime: AppConfig,
    recovery: Option<String>,
    isolated_boot: bool,
    default_inbound_layout: bool,
}

impl ConfigStore {
    #[cfg(test)]
    pub(super) fn load_at_for_test(path: &std::path::Path) -> Result<Self> {
        let bytes = fs::read(path)?;
        let cfg = parse(&bytes, path.to_owned())?;
        Ok(Self::build(cfg, Some(bytes), None))
    }

    #[cfg(test)]
    pub(super) fn build_for_test_recovery(cfg: AppConfig) -> Self {
        Self::build(cfg, None, Some("测试读取失败".into()))
    }

    pub fn load() -> Result<Self> {
        let path = super::paths::locate_config()?;
        let first =
            matches!(fs::metadata(&path), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
        // loader 只负责首次独占创建和格式兼容，不把环境值混进持久快照。
        let _ = loader::load()?;
        let original = fs::read(&path).context("读取配置原件失败")?;
        let mut cfg = parse(&original, absolute(&path, &std::env::current_dir()?))?;
        cfg.runtime_status = None;
        let store = Self::build(cfg, Some(original), None);
        if first && store.inner.lock().unwrap().default_inbound_layout {
            let cfg = store.get();
            if matches!(fs::metadata(cfg.data_root()), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            {
                crate::channel::common::inbound::confirm_layout(&cfg.data_root(), &[])?;
            }
        }
        Ok(store)
    }

    /// 注入可信内存配置；不读取可能指向正式配置的内容。
    pub fn from_config(config: AppConfig) -> Self {
        let original = if config.config_path.exists() {
            toml::to_string_pretty(&config).ok().map(String::into_bytes)
        } else {
            None
        };
        Self::build(config, original, None)
    }

    /// 读取失败后仅在独立临时根提供设置入口，不接管正式资料。
    pub fn recovery(message: String) -> Self {
        Self::build(super::default_config(), None, Some(message))
    }

    fn build(mut config: AppConfig, original: Option<Vec<u8>>, recovery: Option<String>) -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        config.config_path = absolute(&config.config_path, &cwd);
        let default_inbound_layout =
            config.paths.data_root.as_os_str().is_empty() || config.paths.data_root.is_relative();
        let unsupported = config.vector.backend != VectorBackend::Memory;
        let isolated_boot = recovery.is_some() || unsupported;
        let mut runtime = config.clone();
        freeze_paths(&mut runtime);
        if isolated_boot {
            // 根以独占随机名字创建；不删除它，保留本次恢复诊断。
            let isolated = std::env::temp_dir().join(format!(
                "avalon-config-recovery-{:032x}",
                rand::random::<u128>()
            ));
            runtime.paths.data_root = isolated.clone();
            runtime.paths.file_root = isolated.join("file");
            runtime.tools.workspace_roots = Some(Vec::new());
            runtime.vector.backend = VectorBackend::Memory;
            runtime.feishu.enabled = false;
            runtime.qq.enabled = false;
            runtime.search.enabled = false;
            runtime.heart.telemetry_enabled = false;
        }
        Self {
            inner: Arc::new(Mutex::new(ConfigState {
                persisted: config,
                original,
                runtime,
                recovery,
                isolated_boot,
                default_inbound_layout,
            })),
        }
    }

    /// 运行快照的路径固定；凭据只在这份临时副本叠加环境值。
    pub fn get(&self) -> AppConfig {
        let state = self.inner.lock().unwrap();
        let mut cfg = effective(&state);
        loader::apply_env_overrides(&mut cfg);
        cfg
    }

    /// 设置读取的是持久值，环境明文从不返回客户端或进入可保存对象。
    pub fn editable(&self) -> AppConfig {
        let state = self.inner.lock().unwrap();
        let mut cfg = state.persisted.clone();
        // 旧主人仅为内部迁移输入，不能从客户端回写或暴露。
        cfg.feishu.owner_open_id.clear();
        cfg.qq.owner_open_id.clear();
        cfg.runtime_status = Some(status(&state));
        cfg
    }

    pub fn ensure_ready(&self) -> Result<()> {
        let state = self.inner.lock().unwrap();
        if state.recovery.is_some() {
            bail!("配置待恢复，请保全原件，修复后在设置中重新读取");
        }
        if state.isolated_boot {
            bail!("当前处于配置恢复模式，请保存有效配置并重启应用");
        }
        Ok(())
    }

    pub fn save(&self, next: AppConfig) -> Result<Vec<String>> {
        let mut state = self.inner.lock().unwrap();
        Self::save_locked(&mut state, next)
    }

    fn save_locked(state: &mut ConfigState, mut next: AppConfig) -> Result<Vec<String>> {
        if state.recovery.is_some() {
            bail!("配置待恢复，已阻止覆盖原件；请先修复并重新读取");
        }
        next.config_path = state.persisted.config_path.clone();
        next.runtime_status = None;
        // 客户端无权增删待迁移身份；只允许内部成功迁移后退役。
        next.feishu.owner_open_id = state.persisted.feishu.owner_open_id.clone();
        next.qq.owner_open_id = state.persisted.qq.owner_open_id.clone();
        validate_for_save(&next)?;
        let content = serialize_preserving(&next, state.original.as_deref())?;
        let current = match fs::read(&next.config_path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                state.recovery = Some("配置原件无法读取".into());
                return Err(e).context("无法核对配置原件，已暂停保存");
            }
        };
        if current != state.original {
            state.recovery = Some("配置已被其他进程修改".into());
            bail!("配置原件发生变化，已保全并暂停保存，请重新读取后核对");
        }
        if let Some(parent) = next.config_path.parent() {
            fs::create_dir_all(parent)?;
        }
        loader::write_checked(&next.config_path, &content, state.original.as_deref())?;
        match fs::read(&next.config_path) {
            Ok(bytes) if bytes == content => {}
            _ => {
                state.recovery = Some("配置替换后未能确认完整性".into());
                bail!("配置可能已经写入，但完整性未确认，请重新读取后核对；不要重复提交");
            }
        }
        state.original = Some(content);
        state.persisted = next;
        let mut effective = effective(state);
        loader::apply_env_overrides(&mut effective);
        // 路径和渠道状态由设置中的对应区域单独展示。
        Ok(loader::validate(&effective))
    }

    pub fn set_active_model(&self, name: &str) -> Result<Vec<String>> {
        let mut state = self.inner.lock().unwrap();
        let mut next = state.persisted.clone();
        if !next.models.iter().any(|m| m.name == name) {
            bail!("模型 '{name}' 不存在");
        }
        next.active_model = name.into();
        Self::save_locked(&mut state, next)
    }

    /// 显式读回修复后的原件；本次恢复启动仍需重启以统一依赖路径。
    pub fn reload(&self) -> Result<()> {
        let mut state = self.inner.lock().unwrap();
        // 仅恢复已被保护的主配置。旧客户端的普通重读不能隔离正在使用的运行实例。
        if state.recovery.is_none() {
            return Ok(());
        }
        let loaded = (|| -> Result<_> {
            let bytes =
                fs::read(&state.persisted.config_path).context("重新读取配置失败，原件未改动")?;
            let cfg = parse(&bytes, state.persisted.config_path.clone())?;
            Ok((bytes, cfg))
        })();
        let (bytes, cfg) = match loaded {
            Ok(value) => value,
            Err(e) => {
                state.recovery = Some("重新读取配置失败".into());
                return Err(e);
            }
        };
        state.persisted = cfg;
        state.original = Some(bytes);
        state.recovery = None;
        state.isolated_boot = true;
        Ok(())
    }

    pub fn retire_legacy_owner(&self, channel: &str) {
        let mut state = self.inner.lock().unwrap();
        match channel {
            "feishu" => state.persisted.feishu.owner_open_id.clear(),
            "qq" => state.persisted.qq.owner_open_id.clear(),
            _ => {}
        }
    }

    pub fn inbound_store(&self) -> crate::channel::common::inbound::InboundStore {
        let state = self.inner.lock().unwrap();
        crate::channel::common::inbound::InboundStore::with_continuity(
            &state.runtime.data_root(),
            state.default_inbound_layout,
        )
    }

    pub fn confirm_inbound_layout(&self, roots: &[PathBuf]) -> Result<()> {
        self.ensure_ready()?;
        let state = self.inner.lock().unwrap();
        crate::channel::common::inbound::confirm_layout(&state.runtime.data_root(), roots)
    }

    pub fn validate(&self) -> Vec<String> {
        let mut warnings = loader::validate(&self.get());
        let state = self.inner.lock().unwrap();
        let status = status(&state);
        if !status.message.is_empty() {
            warnings.push(status.message);
        }
        warnings
    }
}

fn parse(bytes: &[u8], path: PathBuf) -> Result<AppConfig> {
    let text = std::str::from_utf8(bytes).context("配置不是有效 UTF-8")?;
    let mut cfg: AppConfig = toml::from_str(text).context("配置格式无效，原件未改动")?;
    cfg.config_path = path;
    loader::migrate_legacy_llm(text, &mut cfg)?;
    Ok(cfg)
}
fn absolute(path: &std::path::Path, base: &std::path::Path) -> PathBuf {
    if path.is_absolute() {
        path.to_owned()
    } else {
        base.join(path)
    }
}
fn freeze_paths(cfg: &mut AppConfig) {
    let base = cfg
        .config_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    cfg.paths.data_root = absolute(&cfg.data_root(), base);
    cfg.paths.file_root = absolute(&cfg.file_root(), base);
    if let Some(roots) = &mut cfg.tools.workspace_roots {
        for root in roots {
            *root = absolute(std::path::Path::new(root), base)
                .to_string_lossy()
                .into_owned();
        }
    }
    if !cfg.vision.ocr.model_dir.trim().is_empty() {
        cfg.vision.ocr.model_dir = absolute(std::path::Path::new(&cfg.vision.ocr.model_dir), base)
            .to_string_lossy()
            .into_owned();
    }
}
fn effective(state: &ConfigState) -> AppConfig {
    let mut cfg = state.persisted.clone();
    cfg.paths = state.runtime.paths.clone();
    cfg.tools.workspace_roots = state.runtime.tools.workspace_roots.clone();
    cfg.vision.ocr.model_dir = state.runtime.vision.ocr.model_dir.clone();
    if state.isolated_boot {
        cfg.vector.backend = VectorBackend::Memory;
        cfg.feishu.enabled = false;
        cfg.qq.enabled = false;
        cfg.search.enabled = false;
        cfg.heart.telemetry_enabled = false;
    }
    cfg.runtime_status = None;
    cfg
}
fn status(state: &ConfigState) -> ConfigRuntimeStatus {
    let mut pending = state.persisted.clone();
    freeze_paths(&mut pending);
    let restart_required = state.isolated_boot
        || pending.paths.data_root != state.runtime.paths.data_root
        || pending.paths.file_root != state.runtime.paths.file_root
        || pending.tools.workspace_roots != state.runtime.tools.workspace_roots
        || pending.vision.ocr.model_dir != state.runtime.vision.ocr.model_dir;
    let inbound_confirmation_required = state.default_inbound_layout
        && !state.isolated_boot
        && crate::channel::common::inbound::layout_needs_confirmation(&state.runtime.data_root());
    let mut messages = Vec::new();
    if state.recovery.is_some() {
        messages.push("配置读取或完整性核对失败，已保全原件并暂停保存；请修复后重新读取");
    }
    if state.persisted.vector.backend != VectorBackend::Memory {
        messages.push("SQLite 后端尚未实现，请将后端改为 memory，保存后重启；原配置已保留");
    }
    if restart_required {
        messages.push("配置路径或启动依赖待重启生效，当前不会自动搬移资料");
    }
    if inbound_confirmation_required {
        messages.push("旧版入站领取位置待核对，渠道消息处理已暂停；请在设置确认所有旧启动目录");
    }
    let environment_credentials = [
        "AVALON_LLM_API_KEY",
        "AVALON_FEISHU_APP_SECRET",
        "AVALON_QQ_APP_SECRET",
        "AVALON_QQ_ONEBOT_TOKEN",
        "ANYSEARCH_API_KEY",
    ]
    .into_iter()
    .filter(|key| std::env::var(key).is_ok_and(|v| !v.is_empty()))
    .map(str::to_owned)
    .collect();
    ConfigRuntimeStatus {
        config_path: state.persisted.config_path.to_string_lossy().into_owned(),
        recovery_required: state.recovery.is_some(),
        isolated_boot: state.isolated_boot,
        restart_required,
        message: messages.join("；"),
        inbound_confirmation_required,
        environment_credentials,
    }
}
fn validate_for_save(cfg: &AppConfig) -> Result<()> {
    if cfg.vector.backend != VectorBackend::Memory {
        bail!("SQLite 后端尚未实现，请选择 memory 后保存");
    }
    let mut names = HashSet::new();
    for m in &cfg.models {
        if m.name.trim().is_empty() || !names.insert(&m.name) {
            bail!("模型名称不能为空或重复");
        }
    }
    if !cfg.models.is_empty() && !names.contains(&cfg.active_model) {
        bail!("活跃模型引用无效，请明确选择接收服务");
    }
    if !cfg.vision.model.trim().is_empty() && !names.contains(&cfg.vision.model) {
        bail!("视觉模型引用无效，请核对改名或删除的模型");
    }
    Ok(())
}
fn serialize_preserving(cfg: &AppConfig, original: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut base = match original {
        Some(bytes) => toml::from_str::<toml::Value>(std::str::from_utf8(bytes)?)?,
        None => toml::Value::Table(Default::default()),
    };
    let next = toml::Value::try_from(cfg)?;
    merge(&mut base, next);
    // 这些已知旧字段只由迁移输入决定，不能作为未知字段重新出现。
    for (channel, id) in [
        ("feishu", &cfg.feishu.owner_open_id),
        ("qq", &cfg.qq.owner_open_id),
    ] {
        if let Some(table) = base.get_mut(channel).and_then(toml::Value::as_table_mut) {
            if id.is_empty() {
                table.remove("owner_open_id");
            } else {
                table.insert("owner_open_id".into(), toml::Value::String(id.clone()));
            }
        }
    }
    if let Some(llm) = base.get_mut("llm").and_then(toml::Value::as_table_mut) {
        for key in ["api_key", "model", "base_url"] {
            llm.remove(key);
        }
    }
    Ok(toml::to_string_pretty(&base)?.into_bytes())
}
fn merge(base: &mut toml::Value, next: toml::Value) {
    match (base, next) {
        (toml::Value::Table(old), toml::Value::Table(new)) => {
            for (key, value) in new {
                if let Some(existing) = old.get_mut(&key) {
                    merge(existing, value);
                } else {
                    old.insert(key, value);
                }
            }
        }
        (toml::Value::Array(old), toml::Value::Array(mut new)) => {
            // 同名模型保留未知扩展字段；改名只在同位置、长度相等时保留。
            if new.iter().all(|v| v.get("name").is_some()) {
                let same_length = old.len() == new.len();
                for (i, item) in new.iter_mut().enumerate() {
                    let previous = old
                        .iter()
                        .find(|v| v.get("name") == item.get("name"))
                        .or_else(|| if same_length { old.get(i) } else { None });
                    if let Some(previous) = previous {
                        let mut preserved = previous.clone();
                        merge(&mut preserved, item.clone());
                        *item = preserved;
                    }
                }
            }
            *old = new;
        }
        (old, new) => *old = new,
    }
}
