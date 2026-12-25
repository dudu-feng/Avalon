// IPC：主聊天入口与运行控制。

use std::sync::Arc;

use tauri::ipc::Channel;
use tauri::State;

use crate::engine::{Engine, EngineEvent, RunContext};
use crate::vision::ChatAttachment;

/// 主聊天入口：跑完整 ReAct 双层循环，中间态经 Channel<EngineEvent> 逐事件推送。
/// 所有来源写入同一个 main 会话；会话生命周期由前端按需调用 init/save。
// 保留既有平铺 IPC 参数；额外身份参数用于取得队列许可后的核对。
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn chat(
    user_input: String,
    attachments: Option<Vec<ChatAttachment>>,
    delivery_files: Option<Vec<String>>,
    image_acknowledgements: Option<Vec<String>>,
    run_id: Option<String>,
    expected_session_id: String,
    engine: State<'_, Arc<Engine>>,
    on_event: Channel<EngineEvent>,
) -> Result<Option<EngineEvent>, String> {
    let mut run = match run_id {
        Some(id) if !id.trim().is_empty() => RunContext::desktop(id),
        _ => RunContext::desktop(Engine::new_run_id("desktop")),
    };
    run.expected_session_id = Some(expected_session_id);
    let attachments = attachments.unwrap_or_default();
    let delivery_files = delivery_files.unwrap_or_default();
    let model_input =
        if user_input.trim().is_empty() && attachments.is_empty() && !delivery_files.is_empty() {
            "请把我为本轮选择的文件作为附件回复。"
        } else {
            &user_input
        };
    let input = crate::engine::UserInput {
        for_model: model_input,
        for_history: &user_input,
        meta: Some(run.origin.clone()),
        attachments,
        delivery_files,
        image_acknowledgements: image_acknowledgements.unwrap_or_default(),
    };
    // Channel 与命令结果可乱序。返回终态供前端对账；普通正文缺流时回读历史，
    // 不能将跨轮累计 result.message 重播为最后一轮。附件仍使用独立提交回执。
    let mut committed = None;
    engine
        .run_with_input(input, run, |ev| {
            if matches!(&ev, EngineEvent::Done { .. }) {
                committed = Some(ev.clone());
            }
            let _ = on_event.send(ev);
        })
        .await
        .map_err(crate::session::public_session_error)?;
    Ok(committed)
}

/// 停止指定运行，已经启动的工具执行完再收尾。
#[tauri::command]
pub fn stop_chat(run_id: String, engine: State<'_, Arc<Engine>>) -> Result<(), String> {
    engine.stop_chat(&run_id);
    Ok(())
}

/// 当前执行中 / 排队中的 run（前端据此显示处理中各来源与禁用会话操作）
#[derive(serde::Serialize)]
pub struct ActiveRuns {
    pub pending: usize,
    pub runs: Vec<RunContext>,
}

#[tauri::command]
pub fn active_runs(engine: State<'_, Arc<Engine>>) -> Result<ActiveRuns, String> {
    Ok(ActiveRuns {
        pending: engine.pending_count(),
        runs: engine.active_runs(),
    })
}
