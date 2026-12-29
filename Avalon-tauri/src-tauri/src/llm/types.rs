// LLM 模块数据结构定义
//
// 整体对齐 OpenAI 兼容 API 的返回结构，并承载 ReAct 循环所需的
// 结构化字段（tool_calls 等）。单模型循环：一轮对话产出正文 + 思考 + 工具调用。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 仅累加供应商同时报告有效输入量和缓存命中量的响应。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct CacheUsage {
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub samples: u64,
}

impl CacheUsage {
    pub fn add_sample_totals(target: &mut Option<Self>, sample: Option<Self>) {
        if let Some(sample) = sample {
            let totals = target.get_or_insert_with(Self::default);
            totals.input_tokens += sample.input_tokens;
            totals.cached_tokens += sample.cached_tokens;
            totals.samples += sample.samples;
        }
    }
}

/// 统一 token 用量（对齐 OpenAI usage 字段）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub total_tokens: u32,
    /// 思考 token 数（completion_tokens_details.reasoning_tokens，DeepSeek reasoner 才有）
    #[serde(default)]
    pub reasoning_tokens: u32,
    /// 缓存命中的输入 token 数（prompt_tokens_details.cached_tokens）
    #[serde(default)]
    pub cached_tokens: u32,
    /// 缺失表示供应商未报告有效的缓存统计。旧会话同样按未知处理。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_usage: Option<CacheUsage>,
    /// 单次响应字段存在性；统计和 IPC 仍使用上面的数值口径。
    #[serde(skip)]
    pub reported: Option<ReportedUsage>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportedUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u32>,
}

impl TokenUsage {
    pub fn valid_anchor(&self) -> bool {
        self.input_tokens > 0 && self.reported.map_or(self.output_tokens > 0, |u| u.output_tokens.is_some())
    }

    pub fn for_history(&self) -> Option<ReportedUsage> {
        let mut u = self.reported.unwrap_or_else(|| ReportedUsage {
            input_tokens: (self.input_tokens > 0).then_some(self.input_tokens),
            output_tokens: (self.output_tokens > 0).then_some(self.output_tokens),
            total_tokens: (self.total_tokens > 0).then_some(self.total_tokens),
            reasoning_tokens: (self.reasoning_tokens > 0).then_some(self.reasoning_tokens),
            cached_tokens: (self.cached_tokens > 0 || self.cache_usage.is_some()).then_some(self.cached_tokens),
        });
        if let (Some(input), Some(output)) = (u.input_tokens, u.output_tokens) {
            if input.checked_add(output) == u.total_tokens { u.total_tokens = None; }
        }
        (u != ReportedUsage::default()).then_some(u)
    }
}

impl From<ReportedUsage> for TokenUsage {
    fn from(u: ReportedUsage) -> Self {
        let cache_usage = u.input_tokens.zip(u.cached_tokens)
            .filter(|(input, cached)| cached <= input)
            .map(|(input, cached)| CacheUsage { input_tokens: input.into(), cached_tokens: cached.into(), samples: 1 });
        Self {
            input_tokens: u.input_tokens.unwrap_or_default(),
            output_tokens: u.output_tokens.unwrap_or_default(),
            reasoning_tokens: u.reasoning_tokens.unwrap_or_default(),
            cached_tokens: u.cached_tokens.unwrap_or_default(),
            total_tokens: u.total_tokens.or_else(|| u.input_tokens?.checked_add(u.output_tokens?)).unwrap_or_default(),
            cache_usage,
            reported: Some(u),
        }
    }
}

/// 跨轮累加。
///
/// 用 AddAssign 而不是在调用处逐字段相加：字段列表只存在于这一个地方，
/// 以后再加字段不会因为漏改某个累加点而静默恒零 ——
/// reasoning_tokens 与 cached_tokens 就是这么丢了很久的。
impl std::ops::AddAssign<&TokenUsage> for TokenUsage {
    fn add_assign(&mut self, rhs: &TokenUsage) {
        self.input_tokens += rhs.input_tokens;
        self.output_tokens += rhs.output_tokens;
        self.total_tokens += rhs.total_tokens;
        self.reasoning_tokens += rhs.reasoning_tokens;
        self.cached_tokens += rhs.cached_tokens;
        CacheUsage::add_sample_totals(&mut self.cache_usage, rhs.cache_usage);
    }
}

