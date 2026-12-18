//! 用历史工作记录替换已正常结束的完整工具批次。

mod candidate;

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::ops::Range;

use serde_json::{json, Value};

use crate::config::ModelConfig;
use crate::session::context::{estimate_messages_tokens, MessageTokens};
use crate::session::tool_context::ChainStats;
use crate::session::{
    Message, MessageOrigin, RecallAccess, RecallTarget, SessionData, SessionStore,
};

use candidate::Candidate;

const POLICY_VERSION: u8 = 1;
const CACHE_BYTES: usize = 64 * 1024;
// 每个写入候选都要经过 P3 的有界定位，单次评估限制定位次数。
const MAX_RECALL_CHECKS: usize = 4;
const MAX_CANDIDATES: usize = 64;

type Key = (String, String);

#[derive(Default)]
pub(super) struct ChainProjection {
    session: String,
    model: u64,
    frozen: HashMap<Key, u64>,
}

#[derive(Default)]
pub(super) struct Projection {
    chosen: Vec<(Key, u64)>,
    pub(super) stats: ChainStats,
}

struct Edit {
    wire: Range<usize>,
    replacement: Option<Value>,
}

impl ChainProjection {
    pub(super) fn activate(&mut self, session: &str, model: &ModelConfig, enabled: bool) {
        let mut hasher = DefaultHasher::new();
        (
            model.name.as_str(),
            model.modelname.as_str(),
            model.url.as_str(),
        )
            .hash(&mut hasher);
        let model = hasher.finish();
        if !enabled || self.session != session || self.model != model {
            self.frozen.clear();
            self.session = session.to_owned();
            self.model = model;
        }
    }

