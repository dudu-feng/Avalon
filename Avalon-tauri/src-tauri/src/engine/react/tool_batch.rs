use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use futures_util::{stream::FuturesUnordered, StreamExt};
use serde_json::Value;
use tokio::sync::watch;

use crate::llm::ToolCall;
use crate::session::{tool_context::ToolBatchExecution, ArtifactRef};
use crate::tool::{
    tool_execution_stopped, DeliveryFailure, RawResultBytes, ToolContext, ToolProjectionEvidence,
    ToolRegistry,
};

use super::{tool_offered, EngineEvent, ToolExecutionStatus};

const TOOL_FAILURE_LIMIT: usize = 5;
const TOOL_RETRY_BLOCKED: &str = "同一工具使用相同参数已达到本次运行的失败上限。请换用能解决问题的参数或工具，或者说明未完成的原因。";
const TOOL_CANCELLED: &str = "已取消，未执行。";

type FailureKey = (String, Value);
#[derive(Default)]
pub(super) struct FailureState {
    count: usize,
    delivery_blocked: bool,
}
pub(super) type ToolFailureCounts = HashMap<FailureKey, FailureState>;

pub(super) struct PreparedTool {
    pub content: String,
    pub artifact: Option<ArtifactRef>,
    pub status: ToolExecutionStatus,
    pub evidence: Option<ToolProjectionEvidence>,
}

pub(super) fn validate_calls(calls: &[ToolCall], ids: &mut HashSet<String>) -> anyhow::Result<()> {
    for call in calls {
        anyhow::ensure!(
            !call.id.trim().is_empty()
                && !call.name.trim().is_empty()
                && ids.insert(call.id.clone()),
            "模型返回了缺少名称、缺少 ID 或重复 ID 的工具调用。"
        );
    }
    Ok(())
}

fn failure_key(call: &ToolCall) -> FailureKey {
    (call.name.clone(), call.arguments.clone())
}

fn blocked(failures: &ToolFailureCounts, key: &FailureKey) -> Option<&'static str> {
    let state = failures.get(key)?;
    if state.delivery_blocked {
        Some("上次发送已有部分送达或回执未确认，本轮禁止整批重发，请先核对渠道。")
    } else {
        (state.count >= TOOL_FAILURE_LIMIT).then_some(TOOL_RETRY_BLOCKED)
    }
}

fn register_failure(failures: &mut ToolFailureCounts, key: FailureKey, error: String) -> String {
    let count = &mut failures.entry(key).or_default().count;
    *count += 1;
    if *count == TOOL_FAILURE_LIMIT {
        format!("{TOOL_RETRY_BLOCKED}\n错误详情：{error}")
    } else {
        error
    }
}

fn candidate_duplicates(
    calls: &[ToolCall],
    parallel_read: impl Fn(&ToolCall) -> bool,
    mut collect: Option<&mut [bool]>,
) -> usize {
    let mut seen = HashMap::new();
    let mut duplicates = 0;
    for (index, call) in calls.iter().enumerate() {
        if !parallel_read(call) {
            seen.clear();
            continue;
        }
        match seen.entry(&call.arguments) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(index);
            }
            std::collections::hash_map::Entry::Occupied(slot) => {
                duplicates += 1;
                if let Some(collect) = collect.as_deref_mut() {
                    collect[*slot.get()] = true;
                    collect[index] = true;
                }
            }
        }
    }
    duplicates
}

