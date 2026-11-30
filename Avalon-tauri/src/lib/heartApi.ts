// 后端心脏模块的接口封装
//
// get_heart_state 是拉取式首帧；heart-state 只在状态变化时推送（后端合帧 ≤500ms），
// heart-event 只转发低频业务事件。组件不直接 invoke / listen，统一从这里调用。
// Tauri 命令参数与事件载荷均为后端 serde 输出的 snake_case，见 types/heart.ts。

import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import type { HeartEvent, HeartSnapshot } from '../types/heart';

/** 读取当前心跳快照（首屏 / 手动刷新用） */
export function getHeartState(): Promise<HeartSnapshot> {
  return invoke<HeartSnapshot>('get_heart_state');
}

/** 订阅全量快照推送，返回取消订阅函数 */
export function onHeartState(cb: (snapshot: HeartSnapshot) => void): Promise<() => void> {
  return listen<HeartSnapshot>('heart-state', (event) => cb(event.payload));
}

/** 订阅低频业务事件，返回取消订阅函数 */
export function onHeartEvent(cb: (event: HeartEvent) => void): Promise<() => void> {
  return listen<HeartEvent>('heart-event', (event) => cb(event.payload));
}
