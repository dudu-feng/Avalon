// 通讯录工具
//
// get_owner_contact / query_contacts / update_contact：仅主人可用，每次明确指定渠道。
// 企业微信由调用上下文限定当前机器人范围，旧机器人上下文不会匹配到新机器人。
// 普通消息由渠道自动登记，工具只查询和编辑已有记录，不能建档、改 ID/类型/绑定或删除。

use serde_json::Value;

use crate::channel::contact::{
    ChannelContacts, Contact, ContactKind, ContactStore, OWNER_CHANNELS,
};
use crate::session::MessageSource;

use super::ToolContext;

const PAGE_SIZE: usize = 20;
const EXCERPT_CHARS: usize = 60;

/// 取必填字符串参数并去空白
fn required_arg(args: &Value, key: &str) -> Result<String, String> {
    match args.get(key).and_then(Value::as_str).map(str::trim) {
        Some(value) if !value.is_empty() => Ok(value.to_string()),
        _ => Err(format!("参数错误: 缺少 {key}")),
    }
}

/// 取可选字符串参数并去空白；空串视为未提供
fn optional_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// 取可选文本参数，保留空串（用于清空备注）；类型错误直接报参数错误
fn optional_text<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(format!("参数错误: {key} 必须是字符串")),
    }
}

fn ensure_owner(ctx: &ToolContext) -> Result<(), String> {
    if ctx.is_owner {
        Ok(())
    } else {
        Err("权限不足: 通讯录工具只对主人开放".to_string())
    }
}

fn parse_channel(args: &Value) -> Result<String, String> {
    let channel = required_arg(args, "channel")?;
    if OWNER_CHANNELS.contains(&channel.as_str()) {
        Ok(channel)
    } else {
        Err(format!(
            "参数错误: 未知渠道（{channel}），只支持 feishu / qq / wecom"
        ))
    }
}

fn channel_label(channel: &str) -> &'static str {
    match channel {
        "feishu" => "飞书",
        "qq" => "QQ",
        "wecom" => "企业微信",
        _ => "未知渠道",
    }
}

/// 企业微信严格跟随当前调用来源的机器人范围；其他来源读取当前保存的活动范围。
fn tool_bot(ctx: &ToolContext) -> Option<String> {
    match ctx.recall_origin.as_ref() {
        Some(origin) if origin.source == MessageSource::Wecom => origin.bot_id.clone(),
        _ => None,
    }
}

fn parse_kind(args: &Value) -> Result<ContactKind, String> {
    let raw = required_arg(args, "kind")?;
    ContactKind::parse(&raw).map_err(|e| format!("参数错误: {e}"))
}

fn owner_label(kind: ContactKind, is_owner: bool) -> &'static str {
    match (kind, is_owner) {
        (ContactKind::User, true) => "主人用户",
        (ContactKind::User, false) => "普通用户",
        (ContactKind::Private, true) => "主人私聊",
        (ContactKind::Private, false) => "普通私聊",
        (ContactKind::Group, _) => "群聊",
    }
}

fn kind_label(kind: ContactKind) -> &'static str {
    match kind {
        ContactKind::User => "用户",
        ContactKind::Private => "私聊",
        ContactKind::Group => "群聊",
    }
}

fn excerpt(remark: &str) -> String {
    let flat = remark.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= EXCERPT_CHARS {
        return flat;
    }
    let mut short: String = flat.chars().take(EXCERPT_CHARS).collect();
    short.push('…');
    short
}

fn format_remark_full(remark: &str) -> String {
    if remark.trim().is_empty() {
        "无".to_string()
    } else {
        remark.to_string()
    }
}

fn format_exact(kind: ContactKind, is_owner: bool, contact: &Contact) -> String {
    format!(
        "{}：{}（{}）\n备注：{}",
        owner_label(kind, is_owner),
        contact.name,
        contact.id,
        format_remark_full(&contact.remark)
    )
}

