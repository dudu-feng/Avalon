// 通讯录工具 schema。
//
// 三个工具均只对主人开放，每次明确指定渠道，不跨渠道推断。
// 普通消息由渠道自动登记，不再提供手动建档工具。

use serde_json::json;

use super::ToolDef;

const CHANNEL_PROP: &str = "渠道：feishu（飞书）、qq 或 wecom（企业微信）";
const KIND_PROP: &str = "记录类型：user（用户）、private（私聊）或 group（群聊）";

pub(crate) fn contact_tool_defs(is_owner: bool) -> Vec<ToolDef> {
    // 非主人不能使用任何通讯录工具
    if !is_owner {
        return Vec::new();
    }
    vec![
        ToolDef {
            name: "get_owner_contact",
            description: "查询指定渠道绑定的主人及主人私聊。两者 ID 可能不同，缺失时不跨渠道推断。"
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "channel": {"type": "string", "enum": ["feishu", "qq", "wecom"], "description": CHANNEL_PROP}
                },
                "required": ["channel"]
            }),
        },
        ToolDef {
            name: "query_contacts",
            description:
                "在指定渠道内查用户、私聊或群聊。用原始 ID 读取详情，按关键词搜索或分页浏览。\
                          日期格式的自动名称是临时代称。重名时结合 ID 区分。\
                          在群聊中不要把用户或私聊的备注转述给群里。"
                    .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "channel": {"type": "string", "enum": ["feishu", "qq", "wecom"], "description": CHANNEL_PROP},
                    "kind": {"type": "string", "enum": ["user", "private", "group"], "description": KIND_PROP},
                    "id": {"type": "string", "description": "可选：平台原始 ID，精确读取完整记录与完整备注"},
                    "query": {"type": "string", "description": "可选：按名称、原始 ID 或备注查找，不区分大小写"},
                    "page": {"type": "integer", "description": "可选：列表页码，从 1 开始，每页 20 条"}
                },
                "required": ["channel", "kind"]
            }),
        },
        ToolDef {
            name: "update_contact",
            description:
                "按渠道、类型和原始 ID 修改已有记录的名称或备注。只传需要修改的字段，备注整体替换；\
                          替换前先查询核对原备注，避免误删其他信息。空备注表示清空。\
                          不能修改身份和绑定关系，名称需非空且不能使用系统自动代称格式。"
                    .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "channel": {"type": "string", "enum": ["feishu", "qq", "wecom"], "description": CHANNEL_PROP},
                    "kind": {"type": "string", "enum": ["user", "private", "group"], "description": KIND_PROP},
                    "id": {"type": "string", "description": "平台原始 ID"},
                    "name": {"type": "string", "description": "可选：新名称，不能为空或使用保留的自动代称格式"},
                    "remark": {"type": "string", "description": "可选：完整新备注，空字符串表示清空"}
                },
                "required": ["channel", "kind", "id"]
            }),
        },
    ]
}
