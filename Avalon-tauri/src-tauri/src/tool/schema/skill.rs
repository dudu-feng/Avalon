// 技能工具 schema。

use serde_json::json;

use super::ToolDef;

/// 技能工具定义（仅注入 SkillRegistry 时暴露）
pub(crate) fn skill_tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "list_skills",
            description: "按需查找已安装技能的名称和用途，适用于寻找可复用流程或创建前查重。".to_string(),
            parameters: json!({
                "type":"object", "additionalProperties":false,
                "properties":{
                    "query":{"type":"string", "description":"按名称或简述匹配关键词，不区分大小写"},
                    "page":{"type":"integer", "minimum":1, "default":1, "description":"每页 20 条，按技能名排序"}
                }
            }),
        },
        ToolDef {
            name: "use_skill",
            description: "按名称加载技能步骤。需要查找名称时使用 list_skills。按需用 reference 读取正文列出的参考文档。".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "已安装技能的准确名称。"},
                    "reference": {"type": "string", "description": "可选：要加载的二级参考文档相对路径（如 auth.md 或 sub/advanced.md），省略则返回技能正文"}
                },
                "required": ["name"]
            }),
        },
        ToolDef {
            name: "create_skill",
            description: "将重复出现且可复用的流程保存为技能。创建前检查已有技能，避免重复。".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "技能名（目录名，仅字母/数字/-/_）"},
                    "description": {"type": "string", "description": "一句话描述这个技能做什么、何时用"},
                    "content": {"type": "string", "description": "技能正文：可执行的流程步骤"}
                },
                "required": ["name", "content"]
            }),
        },
        ToolDef {
            name: "update_skill",
            description: "修改已有技能的描述或正文（name 只读）。当技能步骤过时、发现更好的做法时调用"
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "技能名（不可改，用于定位）"},
                    "description": {"type": "string", "description": "新描述（一句话）"},
                    "content": {"type": "string", "description": "新正文"}
                },
                "required": ["name", "content"]
            }),
        },
        ToolDef {
            name: "delete_skill",
            description: "删除一个已过时、错误、不再需要的技能（连带其目录）。谨慎使用"
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "技能名"}
                },
                "required": ["name"]
            }),
        },
        ToolDef {
            name: "install_skill",
            description: "按链接拉取并安装一个技能。用户给出 GitHub 等渠道的技能链接时调用。\
                          支持两种链接：单文件（github.com/.../blob/... 或 raw 直链）与\
                          目录（github.com/.../tree/<branch>/<path>，会拉取整个技能的 SKILL.md 与 references/ 参考文档）。\
                          也可传 name 显式指定技能名，description 可显式提供（缺省取 frontmatter）"
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "指向技能 SKILL.md 的链接，或 github.com/.../tree/... 技能目录链接（http/https）"},
                    "name": {"type": "string", "description": "技能名（可选，缺省依次取 frontmatter name / 文件名 / 目录名）"},
                    "description": {"type": "string", "description": "技能描述（可选，缺省取 frontmatter）"}
                },
                "required": ["url"]
            }),
        },
    ]
}
