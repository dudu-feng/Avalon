//! 仅为尚未发送的工具结果选择模型正文。

use std::collections::HashSet;

use serde_json::json;

use crate::llm::ToolCall;
use crate::session::context::{estimate_message_tokens, estimate_text_tokens};
use crate::session::{tool_context::ToolBatchExecution, ArtifactRef};
use crate::tool::ToolProjectionEvidence;

use super::tool_batch::PreparedTool;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Intent {
    Preserve,
    OnlyDuplicates,
    DirectoryOverview,
}

pub(super) fn intent(user: &str) -> Intent {
    let user = user.to_ascii_lowercase();
    if [
        "原文",
        "全文",
        "完整",
        "逐字",
        "全部",
        "所有",
        "verbatim",
        "full",
        "entire",
        "exact output",
        "all files",
        "all entries",
    ]
    .iter()
    .any(|phrase| user.contains(phrase))
    {
        return Intent::Preserve;
    }
    let directory = ["目录", "文件夹", "directory", "folder"]
        .iter()
        .any(|phrase| user.contains(phrase));
    let overview = [
        "多少", "数量", "概览", "统计", "count", "overview", "how many",
    ]
    .iter()
    .any(|phrase| user.contains(phrase));
    let wants_entries = ["列出", "清单", "文件名", "list ", "names", "which files"]
        .iter()
        .any(|phrase| user.contains(phrase));
    if directory && overview && !wants_entries {
        Intent::DirectoryOverview
    } else {
        Intent::OnlyDuplicates
    }
}

pub(super) fn choose(
    calls: &[ToolCall],
    results: &[PreparedTool],
    intent: Intent,
    remaining_request_tokens: usize,
    available_artifact: impl Fn(&ArtifactRef) -> bool,
    metrics: &mut ToolBatchExecution,
) -> Vec<Option<String>> {
    let mut selected = Vec::with_capacity(results.len());
    let mut seen = HashSet::new();
    for (call, result) in calls.iter().zip(results) {
        if call.name != "read_file" {
            seen.clear();
        }
        let candidate = match (&result.evidence, &result.artifact) {
            (Some(ToolProjectionEvidence::File(snapshot)), Some(reference))
                if call.name == "read_file" && intent != Intent::Preserve =>
            {
                if seen.insert((&call.arguments, snapshot)) {
                    None
                } else {
                    Some(format!(
                        "已重新读取，内容与本批先前的相同文件快照一致。\n[完整结果: artifact:{}]",
                        reference.id
                    ))
                }
            }
            _ => None,
        };
        selected
            .push(candidate.and_then(|text| shorter(result, text, &available_artifact, metrics)));
    }

    if intent == Intent::DirectoryOverview
        && results
            .iter()
            .any(|r| matches!(r.evidence, Some(ToolProjectionEvidence::Directory { .. })))
    {
        // 空正文用于估算全部结果的协议开销。正文 token 与 MessageTokens 的文本项同口径。
        let protocol: usize = calls
            .iter()
            .map(|call| {
                estimate_message_tokens(&json!({
                    "role": "tool", "tool_call_id": call.id, "content": ""
                }))
            })
            .sum();
        let available = remaining_request_tokens.saturating_sub(protocol);
        let mut used: usize = results
            .iter()
            .zip(&selected)
            .map(|(result, text)| estimate_text_tokens(text.as_deref().unwrap_or(&result.content)))
            .sum();
        for ((call, result), output) in calls.iter().zip(results).zip(&mut selected) {
            if used <= available {
                break;
            }
            let (
                Some(ToolProjectionEvidence::Directory {
                    directories, files, ..
                }),
                Some(reference),
            ) = (&result.evidence, &result.artifact)
            else {
                continue;
            };
            if call.name != "get_directory_contents" {
                continue;
            }
            let before = metrics.saved_result_tokens;
            let text = format!(
                "目录枚举成功：{directories} 个子目录，{files} 个文件。\n[完整结果: artifact:{}]",
                reference.id
            );
            *output = shorter(result, text, &available_artifact, metrics);
            used -= metrics.saved_result_tokens - before;
        }
    }
    selected
}

fn shorter(
    result: &PreparedTool,
    text: String,
    available_artifact: impl Fn(&ArtifactRef) -> bool,
    metrics: &mut ToolBatchExecution,
) -> Option<String> {
    let saved = estimate_text_tokens(&result.content).saturating_sub(estimate_text_tokens(&text));
    if saved == 0 || !result.artifact.as_ref().is_some_and(available_artifact) {
        return None;
    }
    metrics.projected_calls += 1;
    metrics.saved_result_tokens += saved;
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ToolExecutionStatus;

    #[test]
    fn directory_budget_uses_original_order_and_preserves_unrecoverable_results() {
        let calls: Vec<_> = (0..3)
            .map(|index| ToolCall {
                id: index.to_string(),
                name: "get_directory_contents".into(),
                arguments: json!({}),
            })
            .collect();
        let results: Vec<_> = (0..3)
            .map(|index| PreparedTool {
                content: "[F] 测试文件名\n".repeat(100),
                artifact: (index != 0).then(|| ArtifactRef {
                    id: format!("ref_{index}"),
                    chars: 1000,
                    bytes: 1000,
                }),
                status: ToolExecutionStatus::Success,
                evidence: Some(ToolProjectionEvidence::Directory {
                    directories: 0,
                    files: 100,
                }),
            })
            .collect();
        let mut metrics = ToolBatchExecution::default();
        let projected = choose(
            &calls,
            &results,
            Intent::DirectoryOverview,
            1_600,
            |_| true,
            &mut metrics,
        );
        assert!(projected[0].is_none());
        assert!(projected[1].as_deref().unwrap().contains("100 个文件"));
        assert!(projected[2].is_none());
        assert_eq!(metrics.projected_calls, 1);
        assert!(metrics.saved_result_tokens > 500);
        for request in [
            "统计目录，并列出完整清单",
            "统计目录并列出文件名",
            "看一下目录",
        ] {
            assert!(choose(
                &calls,
                &results,
                intent(request),
                0,
                |_| true,
                &mut ToolBatchExecution::default(),
            )
            .iter()
            .all(Option::is_none));
        }
        assert!(choose(
            &calls,
            &results,
            Intent::DirectoryOverview,
            0,
            |_| false,
            &mut ToolBatchExecution::default(),
        )
        .iter()
        .all(Option::is_none));
    }
}
