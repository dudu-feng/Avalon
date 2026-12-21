// 灵魂注册表模块
//
// 统一管理智能体的「灵魂」（自我设定）与「用户画像」（关于主人的长期记忆），
// 二者作为条目（entry）管理，是 system prompt 的持久化来源。
//
// 存储解耦（索引 / 正文分离）：
//   - memory/prompt/registry.json 只存条目索引（id / kind / category / title / order / enabled
//     + content_file），不含正文 —— 保持轻量、可读，直接支撑前端一级列表渲染。
//   - 每条目正文存独立 md：memory/prompt/entries/{id}.md，由 content_file 字段指向。
//     改正文只动 md 文件、不碰索引；一级列表（元数据）与二级详情（正文）按需读取。
//
// 设计要点（条目化取代分节 markdown）：
//   - kind 分层：system 系统注入（完全只读，且不在前后端展示，仅作默认注入）、
//     seed 初始化推荐（可编辑不可删）、user 用户或 agent 新增（可增删改）。
//   - enabled 控制是否注入，agent_editable 控制模型能否修改；用户不受模型编辑权限限制。
//   - 模型仅使用局部替换/追加维护已有核心，经历记录到独立日记；结构管理仅对桌面用户开放。
//   - PromptAssembler 读本注册表拼 system prompt（含 system 基本设定），不扫目录 .md、不硬编码。
//   - 首次启动从旧分节 .md（soul.md / user_profile.md）迁移 seed 条目并删除旧文件；
//     旧版 registry.json（内嵌 content）也会自动迁移为「索引 + 独立 md」。

use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::{anyhow, Context, Result};
use chrono::Local;
use serde::{Deserialize, Serialize};

/// 系统注入条目（基本设定）的标题
pub const SYSTEM_BASIC_TITLE: &str = "基本设定";
/// 系统注入条目（基本设定）的内容（原 templates.rs BASIC_SETTING 去掉首行标题）
pub const SYSTEM_BASIC_CONTENT: &str = "你是智能体Avalon，是由 dudu-feng 开发的一款智能体，开发者对 Avalon 有以下期望：\n- 为什么取 Avalon 这个名字：Avalon 是传说中遗世独立的理想乡，意在用户能在使用 Avalon 的过程中创造属于自己的智能体理想乡。\n- \"make your own Avalon\"——\"创造属于你自己的 Avalon\"";

/// 灵魂默认节（旧 soul.md 迁移种子，文件缺失/为空时兜底）
const SOUL_SEED: &[(&str, &str)] = &[
    ("身份", "<!-- 你是谁：名字、角色、定位 -->"),
    ("设定", "<!-- 性格、语气、价值观、行事原则、能力边界 -->"),
    ("约束", "<!-- 硬性约束、红线，不可违背 -->"),
];

/// 画像默认节（旧 user_profile.md 迁移种子）
const PROFILE_SEED: &[(&str, &str)] = &[
    ("基本信息", "<!-- 称呼、身份、职业、所在地等 -->"),
    ("偏好与习惯", "<!-- 喜好、沟通偏好、作息等 -->"),
    ("目标与关注", "<!-- 当前在做什么、关注什么、短期目标 -->"),
    ("关系与协作", "<!-- 与智能体的协作方式、期望 -->"),
    ("重要背景", "<!-- 过往重要事件、上下文 -->"),
];

/// 旧分节文件（迁移源，迁移后删除）
const LEGACY_SOUL_FILE: &str = "soul.md";
const LEGACY_PROFILE_FILE: &str = "user_profile.md";

/// 正文文件存放子目录（相对 prompt_dir）
const ENTRIES_DIR: &str = "entries";

/// 条目保护级别
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    /// 系统注入，完全只读（agent 工具与前端都不可改、不展示）
    System,
    /// 初始化推荐条目，可编辑不可删除（保留骨架）
    Seed,
    /// 用户 / agent 新增，可增删改
    User,
}

/// 条目类别
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryCategory {
    /// 灵魂（智能体的自我）
    Soul,
    /// 用户画像（关于主人的长期记忆）
    Profile,
}

impl EntryCategory {
    /// 工具/命令参数 category → 类别（仅接受 soul / profile，非法返回 None）
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "soul" => Some(Self::Soul),
            "profile" => Some(Self::Profile),
            _ => None,
        }
    }
}

/// 一条灵魂/画像条目（索引，不含正文）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredSoulEntry")]
pub struct SoulEntry {
    pub id: String,
    pub kind: EntryKind,
    pub category: EntryCategory,
    pub title: String,
    /// 正文文件路径（相对 prompt_dir），正文不再内嵌在 registry.json
    pub content_file: String,
    pub order: u32,
    pub enabled: bool,
    pub agent_editable: bool,
}

/// 兼容旧索引：没有权限字段时，种子可编辑，自定义条目默认锁定。
#[derive(Deserialize)]
struct StoredSoulEntry {
    id: String,
    kind: EntryKind,
    category: EntryCategory,
    title: String,
    content_file: String,
    order: u32,
    enabled: bool,
    agent_editable: Option<bool>,
}

impl From<StoredSoulEntry> for SoulEntry {
    fn from(e: StoredSoulEntry) -> Self {
        Self {
            agent_editable: e.kind != EntryKind::System
                && e.agent_editable.unwrap_or(e.kind == EntryKind::Seed),
            id: e.id,
            kind: e.kind,
            category: e.category,
            title: e.title,
            content_file: e.content_file,
            order: e.order,
            enabled: e.enabled,
        }
    }
}

/// 写入结果独立于工具文案，桌面和模型共用缓存失效判断。
#[derive(Debug)]
pub struct SoulMutation<T> {
    pub value: T,
    pub changed: bool,
    pub affects_prompt: bool,
}

