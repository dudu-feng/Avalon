// 定时任务工具 schema。

use serde_json::json;

use super::ToolDef;

/// 定时任务工具定义（仅注入 TaskStore 时暴露，3 个）
pub(crate) fn scheduler_tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "create_scheduled_task",
            description: "创建一个定时任务（在指定时间自动执行一次对话）。schedule_type 为 once/daily/weekly；once 的 schedule_value 形如 'YYYY-MM-DD HH:MM'，daily 为 'HH:MM'，weekly 为 'N HH:MM'（N=1 周一 .. 7 周日）".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "任务名称（简短标题）"},
                    "prompt": {"type": "string", "description": "任务内容（每次触发时喂给 agent 的输入）"},
                    "schedule_type": {"type": "string", "enum": ["once", "daily", "weekly"], "description": "触发方式"},
                    "schedule_value": {"type": "string", "description": "触发时间：once=YYYY-MM-DD HH:MM；daily=HH:MM；weekly=N HH:MM"},
                    "notify_channel": {"type": "string", "enum": ["none", "desktop", "feishu", "qq"], "description": "结果通知渠道：none 只写入会话；desktop 桌面通知；feishu / qq 发给主人。任务内容已自行通知时选 none"},
                    "notify_target": {"type": "string", "description": "可选通知目标（飞书 chat_id/open_id、QQ openid 或 group:群id）；缺省发给主人"}
                },
                "required": ["name", "prompt", "schedule_type", "schedule_value"]
            }),
        },
        ToolDef {
            name: "list_scheduled_tasks",
            description: "列出全部定时任务（id、definition_revision、名称、来源、触发时间、内容、启用及通知渠道），供查重和条件更新；不返回收件目标".to_string(),
            parameters: json!({ "type": "object", "properties": {} }),
        },
        ToolDef {
            name: "delete_scheduled_task",
            description: "删除指定 id 的定时任务".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task_id": {"type": "string", "description": "任务 id"}
                },
                "required": ["task_id"]
            }),
        },
        ToolDef {
            name: "update_scheduled_task",
            description: "编辑指定 id 的定时任务。先列表读取 definition_revision 并用 expected_revision 条件更新；冲突后核对最新定义，不自动重试。通知字段省略保留，none 显式关闭；切换渠道不沿用旧目标。schedule_type/schedule_value 格式同 create_scheduled_task".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task_id": {"type": "string", "description": "任务 id"},
                    "name": {"type": "string", "description": "任务名称（简短标题）"},
                    "prompt": {"type": "string", "description": "任务内容（每次触发时喂给 agent 的输入）"},
                    "schedule_type": {"type": "string", "enum": ["once", "daily", "weekly"], "description": "触发方式"},
                    "schedule_value": {"type": "string", "description": "触发时间：once=YYYY-MM-DD HH:MM；daily=HH:MM；weekly=N HH:MM"},
                    "expected_revision": {"type": "integer", "minimum": 0, "description": "列表返回的 definition_revision，锁内核对；冲突后不得盲目重试"},
                    "notify_channel": {"type": "string", "enum": ["none", "desktop", "feishu", "qq"], "description": "省略保留原渠道；none 关闭并清目标；切换渠道而省略目标时恢复默认主人"},
                    "notify_target": {"type": ["string", "null"], "description": "同渠道省略保留；空串/null 清为默认主人；跨渠道必须重新明确目标，不能沿用旧 ID"}
                },
                "required": ["task_id", "name", "prompt", "schedule_type", "schedule_value"]
            }),
        },
    ]
}
