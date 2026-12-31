// 日记工具仅返回按需查询结果，不参与核心提示词组装。

use super::ToolDef;
use serde_json::{json, Value};

pub(crate) fn diary_tool_defs() -> Vec<ToolDef> {
    let id = json!({"type":"string","description":"日记 ID，由列表、搜索或创建结果取得"});
    let revision = json!({"type":"integer","minimum":1,"description":"已读取的版本，冲突时重新读取后再决定修改"});
    let page = json!({"type":"integer","minimum":1,"default":1});
    let page_size = json!({"type":"integer","minimum":1,"maximum":30,"default":10});
    let time = json!({"type":"string","format":"date-time","description":"RFC3339 时间，按创建时间筛选；from 包含，to 不包含"});
    let make = |name, description: &str, properties: Value, required: &[&str]| ToolDef {
        name,
        description: description.to_string(),
        parameters: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
    };
    vec![
        make("list_diary_entries", "按创建时间倒序分页浏览日记目录，仅返回元数据。", json!({"page":page,"page_size":page_size,"from":time,"to":time}), &[]),
        make("search_diary_entries", "需要查阅自己记下的内容时，按关键词搜索日记标题和正文。空白分隔的词须全部命中，返回短摘录。", json!({"query":{"type":"string","minLength":1},"page":page,"page_size":page_size,"from":time,"to":time}), &["query"]),
        make("get_diary_entry", "分段读取日记，偏移按字符计。续读使用返回的 next_offset 和同一 revision。", json!({"id":id,"offset":{"type":"integer","description":"起始偏移，按 Unicode 字符计","minimum":0,"default":0},"limit":{"type":"integer","description":"最多读取的 Unicode 字符数","minimum":1,"maximum":6000,"default":2000},"revision":revision}), &["id"]),
        make("create_diary_entry", "写一篇日记，记下你认为值得记录的事，也可以用来备忘。内容和写法由你决定。日记可按需查阅，不会自动加入每轮对话。", json!({"title":{"type":"string","minLength":1},"content":{"type":"string","minLength":1}}), &["title","content"]),
        make("append_diary_entry", "在已有日记末尾补写一段内容。使用当前版本，末尾已有相同段落时不重复写入。", json!({"id":id,"revision":revision,"text":{"type":"string","minLength":1}}), &["id","revision","text"]),
        make("update_diary_entry", "修订日记标题或替换完整正文。替换正文前需读完当前版本，避免用片段覆盖全文。", json!({"id":id,"revision":revision,"title":{"type":"string","minLength":1},"content":{"type":"string","minLength":1}}), &["id","revision"]),
        make("delete_diary_entry", "仅在用户明确要求删除指定日记时调用。将该篇移入回收目录，保留原文。", json!({"id":id,"revision":revision}), &["id","revision"]),
    ]
}
