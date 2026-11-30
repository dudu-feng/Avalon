// IPC：心脏状态查询。

use std::sync::Arc;

use tauri::State;

use crate::heart::{Heart, HeartSnapshot};

/// 读取当前心脏快照（状态域 + 健康项 + 节奏信息）
#[tauri::command]
pub fn get_heart_state(heart: State<'_, Arc<Heart>>) -> Result<HeartSnapshot, String> {
    Ok(heart.snapshot())
}