    pub(super) fn has_frozen(&self) -> bool {
        !self.frozen.is_empty()
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn project(
        &mut self,
        data: &SessionData,
        origin: &MessageOrigin,
        request: &str,
        messages: &mut Vec<Value>,
        positions: &mut [Option<usize>],
        base: &mut MessageTokens,
        needed: usize,
        session: &dyn SessionStore,
    ) -> Projection {
        let candidates = candidate::candidates(data, origin, request);
        let mut result = Projection::default();
        // 只回收已离开当前历史的决定，保留因本轮点名而暂时恢复原文的条目。
        if !self.frozen.is_empty() {
            let present: HashSet<_> = data
                .messages
                .iter()
                .filter_map(|message| {
                    let Message::Tool {
                        origin: Some(origin),
                        tool_call_id,
                        ..
                    } = message
                    else {
                        return None;
                    };
                    Some((origin.run_id.as_deref()?, tool_call_id.as_str()))
                })
                .collect();
            self.frozen
                .retain(|(run, call), _| present.contains(&(run.as_str(), call.as_str())));
        }
        let mut room = CACHE_BYTES.saturating_sub(self.frozen.keys().map(key_bytes).sum::<usize>());
        let mut remaining = needed;
        let mut checks = 0;
        let mut edits = Vec::new();
        let mut examined = 0;
        for candidate in candidates.iter().rev() {
            let key = (candidate.key.0.to_owned(), candidate.key.1.to_owned());
            let frozen = self.frozen.get(&key).copied();
            if frozen.is_none() {
                if remaining == 0 || key_bytes(&key) > room || examined == MAX_CANDIDATES {
                    continue;
                }
                examined += 1;
            }
            let Some((parts, fingerprint, previous, replacement)) =
                prepare(candidate, messages, positions)
            else {
                continue;
            };
            let reused = frozen == Some(fingerprint);
            if !reused && remaining == 0 {
                result.stats.fallbacks += 1;
                continue;
            }
            let saved = previous.total - replacement.total;
            if let Some((run_id, tool_call_id, expected)) = candidate.recall {
                if checks == MAX_RECALL_CHECKS {
                    result.stats.fallbacks += 1;
                    continue;
                }
                checks += 1;
                let available = session
                    .recall_tool_record(
                        &data.id,
                        RecallTarget::Arguments {
                            tool_call_id,
                            run_id: Some(run_id),
                        },
                        RecallAccess::Model(origin),
                    )
                    .ok()
                    .and_then(|stored| serde_json::from_str::<Value>(&stored).ok())
                    .is_some_and(|stored| &stored == expected);
                if !available {
                    result.stats.fallbacks += 1;
                    continue;
                }
            }
            if !reused {
                if frozen.is_none() {
                    room -= key_bytes(&key);
                }
                result.chosen.push((key, fingerprint));
            }
            remaining = remaining.saturating_sub(saved);
            replace_counts(base, &previous, &replacement);
            result.stats.batches += previous.tools.batches;
            result.stats.reused += usize::from(reused);
            result.stats.argument_tokens += previous.tools.arguments;
            result.stats.result_tokens += previous.tools.results;
            result.stats.protocol_tokens += previous.tools.protocol;
            result.stats.record_tokens += replacement.tools.results;
            result.stats.saved_tokens += saved;
            edits.extend(parts);
        }
        if !edits.is_empty() {
            edits.sort_unstable_by_key(|edit| edit.wire.start);
            let first = edits[0].wire.start;
            result.stats.first_changed = Some(first);
            result.stats.prefix_tokens = estimate_messages_tokens(&messages[..first]);
            remap(positions, &edits);
            for edit in edits.into_iter().rev() {
                messages.splice(edit.wire, edit.replacement);
            }
        }
        result
    }

    pub(super) fn commit(&mut self, projection: Projection) {
        self.frozen.extend(projection.chosen);
    }
}

fn key_bytes(key: &Key) -> usize {
    std::mem::size_of::<(Key, u64)>() + key.0.capacity() + key.1.capacity()
}

/// 把存储范围对应到当前请求中的完整、连续工具批次。
fn wire_range(range: &Range<usize>, positions: &[Option<usize>]) -> Option<Range<usize>> {
    let positions = positions.get(range.clone())?;
    let start = positions.first().copied().flatten()?;
    positions
        .iter()
        .enumerate()
        .all(|(offset, index)| *index == Some(start + offset))
        .then_some(start..start + positions.len())
}

fn prepare(
    candidate: &Candidate<'_>,
    messages: &[Value],
    positions: &[Option<usize>],
) -> Option<(Vec<Edit>, u64, MessageTokens, MessageTokens)> {
    let mut previous = MessageTokens::default();
    let mut replacement = MessageTokens::default();
    let mut edits = Vec::new();
    let mut hasher = DefaultHasher::new();
    POLICY_VERSION.hash(&mut hasher);
    candidate.record.hash(&mut hasher);
    if let Some(retained) = candidate.retained {
        let start = wire_range(&(retained..retained + 2), positions)?.start;
        messages.get(start + 1)?["content"]
            .as_str()?
            .hash(&mut hasher);
    }
    for (index, range) in candidate.ranges.iter().enumerate() {
        let wire = wire_range(range, positions)?;
        let parts = messages.get(wire.clone())?;
        let assistant = parts.first()?;
        let explanation = assistant["content"].as_str()?;
        let calls = assistant["tool_calls"].as_array()?;
        if assistant["role"] != "assistant" || calls.len() + 1 != parts.len() {
            return None;
        }
        for (call, result) in calls.iter().zip(&parts[1..]) {
            if result["role"] != "tool" || call["id"] != result["tool_call_id"] {
                return None;
            }
            call["id"].as_str()?.hash(&mut hasher);
            call["function"]["arguments"].as_str()?.hash(&mut hasher);
            result["content"].as_str()?.hash(&mut hasher);
        }
        explanation.hash(&mut hasher);
        for part in parts {
            previous.append(part, true);
        }
        let next = if index == 0 {
            let content = if explanation.is_empty() {
                candidate.record.clone()
            } else {
                format!("{explanation}\n\n{}", candidate.record)
            };
            Some(json!({"role":"assistant", "content":content}))
        } else if !explanation.is_empty() {
            Some(json!({"role":"assistant", "content":explanation}))
        } else {
            None
        };
        if let Some(next) = &next {
            replacement.append(next, true);
            if index == 0 {
                let prose = json!({"role":"assistant", "content":explanation});
                let ordinary = if explanation.is_empty() {
                    0
                } else {
                    estimate_messages_tokens(&[prose])
                };
                replacement.tools.results +=
                    estimate_messages_tokens(std::slice::from_ref(next)) - ordinary;
            }
        }
        edits.push(Edit {
            wire,
            replacement: next,
        });
    }
    (previous.total > replacement.total).then(|| (edits, hasher.finish(), previous, replacement))
}

fn replace_counts(base: &mut MessageTokens, old: &MessageTokens, new: &MessageTokens) {
    base.total = base.total - old.total + new.total;
    base.tools.calls -= old.tools.calls;
    base.tools.batches -= old.tools.batches;
    base.tools.arguments -= old.tools.arguments;
    base.tools.protocol -= old.tools.protocol;
    base.tools.results = base.tools.results - old.tools.results + new.tools.results;
}

fn remap(positions: &mut [Option<usize>], edits: &[Edit]) {
    let mut prior = 0;
    let mut shifted = 0;
    for position in positions {
        let Some(index) = *position else { continue };
        while let Some(edit) = edits.get(prior).filter(|edit| edit.wire.end <= index) {
            shifted += edit.wire.len() - usize::from(edit.replacement.is_some());
            prior += 1;
        }
        // 已替换的位置不再对应原生批次，后续评估不得再次选中。
        *position = (!edits
            .get(prior)
            .is_some_and(|edit| edit.wire.contains(&index)))
        .then(|| index - shifted);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p4_poll_delta_matches_the_wire_and_preserves_the_retained_snapshot() {
        let batch = |id: &str, explanation: &str| {
            [
                json!({"role":"assistant", "content":explanation, "tool_calls":[{
                    "id":id, "type":"function", "function":{"name":"list_scheduled_tasks", "arguments":"{}"}
                }]}),
                json!({"role":"tool", "tool_call_id":id, "content":"清单内容\n".repeat(100)}),
            ]
        };
        let mut messages = vec![json!({"role":"user", "content":"查询任务"})];
        messages.extend(batch("first", "开始查询"));
        messages.extend(batch("again", "过一会儿再查询"));
        messages.extend(batch("retained", "确认当前清单"));
        messages.push(json!({"role":"assistant", "content":"已完成"}));
        let kept = messages[5..].to_vec();
        let mut positions = vec![
            None,
            Some(1),
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
            None,
        ];
        let candidate = Candidate {
            ranges: vec![1..3, 3..5],
            record: "[历史证据] 两份快照与保留快照相同".into(),
            recall: None,
            retained: Some(5),
            key: ("run", "first"),
        };
        let mut counts = MessageTokens::default();
        for message in &messages {
            counts.append(message, true);
        }
        let (edits, _, previous, replacement) = prepare(&candidate, &messages, &positions).unwrap();
        replace_counts(&mut counts, &previous, &replacement);
        remap(&mut positions, &edits);
        for edit in edits.into_iter().rev() {
            messages.splice(edit.wire, edit.replacement);
        }
        assert_eq!(counts.total, estimate_messages_tokens(&messages));
        assert_eq!(counts.tools.calls, 1);
        assert_eq!(counts.tools.batches, 1);
        assert!(counts.tools.results > replacement.tools.results);
        assert_eq!(&messages[3..], kept);
        assert_eq!(messages[2]["content"], "过一会儿再查询");
        assert_eq!(
            positions,
            [None, None, None, None, None, Some(3), Some(4), None]
        );
    }
}
