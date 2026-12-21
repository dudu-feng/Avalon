// 核心条目的模型工具只允许查看与局部修改，结构管理保留在桌面 IPC。

use super::ToolDef;
use serde_json::json;

pub(crate) fn soul_tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "list_soul_entries",
            description: "列出已启用的可见核心条目（id、类别、保护级别、标题、编辑权限、正文字符数）。已有提示词包含 ID 时直接使用，无需例行列举。".to_string(),
            parameters: json!({"type":"object","properties":{},"additionalProperties":false}),
        },
        ToolDef {
            name: "get_soul_entry",
            description: "读取已启用的可见核心条目全文。仅在正文缺失或修改冲突时读取，已知 ID 和原文时直接局部修改。".to_string(),
            parameters: json!({"type":"object","properties":{"id":{"type":"string"}},"required":["id"],"additionalProperties":false}),
        },
        ToolDef {
            name: "edit_soul_entry",
            description: "局部修订已启用且允许智能体编辑的核心条目正文。old_text 必须非空且唯一匹配，失败时读取最新内容后重试。new_text 可为空以删除局部，但不可清空整篇。".to_string(),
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
            description: "向已启用且允许智能体编辑的核心条目追加稳定结论，完整段落重复时不写入。初始化占位符首次填写时会被替换。经历和阶段性进展记录到日记。".to_string(),
            parameters: json!({
                "type":"object", "properties":{
                    "id":{"type":"string","description":"核心标题标注的条目 ID"},
                    "text":{"type":"string","minLength":1}
                }, "required":["id","text"], "additionalProperties":false
            }),
        },
    ]
}
