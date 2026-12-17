//! 同轮已发送工具批次的有界精简。常规请求仅检查增量计数。

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;

use serde_json::Value;

use crate::engine::ToolExecutionStatus;
use crate::session::context::{estimate_text_tokens, ContextBudget, MessageTokens};
use crate::session::tool_context::{ActiveLayerStats, Watermarks};
use crate::session::{ArtifactRef, Message, MessageOrigin};
use crate::tool::history_tools::{tool_result_artifact_id, RECALL_UNAVAILABLE};

use super::history_projection::{
    candidate::{body, normalize_reference, read_entry, Batch, RECENT_BATCHES},
    pressure, Frozen, HistoryProjection, Pressure,
};

struct Index {
    stored: Range<usize>,
    // 压缩只改基底。相对当前轮尾部的位置不会移动。
    position: usize,
    l1_done: bool,
    exhausted: bool,
}

struct Applied {
    stored: Range<usize>,
    position: usize,
    id: String,
    decision: Frozen,
}

pub(super) struct ActiveProjection {
    request: String,
    recent: VecDeque<Option<Index>>,
    ready: Vec<Index>,
    frozen: Vec<Applied>,
    recalled: HashSet<String>,
    new_recalls: HashMap<String, bool>,
    appended_tokens: usize,
    generation: usize,
    checked: Option<(usize, usize)>,
    held_bytes: usize,
    pub(super) stats: ActiveLayerStats,
}

fn reference(message: &Message) -> Option<&ArtifactRef> {
    match message {
        Message::Tool { artifact, .. } => artifact.as_ref(),
        _ => None,
    }
}

impl ActiveProjection {
    pub(super) fn new(request: &str) -> Self {
        Self {
            request: normalize_reference(request),
            recent: VecDeque::with_capacity(RECENT_BATCHES + 1),
            ready: Vec::new(),
            frozen: Vec::new(),
            recalled: HashSet::new(),
            new_recalls: HashMap::new(),
            appended_tokens: 0,
            generation: 0,
            checked: None,
            held_bytes: 0,
            stats: ActiveLayerStats::default(),
        }
    }

    pub(super) fn record(
        &mut self,
        stored: Range<usize>,
        position: usize,
        persisted: &[Message],
        added_tokens: usize,
    ) {
        self.appended_tokens = self.appended_tokens.saturating_add(added_tokens);
        let mut pure_read = !stored.is_empty();
        for message in &persisted[stored.clone()] {
            let Message::Tool {
                name,
                arguments,
                status,
                artifact,
                content,
                ..
            } = message
            else {
                pure_read = false;
                continue;
            };
            pure_read &= name == "read_file"
                && *status == Some(ToolExecutionStatus::Success)
                && artifact.is_some();
            if name == "read_tool_result" {
                if let Some(id) = tool_result_artifact_id(arguments) {
                    self.recalled.insert(id.to_string());
                    self.new_recalls.insert(
                        id.to_string(),
                        *status == Some(ToolExecutionStatus::Failed)
                            && content.starts_with(RECALL_UNAVAILABLE),
                    );
                }
            }
        }
        self.recent.push_back(pure_read.then_some(Index {
            stored,
            position,
            l1_done: false,
            exhausted: false,
        }));
        if self.recent.len() > RECENT_BATCHES {
            if let Some(Some(index)) = self.recent.pop_front() {
                self.ready.push(index);
                self.generation = self.generation.saturating_add(1);
            }
        }
    }

