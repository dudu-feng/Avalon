// 各渠道主动发送工具 schema。

use super::ToolDef;
use serde_json::{json, Value};

fn attachments() -> Value {
    json!({
        "type":"array", "maxItems":4,
        "description":"可选附件列表，每项只填 file_path 或 artifact_id",
        "items": {"type":"object", "additionalProperties":false, "properties": {
            "file_path": {"type":"string", "description":"工作区内已有文件的路径"},
            "artifact_id": {"type":"string", "description":"本轮输入或附件准备工具签发的文件引用"}
        }}
    })
}

fn parameters(qq: bool) -> Value {
    let mut schema = json!({
        "type": "object", "additionalProperties": false,
        "properties": {
            "chat_id": {"type":"string", "description": if qq {
                "可选：用户或群 openid；省略时发送给通讯录中的 QQ 主人，不是 QQ 号"
            } else {
                "可选：oc_ 开头的会话 ID 或 ou_ 开头的用户 Open ID；省略时发送给通讯录中的飞书主人"
            }},
            "text": {"type":"string", "description":"可选正文，支持 Markdown；与 attachments 至少提供一项非空内容"},
            "attachments": attachments(),
            "quote_message_id": {"type":"string", "description": if qq {
                "可选：引用目标会话中的消息索引，REFIDX_ 开头"
            } else {
                "可选：回复目标会话中的消息 ID，om_ 开头；引用时须指定 oc_ 会话 ID"
            }}
        }, "required": []
    });
    if qq {
        schema["properties"]["chat_type"] = json!({"type":"string", "enum":["group","c2c"],
            "description":"指定 chat_id 时必填：group=群聊，c2c=私聊；省略目标时默认主人私聊"});
    }
    schema
}

pub(crate) fn feishu_tool_defs() -> Vec<ToolDef> {
    vec![ToolDef {
        name: "feishu_send_to",
        description: "通过飞书发送文字、图片或文件，可组合正文和最多 4 份附件。省略 chat_id 默认发给通讯录中的飞书主人，也可指定会话或用户。file_path 读取工作区原件，artifact_id 使用本轮文件引用，单份最多 10 MiB。支持 PNG/JPEG 原生图片及常见文档、文本、归档和音视频文件。无需桌面审批，渠道须运行，上传需要 im:resource 权限。成功表示平台已接收，结果未确认时先核对渠道，勿自动重发。正在进行的飞书对话会自动回复，本工具用于主动通知、跨渠道或额外发送，避免重复投递。".into(),
        parameters: parameters(false),
    }]
}

pub(crate) fn qq_tool_defs() -> Vec<ToolDef> {
    vec![ToolDef {
        name: "qq_send_to",
        description: "通过 QQ 发送文字或附件，可组合正文和最多 4 份附件。省略 chat_id 默认发给通讯录中的 QQ 主人，指定目标须同时提供 chat_type。附件支持 PNG/JPEG 图片、MP4 视频和 SILK 语音，单份严格小于 5 MiB；QQ 普通文件尚未开放。file_path 读取工作区原件，artifact_id 使用本轮文件引用。无需桌面审批，渠道须运行，主动消息受平台额度和近期互动限制。结果未确认时勿自动重发。正在进行的 QQ 对话会自动回复，避免重复投递。".into(),
        parameters: parameters(true),
    }]
}

pub(crate) fn wecom_tool_defs() -> Vec<ToolDef> {
    vec![ToolDef {
        name: "wecom_send_to",
        description: "通过企业微信主动发送文字、Markdown、图片和文件，正文与附件至少提供一项。最多 4 份，每份不超过 10 MiB。支持工作区文件或本轮文件引用。省略目标默认发给当前机器人绑定的主人。也可指定成员或群聊，无需登记通讯录或加入接收名单。须已连接且目标会话曾给机器人发过消息。当前对话会自动回复，仅在需要主动通知、跨渠道或额外发送时使用。暂不支持引用。成功表示平台已接收，结果未确认时勿自动重发。".into(),
        parameters: json!({
            "type":"object", "additionalProperties":false,
            "properties":{
                "attachments": attachments(),
                "text":{"type":"string","description":"可选正文，最多 20480 个 UTF-8 字节"},
                "chat_id":{"type":"string","description":"成员原始 userid 或群聊原始 chatid，与 chat_type 一起填写。不要填通讯录规范 ID"},
                "chat_type":{"type":"string","enum":["single","group"],"description":"single 为私聊，group 为群聊。默认发给主人时两项目标参数都省略"}
            },"required":[]
        }),
    }]
}