impl<T> SoulMutation<T> {
    fn new(value: T, changed: bool, visible: bool) -> Self {
        Self {
            value,
            changed,
            affects_prompt: changed && visible,
        }
    }

    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> SoulMutation<U> {
        SoulMutation {
            value: f(self.value),
            changed: self.changed,
            affects_prompt: self.affects_prompt,
        }
    }
}

/// 桌面列表只返回长度，不传正文；缺失正文时长度为 None。
#[derive(Debug, Serialize)]
pub struct SoulEntrySummary {
    #[serde(flatten)]
    pub entry: SoulEntry,
    pub char_count: Option<usize>,
}

impl EntryCategory {
    pub fn soft_char_budget(self) -> usize {
        match self {
            Self::Soul => 4_000,
            Self::Profile => 3_000,
        }
    }
}

/// 单条条目 + 正文（get 接口返回，供前端模态框 / agent 查看内容）
#[derive(Debug, Clone, Serialize)]
pub struct SoulEntryDetail {
    #[serde(flatten)]
    pub entry: SoulEntry,
    pub content: String,
}

/// 灵魂注册表：registry.json 索引 + entries/*.md 正文的读写、条目增删改查、组装注入片段。
/// 索引文件小，不缓存；写操作串行化（Mutex），读不锁（原子 rename 保证读到完整版本）。
pub struct SoulRegistry {
    prompt_dir: PathBuf,
    path: PathBuf,
    /// 变更历史文件（None = 不记录，测试与轻量场景用）
    history_path: Option<PathBuf>,
    write_lock: Mutex<()>,
}

impl SoulRegistry {
    /// 从 prompt 目录构造（registry.json 与旧 .md 同目录，即 data_root/memory/prompt）
    pub fn new(prompt_dir: PathBuf) -> Self {
        let path = prompt_dir.join("registry.json");
        Self {
            prompt_dir,
            path,
            history_path: None,
            write_lock: Mutex::new(()),
        }
    }

    /// 开启变更历史（条目增删改时追加一行到指定文件，如 data_root/logs/soul_history.md）。
    /// 历史文件不能放 prompt 目录，否则会被拼进 system prompt。
    pub fn with_history(mut self, path: PathBuf) -> Self {
        self.history_path = Some(path);
        self
    }

    /// 初始化 + 迁移（幂等）：
    ///   1. registry.json 缺失 → 从旧分节 .md 迁移 seed 条目 + 写入 system 条目，删旧 .md；
    ///   2. registry.json 存在但内嵌 content（旧版）→ 把正文拆到 entries/*.md，重写为索引；
    ///   3. 已是「索引 + 独立 md」→ 跳过。
    pub fn init(&self) -> Result<()> {
        if !self.path.exists() {
            let items = self.build_initial_entries()?;
            let mut entries = Vec::with_capacity(items.len());
            for (entry, content) in items {
                self.write_content(&entry.content_file, &content)?;
                entries.push(entry);
            }
            self.write_all(&entries)?;
            for legacy in [LEGACY_SOUL_FILE, LEGACY_PROFILE_FILE] {
                let p = self.prompt_dir.join(legacy);
                if p.exists() {
                    let _ = std::fs::remove_file(&p);
                }
            }
            return Ok(());
        }
        if self.needs_content_migration()? {
            self.migrate_content_to_files()?;
        }
        Ok(())
    }

    // 跨库迁移固定先取灵魂写锁，再取日记写锁。
    pub(crate) fn migration_lock(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        self.write_lock
            .lock()
            .map_err(|_| anyhow!("灵魂写锁不可用"))
    }

    pub(crate) fn migration_index_path(&self) -> &std::path::Path {
        &self.path
    }

    pub(crate) fn migration_content_path(&self, entry: &SoulEntry) -> Result<PathBuf> {
        if entry.id.is_empty()
            || !entry
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || entry.content_file != Self::content_file_for(&entry.id)
        {
            anyhow::bail!("迁移条目的正文路径不合法");
        }
        Ok(self.content_path(&entry.content_file))
    }

