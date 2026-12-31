//! 旧版（v1）通讯录到按渠道分区结构（v2）的无损转换。
//
// 数据维护流程负责先备份原件再调用这里。转换只做三件事：
// 去掉旧前缀、把 profile 迁入 remark、补全缺失的名称与默认字段；
// 旧主人保留为对应渠道主人用户，缺少主人私聊时不从普通用户或群聊猜测。

use super::*;

/// 旧版主人条目。
#[derive(Debug, Deserialize)]
struct LegacyOwner {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    bot_id: Option<String>,
}

/// 旧版普通用户条目。
#[derive(Debug, Deserialize)]
struct LegacyUser {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    profile: String,
}

#[derive(Debug, Deserialize)]
struct LegacyFile {
    #[serde(default = "legacy_version")]
    version: u32,
    #[serde(default)]
    owners: BTreeMap<String, LegacyOwner>,
    #[serde(default)]
    users: Vec<LegacyUser>,
}

fn legacy_version() -> u32 {
    1
}

/// 检查主文件后得到的转换状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LegacyInspect {
    Missing,
    Current,
    Legacy {
        version: u32,
        bytes: u64,
        records: usize,
    },
    Blocked(String),
}

/// 一次转换的结果。
#[derive(Debug, Clone, Copy)]
pub(crate) struct Converted {
    pub changed: bool,
}

/// 读取并检查通讯录主文件，不修改任何文件。
pub(crate) fn inspect(path: &Path) -> LegacyInspect {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return LegacyInspect::Missing,
        Err(_) => return LegacyInspect::Blocked("无法读取通讯录主文件".to_string()),
    };
    let value: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return LegacyInspect::Blocked("通讯录主文件无法解析".to_string()),
    };
    match detect_legacy_version(&value) {
        None => match parse_current(&value) {
            Ok(_) => LegacyInspect::Current,
            Err(e) => LegacyInspect::Blocked(format!("当前通讯录文件无效：{e}")),
        },
        Some(1) => match convert_value(&value, "20000101", None) {
            Ok((_, records)) => LegacyInspect::Legacy {
                version: 1,
                bytes: bytes.len() as u64,
                records,
            },
            Err(e) => LegacyInspect::Blocked(format!("旧版通讯录无法无损转换：{e}")),
        },
        Some(version) => LegacyInspect::Blocked(format!("不支持直接转换通讯录版本 {version}")),
    }
}

fn parse_current(value: &serde_json::Value) -> Result<ContactData> {
    let file: ContactFile = serde_json::from_value(value.clone()).context("通讯录格式无效")?;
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
}

