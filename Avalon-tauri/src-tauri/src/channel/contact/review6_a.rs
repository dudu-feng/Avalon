use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use super::*;

fn temp_path(name: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "avalon-contact-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("contacts.json")
}

fn msg<'a>(
    channel: &'a str,
    chat_kind: IncomingChatKind,
    chat_id: Option<&'a str>,
    sender_id: Option<&'a str>,
) -> IncomingContact<'a> {
    IncomingContact {
        channel,
        bot_id: None,
        chat_kind,
        chat_id,
        sender_id,
        user_name: None,
        chat_name: None,
    }
}

#[test]
fn new_file_uses_channel_partition_and_three_fields() {
    let path = temp_path("shape");
    let store = ContactStore::new(path.clone());
    assert!(store
        .register_message_at(
            IncomingContact {
                channel: "feishu",
                bot_id: None,
                chat_kind: IncomingChatKind::Private,
                chat_id: Some("oc_p1"),
                sender_id: Some("ou_1"),
                user_name: Some("小林"),
                chat_name: Some("私聊一"),
            },
            "20261230",
        )
        .unwrap());
    assert!(store
        .register_message_at(
            IncomingContact {
                channel: "wecom",
                bot_id: Some("bot_a"),
                chat_kind: IncomingChatKind::Group,
                chat_id: Some("grp_1"),
                sender_id: Some("zhangsan"),
                user_name: None,
                chat_name: None,
            },
            "20261230",
        )
        .unwrap());

    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(raw["version"], 2);
    assert!(raw.get("owners").is_none());
    assert!(raw.get("users").is_none());
    for channel in ["feishu", "qq"] {
        assert!(raw[channel]["users"]["owner"].is_null());
        assert!(raw[channel]["chats"]["private"]["owner"].is_null());
    }
    assert_eq!(raw["wecom"]["bot_id"], "bot_a");

    let record = &raw["feishu"]["users"]["others"][0];
    let keys: Vec<&str> = record
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, vec!["id", "name", "remark"]);
    assert_eq!(record["id"], "ou_1");
    assert_eq!(record["name"], "小林");
    assert_eq!(record["remark"], "");

    let private = &raw["feishu"]["chats"]["private"]["others"][0];
    assert_eq!(private["id"], "oc_p1");
    assert_eq!(private["name"], "私聊一");
    let group = &raw["wecom"]["chats"]["groups"][0];
    assert_eq!(group["id"], "grp_1");
    assert_eq!(group["name"], "群聊-20261230-01");
}

#[test]
fn auto_names_are_numbered_per_scope_kind_and_date() {
    let path = temp_path("auto");
    let store = ContactStore::new(path);
    for id in ["u1", "u2"] {
        store
            .register_message_at(
                msg("feishu", IncomingChatKind::Group, Some("g1"), Some(id)),
                "20261230",
            )
            .unwrap();
    }
    store
        .register_message_at(
            msg("feishu", IncomingChatKind::Group, Some("g2"), Some("u1")),
            "20261230",
        )
        .unwrap();
    store
        .register_message_at(
            msg("qq", IncomingChatKind::Group, Some("g1"), Some("q1")),
            "20261230",
        )
        .unwrap();
    assert_eq!(
        store
            .find("feishu", None, ContactKind::User, "u1")
            .unwrap()
            .name,
        "用户-20261230-01"
    );
    assert_eq!(
        store
            .find("feishu", None, ContactKind::User, "u2")
            .unwrap()
            .name,
        "用户-20261230-02"
    );
    // 同一会话再次出现不重新编号，也不增加记录
    assert!(!store
        .register_message_at(
            msg("feishu", IncomingChatKind::Group, Some("g1"), Some("u1")),
            "20261230"
        )
        .unwrap());
    assert_eq!(
        store
            .find("feishu", None, ContactKind::Group, "g1")
            .unwrap()
            .name,
        "群聊-20261230-01"
    );
    assert_eq!(
        store
            .find("feishu", None, ContactKind::Group, "g2")
            .unwrap()
            .name,
        "群聊-20261230-02"
    );
    // 渠道独立编号
    assert_eq!(
        store
            .find("qq", None, ContactKind::Group, "g1")
            .unwrap()
            .name,
        "群聊-20261230-01"
    );
    // 跨日重新从 01 起，且同名不同 ID 都保留
    store
        .register_message_at(
            msg("feishu", IncomingChatKind::Group, Some("g3"), Some("u1")),
            "20261231",
        )
        .unwrap();
    assert_eq!(
        store
            .find("feishu", None, ContactKind::Group, "g3")
            .unwrap()
            .name,
        "群聊-20261231-01"
    );
    // 旧日期同日继续编号
    store
        .register_message_at(
            msg("feishu", IncomingChatKind::Group, Some("g4"), Some("u1")),
            "20261230",
        )
        .unwrap();
    assert_eq!(
        store
            .find("feishu", None, ContactKind::Group, "g4")
            .unwrap()
            .name,
        "群聊-20261230-03"
    );
    // 重复消息不写盘
    assert!(!store
        .register_message_at(
            msg("feishu", IncomingChatKind::Group, Some("g1"), Some("u1")),
            "20261230"
        )
        .unwrap());
}

