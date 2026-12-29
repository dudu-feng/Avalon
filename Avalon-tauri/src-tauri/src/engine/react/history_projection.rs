//! 在用户轮次边界缩短可回读的旧工具正文；普通 ReAct 不进入这里。

use std::collections::{hash_map::DefaultHasher, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::time::Instant;

use serde_json::Value;

use crate::session::context::{estimate_text_tokens, ContextBudget, MessageTokens};
use crate::session::tool_context::Watermarks;
use crate::session::{ArtifactRef, Message, MessageOrigin, MessageSource, SessionData};

pub(super) mod candidate;
use candidate::{batches, body, Batch};

const CACHE_BYTES: usize = 256 * 1024;
const POLICY_VERSION: u8 = 1;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Scope(MessageSource, Option<String>, Option<String>, Option<String>, Option<String>);

impl From<&MessageOrigin> for Scope {
    fn from(origin: &MessageOrigin) -> Self {
        match origin.source {
            MessageSource::Desktop => Self(origin.source, None, None, None, None),
            MessageSource::Task => Self(origin.source, origin.task_id.clone(), None, None, None),
            _ => Self(
                origin.source,
                origin.chat_id.clone(),
                origin.sender_id.clone(),
                origin.bot_id.clone(),
                origin.chat_type.clone(),
            ),
        }
    }
}

pub(super) struct Frozen {
    scope: Scope,
    fingerprint: u64,
    pub(super) bodies: Vec<Option<String>>,
    pub(super) receipt: bool,
}

impl Frozen {
    pub(super) fn for_batch(
        batch: &Batch<'_>,
        origin: &MessageOrigin,
        bodies: Vec<Option<String>>,
        receipt: bool,
    ) -> Self {
        Self {
            scope: Scope::from(origin),
            fingerprint: fingerprint(batch),
            bodies,
            receipt,
        }
    }

    pub(super) fn bytes(&self, id: &str) -> usize {
        std::mem::size_of::<Self>()
            + id.len() * 2
            + self.scope.1.as_ref().map_or(0, String::len)
            + self.scope.2.as_ref().map_or(0, String::len)
            + self.scope.3.as_ref().map_or(0, String::len)
            + self.scope.4.as_ref().map_or(0, String::len)
            + self.bodies.capacity() * std::mem::size_of::<Option<String>>()
            + self
                .bodies
                .iter()
                .flatten()
                .map(String::capacity)
                .sum::<usize>()
    }
}

#[derive(Default)]
pub(crate) struct HistoryProjection {
    pub(super) chains: super::chain_projection::ChainProjection,
    session: String,
    frozen: HashMap<String, Frozen>,
    checkpoint: Option<Checkpoint>,
}

struct Checkpoint {
    scope: Scope,
    newest: Option<String>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Pressure {
    #[default]
    None,
    High,
    Hard,
}

pub(super) fn pressure(request: usize, budget: ContextBudget, anchor: usize) -> Pressure {
    if budget.input_budget == 0 {
        Pressure::None
    } else if request > budget.input_budget {
        Pressure::Hard
    } else if anchor < budget.trigger_tokens
        && request
            >= budget
                .trigger_tokens
                .min(budget.input_budget.saturating_mul(85) / 100)
    {
        Pressure::High
    } else {
        Pressure::None
    }
}

#[derive(Default)]
pub(super) struct Pending {
    entries: Vec<(String, Frozen)>,
}

#[derive(Default)]
struct Metrics {
    reused: usize,
    fallback: usize,
    l1: usize,
    l2: usize,
    first: Option<usize>,
}

impl Pending {
    pub(super) fn commit(self, state: &mut HistoryProjection) {
        state.frozen.extend(self.entries);
    }
}

fn key<'a>(batch: &Batch<'a>) -> &'a str {
    &batch.entries[0].artifact.id
}

fn fingerprint(batch: &Batch<'_>) -> u64 {
    let mut hasher = DefaultHasher::new();
    POLICY_VERSION.hash(&mut hasher);
    for entry in &batch.entries {
        entry.artifact.id.hash(&mut hasher);
        entry.artifact.bytes.hash(&mut hasher);
        entry.artifact.chars.hash(&mut hasher);
        entry.call_id.hash(&mut hasher);
        entry.path.hash(&mut hasher);
        entry.content.hash(&mut hasher);
    }
    hasher.finish()
}

fn replace(messages: &mut [Value], base: &mut MessageTokens, index: usize, text: String) -> bool {
    let Some(old) = messages[index]["content"].as_str() else {
        return false;
    };
    let before = estimate_text_tokens(old);
    let after = estimate_text_tokens(&text);
    if before <= after {
        return false;
    }
    base.total -= before - after;
    base.tools.results -= before - after;
    messages[index]["content"] = Value::String(text);
    true
}

