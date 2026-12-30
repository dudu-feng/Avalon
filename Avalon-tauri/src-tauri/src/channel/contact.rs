#[cfg(test)]
#[path = "contact/review_final.rs"]
mod review_final;

// 渠道通讯录
//
// 存两类条目，刻意分开：
//   - users：普通用户，三件事 id、name、profile（用户画像）。由智能体调用
//     通讯录工具主动维护，渠道 handler 不写。
//   - owners：每个渠道的主人，只有 id 与昵称，没有画像。由渠道 handler 在
//     「私聊 + 通过准入」后自动记录；主人的画像归灵魂模块管理。
//
// 不记录消息数、最近活跃、群列表、关系、信任等级；用户说过的话在会话历史里，
// 由智能体按 sender_id 自行检索。
//
// 存储为 data_root/channel/contacts.json，提交成功后才发布内存；读取异常时保全原件并暂停写入。

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};

/// 用户名最大长度（字符）
pub const NAME_MAX_CHARS: usize = 100;
/// 用户画像最大长度（字符）
pub const PROFILE_MAX_CHARS: usize = 4000;
/// id 最大长度（字符）
pub const ID_MAX_CHARS: usize = 200;
/// 支持主人记录的渠道。owner 区按这个顺序稳定输出
pub const OWNER_CHANNELS: [&str; 3] = ["feishu", "qq", "wecom"];

/// 通讯录普通用户条目：只有这三个字段
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contact {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub profile: String,
}

/// 渠道主人条目：保存身份和昵称，不维护画像。
/// 主人的画像存在灵魂模块的 profile 条目里，避免两处各存一份慢慢走样。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerContact {
    /// 带渠道前缀的规范 id，如 feishu:ou_xxx / qq:xxx
    pub id: String,
    /// 昵称。飞书事件通常不提供，允许为空
    #[serde(default)]
    pub name: String,
    /// 企微主人只在绑定时的机器人范围内有效。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
}

/// 落盘文件结构。version 预留给后续迁移
#[derive(Debug, Serialize, Deserialize)]
struct ContactFile {
    #[serde(default = "default_version")]
    version: u32,
    /// key = 渠道名（feishu / qq）
    #[serde(default)]
    owners: BTreeMap<String, OwnerContact>,
    #[serde(default)]
    users: Vec<Contact>,
}

fn default_version() -> u32 {
    1
}

impl Default for ContactFile {
    fn default() -> Self {
        Self {
            version: 1,
            owners: BTreeMap::new(),
            users: Vec::new(),
        }
    }
}

/// 内存中的完整通讯录。owners 与 users 分开放，保证主人不会混进用户列表
#[derive(Clone, Default)]
struct ContactData {
    owners: BTreeMap<String, OwnerContact>,
    users: Vec<Contact>,
    recovery_required: bool,
    /// 首绑或旧主人迁移写入失败后保留候选；另一身份不得抢先绑定。
    pending_owners: BTreeMap<String, String>,
}

/// 设置页可显示待恢复状态及需要修复的主文件位置。
#[derive(Debug, Serialize)]
pub struct ContactStatus {
    pub recovery_required: bool,
    pub file_path: String,
    pub pending_owner_channels: Vec<String>,
}

/// 同一把锁下生成的普通用户、主人和恢复状态快照。
#[derive(Serialize)]
pub struct ContactView {
    pub total: usize,
    pub users: Vec<Contact>,
    pub owners: BTreeMap<String, OwnerContact>,
    pub status: ContactStatus,
}

/// 通讯录存储。跨渠道共享，用 Mutex 保证读改写串行
pub struct ContactStore {
    path: PathBuf,
    inner: Mutex<ContactData>,
    #[cfg(test)]
    failure: Mutex<Option<TestFailure>>,
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum TestFailure {
    BeforeWrite,
    Write,
    Sync,
    Rename,
    Quarantine,
}

impl ContactStore {
    /// 只有主文件和历史隔离件均不存在时，才视为首次空表。
    pub fn new(path: PathBuf) -> Self {
        let store = Self {
            path,
            inner: Mutex::new(ContactData::default()),
            #[cfg(test)]
            failure: Mutex::new(None),
        };
        *store.lock() = store.load(true).unwrap_or_else(|e| {
            log::warn!(target: "contact", "通讯录待恢复，已暂停绑定和写入: {e:#}");
            ContactData {
                recovery_required: true,
                ..ContactData::default()
            }
        });
        store
    }

    /// 显式重读用户修复的主文件；不会选择备份，也不把缺失文件当作新空表。
    pub fn reload(&self) -> Result<()> {
        let mut data = self.lock();
        match self.load(false) {
            Ok(mut loaded) => {
                loaded.pending_owners = data
                    .pending_owners
                    .iter()
                    .filter(|(channel, _)| !loaded.owners.contains_key(*channel))
                    .map(|(channel, id)| (channel.clone(), id.clone()))
                    .collect();
                *data = loaded;
                Ok(())
            }
            Err(e) => {
                let pending_owners = data.pending_owners.clone();
                *data = ContactData {
                    recovery_required: true,
                    pending_owners,
                    ..ContactData::default()
                };
                Err(e.context("通讯录仍待恢复，请保全原件并修复主文件后重试"))
            }
        }
    }