#[test]
fn auto_names_overflow_99_and_platform_name_same_shape_is_marked() {
    let path = temp_path("overflow");
    let store = ContactStore::new(path);
    for i in 1..=100u32 {
        let id = format!("u{i:03}");
        store
            .register_message_at(
                msg("qq", IncomingChatKind::Group, Some("g1"), Some(&id)),
                "20261230",
            )
            .unwrap();
    }
    assert_eq!(
        store
            .find("qq", None, ContactKind::User, "u099")
            .unwrap()
            .name,
        "用户-20261230-99"
    );
    assert_eq!(
        store
            .find("qq", None, ContactKind::User, "u100")
            .unwrap()
            .name,
        "用户-20261230-100"
    );
    // 平台真实名称恰好是保留格式时加「（平台）」
    assert!(store
        .register_message_at(
            IncomingContact {
                channel: "qq",
                bot_id: None,
                chat_kind: IncomingChatKind::Private,
                chat_id: Some("p1"),
                sender_id: Some("u200"),
                user_name: Some("用户-20261230-01"),
                chat_name: Some("群聊-20261230-01"),
            },
            "20261230",
        )
        .unwrap());
    assert_eq!(
        store
            .find("qq", None, ContactKind::User, "u200")
            .unwrap()
            .name,
        "用户-20261230-01（平台）"
    );
    assert_eq!(
        store
            .find("qq", None, ContactKind::Private, "p1")
            .unwrap()
            .name,
        "群聊-20261230-01（平台）"
    );
    assert!(is_reserved_auto_name("私聊-20261230-12"));
    assert!(is_reserved_auto_name("群聊-20261230-100"));
    assert!(!is_reserved_auto_name("群聊-20261230-001"));
    assert!(!is_reserved_auto_name("群聊-20261230-01（平台）"));
    assert!(!is_reserved_auto_name("用户-2026130-01"));
}

#[test]
fn placeholder_is_filled_by_platform_name_but_manual_name_is_kept() {
    let path = temp_path("fill");
    let store = ContactStore::new(path);
    store
        .register_message_at(
            msg("qq", IncomingChatKind::Private, Some("p1"), Some("u1")),
            "20261230",
        )
        .unwrap();
    assert_eq!(
        store
            .find("qq", None, ContactKind::User, "u1")
            .unwrap()
            .name,
        "用户-20261230-01"
    );
    store
        .update_contact(
            "qq",
            None,
            ContactKind::User,
            "u1",
            Some("小林老师"),
            Some("辅导员"),
        )
        .unwrap();
    // 平台后来补名不覆盖人工改名，也不改备注
    assert!(
        store
            .register_message_at(
                IncomingContact {
                    channel: "qq",
                    bot_id: None,
                    chat_kind: IncomingChatKind::Private,
                    chat_id: Some("p1"),
                    sender_id: Some("u1"),
                    user_name: Some("平台昵称"),
                    chat_name: None,
                },
                "20261230",
            )
            .unwrap()
            == false
    );
    let user = store.find("qq", None, ContactKind::User, "u1").unwrap();
    assert_eq!(user.name, "小林老师");
    assert_eq!(user.remark, "辅导员");

    // 占位仍可被平台名替换
    store
        .register_message_at(
            msg("qq", IncomingChatKind::Private, Some("p1"), Some("u2")),
            "20261230",
        )
        .unwrap();
    assert!(store
        .register_message_at(
            IncomingContact {
                channel: "qq",
                bot_id: None,
                chat_kind: IncomingChatKind::Private,
                chat_id: Some("p1"),
                sender_id: Some("u2"),
                user_name: Some("阿禾"),
                chat_name: None,
            },
            "20261230",
        )
        .unwrap());
    assert_eq!(
        store
            .find("qq", None, ContactKind::User, "u2")
            .unwrap()
            .name,
        "阿禾"
    );
}