    /// 读取全部条目（按 order 排序，含 system）；文件不存在返回空列表
    pub fn list(&self) -> Result<Vec<SoulEntry>> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read_to_string(&self.path)
            .with_context(|| format!("读取灵魂注册表失败: {}", self.path.display()))?;
        let mut entries: Vec<SoulEntry> = serde_json::from_str(&raw)
            .with_context(|| format!("解析灵魂注册表失败: {}", self.path.display()))?;
        entries.sort_by_key(|e| e.order);
        Ok(entries)
    }

    /// 读取「可见」条目（不含 system）—— 前端与 agent 工具的展示/编辑对象。
    /// system 基本设定只作为默认注入，不出现在任何编辑界面。
    pub fn list_visible(&self) -> Result<Vec<SoulEntry>> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|e| e.kind != EntryKind::System)
            .collect())
    }

    /// 与模型软预算使用同一口径：已知种子占位符计为零。
    pub fn list_visible_summaries(&self) -> Result<Vec<SoulEntrySummary>> {
        let _guard = self.write_lock.lock().unwrap();
        Ok(self
            .list_visible()?
            .into_iter()
            .map(|entry| {
                let char_count = self.read_content(&entry.content_file).ok().map(|content| {
                    if entry.kind == EntryKind::Seed && is_seed_placeholder(&content) {
                        0
                    } else {
                        content.chars().count()
                    }
                });
                SoulEntrySummary { entry, char_count }
            })
            .collect())
    }

    /// 读取单条条目 + 正文
    pub fn get(&self, id: &str) -> Result<SoulEntryDetail> {
        let entries = self.list()?;
        let entry = entries
            .into_iter()
            .find(|e| e.id == id)
            .ok_or_else(|| anyhow!("条目 '{id}' 不存在"))?;
        let content = self.read_content(&entry.content_file)?;
        Ok(SoulEntryDetail { entry, content })
    }

    /// 新增条目（kind=user），order 排到末尾；先写正文 md 再登记索引
    pub fn create(
        &self,
        category: EntryCategory,
        title: &str,
        content: &str,
        agent_editable: bool,
    ) -> Result<SoulMutation<SoulEntry>> {
        self.create_user_entry(category, title, content.trim(), true, agent_editable)
    }

    /// 复制日记原文。首次写入索引时就停用且锁定，不经过短暂启用状态。
    pub fn create_disabled_copy(
        &self,
        category: EntryCategory,
        title: &str,
        content: &str,
    ) -> Result<SoulMutation<SoulEntry>> {
        self.create_user_entry(category, title, content, false, false)
    }

    fn create_user_entry(
        &self,
        category: EntryCategory,
        title: &str,
        content: &str,
        enabled: bool,
        agent_editable: bool,
    ) -> Result<SoulMutation<SoulEntry>> {
        let title = title.trim();
        if title.is_empty() {
            return Err(anyhow!("缺少 title（条目标题）"));
        }
        if content.trim().is_empty() {
            return Err(anyhow!("缺少 content（条目内容）"));
        }

        let _guard = self.write_lock.lock().unwrap();
        let mut entries = self.list()?;
        let next_order = entries.iter().map(|e| e.order).max().map_or(0, |o| o + 1);
        let id = self.new_id(category);
        let content_file = Self::content_file_for(&id);
        if entries
            .iter()
            .any(|entry| entry.id == id || entry.content_file.eq_ignore_ascii_case(&content_file))
            || self.prompt_dir.join(&content_file).try_exists()?
        {
            return Err(anyhow!("新条目 ID 或正文路径已存在，请重试"));
        }
        let entry = SoulEntry {
            id,
            kind: EntryKind::User,
            category,
            title: title.to_string(),
            content_file,
            order: next_order,
            enabled,
            agent_editable,
        };
        self.write_content(&entry.content_file, content)?;
        entries.push(entry.clone());
        self.write_all(&entries)?;
        self.record(&format!("新增「{}」", entry.title), content, None);
        Ok(SoulMutation::new(entry, true, enabled))
    }

    /// 编辑条目（title/content 至少传一个），system 只读；改正文只动 md 文件
    pub fn update(
        &self,
        id: &str,
        title: Option<&str>,
        content: Option<&str>,
    ) -> Result<SoulMutation<SoulEntry>> {
        if title.is_none() && content.is_none() {
            return Err(anyhow!("title 与 content 至少传一个"));
        }
        let title = title.map(str::trim);
        let content = content.map(str::trim);
        if title == Some("") || content == Some("") {
            return Err(anyhow!("title 和 content 不能为空"));
        }
        let _guard = self.write_lock.lock().unwrap();
        let mut entries = self.list()?;
        let entry = entries
            .iter_mut()
            .find(|e| e.id == id)
            .ok_or_else(|| anyhow!("条目 '{id}' 不存在"))?;
        if entry.kind == EntryKind::System {
            return Err(anyhow!("系统条目只读，不可修改"));
        }
        let title_changed = title.is_some_and(|t| t != entry.title);
        let old = content
            .map(|_| self.read_content(&entry.content_file))
            .transpose()?;
        let content_changed = content
            .zip(old.as_deref())
            .is_some_and(|(new, old)| new != old);
        if !title_changed && !content_changed {
            return Ok(SoulMutation::new(entry.clone(), false, entry.enabled));
        }
        if title_changed {
            entry.title = title.unwrap().to_string();
        }
        let updated = entry.clone();
        if content_changed {
            self.write_content(&updated.content_file, content.unwrap())?;
        }
        if title_changed {
            self.write_all(&entries)?;
        }
        self.record(
            &format!("更新「{}」", updated.title),
            content.unwrap_or(""),
            old.as_deref(),
        );
        Ok(SoulMutation::new(updated.clone(), true, updated.enabled))
    }

    fn check_agent_editable(entry: &SoulEntry) -> Result<()> {
        if entry.kind == EntryKind::System || !entry.enabled || !entry.agent_editable {
            return Err(anyhow!("条目只读、已停用或未允许智能体编辑"));
        }
        Ok(())
    }

    /// 原文必须非空且唯一匹配；在同一写锁内校验与写入，避免覆盖并发修改。
    pub fn edit_by_agent(
        &self,
        id: &str,
        old_text: &str,
        new_text: &str,
    ) -> Result<SoulMutation<SoulEntry>> {
        if old_text.is_empty() {
            return Err(anyhow!("old_text 不能为空，请读取当前条目后重试"));
        }
        self.change_agent_content(id, |_, old| {
            // 逐字符起点检查，包含重叠匹配（例如 aaa 中的 aa）。
            let matches = old
                .char_indices()
                .filter(|(i, _)| old[*i..].starts_with(old_text))
                .count();
            if matches != 1 {
                return Err(anyhow!(
                    "old_text 必须唯一匹配（当前匹配 {matches} 处），请读取当前条目后重试"
                ));
            }
            let new = old.replacen(old_text, new_text, 1);
            if new.trim().is_empty() {
                return Err(anyhow!("不能清空整个核心条目"));
            }
            Ok(new)
        })
    }

    /// 初始化占位符在首次追加时替换；完整段落重复时不写盘。
    pub fn append_by_agent(&self, id: &str, text: &str) -> Result<SoulMutation<SoulEntry>> {
        let text = text.trim();
        if text.is_empty() {
            return Err(anyhow!("text 不能为空"));
        }
        self.change_agent_content(id, |entry, old| {
            if entry.kind == EntryKind::Seed && is_seed_placeholder(old) {
                return Ok(text.to_string());
            }
            // 比较时兼容 Windows 换行，但不改写已有正文。
            let normalized_old = old.replace("\r\n", "\n");
            let normalized_text = text.replace("\r\n", "\n");
            let paragraphs: Vec<&str> =
                normalized_old.trim().split("\n\n").map(str::trim).collect();
            let added: Vec<&str> = normalized_text.split("\n\n").map(str::trim).collect();
            if paragraphs
                .windows(added.len())
                .any(|parts| parts == added.as_slice())
            {
                return Ok(old.to_string());
            }
            Ok(format!("{}\n\n{text}", old.trim_end()))
        })
    }

    fn change_agent_content(
        &self,
        id: &str,
        change: impl FnOnce(&SoulEntry, &str) -> Result<String>,
    ) -> Result<SoulMutation<SoulEntry>> {
        let _guard = self.write_lock.lock().unwrap();
        let detail = self.get(id)?;
        Self::check_agent_editable(&detail.entry)?;
        let new = change(&detail.entry, &detail.content)?;
        let changed = new != detail.content;
        if changed {
            self.write_content(&detail.entry.content_file, &new)?;
            self.record(
                &format!("更新「{}」", detail.entry.title),
                &new,
                Some(&detail.content),
            );
        }
        Ok(SoulMutation::new(detail.entry, changed, true))
    }

    /// 仅桌面管理入口开放此权限开关。
    pub fn set_agent_editable(&self, id: &str, editable: bool) -> Result<SoulMutation<SoulEntry>> {
        let _guard = self.write_lock.lock().unwrap();
        let mut entries = self.list()?;
        let entry = entries
            .iter_mut()
            .find(|e| e.id == id)
            .ok_or_else(|| anyhow!("条目 '{id}' 不存在"))?;
        if entry.kind == EntryKind::System {
            return Err(anyhow!("系统条目只读，不可修改编辑权限"));
        }
        let changed = entry.agent_editable != editable;
        entry.agent_editable = editable;
        let updated = entry.clone();
        if changed {
            self.write_all(&entries)?;
            self.record(
                &format!(
                    "{}「{}」的智能体编辑",
                    if editable { "允许" } else { "锁定" },
                    updated.title
                ),
                "",
                None,
            );
        }
        Ok(SoulMutation::new(updated.clone(), changed, updated.enabled))
    }

    /// 删除条目，system 与 seed 不可删；先删索引再删正文（孤儿 md 无害，best-effort）
    pub fn delete(&self, id: &str) -> Result<SoulMutation<()>> {
        let _guard = self.write_lock.lock().unwrap();
        let mut entries = self.list()?;
        let idx = entries
            .iter()
            .position(|e| e.id == id)
            .ok_or_else(|| anyhow!("条目 '{id}' 不存在"))?;
        match entries[idx].kind {
            EntryKind::System => return Err(anyhow!("系统条目只读，不可删除")),
            EntryKind::Seed => return Err(anyhow!("种子条目保留骨架，不可删除")),
            EntryKind::User => {}
        }
        let removed = entries.remove(idx);
        self.write_all(&entries)?;
        let content = self.read_content(&removed.content_file).unwrap_or_default();
        let _ = std::fs::remove_file(self.content_path(&removed.content_file));
        self.record(&format!("删除「{}」", removed.title), &content, None);
        Ok(SoulMutation::new((), true, removed.enabled))
    }

    /// 切换条目是否注入 system prompt（enabled），system 只读
    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<SoulMutation<SoulEntry>> {
        let _guard = self.write_lock.lock().unwrap();
        let mut entries = self.list()?;
        let entry = entries
            .iter_mut()
            .find(|e| e.id == id)
            .ok_or_else(|| anyhow!("条目 '{id}' 不存在"))?;
        if entry.kind == EntryKind::System {
            return Err(anyhow!("系统条目只读，不可修改注入状态"));
        }
        if entry.enabled == enabled {
            return Ok(SoulMutation::new(entry.clone(), false, true));
        }
        entry.enabled = enabled;
        let updated = entry.clone();
        self.write_all(&entries)?;
        self.record(
            &format!(
                "{}「{}」的注入",
                if enabled { "启用" } else { "停用" },
                updated.title
            ),
            "",
            None,
        );
        Ok(SoulMutation::new(updated, true, true))
    }

    /// 组装注入片段：按 order 排序、跳过 disabled，统一渲染为 `## {title}\n{content}`
    pub fn assemble(&self) -> Result<Vec<String>> {
        let entries = self.list()?;
        let mut parts = Vec::new();
        for e in entries.into_iter().filter(|e| e.enabled) {
            // 单条正文缺失只跳过该条：不能让一个误删的 .md 拖垮整段 system prompt
            match self.read_content(&e.content_file) {
                Ok(content) => {
                    if e.kind == EntryKind::System {
                        parts.push(format!("## {}\n{}", e.title, content));
                    } else {
                        let body = if e.kind == EntryKind::Seed && is_seed_placeholder(&content) {
                            "（尚未填写）"
                        } else {
                            &content
                        };
                        parts.push(format!(
                            "## {} [{}] [{}]\n{}",
                            e.title,
                            e.id,
                            if e.agent_editable {
                                "可编辑"
                            } else {
                                "只读"
                            },
                            body
                        ));
                    }
                }
                Err(err) => log::warn!(
                    target: "soul",
                    "跳过无法读取的灵魂条目「{}」（{}）: {err:#}",
                    e.title,
                    e.content_file
                ),
            }
        }
        Ok(parts)
    }

    /// 从旧分节 .md 构建初始条目（system + seed），返回 (条目, 正文) 列表
    fn build_initial_entries(&self) -> Result<Vec<(SoulEntry, String)>> {
        let mut items = Vec::new();
        let mut order = 0u32;

        let basic_id = "system-basic".to_string();
        items.push((
            SoulEntry {
                id: basic_id.clone(),
                kind: EntryKind::System,
                category: EntryCategory::Soul,
                title: SYSTEM_BASIC_TITLE.to_string(),
                content_file: Self::content_file_for(&basic_id),
                order,
                enabled: true,
                agent_editable: false,
            },
            SYSTEM_BASIC_CONTENT.to_string(),
        ));
        order += 1;

        for (title, content) in self.legacy_sections(LEGACY_SOUL_FILE, SOUL_SEED) {
            let id = format!("seed-soul-{order}");
            items.push((
                SoulEntry {
                    id: id.clone(),
                    kind: EntryKind::Seed,
                    category: EntryCategory::Soul,
                    title,
                    content_file: Self::content_file_for(&id),
                    order,
                    enabled: true,
                    agent_editable: true,
                },
                content,
            ));
            order += 1;
        }

        for (title, content) in self.legacy_sections(LEGACY_PROFILE_FILE, PROFILE_SEED) {
            let id = format!("seed-profile-{order}");
            items.push((
                SoulEntry {
                    id: id.clone(),
                    kind: EntryKind::Seed,
                    category: EntryCategory::Profile,
                    title,
                    content_file: Self::content_file_for(&id),
                    order,
                    enabled: true,
                    agent_editable: true,
                },
                content,
            ));
            order += 1;
        }

        Ok(items)
    }

    /// 读取旧 .md 提取节；文件缺失/为空则返回内置种子
    fn legacy_sections(&self, file: &str, fallback: &[(&str, &str)]) -> Vec<(String, String)> {
        let path = self.prompt_dir.join(file);
        let fallback = fallback
            .iter()
            .map(|(t, c)| (t.to_string(), c.to_string()))
            .collect::<Vec<_>>();
        match std::fs::read_to_string(&path) {
            Ok(text) if !text.trim().is_empty() => {
                let sections = extract_sections(&text);
                if sections.is_empty() {
                    fallback
                } else {
                    sections
                }
            }
            _ => fallback,
        }
    }

    fn new_id(&self, category: EntryCategory) -> String {
        let prefix = match category {
            EntryCategory::Soul => "soul",
            EntryCategory::Profile => "profile",
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("{prefix}-{nanos}")
    }

    /// 正文文件相对路径（相对 prompt_dir）
    fn content_file_for(id: &str) -> String {
        format!("{ENTRIES_DIR}/{id}.md")
    }

    fn content_path(&self, content_file: &str) -> PathBuf {
        self.prompt_dir.join(content_file)
    }

    fn read_content(&self, content_file: &str) -> Result<String> {
        let p = self.content_path(content_file);
        std::fs::read_to_string(&p)
            .with_context(|| format!("读取灵魂条目正文失败: {}", p.display()))
    }

    fn write_content(&self, content_file: &str, content: &str) -> Result<()> {
        let p = self.content_path(content_file);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建灵魂条目正文目录失败: {}", parent.display()))?;
        }
        let tmp = p.with_extension("md.tmp");
        std::fs::write(&tmp, content)
            .with_context(|| format!("写入灵魂条目临时正文失败: {}", tmp.display()))?;
        std::fs::rename(&tmp, &p).with_context(|| format!("替换灵魂条目正文失败: {}", p.display()))
    }

    /// 检测 registry.json 是否为旧版（内嵌 content 字段）。
    /// 不能对原始文本做 `"content"` 子串匹配：新格式里标题恰好叫 content 时
    /// 会误判，随后按旧版解析（content 缺省为空串）把所有正文覆盖成空。
    /// 改为真正解析 JSON：存在 content 字符串且没有 content_file 才算旧版。
    fn needs_content_migration(&self) -> Result<bool> {
        let raw = std::fs::read_to_string(&self.path)
            .with_context(|| format!("读取灵魂注册表失败: {}", self.path.display()))?;
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return Ok(false); // 结构损坏交给正常加载流程报错，不能当旧版覆盖
        };
        let legacy = value.as_array().is_some_and(|arr| {
            arr.iter().any(|e| {
                e.get("content")
                    .and_then(serde_json::Value::as_str)
                    .is_some()
                    && e.get("content_file").is_none()
            })
        });
        Ok(legacy)
    }

    /// 旧版 registry.json（内嵌 content）→ 索引 + 独立 md
    fn migrate_content_to_files(&self) -> Result<()> {
        let _guard = self.write_lock.lock().unwrap();
        let raw = std::fs::read_to_string(&self.path)
            .with_context(|| format!("读取灵魂注册表失败: {}", self.path.display()))?;
        let legacy: Vec<LegacyEntry> = serde_json::from_str(&raw)
            .with_context(|| format!("解析旧版灵魂注册表失败: {}", self.path.display()))?;
        let mut entries = Vec::with_capacity(legacy.len());
        for e in legacy {
            let content_file = Self::content_file_for(&e.id);
            self.write_content(&content_file, &e.content)?;
            entries.push(SoulEntry {
                id: e.id,
                kind: e.kind,
                category: e.category,
                title: e.title,
                content_file,
                order: e.order,
                enabled: e.enabled,
                agent_editable: e.kind != EntryKind::System
                    && e.agent_editable.unwrap_or(e.kind == EntryKind::Seed),
            });
        }
        self.write_all(&entries)?;
        Ok(())
    }

    fn write_all(&self, entries: &[SoulEntry]) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建灵魂注册表目录失败: {}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(entries).context("序列化灵魂注册表失败")?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, json)
            .with_context(|| format!("写入灵魂注册表临时文件失败: {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("原子替换灵魂注册表失败: {}", self.path.display()))?;
        Ok(())
    }

    /// 追加一条变更历史（best-effort：失败不影响主流程，历史只是审计辅助）
    fn record(&self, action: &str, new: &str, old: Option<&str>) {
        let Some(path) = &self.history_path else {
            return;
        };
        let ts = Local::now().format("%Y-%m-%d %H:%M:%S");
        let mut entry = format!("\n--- {ts} · {action} ---\n");
        if let Some(old) = old {
            if !old.trim().is_empty() {
                entry.push_str(&format!("旧：{}\n", old.trim()));
            }
        }
        if !new.trim().is_empty() {
            entry.push_str(&format!("新：{}\n", new.trim()));
        }

        use std::io::Write;
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = f.write_all(entry.as_bytes());
        }
    }
}

