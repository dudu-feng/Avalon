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

/// 压缩层结果。
///
/// 普通压缩只消费 summary/keywords/facts/decisions/open_tasks/tool_outcomes；
/// 阶段记忆只消费 title/overview/durable_facts/threads/keywords。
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
        let summary: String = text.chars().take(300).collect();
        Self {
            title,
            summary: vec![summary],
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