#[test]
fn manual_name_validation_rejects_empty_and_reserved_format() {
    let path = temp_path("validate");
    let store = ContactStore::new(path);
    store
        .register_message_at(
            msg(
                "feishu",
                IncomingChatKind::Private,
                Some("oc_p"),
                Some("ou_1"),
            ),
            "20261230",
        )
        .unwrap();
    assert!(store
        .update_contact("feishu", None, ContactKind::User, "ou_1", Some(" "), None)
        .is_err());
    assert!(store
        .update_contact(
            "feishu",
            None,
            ContactKind::User,
            "ou_1",
            Some("用户-20261230-05"),
            None
        )
        .is_err());
    assert!(store
        .update_contact("feishu", None, ContactKind::User, "ou_1", None, None)
        .is_err());
    assert!(store
        .update_contact(
            "feishu",
            None,
            ContactKind::User,
            "ou_1",
            None,
            Some(&"a".repeat(REMARK_MAX_CHARS + 1))
        )
        .is_err());
    assert!(store
        .update_contact(
            "feishu",
            None,
            ContactKind::User,
            "missing",
            Some("名字"),
            None
        )
        .is_err());
}

#[test]
fn binding_is_atomic_and_conflicts_ordinary_records() {
    let path = temp_path("bind");
    let store = ContactStore::new(path);
    // 已作为普通用户的账号不能直接升级
    store
        .register_message_at(
            msg(
                "feishu",
                IncomingChatKind::Private,
                Some("oc_other"),
                Some("ou_1"),
            ),
            "20261230",
        )
        .unwrap();
    let err = store
        .bind_owner("feishu", None, "ou_1", "oc_p1", Some("小林"), Some("主聊"))
        .unwrap_err();
    assert!(err.to_string().contains("普通用户"));
    assert!(store.owner_contacts("feishu", None).0.is_none());

    // 普通私聊记录冲突同样拒绝，且不产生半绑定
    store
        .bind_owner(
            "feishu",
            None,
            "ou_2",
            "oc_p2",
            Some("主人"),
            Some("主人私聊"),
        )
        .unwrap();
    let (owner_user, owner_private) = store.owner_contacts("feishu", None);
    assert_eq!(owner_user.unwrap().name, "主人");
    assert_eq!(owner_private.unwrap().name, "主人私聊");
    assert!(store.owner_open_id("feishu").as_deref() == Some("ou_2"));
    assert!(store.is_owner("feishu", "ou_2"));
    assert!(store.is_owner("feishu", "feishu:ou_2"));
    assert!(!store.is_owner("feishu", "qq:ou_2"));

    // 已有主人时拒绝其他身份
    assert!(store
        .bind_owner("feishu", None, "ou_3", "oc_p3", None, None)
        .is_err());
    // 同身份重复绑定是幂等的
    store
        .bind_owner("feishu", None, "ou_2", "oc_p2", None, None)
        .unwrap();

    // 主人群聊只登记群聊，不新建主人私聊
    store
        .register_message_at(
            msg(
                "feishu",
                IncomingChatKind::Group,
                Some("oc_g"),
                Some("ou_2"),
            ),
            "20261230",
        )
        .unwrap();
    let view = store.view("feishu", None);
    assert_eq!(view.groups.len(), 1);
    // 只有之前普通用户 ou_1 的私聊，没有因主人群聊新建主人私聊
    assert_eq!(view.private_chats.len(), 1);
    assert_eq!(view.private_chats[0].id, "oc_other");
    assert!(view.owner_private.is_some());

    // 普通记录可删除，主人记录不能通用删除
    assert!(store
        .delete_contact("feishu", None, ContactKind::User, "ou_2")
        .is_err());
    assert!(store
        .delete_contact("feishu", None, ContactKind::Private, "oc_p2")
        .is_err());
    store
        .delete_contact("feishu", None, ContactKind::User, "ou_1")
        .unwrap();
    assert!(store
        .find("feishu", None, ContactKind::User, "ou_1")
        .is_none());
}

