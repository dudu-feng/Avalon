// 记忆检索工具实现
//
// search_session_memory：接入 vector::MemoryIndex 检索契约，供大模型查询历史会话记忆。
// 参数：query（必填）、mode（semantic/keyword/hybrid，缺省取配置 session_memory.search_mode）、
// topk（默认 5，上限 20）、time_range（可选，YYYY-MM-DD 或 YYYY-MM-DD,YYYY-MM-DD）。
// 检索走三模式 + 时间过滤，命中结果按卡片格式返回，详情用 read_memory_chunk 读取。
//
// read_memory_chunk：按 doc_id 读取块详情（mode=chunk）或原始会话转录（mode=raw）。

use serde_json::Value;

use crate::config::SearchMode;
use crate::vector::doc::parse_doc_id;
use crate::vector::{MemoryHit, MemoryIndex};

/// 默认检索条数（InMemoryStore.search_impl 内部还会 clamp 到 [1, 20]）
const DEFAULT_TOPK: u64 = 5;
/// 命中卡片里摘要的字符上限
const CARD_SUMMARY_CHARS: usize = 160;
/// 原始转录返回的字符上限
const RAW_TRANSCRIPT_CHARS: usize = 6_000;

/// search_session_memory 工具：查询历史会话记忆
/// `default_mode` 为 mode 参数缺省时的兜底，由调用方（ToolSet）从配置读入。
pub fn search_session_memory(
    args: &Value,
    memory: &dyn MemoryIndex,
    default_mode: SearchMode,
    session_root: Option<&std::path::Path>,
) -> String {
    let Some(query) = args.get("query").and_then(Value::as_str) else {
        return "参数错误: 缺少 query 或类型应为字符串".to_string();
    };
    let query = query.trim();
    if query.is_empty() {
        return "参数错误: query 不能为空".to_string();
    }

    let Some(mode) = parse_search_mode(args.get("mode").and_then(Value::as_str), default_mode)
    else {
        return "参数错误: mode 应为 semantic / keyword / hybrid".to_string();
    };

    let topk = args
        .get("topk")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TOPK) as usize;
    let time_range = args.get("time_range").and_then(Value::as_str).unwrap_or("");

    let rows = session_root
        .and_then(|root| crate::dream::store::load(root).ok())
        .unwrap_or_default();
    let limit = topk.clamp(1, 20);
    let count = if rows.iter().any(|r| !r.revoked && r.summary.is_some()) {
        20
    } else {
        limit
    };
    match memory.search(query, mode, count, time_range) {
        Ok(hits) if hits.is_empty() => "未检索到相关记忆".to_string(),
        Ok(mut hits) => {
            crate::dream::store::fold(&mut hits, &rows);
            hits.truncate(limit);
            format_hits(&hits, session_root)
        }
        Err(e) => format!("记忆检索失败: {e}"),
    }
}

