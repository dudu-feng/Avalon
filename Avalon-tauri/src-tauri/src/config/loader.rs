// 配置文件的加载 / 保存 / 校验 / 默认模板
//
// 只与磁盘 IO 和 toml 序列化打交道，不持有运行时状态。

use std::fs;
use std::path::PathBuf;

use std::collections::HashSet;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::paths::locate_config;
use super::types::*;

/// 默认 Avalon-config.toml 模板（首次启动时生成，也是 default_config 的唯一来源）
pub const DEFAULT_TEMPLATE: &str = r#"# ============================================================
#  Avalon 应用配置
# ============================================================

# 当前活跃模型（指向下方 [[models]] 中的 name）
active_model = "deepseek"

# ============================================================
#  路径配置（配置驱动：留空 = 按约定自动推导）
# ============================================================
[paths]
# 共享数据根目录（会话记忆/向量库/模型）。留空 = 项目根下的 data/
# 提示：Windows 绝对路径请用正斜杠（f:/Avalon/data），反斜杠在 TOML 中是转义符
data_root = ""
# 文件存放目录（普通文件/临时文件）。留空 = data_root/file
# 普通文件按 file_root/YYYY-MM-DD/ 归档，图片按 file_root/image/YYYY-MM-DD/ 归档
file_root = ""

# ============================================================
#  LLM 模型列表（连接/鉴权/模型名逐模型独立）
# ============================================================
[[models]]
name = "deepseek"                         # 唯一标识（切换锚点）
url = "https://api.deepseek.com"          # OpenAI 兼容 API 基础 URL
key = ""                                  # API Key（支持环境变量 AVALON_LLM_API_KEY 覆盖）
modelname = "deepseek-v4-flash"           # 实际模型名
supports_vision = false                   # 是否支持图片输入（多模态）
context_window = 128000                   # 上下文窗口（token），省略则回退 [session_memory]
max_output_tokens = 8192                  # 单次请求预留的最大输出 token，省略同上
tool_context_chain_merge = false          # 仅在 auto 模式且超出输入硬预算时允许合并工具链

# ============================================================
#  LLM 全局行为参数（所有模型共享）
# ============================================================
[llm]
chat_temperature = 0.7                    # 对话层温度
json_temperature = 0.1                    # JSON/动作层温度
timeout_secs = 120                        # 请求超时秒数

# ============================================================
#  Embedding 向量化配置
# ============================================================
[embedding]
mode = "local"                            # local | api
local_model = "bge-small-zh-v1.5"
device = "cpu"
load_mode = "lazy"                        # lazy | eager（懒加载 | 常驻热加载）
api_key = ""
api_model = "text-embedding-3-small"
api_base_url = ""

# ============================================================
#  会话记忆配置
# ============================================================
[session_memory]
compress_threshold = 0                    # 旧版绝对阈值；0 = 仅按下面的预算比例触发
max_chunks = 5                            # 压缩块超此数量触发阶段记忆合并
context_chunks = 5                        # 系统提示加载最近 N 个压缩块
preserve_recent_rounds = 2                # 压缩时保留最近 N 轮原文（0 = 全部压缩）
search_mode = "hybrid"                    # semantic | keyword | hybrid
context_window = 128000                   # 模型未单独配置时的上下文窗口兜底
max_output_tokens = 8192                  # 模型未单独配置时的输出预留兜底
safety_margin_ratio = 0.05                # 安全余量（最低 2048 token）
compress_trigger_ratio = 0.85             # 预估输入达到输入预算的 85% 时压缩
memory_budget_ratio = 0.08                # 长期记忆渲染的安全上限（不作为动态填充依据）
artifact_threshold_bytes = 2048           # 工具结果超过该字节数时落 artifact，只把预览放回上下文
tool_context_mode = "observe"             # observe 仅统计（默认），off 关闭，auto 自动精简
tool_context_budget_ratio = 0.15          # 高水位占输入预算的比例
tool_context_max_tokens = 24000           # 高水位上限
tool_context_low_water_ratio = 0.70       # 回落目标占高水位的比例
tool_context_emergency_ratio = 0.30       # 紧急水位占输入预算的比例

