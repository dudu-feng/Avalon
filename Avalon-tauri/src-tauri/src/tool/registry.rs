// 工具注册表：工具元数据集中管理 + 按名分发
//
// get_tools_schema 生成 OpenAI 原生 tools 参数（function.name + description + parameters JSON Schema）；
// invoke_tool 用 match 分发（5 个工具 O(1) 命中，替代 Python 线性遍历）。

#![allow(dead_code)] // tool 模块供未来 engine 引用，当前无调用方，接入后移除

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::channel::contact::ContactStore;
use crate::channel::{wecom::WecomHandle, FeishuHandle, QqHandle};
use crate::config::{ConfigStore, SearchMode};
use crate::diary::DiaryRegistry;
use crate::prompt::PromptAssembler;
use crate::scheduler::TaskStore;
use crate::session::SessionStore;
use crate::skill::SkillRegistry;
use crate::soul::{SoulMutation, SoulRegistry};
use crate::vector::MemoryIndex;

use super::contact_tools;
use super::diary_tools;
use super::feishu_tools;
use super::fs_tools;
use super::history_tools;
use super::memory_tools;
use super::qq_tools;
use super::sandbox::Sandbox;
use super::scheduler_tools;
use super::schema::{
    contact_tool_defs, diary_tool_defs, feishu_tool_defs, history_tool_defs, memory_tool_def,
    ocr_tool_def, qq_tool_defs, read_memory_chunk_def, read_tool_result_def, scheduler_tool_defs,
    skill_tool_defs, soul_tool_defs, tool_defs, vision_tool_def, web_tool_defs, wecom_tool_defs,
    ToolDef,
};
use super::skill_tools;
use super::soul_tools;
use super::vision_tools;
use super::web_tools::SearchClient;
use super::{
    invoke_when_running, tool_execution_stopped, tool_scope, RawResultBytes, TimedToolResult,
    ToolContext, ToolProjectionEvidence, ToolRegistry, ToolScope,
};
use crate::vision::VisionService;

/// 工具注册表实现：基础文件/终端工具 + 可选记忆检索（注入 MemoryIndex 后启用）
pub struct ToolSet {
    /// 记忆检索后端（None 则不暴露 search_session_memory 工具）
    memory: Option<Arc<dyn MemoryIndex>>,
    /// 配置句柄（提供检索默认模式；None 时缺省 mode 兜底 hybrid）
    config: Option<ConfigStore>,
    /// 会话存储（None 则不暴露会话历史原文工具）
    session: Option<Arc<dyn SessionStore>>,
    /// 渠道通讯录（None 则不暴露通讯录工具）
    contacts: Option<Arc<ContactStore>>,
    /// 定时任务存储（None 则不暴露定时任务工具）
    scheduler: Option<Arc<TaskStore>>,
    /// 联网搜索客户端（None 则不暴露搜索工具）
    search: Option<SearchClient>,
    /// 飞书发送句柄（None 则不暴露飞书工具）
    feishu: Option<Arc<FeishuHandle>>,
    /// QQ 发送句柄（None 则不暴露 QQ 工具）
    qq: Option<Arc<QqHandle>>,
    wecom: Option<Arc<WecomHandle>>,
    /// 灵魂注册表（None 则不暴露灵魂条目工具）
    soul: Option<Arc<SoulRegistry>>,
    /// 日记独立存储，不持有提示词组装器。
    diary: Option<Arc<DiaryRegistry>>,
    /// 技能注册表（未配置时不暴露技能工具）
    skill: Option<Arc<SkillRegistry>>,
    /// 提示词组装器（条目变更后 refresh 缓存，下一轮对话生效）
    prompt: Option<Arc<PromptAssembler>>,
    /// 视觉服务（None 则不暴露 view_image 工具）
    vision: Option<Arc<VisionService>>,
    /// 直连 HTTP 客户端（install_skill 拉取技能正文用，独立于 SearchClient 的搜索服务）
    http: reqwest::Client,
}

impl ToolSet {
    pub fn new() -> Self {
        Self {
            memory: None,
            config: None,
            session: None,
            contacts: None,
            scheduler: None,
            search: None,
            feishu: None,
            qq: None,
            wecom: None,
            soul: None,
            diary: None,
            skill: None,
            prompt: None,
            vision: None,
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
        }
    }

    /// 注入记忆检索后端，启用 search_session_memory 工具
    pub fn with_memory(mut self, memory: Arc<dyn MemoryIndex>) -> Self {
        self.memory = Some(memory);
        self
    }

    /// 注入配置句柄，缺省检索模式跟随 config.session_memory.search_mode（支持热更新）
    pub fn with_config(mut self, config: ConfigStore) -> Self {
        self.config = Some(config);
        self
    }

    /// 注入会话存储，启用 list_session_history / read_session_history 工具（仅主人）
    pub fn with_session(mut self, session: Arc<dyn SessionStore>) -> Self {
        self.session = Some(session);
        self
    }

    /// 注入渠道通讯录，启用 get_owner_contact / query_contacts / update_contact 工具
    pub fn with_contacts(mut self, contacts: Arc<ContactStore>) -> Self {
        self.contacts = Some(contacts);
        self
    }

    /// 注入定时任务存储，启用 create/list/delete_scheduled_task 工具
    pub fn with_scheduler(mut self, scheduler: Arc<TaskStore>) -> Self {
        self.scheduler = Some(scheduler);
        self
    }

    /// 注入搜索客户端，启用 web_search / read_web_page 工具。
    /// 调用方负责判断配置是否开启 —— 不注入就等于对模型完全隐藏这两个工具
    pub fn with_search(mut self, search: SearchClient) -> Self {
        self.search = Some(search);
        self
    }

    /// 注入飞书发送句柄，启用 feishu_send_to 工具。
    ///
    /// 与搜索工具不同，这里不按配置开关判断：渠道能在运行期随时启停，
    /// 启动那一刻的 enabled 说明不了运行期的状态。在线与否由句柄在调用时回答。
    pub fn with_feishu(mut self, feishu: Arc<FeishuHandle>) -> Self {
        self.feishu = Some(feishu);
        self
    }

    /// 注入 QQ 发送句柄，启用 qq_send_to 工具。
    /// 与飞书一致：在线与否由句柄在调用时回答，不按配置开关静态隐藏
    pub fn with_qq(mut self, qq: Arc<QqHandle>) -> Self {
        self.qq = Some(qq);
        self
    }

    pub(crate) fn with_wecom(mut self, wecom: Arc<WecomHandle>) -> Self {
        self.wecom = Some(wecom);
        self
    }

    /// 注入日记，启用按需查阅与记录工具。
    pub fn with_diary(mut self, diary: Arc<DiaryRegistry>) -> Self {
        self.diary = Some(diary);
        self
    }

    /// 注入核心注册表，仅启用查看与局部维护工具
    pub fn with_soul(mut self, soul: Arc<SoulRegistry>) -> Self {
        self.soul = Some(soul);
        self
    }

    /// 注入技能注册表，启用技能查询、加载和管理工具
    pub fn with_skill(mut self, skill: Arc<SkillRegistry>) -> Self {
        self.skill = Some(skill);
        self
    }

    /// 注入提示词组装器，画像/灵魂更新成功后 refresh 缓存，下一轮对话生效
    pub fn with_prompt(mut self, prompt: Arc<PromptAssembler>) -> Self {
        self.prompt = Some(prompt);
        self
    }

