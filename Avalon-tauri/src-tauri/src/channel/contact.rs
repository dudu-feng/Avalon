// 渠道通讯录
//
// 按渠道独立保存用户与会话。每条记录只有三个字段：id、name、remark。
//   - users：主人（至多一位）与其他用户
//   - chats：私聊（主人私聊 / 其他私聊）与群聊
// 用户 id 是平台原始发言人 ID，会话 id 是平台原始 chat_id。
// 企业微信额外限定机器人范围，范围之外的历史数据归档保存、不参与查询。
//
// 存储为 data_root/channel/contacts.json，提交成功后才发布内存；读取异常时保全原件并暂停写入。
// 旧版（v1）文件不会被隔离或改写，等待数据维护模块先备份再转换。

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};

/// 名称最大长度（字符）
pub const NAME_MAX_CHARS: usize = 100;
/// 备注最大长度（字符）
pub const REMARK_MAX_CHARS: usize = 4000;
/// id 最大长度（字符）
pub const ID_MAX_CHARS: usize = 200;
/// 支持主人记录的渠道。按这个顺序稳定输出
pub const OWNER_CHANNELS: [&str; 3] = ["feishu", "qq", "wecom"];
/// 当前通讯录文件版本
pub const FILE_VERSION: u32 = 2;
/// 自动代称的平台后缀，用于区分平台真实名称恰好同形的情况
const PLATFORM_SUFFIX: &str = "（平台）";

/// 通讯录条目：只有 id、name、remark 三个字段
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Contact {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub remark: String,
}

/// 记录类型，也用于模型工具与桌面界面的 kind 参数
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContactKind {
    User,
    Private,
    Group,
}

impl ContactKind {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim() {
            "user" => Ok(Self::User),
            "private" => Ok(Self::Private),
            "group" => Ok(Self::Group),
            other => Err(anyhow!(
                "未知类型（{other}），只支持 user / private / group"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Private => "private",
            Self::Group => "group",
        }
    }

    fn auto_label(self) -> &'static str {
        match self {
            Self::User => "用户",
            Self::Private => "私聊",
            Self::Group => "群聊",
        }
    }
}

/// 入站会话类型。无法判断时保持 Unknown，不推定为私聊。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncomingChatKind {
    Private,
    Group,
    Unknown,
}

/// 把平台 chat_type 映射到统一类型。缺失或未知值返回 Unknown。
pub fn incoming_chat_kind(channel: &str, chat_type: Option<&str>) -> IncomingChatKind {
    match (channel.trim(), chat_type.map(str::trim)) {
        ("feishu", Some("p2p")) | ("qq", Some("c2c")) | ("wecom", Some("single")) => {
            IncomingChatKind::Private
        }
        (_, Some("group")) => IncomingChatKind::Group,
        _ => IncomingChatKind::Unknown,
    }
}

/// 入站消息里可用于自动登记的可靠字段。缺失项不会从其他字段猜测。
#[derive(Debug, Clone, Copy)]
pub struct IncomingContact<'a> {
    pub channel: &'a str,
    /// 仅企业微信使用；调用方必须传入当前连接机器人的 bot_id
    pub bot_id: Option<&'a str>,
    pub chat_kind: IncomingChatKind,
    pub chat_id: Option<&'a str>,
    pub sender_id: Option<&'a str>,
    pub user_name: Option<&'a str>,
    pub chat_name: Option<&'a str>,
}

/// 用户区：主人至多一位，其他用户按登记顺序保存
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct UserSection {
    pub owner: Option<Contact>,
    pub others: Vec<Contact>,
}

/// 私聊区：主人私聊至多一条，其他私聊按登记顺序保存
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PrivateSection {
    pub owner: Option<Contact>,
    pub others: Vec<Contact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ChatSection {
    pub private: PrivateSection,
    pub groups: Vec<Contact>,
}

/// 一个渠道范围内的完整通讯录
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ChannelContacts {
    pub users: UserSection,
    pub chats: ChatSection,
}

impl ChannelContacts {
    pub fn is_empty(&self) -> bool {
        self.users.owner.is_none()
            && self.users.others.is_empty()
            && self.chats.private.owner.is_none()
            && self.chats.private.others.is_empty()
            && self.chats.groups.is_empty()
    }
}

/// 企业微信渠道：当前机器人范围 + 更换机器人后归档的旧范围
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
struct WecomContacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bot_id: Option<String>,
    #[serde(flatten)]
    scope: ChannelContacts,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    archived: BTreeMap<String, ChannelContacts>,
}

/// 落盘文件结构
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ContactFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    feishu: ChannelContacts,
    #[serde(default)]
    qq: ChannelContacts,
    #[serde(default)]
    wecom: WecomContacts,
}

fn default_version() -> u32 {
    FILE_VERSION
}

impl Default for ContactFile {
    fn default() -> Self {
        Self {
            version: FILE_VERSION,
            feishu: ChannelContacts::default(),
            qq: ChannelContacts::default(),
            wecom: WecomContacts::default(),
        }
    }
}

/// 内存中的完整通讯录
#[derive(Clone, Default)]
struct ContactData {
    feishu: ChannelContacts,
    qq: ChannelContacts,
    wecom: WecomContacts,
    recovery_required: bool,
    /// 旧版文件等待数据维护转换；不隔离、不改写
    legacy_version: Option<u32>,
}

impl PartialEq for ContactData {
    fn eq(&self, other: &Self) -> bool {
        self.feishu == other.feishu && self.qq == other.qq && self.wecom == other.wecom
    }
}

/// 设置页可显示待恢复状态及需要修复的主文件位置。
#[derive(Debug, Serialize)]
pub struct ContactStatus {
    pub recovery_required: bool,
    pub file_path: String,
    /// 旧版通讯录版本，等待数据维护转换
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legacy_version: Option<u32>,
}