# ============================================================
#  Whisper 语音转写配置
# ============================================================
[whisper]
model_name = "medium"
device = "cpu"

# ============================================================
#  向量数据库配置
# ============================================================
[vector]
backend = "memory"                        # memory（自研轻量）| sqlite（预留扩展）

# ============================================================
#  飞书渠道（仅支持企业自建应用，商店应用无法使用长连接）
# ============================================================
[feishu]
reply_attachments = false                 # 允许主人私聊接收机器人附件
enabled = false                           # 开关，关闭时启动不建立任何连接
app_id = ""                               # cli_ 开头
app_secret = ""                           # 敏感（支持环境变量 AVALON_FEISHU_APP_SECRET 覆盖）
domain = "https://open.feishu.cn"         # Lark 国际版填 https://open.larksuite.com
group_require_mention = true              # 群聊需 @ 机器人才响应
show_thinking = false                     # 私聊与群聊均按开关展示思考与工具过程，不区分主人和非主人
allow_users = []                          # open_id 白名单，留空 = 不限制
# 主人 open_id 已迁入通讯录（设置 → 通讯录），由首次私聊自动记录
# 渠道排队分组：isolated 按聊天排队，unified 按渠道排队。所有来源共享 main 会话。
session_mode = "isolated"
# 图片消息先回一句询问，等用户下一条文字再一起处理；留空 = 收到图片立即处理
image_ack_text = "已收到图片，请问需要我做什么？可以直接回复你的问题，我会结合这张图回答。"
# 进度表情：在用户那条消息上标注处理进度，同一时刻只挂一个。
# 值必须是飞书的 emoji_type 枚举（OnIt / DONE / ERROR / Typing / THINKING …），
# 不能填 Unicode 字符，否则接口报 231001。任意一项留空 = 关闭该状态的标记。
queued_reaction = "OneSecond"             # 排队等待中
processing_reaction = "OnIt"              # 正在处理
done_reaction = "DONE"                    # 处理成功
failed_reaction = "ERROR"                 # 处理失败
rejected_reaction = "Sigh"                # 积压超限，本条不处理

# ============================================================
#  QQ 渠道（QQ 开放平台官方机器人 + WebSocket 长连接）
#  个人主体只能加入自己是群主/管理员的群，私聊需添加开发体验用户。
#  OneBot 11（NapCat 等）仅预留配置，默认不实现：非官方协议，存在封号风险。
# ============================================================
[qq]
enabled = false                           # 开关，关闭时启动不建立任何连接
backend = "official"                      # official（已实现）| onebot（仅预留，未实现）
# 渠道排队分组：isolated 按聊天排队，unified 按渠道排队。所有来源共享 main 会话。
session_mode = "isolated"
group_require_mention = true              # 群聊只响应 @ 机器人的消息
allow_users = []                          # openid 白名单，留空 = 不限制
# 主人 openid 已迁入通讯录（设置 → 通讯录），由首次私聊自动记录
image_ack_text = "已收到图片，请问需要我做什么？可以直接回复你的问题，我会结合这张图回答。"

[qq.official]
reply_attachments = false                 # 允许主人单聊接收机器人图片
app_id = ""                               # 开放平台 AppID
app_secret = ""                           # 敏感（支持环境变量 AVALON_QQ_APP_SECRET 覆盖）
sandbox = true                            # true = sandbox.api.sgroup.qq.com；false = api.bot.qq.com
intents = 33554432                        # GROUP_AND_C2C_EVENT = 1 << 25
stream_c2c = true                         # 单聊默认原生流式；未开通能力时自动退回非流式
timeout_secs = 30