    /// 注入视觉服务。是否暴露 view_image 由当前 `[vision].enabled` 决定，
    /// 支持设置页热开关：关掉后工具 schema 立即消失
    pub fn with_vision(mut self, vision: Arc<VisionService>) -> Self {
        self.vision = Some(vision);
        self
    }

    /// 记忆检索的缺省模式：优先配置值，无配置兜底 hybrid
    fn default_search_mode(&self) -> SearchMode {
        self.config
            .as_ref()
            .map(|c| c.get().session_memory.search_mode)
            .unwrap_or(SearchMode::Hybrid)
    }

    /// 现读配置建沙箱。
    ///
    /// 每次调用重建而不是在构造时定一次，换来配置热更新 —— 用户在设置页
    /// 改了工作区，下一次工具调用立刻生效，不用重启。代价是几个 canonicalize
    /// 系统调用，相对于一次 LLM 往返可以忽略。
    ///
    /// 没有配置句柄时返回空沙箱（拒绝一切）。这是刻意的失败方向：
    /// 拿不到边界定义时应当什么都不许，而不是什么都放行
    fn sandbox(&self) -> Sandbox {
        sandbox_from_config(self.config.as_ref())
    }

    /// 当前暴露的全部工具定义（基础工具 + 可选记忆检索 + 通讯录）
    fn defs(&self, ctx: &ToolContext) -> Vec<ToolDef> {
        if super::check_current_owner(ctx, self.contacts.as_deref()).is_err() {
            return Vec::new();
        }
        let sandbox = self.sandbox();
        let mut defs = tool_defs(&sandbox);
        let channel_reply = ctx.is_owner
            && ctx
                .desktop_delivery
                .as_ref()
                .is_some_and(|run| run.reply_allowed());
        if ctx.is_owner
            && ctx.desktop_delivery.is_some()
            && (matches!(ctx.channel.as_str(), "desktop" | "feishu")
                || (ctx.channel == "wecom" && channel_reply))
        {
            defs.push(super::schema::import_reply_image_def(&sandbox));
            if ctx.channel == "wecom" {
                defs.push(super::schema::import_reply_file_def(&sandbox));
            }
        }
        if ctx.desktop_delivery_allowed() || channel_reply {
            let reply_files = ctx.channel != "qq";
            defs.extend(
                super::schema::desktop_delivery_defs()
                    .into_iter()
                    .filter(|tool| tool.name != "create_reply_file" || reply_files),
            );
        }
        if self.memory.is_some() {
            defs.push(memory_tool_def());
            defs.push(read_memory_chunk_def());
        }
        if self.session.is_some() {
            // 先构建完整集合，再按调用方身份过滤：非主人白名单可能放行只读历史工具
            defs.extend(history_tool_defs(true));
            defs.push(read_tool_result_def());
        }
        if self.contacts.is_some() {
            defs.extend(contact_tool_defs(true));
        }
        if self.scheduler.is_some() {
            defs.extend(scheduler_tool_defs());
        }
        if self.search.is_some() {
            defs.extend(web_tool_defs());
        }
        if self.feishu.is_some() {
            defs.extend(feishu_tool_defs());
        }
        if self.qq.is_some() {
            defs.extend(qq_tool_defs());
        }
        if self.wecom.is_some() {
            defs.extend(wecom_tool_defs());
        }
        if self.soul.is_some() && ctx.private_memory_allowed() {
            defs.extend(soul_tool_defs());
        }
        if self.diary.is_some() && ctx.private_memory_allowed() {
            defs.extend(diary_tool_defs());
        }
        if self.skill.is_some() {
            defs.extend(skill_tool_defs());
        }
        // 视觉开关可在设置页随时关闭：已注入也按当前配置隐藏，避免模型反复试一个用不了的工具
        let vision_enabled = self
            .config
            .as_ref()
            .map(|c| c.get().vision.enabled)
            .unwrap_or(true);
        if self.vision.is_some() && vision_enabled {
            defs.push(vision_tool_def());
        }
        // OCR 工具只在引擎真正加载后暴露；引擎未实现时不把必然失败的工具交给模型
        if vision_enabled && self.vision.as_ref().is_some_and(|v| v.ocr_available()) {
            defs.push(ocr_tool_def());
        }

        if ctx.is_owner {
            return defs;
        }

        // 非主人：默认无工具；只放行配置白名单 ∩ NonOwnerSafe
        let allow = self
            .config
            .as_ref()
            .map(|c| c.get().tools.non_owner_allowlist.clone())
            .unwrap_or_default();
        defs.into_iter()
            .filter(|t| {
                tool_scope(t.name) == ToolScope::NonOwnerSafe
                    && allow.iter().any(|name| name == t.name)
            })
            .collect()
    }

    /// 变更状态来自注册表，不通过工具返回文案猜测是否刷新缓存。
    fn invoke_soul_mutation(
        &self,
        f: impl Fn(&SoulRegistry) -> anyhow::Result<SoulMutation<String>>,
    ) -> Result<String, String> {
        let soul = self
            .soul
            .as_ref()
            .ok_or_else(|| "灵魂注册表未配置".to_string())?;
        let result = f(soul);
        let output = if let Some(asm) = &self.prompt {
            asm.apply_soul_mutation(result)
        } else {
            result.map(|mutation| mutation.value)
        };
        output.map_err(|e| format!("灵魂条目更新失败: {e}"))
    }

    async fn send_channel(
        &self,
        ctx: &ToolContext,
        name: &str,
        args: &Value,
        cancel: Option<&tokio::sync::watch::Receiver<bool>>,
    ) -> super::channel_send::SendResult {
        check_tool_permission(self.config.as_ref(), self.contacts.as_deref(), ctx, name)?;
        if name == "wecom_send_to" {
            let handle = self
                .wecom
                .as_ref()
                .ok_or_else(|| "企业微信工具未配置".to_owned())?;
            return super::wecom_tools::send_to(
                args,
                handle,
                self.contacts.clone(),
                ctx,
                self.sandbox(),
                cancel.cloned(),
            )
            .await;
        }
        // 旧版通知只保留内容，始终发给通讯录主人。
        let legacy;
        let args = match name {
            "feishu_notify_owner" | "qq_notify_owner" => {
                let mut content = args.as_object().cloned().unwrap_or_default();
                content.retain(|key, _| {
                    matches!(
                        key.as_str(),
                        "text" | "content" | "message" | "msg" | "attachments"
                    )
                });
                legacy = Value::Object(content);
                &legacy
            }
            "feishu_send_attachment_to_owner" => {
                legacy = json!({"attachments":[args]});
                &legacy
            }
            _ => args,
        };
        if name.starts_with("feishu_") {
            let handle = self
                .feishu
                .as_ref()
                .ok_or_else(|| "飞书工具未配置".to_owned())?;
            feishu_tools::send_to(args, handle, self.contacts.as_deref(), ctx, self.sandbox()).await
        } else {
            let handle = self.qq.as_ref().ok_or_else(|| "QQ 工具未配置".to_owned())?;
            qq_tools::send_to(args, handle, self.contacts.as_deref(), ctx, self.sandbox()).await
        }
    }

