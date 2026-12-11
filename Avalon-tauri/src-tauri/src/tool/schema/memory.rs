// 记忆检索工具 schema。

use serde_json::json;

use super::ToolDef;

/// 记忆检索工具定义（仅注入 memory 后端时暴露）
pub(crate) fn memory_tool_def() -> ToolDef {
    ToolDef {
        name: "search_session_memory",
        description: "查询历史会话的压缩记忆卡片（不是原文）。需要细节时再用 read_memory_chunk 读取。".to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "检索关键词/问题"},
                "mode": {
                    "type": "string",
                    "enum": ["semantic", "keyword", "hybrid"],
                    "description": "检索模式（可选，缺省取配置）"
                },
                "topk": {"type": "integer", "description": "返回条数（可选，默认 5）"},
                "time_range": {
                    "type": "string",
                    "description": "时间范围 YYYY-MM-DD 或 YYYY-MM-DD,YYYY-MM-DD（可选）"
                }
            },
            "required": ["query"]
        }),
    }
}

/// 记忆详情工具定义：按 doc_id 读取完整块描述或原始会话转录
pub(crate) fn read_memory_chunk_def() -> ToolDef {
    ToolDef {
        name: "read_memory_chunk",
        description: "按 doc_id 读取一条记忆的完整内容；mode=raw 可读取该块对应的原始会话转录。".to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "doc_id": {
                    "type": "string",
                    "description": "search_session_memory 返回的 doc_id"
                },
                "mode": {
                    "type": "string",
                    "enum": ["chunk", "raw"],
                    "description": "chunk=完整压缩块（默认），raw=原始会话转录"
                }
            },
            "required": ["doc_id"]
        }),
    }
}