/// 把旧 JSON 值转换成新的内存结构，返回（候选数据，转换记录数）。
pub(super) fn convert_value(
    value: &serde_json::Value,
    today: &str,
    fallback_bot: Option<&str>,
) -> Result<(ContactData, usize)> {
    let legacy: LegacyFile = serde_json::from_value(value.clone()).context("旧版通讯录格式无效")?;
    if legacy.version != 1 {
        return Err(anyhow!("不支持的旧版通讯录版本 {}", legacy.version));
    }
    for channel in legacy.owners.keys() {
        if !OWNER_CHANNELS.contains(&channel.as_str()) {
            return Err(anyhow!("旧版通讯录包含未知渠道主人"));
        }
    }

    let mut feishu = ChannelContacts::default();
    let mut qq = ChannelContacts::default();
    let mut groups: BTreeMap<String, ChannelContacts> = BTreeMap::new();
    let mut owners: BTreeMap<&str, (String, String)> = BTreeMap::new();

    // 先处理主人：非企微建立主人用户；企微确定活动机器人范围与主人用户。
    if let Some(owner) = legacy.owners.get("feishu") {
        if owner.bot_id.is_some() {
            return Err(anyhow!("旧版飞书主人字段无效"));
        }
        let raw = raw_sender_id("feishu", owner.id.trim())
            .ok_or_else(|| anyhow!("旧版飞书主人 id 无效"))?;
        let raw = validate_bind_id("feishu", raw, ContactKind::User)?;
        let name = migrate_name(&owner.name, ContactKind::User, &feishu, today);
        feishu.users.owner = Some(Contact {
            id: raw.clone(),
            name,
            remark: String::new(),
        });
        owners.insert("feishu", (raw, owner.id.clone()));
    }
    if let Some(owner) = legacy.owners.get("qq") {
        if owner.bot_id.is_some() {
            return Err(anyhow!("旧版 QQ 主人字段无效"));
        }
        let raw =
            raw_sender_id("qq", owner.id.trim()).ok_or_else(|| anyhow!("旧版 QQ 主人 id 无效"))?;
        let raw = validate_bind_id("qq", raw, ContactKind::User)?;
        let name = migrate_name(&owner.name, ContactKind::User, &qq, today);
        qq.users.owner = Some(Contact {
            id: raw.clone(),
            name,
            remark: String::new(),
        });
        owners.insert("qq", (raw, owner.id.clone()));
    }

    let wecom_owner = match legacy.owners.get("wecom") {
        Some(owner) => {
            let bot = owner
                .bot_id
                .as_deref()
                .map(str::trim)
                .filter(|b| !b.is_empty())
                .ok_or_else(|| anyhow!("旧版企业微信主人缺少机器人范围"))?;
            if !valid_platform_id(bot) {
                return Err(anyhow!("旧版企业微信主人机器人范围无效"));
            }
            let (id_bot, user) = parse_old_wecom_id(owner.id.trim())
                .ok_or_else(|| anyhow!("旧版企业微信主人身份无效"))?;
            if id_bot != bot {
                return Err(anyhow!("旧版企业微信主人与机器人范围不匹配"));
            }
            Some((bot.to_string(), user))
        }
        None => None,
    };
    let active_bot = wecom_owner
        .as_ref()
        .map(|(bot, _)| bot.clone())
        .or_else(|| {
            fallback_bot
                .map(str::trim)
                .filter(|bot| valid_platform_id(bot))
                .map(str::to_string)
        });
    if let Some((bot, _)) = &wecom_owner {
        let scope = groups.entry(bot.clone()).or_default();
        let name = migrate_name(
            &legacy.owners["wecom"].name,
            ContactKind::User,
            scope,
            today,
        );
        scope.users.owner = Some(Contact {
            id: wecom_owner.as_ref().unwrap().1.clone(),
            name,
            remark: String::new(),
        });
    }

    let mut records = usize::from(feishu.users.owner.is_some())
        + usize::from(qq.users.owner.is_some())
        + usize::from(wecom_owner.is_some());

    // 再按原顺序迁移普通用户。
    for user in &legacy.users {
        let id = user.id.trim();
        if id.starts_with("feishu:") {
            let raw = raw_sender_id("feishu", id).ok_or_else(|| anyhow!("旧版用户 ID 无效"))?;
            let raw = validate_bind_id("feishu", raw, ContactKind::User)?;
            if owners
                .get("feishu")
                .is_some_and(|(owner_raw, _)| owner_raw == &raw)
            {
                // 旧文件中与主人同 id 的隐藏资料不重复迁入；主人画像仍由灵魂模块维护。
                continue;
            }
            let name = migrate_name(&user.name, ContactKind::User, &feishu, today);
            feishu.users.others.push(Contact {
                id: raw,
                name,
                remark: migrate_remark(&user.profile)?,
            });
            records += 1;
        } else if id.starts_with("qq:") {
            let raw = raw_sender_id("qq", id).ok_or_else(|| anyhow!("旧版用户 ID 无效"))?;
            let raw = validate_bind_id("qq", raw, ContactKind::User)?;
            if owners
                .get("qq")
                .is_some_and(|(owner_raw, _)| owner_raw == &raw)
            {
                continue;
            }
            let name = migrate_name(&user.name, ContactKind::User, &qq, today);
            qq.users.others.push(Contact {
                id: raw,
                name,
                remark: migrate_remark(&user.profile)?,
            });
            records += 1;
        } else if id.starts_with("wecom:") {
            let (bot, raw) =
                parse_old_wecom_id(id).ok_or_else(|| anyhow!("旧版企业微信用户身份无效"))?;
            if wecom_owner
                .as_ref()
                .is_some_and(|(owner_bot, owner_user)| owner_bot == &bot && owner_user == &raw)
            {
                continue;
            }
            let scope = groups.entry(bot).or_default();
            let name = migrate_name(&user.name, ContactKind::User, scope, today);
            scope.users.others.push(Contact {
                id: raw,
                name,
                remark: migrate_remark(&user.profile)?,
            });
            records += 1;
        } else {
            return Err(anyhow!("旧版通讯录中存在无法识别渠道的用户 ID"));
        }
    }

    let wecom = match active_bot {
        Some(bot) => {
            let scope = groups.remove(&bot).unwrap_or_default();
            let archived = groups
                .into_iter()
                .filter(|(_, scope)| !scope.is_empty())
                .collect();
            WecomContacts {
                bot_id: Some(bot),
                scope,
                archived,
            }
        }
        None => WecomContacts {
            bot_id: None,
            scope: ChannelContacts::default(),
            archived: groups
                .into_iter()
                .filter(|(_, scope)| !scope.is_empty())
                .collect(),
        },
    };
    let data = ContactData {
        feishu,
        qq,
        wecom,
        recovery_required: false,
        legacy_version: None,
    };
    validate_snapshot(&data)?;
    Ok((data, records))
}