/// read_memory_chunk 工具：按 doc_id 读取块详情或原始会话转录。
///
/// mode="chunk"（默认）返回落库的完整 description；
/// mode="raw" 读取 history/{session}/raw/{chunk}.json，并渲染成对话转录。
pub fn read_memory_chunk(
    args: &Value,
    memory: &dyn MemoryIndex,
    session_root: Option<&std::path::Path>,
) -> String {
    let Some(doc_id) = args.get("doc_id").and_then(Value::as_str) else {
        return "参数错误: 缺少 doc_id 或类型应为字符串".to_string();
    };
    let doc_id = doc_id.trim();
    if doc_id.is_empty() {
        return "参数错误: doc_id 不能为空".to_string();
    }
    let mode = args
        .get("mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("chunk")
        .to_ascii_lowercase();
    if mode != "chunk" && mode != "raw" {
        return "参数错误: mode 应为 chunk 或 raw".to_string();
    }

    let (session_id, chunk) = parse_doc_id(doc_id);
    if mode == "chunk" {
        return match memory.get(doc_id) {
            Ok(Some(doc)) => {
                let mut out = format!("[记忆详情] {doc_id}\n时间：{}", doc.timestamp);
                if !doc.keywords.is_empty() {
                    out.push_str(&format!("\n关键词：{}", doc.keywords.join("、")));
                }
                out.push_str(&format!("\n---\n{}", doc.description));
                out
            }
            Ok(None) => format!("记忆详情不存在: {doc_id}"),
            Err(e) => format!("读取记忆详情失败: {e}"),
        };
    }

    // raw 模式：阶段记忆没有独立原始转录
    if chunk.starts_with("merged_") {
        return "阶段记忆没有独立原始会话；请检索其 merged_from_chunks 对应的普通块。".to_string();
    }
    // 只允许普通数字块，防止 doc_id 被构造成路径穿越
    if !chunk.chars().all(|c| c.is_ascii_digit())
        || session_id.is_empty()
        || session_id.contains(['/', '\\'])
        || session_id.contains("..")
    {
        return "参数错误: doc_id 非法".to_string();
    }
    let Some(root) = session_root else {
        return "记忆详情未配置会话目录".to_string();
    };
    let path = root
        .join("history")
        .join(&session_id)
        .join("raw")
        .join(format!("{chunk}.json"));
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) => return format!("读取记忆详情失败: {}: {e}", path.display()),
    };
    let messages = match serde_json::from_str::<crate::session::store::RawChunkContent>(&content) {
        Ok(raw) => raw.into_messages(),
        Err(e) => return format!("读取记忆详情失败: 解析 {}: {e}", path.display()),
    };
    let transcript = crate::session::compress::build_transcript(&messages);
    let mut out = format!(
        "[原始会话] {doc_id}\n条数：{}\n---\n{}",
        messages.len(),
        clip(&transcript, RAW_TRANSCRIPT_CHARS)
    );
    if transcript.chars().count() > RAW_TRANSCRIPT_CHARS {
        out.push_str("\n[已按上限截断]");
    }
    out
}

fn clip(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{out}…")
    } else {
        out
    }
}

/// 字符串 → 检索模式（大小写不敏感，缺省/空串用 default，非法值返回 None）
pub fn parse_search_mode(mode: Option<&str>, default: SearchMode) -> Option<SearchMode> {
    match mode.map(str::trim).filter(|s| !s.is_empty()) {
        None => Some(default),
        Some(s) => match s.to_ascii_lowercase().as_str() {
            "semantic" => Some(SearchMode::Semantic),
            "keyword" => Some(SearchMode::Keyword),
            "hybrid" => Some(SearchMode::Hybrid),
            _ => None,
        },
    }
}

/// 命中结果 → 卡片文本。
///
/// 只返回摘要片段与定位信息，完整正文与原始会话通过 read_memory_chunk 读取，
/// 避免一次检索把多块全文塞进上下文。
pub fn format_hits(hits: &[MemoryHit], session_root: Option<&std::path::Path>) -> String {
    let mut out = String::new();
    for (i, h) in hits.iter().enumerate() {
        let (session_id, chunk) = parse_doc_id(&h.doc_id);
        let archived = session_root
            .map(|root| {
                root.join("history")
                    .join(&session_id)
                    .join("chunks")
                    .join(format!("{chunk}.json"))
                    .is_file()
            })
            .unwrap_or(false);
        let summary = h
            .description
            .lines()
            .take(2)
            .collect::<Vec<_>>()
            .join(" / ");
        out.push_str(&format!(
            "[{}] {}（{}）\n时间：{}\n摘要：{}",
            i + 1,
            h.doc_id,
            if archived { "已归档" } else { "近期" },
            h.timestamp,
            clip(&summary, CARD_SUMMARY_CHARS)
        ));
        if !h.keywords.is_empty() {
            out.push_str(&format!("\n关键词：{}", h.keywords.join("、")));
        }
        out.push_str("\n\n");
    }
    out.trim_end().to_string()
}