[qq.onebot]
# 实验性预留：默认不实现，设置页不提供可用输入
ws_url = "ws://127.0.0.1:3001"
access_token = ""                         # 支持环境变量 AVALON_QQ_ONEBOT_TOKEN 覆盖
self_id = 0

# ============================================================
#  企业微信智能机器人（主人需在桌面配对；群聊需 @ 机器人）
# ============================================================
[wecom]
enabled = false
bot_id = ""
secret = ""                              # 支持环境变量 AVALON_WECOM_SECRET 覆盖
show_thinking = false                     # 主人私聊与群聊跟随开关展示思考与工具进度
reply_attachments = false                 # 允许主人在私聊和群聊中接收原生附件回复

# ============================================================
#  联网搜索（AnySearch）
#  开启后模型可主动搜索网页、读取网页正文。注意查询词会发往第三方服务。
# ============================================================
[search]
enabled = false                           # 开关，关闭时不向模型暴露搜索工具
api_key = ""                              # 敏感（支持环境变量 ANYSEARCH_API_KEY 覆盖）；留空 = 匿名，速率受限
base_url = "https://api.anysearch.com"
max_results = 5                           # 默认返回条数，接口上限 10
zone = ""                                 # cn / intl，留空由服务端判断
timeout_secs = 30
extract_limit = 8000                      # 网页正文截断字符数（接口最多返回 5 万，全塞进上下文会挤爆预算）

# ============================================================
#  Agent 基础工具沙箱（文件 / 终端）
#  限制对所有来源统一生效 —— 桌面端与飞书渠道同一套边界。
# ============================================================
[tool_execution]
parallel_enabled = false              # 试运行开关，仅允许独立文件读取并行
max_parallel = 4                      # 文件读取并发上限（1–4，1 为串行）

[tools]
# 文件工具（read_file / write_file / delete_file / get_directory_contents）
# 允许访问的根目录，读写同边界。三种写法含义不同：
#   整行不写   = 用默认工作区 data_root/workspace（推荐，换机器不用改）
#   写成 []    = 禁止全部文件操作
#   写成列表   = 只允许列出的目录及其子目录
# 提示：Windows 绝对路径请用正斜杠，反斜杠在 TOML 中是转义符
# workspace_roots = ["f:/我的项目", "f:/Avalon/data/workspace"]

# 终端 run_shell_command 可执行的命令白名单（裸命令名，不含路径与扩展名）。
# 留空 = 禁用终端。命令不经过 shell，参数逐个传递，
# 因此 && | > ; 等元字符没有任何特殊含义，也用不了管道与重定向。
#
# 只解析 .exe/.com，脚本包装（.bat/.cmd/.ps1）一律拒绝 —— 它们会重新拉起
# 解释器，等于绕开这里的全部限制。npm / yarn / conda 因此永远用不了。
#
# 往下面加命令前请想清楚这层性质：一旦放进解释器（python / node /
# powershell）或带插件机制的工具（git 的 -c core.pager、npm 的 run 脚本），
# 限制就从「防恶意」退化成「防误操作」—— 一行代码即可绕开工作区边界。
# 同理不建议加 findstr：它的 /f: 参数能读任意文件，而这功能 read_file 已覆盖。
# dir / type 加了也没用，它们是 cmd 内建命令，没有对应的可执行文件。
shell_allowlist = ["where", "ping", "ipconfig", "tasklist", "systeminfo", "hostname"]

# 非主人（群聊成员、陌生人）允许调用的工具名。默认空 = 完全无工具。
# 只有安全工具会生效：web_search、read_web_page、search_session_memory。
# 会话原文 list_session_history、read_session_history 仅对主人开放。
non_owner_allowlist = []