    fn load(&self, allow_first: bool) -> Result<ContactData> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if allow_first && !has_quarantined_file(&self.path)? {
                    return Ok(ContactData::default());
                }
                return Err(anyhow!("通讯录主文件缺失，需要恢复"));
            }
            Err(e) => return Err(e).context("读取通讯录失败，原文件已保留"),
        };
        let parsed = (|| -> Result<ContactData> {
            let file: ContactFile = serde_json::from_slice(&bytes).context("通讯录格式无效")?;
            if file.version != 1 {
                return Err(anyhow!("不支持的通讯录版本"));
            }
            let data = ContactData {
                owners: file.owners,
                users: file.users,
                recovery_required: false,
                pending_owners: BTreeMap::new(),
            };
            validate_snapshot(&data)?;
            Ok(data)
        })();
        if parsed.is_err() {
            // 先独占建立并同步原始字节的隔离副本，再移除主文件。
            // 无法保全时保留主文件，下次启动仍会遇到同一故障。
            if let Err(e) = self.quarantine(&bytes) {
                log::warn!(target: "contact", "隔离通讯录失败，主文件已保留: {e:#}");
            }
        }
        parsed
    }

    // ============ 普通用户 ============

    pub fn record(&self, id: &str, name: &str, profile: &str) -> Result<Contact> {
        let contact = validate_contact(id, name, profile)?;
        let mut data = self.lock();
        ensure_ready(&data)?;
        if is_owner_id(&data, &contact.id) {
            return Err(owner_conflict_error());
        }
        if data.users.iter().any(|u| u.id == contact.id) {
            return Err(anyhow!(
                "该用户已存在（{}），请用 update_user 更新",
                contact.id
            ));
        }
        let mut candidate = data.clone();
        candidate.users.push(contact.clone());
        self.commit(&mut data, candidate)?;
        Ok(contact)
    }

    /// 更新整体候选条目，全部校验通过后才进行 I/O。
    pub fn update(&self, id: &str, name: Option<&str>, profile: Option<&str>) -> Result<Contact> {
        let id = id.trim();
        if id.is_empty() {
            return Err(anyhow!("id 不能为空"));
        }
        if name.is_none() && profile.is_none() {
            return Err(anyhow!("name 与 profile 至少提供一个"));
        }
        let mut data = self.lock();
        ensure_ready(&data)?;
        if is_owner_id(&data, id) {
            return Err(owner_conflict_error());
        }
        let index = data
            .users
            .iter()
            .position(|u| u.id == id)
            .ok_or_else(|| anyhow!("没有找到该用户（{id}），请先 record_user"))?;
        let previous = &data.users[index];
        let updated = validate_contact(
            id,
            name.unwrap_or(&previous.name),
            profile.unwrap_or(&previous.profile),
        )?;
        let mut candidate = data.clone();
        candidate.users[index] = updated.clone();
        self.commit(&mut data, candidate)?;
        Ok(updated)
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let id = id.trim();
        if id.is_empty() {
            return Err(anyhow!("id 不能为空"));
        }
        let mut data = self.lock();
        ensure_ready(&data)?;
        // 桌面通用删除入口可以解绑企微；写入成功后当前身份检查立即失效。
        if data.owners.get("wecom").is_some_and(|owner| owner.id == id) {
            let mut candidate = data.clone();
            candidate.owners.remove("wecom");
            return self.commit(&mut data, candidate);
        }
        if is_owner_id(&data, id) {
            return Err(owner_conflict_error());
        }
        let index = data
            .users
            .iter()
            .position(|u| u.id == id)
            .ok_or_else(|| anyhow!("没有找到该用户（{id}）"))?;
        let mut candidate = data.clone();
        candidate.users.remove(index);
        self.commit(&mut data, candidate)
    }

    pub fn get(&self, id: &str) -> Option<Contact> {
        let data = self.lock();
        let found = visible_users(&data).find(|u| u.id == id).cloned();
        found
    }

    pub fn find_by_name(&self, name: &str) -> Vec<Contact> {
        let needle = name.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let data = self.lock();
        visible_users(&data)
            .filter(|u| u.name.to_lowercase() == needle)
            .cloned()
            .collect()
    }

    pub fn list(&self, query: Option<&str>, limit: usize) -> Vec<Contact> {
        list_users(&self.lock(), query, limit)
    }

    pub fn len(&self) -> usize {
        visible_users(&self.lock()).count()
    }

    pub fn view(&self, query: Option<&str>, limit: usize) -> ContactView {
        let data = self.lock();
        ContactView {
            total: visible_users(&data).count(),
            users: list_users(&data, query, limit),
            owners: data.owners.clone(),
            status: ContactStatus {
                recovery_required: data.recovery_required,
                file_path: self.path.to_string_lossy().into_owned(),
                pending_owner_channels: data.pending_owners.keys().cloned().collect(),
            },
        }
    }

    // ============ 主人 ============

    pub fn owner(&self, channel: &str) -> Option<OwnerContact> {
        self.lock().owners.get(channel.trim()).cloned()
    }

    pub fn owner_open_id(&self, channel: &str) -> Option<String> {
        let channel = channel.trim();
        if channel == "wecom" {
            return None;
        }
        self.owner(channel)
            .map(|o| strip_channel_prefix(&o.id, channel).to_string())
    }

    pub fn is_owner(&self, channel: &str, raw: &str) -> bool {
        let channel = channel.trim();
        let raw = raw.trim();
        if channel.is_empty() || raw.is_empty() || channel == "wecom" {
            return false;
        }
        let id = canonical_id(channel, raw);
        self.lock().owners.get(channel).is_some_and(|o| o.id == id)
    }

    pub(crate) fn wecom_owner_user_id(&self, bot: &str) -> Option<String> {
        let data = self.lock();
        let owner = data.owners.get("wecom")?;
        if data.recovery_required || owner.bot_id.as_deref() != Some(bot) {
            return None;
        }
        owner
            .id
            .strip_prefix(&format!("wecom:{}:{bot}:", bot.len()))
            .map(str::to_owned)
    }

    /// 必须同时匹配机器人和平台用户；不接受跨机器人同名用户。
    pub fn is_wecom_owner(&self, bot_id: &str, user_id: &str) -> bool {
        self.wecom_sender_is_owner(bot_id, user_id) == Some(true)
    }

    /// 一次加锁区分未绑定（包括恢复状态）、已绑定的其他成员和主人。
    pub(crate) fn wecom_sender_is_owner(&self, bot_id: &str, user_id: &str) -> Option<bool> {
        let id = wecom_contact_id(bot_id, user_id)?;
        let data = self.lock();
        let owner = data.owners.get("wecom")?;
        (!data.recovery_required && owner.bot_id.as_deref() == Some(bot_id))
            .then_some(owner.id == id)
    }

    /// 仅由本机配对成功后的渠道入口调用；已有绑定必须先在桌面解绑。
    pub fn bind_wecom_owner(&self, bot_id: &str, user_id: &str) -> Result<()> {
        let id =
            wecom_contact_id(bot_id, user_id).ok_or_else(|| anyhow!("企微机器人或用户身份无效"))?;
        if id.chars().count() > ID_MAX_CHARS {
            return Err(anyhow!("id 过长（上限 {ID_MAX_CHARS} 字符）"));
        }
        let mut data = self.lock();
        ensure_ready(&data)?;
        if let Some(owner) = data.owners.get("wecom") {
            if owner.id == id && owner.bot_id.as_deref() == Some(bot_id) {
                return Ok(());
            }
            return Err(anyhow!("企微已有主人，请先在桌面解绑"));
        }
        let mut candidate = data.clone();
        candidate.owners.insert(
            "wecom".into(),
            OwnerContact {
                id,
                name: String::new(),
                bot_id: Some(bot_id.to_owned()),
            },
        );
        self.commit(&mut data, candidate)
    }

    /// 桌面统一通讯录更正已配对主人；不能借此首次绑定或切换机器人。
    pub fn update_wecom_owner(
        &self,
        bot_id: &str,
        user_id: &str,
        name: &str,
    ) -> Result<OwnerContact> {
        let id =
            wecom_contact_id(bot_id, user_id).ok_or_else(|| anyhow!("企微机器人或用户身份无效"))?;
        if id.chars().count() > ID_MAX_CHARS {
            return Err(anyhow!("id 过长（上限 {ID_MAX_CHARS} 字符）"));
        }
        let name = normalize_owner_name(name)?;
        let mut data = self.lock();
        ensure_ready(&data)?;
        let previous = data
            .owners
            .get("wecom")
            .ok_or_else(|| anyhow!("请先使用配对码绑定企业微信主人"))?;
        if previous.bot_id.as_deref() != Some(bot_id) {
            return Err(anyhow!(
                "此主人属于其他机器人，请先解绑，再为当前机器人配对"
            ));
        }
        let owner = OwnerContact {
            id,
            name,
            bot_id: Some(bot_id.into()),
        };
        let mut candidate = data.clone();
        candidate.owners.insert("wecom".into(), owner.clone());
        self.commit(&mut data, candidate)?;
        Ok(owner)
    }

    pub fn unbind_wecom_owner(&self) -> Result<()> {
        let mut data = self.lock();
        ensure_ready(&data)?;
        if !data.owners.contains_key("wecom") {
            return Ok(());
        }
        let mut candidate = data.clone();
        candidate.owners.remove("wecom");
        self.commit(&mut data, candidate)
    }

    /// 旧输入先保留为待迁移身份；读取失败后显式恢复空通讯录也不能被其他身份抢先绑定。
    pub fn migrate_legacy_owner(&self, channel: &str, raw_id: &str, name: &str) -> Result<bool> {
        let key = validate_generic_owner_channel(channel)?;
        let id = validate_owner_id(raw_id, &key)?;
        {
            let mut data = self.lock();
            if data.owners.contains_key(&key) {
                return Ok(false);
            }
            data.pending_owners.insert(key, id);
        }
        self.record_owner(channel, raw_id, name)
    }

    /// 首次登记返回 true；已有主人或补齐同一主人的昵称返回 false。
    pub fn record_owner(&self, channel: &str, raw_id: &str, name: &str) -> Result<bool> {
        let channel = validate_generic_owner_channel(channel)?;
        let id = validate_owner_id(raw_id, &channel)?;
        let name = normalize_owner_name(name)?;
        let mut data = self.lock();
        ensure_ready(&data)?;
        if let Some(existing) = data.owners.get(&channel) {
            if existing.id == id && existing.name.is_empty() && !name.is_empty() {
                let mut candidate = data.clone();
                candidate.owners.insert(
                    channel,
                    OwnerContact {
                        id,
                        name,
                        bot_id: None,
                    },
                );
                self.commit(&mut data, candidate)?;
            }
            return Ok(false);
        }
        if data
            .pending_owners
            .get(&channel)
            .is_some_and(|pending| pending != &id)
        {
            return Err(anyhow!("该渠道原主人登记待恢复，已暂停其他身份的首次绑定"));
        }
        let mut candidate = data.clone();
        candidate.pending_owners.remove(&channel);
        candidate.owners.insert(
            channel.clone(),
            OwnerContact {
                id: id.clone(),
                name,
                bot_id: None,
            },
        );
        if let Err(e) = self.commit(&mut data, candidate) {
            data.pending_owners.insert(channel, id);
            return Err(e);
        }
        Ok(true)
    }

    pub fn set_owner(&self, channel: &str, raw_id: &str, name: &str) -> Result<OwnerContact> {
        let channel = validate_generic_owner_channel(channel)?;
        let owner = OwnerContact {
            id: validate_owner_id(raw_id, &channel)?,
            name: normalize_owner_name(name)?,
            bot_id: None,
        };
        let mut data = self.lock();
        ensure_ready(&data)?;
        let mut candidate = data.clone();
        candidate.pending_owners.remove(&channel);
        candidate.owners.insert(channel, owner.clone());
        self.commit(&mut data, candidate)?;
        Ok(owner)
    }

    fn lock(&self) -> MutexGuard<'_, ContactData> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn commit(&self, current: &mut ContactData, candidate: ContactData) -> Result<()> {
        validate_snapshot(&candidate)?;
        self.write_locked(&candidate)?;
        *current = candidate;
        Ok(())
    }

    #[cfg(test)]
    fn fail_at(&self, point: TestFailure) -> Result<()> {
        if *self.failure.lock().unwrap() == Some(point) {
            return Err(anyhow!("通讯录测试注入故障"));
        }
        Ok(())
    }

    fn write_locked(&self, data: &ContactData) -> Result<()> {
        let content = serde_json::to_vec_pretty(&ContactFile {
            version: 1,
            owners: data.owners.clone(),
            users: data.users.clone(),
        })
        .context("序列化通讯录失败")?;
        #[cfg(test)]
        self.fail_at(TestFailure::BeforeWrite)?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).context("创建通讯录目录失败")?;
        }
        let (tmp, mut file) = exclusive_file(&self.path, "tmp")?;
        let result = (|| -> Result<()> {
            #[cfg(test)]
            {
                file.write_all(&content[..content.len() / 2])?;
                self.fail_at(TestFailure::Write)?;
            }
            #[cfg(test)]
            file.write_all(&content[content.len() / 2..])
                .context("写入通讯录临时文件失败")?;
            #[cfg(not(test))]
            file.write_all(&content).context("写入通讯录临时文件失败")?;
            #[cfg(test)]
            self.fail_at(TestFailure::Sync)?;
            file.sync_all().context("同步通讯录临时文件失败")?;
            drop(file);
            #[cfg(test)]
            self.fail_at(TestFailure::Rename)?;
            std::fs::rename(&tmp, &self.path).context("原子替换通讯录文件失败")?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    fn quarantine(&self, bytes: &[u8]) -> Result<()> {
        #[cfg(test)]
        self.fail_at(TestFailure::Quarantine)?;
        let (bad, mut file) = exclusive_file(&self.path, "bad")?;
        let saved = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        if let Err(e) = saved {
            let _ = std::fs::remove_file(&bad);
            return Err(e).context("保存通讯录原始字节失败");
        }
        // 完整隔离件已落盘。即使移除主文件失败，也保留两份材料。
        std::fs::remove_file(&self.path).context("移除已保全的损坏主文件失败")
    }
}

fn ensure_ready(data: &ContactData) -> Result<()> {
    if data.recovery_required {
        return Err(anyhow!(
            "通讯录待恢复，已暂停主人绑定和写入；请修复主文件后在设置中重新读取"
        ));
    }
    Ok(())
}

fn visible_users(data: &ContactData) -> impl Iterator<Item = &Contact> {
    data.users.iter().filter(|u| !is_owner_id(data, &u.id))
}

fn list_users(data: &ContactData, query: Option<&str>, limit: usize) -> Vec<Contact> {
    let needle = query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    let mut users: Vec<_> = visible_users(data)
        .filter(|u| match &needle {
            Some(q) => {
                u.id.to_lowercase().contains(q)
                    || u.name.to_lowercase().contains(q)
                    || u.profile.to_lowercase().contains(q)
            }
            None => true,
        })
        .cloned()
        .collect();
    users.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    users.truncate(limit);
    users
}

fn validate_snapshot(data: &ContactData) -> Result<()> {
    ensure_ready(data)?;
    let mut ids = BTreeSet::new();
    for user in &data.users {
        if validate_contact(&user.id, &user.name, &user.profile)? != *user || !ids.insert(&user.id)
        {
            return Err(anyhow!("通讯录用户字段或重复 id 无效"));
        }
    }
    for (channel, owner) in &data.owners {
        let channel = validate_owner_channel(channel)?;
        if channel == "wecom" {
            let bot = owner
                .bot_id
                .as_deref()
                .ok_or_else(|| anyhow!("企微主人缺少机器人范围"))?;
            let prefix = format!("wecom:{}:{bot}:", bot.len());
            let user = owner
                .id
                .strip_prefix(&prefix)
                .ok_or_else(|| anyhow!("企微主人范围不匹配"))?;
            if wecom_contact_id(bot, user).as_deref() != Some(owner.id.as_str())
                || owner.id.chars().count() > ID_MAX_CHARS
                || normalize_owner_name(&owner.name)? != owner.name
            {
                return Err(anyhow!("企微主人身份无效"));
            }
            continue;
        }
        if owner.bot_id.is_some()
            || validate_owner_id(&owner.id, &channel)? != owner.id
            || normalize_owner_name(&owner.name)? != owner.name
        {
            return Err(anyhow!("通讯录主人字段无效"));
        }
    }
    // users 中与主人同 id 的历史资料保留，只在普通视图隐藏。
    Ok(())
}

/// 每次独占创建一个新文件；已存在的未知临时件永不覆盖或清理。
fn exclusive_file(path: &Path, kind: &str) -> Result<(PathBuf, std::fs::File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let name = format!(
            "{}.{kind}-{}-{stamp}-{}",
            path.file_name().unwrap_or_default().to_string_lossy(),
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let tmp = path.with_file_name(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).context("独占创建通讯录文件失败"),
        }
    }
}

