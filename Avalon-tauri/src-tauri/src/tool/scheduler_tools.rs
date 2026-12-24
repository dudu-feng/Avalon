// 定时任务工具实现（给 agent 开放的双入口之一）
//
// create_scheduled_task / list_scheduled_tasks / delete_scheduled_task，
// 签名对齐 (args: &Value, store: &TaskStore) -> String（参考 memory_tools 带依赖注入）。
// 护栏由 TaskStore::create 统一兜底（prompt 长度 + agent 数量上限）。
// 参数扁平化：schedule_type（once/daily/weekly）+ schedule_value（时间点/时刻），降低 LLM 填错概率。

use serde_json::Value;

use crate::scheduler::{parse_schedule, TaskNotifyChannel, TaskSource, TaskStore};

/// 创建定时任务（source=Agent）。返回任务 id 或错误文本。
pub fn create_scheduled_task(args: &Value, store: &TaskStore) -> String {
    let Some(name) = args.get("name").and_then(Value::as_str) else {
        return "参数错误: 缺少 name 或类型应为字符串".to_string();
    };
    let Some(prompt) = args.get("prompt").and_then(Value::as_str) else {
        return "参数错误: 缺少 prompt 或类型应为字符串".to_string();
    };
    let Some(schedule_type) = args.get("schedule_type").and_then(Value::as_str) else {
        return "参数错误: 缺少 schedule_type（once / daily / weekly）".to_string();
    };
    let Some(schedule_value) = args.get("schedule_value").and_then(Value::as_str) else {
        return "参数错误: 缺少 schedule_value".to_string();
    };

    let schedule = match parse_schedule(schedule_type, schedule_value) {
        Ok(s) => s,
        Err(e) => return format!("参数错误: {e}"),
    };

    let notify_channel = match TaskNotifyChannel::parse(
        args.get("notify_channel")
            .and_then(Value::as_str)
            .unwrap_or("none"),
    ) {
        Ok(channel) => channel,
        Err(e) => return format!("参数错误: {e}"),
    };
    let notify_target = args.get("notify_target").and_then(Value::as_str);

    match store.create(
        TaskSource::Agent,
        name,
        prompt,
        schedule,
        notify_channel,
        notify_target,
    ) {
        Ok(task) => format!("已创建定时任务，id = {}", task.id),
        Err(e) => format!("创建定时任务失败: {e}"),
    }
}

/// 列出全部定时任务（供 agent 先查避免重复创建）
pub fn list_scheduled_tasks(_args: &Value, store: &TaskStore) -> String {
    let tasks = match store.checked_list() {
        Ok(tasks) => tasks,
        Err(error) => return format!("无法读取定时任务：{error}"),
    };
    if tasks.is_empty() {
        return "当前无定时任务".to_string();
    }
    let mut out = String::new();
    for (i, t) in tasks.iter().enumerate() {
        out.push_str(&format!(
            "[{}] id={} definition_revision={} name={} source={:?} schedule={:?} enabled={} notify_channel={:?} prompt={}",
            i + 1, t.id, t.definition_revision, t.name, t.source, t.schedule, t.enabled, t.notify_channel, t.prompt
        ));
        if i + 1 < tasks.len() {
            out.push('\n');
        }
    }
    out
}

/// 删除定时任务（agent 撤销自己创建的任务；不区分来源）
pub fn delete_scheduled_task(args: &Value, store: &TaskStore) -> String {
    let Some(task_id) = args.get("task_id").and_then(Value::as_str) else {
        return "参数错误: 缺少 task_id".to_string();
    };
    match store.delete(task_id) {
        Ok(()) => format!("已删除定时任务 {task_id}"),
        Err(e) => format!("删除定时任务失败: {e}"),
    }
}

/// 编辑定时任务（agent 修正自己或用户建的任务；不区分来源，id 不变）
pub fn update_scheduled_task(args: &Value, store: &TaskStore) -> String {
    let Some(task_id) = args.get("task_id").and_then(Value::as_str) else {
        return "参数错误: 缺少 task_id".to_string();
    };
    let Some(name) = args.get("name").and_then(Value::as_str) else {
        return "参数错误: 缺少 name 或类型应为字符串".to_string();
    };
    let Some(prompt) = args.get("prompt").and_then(Value::as_str) else {
        return "参数错误: 缺少 prompt 或类型应为字符串".to_string();
    };
    let Some(schedule_type) = args.get("schedule_type").and_then(Value::as_str) else {
        return "参数错误: 缺少 schedule_type（once / daily / weekly）".to_string();
    };
    let Some(schedule_value) = args.get("schedule_value").and_then(Value::as_str) else {
        return "参数错误: 缺少 schedule_value".to_string();
    };

    let schedule = match parse_schedule(schedule_type, schedule_value) {
        Ok(s) => s,
        Err(e) => return format!("参数错误: {e}"),
    };

    let expected_revision = match args.get("expected_revision") {
        None => None,
        Some(value) => match value.as_u64() {
            Some(revision) => Some(revision),
            None => return "参数错误: expected_revision 应为非负整数".into(),
        },
    };
    let notify_channel = match args.get("notify_channel") {
        None => None,
        Some(Value::String(raw)) if !raw.trim().is_empty() => match TaskNotifyChannel::parse(raw) {
            Ok(channel) => Some(channel),
            Err(e) => return format!("参数错误: {e}"),
        },
        Some(_) => {
            return "参数错误: notify_channel 应为 none / desktop / feishu / qq；省略表示保留"
                .into()
        }
    };
    let notify_target = match args.get("notify_target") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(target)) => Some(Some(target.as_str())),
        Some(_) => return "参数错误: notify_target 应为字符串或 null".into(),
    };

    match store.update_definition(
        task_id,
        expected_revision,
        name,
        prompt,
        schedule,
        notify_channel,
        notify_target,
    ) {
        Ok(task) => format!(
            "已更新定时任务 {}（{}），definition_revision={}",
            task.id, task.name, task.definition_revision
        ),
        Err(e) => {
            if let Some(conflict) = e.downcast_ref::<crate::scheduler::store::DefinitionConflict>()
            {
                let t = &conflict.latest;
                // 版本与必要定义可见；不扩大列表原有收件目标的可见范围。
                let latest = serde_json::json!({"id":t.id,"definition_revision":t.definition_revision,"name":t.name,"prompt":t.prompt,"schedule":t.schedule,"enabled":t.enabled,"notify_channel":t.notify_channel});
                format!("更新定时任务失败: {e}；最新定义={latest}；请重新核对，不要自动重试")
            } else {
                format!("更新定时任务失败: {e}")
            }
        }
    }
}