/// 单个渠道的通讯录视图（桌面管理界面用）
#[derive(Serialize)]
pub struct ChannelView {
    pub channel: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    pub bound: bool,
    pub owner_user: Option<Contact>,
    pub owner_private: Option<Contact>,
    pub users: Vec<Contact>,
    pub private_chats: Vec<Contact>,
    pub groups: Vec<Contact>,
    pub status: ContactStatus,
}

/// 同一时间点的一致的通讯录快照，用于组装消息来源名称。
#[derive(Clone, Default)]
pub struct ContactNames {
    data: ContactData,
}

impl ContactNames {
    /// 按消息原渠道（及企微机器人范围）解析会话名称与发言人名称。
    pub fn resolve(
        &self,
        channel: &str,
        bot_id: Option<&str>,
        chat_type: Option<&str>,
        chat_id: Option<&str>,
        sender_id: Option<&str>,
    ) -> (Option<String>, Option<String>) {
        // 消息缺失机器人身份时，不能套用桌面查询的当前范围。
        if channel.trim() == "wecom" && bot_id.is_none() {
            return (None, None);
        }
        let Some(scope) = read_scope(&self.data, channel, bot_id) else {
            return (None, None);
        };
        let sender = sender_id.and_then(|id| {
            scope
                .users
                .owner
                .as_ref()
                .filter(|o| o.id == id)
                .or_else(|| scope.users.others.iter().find(|u| u.id == id))
        });
        let is_owner = scope
            .users
            .owner
            .as_ref()
            .is_some_and(|o| Some(o.id.as_str()) == sender_id);
        let sender_name = sender.map(|c| c.name.clone());
        let chat_name = chat_id.and_then(|id| match incoming_chat_kind(channel, chat_type) {
            IncomingChatKind::Group => scope
                .chats
                .groups
                .iter()
                .find(|c| c.id == id)
                .map(|c| c.name.clone()),
            IncomingChatKind::Private => {
                if is_owner {
                    scope
                        .chats
                        .private
                        .owner
                        .as_ref()
                        .filter(|c| c.id == id)
                        .map(|c| c.name.clone())
                } else {
                    scope
                        .chats
                        .private
                        .others
                        .iter()
                        .find(|c| c.id == id)
                        .map(|c| c.name.clone())
                }
            }
            IncomingChatKind::Unknown => None,
        });
        (chat_name, sender_name)
    }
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
pub enum TestFailure {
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
                legacy_version: read_legacy_marker(&store.path),
                ..ContactData::default()
            }
        });
        store
    }

    /// 显式重读用户修复的主文件；不会选择备份，也不把缺失文件当作新空表。
    pub fn reload(&self) -> Result<()> {
        let mut data = self.lock();
        match self.load(false) {
            Ok(loaded) => {
                *data = loaded;
                Ok(())
            }
            Err(e) => {
                *data = ContactData {
                    recovery_required: true,
                    legacy_version: read_legacy_marker(&self.path),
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
        let value: serde_json::Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(_) => {
                if let Err(e) = self.quarantine(&bytes) {
                    log::warn!(target: "contact", "隔离通讯录失败，主文件已保留: {e:#}");
                }
                return Err(anyhow!("通讯录格式无效"));
            }
        };
        let legacy = detect_legacy_version(&value);
        if let Some(version) = legacy {
            // 旧版结构由数据维护负责转换，这里只读不写、不隔离。
            return Err(anyhow!(
                "通讯录仍是旧版结构（version={version}），请先在数据维护中转换并备份原件"
            ));
        }
        let parsed = (|| -> Result<ContactData> {
            let file: ContactFile = serde_json::from_value(value).context("通讯录格式无效")?;
            if file.version != FILE_VERSION {
                return Err(anyhow!("不支持的通讯录版本"));
            }
            let data = ContactData {
                feishu: file.feishu,
                qq: file.qq,
                wecom: file.wecom,
                recovery_required: false,
                legacy_version: None,
            };
            validate_snapshot(&data)?;
            Ok(data)
        })();
        if parsed.is_err() {
            // 先独占建立并同步原始字节的隔离副本，再移除主文件。
            if let Err(e) = self.quarantine(&bytes) {
                log::warn!(target: "contact", "隔离通讯录失败，主文件已保留: {e:#}");
            }
        }
        parsed
    }

    // ============ 读取 ============

    pub fn owner_contacts(
        &self,
        channel: &str,
        bot_id: Option<&str>,
    ) -> (Option<Contact>, Option<Contact>) {
        let data = self.lock();
        match read_scope(&data, channel, bot_id) {
            Some(scope) => (scope.users.owner.clone(), scope.chats.private.owner.clone()),
            None => (None, None),
        }
    }

    /// 当前渠道主人用户的原始平台 ID（企业微信取当前保存的机器人范围）。
    pub fn owner_open_id(&self, channel: &str) -> Option<String> {
        let data = self.lock();
        match read_scope(&data, channel, None) {
            Some(scope) => scope.users.owner.as_ref().map(|o| o.id.clone()),
            None => None,
        }
    }

    pub fn is_owner(&self, channel: &str, raw: &str) -> bool {
        let channel = channel.trim();
        if channel == "wecom" {
            return false;
        }
        let Some(raw) = raw_sender_id(channel, raw.trim()) else {
            return false;
        };
        let data = self.lock();
        read_scope(&data, channel, None)
            .and_then(|scope| scope.users.owner.as_ref())
            .is_some_and(|o| o.id == raw)
    }

    /// 企业微信主人必须同时匹配机器人范围和平台用户 ID。
    pub fn is_wecom_owner(&self, bot_id: &str, user_id: &str) -> bool {
        self.wecom_sender_is_owner(bot_id, user_id) == Some(true)
    }

    /// 一次加锁区分未绑定（包括恢复状态）、已绑定的其他成员和主人。
    pub(crate) fn wecom_sender_is_owner(&self, bot_id: &str, user_id: &str) -> Option<bool> {
        if !valid_platform_id(user_id) {
            return None;
        }
        let data = self.lock();
        if data.recovery_required || data.wecom.bot_id.as_deref() != Some(bot_id) {
            return None;
        }
        let owner = data.wecom.scope.users.owner.as_ref()?;
        Some(owner.id == user_id)
    }

    pub(crate) fn wecom_owner_user_id(&self, bot: &str) -> Option<String> {
        let data = self.lock();
        if data.recovery_required || data.wecom.bot_id.as_deref() != Some(bot) {
            return None;
        }
        data.wecom.scope.users.owner.as_ref().map(|o| o.id.clone())
    }

    /// 当前企业微信机器人范围（仅用于测试夹具）。
    #[cfg(test)]
    pub fn current_wecom_bot(&self) -> Option<String> {
        self.lock().wecom.bot_id.clone()
    }

    /// 查找某渠道范围内指定类型和原始 ID 的记录。用户和私聊分别查找。
    pub fn find(
        &self,
        channel: &str,
        bot_id: Option<&str>,
        kind: ContactKind,
        id: &str,
    ) -> Option<Contact> {
        let data = self.lock();
        let scope = read_scope(&data, channel, bot_id)?;
        find_record(scope, kind, id).map(|(_, record)| record.clone())
    }

    /// 返回渠道范围的快照，供模型查询与桌面视图使用。
    pub fn snapshot(&self, channel: &str, bot_id: Option<&str>) -> Option<ChannelContacts> {
        read_scope(&self.lock(), channel, bot_id).cloned()
    }

    /// 获取当前通讯录快照，用于组装消息来源行中的名称。
    pub fn names(&self) -> ContactNames {
        ContactNames {
            data: self.lock().clone(),
        }
    }

    pub fn view(&self, channel: &str, bot_id: Option<&str>) -> ChannelView {
        let data = self.lock();
        let status = ContactStatus {
            recovery_required: data.recovery_required,
            file_path: self.path.to_string_lossy().into_owned(),
            legacy_version: data.legacy_version,
        };
        let scope = read_scope(&data, channel, bot_id);
        ChannelView {
            channel: channel.trim().to_string(),
            bot_id: if channel.trim() == "wecom" {
                bot_id
                    .map(str::to_owned)
                    .or_else(|| data.wecom.bot_id.clone())
            } else {
                None
            },
            bound: scope.is_some_and(|s| s.users.owner.is_some()),
            owner_user: scope.and_then(|s| s.users.owner.clone()),
            owner_private: scope.and_then(|s| s.chats.private.owner.clone()),
            users: scope.map(|s| s.users.others.clone()).unwrap_or_default(),
            private_chats: scope
                .map(|s| s.chats.private.others.clone())
                .unwrap_or_default(),
            groups: scope.map(|s| s.chats.groups.clone()).unwrap_or_default(),
            status,
        }
    }

    // ============ 写入：自动登记 ============

    /// 按本机当天日期登记一条已接收消息中的用户与会话。
    pub fn register_message(&self, msg: IncomingContact<'_>) -> Result<bool> {
        let today = local_today();
        self.register_message_at(msg, &today)
    }

    /// 与 [`Self::register_message`] 相同，日期由调用方给出（测试与迁移使用）。
    pub fn register_message_at(&self, msg: IncomingContact<'_>, today: &str) -> Result<bool> {
        let channel = validate_channel(msg.channel)?;
        let bot_id = wecom_bot(msg.bot_id)?;
        if channel == "wecom" && bot_id.is_none() {
            return Err(anyhow!("企业微信登记缺少机器人范围"));
        }
        let sender = msg
            .sender_id
            .map(str::trim)
            .filter(|id| valid_platform_id(id) && id.chars().count() <= ID_MAX_CHARS);
        let chat = msg
            .chat_id
            .map(str::trim)
            .filter(|id| valid_platform_id(id) && id.chars().count() <= ID_MAX_CHARS);
        if sender.is_none() && (chat.is_none() || msg.chat_kind == IncomingChatKind::Unknown) {
            return Ok(false);
        }

        let mut data = self.lock();
        ensure_ready(&data)?;
        let original = data.clone();
        let mut candidate = data.clone();
        let scope = write_scope(&mut candidate, &channel, bot_id.as_deref())?;
        if let Some(sender) = sender {
            register_user(scope, sender, platform_name(msg.user_name), today);
        }
        if msg.chat_kind != IncomingChatKind::Unknown {
            if let Some(chat) = chat {
                let sender_is_owner =
                    sender.is_some_and(|s| scope.users.owner.as_ref().is_some_and(|o| o.id == s));
                register_chat(
                    scope,
                    msg.chat_kind,
                    chat,
                    sender_is_owner,
                    platform_name(msg.chat_name),
                    today,
                );
            }
        }
        if candidate == original {
            return Ok(false);
        }
        self.commit(&mut data, candidate)?;
        Ok(true)
    }

    // ============ 写入：主人绑定 ============

    /// 配对成功后的唯一绑定入口：在同一次保存中写入主人用户与主人私聊。
    ///
    /// 不删除、不搬移已有普通记录；目标已在普通记录或已有其他主人时拒绝。
    pub fn bind_owner(
        &self,
        channel: &str,
        bot_id: Option<&str>,
        user_id: &str,
        private_chat_id: &str,
        user_name: Option<&str>,
        chat_name: Option<&str>,
    ) -> Result<()> {
        let channel = validate_channel(channel)?;
        let bot_id = wecom_bot(bot_id)?;
        if channel == "wecom" && bot_id.is_none() {
            return Err(anyhow!("企业微信绑定缺少机器人范围"));
        }
        let user_id = validate_bind_id(&channel, user_id, ContactKind::User)?;
        let chat_id = validate_bind_id(&channel, private_chat_id, ContactKind::Private)?;
        let today = local_today();
        let mut data = self.lock();
        ensure_ready(&data)?;
        let mut candidate = data.clone();
        let scope = write_scope(&mut candidate, &channel, bot_id.as_deref())?;
        if let Some(owner) = scope.users.owner.as_ref() {
            if owner.id == user_id {
                return Ok(());
            }
            return Err(anyhow!("该渠道已有主人，请先在桌面解绑"));
        }
        if scope.users.others.iter().any(|u| u.id == user_id) {
            return Err(anyhow!("该账号已在普通用户中登记，不能直接绑定为主人"));
        }
        if scope.chats.private.others.iter().any(|c| c.id == chat_id) {
            return Err(anyhow!("该私聊已在普通私聊中登记，不能直接绑定为主人私聊"));
        }
        let user = Contact {
            id: user_id.clone(),
            name: platform_name(user_name)
                .unwrap_or_else(|| next_auto_name(scope, ContactKind::User, &today)),
            remark: String::new(),
        };
        let chat = Contact {
            id: chat_id.clone(),
            name: platform_name(chat_name)
                .unwrap_or_else(|| next_auto_name(scope, ContactKind::Private, &today)),
            remark: String::new(),
        };
        scope.users.owner = Some(user);
        scope.chats.private.owner = Some(chat);
        self.commit(&mut data, candidate)
    }

    /// 解绑只删除主人用户与主人私聊，两处恢复为空；其他记录保持不变。
    pub fn unbind_owner(&self, channel: &str, bot_id: Option<&str>) -> Result<()> {
        let channel = validate_channel(channel)?;
        let bot_id = wecom_bot(bot_id)?;
        let mut data = self.lock();
        ensure_ready(&data)?;
        let Some(scope) = existing_scope_mut(&mut data, &channel, bot_id.as_deref()) else {
            return Ok(());
        };
        if scope.users.owner.is_none() && scope.chats.private.owner.is_none() {
            return Ok(());
        }
        let mut candidate = data.clone();
        if let Some(scope) = existing_scope_mut(&mut candidate, &channel, bot_id.as_deref()) {
            scope.users.owner = None;
            scope.chats.private.owner = None;
        }
        self.commit(&mut data, candidate)
    }

    /// 旧配置一次性迁移：只写入主人用户，不猜测主人私聊。已有主人时返回 false。
    pub fn migrate_legacy_owner(&self, channel: &str, raw_id: &str, name: &str) -> Result<bool> {
        let channel = validate_channel(channel)?;
        if channel == "wecom" {
            return Err(anyhow!("企微主人必须通过桌面配对绑定"));
        }
        let raw = raw_sender_id(&channel, raw_id.trim())
            .ok_or_else(|| anyhow!("主人 id 与渠道不匹配"))?
            .to_string();
        if channel == "feishu" && !valid_feishu_id(&raw, "ou_") {
            return Err(anyhow!("飞书主人必须是 ou_ 开头的用户 ID"));
        }
        if raw.chars().count() > ID_MAX_CHARS {
            return Err(anyhow!("id 过长（上限 {ID_MAX_CHARS} 字符）"));
        }
        let today = local_today();
        let mut data = self.lock();
        ensure_ready(&data)?;
        let mut candidate = data.clone();
        let scope = write_scope(&mut candidate, &channel, None)?;
        if scope.users.owner.is_some() {
            return Ok(false);
        }
        let name = platform_name(Some(name))
            .unwrap_or_else(|| next_auto_name(scope, ContactKind::User, &today));
        scope.users.owner = Some(Contact {
            id: raw,
            name,
            remark: String::new(),
        });
        self.commit(&mut data, candidate)?;
        Ok(true)
    }

    // ============ 写入：桌面与工具编辑 ============

    /// 修改已有记录的名称或备注。不可建档、改 ID、改类型或改绑定。
    pub fn update_contact(
        &self,
        channel: &str,
        bot_id: Option<&str>,
        kind: ContactKind,
        id: &str,
        name: Option<&str>,
        remark: Option<&str>,
    ) -> Result<Contact> {
        let channel = validate_channel(channel)?;
        let bot_id = wecom_bot(bot_id)?;
        let id = id.trim();
        if id.is_empty() {
            return Err(anyhow!("id 不能为空"));
        }
        if name.is_none() && remark.is_none() {
            return Err(anyhow!("name 与 remark 至少提供一个"));
        }
        let name = name.map(normalize_manual_name).transpose()?;
        let remark = remark.map(normalize_remark).transpose()?;
        let mut data = self.lock();
        ensure_ready(&data)?;
        let mut candidate = data.clone();
        let scope = existing_scope_mut(&mut candidate, &channel, bot_id.as_deref())
            .ok_or_else(|| anyhow!("当前渠道范围没有可修改的通讯录"))?;
        let (_, record) = find_record_mut(scope, kind, id)
            .ok_or_else(|| anyhow!("没有找到该记录（{} {id}）", kind.as_str()))?;
        if let Some(name) = name {
            record.name = name;
        }
        if let Some(remark) = remark {
            record.remark = remark;
        }
        let updated = record.clone();
        self.commit(&mut data, candidate)?;
        Ok(updated)
    }

    /// 桌面删除单条普通记录。主人与主人私聊只能通过渠道设置成对解绑。
    pub fn delete_contact(
        &self,
        channel: &str,
        bot_id: Option<&str>,
        kind: ContactKind,
        id: &str,
    ) -> Result<()> {
        let channel = validate_channel(channel)?;
        let bot_id = wecom_bot(bot_id)?;
        let id = id.trim();
        if id.is_empty() {
            return Err(anyhow!("id 不能为空"));
        }
        let mut data = self.lock();
        ensure_ready(&data)?;
        let mut candidate = data.clone();
        let scope = existing_scope_mut(&mut candidate, &channel, bot_id.as_deref())
            .ok_or_else(|| anyhow!("当前渠道范围没有可删除的通讯录"))?;
        let list = match kind {
            ContactKind::User => {
                if scope.users.owner.as_ref().is_some_and(|o| o.id == id) {
                    return Err(owner_delete_error());
                }
                &mut scope.users.others
            }
            ContactKind::Private => {
                if scope
                    .chats
                    .private
                    .owner
                    .as_ref()
                    .is_some_and(|o| o.id == id)
                {
                    return Err(owner_delete_error());
                }
                &mut scope.chats.private.others
            }
            ContactKind::Group => &mut scope.chats.groups,
        };
        let index = list
            .iter()
            .position(|r| r.id == id)
            .ok_or_else(|| anyhow!("没有找到该记录（{} {id}）", kind.as_str()))?;
        list.remove(index);
        self.commit(&mut data, candidate)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// 只读检查主文件是否为待转换的旧版结构。
    pub(crate) fn legacy_inspect(&self) -> migrate::LegacyInspect {
        migrate::inspect(&self.path)
    }

    /// 将旧版主文件转换为 v2 并原子替换；调用方负责先备份。
    /// 已是当前结构时返回 changed=false，不重写文件。
    pub(crate) fn convert_legacy(
        &self,
        fallback_bot: Option<&str>,
        original: &[u8],
    ) -> Result<migrate::Converted> {
        let mut data = self.lock();
        let bytes = std::fs::read(&self.path).context("读取通讯录主文件失败")?;
        if bytes != original {
            return Err(anyhow!("通讯录与备份原件不一致，已停止转换，请重新检查"));
        }
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).context("通讯录主文件无法解析")?;
        let Some(version) = detect_legacy_version(&value) else {
            // 已是当前结构：确认文件有效但不重写。
            let current = serde_json::from_value::<ContactFile>(value).context("通讯录格式无效")?;
            if current.version != FILE_VERSION {
                return Err(anyhow!("不支持的通讯录版本"));
            }
            return Ok(migrate::Converted { changed: false });
        };
        if version != 1 {
            return Err(anyhow!("不支持直接转换通讯录版本 {version}"));
        }
        let today = local_today();
        let (candidate, _) = migrate::convert_value(&value, &today, fallback_bot)?;
        let mut candidate = candidate;
        candidate.recovery_required = false;
        candidate.legacy_version = None;
        self.commit(&mut data, candidate)?;
        Ok(migrate::Converted { changed: true })
    }

    fn lock(&self) -> MutexGuard<'_, ContactData> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn commit(&self, current: &mut ContactData, candidate: ContactData) -> Result<()> {
        validate_snapshot(&candidate)?;
        let content = serialize(&candidate)?;
        self.write_locked(&content, &candidate)?;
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

    /// 先按候选数据校验并序列化，再写临时文件原子替换。
    fn write_locked(&self, content: &[u8], candidate: &ContactData) -> Result<()> {
        validate_snapshot(candidate)?;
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
            file.write_all(content).context("写入通讯录临时文件失败")?;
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
        std::fs::remove_file(&self.path).context("移除已保全的损坏主文件失败")
    }
}

fn serialize(data: &ContactData) -> Result<Vec<u8>> {
    serde_json::to_vec_pretty(&ContactFile {
        version: FILE_VERSION,
        feishu: data.feishu.clone(),
        qq: data.qq.clone(),
        wecom: data.wecom.clone(),
    })
    .context("序列化通讯录失败")
}

fn ensure_ready(data: &ContactData) -> Result<()> {
    if data.recovery_required {
        return Err(anyhow!(
            "通讯录待恢复，已暂停主人绑定和写入；请修复主文件后在设置中重新读取"
        ));
    }
    Ok(())
}

fn detect_legacy_version(value: &serde_json::Value) -> Option<u32> {
    let object = value.as_object()?;
    let version = object.get("version").and_then(serde_json::Value::as_u64);
    if version.is_some_and(|v| v == FILE_VERSION as u64) {
        return None;
    }
    // v1 顶层有 owners/users；也没有按渠道划分的 users/chats 结构。
    let legacy_shape = object.contains_key("owners") || object.contains_key("users");
    if legacy_shape {
        return Some(version.unwrap_or(1).try_into().unwrap_or(1));
    }
    match version {
        Some(v) if v != FILE_VERSION as u64 => Some(v.try_into().unwrap_or(0)),
        _ => None,
    }
}

/// 读取主文件时识别旧版结构，仅用于界面提示；不改写文件。
fn read_legacy_marker(path: &Path) -> Option<u32> {
    let bytes = std::fs::read(path).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    detect_legacy_version(&value)
}

fn validate_channel(channel: &str) -> Result<String> {
    let channel = channel.trim();
    if !OWNER_CHANNELS.contains(&channel) {
        return Err(anyhow!("未知渠道（{channel}），只支持 feishu / qq / wecom"));
    }
    Ok(channel.to_string())
}

fn wecom_bot(bot_id: Option<&str>) -> Result<Option<String>> {
    match bot_id.map(str::trim) {
        Some(bot) if !bot.is_empty() => {
            if bot.chars().any(char::is_control) || bot.chars().any(char::is_whitespace) {
                return Err(anyhow!("企微机器人范围无效"));
            }
            Ok(Some(bot.to_string()))
        }
        Some(_) => Err(anyhow!("企微机器人范围无效")),
        None => Ok(None),
    }
}

/// 读取范围：
/// - 飞书、QQ 忽略 bot 参数
/// - 企业微信必须显式给出 bot；未给出时仅桌面读取当前保存的范围
fn read_scope<'a>(
    data: &'a ContactData,
    channel: &str,
    bot_id: Option<&str>,
) -> Option<&'a ChannelContacts> {
    match channel.trim() {
        "feishu" => Some(&data.feishu),
        "qq" => Some(&data.qq),
        "wecom" => {
            let active = data.wecom.bot_id.as_deref()?;
            match bot_id {
                Some(bot) if bot == active => Some(&data.wecom.scope),
                Some(_) => None,
                None => Some(&data.wecom.scope),
            }
        }
        _ => None,
    }
}