/// 分组以顺序调用和重复失败键为屏障。每个在途 future 占一个许可。
#[allow(clippy::too_many_arguments)]
pub(super) async fn execute(
    tools: &dyn ToolRegistry,
    ctx: &ToolContext,
    schema: &[Value],
    calls: &[ToolCall],
    limit: usize,
    failures: &mut ToolFailureCounts,
    cancel: &watch::Receiver<bool>,
    mut observation: Option<&mut ToolBatchExecution>,
    projection_intent: super::first_result::Intent,
    on_event: &mut (impl FnMut(EngineEvent) + Send),
    mut prepare: impl FnMut(usize, &str) -> (String, Option<ArtifactRef>) + Send,
) -> Vec<PreparedTool> {
    let queued = Instant::now();
    let mut results: Vec<_> = std::iter::repeat_with(|| None).take(calls.len()).collect();
    let read_offered = (limit > 1 || observation.is_some()) && tool_offered(schema, "read_file");
    let parallel_read = |call: &ToolCall| read_offered && call.name == "read_file";
    let mut collect_files = (projection_intent != super::first_result::Intent::Preserve)
        .then(|| vec![false; calls.len()]);
    let observe_directory = projection_intent == super::first_result::Intent::DirectoryOverview
        && tool_offered(schema, "get_directory_contents");
    let raw_bytes = observation.as_mut().map(|obs| {
        obs.logical_calls = calls.len();
        obs.candidate_duplicates =
            candidate_duplicates(calls, parallel_read, collect_files.as_deref_mut());
        RawResultBytes::default()
    });
    let tracker = raw_bytes.as_ref();
    let mut next = 0;
    while next < calls.len() {
        let mut end = next + 1;
        if limit > 1 && parallel_read(&calls[next]) {
            let first = &calls[next];
            let mut keys = HashSet::from([&first.arguments]);
            while end < calls.len()
                && parallel_read(&calls[end])
                && keys.insert(&calls[end].arguments)
            {
                end += 1;
            }
        }

        let mut pending = FuturesUnordered::new();
        loop {
            while next < end && pending.len() < limit {
                let index = next;
                let call = &calls[index];
                next += 1;
                on_event(EngineEvent::ToolCall {
                    id: call.id.clone(),
                    tool_name: call.name.clone(),
                    arguments: super::visible_tool_arguments(&call.name, &call.arguments),
                });
                let key = failure_key(call);
                let block_reason = blocked(failures, &key);
                let collect = collect_files.as_ref().is_some_and(|files| files[index])
                    || (observe_directory && call.name == "get_directory_contents");
                pending.push(async move {
                    let stopped = tool_execution_stopped(cancel);
                    let outcome = if stopped || block_reason.is_some() {
                        None
                    } else if collect {
                        tools
                            .invoke_scheduled_observed(
                                ctx,
                                &call.name,
                                &call.arguments,
                                cancel,
                                tracker,
                            )
                            .await
                    } else {
                        tools
                            .invoke_scheduled(ctx, &call.name, &call.arguments, cancel, tracker)
                            .await
                    };
                    (
                        index,
                        key,
                        if stopped { None } else { block_reason },
                        outcome,
                    )
                });
            }

            let Some((index, key, block_reason, outcome)) = pending.next().await else {
                break;
            };
            let call = &calls[index];
            let mut retained_raw = None;
            let mut evidence = None;
            let (status, raw, queue, duration) = match (outcome, block_reason) {
                (Some(outcome), _) => {
                    retained_raw = outcome.raw_bytes;
                    let queue = outcome.started.saturating_duration_since(queued);
                    let (status, raw) = match outcome.result {
                        Ok(content) => {
                            evidence = outcome.projection_evidence;
                            (ToolExecutionStatus::Success, content)
                        }
                        Err(error) if outcome.delivery_failure.is_some() => {
                            failures.entry(key).or_default().delivery_blocked = true;
                            let status =
                                if outcome.delivery_failure == Some(DeliveryFailure::Unconfirmed) {
                                    ToolExecutionStatus::Uncertain
                                } else {
                                    ToolExecutionStatus::Failed
                                };
                            (status, error)
                        }
                        Err(error) => {
                            let error = register_failure(failures, key, error);
                            if tool_execution_stopped(cancel) && may_have_side_effect(&call.name) {
                                (
                                    ToolExecutionStatus::Uncertain,
                                    format!("执行结果待核实。\n{error}"),
                                )
                            } else {
                                (ToolExecutionStatus::Failed, error)
                            }
                        }
                    };
                    (status, raw, queue, Some(outcome.elapsed))
                }
                (None, Some(reason)) => (
                    ToolExecutionStatus::Blocked,
                    reason.into(),
                    queued.elapsed(),
                    None,
                ),
                (None, None) => (
                    ToolExecutionStatus::Cancelled,
                    TOOL_CANCELLED.into(),
                    queued.elapsed(),
                    None,
                ),
            };
            let (content, artifact) = prepare(index, &raw);
            drop(raw);
            drop(retained_raw);
            if let Some(obs) = observation.as_mut() {
                obs.executed_calls += usize::from(duration.is_some());
                obs.blocked_calls += usize::from(status == ToolExecutionStatus::Blocked);
                obs.cancelled_calls += usize::from(status == ToolExecutionStatus::Cancelled);
            }
            on_event(EngineEvent::ToolResult {
                id: call.id.clone(),
                tool_name: call.name.clone(),
                success: status == ToolExecutionStatus::Success,
                status,
                result: content.clone(),
                session_id: artifact
                    .as_ref()
                    .and_then(|_| ctx.recall_session_id.clone()),
                artifact: artifact.clone(),
                duration_ms: duration.map(milliseconds),
                queue_ms: milliseconds(queue),
            });
            results[index] = Some(PreparedTool {
                content,
                artifact,
                status,
                evidence,
            });
        }
    }
    if let (Some(obs), Some(tracker)) = (observation, tracker) {
        obs.peak_raw_result_bytes = tracker.peak();
    }
    results
        .into_iter()
        .map(|entry| entry.expect("执行组须为每项调用产生结果"))
        .collect()
}

fn milliseconds(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn may_have_side_effect(name: &str) -> bool {
    matches!(
        name,
        "write_file"
            | "delete_file"
            | "run_shell_command"
            | "record_user"
            | "update_user"
            | "install_skill"
    ) || ["create_", "update_", "delete_", "set_", "feishu_", "qq_"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

#[cfg(test)]
mod tests;