fn has_quarantined_file(path: &Path) -> Result<bool> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).context("无法确认通讯录隔离文件状态"),
    };
    let prefix = format!(
        "{}.bad-",
        path.file_name().unwrap_or_default().to_string_lossy()
    );
    for entry in entries {
        if entry?.file_name().to_string_lossy().starts_with(&prefix) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 主人 id 与普通用户 id 冲突时的统一提示
fn owner_conflict_error() -> anyhow::Error {
    anyhow!("该 id 是渠道主人，主人画像由灵魂模块维护，不在通讯录用户区重复登记")
}

/// 内存中该 id 是否属于某个渠道主人
fn is_owner_id(data: &ContactData, id: &str) -> bool {
    data.owners.values().any(|o| o.id == id)
}

/// 新消息使用平台原始 ID；旧记录只允许剥离一次与来源匹配的渠道前缀。
pub(crate) fn raw_sender_id<'a>(channel: &str, id: &'a str) -> Option<&'a str> {
    // 企微平台身份是不透明字符串，冒号不能被解释成其他渠道前缀。
    if channel == "wecom" {
        return (!id.is_empty()
            && id.chars().count() <= 256
            && !id.chars().any(|c| c.is_control() || c.is_whitespace()))
        .then_some(id);
    }
    let raw = match (channel, id.split_once(':')) {
        ("feishu" | "qq", None) => id,
        ("feishu" | "qq", Some((prefix, rest))) if prefix == channel => rest,
        _ => return None,
    };
    (!raw.is_empty() && !raw.contains(':') && raw.trim() == raw).then_some(raw)
}

