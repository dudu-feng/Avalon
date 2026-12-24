// Engine 事件定义
//
// 前端经 Tauri Channel 订阅的完整事件契约，serde(tag = "type") 让前端 switch 无遗漏。
// 单模型 ReAct：思考（reasoning_content）/正文（content）/工具调用与结果/完成/错误。

#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::llm::ChatResult;
use crate::session::ArtifactRef;

/// 工具调用的最终状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionStatus {
    Success,
    Failed,
    Blocked,
    Cancelled,
    Uncertain,
}

/// 引擎事件（序列化为 {"type": "...", ...} 推给前端）
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EngineEvent {
    /// 轮次边界：每轮大模型调用开始前发射，前端据此封口上一轮气泡、开新气泡
    RoundStart,
    /// 思考增量（reasoning_content，前端思考块逐字渲染）
    ThoughtDelta { delta: String },
    /// 正文增量（前端逐字渲染）
    MessageDelta { delta: String },
    /// 工具调用（发起，携带 id + 参数供前端展示）
    ToolCall {
        id: String,
        tool_name: String,
        arguments: Value,
    },
    /// 工具执行结果（精简摘要）
    ToolResult {
        id: String,
        tool_name: String,
        success: bool,
        result: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        artifact: Option<ArtifactRef>,
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        /// 实际执行耗时，未开始执行时为 None。
        duration_ms: Option<u64>,
        queue_ms: u64,
        status: ToolExecutionStatus,
    },
    /// 整体结束（结果驱动前端落库展示）
    Done {
        result: ChatResult,
        #[serde(skip_serializing_if = "Option::is_none")]
        delivery: Option<crate::file::DesktopDeliveryEvent>,
    },
    /// 用户停止了本轮，已产生的内容保留在历史中。
    Stopped,
    /// 开始压缩上下文（前端据此展示「正在压缩」提示气泡）
    CompressStart,
    /// 压缩结束（success 指示结果；失败时 error 给原因，前端展示失败态）
    CompressDone {
        success: bool,
        error: Option<String>,
        outcome: CompressOutcome,
    },
    /// 非致命异常（致命错误走 Result 由 command 层转错误）
    Error { code: i32, message: String },
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompressOutcome {
    Completed,
    Skipped,
    Failed,
    Stopped,
}

impl EngineEvent {
    pub(crate) fn compression_done(result: Option<&anyhow::Result<bool>>) -> Self {
        let (success, error, outcome) = match result {
            Some(Ok(true)) => (true, None, CompressOutcome::Completed),
            Some(Ok(false)) => (false, None, CompressOutcome::Skipped),
            Some(Err(error)) => (
                false,
                Some(crate::session::public_compress_error(error)),
                CompressOutcome::Failed,
            ),
            None => (false, None, CompressOutcome::Stopped),
        };
        Self::CompressDone {
            success,
            error,
            outcome,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn serializes_tool_result_with_call_id_and_optional_execution_duration() {
        let event = EngineEvent::ToolResult {
            id: "call-1".into(),
            tool_name: "search".into(),
            success: false,
            result: "blocked".into(),
            artifact: None,
            session_id: None,
            duration_ms: None,
            queue_ms: 7,
            status: ToolExecutionStatus::Blocked,
        };
        assert_eq!(
            serde_json::to_value(event).unwrap(),
            json!({
                "type": "tool_result",
                "id": "call-1",
                "tool_name": "search",
                "success": false,
                "result": "blocked",
                "duration_ms": null,
                "queue_ms": 7,
                "status": "blocked"
            })
        );
    }
}