# ============================================================
#  视觉输入（图片理解）
#  开启后聊天输入框出现附件入口；图片会先本地缩放/去 EXIF，
#  再发送给视觉模型。图片内容会离开本机，请确认模型服务可信。
# ============================================================
[vision]
enabled = false                           # 开关，关闭时不注册图片入口
model = ""                                # 视觉模型，指向 models[].name；留空 = 活跃模型（需 supports_vision = true）
observe_mode = "always"                   # always = 首图生成并缓存观察；lazy = 需要时再生成
max_edge = 1568                           # 送模型前的最长边
max_bytes = 4194304                       # 编码后字节上限（4 MiB）
jpeg_quality = 85
detail = "auto"                           # auto / low / high；留空则不传该字段
timeout_secs = 60
concurrency = 2                           # 并发视觉调用上限
cache_ttl_days = 30                       # VLM/OCR 缓存保留天数，0 = 不自动清理
confirm_before_send = true                # 首次向某个视觉模型发送图片前弹确认

[vision.ocr]
enabled = false                           # 本地 OCR 工具（P2）
engine = "none"                           # none | onnx
min_confidence = 0.75                     # 低于该值在工具输出里标注低置信度
model_dir = ""                            # 模型目录；留空 = data_root/models/ocr
use_angle_cls = true                      # 方向分类器：倒置（180°）文本行先转正再识别；需 cls.onnx
cls_threshold = 0.9                       # 判定倒置的概率阈值

# ============================================================
#  心脏模块（Heart）
#  统一心跳、事件总线、状态快照与结构化日志。
#  正常情况下保持默认即可；调大 idle_interval 可进一步降低空闲功耗。
# ============================================================
[heart]
base_interval_secs = 30                   # 心搏基线，调度检查精度与此对齐
idle_interval_secs = 90                   # 空闲时健康探测 / 状态刷新周期
idle_after_ticks = 4                      # 连续多少个基线周期无活动后进入空闲
event_capacity = 256                      # 进程内事件总线容量
state_push_interval_ms = 500              # 前端状态推送最小间隔（合帧）
telemetry_enabled = true                  # 结构化事件写入 data/logs/telemetry/YYYY-MM-DD.jsonl
telemetry_max_file_mb = 20                # 单个 telemetry 文件大小上限
health_checks = ["channels", "data_dir", "heart_lag", "model_config"]
"#;

/// 加载配置：定位 → 不存在则生成默认模板 → 反序列化 → 回填 config_path → 环境变量覆盖
pub fn load() -> Result<AppConfig> {
    let config_path = locate_config()?;

    match fs::metadata(&config_path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            write_default(&config_path)?;
            log::info!(target: "config", "已生成默认配置文件: {}", config_path.display());
        }
        Err(e) => return Err(e).context("无法确认配置是否首次创建，原件未改动"),
    }

    let content = fs::read_to_string(&config_path)
        .with_context(|| format!("读取配置文件失败: {}", config_path.display()))?;

    let mut config: AppConfig = toml::from_str(&content)
        .with_context(|| format!("解析配置文件失败: {}", config_path.display()))?;

    config.config_path = config_path;

    migrate_legacy_llm(&content, &mut config)?;

    Ok(config)
}

/// 保存配置：序列化（跳过 config_path）并原子写回原文件。
///
/// 先写临时文件再 rename，与 scheduler/store.rs 的写法一致。裸 `fs::write` 的
/// truncate + write 不是原子的：设置页保存与后台线程（owner 自动填充）撞在一起时
/// 可能产出半截 TOML，下次启动解析失败就会兜底成默认配置，用户整份配置全丢。
#[cfg(test)]
pub fn save(config: &AppConfig) -> Result<()> {
    let content = toml::to_string_pretty(config).context("序列化配置失败")?;

    if let Some(parent) = config.config_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建配置目录失败: {}", parent.display()))?;
    }

    write_exclusive(&config.config_path, content.as_bytes())
}

