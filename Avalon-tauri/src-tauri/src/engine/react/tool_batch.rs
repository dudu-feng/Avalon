use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use futures_util::{stream::FuturesUnordered, StreamExt};
use serde_json::Value;
use tokio::sync::watch;

use crate::llm::ToolCall;
use crate::session::ArtifactRef;
use crate::tool::{tool_execution_stopped, ToolContext, ToolRegistry};

use super::{tool_offered, EngineEvent, ToolExecutionStatus};

const TOOL_FAILURE_LIMIT: usize = 5;
const TOOL_RETRY_BLOCKED: &str = "同一工具使用相同参数已达到本次运行的失败上限。请换用能解决问题的参数或工具，或者说明未完成的原因。";
const TOOL_CANCELLED: &str = "已取消，未执行。";

type FailureKey = (String, Value);
pub(super) type ToolFailureCounts = HashMap<FailureKey, usize>;

pub(super) struct PreparedTool {
    pub content: String,
    pub artifact: Option<ArtifactRef>,
    pub status: ToolExecutionStatus,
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

fn blocked(failures: &ToolFailureCounts, key: &FailureKey) -> bool {
    failures
        .get(key)
        .is_some_and(|&count| count >= TOOL_FAILURE_LIMIT)
}

fn register_failure(failures: &mut ToolFailureCounts, key: FailureKey, error: String) -> String {
    let count = failures.entry(key).or_default();
    *count += 1;
    if *count == TOOL_FAILURE_LIMIT {
        format!("{TOOL_RETRY_BLOCKED}\n错误详情：{error}")
    } else {
        error
    }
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
    on_event: &mut (impl FnMut(EngineEvent) + Send),
    mut prepare: impl FnMut(usize, &str) -> (String, Option<ArtifactRef>) + Send,
) -> Vec<PreparedTool> {
    let queued = Instant::now();
    let mut results: Vec<_> = std::iter::repeat_with(|| None).take(calls.len()).collect();
    let parallel_read =
        |call: &ToolCall| call.name == "read_file" && tool_offered(schema, &call.name);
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
                    arguments: call.arguments.clone(),
                });
                let key = failure_key(call);
                let is_blocked = blocked(failures, &key);
                pending.push(async move {
                    let stopped = tool_execution_stopped(cancel);
                    let outcome = if stopped || is_blocked {
                        None
                    } else {
                        tools
                            .invoke_scheduled(ctx, &call.name, &call.arguments, cancel)
                            .await
                    };
                    (index, key, !stopped && is_blocked, outcome)
                });
            }

            let Some((index, key, is_blocked, outcome)) = pending.next().await else {
                break;
            };
            let call = &calls[index];
            let (status, raw, queue, duration) = match outcome {
                Some(outcome) => {
                    let queue = outcome.started.saturating_duration_since(queued);
                    let (status, raw) = match outcome.result {
                        Ok(content) => (ToolExecutionStatus::Success, content),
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
                None if is_blocked => (
                    ToolExecutionStatus::Blocked,
                    TOOL_RETRY_BLOCKED.into(),
                    queued.elapsed(),
                    None,
                ),
                None => (
                    ToolExecutionStatus::Cancelled,
                    TOOL_CANCELLED.into(),
                    queued.elapsed(),
                    None,
                ),
            };
            let (content, artifact) = prepare(index, &raw);
            on_event(EngineEvent::ToolResult {
                id: call.id.clone(),
                tool_name: call.name.clone(),
                success: status == ToolExecutionStatus::Success,
                status,
                result: content.clone(),
                duration_ms: duration.map(milliseconds),
                queue_ms: milliseconds(queue),
            });
            results[index] = Some(PreparedTool {
                content,
                artifact,
                status,
            });
        }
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