fn format_list_line(kind: ContactKind, is_owner: bool, contact: &Contact) -> String {
    let remark = excerpt(&contact.remark);
    if remark.is_empty() {
        format!(
            "- [{}] {}（{}）",
            owner_label(kind, is_owner),
            contact.name,
            contact.id
        )
    } else {
        format!(
            "- [{}] {}（{}）：{}",
            owner_label(kind, is_owner),
            contact.name,
            contact.id,
            remark
        )
    }
}

fn records_of(scope: &ChannelContacts, kind: ContactKind) -> Vec<(Contact, bool)> {
    match kind {
        ContactKind::User => scope
            .users
            .owner
            .iter()
            .cloned()
            .map(|c| (c, true))
            .chain(scope.users.others.iter().cloned().map(|c| (c, false)))
            .collect(),
        ContactKind::Private => scope
            .chats
            .private
            .owner
            .iter()
            .cloned()
            .map(|c| (c, true))
            .chain(
                scope
                    .chats
                    .private
                    .others
                    .iter()
                    .cloned()
                    .map(|c| (c, false)),
            )
            .collect(),
        ContactKind::Group => scope
            .chats
            .groups
            .iter()
            .cloned()
            .map(|c| (c, false))
            .collect(),
    }
}

/// 查询指定渠道的主人用户与主人私聊
pub fn get_owner_contact(args: &Value, store: &ContactStore, ctx: &ToolContext) -> String {
    if let Err(e) = ensure_owner(ctx) {
        return e;
    }
    let channel = match parse_channel(args) {
        Ok(channel) => channel,
        Err(e) => return e,
    };
    let bot = tool_bot(ctx);
    let (owner_user, owner_private) = store.owner_contacts(&channel, bot.as_deref());
    let label = channel_label(&channel);
    if channel == "wecom" {
        let scope_available = store.snapshot(&channel, bot.as_deref()).is_some();
        if !scope_available {
            return "企业微信当前机器人范围没有可用的通讯录记录".to_string();
        }
    }
    let mut lines = vec![format!("渠道：{label}")];
    match owner_user {
        Some(contact) => {
            lines.push(format!("主人用户：{}（{}）", contact.name, contact.id));
            lines.push(format!(
                "主人用户备注：{}",
                format_remark_full(&contact.remark)
            ));
        }
        None => lines.push("主人用户：未绑定".to_string()),
    }
    match owner_private {
        Some(contact) => {
            lines.push(format!("主人私聊：{}（{}）", contact.name, contact.id));
            lines.push(format!(
                "主人私聊备注：{}",
                format_remark_full(&contact.remark)
            ));
        }
        None => lines.push("主人私聊：缺失（等待已绑定主人的真实私聊消息自动补齐）".to_string()),
    }
    lines.join("\n")
}