/// 写范围：企业微信遇到新的机器人范围时归档旧范围并开启新范围，不覆盖旧数据。
fn write_scope<'a>(
    data: &'a mut ContactData,
    channel: &str,
    bot_id: Option<&str>,
) -> Result<&'a mut ChannelContacts> {
    match channel {
        "feishu" => Ok(&mut data.feishu),
        "qq" => Ok(&mut data.qq),
        "wecom" => {
            let bot = bot_id.ok_or_else(|| anyhow!("企业微信缺少机器人范围"))?;
            if data.wecom.bot_id.as_deref() != Some(bot) {
                let previous_bot = data.wecom.bot_id.clone();
                let previous = std::mem::take(&mut data.wecom.scope);
                if let Some(previous_bot) = previous_bot {
                    if !previous.is_empty() {
                        data.wecom.archived.insert(previous_bot, previous);
                    }
                }
                data.wecom.bot_id = Some(bot.to_string());
            }
            Ok(&mut data.wecom.scope)
        }
        _ => Err(anyhow!("未知渠道")),
    }
}

/// 已有范围：不做机器人切换或归档，仅当范围匹配时返回。
fn existing_scope_mut<'a>(
    data: &'a mut ContactData,
    channel: &str,
    bot_id: Option<&str>,
) -> Option<&'a mut ChannelContacts> {
    match channel {
        "feishu" => Some(&mut data.feishu),
        "qq" => Some(&mut data.qq),
        "wecom" => {
            let matches = match (data.wecom.bot_id.as_deref(), bot_id) {
                (Some(active), Some(bot)) => active == bot,
                (Some(_), None) => true,
                _ => false,
            };
            if matches {
                Some(&mut data.wecom.scope)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn find_record<'a>(
    scope: &'a ChannelContacts,
    kind: ContactKind,
    id: &str,
) -> Option<(bool, &'a Contact)> {
    match kind {
        ContactKind::User => scope
            .users
            .owner
            .as_ref()
            .filter(|r| r.id == id)
            .map(|r| (true, r))
            .or_else(|| {
                scope
                    .users
                    .others
                    .iter()
                    .find(|r| r.id == id)
                    .map(|r| (false, r))
            }),
        ContactKind::Private => scope
            .chats
            .private
            .owner
            .as_ref()
            .filter(|r| r.id == id)
            .map(|r| (true, r))
            .or_else(|| {
                scope
                    .chats
                    .private
                    .others
                    .iter()
                    .find(|r| r.id == id)
                    .map(|r| (false, r))
            }),
        ContactKind::Group => scope
            .chats
            .groups
            .iter()
            .find(|r| r.id == id)
            .map(|r| (false, r)),
    }
}

fn find_record_mut<'a>(
    scope: &'a mut ChannelContacts,
    kind: ContactKind,
    id: &str,
) -> Option<(bool, &'a mut Contact)> {
    match kind {
        ContactKind::User => scope
            .users
            .owner
            .as_mut()
            .filter(|r| r.id == id)
            .map(|r| (true, r))
            .or_else(|| {
                scope
                    .users
                    .others
                    .iter_mut()
                    .find(|r| r.id == id)
                    .map(|r| (false, r))
            }),
        ContactKind::Private => scope
            .chats
            .private
            .owner
            .as_mut()
            .filter(|r| r.id == id)
            .map(|r| (true, r))
            .or_else(|| {
                scope
                    .chats
                    .private
                    .others
                    .iter_mut()
                    .find(|r| r.id == id)
                    .map(|r| (false, r))
            }),
        ContactKind::Group => scope
            .chats
            .groups
            .iter_mut()
            .find(|r| r.id == id)
            .map(|r| (false, r)),
    }
}

fn owner_delete_error() -> anyhow::Error {
    anyhow!("主人与主人私聊只能在对应渠道设置中解绑")
}

/// 统计同范围、同类型、同日期的自动代称序号，返回下一个名称。
fn next_auto_name(scope: &ChannelContacts, kind: ContactKind, date: &str) -> String {
    let label = kind.auto_label();
    let prefix = format!("{label}-{date}-");
    let mut max = 0u32;
    let mut visit = |record: &Contact| {
        if let Some(rest) = record.name.strip_prefix(&prefix) {
            if is_sequence(rest) {
                if let Ok(value) = rest.parse::<u32>() {
                    max = max.max(value);
                }
            }
        }
    };
    match kind {
        ContactKind::User => {
            if let Some(owner) = &scope.users.owner {
                visit(owner);
            }
            for record in &scope.users.others {
                visit(record);
            }
        }
        ContactKind::Private => {
            if let Some(owner) = &scope.chats.private.owner {
                visit(owner);
            }
            for record in &scope.chats.private.others {
                visit(record);
            }
        }
        ContactKind::Group => {
            for record in &scope.chats.groups {
                visit(record);
            }
        }
    }
    format!("{label}-{date}-{:02}", max + 1)
}

fn is_sequence(rest: &str) -> bool {
    rest.len() >= 2
        && rest.bytes().all(|b| b.is_ascii_digit())
        && (rest.len() == 2 || !rest.starts_with('0'))
}

/// 判断名称是否为系统保留的自动代称格式 `类型-YYYYMMDD-序号`。
pub fn is_reserved_auto_name(name: &str) -> bool {
    let Some((kind, rest)) = name.split_once('-') else {
        return false;
    };
    if !matches!(kind, "用户" | "私聊" | "群聊") {
        return false;
    }
    let Some((date, seq)) = rest.split_once('-') else {
        return false;
    };
    date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) && is_sequence(seq)
}