    async fn invoke_scheduled_file_read(
        &self,
        ctx: &ToolContext,
        args: &Value,
        cancel: &tokio::sync::watch::Receiver<bool>,
        tracker: Option<&RawResultBytes>,
        observe: bool,
    ) -> Option<TimedToolResult> {
        if tool_execution_stopped(cancel) {
            return None;
        }
        let config = self.config.clone();
        let contacts = self.contacts.clone();
        let ctx = ctx.clone();
        let args = args.clone();
        let cancel = cancel.clone();
        let blocking_tracker = tracker.cloned();
        let submitted = std::time::Instant::now();
        // 闭包真实退出前，协调器继续占用该执行许可。
        match tokio::task::spawn_blocking(move || {
            if tool_execution_stopped(&cancel) {
                return None;
            }
            let started = std::time::Instant::now();
            let result =
                check_tool_permission(config.as_ref(), contacts.as_deref(), &ctx, "read_file")
                    .and_then(|()| {
                        fs_tools::read_file_with_evidence(
                            &args,
                            &sandbox_from_config(config.as_ref()),
                            observe,
                        )
                    });
            Some(timed_fs_result(result, started, blocking_tracker.as_ref()))
        })
        .await
        {
            Ok(outcome) => outcome,
            Err(error) => Some(TimedToolResult::new(
                Err(format!("读取文件失败: {error}")),
                submitted,
                None,
            )),
        }
    }
}

fn timed_fs_result(
    result: Result<(String, Option<ToolProjectionEvidence>), String>,
    started: std::time::Instant,
    tracker: Option<&RawResultBytes>,
) -> TimedToolResult {
    match result {
        Ok((content, projection_evidence)) => TimedToolResult {
            projection_evidence,
            ..TimedToolResult::new(Ok(content), started, tracker)
        },
        Err(error) => TimedToolResult::new(Err(error), started, tracker),
    }
}

fn sandbox_from_config(config: Option<&ConfigStore>) -> Sandbox {
    config.map_or_else(Sandbox::deny_all, |config| {
        Sandbox::from_config(&config.get())
    })
}

fn is_channel_send(name: &str) -> bool {
    matches!(
        name,
        "feishu_send_to"
            | "qq_send_to"
            | "wecom_send_to"
            | "feishu_notify_owner"
            | "qq_notify_owner"
            | "feishu_send_attachment_to_owner"
    )
}

fn check_tool_permission(
    config: Option<&ConfigStore>,
    contacts: Option<&ContactStore>,
    ctx: &ToolContext,
    name: &str,
) -> Result<(), String> {
    super::check_current_owner(ctx, contacts)?;
    // 即使旧白名单或历史工具调用仍存在，私人记忆也不对非主人和未知来源开放。
    if (diary_tools::is_diary_tool(name)
        || matches!(
            name,
            "list_soul_entries" | "get_soul_entry" | "edit_soul_entry" | "append_soul_entry"
        ))
        && !ctx.private_memory_allowed()
    {
        return Err("权限不足: 私人记忆仅对已确认身份的主人开放".to_string());
    }
    // 实际执行时复核，非主人白名单只能放行 NonOwnerSafe 工具。
    if ctx.is_owner
        || (tool_scope(name) == ToolScope::NonOwnerSafe
            && config.is_some_and(|config| {
                config
                    .get()
                    .tools
                    .non_owner_allowlist
                    .iter()
                    .any(|allowed| allowed == name)
            }))
    {
        return Ok(());
    }
    Err("权限不足: 该工具未对非主人开放".to_string())
}