#[test]
fn bind_failure_does_not_publish_or_block_another_identity() {
    let path = temp_path("bind-fail");
    let store = ContactStore::new(path);
    *store.failure.lock().unwrap() = Some(TestFailure::Rename);
    assert!(store
        .bind_owner("feishu", None, "ou_1", "oc_p1", None, None)
        .is_err());
    assert!(store.owner_contacts("feishu", None).0.is_none());
    *store.failure.lock().unwrap() = None;
    store
        .bind_owner("feishu", None, "ou_2", "oc_p2", None, None)
        .unwrap();
    let (user, private) = store.owner_contacts("feishu", None);
    assert_eq!(user.unwrap().id, "ou_2");
    assert_eq!(private.unwrap().id, "oc_p2");
}

#[test]
fn unbind_removes_only_owner_pair_and_cannot_be_undone_by_ordinary_message() {
    let path = temp_path("unbind");
    let store = ContactStore::new(path);
    store
        .bind_owner(
            "feishu",
            None,
            "ou_owner",
            "oc_owner",
            Some("主人"),
            Some("主聊"),
        )
        .unwrap();
    store
        .register_message_at(
            msg(
                "feishu",
                IncomingChatKind::Group,
                Some("oc_g"),
                Some("ou_member"),
            ),
            "20261230",
        )
        .unwrap();
    store.unbind_owner("feishu", None).unwrap();
    let view = store.view("feishu", None);
    assert!(!view.bound);
    assert!(view.owner_user.is_none());
    assert!(view.owner_private.is_none());
    assert_eq!(view.users.len(), 1);
    assert_eq!(view.groups.len(), 1);

    // 原主人再发普通消息只作为普通用户登记，无法自动或直接升级
    store
        .register_message_at(
            msg(
                "feishu",
                IncomingChatKind::Private,
                Some("oc_owner"),
                Some("ou_owner"),
            ),
            "20261230",
        )
        .unwrap();
    // 同日已有普通成员登记，序号接续
    assert_eq!(
        store
            .find("feishu", None, ContactKind::User, "ou_owner")
            .unwrap()
            .name,
        "用户-20261230-02"
    );
    assert!(store
        .bind_owner("feishu", None, "ou_owner", "oc_owner", None, None)
        .is_err());
    // 新主人可绑定，旧记录原样保留
    store
        .bind_owner(
            "feishu",
            None,
            "ou_new",
            "oc_new",
            Some("新主人"),
            Some("新主聊"),
        )
        .unwrap();
    assert!(store.is_owner("feishu", "ou_new"));
    assert!(!store.is_owner("feishu", "ou_owner"));
    assert!(store
        .find("feishu", None, ContactKind::User, "ou_owner")
        .is_some());
}

#[test]
fn owner_private_missing_in_legacy_is_filled_by_real_private_message() {
    let path = temp_path("owner-fill");
    let file = serde_json::json!({
        "version": 2,
        "feishu": {
            "users": { "owner": { "id": "ou_owner", "name": "主人", "remark": "" }, "others": [] },
            "chats": { "private": { "owner": null, "others": [] }, "groups": [] }
        },
        "qq": {},
        "wecom": {}
    });
    std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
    let store = ContactStore::new(path);
    assert!(store.owner_contacts("feishu", None).1.is_none());
    // 群聊不补主人私聊
    store
        .register_message_at(
            msg(
                "feishu",
                IncomingChatKind::Group,
                Some("oc_g"),
                Some("ou_owner"),
            ),
            "20261230",
        )
        .unwrap();
    assert!(store.owner_contacts("feishu", None).1.is_none());
    // 真实主人私聊补齐
    store
        .register_message_at(
            IncomingContact {
                channel: "feishu",
                bot_id: None,
                chat_kind: IncomingChatKind::Private,
                chat_id: Some("oc_owner"),
                sender_id: Some("ou_owner"),
                user_name: None,
                chat_name: Some("主人私聊"),
            },
            "20261230",
        )
        .unwrap();
    let private = store.owner_contacts("feishu", None).1.unwrap();
    assert_eq!(private.id, "oc_owner");
    assert_eq!(private.name, "主人私聊");
}