/// 平台提供的名称：清理后可用才返回；与自动代称同形时加「（平台）」区分。
fn platform_name(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        return None;
    }
    let limit = if is_reserved_auto_name(&cleaned) {
        NAME_MAX_CHARS.saturating_sub(PLATFORM_SUFFIX.chars().count())
    } else {
        NAME_MAX_CHARS
    };
    let mut name: String = cleaned.chars().take(limit).collect();
    if is_reserved_auto_name(&name) {
        name.push_str(PLATFORM_SUFFIX);
    }
    Some(name)
}

fn normalize_manual_name(raw: &str) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(anyhow!("name 不能为空"));
    }
    if name.chars().any(char::is_control) {
        return Err(anyhow!("name 不能包含换行或控制字符"));
    }
    if name.chars().count() > NAME_MAX_CHARS {
        return Err(anyhow!("name 过长（上限 {NAME_MAX_CHARS} 字符）"));
    }
    if is_reserved_auto_name(name) {
        return Err(anyhow!(
            "name 不能使用系统自动代称格式（类型-YYYYMMDD-序号）"
        ));
    }
    Ok(name.to_string())
}

fn normalize_remark(raw: &str) -> Result<String> {
    let remark = raw.trim();
    if remark.chars().count() > REMARK_MAX_CHARS {
        return Err(anyhow!("remark 过长（上限 {REMARK_MAX_CHARS} 字符）"));
    }
    Ok(remark.to_string())
}

