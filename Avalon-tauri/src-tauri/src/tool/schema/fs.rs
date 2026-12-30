// 基础文件 / 终端工具 schema。

use serde_json::json;

use super::ToolDef;
use super::super::sandbox::Sandbox;

pub(crate) fn import_reply_image_def(sb: &Sandbox) -> ToolDef {
    ToolDef {
        name: "import_reply_image",
        description: format!(
            "主人要求在当前对话发送工作区已有图片时，用 file_path 登记 PNG 或 JPEG（每份最多 10 MiB）。返回本轮 artifact_id，再调用 attach_file 将图片附到当前回复；桌面显示可点击的预览图，飞书和企业微信发送原生图片。当前允许的工作区：{}",
            sb.roots_hint()
        ),
        parameters: json!({"type":"object", "additionalProperties":false, "properties": {
            "file_path": {"type":"string", "description":"主人指定的工作区图片路径"}
        }, "required":["file_path"]}),
    }
}

pub(crate) fn import_reply_file_def(sb: &Sandbox) -> ToolDef {
    ToolDef {
        name: "import_reply_file",
        description: format!("主人要求在当前企微对话发送工作区已有文件时，用 file_path 登记文档、图片或媒体，单份最多 10 MiB。再用返回的 artifact_id 调用 attach_file，勿重复主动发送。允许的工作区为{}", sb.roots_hint()),
        parameters: json!({"type":"object", "additionalProperties":false, "properties": {
            "file_path": {"type":"string", "description":"主人指定的工作区文件路径"}
        }, "required":["file_path"]}),
    }
}

pub(crate) fn desktop_delivery_defs() -> [ToolDef; 2] {
    [
        ToolDef {
            name: "create_reply_file",
            description: "生成准备交付到当前对话的文本文件。支持 CSV、Markdown 和 TXT。返回本轮 artifact_id，之后调用 attach_file 将文件附到回复。".into(),
            parameters: json!({"type":"object", "additionalProperties":false, "properties": {
                "name": {"type":"string", "description":"带扩展名的文件名"},
                "content": {"type":"string", "description":"文件全文"}
            }, "required":["name","content"]}),
        },
        ToolDef {
            name: "attach_file",
            description: "将本轮受信输入或附件准备工具返回的 artifact_id 加入当前会话的回复。允许只回复附件。登记不代表渠道已经收到。".into(),
            parameters: json!({"type":"object", "additionalProperties":false, "properties": {
                "artifact_id": {"type":"string", "description":"本轮签发的文件引用"},
                "caption": {"type":"string", "maxLength":200, "description":"可选附件说明"}
            }, "required":["artifact_id"]}),
        },
    ]
}

/// 基础文件/终端工具定义（5 个，固定注册）。
/// 描述随沙箱配置变化 —— 用户改了工作区，模型下一轮看到的就是新边界
pub(crate) fn tool_defs(sb: &Sandbox) -> Vec<ToolDef> {
    let scope = format!("只能访问工作区内的路径，当前工作区：{}", sb.roots_hint());
    vec![
        ToolDef {
            name: "read_file",
            description: format!("按已知路径读取单个文件，有大小上限。{scope}"),
            parameters: json!({
                "type": "object",
                "properties": {
                    "file_path": {"type": "string", "description": "文件路径"}
                },
                "required": ["file_path"]
            }),
        },
        ToolDef {
            name: "write_file",
            description: format!("创建或覆盖写入文件，父目录会自动创建。{scope}"),
            parameters: json!({
                "type": "object",
                "properties": {
                    "file_path": {"type": "string", "description": "文件路径"},
                    "content": {"type": "string", "description": "文件内容"}
                },
                "required": ["file_path", "content"]
            }),
        },
        ToolDef {
            name: "delete_file",
            description: format!("删除指定文件。{scope}"),
            parameters: json!({
                "type": "object",
                "properties": {
                    "file_path": {"type": "string", "description": "文件路径"}
                },
                "required": ["file_path"]
            }),
        },
        ToolDef {
            name: "run_shell_command",
            // 「不经过 shell」必须写进描述里。否则模型会按惯例拼 `a && b`、
            // 用 > 重定向，然后对着一个「参数被当成字面量」的怪结果反复试
            description: format!(
                "执行一条系统命令并返回输出。命令不经过 shell 解释：参数必须逐个放进 args 数组，\
                 && || | > < ; 等符号不起作用，无法使用管道、重定向和命令拼接。\
                 需要读写文件请用 read_file / write_file。当前允许的命令：{}",
                sb.allowlist_hint()
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "命令名本身，不带路径、不带参数，例如 ping"},
                    "args": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "参数列表，每个参数一项，例如 [\"-n\", \"1\", \"127.0.0.1\"]"
                    }
                },
                "required": ["command"]
            }),
        },
        ToolDef {
            name: "get_directory_contents",
            description: format!("获取目录下的文件和子目录。{scope}"),
            parameters: json!({
                "type": "object",
                "properties": {
                    "directory_path": {"type": "string", "description": "目录路径"}
                },
                "required": ["directory_path"]
            }),
        },
    ]
}
