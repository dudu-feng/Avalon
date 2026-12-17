// 会话历史原文与工具结果回读 schema。

use serde_json::json;

use super::ToolDef;

/// 会话历史原文工具（仅主人）。与 search_session_memory 返回的压缩摘要区分开
pub(crate) fn history_tool_defs(is_owner: bool) -> Vec<ToolDef> {
    if !is_owner {
        return Vec::new();
    }
    vec![
        ToolDef {
            name: "list_session_history",
            description:
                "列出所有已保存的会话（跨渠道，含进行中与已归档），返回会话 id、状态和标题。\
                          这是查找历史原文的入口；只列出元信息，不返回消息正文。"
                    .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "limit": {"type": "integer", "description": "最多返回几个会话（默认 50，最大 200）"}
                }
            }),
        },
        ToolDef {
            name: "read_session_history",
            description: "读取会话的原始消息（不是记忆检索的压缩摘要）。\
                          不传 session_id 时读取当前会话；用 list_session_history 可查历史会话 id。\
                          默认从最新消息往前分页，按时间正序返回。原文较长时用 offset 继续读取。"
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "session_id": {"type": "string", "description": "可选，会话 id；不传读当前会话"},
                    "offset": {"type": "integer", "description": "从最新消息往前跳过多少条（默认 0）"},
                    "limit": {"type": "integer", "description": "本次最多返回多少条（默认 20，最大 100）"},
                    "include_tools": {"type": "boolean", "description": "是否显示工具执行结果（默认 false）"},
                    "include_reasoning": {"type": "boolean", "description": "是否显示助手思考内容（默认 false）"}
                }
            }),
        },
    ]
}

/// 主人按需回读当前会话同来源的工具记录。
pub(crate) fn read_tool_result_def() -> ToolDef {
    ToolDef {
        name: "read_tool_result",
        description: "按需回读当前会话同来源的工具记录。前三种模式用结果里的 artifact 引用，\
                      arguments 模式用 tool_call_id 读取已保存的 JSON 参数。优先读取所需片段。"
            .to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "mode": {"type": "string", "enum": ["chars", "lines", "keyword", "arguments"], "description": "默认 chars"},
                "artifact_id": {"type": "string", "description": "工具结果中的 artifact 引用，arguments 模式除外"},
                "offset": {"type": "integer", "minimum": 0, "description": "chars 或 arguments 的字符偏移，默认 0"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 20000, "description": "返回字符数上限，默认 4000"},
                "start_line": {"type": "integer", "minimum": 1, "description": "lines 或 keyword 的起始行，默认 1"},
                "line_count": {"type": "integer", "minimum": 1, "maximum": 200, "description": "lines 的行数，默认 20"},
                "column_offset": {"type": "integer", "minimum": 0, "description": "lines 续读时起始行的字符偏移，默认 0"},
                "keyword": {"type": "string", "minLength": 1, "maxLength": 256, "description": "keyword 模式的单行字面关键词，区分大小写"},
                "context_lines": {"type": "integer", "minimum": 0, "maximum": 10, "description": "keyword 命中上下各返回的行数，默认 2"},
                "tool_call_id": {"type": "string", "description": "arguments 模式的调用 ID"},
                "run_id": {"type": "string", "description": "指定调用所在运行，可传 current；省略时调用 ID 必须唯一"}
            }
        }),
    }
}