fn valid_platform_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().count() <= ID_MAX_CHARS
        && !id.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn validate_bind_id(channel: &str, raw: &str, kind: ContactKind) -> Result<String> {
    let id = raw.trim();
    if !valid_platform_id(id) {
        return Err(anyhow!("id 无效"));
    }
    match (channel, kind) {
        ("feishu", ContactKind::User) if !valid_feishu_id(id, "ou_") => {
            return Err(anyhow!("飞书主人必须是 ou_ 开头的用户 ID"));
        }
        ("feishu", ContactKind::Private) if !valid_feishu_id(id, "oc_") => {
            return Err(anyhow!("飞书私聊会话必须是 oc_ 开头的会话 ID"));
        }
        _ => {}
    }
    Ok(id.to_string())
}

fn register_user(scope: &mut ChannelContacts, id: &str, platform: Option<String>, today: &str) {
    let is_owner = scope.users.owner.as_ref().is_some_and(|o| o.id == id);
    if is_owner {
        // 主人记录已在绑定时建立；后补的平台名称只替换占位或旧空值。
        if let Some(owner) = scope.users.owner.as_mut() {
            fill_platform_name(owner, platform);
        }
        return;
    }
    if let Some(existing) = scope.users.others.iter_mut().find(|u| u.id == id) {
        fill_platform_name(existing, platform);
        return;
    }
    let name = platform.unwrap_or_else(|| next_auto_name(scope, ContactKind::User, today));
    scope.users.others.push(Contact {
        id: id.to_string(),
        name,
        remark: String::new(),
    });
}