#[test]
fn update_and_delete_only_touch_existing_ordinary_records() {
    let path = temp_path("edit");
    let store = ContactStore::new(path);
    store
        .register_message_at(
            msg("qq", IncomingChatKind::Private, Some("p1"), Some("u1")),
            "20261230",
        )
        .unwrap();
    store
        .register_message_at(
            msg("qq", IncomingChatKind::Group, Some("g1"), Some("u1")),
            "20261230",
        )
        .unwrap();
    let updated = store
        .update_contact(
            "qq",
            None,
            ContactKind::User,
            "u1",
            Some("小林"),
            Some("第一次备注"),
        )
        .unwrap();
    assert_eq!(updated.name, "小林");
    assert_eq!(updated.remark, "第一次备注");
    let updated = store
        .update_contact("qq", None, ContactKind::User, "u1", None, Some(""))
        .unwrap();
    assert_eq!(updated.name, "小林");
    assert_eq!(updated.remark, "");
    // 同 ID 用户名与会话名互不影响
    let updated = store
        .update_contact("qq", None, ContactKind::Private, "p1", Some("私聊一"), None)
        .unwrap();
    assert_eq!(updated.name, "私聊一");
    assert_eq!(
        store
            .find("qq", None, ContactKind::User, "u1")
            .unwrap()
            .name,
        "小林"
    );
    store
        .delete_contact("qq", None, ContactKind::Group, "g1")
        .unwrap();
    assert!(store.find("qq", None, ContactKind::Group, "g1").is_none());
    assert!(store.find("qq", None, ContactKind::User, "u1").is_some());
    assert!(store
        .delete_contact("qq", None, ContactKind::Group, "g1")
        .is_err());
}

#[test]
fn wecom_scope_is_isolated_by_bot_and_old_scope_is_archived() {
    let path = temp_path("wecom");
    let store = ContactStore::new(path.clone());
    store
        .bind_owner(
            "wecom",
            Some("bot_a"),
            "owner_a",
            "chat_a",
            Some("甲"),
            None,
        )
        .unwrap();
    store
        .register_message_at(
            IncomingContact {
                channel: "wecom",
                bot_id: Some("bot_a"),
                chat_kind: IncomingChatKind::Group,
                chat_id: Some("grp_a"),
                sender_id: Some("member_a"),
                user_name: None,
                chat_name: None,
            },
            "20261230",
        )
        .unwrap();
    assert!(store.is_wecom_owner("bot_a", "owner_a"));
    assert!(!store.is_wecom_owner("bot_b", "owner_a"));
    assert_eq!(
        store.wecom_owner_user_id("bot_a").as_deref(),
        Some("owner_a")
    );
    assert!(store.wecom_owner_user_id("bot_b").is_none());

    // 切换机器人：新范围开启，旧范围归档且不可被新机器人查询
    store
        .register_message_at(
            IncomingContact {
                channel: "wecom",
                bot_id: Some("bot_b"),
                chat_kind: IncomingChatKind::Private,
                chat_id: Some("u_b"),
                sender_id: Some("u_b"),
                user_name: None,
                chat_name: None,
            },
            "20261230",
        )
        .unwrap();
    assert_eq!(store.current_wecom_bot().as_deref(), Some("bot_b"));
    assert!(!store.is_wecom_owner("bot_b", "owner_a"));
    assert!(store
        .find("wecom", Some("bot_a"), ContactKind::Group, "grp_a")
        .is_none());
    assert!(store
        .find("wecom", Some("bot_a"), ContactKind::User, "owner_a")
        .is_none());
    assert!(store
        .find("wecom", Some("bot_b"), ContactKind::User, "u_b")
        .is_some());
    // 跨范围修改被拒绝
    assert!(store
        .update_contact(
            "wecom",
            Some("bot_a"),
            ContactKind::User,
            "owner_a",
            Some("改"),
            None
        )
        .is_err());
    // 旧范围已归档且保持原样
    let data = store.lock();
    let archived = data.wecom.archived.get("bot_a").unwrap();
    assert_eq!(archived.users.owner.as_ref().unwrap().id, "owner_a");
    assert_eq!(archived.chats.groups[0].id, "grp_a");

    // 重新读取文件仍保持隔离
    drop(data);
    let reopened = ContactStore::new(path);
    assert!(reopened
        .find("wecom", Some("bot_a"), ContactKind::User, "owner_a")
        .is_none());
    assert!(reopened
        .find("wecom", Some("bot_b"), ContactKind::User, "u_b")
        .is_some());

    // 新机器人解绑不影响归档范围
    reopened.unbind_owner("wecom", Some("bot_b")).unwrap();
    let data = reopened.lock();
    assert!(data
        .wecom
        .archived
        .get("bot_a")
        .unwrap()
        .users
        .owner
        .is_some());
}