/// 跨配置句柄使用独占写入协调，锁文件残留时保留并拒写。
pub(crate) fn write_checked(
    path: &std::path::Path,
    content: &[u8],
    expected: Option<&[u8]>,
) -> Result<()> {
    let lock = path.with_extension("toml.lock");
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
        .context("配置正由其他写入者使用或存在待核对锁，未覆盖")?;
    let result = write_verified(path, content, || {
        let current = match fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).context("核对配置原件失败"),
        };
        anyhow::ensure!(current.as_deref() == expected, "配置原件已变化，未覆盖");
        Ok(())
    });
    drop(file);
    let _ = fs::remove_file(lock);
    result
}

/// 独占临时件只清理本次自己建立的文件，不接管旧 `.toml.tmp`。
#[cfg(test)]
pub(crate) fn write_exclusive(path: &std::path::Path, content: &[u8]) -> Result<()> {
    write_verified(path, content, || Ok(()))
}

fn write_verified(
    path: &std::path::Path,
    content: &[u8],
    verify: impl FnOnce() -> Result<()>,
) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("toml.{:032x}.tmp", rand::random::<u128>()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .context("建立配置独占临时文件失败")?;
    let result = (|| -> Result<()> {
        file.write_all(content).context("写入配置临时文件失败")?;
        file.sync_all().context("同步配置临时文件失败")?;
        drop(file);
        verify()?;
        fs::rename(&tmp, path).context("替换配置文件失败")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// 校验配置完整性，返回警告列表
pub fn validate(config: &AppConfig) -> Vec<String> {
    let mut warnings = Vec::new();

    // 0. 飞书渠道：只在开关打开时才校验，关闭状态下留空是正常的
    if config.feishu.enabled {
        if config.feishu.app_id.is_empty() {
            warnings.push("飞书渠道已启用但 app_id 为空".to_string());
        }
        if config.feishu.app_secret.is_empty() {
            warnings.push("飞书渠道已启用但 app_secret 为空".to_string());
        }
        if config.feishu.domain.is_empty() {
            warnings.push("飞书渠道已启用但 domain 为空".to_string());
        }
    }

    // 0.1 QQ 渠道：OneBot 只有配置结构、没有实现，选了就必须明确告知
    if config.qq.enabled {
        if config.qq.backend == QqBackend::Onebot {
            warnings.push(
                "QQ 渠道选择了 onebot 后端，但该后端尚未实现；请改用 official，或先停用 QQ 渠道"
                    .to_string(),
            );
        } else {
            if config.qq.official.app_id.is_empty() {
                warnings.push("QQ 渠道已启用但 AppID 为空".to_string());
            }
            if config.qq.official.app_secret.is_empty() {
                warnings.push("QQ 渠道已启用但 AppSecret 为空".to_string());
            }
        }
    }

    // 企业微信仅在启用时检查，关闭状态允许空凭据。
    if config.wecom.enabled {
        if config.wecom.bot_id.trim().is_empty() {
            warnings.push("企业微信渠道已启用但 bot_id 为空".to_string());
        }
        if config.wecom.secret.trim().is_empty() {
            warnings.push("企业微信渠道已启用但 secret 为空".to_string());
        }
    }

    // 0.4 心脏配置：非法值会在构造时回落默认，这里提前提醒，避免用户以为改了生效
    if config.heart.base_interval_secs < 1 {
        warnings.push("heart.base_interval_secs 小于 1 秒，将按 1 秒处理".to_string());
    }
    if config.heart.idle_interval_secs < config.heart.base_interval_secs {
        warnings.push(
            "heart.idle_interval_secs 小于 base_interval_secs，空闲频率将回落到基线".to_string(),
        );
    }
    if config.heart.event_capacity < 16 {
        warnings.push("heart.event_capacity 小于 16，将按 16 处理".to_string());
    }

    // 0.5 工具沙箱：两条都只是提醒，不阻断启动 —— 用户可能就是想临时关掉某项。
    //     显式配成空（禁用）不告警，那是明确的意图；配了但不生效才需要说
    if !(1..=ToolExecutionConfig::MAX_FILE_READS).contains(&config.tool_execution.max_parallel) {
        warnings.push(format!(
            "tool_execution.max_parallel 超出范围，将限制在 1–{}",
            ToolExecutionConfig::MAX_FILE_READS
        ));
    }
    for root in config.workspace_roots() {
        if !root.is_dir() {
            warnings.push(format!(
                "工作区根目录不存在或不是目录，文件工具无法访问它: {}",
                root.display()
            ));
        }
    }
    for cmd in &config.tools.shell_allowlist {
        if crate::tool::resolve_allowed_command(cmd).is_none() {
            warnings.push(format!(
                "终端白名单里的 '{cmd}' 找不到对应的可执行文件（脚本包装 .bat/.cmd 不被支持），调用时会失败"
            ));
        }
    }
    // 非主人工具白名单只放行 NonOwnerSafe；写错或写入危险工具不会生效
    for name in &config.tools.non_owner_allowlist {
        if crate::tool::tool_scope(name) != crate::tool::ToolScope::NonOwnerSafe {
            warnings.push(format!(
                "non_owner_allowlist 中的 '{name}' 不是安全工具，非主人轮次不会放行"
            ));
        }
    }

    // 1. models 非空
    if config.models.is_empty() {
        warnings.push("未配置模型：请在 models 列表中添加至少一个模型".to_string());
        return warnings;
    }

    // 2. active_model 存在
    if !config.models.iter().any(|m| m.name == config.active_model) {
        warnings.push(format!(
            "active_model '{}' 不在模型列表中，已暂停模型调用，请明确选择接收服务",
            config.active_model
        ));
    }

    // 3. 每个模型字段非空 + name 唯一
    let mut seen = HashSet::new();
    for m in &config.models {
        if m.name.is_empty() {
            warnings.push("存在 name 为空的模型条目".to_string());
        }
        if !seen.insert(m.name.as_str()) {
            warnings.push(format!("模型 name '{}' 重复", m.name));
        }
        if m.url.is_empty() {
            warnings.push(format!("模型 '{}' 的 url 为空", m.name));
        }
        if m.key.is_empty() {
            warnings.push(format!("模型 '{}' 的 key 为空", m.name));
        }
        if m.modelname.is_empty() {
            warnings.push(format!("模型 '{}' 的 modelname 为空", m.name));
        }
    }

    // 4. 视觉配置：只在开关打开时校验
    if config.vision.enabled {
        if config.vision.model.trim().is_empty() {
            match config.active_model_config() {
                Some(m) if !m.supports_vision => warnings.push(format!(
                    "视觉已启用但未指定 [vision].model，且活跃模型 '{}' 未标记 supports_vision",
                    m.name
                )),
                None => warnings.push("视觉已启用但找不到活跃模型".to_string()),
                _ => {}
            }
        } else if let Some(m) = config
            .models
            .iter()
            .find(|m| m.name == config.vision.model.trim())
        {
            if !m.supports_vision {
                warnings.push(format!(
                    "视觉模型 '{}' 未标记 supports_vision = true，图片调用可能失败",
                    m.name
                ));
            }
        } else {
            warnings.push(format!("视觉模型 '{}' 不在模型列表中", config.vision.model));
        }
        if config.vision.ocr.enabled {
            match config
                .vision
                .ocr
                .engine
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "none" | "" => warnings.push("视觉 OCR 已启用但 engine = none".to_string()),
                "onnx" => {
                    // 模型是外部资产，缺失时工具不会注册；启动时就提示，免得调用时才报错。
                    // 字典不强制：RapidOCR 导出的 rec 模型自带字符表
                    let dir = config.ocr_model_dir();
                    let mut missing = false;
                    for file in ["det.onnx", "rec.onnx"] {
                        if !dir.join(file).is_file() {
                            missing = true;
                            warnings.push(format!(
                                "视觉 OCR 缺少模型文件: {}",
                                dir.join(file).display()
                            ));
                        }
                    }
                    // 方向分类是可选项：缺失只是不校正倒置文本，不影响工具注册
                    if !missing
                        && config.vision.ocr.use_angle_cls
                        && !dir.join("cls.onnx").is_file()
                    {
                        warnings.push(format!(
                            "视觉 OCR 已启用方向分类但缺少模型文件: {}（倒置文本将不做校正）",
                            dir.join("cls.onnx").display()
                        ));
                    }
                }
                other => warnings.push(format!("未知的 OCR 引擎: {other}")),
            }
        }
    } else if let Some(m) = config.active_model_config() {
        // 模型能力（supports_vision）和视觉总开关（[vision].enabled）分处设置页两栏，
        // 只开了前者时聊天页不会出现图片入口。这里明确提醒，免得以为是前端坏了
        if m.supports_vision {
            warnings.push(format!(
                "活跃模型 '{}' 已标记 supports_vision，但 [vision].enabled = false，聊天页不会显示图片入口",
                m.name
            ));
        }
    }

    warnings
}

/// 内存默认配置（加载失败时的兜底，不写盘）。
/// 默认值单一来源：直接解析 DEFAULT_TEMPLATE。
pub fn default_config() -> AppConfig {
    let config_path = locate_config().unwrap_or_else(|_| PathBuf::from("Avalon-config.toml"));
    let mut config: AppConfig =
        toml::from_str(DEFAULT_TEMPLATE).expect("默认配置模板解析失败（应保证模板合法）");
    config.config_path = config_path;
    config
}

/// 首次启动：写入默认模板到指定位置
fn write_default(path: &std::path::Path) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| p.is_dir()) {
        let prefix = path.file_stem().unwrap_or_default().to_string_lossy();
        for entry in fs::read_dir(parent)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            anyhow::ensure!(
                !(name.starts_with(prefix.as_ref())
                    && (name.ends_with(".tmp") || name.ends_with(".lock"))),
                "配置主文件缺失但存在待核对临时材料，已保全并暂停初始化"
            );
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建配置目录失败: {}", parent.display()))?;
    }
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("独占建立默认配置失败: {}", path.display()))?;
    file.write_all(DEFAULT_TEMPLATE.as_bytes())
        .context("写入默认配置失败")?;
    file.sync_all().context("同步默认配置失败")?;
    Ok(())
}

