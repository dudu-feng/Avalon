// IPC：主聊天入口与运行控制。

use std::sync::Arc;

use tauri::ipc::Channel;
use tauri::State;

use crate::engine::{Engine, EngineEvent, RunContext};
use crate::vision::ChatAttachment;

/// 主聊天入口：跑完整 ReAct 双层循环，中间态经 Channel<EngineEvent> 逐事件推送。
/// 所有来源写入同一个 main 会话；会话生命周期由前端按需调用 init/save。
#[tauri::command]
pub async fn chat(
    user_input: String,
    attachments: Option<Vec<ChatAttachment>>,
    delivery_files: Option<Vec<String>>,
    image_acknowledgements: Option<Vec<String>>,
    run_id: Option<String>,
    engine: State<'_, Arc<Engine>>,
    on_event: Channel<EngineEvent>,
) -> Result<Option<EngineEvent>, String> {
    let run = match run_id {
        Some(id) if !id.trim().is_empty() => RunContext::desktop(id),
        _ => RunContext::desktop(Engine::new_run_id("desktop")),
    };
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
    // Channel 与命令结果可乱序。把已提交的附件终态随命令返回，前端按轮次只消费一次。
    let mut committed = None;
    engine
        .run_with_input(input, run, |ev| {
            if matches!(
                &ev,
                EngineEvent::Done {
                    delivery: Some(_),
                    ..
                }
            ) {
                committed = Some(ev.clone());
            }
            let _ = on_event.send(ev);
        })
        .await
        .map_err(|e| e.to_string())?;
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