#[test]
fn wecom_without_bot_is_rejected_for_ingest_and_binding() {
    let path = temp_path("wecom-nobot");
    let store = ContactStore::new(path);
    assert!(store
        .register_message_at(
            msg("wecom", IncomingChatKind::Private, Some("u1"), Some("u1")),
            "20261230"
        )
        .is_err());
    assert!(store
        .bind_owner("wecom", None, "u1", "u1", None, None)
        .is_err());
    assert!(store.is_wecom_owner("bot_a", "u1") == false);
}

#[test]
fn missing_or_unknown_fields_do_not_guess_the_other_object() {
    let path = temp_path("missing");
    let store = ContactStore::new(path);
    // 未知 chat_type：只登记用户，不登记会话
    assert!(store
        .register_message_at(
            msg(
                "feishu",
                IncomingChatKind::Unknown,
                Some("oc_x"),
                Some("ou_1")
            ),
            "20261230",
        )
        .unwrap());
    assert!(store
        .find("feishu", None, ContactKind::User, "ou_1")
        .is_some());
    let scope = store.snapshot("feishu", None).unwrap();
    assert!(scope.chats.private.others.is_empty());
    assert!(scope.chats.groups.is_empty());
    // 缺发言人：仍可登记会话
    assert!(store
        .register_message_at(
            msg("feishu", IncomingChatKind::Group, Some("oc_g"), None),
            "20261230"
        )
        .unwrap());
    assert!(store
        .find("feishu", None, ContactKind::Group, "oc_g")
        .is_some());
    // 缺会话 ID：只登记用户
    assert!(store
        .register_message_at(
            msg("feishu", IncomingChatKind::Private, None, Some("ou_2")),
            "20261230"
        )
        .unwrap());
    assert!(store
        .find("feishu", None, ContactKind::User, "ou_2")
        .is_some());
    // 全缺：无变化
    assert!(!store
        .register_message_at(
            msg("feishu", IncomingChatKind::Private, None, None),
            "20261230"
        )
        .unwrap());
    // 非法或未知渠道拒绝
    assert!(store
        .register_message_at(
            msg("unknown", IncomingChatKind::Private, Some("a"), Some("b")),
            "20261230"
        )
        .is_err());
}

#[test]
fn names_snapshot_resolves_by_channel_and_wecom_bot() {
    let path = temp_path("names");
    let store = ContactStore::new(path);
    store
        .bind_owner(
            "feishu",
            None,
            "ou_owner",
            "oc_owner",
            Some("主人"),
            Some("主聊"),
        )
        .unwrap();
    store
        .register_message_at(
            IncomingContact {
                channel: "feishu",
                bot_id: None,
                chat_kind: IncomingChatKind::Group,
                chat_id: Some("oc_g"),
                sender_id: Some("ou_m"),
                user_name: Some("成员"),
                chat_name: Some("项目群"),
            },
            "20261230",
        )
        .unwrap();
    store
        .register_message_at(
            IncomingContact {
                channel: "wecom",
                bot_id: Some("bot_a"),
                chat_kind: IncomingChatKind::Group,
                chat_id: Some("wg"),
                sender_id: Some("wm"),
                user_name: Some("企微成员"),
                chat_name: Some("企微群"),
            },
            "20261230",
        )
        .unwrap();
    let names = store.names();
    assert_eq!(
        names.resolve("feishu", None, Some("group"), Some("oc_g"), Some("ou_m")),
        (Some("项目群".into()), Some("成员".into()))
    );
    assert_eq!(
        names.resolve(
            "feishu",
            None,
            Some("p2p"),
            Some("oc_owner"),
            Some("ou_owner")
        ),
        (Some("主聊".into()), Some("主人".into()))
    );
    // 同 ID 跨渠道不混用
    assert_eq!(
        names.resolve("qq", None, Some("group"), Some("oc_g"), Some("ou_m")),
        (None, None)
    );
    // 桌面默认查询与缺失机器人身份的消息使用不同的范围规则。
    assert_eq!(store.view("wecom", None).bot_id.as_deref(), Some("bot_a"));
    let other = store.view("wecom", Some("bot_b"));
    assert_eq!(other.bot_id.as_deref(), Some("bot_b"));
    assert!(other.groups.is_empty() && other.users.is_empty());
    assert_eq!(
        names.resolve("wecom", None, Some("group"), Some("wg"), Some("wm")),
        (None, None)
    );
    // 企微 bot 范围隔离
    assert_eq!(
        names.resolve(
            "wecom",
            Some("bot_a"),
            Some("group"),
            Some("wg"),
            Some("wm")
        ),
        (Some("企微群".into()), Some("企微成员".into()))
    );
    assert_eq!(
        names.resolve(
            "wecom",
            Some("bot_b"),
            Some("group"),
            Some("wg"),
            Some("wm")
        ),
        (None, None)
    );
    // 未知 chat_type 不猜会话名，但发言人名称仍可用
    assert_eq!(
        names.resolve("feishu", None, None, Some("oc_g"), Some("ou_m")),
        (None, Some("成员".into()))
    );
    // 改名影响之后的快照
    store
        .update_contact(
            "feishu",
            None,
            ContactKind::User,
            "ou_m",
            Some("新名字"),
            None,
        )
        .unwrap();
    let names = store.names();
    assert_eq!(
        names
            .resolve("feishu", None, Some("group"), Some("oc_g"), Some("ou_m"))
            .1,
        Some("新名字".into())
    );
}