    pub(super) fn capacity_needed(
        &mut self,
        base: &MessageTokens,
        current: &MessageTokens,
        budget: ContextBudget,
        water: &Watermarks,
    ) -> bool {
        if self.ready.is_empty() {
            return false;
        }
        let request = base.total.saturating_add(current.total);
        match pressure(request, budget, 0) {
            Pressure::None => false,
            Pressure::Hard => true,
            Pressure::High
                if base.tools.tokens().saturating_add(current.tools.tokens()) > water.low =>
            {
                let ready = self.checked.is_none_or(|(generation, tokens)| {
                    self.generation > generation
                        && self.appended_tokens.saturating_sub(tokens)
                            >= water.high.saturating_sub(water.low).max(1)
                });
                self.stats.cooldown_skips += usize::from(!ready);
                ready
            }
            Pressure::High => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn relieve(
        &mut self,
        persisted: &[Message],
        messages: &mut [Value],
        base: &MessageTokens,
        current: &mut MessageTokens,
        budget: ContextBudget,
        water: &Watermarks,
        cache_room: usize,
        origin: &MessageOrigin,
        available: impl Fn(&ArtifactRef) -> bool,
    ) {
        self.checked = Some((self.generation, self.appended_tokens));
        let before = base.total.saturating_add(current.total);
        let hard = before > budget.input_budget;
        let target = if hard {
            before - budget.input_budget
        } else {
            base.tools
                .tokens()
                .saturating_add(current.tools.tokens())
                .saturating_sub(water.low)
        };
        let mut bytes = self.held_bytes;
        let mut saved = 0;
        let mut selected = HashMap::<usize, (String, Frozen, usize)>::new();
        let mut checked = HashMap::new();
        let mut examined = 0;
        for receipt in [false, true] {
            if receipt && !hard {
                break;
            }
            for index in self.ready.iter_mut().rev() {
                if saved >= target {
                    break;
                }
                if index.exhausted || !receipt && index.l1_done {
                    continue;
                }
                examined += 1;
                let count = index.stored.len();
                let entries = index
                    .stored
                    .clone()
                    .map(|i| read_entry(&persisted[i], i, &self.request))
                    .collect::<Option<Vec<_>>>();
                let Some(entries) = entries else {
                    index.exhausted = true;
                    continue;
                };
                if entries
                    .iter()
                    .any(|entry| self.recalled.contains(&entry.artifact.id))
                {
                    index.exhausted = true;
                    continue;
                }
                let batch = Batch { entries };
                let id = &batch.entries[0].artifact.id;
                let mut saving = 0;
                let bodies = (0..count)
                    .map(|i| {
                        let old = messages[index.position + i]["content"].as_str()?;
                        let next = body(&batch.entries[i], receipt);
                        let delta =
                            estimate_text_tokens(old).saturating_sub(estimate_text_tokens(&next));
                        if delta == 0 {
                            return None;
                        }
                        saving += delta;
                        Some(next)
                    })
                    .collect();
                if receipt {
                    index.exhausted = true;
                } else {
                    index.l1_done = true;
                }
                let prior = selected.get(&index.position);
                let previous = prior.map_or(0, |(_, _, saving)| *saving);
                if saving <= previous {
                    continue;
                }
                let frozen = Frozen::for_batch(&batch, origin, bodies, receipt);
                let cost = frozen.bytes(id);
                let without_prior = bytes - prior.map_or(0, |(id, entry, _)| entry.bytes(id));
                if without_prior.saturating_add(cost) > cache_room {
                    // 已耗尽缓存时，硬预算仍可继续找更短回执，不逐出已冻结正文。
                    continue;
                }
                if !batch.entries.iter().all(|entry| {
                    *checked
                        .entry(entry.artifact.id.clone())
                        .or_insert_with(|| available(entry.artifact))
                }) {
                    index.exhausted = true;
                    continue;
                }
                bytes = without_prior + cost;
                saved += saving - previous;
                selected.insert(index.position, (id.clone(), frozen, saving));
            }
        }
        let mut first = None;
        let mut l1 = 0;
        let mut l2 = 0;
        self.ready.retain(|index| {
            if let Some((id, decision, _)) = selected.remove(&index.position) {
                for (offset, text) in decision.bodies.iter().enumerate() {
                    if let Some(text) = text {
                        let at = index.position + offset;
                        replace(&mut messages[at], current, text.clone());
                        first = Some(first.map_or(at, |prior: usize| prior.min(at)));
                        if decision.receipt {
                            l2 += 1;
                        } else {
                            l1 += 1;
                        }
                    }
                }
                self.frozen.push(Applied {
                    stored: index.stored.clone(),
                    position: index.position,
                    id,
                    decision,
                });
                false
            } else {
                !index.exhausted
            }
        });
        self.held_bytes = bytes;
        self.stats.evaluations += 1;
        self.stats.hard_evaluations += usize::from(hard);
        self.stats.examined += examined;
        self.stats.l1 += l1;
        self.stats.l2 += l2;
        self.stats.estimated_saved_tokens += saved;
        log::debug!(target: "tool_context", "active_layers reason={} before={before} after={} examined={examined} l1={l1} l2={l2} saved_tokens={saved} first_changed_tail={first:?}", if hard { "hard" } else { "high" }, base.total.saturating_add(current.total));
    }

    /// 只在显式回读或历史重组时探测已冻结的引用。必要时恢复整批。
    pub(super) fn revalidate(
        &mut self,
        persisted: &[Message],
        messages: &mut [Value],
        current: &mut MessageTokens,
        rebuilt: bool,
        available: impl Fn(&ArtifactRef) -> bool,
    ) {
        if !rebuilt && self.new_recalls.is_empty() {
            return;
        }
        let recalled = std::mem::take(&mut self.new_recalls);
        self.frozen.retain(|batch| {
            let entries = &persisted[batch.stored.clone()];
            if !rebuilt && !entries.iter().filter_map(reference).any(|artifact| recalled.contains_key(&artifact.id)) {
                return true;
            }
            let valid: Vec<_> = entries.iter().map(|entry| reference(entry).is_some_and(|artifact| {
                recalled.get(&artifact.id) != Some(&true) && available(artifact)
            })).collect();
            if valid.iter().all(|valid| *valid) { return true; }
            for (offset, (entry, valid)) in entries.iter().zip(valid).enumerate() {
                let Message::Tool { content, model_projection, .. } = entry else { continue };
                let text = if valid { model_projection.as_deref().unwrap_or(content) }
                else if let Some(artifact) = reference(entry) {
                    let suffix = format!("\n\n[完整结果: artifact:{}]", artifact.id);
                    content.strip_suffix(&suffix).unwrap_or(content)
                } else { content };
                replace(&mut messages[batch.position + offset], current, text.to_string());
            }
            self.held_bytes -= batch.decision.bytes(&batch.id);
            self.stats.fallback_batches += 1;
            log::debug!(target: "tool_context", "active_layers reason=unavailable fallback_batches=1 first_changed_tail={}", batch.position);
            false
        });
    }

    pub(super) fn finish(self, session: &str, history: &mut HistoryProjection) {
        if !self.frozen.is_empty() {
            history.promote(
                session,
                self.frozen
                    .into_iter()
                    .map(|entry| (entry.id, entry.decision)),
            );
        }
    }
}

fn replace(message: &mut Value, tokens: &mut MessageTokens, text: String) {
    let old = estimate_text_tokens(message["content"].as_str().unwrap_or_default());
    let new = estimate_text_tokens(&text);
    tokens.total = tokens.total - old + new;
    tokens.tools.results = tokens.tools.results - old + new;
    message["content"] = Value::String(text);
}
