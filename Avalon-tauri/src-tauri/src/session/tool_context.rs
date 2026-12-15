//! ReAct 工具上下文旁路统计。只读取请求投影，不保存消息或工具标识。

use std::time::{Duration, Instant};

use serde::Serialize;

use super::context::ToolTokens;
use crate::config::{SessionMemoryConfig, ToolContextMode};
use crate::llm::TokenUsage;

#[derive(Debug, Serialize)]
struct Watermarks {
    input: usize,
    high: usize,
    low: usize,
    emergency: usize,
}

impl Watermarks {
    fn new(input: usize, cfg: &SessionMemoryConfig) -> Self {
        let fraction =
            |n: usize, ratio: f64| ((n as f64 * ratio.clamp(0.0, 1.0)) as usize).max(1).min(n);
        let high =
            fraction(input, cfg.tool_context_budget_ratio).min(cfg.tool_context_max_tokens.max(1));
        Self {
            input,
            high,
            low: fraction(high, cfg.tool_context_low_water_ratio),
            emergency: fraction(input, cfg.tool_context_emergency_ratio).max(high),
        }
    }

    fn target(&self, tools: usize, request: usize) -> usize {
        if tools < self.high && request <= self.input {
            return 0;
        }
        tools
            .saturating_sub(self.low)
            .max(request.saturating_sub(self.input))
    }
}

#[derive(Default, Serialize)]
struct Totals {
    requests: usize,
    high_hits: usize,
    emergency_hits: usize,
    peak_tools: usize,
    peak_arguments: usize,
    peak_results: usize,
    peak_target: usize,
    peak_request: usize,
    cumulative_tools: usize,
    cumulative_request: usize,
    cumulative_arguments: usize,
    cumulative_results: usize,
    cumulative_history: usize,
}

#[derive(Default, Serialize)]
struct Timing {
    initial_messages: usize,
    rebuilt_messages: usize,
    appended_messages: usize,
    initial_context_us: u64,
    rebuild_context_us: u64,
    append_estimate_us: u64,
    request_json_us: u64,
    first_text_us: u64,
    responses_with_text: usize,
    responses_without_text: usize,
}

pub(crate) struct ToolContextObserver {
    limits: Watermarks,
    history: ToolTokens,
    current: ToolTokens,
    timing: Timing,
    provider: TokenUsage,
    totals: Totals,
}

impl ToolContextObserver {
    pub fn new(cfg: &SessionMemoryConfig, input: usize) -> Option<Self> {
        (cfg.tool_context_mode == ToolContextMode::Observe).then(|| Self {
            limits: Watermarks::new(input, cfg),
            history: ToolTokens::default(),
            current: ToolTokens::default(),
            timing: Timing::default(),
            provider: TokenUsage::default(),
            totals: Totals::default(),
        })
    }

    pub fn base_estimated(&mut self, messages: usize, started: Instant, rebuilt: bool) {
        let elapsed = started.elapsed().as_micros() as u64;
        if rebuilt {
            self.timing.rebuilt_messages += messages;
            self.timing.rebuild_context_us += elapsed;
        } else {
            self.timing.initial_messages += messages;
            self.timing.initial_context_us += elapsed;
        }
    }

    pub fn appended(&mut self, messages: usize, started: Instant) {
        self.timing.appended_messages += messages;
        self.timing.append_estimate_us += started.elapsed().as_micros() as u64;
    }

    pub fn response(
        &mut self,
        json: Duration,
        first_text: Option<Duration>,
        usage: Option<&TokenUsage>,
    ) {
        self.timing.request_json_us += json.as_micros() as u64;
        if let Some(first_text) = first_text {
            self.timing.first_text_us += first_text.as_micros() as u64;
            self.timing.responses_with_text += 1;
        } else {
            self.timing.responses_without_text += 1;
        }
        if let Some(usage) = usage {
            self.provider += usage;
        }
    }

    /// request 已包含工具 schema。两段计数均由增量估算器提供。
    pub fn observe(&mut self, history: ToolTokens, current: ToolTokens, request: usize) {
        self.history = history;
        self.current = current;
        let tools = self.history.tokens() + self.current.tokens();
        let target = self.limits.target(tools, request);
        if request > self.limits.input {
            log::info!(target: "tool_context", "blocked request={request} tools={tools} target={target} history={:?} current={:?}", self.history, self.current);
            return;
        }
        let t = &mut self.totals;
        t.requests += 1;
        t.high_hits += usize::from(tools >= self.limits.high);
        t.emergency_hits += usize::from(tools >= self.limits.emergency);
        let arguments = self.history.arguments + self.current.arguments;
        let results = self.history.results + self.current.results;
        t.peak_tools = t.peak_tools.max(tools);
        t.peak_arguments = t.peak_arguments.max(arguments);
        t.peak_results = t.peak_results.max(results);
        t.peak_target = t.peak_target.max(target);
        t.peak_request = t.peak_request.max(request);
        t.cumulative_tools += tools;
        t.cumulative_request += request;
        t.cumulative_arguments += arguments;
        t.cumulative_results += results;
        t.cumulative_history += self.history.tokens();
        log::debug!(target: "tool_context", "round={} request={request} tools={tools} target={target} history={:?} current={:?}", t.requests, self.history, self.current);
    }
}

#[cfg(test)]
mod tests;

// 正常结束、用户取消和请求失败都保留已尝试请求的统计。
impl Drop for ToolContextObserver {
    fn drop(&mut self) {
        if self.totals.requests > 0 {
            let level = if self.totals.peak_tools > 0 {
                log::Level::Info
            } else {
                log::Level::Debug
            };
            log::log!(target: "tool_context", level, "{}", serde_json::json!({
                "limits": self.limits, "history": self.history,
                "current": self.current, "totals": self.totals,
                "timing": self.timing, "provider": self.provider,
            }));
        }
    }
}