/// 旧版条目（内嵌 content 字段），仅用于迁移反序列化
#[derive(Debug, Deserialize)]
struct LegacyEntry {
    id: String,
    kind: EntryKind,
    category: EntryCategory,
    title: String,
    #[serde(default)]
    content: String,
    order: u32,
    #[serde(default = "default_true")]
    enabled: bool,
    agent_editable: Option<bool>,
}

/// 仅识别内置完整模板，用户自己的 HTML 注释仍属于正文。
pub(crate) fn is_seed_placeholder(content: &str) -> bool {
    SOUL_SEED
        .iter()
        .chain(PROFILE_SEED)
        .any(|(_, template)| content.trim() == *template)
}

fn default_true() -> bool {
    true
}

/// 从 markdown 提取 `## title` 节（前置 `### ` 等归入丢弃，节标题行不进正文），
/// 返回 (标题, 正文) 列表。仅用于旧 .md 迁移，不做更新/重组。
pub fn extract_sections(text: &str) -> Vec<(String, String)> {
    let mut sections: Vec<(String, String)> = Vec::new();
    let mut current_title: Option<String> = None;
    let mut current_body = String::new();

    for line in text.lines() {
        if let Some(title) = line.strip_prefix("## ") {
            if let Some(t) = current_title.take() {
                sections.push((t, current_body.trim_end().to_string()));
                current_body = String::new();
            }
            current_title = Some(title.trim().to_string());
        } else if current_title.is_some() {
            current_body.push_str(line);
            current_body.push('\n');
        }
    }
    if let Some(t) = current_title.take() {
        sections.push((t, current_body.trim_end().to_string()));
    }

    sections
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_registry(name: &str) -> SoulRegistry {
        let dir =
            std::env::temp_dir().join(format!("avalon_soul_test_{}_{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        SoulRegistry::new(dir)
    }

    #[test]
    fn extract提取节() {
        let text = "### 头\n\n## 身份\n我是谁\n\n## 约束\n红线\n";
        let s = extract_sections(text);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0], ("身份".to_string(), "我是谁".to_string()));
        assert_eq!(s[1], ("约束".to_string(), "红线".to_string()));
    }

    #[test]
    fn init生成system与seed() {
        let r = temp_registry("init");
        r.init().unwrap();
        let entries = r.list().unwrap();
        assert_eq!(entries[0].kind, EntryKind::System);
        assert_eq!(entries[0].title, SYSTEM_BASIC_TITLE);
        assert!(entries
            .iter()
            .any(|e| e.kind == EntryKind::Seed && e.category == EntryCategory::Soul));
        assert!(entries
            .iter()
            .any(|e| e.kind == EntryKind::Seed && e.category == EntryCategory::Profile));
    }

    #[test]
    fn init迁移旧md并删除旧文件() {
        let dir =
            std::env::temp_dir().join(format!("avalon_soul_test_{}_migrate", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 预写旧分节 soul.md（模拟上一版数据结构）
        std::fs::write(dir.join("soul.md"), "### 头\n\n## 身份\n我是Avalon\n").unwrap();

        let r = SoulRegistry::new(dir.clone());
        r.init().unwrap();

        let entries = r.list().unwrap();
        let identity = entries.iter().find(|e| e.title == "身份").unwrap();
        assert_eq!(identity.kind, EntryKind::Seed);
        // 正文已外置到独立 md，通过 get 读取
        assert_eq!(r.get(&identity.id).unwrap().content, "我是Avalon");
        // 旧文件已迁移并删除，registry.json 成为索引真相源
        assert!(!dir.join("soul.md").exists());
        assert!(dir.join("registry.json").exists());
    }

    #[test]
    fn 迁移内嵌content到独立md() {
        let dir = std::env::temp_dir().join(format!(
            "avalon_soul_test_{}_content_migrate",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 预写旧版 registry.json（内嵌 content 字段）
        std::fs::write(
            dir.join("registry.json"),
            r#"[
                {"id":"system-basic","kind":"system","category":"soul","title":"基本设定","content":"设定正文","order":0,"enabled":true},
                {"id":"seed-soul-1","kind":"seed","category":"soul","title":"身份","content":"我是Avalon","order":1,"enabled":true}
            ]"#,
        )
        .unwrap();

        let r = SoulRegistry::new(dir.clone());
        r.init().unwrap();

        let entries = r.list().unwrap();
        assert_eq!(entries.len(), 2);
        // registry.json 不再含内嵌 content 键，改为 content_file
        let raw = std::fs::read_to_string(dir.join("registry.json")).unwrap();
        assert!(!raw.contains("\"content\""));
        assert!(raw.contains("content_file"));
        // 正文写入独立 md 并可读回
        let identity = entries.iter().find(|e| e.title == "身份").unwrap();
        assert_eq!(r.get(&identity.id).unwrap().content, "我是Avalon");
        assert!(dir.join("entries/seed-soul-1.md").exists());
    }

    #[test]
    fn create追加user条目到末尾() {
        let r = temp_registry("create");
        r.init().unwrap();
        let before = r.list().unwrap().len();
        let e = r
            .create(EntryCategory::Profile, "新条目", "内容", false)
            .unwrap()
            .value;
        assert_eq!(e.kind, EntryKind::User);
        let after = r.list().unwrap();
        assert_eq!(after.len(), before + 1);
        assert_eq!(after.last().unwrap().id, e.id);
        assert_eq!(r.get(&e.id).unwrap().content, "内容");
    }

    #[test]
    fn system只读不可改不可删() {
        let r = temp_registry("system");
        r.init().unwrap();
        let system_id = r.list().unwrap()[0].id.clone();
        assert!(r.update(&system_id, Some("x"), None).is_err());
        assert!(r.delete(&system_id).is_err());
    }

    #[test]
    fn seed可编辑不可删除() {
        let r = temp_registry("seed");
        r.init().unwrap();
        let seed_id = r
            .list()
            .unwrap()
            .iter()
            .find(|e| e.kind == EntryKind::Seed)
            .unwrap()
            .id
            .clone();
        let updated = r
            .update(&seed_id, Some("新标题"), Some("新内容"))
            .unwrap()
            .value;
        assert_eq!(updated.title, "新标题");
        assert_eq!(r.get(&seed_id).unwrap().content, "新内容");
        assert!(r.delete(&seed_id).is_err());
    }

    #[test]
    fn user可删除() {
        let r = temp_registry("user");
        r.init().unwrap();
        let e = r
            .create(EntryCategory::Soul, "临时", "内容", false)
            .unwrap()
            .value;
        assert!(r.delete(&e.id).is_ok());
        // 删除后正文文件一并清理
        let content_file = e.content_file.clone();
        assert!(!r.content_path(&content_file).exists());
    }

    #[test]
    fn assemble渲染为标题加正文() {
        let r = temp_registry("assemble");
        r.init().unwrap();
        let parts = r.assemble().unwrap();
        assert!(parts[0].starts_with("## 基本设定"));
        assert!(parts.iter().any(|p| p.contains("## 身份")));
    }

    #[test]
    fn list_visible过滤system() {
        let r = temp_registry("visible");
        r.init().unwrap();
        let all = r.list().unwrap();
        let visible = r.list_visible().unwrap();
        assert!(visible.iter().all(|e| e.kind != EntryKind::System));
        assert_eq!(all.len() - 1, visible.len());
    }

    #[test]
    fn set_enabled切换注入状态() {
        let r = temp_registry("toggle");
        r.init().unwrap();
        let seed = r.list_visible().unwrap()[0].clone();
        let title = seed.title.clone();

        let e = r.set_enabled(&seed.id, false).unwrap().value;
        assert!(!e.enabled);
        let parts = r.assemble().unwrap();
        assert!(!parts.iter().any(|p| p.starts_with(&format!("## {title}"))));

        let e = r.set_enabled(&seed.id, true).unwrap().value;
        assert!(e.enabled);
        let parts = r.assemble().unwrap();
        assert!(parts.iter().any(|p| p.starts_with(&format!("## {title}"))));

        let system_id = r
            .list()
            .unwrap()
            .iter()
            .find(|e| e.kind == EntryKind::System)
            .unwrap()
            .id
            .clone();
        assert!(r.set_enabled(&system_id, false).is_err());
    }

    #[test]
    fn 旧索引按保护级别补编辑权限并保留显式设置() {
        let r = temp_registry("permissions_legacy");
        r.init().unwrap();
        let user = r
            .create(EntryCategory::Profile, "旧自定义", "旧正文", false)
            .unwrap()
            .value;
        let mut raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&r.path).unwrap()).unwrap();
        for entry in raw.as_array_mut().unwrap() {
            entry.as_object_mut().unwrap().remove("agent_editable");
        }
        std::fs::write(&r.path, raw.to_string()).unwrap();
        r.init().unwrap();
        for entry in r.list().unwrap() {
            assert_eq!(entry.agent_editable, entry.kind == EntryKind::Seed);
        }
        let seed = r.list_visible().unwrap()[0].clone();
        r.set_agent_editable(&seed.id, false).unwrap();
        r.set_agent_editable(&user.id, true).unwrap();
        r.init().unwrap();
        assert!(!r.get(&seed.id).unwrap().entry.agent_editable);
        assert!(r.get(&user.id).unwrap().entry.agent_editable);
        assert_eq!(r.get(&user.id).unwrap().content, "旧正文");
    }

    #[test]
    fn 局部替换校验唯一匹配且允许删局部() {
        let r = temp_registry("edit_exact");
        r.init().unwrap();
        let id = &r.list_visible().unwrap()[0].id;
        r.update(id, None, Some("重复 重复\n\naaa\n\n你好🌟，尾段"))
            .unwrap();
        for old in ["", "缺失", "重复", "aa"] {
            assert!(r.edit_by_agent(id, old, "新").is_err());
        }
        assert!(!r.edit_by_agent(id, "你好🌟", "你好🌟").unwrap().changed);
        assert!(
            r.edit_by_agent(id, "你好🌟", "欢迎✨")
                .unwrap()
                .affects_prompt
        );
        assert!(r.edit_by_agent(id, "，尾段", "").unwrap().changed);
        let before = r.get(id).unwrap().content;
        assert!(r.edit_by_agent(id, &before, " ").is_err());
        assert_eq!(r.get(id).unwrap().content, before);
    }

    #[test]
    fn 追加替换种子占位并跳过重复完整段落() {
        let r = temp_registry("append_dedup");
        r.init().unwrap();
        let id = &r.list_visible().unwrap()[0].id;
        assert!(r.append_by_agent(id, "第一段\n\n第二段").unwrap().changed);
        assert_eq!(r.get(id).unwrap().content, "第一段\n\n第二段");
        assert!(!r.append_by_agent(id, "第一段").unwrap().changed);
        assert!(!r.append_by_agent(id, "第一段\n\n第二段").unwrap().changed);
        assert!(r.append_by_agent(id, "第二").unwrap().changed);
        assert!(r.append_by_agent(id, " ").is_err());
        r.update(id, None, Some("首段\r\n\r\n尾段")).unwrap();
        assert!(!r.append_by_agent(id, "首段\n\n尾段").unwrap().changed);
        assert!(!r.append_by_agent(id, "尾段").unwrap().changed);
        assert_eq!(r.get(id).unwrap().content, "首段\r\n\r\n尾段");
        r.update(id, None, Some("<!-- 用户自己的注释 -->")).unwrap();
        r.append_by_agent(id, "新正文").unwrap();
        assert_eq!(
            r.get(id).unwrap().content,
            "<!-- 用户自己的注释 -->\n\n新正文"
        );
    }

    #[test]
    fn 并发追加不丢内容且相同段落只写一次() {
        let r = std::sync::Arc::new(temp_registry("append_concurrent"));
        r.init().unwrap();
        let id = r.list_visible().unwrap()[0].id.clone();
        let workers: Vec<_> = ["相同偏好", "相同偏好", "另一偏好"]
            .into_iter()
            .map(|text| {
                let registry = r.clone();
                let id = id.clone();
                std::thread::spawn(move || registry.append_by_agent(&id, text).unwrap().changed)
            })
            .collect();
        let changes = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .filter(|changed| *changed)
            .count();
        assert_eq!(changes, 2);
        let content = r.get(&id).unwrap().content;
        assert_eq!(content.matches("相同偏好").count(), 1);
        assert_eq!(content.matches("另一偏好").count(), 1);
    }

    #[test]
    fn 所有模型写入口遵守锁定且桌面仍可编辑() {
        let r = temp_registry("agent_locked");
        r.init().unwrap();
        let id = r
            .create(EntryCategory::Soul, "用户设定", "原文", false)
            .unwrap()
            .value
            .id;
        assert!(r.edit_by_agent(&id, "原文", "变更").is_err());
        assert!(r.append_by_agent(&id, "变更").is_err());
        assert_eq!(r.get(&id).unwrap().content, "原文");
        r.update(&id, None, Some("用户修改")).unwrap();
        r.set_agent_editable(&id, true).unwrap();
        r.set_enabled(&id, false).unwrap();
        assert!(r.append_by_agent(&id, "变更").is_err());
        assert!(r.edit_by_agent(&id, "用户修改", "变更").is_err());
        r.set_enabled(&id, true).unwrap();
        assert!(r.append_by_agent(&id, "新段落").unwrap().changed);
        assert!(r.set_agent_editable("system-basic", true).is_err());
        assert!(r.append_by_agent("system-basic", "新段落").is_err());
    }

    #[test]
    fn 变更结果只标记有效注入变化() {
        let r = temp_registry("mutation_state");
        r.init().unwrap();
        let id = &r.list_visible().unwrap()[0].id;
        let old = r.get(id).unwrap().content;
        assert!(!r.update(id, None, Some(&old)).unwrap().changed);
        assert!(!r.set_enabled(id, true).unwrap().affects_prompt);
        assert!(!r.set_agent_editable(id, true).unwrap().affects_prompt);
        assert!(r.set_agent_editable(id, false).unwrap().affects_prompt);
        assert!(r.set_enabled(id, false).unwrap().affects_prompt);
        let mutation = r
            .update(id, Some("停用时改名"), Some("停用时改文"))
            .unwrap();
        assert!(mutation.changed);
        assert!(!mutation.affects_prompt);
        assert!(!r.set_agent_editable(id, true).unwrap().affects_prompt);
        let user = r
            .create(EntryCategory::Soul, "待删除", "正文", false)
            .unwrap()
            .value;
        r.set_enabled(&user.id, false).unwrap();
        assert!(!r.delete(&user.id).unwrap().affects_prompt);
    }

    #[test]
    fn 提示词标注权限且不改磁盘占位符() {
        let r = temp_registry("render_permission");
        r.init().unwrap();
        let seed = &r.list_visible().unwrap()[0];
        let before = r.get(&seed.id).unwrap().content;
        let prompt = r.assemble().unwrap().join("\n");
        assert!(prompt.starts_with(&format!("## {SYSTEM_BASIC_TITLE}\n{SYSTEM_BASIC_CONTENT}")));
        assert!(prompt.contains(&format!("[{}] [可编辑]\n（尚未填写）", seed.id)));
        assert!(!prompt.contains(&before));
        assert_eq!(r.get(&seed.id).unwrap().content, before);
        r.set_agent_editable(&seed.id, false).unwrap();
        assert!(r
            .assemble()
            .unwrap()
            .join("\n")
            .contains(&format!("[{}] [只读]", seed.id)));
    }
}