/// 迁移旧版单模型 [llm]（含 api_key/model/base_url）→ models 列表。
/// serde 对 toml 未知字段默认忽略，故旧段里的连接字段不会让新 LlmParams 报错；
/// 这里在 models 为空时二次解析旧段，迁移为单元素列表（name=default）。
pub(crate) fn migrate_legacy_llm(content: &str, config: &mut AppConfig) -> Result<()> {
    if !config.models.is_empty() {
        return Ok(());
    }

    #[derive(Deserialize)]
    struct LegacyLlm {
        #[serde(default)]
        api_key: String,
        #[serde(default)]
        model: String,
        #[serde(default)]
        base_url: String,
    }
    #[derive(Deserialize)]
    struct LegacyConfig {
        #[serde(default)]
        llm: Option<LegacyLlm>,
    }

    let Ok(legacy) = toml::from_str::<LegacyConfig>(content) else {
        return Ok(());
    };
    if let Some(l) = legacy.llm {
        if !(l.api_key.is_empty() && l.model.is_empty() && l.base_url.is_empty()) {
            config.models.push(ModelConfig {
                name: "default".to_string(),
                url: l.base_url,
                key: l.api_key,
                modelname: l.model,
                supports_vision: false,
                context_window: None,
                max_output_tokens: None,
                tool_context_chain_merge: false,
            });
            config.active_model = "default".to_string();
            log::info!(target: "config", "检测到旧版单模型配置，已迁移为模型列表（name=default）");
        }
    }
    Ok(())
}