/// 规范化 id：已带 feishu:/qq: 前缀的原样保留，裸 id 按渠道补前缀
fn canonical_id(channel: &str, raw: &str) -> String {
    if raw.starts_with("feishu:") || raw.starts_with("qq:") {
        raw.to_string()
    } else {
        format!("{channel}:{raw}")
    }
}

fn strip_channel_prefix<'a>(id: &'a str, channel: &str) -> &'a str {
    id.strip_prefix(&format!("{channel}:")).unwrap_or(id)
}

/// 长度前缀保证机器人与用户组成的身份键不会因分隔符产生碰撞。
pub(crate) fn wecom_contact_id(bot_id: &str, user_id: &str) -> Option<String> {
    if bot_id.is_empty()
        || bot_id.trim() != bot_id
        || bot_id.chars().any(char::is_control)
        || raw_sender_id("wecom", user_id) != Some(user_id)
    {
        return None;
    }
    Some(format!("wecom:{}:{bot_id}:{user_id}", bot_id.len()))
}

fn validate_generic_owner_channel(channel: &str) -> Result<String> {
    let channel = validate_owner_channel(channel)?;
    if channel == "wecom" {
        return Err(anyhow!("企微主人必须通过桌面配对绑定"));
    }
    Ok(channel)
}

fn validate_owner_channel(channel: &str) -> Result<String> {
    let channel = channel.trim();
    if channel.is_empty() {
        return Err(anyhow!("channel 不能为空"));
    }
    if !OWNER_CHANNELS.contains(&channel) {
        return Err(anyhow!("未知渠道（{channel}），只支持 feishu / qq / wecom"));
    }
    Ok(channel.to_string())
}

