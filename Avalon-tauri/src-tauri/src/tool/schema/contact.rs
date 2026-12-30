// 通讯录工具 schema。

use serde_json::json;

use super::ToolDef;

/// 通讯录工具定义。
///
/// 记录/更新/查询自己对所有上下文开放；枚举通讯录和查主人通讯录只对主人开放。
/// 通讯录不挂在消息准入流程上，是否记录完全由模型决定。
pub(crate) fn contact_tool_defs(is_owner: bool) -> Vec<ToolDef> {
    let mut defs = vec![
        ToolDef {
            name: "record_user",
            description: "向通讯录记录一个新的普通用户，主人请用 get_owner_contact 查询，不重复登记。\
                          只在遇到值得长期记住的新用户时调用；已存在的用户请改用 update_user。\
                          id 使用消息来源的规范 id（feishu:ou_xxx / qq:xxx / wecom:{bot字节数}:{bot}:{userid}）；\
                          裸 id 按当前渠道补全，企微还需当前消息的机器人范围，不要构造 wecom:裸userid。\
                          name 是显示名，profile 是用户画像（身份、关注点、沟通偏好等）。"
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "用户 id，如 feishu:ou_xxx；裸 id 按当前渠道补前缀"},
                    "name": {"type": "string", "description": "显示名；不知道时可先用占位名"},
                    "profile": {"type": "string", "description": "可选，用户画像"}
                },
                "required": ["id", "name"]
            }),
        },
        ToolDef {
            name: "update_user",
            description: "更新通讯录里已有普通用户的 name / profile，不用于主人记录。\
                          profile 是整体替换，不是追加；要保留旧内容，先 get_user 读出再写完整画像。"
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "用户 id"},
                    "name": {"type": "string", "description": "可选，新显示名"},
                    "profile": {"type": "string", "description": "可选，完整用户画像（整体替换）"}
                },
                "required": ["id"]
            }),
        },
        ToolDef {
            name: "get_user",
            description: "查询通讯录里某个普通用户的详情（id、name、profile）；主人请用 get_owner_contact。\
                          优先用 id；name 只在主人上下文可用，重名时返回候选。\
                          非主人只能查询自己的记录。"
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "用户 id"},
                    "name": {"type": "string", "description": "可选，按名字查（仅主人）"}
                }
            }),
        },
    ];

    if is_owner {
        defs.push(ToolDef {
            name: "list_users",
            description: "列出通讯录里已记录的普通用户（id、name、画像摘要），支持按关键词过滤。\
                          不包含主人，空列表不代表未绑定主人；查主人请用 get_owner_contact。\
                          只用于主人查看，不会主动拉取群成员。"
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "可选：按 id / name / 画像关键词模糊匹配"},
                    "limit": {"type": "integer", "description": "默认 20，最大 100"}
                }
            }),
        });
        defs.push(ToolDef {
            name: "get_owner_contact",
            description: "获取飞书、QQ、企业微信主人的规范 id 与已保存昵称；企业微信同时返回机器人范围。\
                          主人单独存于通讯录，不出现在 list_users，也不应通过 record_user 重复登记。\
                          企业微信需先用设置中的配对码完成私聊配对，昵称可在设置 → 通讯录更正；\
                          昵称缺失时如实说明，不从其他渠道猜填，也不把机器人名称当作主人姓名。\
                          主人画像由灵魂模块维护，渠道绑定不会自动填写灵魂条目。"
                .to_string(),
            parameters: json!({ "type": "object", "properties": {} }),
        });
    }

    defs
}
