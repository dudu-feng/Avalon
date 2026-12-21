// 模型仅查看已启用核心，并局部维护允许编辑的正文；桌面保留结构管理。

use anyhow::{anyhow, Result};
use serde_json::Value;

use crate::soul::{EntryCategory, EntryKind, SoulEntry, SoulMutation, SoulRegistry};

fn kind_str(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::System => "system",
        EntryKind::Seed => "seed",
        EntryKind::User => "user",
    }
}

fn cat_str(cat: EntryCategory) -> &'static str {
    match cat {
        EntryCategory::Soul => "soul",
        EntryCategory::Profile => "profile",
    }
}

fn permission(entry: &SoulEntry) -> &'static str {
    if !entry.enabled {
        "已停用"
    } else if entry.agent_editable {
        "可编辑"
    } else {
        "只读"
    }
}

pub fn list_soul_entries(registry: &SoulRegistry) -> String {
    match registry.list_visible() {
        Ok(entries) => {
            let lines: Vec<_> = entries
                .iter()
                .filter(|e| e.enabled)
                .map(|e| {
                    let count = registry
                        .get(&e.id)
                        .map(|d| d.content.chars().count().to_string())
                        .unwrap_or_else(|_| "正文不可读".to_string());
                    format!(
                        "- [{}|{}|{}] {} (id: {}, {}字符)",
                        kind_str(e.kind),
                        cat_str(e.category),
                        permission(e),
                        e.title,
                        e.id,
                        count
                    )
                })
                .collect();
            format!("当前灵魂条目：\n{}", lines.join("\n"))
        }
        Err(e) => format!("灵魂条目读取失败: {e}"),
    }
}

pub fn get_soul_entry(args: &Value, registry: &SoulRegistry) -> String {
    let Some(id) = args.get("id").and_then(Value::as_str) else {
        return "参数错误: 缺少 id".to_string();
    };
    match registry.get(id) {
        Ok(d) if d.entry.kind != EntryKind::System && d.entry.enabled => format!(
            "条目「{}」[{}|{}]（id: {}）：\n{}",
            d.entry.title,
            cat_str(d.entry.category),
            permission(&d.entry),
            d.entry.id,
            d.content
        ),
        Ok(_) => "灵魂条目读取失败: 系统或停用条目不对工具展示".to_string(),
        Err(e) => format!("灵魂条目读取失败: {e}"),
    }
}

fn text<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("缺少字符串参数 {key}"))
}

/// 只回报状态和长度，不把修改后的全文重复放回上下文。
fn summary(mutation: SoulMutation<SoulEntry>, registry: &SoulRegistry) -> SoulMutation<String> {
    let state = if mutation.changed {
        "changed"
    } else {
        "unchanged"
    };
    mutation.map(|entry| {
        let count = registry.get(&entry.id).map(|d| d.content.chars().count());
        let mut output = format!("{state}: 条目「{}」（id: {}，{}）", entry.title, entry.id, permission(&entry));
        if let Ok(count) = count {
            output.push_str(&format!("，当前 {count} 字符"));
        }
        // 软预算按启用正文总量计算；已知初始化占位符不计入。
        if let Ok(entries) = registry.list_visible_summaries() {
            let mut total = 0;
            let mut complete = true;
            for e in entries.iter().filter(|e| e.entry.enabled && e.entry.category == entry.category) {
                match e.char_count {
                    Some(count) => total += count,
                    None => complete = false,
                }
            }
            let budget = entry.category.soft_char_budget();
            if total > budget {
                output.push_str(&format!("。该分类已启用正文共 {total} 字符，超过建议的 {budget} 字符，请优先合并重复信息，保留稳定结论"));
            }
            if !complete {
                output.push_str("。部分正文不可读，长度统计不完整");
            }
        }
        output
    })
}

pub fn edit_soul_entry(args: &Value, registry: &SoulRegistry) -> Result<SoulMutation<String>> {
    let mutation = registry.edit_by_agent(
        text(args, "id")?,
        text(args, "old_text")?,
        text(args, "new_text")?,
    )?;
    Ok(summary(mutation, registry))
}

pub fn append_soul_entry(args: &Value, registry: &SoulRegistry) -> Result<SoulMutation<String>> {
    let mutation = registry.append_by_agent(text(args, "id")?, text(args, "text")?)?;
    Ok(summary(mutation, registry))
}