pub(crate) fn valid_feishu_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|s| {
        !s.is_empty()
            && s.len() <= 252
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    })
}

fn validate_owner_id(raw: &str, channel: &str) -> Result<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(anyhow!("主人 id 不能为空"));
    }
    let id = canonical_id(channel, raw);
    if !id.starts_with(&format!("{channel}:")) || strip_channel_prefix(&id, channel).is_empty() {
        return Err(anyhow!("主人 id 与渠道不匹配"));
    }
    if channel == "feishu" && !valid_feishu_id(strip_channel_prefix(&id, channel), "ou_") {
        return Err(anyhow!("飞书主人必须是 ou_ 开头的用户 ID"));
    }
    if id.chars().count() > ID_MAX_CHARS {
        return Err(anyhow!("id 过长（上限 {ID_MAX_CHARS} 字符）"));
    }
    Ok(id)
}

/// 主人昵称允许为空；非空时与用户名同一上限
fn normalize_owner_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.chars().count() > NAME_MAX_CHARS {
        return Err(anyhow!("name 过长（上限 {NAME_MAX_CHARS} 字符）"));
    }
    Ok(name.to_string())
}

/// 校验并规范化普通用户条目（id/name 去空白，profile 去空白）
fn validate_contact(id: &str, name: &str, profile: &str) -> Result<Contact> {
    let id = id.trim();
    let name = name.trim();
    let profile = profile.trim();

    if id.is_empty() {
        return Err(anyhow!("id 不能为空"));
    }
    if id.chars().count() > ID_MAX_CHARS {
        return Err(anyhow!("id 过长（上限 {ID_MAX_CHARS} 字符）"));
    }
    if name.is_empty() {
        return Err(anyhow!("name 不能为空"));
    }
    if name.chars().count() > NAME_MAX_CHARS {
        return Err(anyhow!("name 过长（上限 {NAME_MAX_CHARS} 字符）"));
    }
    if profile.chars().count() > PROFILE_MAX_CHARS {
        return Err(anyhow!("profile 过长（上限 {PROFILE_MAX_CHARS} 字符）"));
    }

    Ok(Contact {
        id: id.to_string(),
        name: name.to_string(),
        profile: profile.to_string(),
    })
}