#[test]
fn write_failures_keep_memory_and_disk_unchanged() {
    for point in [
        TestFailure::BeforeWrite,
        TestFailure::Write,
        TestFailure::Sync,
        TestFailure::Rename,
    ] {
        let path = temp_path("fail");
        let store = ContactStore::new(path.clone());
        store
            .register_message_at(
                msg("qq", IncomingChatKind::Private, Some("p0"), Some("u0")),
                "20261230",
            )
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        *store.failure.lock().unwrap() = Some(point);
        assert!(store
            .register_message_at(
                msg("qq", IncomingChatKind::Private, Some("p1"), Some("u1")),
                "20261230"
            )
            .is_err());
        assert!(store.find("qq", None, ContactKind::User, "u1").is_none());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(store.view("qq", None).status.recovery_required == false);
        *store.failure.lock().unwrap() = None;
        assert!(store
            .register_message_at(
                msg("qq", IncomingChatKind::Private, Some("p1"), Some("u1")),
                "20261230"
            )
            .is_ok());
        let reopened = ContactStore::new(path);
        assert!(reopened.find("qq", None, ContactKind::User, "u1").is_some());
    }
}

#[test]
fn corrupt_file_is_quarantined_and_requires_explicit_reload() {
    let path = temp_path("corrupt");
    std::fs::write(&path, b"{not-json").unwrap();
    let store = ContactStore::new(path.clone());
    assert!(store.view("feishu", None).status.recovery_required);
    assert!(!path.exists());
    let parent = path.parent().unwrap();
    let quarantined: Vec<_> = std::fs::read_dir(parent)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".bad-"))
        .collect();
    assert_eq!(quarantined.len(), 1);
    assert_eq!(std::fs::read(quarantined[0].path()).unwrap(), b"{not-json");
    // 待恢复期间不写盘，也不因重启变回空表
    assert!(store
        .register_message_at(
            msg("qq", IncomingChatKind::Private, Some("p1"), Some("u1")),
            "20261230"
        )
        .is_err());
    assert!(store
        .bind_owner("qq", None, "u1", "p1", None, None)
        .is_err());
    assert!(!path.exists());
    // 主文件修复后显式重读生效
    std::fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({
            "version": 2,
            "feishu": {},
            "qq": { "users": { "owner": { "id": "u1", "name": "主人", "remark": "" }, "others": [] }, "chats": {} },
            "wecom": {}
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(store.view("qq", None).status.recovery_required);
    store.reload().unwrap();
    assert!(!store.view("qq", None).status.recovery_required);
    assert!(store.is_owner("qq", "u1"));
    // 重读不把缺失文件当作新空表
    std::fs::remove_file(&path).unwrap();
    assert!(store.reload().is_err());
    assert!(store.view("qq", None).status.recovery_required);
    assert!(store.is_owner("qq", "u1") == false);
}

#[test]
fn unknown_tmp_file_is_not_cleaned_and_blocks_first_empty_init() {
    let path = temp_path("tmp");
    let parent = path.parent().unwrap();
    let unknown = parent.join("contacts.json.tmp-unknown");
    std::fs::write(&unknown, b"keep me").unwrap();
    let store = ContactStore::new(path.clone());
    // 主文件不存在但有未知临时件时暂停写入
    assert!(store.view("feishu", None).status.recovery_required);
    assert!(store
        .register_message_at(
            msg("qq", IncomingChatKind::Private, Some("p1"), Some("u1")),
            "20261230"
        )
        .is_err());
    assert_eq!(std::fs::read(&unknown).unwrap(), b"keep me");
    assert!(!path.exists());
}

#[test]
fn legacy_v1_file_is_preserved_without_quarantine() {
    let path = temp_path("legacy");
    let v1 = serde_json::json!({
        "version": 1,
        "owners": { "feishu": { "id": "ou_old", "name": "旧主人" } },
        "users": [ { "id": "feishu:ou_1", "name": "小林", "profile": "备注" } ]
    });
    let bytes = serde_json::to_vec_pretty(&v1).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let store = ContactStore::new(path.clone());
    let status = store.view("feishu", None).status;
    assert!(status.recovery_required);
    assert_eq!(status.legacy_version, Some(1));
    assert!(store
        .register_message_at(
            msg("qq", IncomingChatKind::Private, Some("p1"), Some("u1")),
            "20261230"
        )
        .is_err());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let parent = path.parent().unwrap();
    assert!(!std::fs::read_dir(parent)
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| e.file_name().to_string_lossy().contains(".bad-")));
}