/// 工具调用描述（对齐 OpenAI tool_calls 数组元素）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    /// 工具调用唯一 id（tool 消息回填 tool_call_id 用）
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

/// 对话层结果（单模型 ReAct 一轮的输出）
#[derive(Debug, Clone, Serialize)]
pub struct ChatResult {
    /// 思考过程（数据来自 DeepSeek reasoning_content，字段名 thought 供前端 ThinkingBlock 复用）
    pub thought: String,
    /// 正文（数据来自 content）
    pub message: String,
    /// 本轮模型发起的工具调用（空 = 无需工具，循环结束）
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default)]
    pub usage: TokenUsage,
    /// 生成本结果的模型名（供落盘 / 报表按模型归集）
    #[serde(default)]
    pub model: String,
}

/// 普通压缩结果；保留旧供应商字段兼容。阶段记忆用独立的强校验协议。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompressResult {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub summary: Vec<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub usage: TokenUsage,
    // ---- 普通压缩块的结构化字段 ----
    #[serde(default)]
    pub facts: Vec<String>,
    #[serde(default)]
    pub decisions: Vec<String>,
    #[serde(default)]
    pub open_tasks: Vec<String>,
    #[serde(default)]
    pub tool_outcomes: Vec<String>,
    // ---- 阶段记忆字段 ----
    #[serde(default)]
    pub overview: Vec<String>,
    #[serde(default)]
    pub durable_facts: Vec<String>,
    #[serde(default)]
    pub threads: Vec<CompressThread>,
    #[serde(default)]
    pub time_range: Option<String>,
}

/// 三个数组均为必填；空数组与未生成不能混为一谈。
#[derive(Debug, Deserialize)]
pub(crate) struct RollingResult {
    pub overview: Vec<String>,
    pub durable_facts: Vec<String>,
    pub threads: Vec<CompressThread>,
}

impl RollingResult {
    pub(crate) fn parse(content: &str) -> anyhow::Result<Self> {
        // 只接受完整对象，不能从截断响应或数组中捞出片段来替换整份阶段记忆。
        let value: serde_json::Value = serde_json::from_str(content)
            .map_err(|_| anyhow::anyhow!("阶段响应不是完整 JSON"))?;
        anyhow::ensure!(
            value["threads"].as_array().is_some_and(|items| items.iter().all(|item| item.is_object())),
            "阶段线索必须为对象数组"
        );
        let result: Self = serde_json::from_value(value)
            .map_err(|_| anyhow::anyhow!("阶段响应格式错误或缺少必填数组"))?;
        anyhow::ensure!(
            !result.overview.is_empty()
                && result.overview.iter().chain(&result.durable_facts).all(|s| !s.trim().is_empty())
                && result.threads.iter().all(|t| !t.topic.trim().is_empty() && !t.state.trim().is_empty()),
            "阶段概述、事实或线索内容无效"
        );
        let chars: usize = result.overview.iter().chain(&result.durable_facts)
            .chain(result.threads.iter().flat_map(|t| [&t.topic, &t.state]))
            .map(|s| s.chars().count()).sum();
        anyhow::ensure!(chars <= 1800, "阶段记忆超过 1800 字，保留旧阶段");
        Ok(result)
    }
}

/// 阶段记忆中的一条跨阶段线索。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompressThread {
    #[serde(default)]
    pub topic: String,
    #[serde(default)]
    pub state: String,
}

impl CompressResult {
    /// 解析失败回退：把原始文本整理成「标题 + 摘要」，至少不阻断压缩。
    pub fn from_fallback_text(text: &str, usage: TokenUsage) -> Self {
        let text = text.trim();
        if text.is_empty() {
            return Self {
                usage,
                ..Default::default()
            };
        }
        let title: String = text
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .chars()
            .take(30)
            .collect();
        Self {
            title,
            summary: vec![text.to_owned()],
            usage,
            ..Default::default()
        }
    }
}

/// 流式事件（通过 Tauri Channel 推给前端）
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    /// 思考增量（reasoning_content，前端思考块逐字渲染）
    ThoughtDelta { delta: String },
    /// 正文增量（前端逐字渲染）
    MessageDelta { delta: String },
    /// 完成：完整结果（驱动循环、落库）
    Done { result: ChatResult },
}