#[async_trait]
impl ToolRegistry for ToolSet {
    fn get_tools_schema(&self, ctx: &ToolContext) -> Vec<Value> {
        self.defs(ctx)
            .into_iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    }
                })
            })
            .collect()
    }

    async fn invoke_scheduled(
        &self,
        ctx: &ToolContext,
        name: &str,
        args: &Value,
        cancel: &tokio::sync::watch::Receiver<bool>,
        tracker: Option<&RawResultBytes>,
    ) -> Option<TimedToolResult> {
        if is_channel_send(name) {
            if tool_execution_stopped(cancel) {
                return None;
            }
            let started = std::time::Instant::now();
            let result = self.send_channel(ctx, name, args, Some(cancel)).await;
            let delivery_failure = result
                .as_ref()
                .err()
                .and_then(|error| error.delivery_failure);
            return Some(TimedToolResult {
                delivery_failure,
                ..TimedToolResult::new(result.map_err(|error| error.message), started, tracker)
            });
        }
        if name == "read_file" {
            self.invoke_scheduled_file_read(ctx, args, cancel, tracker, false)
                .await
        } else {
            invoke_when_running(self, ctx, name, args, cancel, tracker).await
        }
    }

    async fn invoke_scheduled_observed(
        &self,
        ctx: &ToolContext,
        name: &str,
        args: &Value,
        cancel: &tokio::sync::watch::Receiver<bool>,
        tracker: Option<&RawResultBytes>,
    ) -> Option<TimedToolResult> {
        match name {
            "read_file" => {
                self.invoke_scheduled_file_read(ctx, args, cancel, tracker, true)
                    .await
            }
            "get_directory_contents" => {
                if tool_execution_stopped(cancel) {
                    return None;
                }
                let started = std::time::Instant::now();
                let result = check_tool_permission(
                    self.config.as_ref(),
                    self.contacts.as_deref(),
                    ctx,
                    name,
                )
                .and_then(|()| {
                    fs_tools::get_directory_contents_with_evidence(args, &self.sandbox(), true)
                });
                Some(timed_fs_result(result, started, tracker))
            }
            _ => {
                self.invoke_scheduled(ctx, name, args, cancel, tracker)
                    .await
            }
        }
    }

    async fn invoke_tool_result(
        &self,
        ctx: &ToolContext,
        name: &str,
        args: &Value,
    ) -> Result<String, String> {
        if is_channel_send(name) {
            return self
                .send_channel(ctx, name, args, None)
                .await
                .map_err(|error| error.message);
        }
        check_tool_permission(self.config.as_ref(), self.contacts.as_deref(), ctx, name)?;
        if matches!(name, "import_reply_image" | "import_reply_file") {
            let workspace_file = name == "import_reply_file";
            let delivery = ctx
                .desktop_delivery
                .clone()
                .filter(|run| {
                    ctx.is_owner
                        && match ctx.channel.as_str() {
                            "wecom" => run.reply_allowed(),
                            "desktop" | "feishu" => !workspace_file,
                            _ => false,
                        }
                })
                .ok_or_else(|| "当前会话未启用该附件导入操作".to_string())?;
            let requested = args
                .get("file_path")
                .and_then(Value::as_str)
                .filter(|path| !path.trim().is_empty())
                .ok_or_else(|| "请提供附件的 file_path".to_string())?;
            let path = self.sandbox().resolve(requested)?;
            let contacts = self.contacts.clone();
            let ctx = ctx.clone();
            return tokio::task::spawn_blocking(move || {
                super::check_current_owner(&ctx, contacts.as_deref())?;
                if workspace_file {
                    delivery.import_file(&path)
                } else {
                    delivery.import_image(&path)
                }
                .map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| error.to_string())?;
        }
        if matches!(name, "attach_file" | "create_reply_file") {
            let delivery = ctx
                .desktop_delivery
                .as_ref()
                .filter(|run| {
                    run.reply_allowed()
                        && ctx.is_owner
                        && (name != "create_reply_file" || ctx.channel != "qq")
                })
                .ok_or_else(|| "当前会话未启用该附件操作".to_string())?;
            return if name == "attach_file" {
                delivery.attach(args)
            } else {
                delivery.create_file(args)
            }
            .map_err(|error| error.to_string());
        }
        if diary_tools::is_diary_tool(name) {
            let registry = self.diary.clone().ok_or_else(|| "日记未配置".to_string())?;
            let name = name.to_string();
            let args = args.clone();
            let contacts = self.contacts.clone();
            let ctx = ctx.clone();
            return tokio::task::spawn_blocking(move || {
                super::check_current_owner(&ctx, contacts.as_deref())?;
                diary_tools::invoke(&name, &args, &registry)
                    .map_err(|e| format!("日记操作失败: {e}"))
            })
            .await
            .map_err(|_| "日记操作失败: 后台任务异常".to_string())?;
        }

        let output = match name {
            "get_owner_contact" => match &self.contacts {
                Some(s) => contact_tools::get_owner_contact(args, s, ctx),
                None => "通讯录未配置".to_string(),
            },
            "query_contacts" => match &self.contacts {
                Some(s) => contact_tools::query_contacts(args, s, ctx),
                None => "通讯录未配置".to_string(),
            },
            "update_contact" => match &self.contacts {
                Some(s) => contact_tools::update_contact(args, s, ctx),
                None => "通讯录未配置".to_string(),
            },
            "read_file" => return fs_tools::read_file(args, &self.sandbox()),
            "write_file" => fs_tools::write_file(args, &self.sandbox()),
            "delete_file" => fs_tools::delete_file(args, &self.sandbox()),
            "run_shell_command" => return fs_tools::run_shell_command(args, &self.sandbox()).await,
            "get_directory_contents" => fs_tools::get_directory_contents(args, &self.sandbox()),
            "view_image" => match &self.vision {
                Some(v) => {
                    let execution_ctx = ctx.clone();
                    let contacts = self.contacts.clone();
                    let vision = v.with_execution_authorization(move || {
                        super::check_current_owner(&execution_ctx, contacts.as_deref())
                            .map_err(anyhow::Error::msg)
                    });
                    let output = vision_tools::view_image(
                        args,
                        &vision,
                        &self.sandbox(),
                        self.config.as_ref(),
                    )
                    .await;
                    // 同样阻止等待期间撤销后的缓存回读，并返回结构化权限拒绝。
                    super::check_current_owner(ctx, self.contacts.as_deref())?;
                    output
                }
                None => "图片查看未启用（设置 → 视觉）".to_string(),
            },
            "ocr_image" => match &self.vision {
                Some(v) => {
                    vision_tools::ocr_image(args, v, &self.sandbox(), self.config.as_ref()).await
                }
                None => "OCR 未启用（设置 → 视觉 → OCR）".to_string(),
            },
            "search_session_memory" => match &self.memory {
                Some(m) => memory_tools::search_session_memory(
                    args,
                    m.as_ref(),
                    self.default_search_mode(),
                    self.config
                        .as_ref()
                        .map(|c| c.get().session_path())
                        .as_deref(),
                ),
                None => "记忆检索未配置".to_string(),
            },
            "read_memory_chunk" => match &self.memory {
                Some(m) => {
                    memory_tools::read_memory_chunk(args, m.as_ref(), self.session.as_deref())
                }
                None => "记忆详情未配置".to_string(),
            },
            "list_session_history" => match &self.session {
                Some(s) => history_tools::list_session_history(args, s.as_ref(), ctx),
                None => "会话历史未配置".to_string(),
            },
            "read_session_history" => match &self.session {
                Some(s) => history_tools::read_session_history(args, s.as_ref(), ctx),
                None => "会话历史未配置".to_string(),
            },
            "read_tool_result" => {
                super::check_current_owner(ctx, self.contacts.as_deref())?;
                match &self.session {
                    Some(session) => {
                        let session = session.clone();
                        let args = args.clone();
                        let ctx = ctx.clone();
                        let contacts = self.contacts.clone();
                        tokio::task::spawn_blocking(move || {
                            super::check_current_owner(&ctx, contacts.as_deref())?;
                            Ok::<_, String>(history_tools::read_tool_result(
                                &args,
                                session.as_ref(),
                                &ctx,
                            ))
                        })
                        .await
                        .map_err(|_| "读取工具结果失败: 记录暂不可用".to_string())??
                    }
                    None => "读取工具结果失败: 会话历史未配置".into(),
                }
            }
            "create_scheduled_task" => match &self.scheduler {
                Some(s) => scheduler_tools::create_scheduled_task(args, s),
                None => "定时任务未配置".to_string(),
            },
            "list_scheduled_tasks" => match &self.scheduler {
                Some(s) => scheduler_tools::list_scheduled_tasks(args, s),
                None => "定时任务未配置".to_string(),
            },
            "delete_scheduled_task" => match &self.scheduler {
                Some(s) => scheduler_tools::delete_scheduled_task(args, s),
                None => "定时任务未配置".to_string(),
            },
            "update_scheduled_task" => match &self.scheduler {
                Some(s) => scheduler_tools::update_scheduled_task(args, s),
                None => "定时任务未配置".to_string(),
            },
            "web_search" => match &self.search {
                Some(s) => s.search(args).await,
                None => "联网搜索未启用（配置 [search] enabled = true 后重启）".to_string(),
            },
            "read_web_page" => match &self.search {
                Some(s) => s.extract(args).await,
                None => "联网搜索未启用（配置 [search] enabled = true 后重启）".to_string(),
            },
            "list_soul_entries" => match &self.soul {
                Some(s) => soul_tools::list_soul_entries(s),
                None => "灵魂注册表未配置".to_string(),
            },
            "list_skills" => {
                skill_tools::list_skills(args, self.skill.as_deref().ok_or("技能未配置")?)?
            }
            "use_skill" => match &self.skill {
                Some(s) => skill_tools::use_skill(args, s),
                None => "技能未配置".to_string(),
            },
            "create_skill" => match &self.skill {
                Some(s) => skill_tools::create_skill(args, s),
                None => "技能未配置".to_string(),
            },
            "update_skill" => match &self.skill {
                Some(s) => skill_tools::update_skill(args, s),
                None => "技能未配置".to_string(),
            },
            "delete_skill" => match &self.skill {
                Some(s) => skill_tools::delete_skill(args, s),
                None => "技能未配置".to_string(),
            },
            "install_skill" => match &self.skill {
                Some(s) => {
                    skill_tools::install_skill(args, s, &self.http, ctx, self.contacts.as_deref())
                        .await
                }
                None => "技能未配置".to_string(),
            },
            "get_soul_entry" => match &self.soul {
                Some(s) => soul_tools::get_soul_entry(args, s),
                None => "灵魂注册表未配置".to_string(),
            },
            "edit_soul_entry" => {
                self.invoke_soul_mutation(|s| soul_tools::edit_soul_entry(args, s))?
            }
            "append_soul_entry" => {
                self.invoke_soul_mutation(|s| soul_tools::append_soul_entry(args, s))?
            }
            _ => format!("未找到工具: {name}"),
        };
        if super::tool_failed(&output) {
            Err(output)
        } else {
            Ok(output)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_file_read_waiting_for_a_blocking_thread() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (release, gate) = std::sync::mpsc::channel();
            let (started, ready) = tokio::sync::oneshot::channel();
            let occupied = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                gate.recv().unwrap();
            });
            ready.await.unwrap();

            let set = ToolSet::new();
            let ctx = ToolContext::owner_desktop();
            let args = json!({"file_path": "queued.txt"});
            let (stop, cancel) = tokio::sync::watch::channel(false);
            let tracker = RawResultBytes::default();
            let invocation =
                set.invoke_scheduled(&ctx, "read_file", &args, &cancel, Some(&tracker));
            tokio::pin!(invocation);
            assert!(futures_util::poll!(&mut invocation).is_pending());
            stop.send(true).unwrap();
            release.send(()).unwrap();
            assert!(invocation.await.is_none());
            assert_eq!(tracker.peak(), 0);
            occupied.await.unwrap();
        });
    }

    #[tokio::test]
    async fn observed_execution_preserves_content_permissions_and_raw_byte_accounting() {
        let root = std::env::temp_dir().join(format!("avalon-observed-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("sample.txt");
        std::fs::write(&path, "中文").unwrap();
        let mut config = crate::config::default_config();
        config.tools.workspace_roots = Some(vec![root.to_string_lossy().into_owned()]);
        config.tools.non_owner_allowlist =
            vec!["read_file".into(), "get_directory_contents".into()];
        let set = ToolSet::new().with_config(ConfigStore::from_config(config));
        let owner = ToolContext::owner_desktop();
        let guest = ToolContext {
            is_owner: false,
            recall_origin: None,
            recall_session_id: None,
            desktop_delivery: None,
            ..owner.clone()
        };
        let (_stop, cancel) = tokio::sync::watch::channel(false);

        for (tool, args) in [
            ("read_file", json!({"file_path": path})),
            ("get_directory_contents", json!({"directory_path": root})),
        ] {
            let legacy = set
                .invoke_scheduled(&owner, tool, &args, &cancel, None)
                .await
                .unwrap();
            let tracker = RawResultBytes::default();
            let observed = set
                .invoke_scheduled_observed(&owner, tool, &args, &cancel, Some(&tracker))
                .await
                .unwrap();
            assert!(legacy.projection_evidence.is_none());
            assert_eq!(observed.result, legacy.result);
            match (tool, observed.projection_evidence) {
                ("read_file", Some(ToolProjectionEvidence::File(_))) => {}
                (
                    "get_directory_contents",
                    Some(ToolProjectionEvidence::Directory {
                        directories: 0,
                        files: 1,
                    }),
                ) => {}
                (name, evidence) => panic!("wrong evidence for {name}: {evidence:?}"),
            }
            assert_eq!(tracker.peak(), observed.result.unwrap().len());

            let tracker = RawResultBytes::default();
            let denied = set
                .invoke_scheduled_observed(&guest, tool, &args, &cancel, Some(&tracker))
                .await
                .unwrap();
            let error = denied.result.unwrap_err();
            assert!(error.starts_with("权限不足"));
            assert!(denied.projection_evidence.is_none());
            assert_eq!(tracker.peak(), error.len());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    fn tool_names(set: &ToolSet, ctx: &ToolContext) -> Vec<String> {
        set.get_tools_schema(ctx)
            .into_iter()
            .filter_map(|t| {
                t.pointer("/function/name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect()
    }

    #[tokio::test]
    async fn skill_discovery_is_paged_owner_only_and_outside_stable_context() {
        let root = std::env::temp_dir().join(format!(
            "avalon-list-skills-{:032x}",
            rand::random::<u128>()
        ));
        let skills = Arc::new(SkillRegistry::new(root.join("skills")));
        let soul = Arc::new(SoulRegistry::new(root.join("prompt")));
        soul.init().unwrap();
        let prompt = Arc::new(PromptAssembler::new(soul.clone()));
        let mut cfg = crate::config::default_config();
        cfg.tools.non_owner_allowlist = vec!["list_skills".into(), "use_skill".into()];
        let set = ToolSet::new()
            .with_skill(skills.clone())
            .with_soul(soul)
            .with_prompt(prompt.clone())
            .with_config(ConfigStore::from_config(cfg));
        let owner = ToolContext::owner_desktop();
        let guest = ToolContext {
            is_owner: false,
            ..owner.clone()
        };
        let schema = set.get_tools_schema(&owner);
        let stable = prompt.assemble_stable_prompt().unwrap();
        assert!(!tool_names(&ToolSet::new(), &owner)
            .iter()
            .any(|n| n == "list_skills"));
        for name in ["list_skills", "use_skill"] {
            assert!(tool_names(&set, &owner).iter().any(|n| n == name));
            assert!(!tool_names(&set, &guest).iter().any(|n| n == name));
        }
        skills.create("another", "其他用途", "正文").unwrap();
        for i in 0..21 {
            skills
                .create(&format!("demo-{i:02}"), "校对文稿", "流程正文")
                .unwrap();
        }
        assert_eq!(schema, set.get_tools_schema(&owner));
        assert_eq!(stable, prompt.assemble_stable_prompt().unwrap());
        let known = json!({"name":"demo-01"});
        assert!(set
            .invoke_tool_result(&owner, "use_skill", &known)
            .await
            .unwrap()
            .contains("流程正文"));
        for (name, args) in [("use_skill", known), ("list_skills", json!({}))] {
            assert!(set.invoke_tool_result(&guest, name, &args).await.is_err());
        }
        for (query, page, size) in [("校对", 1, 20), ("DEMO", 2, 1), ("校对", 3, 0)] {
            let raw = set
                .invoke_tool_result(&owner, "list_skills", &json!({"query":query, "page":page}))
                .await
                .unwrap();
            let result: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(result["total"], 21);
            assert_eq!(result["has_more"], page == 1);
            assert_eq!(result["items"].as_array().unwrap().len(), size);
            if page == 2 {
                assert_eq!(
                    result["items"][0],
                    json!({"name":"demo-20", "description":"校对文稿"})
                );
            }
            assert!(!raw.contains("流程正文"));
        }
        for args in [
            json!({"page":0}),
            json!({"page":1.5}),
            json!({"query":false}),
            json!({"name":"demo"}),
        ] {
            assert!(set
                .invoke_tool_result(&owner, "list_skills", &args)
                .await
                .is_err());
        }
        skills.delete("demo-01").unwrap();
        assert_eq!(schema, set.get_tools_schema(&owner));
        assert_eq!(stable, prompt.assemble_stable_prompt().unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn 核心局部工具接通权限缓存且旧工具不可执行() {
        let root = std::env::temp_dir().join(format!("avalon-soul-tools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let registry = Arc::new(SoulRegistry::new(root.clone()));
        registry.init().unwrap();
        let prompt = Arc::new(PromptAssembler::new(registry.clone()));
        let mut cfg = crate::config::default_config();
        cfg.tools.non_owner_allowlist = vec![
            "edit_soul_entry".into(),
            "append_soul_entry".into(),
            "update_soul_entry".into(),
        ];
        let set = ToolSet::new()
            .with_soul(registry.clone())
            .with_prompt(prompt.clone())
            .with_config(ConfigStore::from_config(cfg));
        let owner = ToolContext::owner_desktop();
        let mut guest = owner.clone();
        guest.is_owner = false;
        let visible = set
            .invoke_tool_result(&owner, "list_soul_entries", &json!({}))
            .await
            .unwrap();
        assert!(!visible.contains("system-basic"));
        assert!(set
            .invoke_tool_result(&owner, "get_soul_entry", &json!({"id":"system-basic"}))
            .await
            .is_err());
        let names = tool_names(&set, &owner);
        assert!(names.contains(&"edit_soul_entry".to_string()));
        assert!(names.contains(&"append_soul_entry".to_string()));
        for name in [
            "create_soul_entry",
            "update_soul_entry",
            "delete_soul_entry",
            "set_soul_entry_enabled",
        ] {
            assert!(!names.contains(&name.to_string()));
            assert!(set
                .invoke_tool_result(
                    &owner,
                    name,
                    &json!({"category":"profile","title":"旧调用","content":"不得写入"})
                )
                .await
                .unwrap_err()
                .starts_with("未找到工具"));
        }
        assert!(!names.contains(&"set_soul_entry_agent_editable".to_string()));
        assert!(tool_names(&set, &guest).is_empty());
        let id = registry.list_visible().unwrap()[0].id.clone();
        let index_before = std::fs::read(root.join("registry.json")).unwrap();
        let body_before = registry.get(&id).unwrap().content;
        for name in [
            "create_soul_entry",
            "update_soul_entry",
            "delete_soul_entry",
            "set_soul_entry_enabled",
        ] {
            assert!(set.invoke_tool_result(&owner, name, &json!({"id":id,"category":"profile","title":"旧新增","content":"覆盖","enabled":false})).await.unwrap_err().starts_with("未找到工具"));
        }
        assert_eq!(
            std::fs::read(root.join("registry.json")).unwrap(),
            index_before
        );
        assert_eq!(registry.get(&id).unwrap().content, body_before);
        let args = json!({"id": id, "text": "回答先说结论"});
        let before = prompt.assemble_stable_prompt().unwrap();
        assert!(set
            .invoke_tool_result(&guest, "append_soul_entry", &args)
            .await
            .unwrap_err()
            .starts_with("权限不足"));
        assert_eq!(prompt.assemble_stable_prompt().unwrap(), before);
        let result = set
            .invoke_tool_result(&owner, "append_soul_entry", &args)
            .await
            .unwrap();
        assert!(result.starts_with("changed:"));
        assert!(!result.contains("回答先说结论"));
        assert!(prompt
            .assemble_stable_prompt()
            .unwrap()
            .contains("回答先说结论"));
        assert!(set
            .invoke_tool_result(&owner, "append_soul_entry", &args)
            .await
            .unwrap()
            .starts_with("unchanged:"));
        prompt
            .apply_soul_mutation(registry.set_agent_editable(&id, false))
            .unwrap();
        let locked = prompt.assemble_stable_prompt().unwrap();
        for (name, args) in [
            (
                "edit_soul_entry",
                json!({"id": id, "old_text": "回答先说结论", "new_text": "覆盖"}),
            ),
            ("append_soul_entry", json!({"id": id, "text": "覆盖"})),
            ("update_soul_entry", json!({"id": id, "content": "覆盖"})),
            (
                "set_soul_entry_enabled",
                json!({"id": id, "enabled": false}),
            ),
        ] {
            assert!(set.invoke_tool_result(&owner, name, &args).await.is_err());
        }
        assert_eq!(prompt.assemble_stable_prompt().unwrap(), locked);
        assert_eq!(registry.get(&id).unwrap().content, "回答先说结论");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn 日记工具完成读写检索且不改变核心提示词() {
        let root =
            std::env::temp_dir().join(format!("avalon-diary-integration-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let soul = Arc::new(SoulRegistry::new(root.join("prompt")));
        soul.init().unwrap();
        let diary = Arc::new(DiaryRegistry::new(root.join("diary")));
        diary.init().unwrap();
        let prompt = Arc::new(PromptAssembler::new(soul.clone()));
        let set = ToolSet::new()
            .with_soul(soul.clone())
            .with_diary(diary)
            .with_prompt(prompt.clone());
        let owner = ToolContext::owner_desktop();
        let before = prompt.assemble_stable_prompt().unwrap();
        let invoke = |name, args: Value| {
            let set = &set;
            let owner = &owner;
            async move {
                serde_json::from_str::<Value>(
                    &set.invoke_tool_result(owner, name, &args).await.unwrap(),
                )
                .unwrap()
            }
        };
        let created = invoke(
            "create_diary_entry",
            json!({"title":"工作流经历","content":"甲🌟乙\n\n曾经跑通过 ComfyUI"}),
        )
        .await;
        let id = created["entry"]["id"].as_str().unwrap();
        assert!(created["entry"].get("content").is_none());
        let list = invoke("list_diary_entries", json!({})).await;
        assert_eq!(list["total"], 1);
        let found = invoke("search_diary_entries", json!({"query":"comfyui 跑通"})).await;
        assert_eq!(found["total"], 1);
        let detail = invoke("get_diary_entry", json!({"id":id,"limit":2})).await;
        assert_eq!(detail["content"], "甲🌟");
        assert_eq!(detail["next_offset"], 2);
        let next = invoke("get_diary_entry", json!({"id":id,"offset":2,"revision":1})).await;
        assert!(next["content"].as_str().unwrap().starts_with("乙"));
        let appended = invoke(
            "append_diary_entry",
            json!({"id":id,"revision":1,"text":"补充进展"}),
        )
        .await;
        assert_eq!(appended["entry"]["revision"], 2);
        let duplicate = invoke(
            "append_diary_entry",
            json!({"id":id,"revision":2,"text":"补充进展"}),
        )
        .await;
        assert_eq!(duplicate["status"], "unchanged");
        assert!(set
            .invoke_tool_result(
                &owner,
                "update_diary_entry",
                &json!({"id":id,"revision":1,"title":"冲突"})
            )
            .await
            .unwrap_err()
            .contains("conflict"));
        let updated = invoke(
            "update_diary_entry",
            json!({"id":id,"revision":2,"title":"修订标题"}),
        )
        .await;
        assert_eq!(updated["entry"]["revision"], 3);
        invoke("delete_diary_entry", json!({"id":id,"revision":3})).await;
        assert_eq!(invoke("list_diary_entries", json!({})).await["total"], 0);
        assert_eq!(prompt.assemble_stable_prompt().unwrap(), before);
        // 桌面管理使用注册表原接口，不因模型旧工具下线而失效。
        let entry = prompt
            .apply_soul_mutation(soul.create(
                crate::soul::EntryCategory::Soul,
                "用户核心",
                "设定正文",
                false,
            ))
            .unwrap();
        prompt
            .apply_soul_mutation(soul.update(&entry.id, Some("用户修订"), None))
            .unwrap();
        prompt
            .apply_soul_mutation(soul.set_enabled(&entry.id, false))
            .unwrap();
        prompt.apply_soul_mutation(soul.delete(&entry.id)).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn 私人记忆允许主人群聊且拒绝非主人未知来源和白名单() {
        let root =
            std::env::temp_dir().join(format!("avalon-diary-permission-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let soul = Arc::new(SoulRegistry::new(root.join("prompt")));
        let diary = Arc::new(DiaryRegistry::new(root.join("diary")));
        soul.init().unwrap();
        diary.init().unwrap();
        let mut cfg = crate::config::default_config();
        let private: Vec<_> = diary_tool_defs()
            .into_iter()
            .chain(soul_tool_defs())
            .map(|d| d.name)
            .collect();
        cfg.tools.non_owner_allowlist = private.iter().map(|n| n.to_string()).collect();
        let contacts = Arc::new(ContactStore::new(root.join("contacts.json")));
        contacts.set_owner("feishu", "ou_fixture", "").unwrap();
        contacts.set_owner("qq", "fixture", "").unwrap();
        let set = ToolSet::new()
            .with_contacts(contacts)
            .with_soul(soul.clone())
            .with_diary(diary)
            .with_config(ConfigStore::from_config(cfg));
        let owner = ToolContext::owner_desktop();
        let mut denied = vec![];
        let mut guest = owner.clone();
        guest.is_owner = false;
        denied.push(guest);
        for channel in ["unknown", "feishu", "qq"] {
            let mut ctx = owner.clone();
            ctx.channel = channel.into();
            ctx.recall_origin = None;
            denied.push(ctx);
        }
        let task = ToolContext::from_origin(&crate::session::MessageOrigin {
            source: crate::session::MessageSource::Task,
            trust: crate::session::TrustLevel::Owner,
            ..Default::default()
        });
        assert!(set
            .invoke_tool_result(&task, "list_diary_entries", &json!({}))
            .await
            .is_ok());
        for (channel, source) in [
            ("feishu", crate::session::MessageSource::Feishu),
            ("qq", crate::session::MessageSource::Qq),
        ] {
            let sender = if channel == "feishu" {
                "feishu:ou_fixture"
            } else {
                "qq:fixture"
            };
            for chat_type in [None, Some("unknown")] {
                let origin = crate::session::MessageOrigin {
                    source,
                    trust: crate::session::TrustLevel::Owner,
                    sender_id: Some(sender.into()),
                    chat_type: chat_type.map(str::to_string),
                    ..Default::default()
                };
                let mut ctx = ToolContext::from_origin(&origin);
                ctx.channel = channel.to_string();
                denied.push(ctx);
            }
            for chat_type in [if channel == "feishu" { "p2p" } else { "c2c" }, "group"] {
                let origin = crate::session::MessageOrigin {
                    source,
                    trust: crate::session::TrustLevel::Owner,
                    sender_id: Some(sender.into()),
                    chat_type: Some(chat_type.into()),
                    chat_id: Some(if chat_type == "group" { "room" } else { sender }.into()),
                    ..Default::default()
                };
                let ctx = ToolContext::from_origin(&origin);
                for name in &private {
                    assert!(tool_names(&set, &ctx).contains(&name.to_string()));
                }
                assert!(set
                    .invoke_tool_result(&ctx, "list_diary_entries", &json!({}))
                    .await
                    .is_ok());
            }
        }
        for ctx in denied {
            let names = tool_names(&set, &ctx);
            for name in &private {
                assert!(!names.contains(&name.to_string()));
                assert!(set
                    .invoke_tool_result(&ctx, name, &json!({}))
                    .await
                    .unwrap_err()
                    .starts_with("权限不足"));
            }
        }
        let hidden = soul
            .create(
                crate::soul::EntryCategory::Soul,
                "停用设定",
                "停用正文",
                true,
            )
            .unwrap()
            .value;
        soul.set_enabled(&hidden.id, false).unwrap();
        assert!(!set
            .invoke_tool_result(&owner, "list_soul_entries", &json!({}))
            .await
            .unwrap()
            .contains("停用设定"));
        assert!(set
            .invoke_tool_result(&owner, "get_soul_entry", &json!({"id":hidden.id}))
            .await
            .unwrap_err()
            .contains("停用条目不对工具展示"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn 注入句柄后暴露对应渠道工具() {
        let set = ToolSet::new()
            .with_feishu(Arc::new(FeishuHandle::new()))
            .with_qq(Arc::new(QqHandle::new()))
            .with_wecom(Arc::default());
        let names = tool_names(&set, &ToolContext::owner_desktop());
        assert!(names.contains(&"wecom_send_to".to_string()));
        assert!(!names.contains(&"wecom_notify_owner".to_string()));
        assert!(!names.contains(&"feishu_notify_owner".to_string()));
        assert!(!names.contains(&"feishu_send_attachment_to_owner".to_string()));
        assert!(names.contains(&"feishu_send_to".to_string()));
        assert!(!names.contains(&"qq_notify_owner".to_string()));
        assert!(names.contains(&"qq_send_to".to_string()));
        // 主人信息改由通讯录 get_owner_contact 提供，渠道侧不再暴露查询工具
        assert!(!names.contains(&"feishu_get_owner".to_string()));
        assert!(!names.contains(&"qq_get_owner".to_string()));
    }

    #[tokio::test]
    async fn wecom_owner_contact_tool_reads_saved_name_and_rechecks_binding() {
        use crate::session::{MessageOrigin, MessageSource, TrustLevel};

        let root = std::env::temp_dir().join(format!(
            "avalon-wecom-owner-tool-{:032x}",
            rand::random::<u128>()
        ));
        let path = root.join("contacts.json");
        let bot = "fixture:机器人🤖";
        let user = "qq:fixture:user";
        let contacts = ContactStore::new(path.clone());
        contacts.bind_wecom_owner(bot, user).unwrap();
        contacts
            .update_contact(
                "wecom",
                Some(bot),
                crate::channel::contact::ContactKind::User,
                user,
                Some("工具可读昵称"),
                None,
            )
            .unwrap();
        drop(contacts);
        let contacts = Arc::new(ContactStore::new(path));
        assert_eq!(contacts.wecom_owner_user_id(bot).as_deref(), Some(user));
        assert_eq!(contacts.wecom_owner_user_id("other"), None);
        let set = ToolSet::new()
            .with_contacts(contacts.clone())
            .with_wecom(Arc::default());
        let mut origin = MessageOrigin::new(MessageSource::Wecom, TrustLevel::Owner);
        origin.bot_id = Some(bot.into());
        origin.sender_id = Some(user.into());
        origin.chat_id = Some(user.into());
        origin.chat_type = Some("single".into());
        let ctx = ToolContext::from_origin(&origin);
        assert!(tool_names(&set, &ctx).contains(&"get_owner_contact".to_string()));
        let out = set
            .invoke_tool_result(&ctx, "get_owner_contact", &json!({"channel":"wecom"}))
            .await
            .unwrap();
        assert!(out.contains("渠道：企业微信"));
        assert!(out.contains("工具可读昵称"));
        assert!(out.contains(user));
        let ordinary = set
            .invoke_tool_result(
                &ctx,
                "query_contacts",
                &json!({"channel":"wecom","kind":"user"}),
            )
            .await
            .unwrap();
        assert!(ordinary.contains("主人用户"));
        assert!(ordinary.contains("工具可读昵称"));

        let schema = set.get_tools_schema(&ctx);
        let send = schema
            .iter()
            .find(|t| t["function"]["name"] == "wecom_send_to")
            .unwrap();
        let params = &send["function"]["parameters"];
        assert_eq!(params["required"], json!([]));
        assert_eq!(
            params["properties"]["chat_type"]["enum"],
            json!(["single", "group"])
        );
        assert_eq!(params["properties"]["attachments"]["maxItems"], 4);
        assert!(params["properties"].get("quote_message_id").is_none());
        let mut group = origin.clone();
        group.chat_type = Some("group".into());
        group.chat_id = Some("room".into());
        let group = ToolContext::from_origin(&group);
        let mut untrusted = origin;
        untrusted.trust = TrustLevel::External;
        let untrusted = ToolContext::from_origin(&untrusted);
        assert!(group.private_memory_allowed());
        assert!(tool_names(&set, &group).contains(&"wecom_send_to".to_string()));
        assert!(set
            .invoke_tool_result(&group, "get_owner_contact", &json!({"channel":"wecom"}))
            .await
            .is_ok());
        assert!(tool_names(&set, &untrusted).is_empty());
        assert!(set
            .invoke_tool_result(&untrusted, "wecom_send_to", &json!({"text":"不可发送"}))
            .await
            .unwrap_err()
            .contains("权限不足"));
        assert!(set
            .invoke_tool_result(&untrusted, "get_owner_contact", &json!({"channel":"wecom"}))
            .await
            .unwrap_err()
            .contains("权限不足"));
        contacts.unbind_wecom_owner().unwrap();
        assert!(set
            .invoke_tool_result(&ctx, "get_owner_contact", &json!({"channel":"wecom"}))
            .await
            .unwrap_err()
            .contains("权限不足"));
        contacts.bind_wecom_owner("another-bot", user).unwrap();
        assert!(set
            .invoke_tool_result(&ctx, "get_owner_contact", &json!({"channel":"wecom"}))
            .await
            .unwrap_err()
            .contains("权限不足"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn unified_send_defaults_to_automatically_recorded_owner() {
        let root = std::env::temp_dir().join(format!(
            "avalon-unified-send-{:032x}",
            rand::random::<u128>()
        ));
        let contacts = Arc::new(ContactStore::new(root.join("contacts.json")));
        contacts.record_owner("feishu", "ou_owner", "主人").unwrap();
        contacts.record_owner("qq", "qq_owner", "主人").unwrap();
        let set = ToolSet::new()
            .with_contacts(contacts)
            .with_feishu(Arc::new(FeishuHandle::new()))
            .with_qq(Arc::new(QqHandle::new()));
        let ctx = ToolContext::owner_desktop();
        for tool in [
            "feishu_send_to",
            "qq_send_to",
            "feishu_notify_owner",
            "qq_notify_owner",
        ] {
            let out = set
                .invoke_tool_result(&ctx, tool, &json!({"text":"hi"}))
                .await
                .unwrap_err();
            assert!(out.contains("未运行"), "{tool}: {out}");
            assert!(!out.contains("确认主人"));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn feishu_and_qq_support_optional_quotes() {
        let set = ToolSet::new()
            .with_feishu(Arc::new(FeishuHandle::new()))
            .with_qq(Arc::new(QqHandle::new()));
        let schema = set.get_tools_schema(&ToolContext::owner_desktop());
        for name in ["feishu_send_to", "qq_send_to"] {
            let tool = schema
                .iter()
                .find(|t| t.pointer("/function/name").and_then(Value::as_str) == Some(name))
                .unwrap_or_else(|| panic!("{name} 应存在"));
            assert!(
                tool.pointer("/function/parameters/properties/quote_message_id")
                    .is_some(),
                "{name} 应提供 quote_message_id"
            );
            let required = tool
                .pointer("/function/parameters/required")
                .and_then(Value::as_array)
                .expect("required 应为数组");
            assert!(
                !required.iter().any(|v| v == "quote_message_id"),
                "{name} 的 quote_message_id 应为可选"
            );
        }
    }

    #[test]
    fn 未注入句柄时不暴露渠道工具() {
        let names = tool_names(&ToolSet::new(), &ToolContext::owner_desktop());
        assert!(!names.iter().any(|n| n.starts_with("feishu_")));
        assert!(!names.iter().any(|n| n.starts_with("qq_")));
        assert!(!names.iter().any(|n| n.starts_with("wecom_")));
    }

    #[test]
    fn 非主人默认没有任何工具() {
        let set = ToolSet::new()
            .with_config(ConfigStore::from_config(crate::config::default_config()))
            .with_contacts(Arc::new(ContactStore::new(
                std::env::temp_dir().join("avalon-contact-registry-test.json"),
            )))
            .with_feishu(Arc::new(FeishuHandle::new()))
            .with_qq(Arc::new(QqHandle::new()));
        let ctx = ToolContext {
            channel: "feishu".to_string(),
            session_key: "feishu_unified".to_string(),
            sender_id: Some("feishu:ou_guest".to_string()),
            is_owner: false,
            recall_origin: None,
            recall_session_id: None,
            desktop_delivery: None,
            ..ToolContext::owner_desktop()
        };
        assert!(tool_names(&set, &ctx).is_empty());
    }

    #[test]
    fn 非主人白名单只放行安全工具() {
        let mut cfg = crate::config::default_config();
        cfg.tools.non_owner_allowlist = vec![
            "web_search".to_string(),
            "read_file".to_string(),
            "list_session_history".to_string(),
        ];
        let set = ToolSet::new()
            .with_config(ConfigStore::from_config(cfg.clone()))
            .with_search(SearchClient::new(cfg.search));
        let ctx = ToolContext {
            channel: "feishu".to_string(),
            session_key: "feishu_unified".to_string(),
            sender_id: Some("feishu:ou_guest".to_string()),
            is_owner: false,
            recall_origin: None,
            recall_session_id: None,
            desktop_delivery: None,
            ..ToolContext::owner_desktop()
        };
        let names = tool_names(&set, &ctx);
        assert!(names.contains(&"web_search".to_string()));
        // 危险工具即使写进白名单也不生效
        assert!(!names.contains(&"read_file".to_string()));
        let member = crate::session::MessageOrigin::from_value(json!({
            "source":"wecom", "trust":"external", "bot_id":"bot", "sender_id":"member",
            "chat_type":"group", "chat_id":"room"
        }));
        assert_eq!(tool_names(&set, &ToolContext::from_origin(&member)), names);
    }

    #[test]
    fn 会话历史工具定义始终完整构建() {
        assert!(history_tool_defs(false).is_empty());
        let names: Vec<&str> = history_tool_defs(true).iter().map(|d| d.name).collect();
        assert_eq!(names, vec!["list_session_history", "read_session_history"]);
        assert_eq!(tool_scope("list_session_history"), ToolScope::OwnerOnly);
        assert_eq!(tool_scope("read_session_history"), ToolScope::OwnerOnly);
    }

    #[test]
    fn 主人可见通讯录全部工具() {
        let set = ToolSet::new()
            .with_config(ConfigStore::from_config(crate::config::default_config()))
            .with_contacts(Arc::new(ContactStore::new(
                std::env::temp_dir().join("avalon-contact-registry-owner-test.json"),
            )));
        let names = tool_names(&set, &ToolContext::owner_desktop());
        assert!(names.contains(&"get_owner_contact".to_string()));
        assert!(names.contains(&"query_contacts".to_string()));
        assert!(names.contains(&"update_contact".to_string()));
        assert!(!names.contains(&"record_user".to_string()));
        assert!(!names.contains(&"list_users".to_string()));
    }
}