#[test]
fn quarantine_failure_keeps_corrupt_original() {
    let path = temp_path("quarantine-fail");
    let store = ContactStore::new(path.clone());
    store
        .register_message_at(
            msg("qq", IncomingChatKind::Private, Some("p1"), Some("u1")),
            "20261230",
        )
        .unwrap();
    std::fs::write(&path, b"{broken").unwrap();
    *store.failure.lock().unwrap() = Some(TestFailure::Quarantine);
    assert!(store.reload().is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"{broken");
    assert!(store.view("qq", None).status.recovery_required);
    assert!(store.find("qq", None, ContactKind::User, "u1").is_none());
}

#[test]
fn snapshot_validation_rejects_duplicate_ids_and_invalid_records() {
    let path = temp_path("invalid");
    let duplicate = serde_json::json!({
        "version": 2,
        "feishu": {
            "users": {
                "owner": { "id": "ou_1", "name": "主人", "remark": "" },
                "others": [ { "id": "ou_1", "name": "重复", "remark": "" } ]
            },
            "chats": {}
        },
        "qq": {},
        "wecom": {}
    });
    std::fs::write(&path, serde_json::to_vec(&duplicate).unwrap()).unwrap();
    let store = ContactStore::new(path.clone());
    assert!(store.view("feishu", None).status.recovery_required);

    // 主人私聊缺少主人用户同样拒绝
    let bad_summary = serde_json::json!({
        "version": 2,
        "feishu": {},
        "qq": {
            "users": {},
            "chats": { "private": { "owner": { "id": "p1", "name": "私聊", "remark": "" }, "others": [] }, "groups": [] }
        },
        "wecom": {}
    });
    let path2 = temp_path("orphan");
    std::fs::write(&path2, serde_json::to_vec(&bad_summary).unwrap()).unwrap();
    let store2 = ContactStore::new(path2);
    assert!(store2.view("qq", None).status.recovery_required);
}

#[test]
fn concurrent_same_day_registrations_get_unique_names() {
    let path = temp_path("concurrent");
    let store = Arc::new(ContactStore::new(path));
    let mut handles = Vec::new();
    for i in 0..8 {
        let store = store.clone();
        handles.push(std::thread::spawn(move || {
            let id = format!("u{i}");
            store
                .register_message_at(
                    msg("feishu", IncomingChatKind::Group, Some("oc_g"), Some(&id)),
                    "20261230",
                )
                .unwrap();
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    let scope = store.snapshot("feishu", None).unwrap();
    let mut names: Vec<String> = scope.users.others.iter().map(|u| u.name.clone()).collect();
    names.sort();
    let expected: Vec<String> = (1..=8).map(|i| format!("用户-20261230-{i:02}")).collect();
    assert_eq!(names, expected);
}

#[test]
fn legacy_owner_migration_writes_user_only_and_is_idempotent() {
    let path = temp_path("migrate");
    let store = ContactStore::new(path);
    assert!(store
        .migrate_legacy_owner("feishu", "feishu:ou_old", "旧主人")
        .unwrap());
    assert!(store.owner_open_id("feishu").as_deref() == Some("ou_old"));
    assert!(store.owner_contacts("feishu", None).1.is_none());
    assert!(!store
        .migrate_legacy_owner("feishu", "ou_other", "其他")
        .unwrap());
    assert!(store.migrate_legacy_owner("wecom", "u", "x").is_err());
    assert!(store.migrate_legacy_owner("feishu", "bad", "x").is_err());
}