/// 环境变量覆盖敏感项（不落盘明文，支持按环境注入）
pub(crate) fn apply_env_overrides(config: &mut AppConfig) {
    if let Ok(v) = std::env::var("AVALON_LLM_API_KEY") {
        if !v.is_empty() {
            // 覆盖活跃模型的 key；无活跃则覆盖第一个
            if let Some(model) = config
                .models
                .iter_mut()
                .find(|m| m.name == config.active_model)
            {
                model.key = v;
            }
        }
    }

    if let Ok(v) = std::env::var("AVALON_FEISHU_APP_SECRET") {
        if !v.is_empty() {
            config.feishu.app_secret = v;
        }
    }

    if let Ok(v) = std::env::var("AVALON_WECOM_SECRET") {
        if !v.is_empty() {
            config.wecom.secret = v;
        }
    }

    if let Ok(v) = std::env::var("AVALON_QQ_APP_SECRET") {
        if !v.is_empty() {
            config.qq.official.app_secret = v;
        }
    }

    if let Ok(v) = std::env::var("AVALON_QQ_ONEBOT_TOKEN") {
        if !v.is_empty() {
            config.qq.onebot.access_token = v;
        }
    }

    // 用 AnySearch 官方约定的变量名，方便和已有的 CLI / MCP 配置共用一个 key
    if let Ok(v) = std::env::var("ANYSEARCH_API_KEY") {
        if !v.is_empty() {
            config.search.api_key = v;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_context_mode_loads_legacy_default_and_round_trips() {
        let legacy: SessionMemoryConfig = toml::from_str("max_chunks = 5").unwrap();
        assert_eq!(legacy.tool_context_mode, ToolContextMode::Observe);

        for (value, mode) in [
            ("off", ToolContextMode::Off),
            ("observe", ToolContextMode::Observe),
            ("auto", ToolContextMode::Auto),
        ] {
            let cfg: SessionMemoryConfig =
                toml::from_str(&format!("tool_context_mode = '{value}'")).unwrap();
            assert_eq!(cfg.tool_context_mode, mode);

            let saved: toml::Table = toml::to_string(&cfg).unwrap().parse().unwrap();
            assert_eq!(saved["tool_context_mode"].as_str(), Some(value));
        }
    }

    #[test]
    fn tool_context_chain_merge_defaults_off_and_round_trips_per_model() {
        let mut cfg: AppConfig = toml::from_str(DEFAULT_TEMPLATE).unwrap();
        assert!(!cfg.models[0].tool_context_chain_merge);

        let legacy: ModelConfig =
            toml::from_str("name = 'legacy'\nurl = ''\nkey = ''\nmodelname = 'legacy'").unwrap();
        assert!(!legacy.tool_context_chain_merge);

        cfg.models.push(legacy);
        cfg.models[0].tool_context_chain_merge = true;
        let copy: AppConfig = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        assert!(copy.models[0].tool_context_chain_merge);
        assert!(!copy.models[1].tool_context_chain_merge);
    }

    #[test]
    fn tool_execution_config_loads_legacy_defaults_and_round_trips() {
        let mut legacy = DEFAULT_TEMPLATE.parse::<toml::Table>().unwrap();
        legacy.remove("tool_execution");
        let mut cfg: AppConfig = toml::from_str(&toml::to_string(&legacy).unwrap()).unwrap();
        assert!(!cfg.tool_execution.parallel_enabled);
        assert_eq!(cfg.tool_execution.max_parallel, 4);
        assert_eq!(cfg.tool_execution.parallel_limit(), 1);
        cfg.tool_execution.parallel_enabled = true;
        cfg.tool_execution.max_parallel = 2;
        let copy: AppConfig = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(copy.tool_execution.parallel_limit(), 2);
        cfg.tool_execution.max_parallel = 100;
        assert_eq!(cfg.tool_execution.parallel_limit(), 4);
        cfg.tool_execution.max_parallel = 0;
        assert_eq!(cfg.tool_execution.parallel_limit(), 1);
    }
}
