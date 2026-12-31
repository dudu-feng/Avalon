// 核心条目的模型工具只允许查看与局部修改，结构管理保留在桌面 IPC。

use super::ToolDef;
use serde_json::json;

pub(crate) fn soul_tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "list_soul_entries",
            description: "找到已启用的灵魂与主人画像条目及其编辑权限。上下文中已有条目 ID 时可直接使用。".to_string(),
            parameters: json!({"type":"object","properties":{},"additionalProperties":false}),
        },
        ToolDef {
            name: "get_soul_entry",
            description: "在缺少原文或修改冲突时读取指定条目的最新全文。".to_string(),
            parameters: json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"],"additionalProperties":false}),
        },
        ToolDef {
            name: "edit_soul_entry",
            description: "根据明确的长期变化或事实纠正，局部替换可编辑条目的唯一匹配原文。合并重复结论，匹配失败先重读，不可清空整篇。".to_string(),
            parameters: json!({
                "type":"object", "properties":{
                    "id":{"type":"string","description":"核心标题标注的条目 ID"},
                    "old_text":{"type":"string","minLength":1},
                    "new_text":{"type":"string"}
                }, "required":["id","old_text","new_text"], "additionalProperties":false
            }),
        },
        ToolDef {
            name: "append_soul_entry",
            description: "向可编辑条目补充新的稳定认知或偏好。尚未填写的条目可直接首次填写。事件与阶段进展用日记记录。".to_string(),
            parameters: json!({
                "type":"object", "properties":{
                    "id":{"type":"string","description":"核心标题标注的条目 ID"},
                    "text":{"type":"string","minLength":1}
                }, "required":["id","text"], "additionalProperties":false
            }),
        },
    ]
}