/// 查询通讯录：按 ID 精确读取、按关键词查找或分页浏览
pub fn query_contacts(args: &Value, store: &ContactStore, ctx: &ToolContext) -> String {
    if let Err(e) = ensure_owner(ctx) {
        return e;
    }
    let channel = match parse_channel(args) {
        Ok(channel) => channel,
        Err(e) => return e,
    };
    let kind = match parse_kind(args) {
        Ok(kind) => kind,
        Err(e) => return e,
    };
    let id = optional_arg(args, "id");
    let query = optional_arg(args, "query");
    if id.is_some() && query.is_some() {
        return "参数错误: id 与 query 只能提供一个".to_string();
    }
    let bot = tool_bot(ctx);
    let Some(scope) = store.snapshot(&channel, bot.as_deref()) else {
        return format!(
            "{}当前机器人范围没有可用的通讯录记录",
            channel_label(&channel)
        );
    };
    let records = records_of(&scope, kind);

    if let Some(id) = id {
        return match records.iter().find(|(contact, _)| contact.id == id) {
            Some((contact, is_owner)) => format_exact(kind, *is_owner, contact),
            None => format!(
                "{}没有找到该{}记录（{id}）",
                channel_label(&channel),
                kind_label(kind)
            ),
        };
    }

    let matched: Vec<(Contact, bool)> = match &query {
        Some(needle) => {
            let needle = needle.to_lowercase();
            records
                .into_iter()
                .filter(|(contact, _)| {
                    contact.name.to_lowercase().contains(&needle)
                        || contact.id.to_lowercase().contains(&needle)
                        || contact.remark.to_lowercase().contains(&needle)
                })
                .collect()
        }
        None => records,
    };
    if matched.is_empty() {
        return match query {
            Some(query) => format!(
                "{}没有匹配「{query}」的{}记录",
                channel_label(&channel),
                kind_label(kind)
            ),
            None => format!("{}暂无{}记录", channel_label(&channel), kind_label(kind)),
        };
    }

    let page = match args.get("page") {
        None | Some(Value::Null) => 1usize,
        Some(value) => match value.as_u64() {
            Some(page) if page >= 1 => page as usize,
            _ => return "参数错误: page 必须是不小于 1 的整数".to_string(),
        },
    };
    let total = matched.len();
    let total_pages = total.div_ceil(PAGE_SIZE);
    if page > total_pages {
        return format!("页码超出范围：共 {total} 条（{total_pages} 页），每页 {PAGE_SIZE} 条");
    }
    let start = (page - 1) * PAGE_SIZE;
    let end = (start + PAGE_SIZE).min(total);
    let mut lines = vec![format!(
        "{} · {}：共 {total} 条，第 {page}/{total_pages} 页",
        channel_label(&channel),
        kind_label(kind)
    )];
    for (contact, is_owner) in &matched[start..end] {
        lines.push(format_list_line(kind, *is_owner, contact));
    }
    // 提示重名候选，便于结合 ID 区分
    let mut duplicate_names = 0usize;
    for (index, (contact, _)) in matched.iter().enumerate() {
        let same = matched
            .iter()
            .enumerate()
            .filter(|(other_index, (other, _))| *other_index != index && other.name == contact.name)
            .count();
        if same > 0 && matched[..index].iter().all(|(c, _)| c.name != contact.name) {
            duplicate_names += 1;
        }
    }
    if duplicate_names > 0 {
        lines.push(format!(
            "提示：有 {duplicate_names} 组重名记录，请结合 ID 区分。"
        ));
    }
    lines.join("\n")
}