fn register_chat(
    scope: &mut ChannelContacts,
    kind: IncomingChatKind,
    id: &str,
    sender_is_owner: bool,
    platform: Option<String>,
    today: &str,
) {
    match kind {
        IncomingChatKind::Private => {
            if sender_is_owner {
                if let Some(owner) = scope.chats.private.owner.as_mut() {
                    if owner.id == id {
                        fill_platform_name(owner, platform);
                    }
                } else {
                    // 旧绑定缺少主人私聊时，由真实已绑定主人私聊补齐。
                    let name = platform
                        .unwrap_or_else(|| next_auto_name(scope, ContactKind::Private, today));
                    scope.chats.private.owner = Some(Contact {
                        id: id.to_string(),
                        name,
                        remark: String::new(),
                    });
                }
            } else if let Some(existing) =
                scope.chats.private.others.iter_mut().find(|c| c.id == id)
            {
                fill_platform_name(existing, platform);
            } else {
                let name =
                    platform.unwrap_or_else(|| next_auto_name(scope, ContactKind::Private, today));
                scope.chats.private.others.push(Contact {
                    id: id.to_string(),
                    name,
                    remark: String::new(),
                });
            }
        }
        IncomingChatKind::Group => {
            if let Some(existing) = scope.chats.groups.iter_mut().find(|c| c.id == id) {
                fill_platform_name(existing, platform);
            } else {
                let name =
                    platform.unwrap_or_else(|| next_auto_name(scope, ContactKind::Group, today));
                scope.chats.groups.push(Contact {
                    id: id.to_string(),
                    name,
                    remark: String::new(),
                });
            }
        }
        IncomingChatKind::Unknown => {}
    }
}