impl HistoryProjection {
    pub(super) fn room(&self, session: &str) -> usize {
        if session != self.session {
            return CACHE_BYTES;
        }
        CACHE_BYTES.saturating_sub(
            self.frozen
                .iter()
                .map(|(id, frozen)| frozen.bytes(id))
                .sum::<usize>(),
        )
    }

    pub(super) fn promote(
        &mut self,
        session: &str,
        entries: impl Iterator<Item = (String, Frozen)>,
    ) {
        self.set_session(session);
        let mut remaining = self.room(session);
        for (id, frozen) in entries {
            let bytes = frozen.bytes(&id);
            if bytes <= remaining && !self.frozen.contains_key(&id) {
                self.frozen.insert(id, frozen);
                remaining -= bytes;
            }
        }
    }

    fn set_session(&mut self, session: &str) {
        if self.session != session {
            self.session = session.to_string();
            self.frozen.clear();
            self.checkpoint = None;
        }
    }

    /// `anchor=None` 表示历史压缩重组，只允许复用。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn project(
        &mut self,
        data: &SessionData,
        origin: &MessageOrigin,
        request: &str,
        messages: &mut [Value],
        positions: &[Option<usize>],
        base: &mut MessageTokens,
        budget: ContextBudget,
        water: &Watermarks,
        anchor: Option<usize>,
        available: impl Fn(&ArtifactRef) -> bool,
    ) -> Pending {
        let mut pending = Pending::default();
        if data.id.is_empty() {
            return pending;
        }
        self.set_session(&data.id);
        let started = Instant::now();
        let before = base.total;
        let initial = anchor.map_or(Pressure::None, |anchor| pressure(before, budget, anchor));
        if initial == Pressure::None && self.frozen.is_empty() && self.checkpoint.is_none() {
            return pending;
        }
        let scope = Scope::from(origin);
        if !self.frozen.is_empty() || self.checkpoint.is_some() {
            // 回收已被轮末或请求前压缩移出的项，不淘汰仍在历史中的决定。
            let checkpoint_id = self
                .checkpoint
                .as_ref()
                .and_then(|last| last.newest.as_deref());
            let present: HashSet<_> = data
                .messages
                .iter()
                .filter_map(|message| match message {
                    Message::Tool {
                        artifact: Some(reference),
                        ..
                    } if self.frozen.contains_key(&reference.id)
                        || checkpoint_id == Some(reference.id.as_str()) =>
                    {
                        Some(reference.id.as_str())
                    }
                    _ => None,
                })
                .collect();
            self.frozen.retain(|id, _| present.contains(id.as_str()));
            if checkpoint_id.is_some_and(|id| !present.contains(id)) {
                self.checkpoint = None;
            }
        }
        if initial == Pressure::None && self.frozen.is_empty() {
            return pending;
        }
        let batches = batches(data, origin, request);
        let mut metrics = Metrics::default();
        let mut used_bytes: usize = self.frozen.iter().map(|(id, value)| value.bytes(id)).sum();
        let mut checks = HashMap::new();
        let mut usable = |reference: &ArtifactRef| {
            *checks
                .entry(reference.id.clone())
                .or_insert_with(|| available(reference))
        };
        let mut fresh = Vec::new();
        for batch in &batches {
            let id = key(batch);
            if let Some(frozen) = self.frozen.get(id) {
                if frozen.scope != scope || frozen.fingerprint != fingerprint(batch) {
                    continue;
                }
                if batch.entries.iter().all(|entry| usable(entry.artifact)) {
                    for (entry, text) in batch.entries.iter().zip(&frozen.bodies) {
                        if let (Some(index), Some(text)) = (positions[entry.stored], text) {
                            if replace(messages, base, index, text.clone()) {
                                metrics.reused += 1;
                            }
                        }
                    }
                } else {
                    for entry in &batch.entries {
                        if !usable(entry.artifact) {
                            let suffix = format!("\n\n[完整结果: artifact:{}]", entry.artifact.id);
                            if let (Some(index), Some(text)) =
                                (positions[entry.stored], entry.content.strip_suffix(&suffix))
                            {
                                if replace(messages, base, index, text.to_string()) {
                                    metrics.first =
                                        Some(metrics.first.map_or(index, |first| first.min(index)));
                                }
                            }
                        }
                    }
                    metrics.fallback += 1;
                    // 保留失效项直到原记录退出历史，后续请求也不重新暴露失效链接。
                }
            } else {
                fresh.push(batch);
            }
        }
        let pressure = anchor.map_or(Pressure::None, |anchor| {
            pressure(base.total, budget, anchor)
        });
        let mut reason = "reuse";
        if pressure != Pressure::None {
            let newest = batches.last().map(key);
            let previous = self.checkpoint.as_ref().filter(|last| last.scope == scope);
            let growth = previous.map_or(usize::MAX, |last| {
                let start = if let Some(id) = last.newest.as_deref() {
                    let Some(index) = batches.iter().position(|batch| key(batch) == id) else {
                        // 请求保护条件变动时，不能把旧批当成新增。
                        return 0;
                    };
                    index + 1
                } else {
                    0
                };
                batches[start..]
                    .iter()
                    .flat_map(|batch| &batch.entries)
                    .filter_map(|entry| messages[positions[entry.stored]?]["content"].as_str())
                    .map(estimate_text_tokens)
                    .sum()
            });
            let evaluate = pressure == Pressure::Hard
                || previous.is_none()
                || growth >= water.high.saturating_sub(water.low).max(1);
            reason = if evaluate {
                if pressure == Pressure::Hard {
                    "hard"
                } else {
                    "high"
                }
            } else {
                "cooldown"
            };
            if evaluate {
                self.checkpoint = Some(Checkpoint {
                    scope: scope.clone(),
                    newest: newest.map(str::to_string),
                });
                let target = if pressure == Pressure::Hard {
                    base.total - budget.input_budget
                } else {
                    base.tools.tokens().saturating_sub(water.low)
                };
                let mut saved = 0;
                // 第二遍只加深本次尚未发送的草稿，不触碰已经冻结的正文。
                let mut selected = HashMap::<&str, (Frozen, usize)>::new();
                for receipt in [false, true] {
                    if receipt && pressure != Pressure::Hard {
                        break;
                    }
                    for batch in fresh.iter().rev() {
                        if saved >= target {
                            break;
                        }
                        let id = key(batch);
                        let mut saving = 0;
                        let bodies = batch
                            .entries
                            .iter()
                            .map(|entry| {
                                let index = positions[entry.stored]?;
                                let old = messages[index]["content"].as_str()?;
                                let next = body(entry, receipt);
                                let delta = estimate_text_tokens(old)
                                    .saturating_sub(estimate_text_tokens(&next));
                                if delta == 0 {
                                    return None;
                                }
                                saving += delta;
                                Some(next)
                            })
                            .collect();
                        let prior = selected.get(id);
                        let prior_saving = prior.map_or(0, |(_, saving)| *saving);
                        if saving <= prior_saving {
                            continue;
                        }
                        let frozen = Frozen {
                            scope: scope.clone(),
                            fingerprint: fingerprint(batch),
                            bodies,
                            receipt,
                        };
                        let cost = frozen.bytes(id);
                        let without_prior =
                            used_bytes - prior.map_or(0, |(entry, _)| entry.bytes(id));
                        if without_prior.saturating_add(cost) > CACHE_BYTES
                            || !batch.entries.iter().all(|entry| usable(entry.artifact))
                        {
                            continue;
                        }
                        used_bytes = without_prior + cost;
                        saved += saving - prior_saving;
                        selected.insert(id, (frozen, saving));
                    }
                }
                for batch in fresh {
                    let id = key(batch);
                    let Some((frozen, _)) = selected.remove(id) else {
                        continue;
                    };
                    for (entry, text) in batch.entries.iter().zip(&frozen.bodies) {
                        if let (Some(index), Some(text)) = (positions[entry.stored], text) {
                            if replace(messages, base, index, text.clone()) {
                                if frozen.receipt {
                                    metrics.l2 += 1;
                                } else {
                                    metrics.l1 += 1;
                                }
                                metrics.first =
                                    Some(metrics.first.map_or(index, |first| first.min(index)));
                            }
                        }
                    }
                    pending.entries.push((id.to_string(), frozen));
                }
            }
        }
        log::debug!(target: "tool_context", "history_layers reason={reason} batches={} reused={} fallback_batches={} l1={} l2={} saved_tokens={} first_changed={:?} elapsed_us={}", batches.len(), metrics.reused, metrics.fallback, metrics.l1, metrics.l2, before.saturating_sub(base.total), metrics.first, started.elapsed().as_micros());
        pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p22_pressure_ignores_tool_watermarks_and_preserves_anchor_trigger() {
        let budget = ContextBudget {
            context_window: 128_000,
            max_output_tokens: 8_192,
            safety_margin: 6_400,
            input_budget: 113_408,
            trigger_tokens: 100_000,
            memory_tokens: 0,
        };
        // 文档中四十批回放的整体峰值，即使工具越过紧急水位也不触发历史替换。
        assert!(pressure(39_676, budget, 0) == Pressure::None);
        assert!(pressure(96_395, budget, 0) == Pressure::None);
        assert!(pressure(96_396, budget, 0) == Pressure::High);
        assert!(pressure(96_396, budget, 100_000) == Pressure::None);
        assert!(pressure(113_408, budget, 0) == Pressure::High);
        assert!(pressure(113_409, budget, 100_000) == Pressure::Hard);
        let lower = ContextBudget {
            trigger_tokens: 40_000,
            ..budget
        };
        assert!(pressure(39_999, lower, 0) == Pressure::None);
        assert!(pressure(40_000, lower, 0) == Pressure::High);
    }
}