fn migrate_name(raw: &str, kind: ContactKind, scope: &ChannelContacts, today: &str) -> String {
    let name = raw.trim();
    if name.is_empty() {
        return next_auto_name(scope, kind, today);
    }
    if is_reserved_auto_name(name) {
        return format!("{name}（原名）");
    }
    name.to_string()
}

fn migrate_remark(profile: &str) -> Result<String> {
    let remark = profile.trim().to_string();
    if remark.chars().count() > REMARK_MAX_CHARS {
        return Err(anyhow!("旧版用户画像超过备注长度上限"));
    }
    Ok(remark)
}

/// 解析旧版 `wecom:{len}:{bot}:{user}`，校验长度前缀与原始组成。
fn parse_old_wecom_id(id: &str) -> Option<(String, String)> {
    let rest = id.strip_prefix("wecom:")?;
    let (len, rest) = rest.split_once(':')?;
    let len: usize = len.parse().ok()?;
    let bot = rest.get(..len)?.to_string();
    let remainder = rest.get(len..)?;
    let user = remainder.strip_prefix(':')?.to_string();
    if wecom_contact_id(&bot, &user).as_deref() != Some(id) {
        return None;
    }
    Some((bot, user))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_value() -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "owners": {
                "feishu": {"id": "feishu:ou_owner", "name": ""},
                "qq": {"id": "qq:U0", "name": "用户-20261230-01"},
                "wecom": {
                    "id": format!("wecom:{}:bot-a:u0", "bot-a".len()),
                    "name": "",
                    "bot_id": "bot-a"
                }
            },
            "users": [
                {"id": "feishu:ou_owner", "name": "旧隐藏主人", "profile": "不迁移"},
                {"id": "feishu:ou_1", "name": "小林", "profile": "负责校对"},
                {"id": "feishu:ou_2", "name": "", "profile": ""},
                {"id": "qq:U1", "name": "  小王  ", "profile": "QQ 备注"},
                {
                    "id": format!("wecom:{}:bot-a:u1", "bot-a".len()),
                    "name": "企微同事",
                    "profile": "企微备注"
                },
                {
                    "id": format!("wecom:{}:bot-old:u9", "bot-old".len()),
                    "name": "旧机器人用户",
                    "profile": ""
                }
            ]
        })
    }

    #[test]
    fn converts_legacy_owners_users_profiles_and_names() {
        let (data, records) = convert_value(&legacy_value(), "20270102", None).unwrap();
        assert_eq!(records, 8);
        assert_eq!(data.feishu.users.owner.as_ref().unwrap().id, "ou_owner");
        assert_eq!(
            data.feishu.users.owner.as_ref().unwrap().name,
            "用户-20270102-01"
        );
        assert!(data.feishu.chats.private.owner.is_none());
        assert_eq!(data.feishu.users.others.len(), 2);
        assert_eq!(data.feishu.users.others[0].id, "ou_1");
        assert_eq!(data.feishu.users.others[0].remark, "负责校对");
        assert_eq!(data.feishu.users.others[1].name, "用户-20270102-02");
        assert_eq!(data.qq.users.owner.as_ref().unwrap().id, "U0");
        // 迁移前原有的自动代称同形名称保留为原名，不被平台补名覆盖。
        assert_eq!(
            data.qq.users.owner.as_ref().unwrap().name,
            "用户-20261230-01（原名）"
        );
        assert_eq!(data.qq.users.others[0].name, "小王");
        assert_eq!(data.qq.users.others[0].remark, "QQ 备注");
        assert_eq!(data.wecom.bot_id.as_deref(), Some("bot-a"));
        assert_eq!(data.wecom.scope.users.owner.as_ref().unwrap().id, "u0");
        assert_eq!(data.wecom.scope.users.others[0].id, "u1");
        assert_eq!(data.wecom.scope.users.others[0].name, "企微同事");
        assert_eq!(data.wecom.archived["bot-old"].users.others[0].id, "u9");
    }

    #[test]
    fn empty_legacy_name_numbering_and_fallback_bot_are_scoped() {
        let value = serde_json::json!({
            "version": 1,
            "owners": {},
            "users": [
                {"id": format!("wecom:{}:bot-x:u1", "bot-x".len()), "name": "", "profile": ""},
                {"id": format!("wecom:{}:bot-y:u1", "bot-y".len()), "name": "", "profile": ""}
            ]
        });
        let (data, _) = convert_value(&value, "20270102", Some("bot-y")).unwrap();
        assert_eq!(data.wecom.bot_id.as_deref(), Some("bot-y"));
        assert_eq!(data.wecom.scope.users.others[0].id, "u1");
        assert_eq!(data.wecom.scope.users.others[0].name, "用户-20270102-01");
        assert_eq!(
            data.wecom.archived["bot-x"].users.others[0].name,
            "用户-20270102-01"
        );
    }

    #[test]
    fn rejects_unknown_channel_and_wecom_mismatch_without_guessing() {
        let unknown = serde_json::json!({
            "version": 1,
            "users": [{"id": "unknown:u1", "name": "x", "profile": ""}]
        });
        assert!(convert_value(&unknown, "20270102", None).is_err());
        let mismatch = serde_json::json!({
            "version": 1,
            "owners": {
                "wecom": {
                    "id": format!("wecom:{}:bot-a:u0", "bot-a".len()),
                    "name": "",
                    "bot_id": "bot-b"
                }
            }
        });
        assert!(convert_value(&mismatch, "20270102", None).is_err());
    }

    #[test]
    fn store_converts_atomically_once_and_rolls_back_on_write_failure() {
        let dir = std::env::temp_dir().join(format!(
            "avalon-contact-migrate-{:032x}",
            rand::random::<u128>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("contacts.json");
        let legacy = serde_json::to_vec_pretty(&legacy_value()).unwrap();
        std::fs::write(&path, &legacy).unwrap();
        let store = ContactStore::new(path.clone());
        assert_eq!(store.view("feishu", None).status.legacy_version, Some(1));
        assert!(store.view("feishu", None).status.recovery_required);
        assert!(store.owner_open_id("feishu").is_none());

        // 写失败不发布内存、不替换主文件。
        *store.failure.lock().unwrap() = Some(TestFailure::Rename);
        assert!(store.convert_legacy(Some("bot-a"), &legacy).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), legacy);
        assert_eq!(store.view("feishu", None).status.legacy_version, Some(1));
        *store.failure.lock().unwrap() = None;

        let converted = store.convert_legacy(Some("bot-a"), &legacy).unwrap();
        assert!(converted.changed);
        assert_eq!(store.owner_open_id("feishu").as_deref(), Some("ou_owner"));
        assert_eq!(
            store
                .find("feishu", None, ContactKind::User, "ou_1")
                .unwrap()
                .remark,
            "负责校对"
        );
        assert!(store.view("feishu", None).status.legacy_version.is_none());
        assert!(!store.view("feishu", None).status.recovery_required);
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["version"], 2);
        let once = std::fs::read(&path).unwrap();
        let again = store.convert_legacy(Some("bot-a"), &once).unwrap();
        assert!(!again.changed);
        assert_eq!(std::fs::read(&path).unwrap(), once);
        let _ = std::fs::remove_dir_all(dir);
    }
}