/// 平台补名只替换自动占位或旧空名，不覆盖人工或智能体修改过的名称和备注。
fn fill_platform_name(record: &mut Contact, platform: Option<String>) {
    let Some(platform) = platform else {
        return;
    };
    if record.name.trim().is_empty() || is_reserved_auto_name(&record.name) {
        record.name = platform;
    }
}

fn validate_snapshot(data: &ContactData) -> Result<()> {
    ensure_ready(data)?;
    validate_channel_contacts(&data.feishu)?;
    validate_channel_contacts(&data.qq)?;
    validate_wecom(&data.wecom)?;
    Ok(())
}

fn validate_channel_contacts(scope: &ChannelContacts) -> Result<()> {
    let mut user_ids = BTreeSet::new();
    for record in scope.users.owner.iter().chain(scope.users.others.iter()) {
        validate_record(record)?;
        if !user_ids.insert(&record.id) {
            return Err(anyhow!("通讯录用户存在重复 id"));
        }
    }
    if scope.chats.private.owner.is_some() && scope.users.owner.is_none() {
        return Err(anyhow!("主人私聊缺少对应的主人用户"));
    }
    let mut private_ids = BTreeSet::new();
    for record in scope
        .chats
        .private
        .owner
        .iter()
        .chain(scope.chats.private.others.iter())
    {
        validate_record(record)?;
        if !private_ids.insert(&record.id) {
            return Err(anyhow!("通讯录私聊存在重复 id"));
        }
    }
    let mut group_ids = BTreeSet::new();
    for record in &scope.chats.groups {
        validate_record(record)?;
        if !group_ids.insert(&record.id) {
            return Err(anyhow!("通讯录群聊存在重复 id"));
        }
    }
    Ok(())
}