/// 按渠道、类型和原始 ID 局部更新名称或备注
pub fn update_contact(args: &Value, store: &ContactStore, ctx: &ToolContext) -> String {
    if let Err(e) = ensure_owner(ctx) {
        return e;
    }
    let channel = match parse_channel(args) {
        Ok(channel) => channel,
        Err(e) => return e,
    };
    let kind = match parse_kind(args) {
        Ok(kind) => kind,
        Err(e) => return e,
    };
    let id = match required_arg(args, "id") {
        Ok(id) => id,
        Err(e) => return e,
    };
    let name = match optional_text(args, "name") {
        Ok(name) => name,
        Err(e) => return e,
    };
    let remark = match optional_text(args, "remark") {
        Ok(remark) => remark,
        Err(e) => return e,
    };
    if name.is_none() && remark.is_none() {
        return "参数错误: name 与 remark 至少提供一个".to_string();
    }
    let bot = tool_bot(ctx);
    let updated = match store.update_contact(&channel, bot.as_deref(), kind, &id, name, remark) {
        Ok(contact) => contact,
        Err(e) => return format!("通讯录更新失败: {e}"),
    };
    let mut changed = Vec::new();
    if name.is_some() {
        changed.push("name");
    }
    if remark.is_some() {
        changed.push("remark");
    }
    format!(
        "已更新{}记录（{}），改动字段：{}\n名称：{}\n备注：{}",
        kind_label(kind),
        updated.id,
        changed.join("、"),
        updated.name,
        format_remark_full(&updated.remark)
    )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    use serde_json::json;

    use super::*;
    use crate::channel::contact::{IncomingChatKind, IncomingContact};
    use crate::session::{MessageOrigin, TrustLevel};

    fn temp_store() -> Arc<ContactStore> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "avalon-contact-tools-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Arc::new(ContactStore::new(dir.join("contacts.json")))
    }

    fn register(
        store: &ContactStore,
        channel: &str,
        kind: IncomingChatKind,
        chat: &str,
        user: &str,
        date: &str,
    ) {
        store
            .register_message_at(
                IncomingContact {
                    channel,
                    bot_id: if channel == "wecom" {
                        Some("bot_a")
                    } else {
                        None
                    },
                    chat_kind: kind,
                    chat_id: Some(chat),
                    sender_id: Some(user),
                    user_name: None,
                    chat_name: None,
                },
                date,
            )
            .unwrap();
    }

    fn owner_ctx() -> ToolContext {
        ToolContext::owner_desktop()
    }

    #[test]
    fn non_owner_cannot_query_or_update() {
        let store = temp_store();
        register(
            &store,
            "feishu",
            IncomingChatKind::Group,
            "oc_g",
            "ou_1",
            "20261230",
        );
        let mut ctx = owner_ctx();
        ctx.is_owner = false;
        let err = query_contacts(&json!({"channel":"feishu","kind":"group"}), &store, &ctx);
        assert!(err.contains("权限不足"));
        let err = update_contact(
            &json!({"channel":"feishu","kind":"group","id":"oc_g","name":"新名"}),
            &store,
            &ctx,
        );
        assert!(err.contains("权限不足"));
    }

    #[test]
    fn owner_contact_explains_missing_and_present_fields() {
        let store = temp_store();
        store
            .bind_owner(
                "feishu",
                None,
                "ou_owner",
                "oc_owner",
                Some("阿澈"),
                Some("项目沟通"),
            )
            .unwrap();
        let out = get_owner_contact(&json!({"channel":"feishu"}), &store, &owner_ctx());
        assert!(out.contains("主人用户：阿澈（ou_owner）"));
        assert!(out.contains("主人私聊：项目沟通（oc_owner）"));
        let out = get_owner_contact(&json!({"channel":"qq"}), &store, &owner_ctx());
        assert!(out.contains("主人用户：未绑定"));
        assert!(out.contains("主人私聊：缺失"));
        // 不跨渠道推断
        assert!(!out.contains("ou_owner"));
        let err = get_owner_contact(&json!({"channel":"unknown"}), &store, &owner_ctx());
        assert!(err.contains("参数错误"));
    }

    #[test]
    fn query_supports_exact_full_remark_search_and_owner_marker() {
        let store = temp_store();
        store
            .bind_owner(
                "feishu",
                None,
                "ou_owner",
                "oc_owner",
                Some("阿澈"),
                Some("项目沟通"),
            )
            .unwrap();
        register(
            &store,
            "feishu",
            IncomingChatKind::Private,
            "oc_owner",
            "ou_owner",
            "20261230",
        );
        register(
            &store,
            "feishu",
            IncomingChatKind::Private,
            "oc_p2",
            "ou_2",
            "20261230",
        );
        let long_remark = format!("负责手册校对 {}", "很长的备注".repeat(30));
        store
            .update_contact(
                "feishu",
                None,
                ContactKind::User,
                "ou_2",
                None,
                Some(&long_remark),
            )
            .unwrap();
        // 精确读取返回完整备注与主人标记
        let out = query_contacts(
            &json!({"channel":"feishu","kind":"user","id":"ou_2"}),
            &store,
            &owner_ctx(),
        );
        assert!(out.contains("[普通用户]") || out.contains("普通用户："));
        assert!(out.contains(&long_remark));
        let out = query_contacts(
            &json!({"channel":"feishu","kind":"user","id":"ou_owner"}),
            &store,
            &owner_ctx(),
        );
        assert!(out.contains("主人用户：阿澈（ou_owner）"));
        // 同一 ID 作为私聊分别管理
        let out = query_contacts(
            &json!({"channel":"feishu","kind":"private","id":"oc_owner"}),
            &store,
            &owner_ctx(),
        );
        assert!(out.contains("主人私聊：项目沟通（oc_owner）"));
        // 列表返回短摘录与分页信息
        let out = query_contacts(
            &json!({"channel":"feishu","kind":"user"}),
            &store,
            &owner_ctx(),
        );
        assert!(out.contains("共 2 条，第 1/1 页"));
        assert!(out.contains("[主人用户] 阿澈（ou_owner）"));
        assert!(out.contains("负责手册校对"));
        assert!(!out.contains(&long_remark));
        assert!(out.contains('…'));
        // 搜索匹配备注、名称、ID，不区分大小写
        let out = query_contacts(
            &json!({"channel":"feishu","kind":"user","query":"手册"}),
            &store,
            &owner_ctx(),
        );
        assert!(out.contains("ou_2"));
        let out = query_contacts(
            &json!({"channel":"feishu","kind":"user","query":"OU_OWNER"}),
            &store,
            &owner_ctx(),
        );
        assert!(out.contains("阿澈"));
        let out = query_contacts(
            &json!({"channel":"qq","kind":"user","query":"阿澈"}),
            &store,
            &owner_ctx(),
        );
        assert!(out.contains("没有匹配"));
        // 不存在的精确 ID
        let out = query_contacts(
            &json!({"channel":"feishu","kind":"user","id":"ou_missing"}),
            &store,
            &owner_ctx(),
        );
        assert!(out.contains("没有找到"));
    }

    #[test]
    fn query_paginates_twenty_per_page_and_reports_out_of_range() {
        let store = temp_store();
        for i in 0..25 {
            let id = format!("ou_{i:02}");
            register(
                &store,
                "qq",
                IncomingChatKind::Group,
                &format!("g{i}"),
                &id,
                "20261230",
            );
        }
        let page1 = query_contacts(
            &json!({"channel":"qq","kind":"group"}),
            &store,
            &owner_ctx(),
        );
        assert!(page1.contains("共 25 条，第 1/2 页"));
        assert_eq!(page1.lines().filter(|l| l.starts_with("- ")).count(), 20);
        let page2 = query_contacts(
            &json!({"channel":"qq","kind":"group","page":2}),
            &store,
            &owner_ctx(),
        );
        assert!(page2.contains("第 2/2 页"));
        assert_eq!(page2.lines().filter(|l| l.starts_with("- ")).count(), 5);
        let page3 = query_contacts(
            &json!({"channel":"qq","kind":"group","page":3}),
            &store,
            &owner_ctx(),
        );
        assert!(page3.contains("页码超出范围"));
        let bad = query_contacts(
            &json!({"channel":"qq","kind":"group","page":0}),
            &store,
            &owner_ctx(),
        );
        assert!(bad.contains("参数错误"));
    }

    #[test]
    fn duplicate_names_are_returned_as_candidates() {
        let store = temp_store();
        for (chat, user) in [("p1", "u1"), ("p2", "u2")] {
            store
                .register_message_at(
                    IncomingContact {
                        channel: "qq",
                        bot_id: None,
                        chat_kind: IncomingChatKind::Private,
                        chat_id: Some(chat),
                        sender_id: Some(user),
                        user_name: Some("小林"),
                        chat_name: None,
                    },
                    "20261230",
                )
                .unwrap();
        }
        let out = query_contacts(
            &json!({"channel":"qq","kind":"user","query":"小林"}),
            &store,
            &owner_ctx(),
        );
        assert!(out.contains("u1"));
        assert!(out.contains("u2"));
        assert!(out.contains("重名"));
    }

    #[test]
    fn update_is_partial_clears_empty_remark_and_rejects_reserved_names() {
        let store = temp_store();
        register(
            &store,
            "qq",
            IncomingChatKind::Group,
            "g1",
            "u1",
            "20261230",
        );
        let out = update_contact(
            &json!({"channel":"qq","kind":"group","id":"g1","name":"项目群","remark":"备注一"}),
            &store,
            &owner_ctx(),
        );
        assert!(out.contains("改动字段：name、remark"));
        assert!(out.contains("名称：项目群"));
        assert!(out.contains("备注：备注一"));
        // 省略字段不动
        let out = update_contact(
            &json!({"channel":"qq","kind":"group","id":"g1","remark":""}),
            &store,
            &owner_ctx(),
        );
        assert!(out.contains("改动字段：remark"));
        assert!(out.contains("名称：项目群"));
        assert!(out.contains("备注：无"));
        // 保留格式与空名称拒绝
        let out = update_contact(
            &json!({"channel":"qq","kind":"group","id":"g1","name":"群聊-20261230-01"}),
            &store,
            &owner_ctx(),
        );
        assert!(out.contains("更新失败"));
        let out = update_contact(
            &json!({"channel":"qq","kind":"group","id":"g1","name":"  "}),
            &store,
            &owner_ctx(),
        );
        assert!(out.contains("更新失败"));
        // 不可建档、不可跨渠道修改、必须提供字段
        let out = update_contact(
            &json!({"channel":"qq","kind":"group","id":"missing","name":"新名"}),
            &store,
            &owner_ctx(),
        );
        assert!(out.contains("更新失败"));
        let out = update_contact(
            &json!({"channel":"feishu","kind":"group","id":"g1","name":"新名"}),
            &store,
            &owner_ctx(),
        );
        assert!(out.contains("更新失败"));
        let out = update_contact(
            &json!({"channel":"qq","kind":"group","id":"g1"}),
            &store,
            &owner_ctx(),
        );
        assert!(out.contains("至少提供一个"));
    }

    #[test]
    fn wecom_tools_follow_call_bot_scope() {
        let store = temp_store();
        register(
            &store,
            "wecom",
            IncomingChatKind::Group,
            "grp_a",
            "member_a",
            "20261230",
        );
        let mut ctx = owner_ctx();
        let mut origin = MessageOrigin::new(MessageSource::Wecom, TrustLevel::Owner);
        origin.bot_id = Some("bot_a".into());
        ctx.recall_origin = Some(origin);
        let out = query_contacts(&json!({"channel":"wecom","kind":"group"}), &store, &ctx);
        assert!(out.contains("grp_a"));
        // 切换到新机器人后，旧上下文不能读取当前范围
        store
            .register_message_at(
                IncomingContact {
                    channel: "wecom",
                    bot_id: Some("bot_b"),
                    chat_kind: IncomingChatKind::Group,
                    chat_id: Some("grp_b"),
                    sender_id: Some("member_b"),
                    user_name: None,
                    chat_name: None,
                },
                "20261230",
            )
            .unwrap();
        let out = query_contacts(&json!({"channel":"wecom","kind":"group"}), &store, &ctx);
        assert!(!out.contains("grp_b"));
        assert!(!out.contains("grp_a"));
        // 桌面当前范围可看到 bot_b
        let out = query_contacts(
            &json!({"channel":"wecom","kind":"group"}),
            &store,
            &owner_ctx(),
        );
        assert!(out.contains("grp_b"));
        // 新机器人上下文看不到旧机器人范围
        let mut new_ctx = owner_ctx();
        let mut new_origin = MessageOrigin::new(MessageSource::Wecom, TrustLevel::Owner);
        new_origin.bot_id = Some("bot_b".into());
        new_ctx.recall_origin = Some(new_origin);
        let out = query_contacts(
            &json!({"channel":"wecom","kind":"group","query":"grp_a"}),
            &store,
            &new_ctx,
        );
        assert!(out.contains("没有匹配"));
    }
}
