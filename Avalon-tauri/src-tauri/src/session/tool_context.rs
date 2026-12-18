//! ReAct 工具上下文旁路统计。只读取请求投影，不保存消息或工具标识。

use std::time::{Duration, Instant};

use serde::Serialize;

use super::context::ToolTokens;
use crate::config::{SessionMemoryConfig, ToolContextMode};
use crate::llm::TokenUsage;

#[derive(Debug, Serialize)]
pub(crate) struct Watermarks {
    input: usize,
    pub(crate) high: usize,
    pub(crate) low: usize,
    emergency: usize,
}

impl Watermarks {
    pub(crate) fn new(input: usize, cfg: &SessionMemoryConfig) -> Self {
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

#[derive(Default, Serialize)]
pub(crate) struct ToolBatchExecution {
    pub logical_calls: usize,
    pub candidate_duplicates: usize,
    pub executed_calls: usize,
    pub blocked_calls: usize,
    pub cancelled_calls: usize,
    pub peak_raw_result_bytes: usize,
    pub projected_calls: usize,
    pub saved_result_tokens: usize,
}

#[derive(Default, Serialize)]
struct Batches {
    count: usize,
    logical_calls: usize,
    candidate_duplicates: usize,
    executed_calls: usize,
    blocked_calls: usize,
    cancelled_calls: usize,
    cumulative_preview_tokens: usize,
    min_available_result_tokens: Option<usize>,
    over_budget_batches: usize,
    peak_gap_tokens: usize,
    peak_raw_result_bytes: usize,
    projected_calls: usize,
    saved_result_tokens: usize,
    peak_projected_gap_tokens: usize,
}

#[derive(Clone, Copy, Default, Serialize)]
pub(crate) struct ActiveLayerStats {
    pub evaluations: usize,
    pub hard_evaluations: usize,
    pub cooldown_skips: usize,
    pub examined: usize,
    pub l1: usize,
    pub l2: usize,
    pub estimated_saved_tokens: usize,
    pub fallback_batches: usize,
}

#[derive(Default, Debug, Clone, Copy, serde::Serialize)]
pub(crate) struct ChainStats {
    pub batches: usize,
    pub reused: usize,
    pub fallbacks: usize,
    pub argument_tokens: usize,
    pub result_tokens: usize,
    pub protocol_tokens: usize,
    pub record_tokens: usize,
    pub saved_tokens: usize,
    pub first_changed: Option<usize>,
    pub prefix_tokens: usize,
}

pub(crate) struct ToolContextObserver {
    limits: Watermarks,
    history: ToolTokens,
    current: ToolTokens,
    timing: Timing,
    provider: TokenUsage,
    totals: Totals,
    batches: Batches,
    history_projection_fallbacks: usize,
    active_layers: Option<ActiveLayerStats>,
    chains: Option<ChainStats>,
}

impl ToolContextObserver {
    pub fn new(cfg: &SessionMemoryConfig, input: usize) -> Option<Self> {
        (cfg.tool_context_mode != ToolContextMode::Off).then(|| Self {
            limits: Watermarks::new(input, cfg),
            history: ToolTokens::default(),
            current: ToolTokens::default(),
            timing: Timing::default(),
            provider: TokenUsage::default(),
            totals: Totals::default(),
            batches: Batches::default(),
            history_projection_fallbacks: 0,
            active_layers: None,
            chains: None,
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

    pub fn history_projection_fallbacks(&mut self, count: usize) {
        self.history_projection_fallbacks += count;
    }

    pub fn active_layers(&mut self, stats: ActiveLayerStats) {
        self.active_layers = Some(stats);
    }

    pub fn chains(&mut self, stats: ChainStats) {
        self.chains = (stats.batches > 0 || stats.fallbacks > 0).then_some(stats);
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
        if let Some(chains) = self.chains {
            log::debug!(target: "tool_context", "chain_request projection={chains:?} provider_usage={usage:?}");
        }
    }

    /// 仅使用已追加消息的增量，正文包括失败、取消和熔断回执。
    pub fn tool_batch(
        &mut self,
        request_with_calls: usize,
        before: ToolTokens,
        after: ToolTokens,
        execution: ToolBatchExecution,
    ) {
        let protocol = after.protocol - before.protocol;
        let projected = after.results - before.results;
        let preview = projected.saturating_add(execution.saved_result_tokens);
        let fixed = request_with_calls.saturating_add(protocol);
        let available = self.limits.input.saturating_sub(fixed);
        let gap = fixed
            .saturating_add(preview)
            .saturating_sub(self.limits.input);
        let projected_gap = fixed
            .saturating_add(projected)
            .saturating_sub(self.limits.input);
        let b = &mut self.batches;
        b.count += 1;
        b.logical_calls += execution.logical_calls;
        b.candidate_duplicates += execution.candidate_duplicates;
        b.executed_calls += execution.executed_calls;
        b.blocked_calls += execution.blocked_calls;
        b.cancelled_calls += execution.cancelled_calls;
        b.cumulative_preview_tokens += preview;
        b.min_available_result_tokens = Some(
            b.min_available_result_tokens
                .map_or(available, |n| n.min(available)),
        );
        b.over_budget_batches += usize::from(gap > 0);
        b.peak_gap_tokens = b.peak_gap_tokens.max(gap);
        b.peak_raw_result_bytes = b.peak_raw_result_bytes.max(execution.peak_raw_result_bytes);
        b.projected_calls += execution.projected_calls;
        b.saved_result_tokens += execution.saved_result_tokens;
        b.peak_projected_gap_tokens = b.peak_projected_gap_tokens.max(projected_gap);
        log::debug!(target: "tool_context", "batch={} request_with_calls={request_with_calls} result_protocol_tokens={protocol} preview_tokens={preview} available_result_tokens={available} gap_tokens={gap} projected_gap_tokens={projected_gap} projected_calls={} saved_result_tokens={} logical_calls={} candidate_duplicates={} executed_calls={} blocked_calls={} cancelled_calls={} peak_raw_result_bytes={}",
            b.count, execution.projected_calls, execution.saved_result_tokens, execution.logical_calls, execution.candidate_duplicates, execution.executed_calls,
            execution.blocked_calls, execution.cancelled_calls, execution.peak_raw_result_bytes);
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
            let level = if self.totals.peak_tools > 0 || self.batches.count > 0 {
                log::Level::Info
            } else {
                log::Level::Debug
            };
            log::log!(target: "tool_context", level, "{}", serde_json::json!({
                "limits": self.limits, "history": self.history,
                "current": self.current, "totals": self.totals,
                "timing": self.timing, "provider": self.provider,
                "batches": self.batches,
                "history_projection_fallbacks": self.history_projection_fallbacks,
                "active_layers": self.active_layers,
                "chains": self.chains,
            }));
        }
    }
}