#[cfg(test)]
mod review6_a;

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (ContactStore, PathBuf) {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "avalon-contact-test-{}-{stamp}.json",
            std::process::id()
        ));
        let store = ContactStore::new(path.clone());
        (store, path)
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(path.with_extension("json.tmp"));
    }

    #[test]
    fn wecom_pairing_is_scoped_persistent_and_cannot_use_generic_owner_writes() {
        let (store, path) = temp_store();
        assert!(store.record_owner("wecom", "user", "").is_err());
        assert!(store.set_owner("wecom", "user", "").is_err());
        assert!(store.migrate_legacy_owner("wecom", "user", "").is_err());
        assert!(store.bind_wecom_owner("", "user").is_err());
        store.bind_wecom_owner("bot:a", "user").unwrap();
        assert!(store.is_wecom_owner("bot:a", "user"));
        assert!(!store.is_wecom_owner("bot:b", "user"));
        assert!(!store.is_wecom_owner("bot:a", "other"));
        assert!(!store.is_owner("wecom", "user"));
        assert!(store.owner_open_id("wecom").is_none());
        assert!(store.bind_wecom_owner("bot:b", "user").is_err());
        let owner = store.owner("wecom").unwrap();
        assert_eq!(owner.bot_id.as_deref(), Some("bot:a"));
        assert_eq!(owner.id, wecom_contact_id("bot:a", "user").unwrap());
        assert!(store.record(&owner.id, "主人", "").is_err());
        let again = ContactStore::new(path.clone());
        assert!(again.is_wecom_owner("bot:a", "user"));
        store.delete(&owner.id).unwrap();
        assert!(!store.is_wecom_owner("bot:a", "user"));
        assert!(!ContactStore::new(path.clone()).is_wecom_owner("bot:a", "user"));
        store.bind_wecom_owner("bot:b", "user").unwrap();
        store.unbind_wecom_owner().unwrap();
        assert!(!store.is_wecom_owner("bot:b", "user"));
        cleanup(&path);
    }

    #[test]
    fn wecom_contact_management_updates_only_an_existing_scoped_owner() {
        let (store, path) = temp_store();
        assert!(store
            .update_wecom_owner("机器人:a", "qq:user:one", "昵称")
            .is_err());
        store.bind_wecom_owner("机器人:a", "user").unwrap();
        assert!(store
            .update_wecom_owner("other_bot", "user", "昵称")
            .is_err());
        let updated = store
            .update_wecom_owner("机器人:a", "qq:user:one", "主人昵称")
            .unwrap();
        assert_eq!(updated.bot_id.as_deref(), Some("机器人:a"));
        assert_eq!(updated.name, "主人昵称");
        assert!(store.is_wecom_owner("机器人:a", "qq:user:one"));
        assert!(!store.is_wecom_owner("机器人:a", "user"));
        assert_eq!(store.view(None, 10).owners["wecom"], updated);
        assert_eq!(
            ContactStore::new(path.clone()).owner("wecom"),
            Some(updated.clone())
        );
        *store.failure.lock().unwrap() = Some(TestFailure::Rename);
        assert!(store
            .update_wecom_owner("机器人:a", "replacement", "新昵称")
            .is_err());
        assert_eq!(store.owner("wecom"), Some(updated.clone()));
        assert_eq!(
            ContactStore::new(path.clone()).owner("wecom"),
            Some(updated)
        );
        cleanup(&path);
    }

    #[test]
    fn wecom_opaque_user_ids_keep_colons_and_never_alias_another_identity() {
        let (store, path) = temp_store();
        store.bind_wecom_owner("bot", "qq:user:opaque").unwrap();
        assert!(store.is_wecom_owner("bot", "qq:user:opaque"));
        assert!(!store.is_wecom_owner("bot", "user:opaque"));
        assert!(!store.is_wecom_owner("bot", "wecom:qq:user:opaque"));
        assert!(!store.is_owner("qq", "user:opaque"));
        assert_eq!(
            raw_sender_id("wecom", "qq:user:opaque"),
            Some("qq:user:opaque")
        );
        assert!(ContactStore::new(path.clone()).is_wecom_owner("bot", "qq:user:opaque"));
        cleanup(&path);
    }

    #[test]
    fn wecom_failed_commit_never_publishes_pairing_or_revocation() {
        let (store, path) = temp_store();
        *store.failure.lock().unwrap() = Some(TestFailure::Rename);
        assert!(store.bind_wecom_owner("bot", "user").is_err());
        assert!(!store.is_wecom_owner("bot", "user"));
        *store.failure.lock().unwrap() = None;
        store.bind_wecom_owner("bot", "user").unwrap();
        *store.failure.lock().unwrap() = Some(TestFailure::Rename);
        assert!(store.unbind_wecom_owner().is_err());
        assert!(store.is_wecom_owner("bot", "user"));
        assert!(ContactStore::new(path.clone()).is_wecom_owner("bot", "user"));
        cleanup(&path);
    }

    #[test]
    fn records_and_persists_contact() {
        let (store, path) = temp_store();
        let c = store
            .record("feishu:ou_1", "张三", "后端同事")
            .expect("记录应成功");
        assert_eq!(c.name, "张三");
        assert_eq!(store.len(), 1);

        // 重新加载应读回同一条
        let again = ContactStore::new(path.clone());
        assert_eq!(again.get("feishu:ou_1").unwrap().profile, "后端同事");
        cleanup(&path);
    }

    #[test]
    fn rejects_duplicate_id() {
        let (store, path) = temp_store();
        store.record("feishu:ou_1", "张三", "").unwrap();
        let err = store
            .record("feishu:ou_1", "李四", "")
            .unwrap_err()
            .to_string();
        assert!(err.contains("已存在"));
        cleanup(&path);
    }

    #[test]
    fn updates_name_and_profile() {
        let (store, path) = temp_store();
        store.record("feishu:ou_1", "张三", "旧画像").unwrap();
        let c = store
            .update("feishu:ou_1", Some("张三丰"), Some("新画像"))
            .unwrap();
        assert_eq!(c.name, "张三丰");
        assert_eq!(c.profile, "新画像");
        cleanup(&path);
    }

    #[test]
    fn update_requires_at_least_one_field() {
        let (store, path) = temp_store();
        store.record("feishu:ou_1", "张三", "").unwrap();
        let err = store
            .update("feishu:ou_1", None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("至少提供一个"));
        cleanup(&path);
    }

    #[test]
    fn finds_by_name_and_lists_with_query() {
        let (store, path) = temp_store();
        store.record("feishu:ou_1", "张三", "后端").unwrap();
        store.record("qq:u2", "张三", "前端").unwrap();
        store.record("feishu:ou_3", "李四", "产品").unwrap();

        assert_eq!(store.find_by_name("张三").len(), 2);
        assert_eq!(store.list(Some("产品"), 10).len(), 1);
        assert_eq!(store.list(None, 2).len(), 2);
        cleanup(&path);
    }

    #[test]
    fn deletes_contact_and_persists() {
        let (store, path) = temp_store();
        store.record("feishu:ou_1", "张三", "").unwrap();
        store.delete("feishu:ou_1").unwrap();
        assert!(store.get("feishu:ou_1").is_none());

        // 重新加载后仍是删除后的状态
        let again = ContactStore::new(path.clone());
        assert!(again.get("feishu:ou_1").is_none());
        assert!(store.delete("feishu:ou_1").is_err());
        cleanup(&path);
    }

    #[test]
    fn corrupt_file_is_quarantined_and_degrades() {
        let (_, path) = temp_store();
        std::fs::write(&path, "not json").unwrap();
        let store = ContactStore::new(path.clone());
        assert_eq!(store.len(), 0);
        // 原文件被移走，目录里应存在 .bad-* 副本
        let dir = path.parent().unwrap();
        let prefix = path.file_stem().unwrap().to_string_lossy().to_string();
        let has_bad = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(&format!("{prefix}.json.bad-"))
            });
        assert!(has_bad);
        cleanup(&path);
    }

    #[test]
    fn records_owner_only_once_and_keeps_users_separate() {
        let (store, path) = temp_store();
        assert!(store.record_owner("feishu", "ou_owner", "").unwrap());
        assert_eq!(
            store.owner("feishu").map(|o| o.id).as_deref(),
            Some("feishu:ou_owner")
        );
        assert_eq!(store.len(), 0, "主人不应计入普通用户");

        // 换一个人再来也覆盖不了已有主人
        assert!(!store.record_owner("feishu", "ou_other", "").unwrap());
        assert_eq!(
            store.owner("feishu").map(|o| o.id).as_deref(),
            Some("feishu:ou_owner")
        );

        // 重新加载后主人仍在
        let again = ContactStore::new(path.clone());
        assert_eq!(
            again.owner("feishu").map(|o| o.id).as_deref(),
            Some("feishu:ou_owner")
        );
        cleanup(&path);
    }

    #[test]
    fn owner_name_can_be_filled_later() {
        let (store, path) = temp_store();
        store.record_owner("qq", "U1", "").unwrap();
        assert_eq!(store.owner("qq").unwrap().name, "");

        assert!(!store.record_owner("qq", "U1", "小Q").unwrap());
        assert_eq!(store.owner("qq").unwrap().name, "小Q");
        cleanup(&path);
    }

    #[test]
    fn owner_id_is_reserved_for_owner_section() {
        let (store, path) = temp_store();
        store.record_owner("feishu", "ou_owner", "主人").unwrap();

        let err = store
            .record("feishu:ou_owner", "主人", "画像")
            .unwrap_err()
            .to_string();
        assert!(err.contains("渠道主人"));

        // 用户区已有的普通用户仍可正常更新
        store.record("feishu:ou_guest", "访客", "").unwrap();
        assert!(store.update("feishu:ou_guest", Some("访客2"), None).is_ok());
        cleanup(&path);
    }

    #[test]
    fn owner_matching_accepts_bare_and_prefixed_id() {
        let (store, path) = temp_store();
        store.record_owner("qq", "U1", "").unwrap();
        assert!(store.is_owner("qq", "U1"));
        assert!(store.is_owner("qq", "qq:U1"));
        assert!(store.is_owner("qq", " qq:U1 "));
        assert!(!store.is_owner("qq", "U2"));
        assert!(!store.is_owner("feishu", "U1"));
        assert_eq!(store.owner_open_id("qq").as_deref(), Some("U1"));
        cleanup(&path);
    }

    #[test]
    fn set_owner_replaces_and_persists() {
        let (store, path) = temp_store();
        store.record_owner("feishu", "ou_old", "").unwrap();
        assert_eq!(store.owner_open_id("feishu").as_deref(), Some("ou_old"));
        let legacy: OwnerContact =
            serde_json::from_str(r#"{"id":"feishu:ou_old","name":"主人"}"#).unwrap();
        assert_eq!(legacy.id, "feishu:ou_old");
        assert!(legacy.bot_id.is_none());
        assert!(serde_json::to_value(&legacy)
            .unwrap()
            .get("bot_id")
            .is_none());
        let previous: OwnerContact = serde_json::from_str(
            r#"{"id":"feishu:ou_old","name":"主人","attachment_recipient_confirmed":true}"#,
        )
        .unwrap();
        assert_eq!(legacy, previous);
        let owner = store.set_owner("feishu", "ou_new", "新主人").unwrap();
        assert_eq!(owner.id, "feishu:ou_new");
        assert_eq!(
            store.owner("feishu").map(|o| o.id).as_deref(),
            Some("feishu:ou_new")
        );

        let again = ContactStore::new(path.clone());
        assert_eq!(again.owner("feishu").unwrap().name, "新主人");
        assert_eq!(again.owner_open_id("feishu").as_deref(), Some("ou_new"));
        cleanup(&path);
    }

    #[test]
    fn writing_users_keeps_owners() {
        let (store, path) = temp_store();
        store.record_owner("feishu", "ou_owner", "").unwrap();
        store.record("feishu:ou_1", "张三", "").unwrap();

        let again = ContactStore::new(path.clone());
        assert_eq!(
            again.owner("feishu").map(|o| o.id).as_deref(),
            Some("feishu:ou_owner")
        );
        assert!(again.get("feishu:ou_1").is_some());
        cleanup(&path);
    }
}