fn validate_wecom(wecom: &WecomContacts) -> Result<()> {
    validate_channel_contacts(&wecom.scope)?;
    if wecom.bot_id.is_none() && !wecom.scope.is_empty() {
        return Err(anyhow!("企微通讯录缺少机器人范围"));
    }
    if let Some(bot) = &wecom.bot_id {
        if !valid_platform_id(bot) {
            return Err(anyhow!("企微机器人范围无效"));
        }
    }
    for (bot, scope) in &wecom.archived {
        if !valid_platform_id(bot) || wecom.bot_id.as_deref() == Some(bot.as_str()) {
            return Err(anyhow!("企微归档机器人范围无效"));
        }
        validate_channel_contacts(scope)?;
    }
    Ok(())
}

fn validate_record(record: &Contact) -> Result<()> {
    if !valid_platform_id(&record.id) || record.id.trim() != record.id {
        return Err(anyhow!("通讯录记录 id 无效"));
    }
    if record.name.trim().is_empty()
        || record.name.trim() != record.name
        || record.name.chars().count() > NAME_MAX_CHARS
        || record.name.chars().any(char::is_control)
    {
        return Err(anyhow!("通讯录记录名称无效"));
    }
    if record.remark.trim() != record.remark || record.remark.chars().count() > REMARK_MAX_CHARS {
        return Err(anyhow!("通讯录记录备注无效"));
    }
    Ok(())
}

fn local_today() -> String {
    chrono::Local::now().format("%Y%m%d").to_string()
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
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let bad_prefix = format!("{name}.bad-");
    let tmp_prefix = format!("{name}.tmp-");
    for entry in entries {
        let file_name = entry?.file_name();
        let file_name = file_name.to_string_lossy();
        if file_name.starts_with(&bad_prefix) || file_name.starts_with(&tmp_prefix) {
            return Ok(true);
        }
    }
    Ok(false)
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

/// 长度前缀保证机器人与用户组成的内部身份键不会因分隔符产生碰撞。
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

pub(crate) fn valid_feishu_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|s| {
        !s.is_empty()
            && s.len() <= 252
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    })
}

/// 仅测试夹具使用：直接设置渠道主人用户（不建立主人私聊），模拟重启前已有的绑定。
#[cfg(test)]
impl ContactStore {
    pub fn set_owner(&self, channel: &str, raw: &str, name: &str) -> Result<()> {
        let channel = validate_channel(channel)?;
        if channel == "wecom" {
            return Err(anyhow!("企微主人必须按机器人范围绑定"));
        }
        let raw = raw_sender_id(&channel, raw.trim())
            .filter(|id| valid_platform_id(id))
            .ok_or_else(|| anyhow!("主人 id 无效"))?
            .to_string();
        if channel == "feishu" && !valid_feishu_id(&raw, "ou_") {
            return Err(anyhow!("飞书主人必须是 ou_ 开头的用户 ID"));
        }
        let today = local_today();
        let mut data = self.lock();
        ensure_ready(&data)?;
        let mut candidate = data.clone();
        let scope = write_scope(&mut candidate, &channel, None)?;
        let name = platform_name(Some(name))
            .unwrap_or_else(|| next_auto_name(scope, ContactKind::User, &today));
        scope.users.owner = Some(Contact {
            id: raw,
            name,
            remark: String::new(),
        });
        scope.chats.private.owner = None;
        self.commit(&mut data, candidate)
    }

    pub fn record_owner(&self, channel: &str, raw: &str, name: &str) -> Result<bool> {
        if self.owner(channel).is_some() {
            return Ok(false);
        }
        self.set_owner(channel, raw, name)?;
        Ok(true)
    }

    pub fn bind_wecom_owner(&self, bot: &str, user: &str) -> Result<()> {
        self.bind_owner("wecom", Some(bot), user, user, None, None)
    }

    pub fn unbind_wecom_owner(&self) -> Result<()> {
        self.unbind_owner("wecom", self.current_wecom_bot().as_deref())
    }

    pub fn owner(&self, channel: &str) -> Option<Contact> {
        let data = self.lock();
        read_scope(&data, channel, None)?.users.owner.clone()
    }
}

mod migrate;
pub(crate) use migrate::LegacyInspect;

#[cfg(test)]
mod review6_a;
