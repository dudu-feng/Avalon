// 心脏快照订阅。
//
// heart-state 只在状态变化时推送，因此首帧必须主动 get_heart_state；
// 之后用两个 listen 覆盖快照与低频事件。卡片卸载后立即取消订阅，
// StrictMode 双挂载不会残留监听（与 useDashboard 的 cancelled 写法一致）。

import { useEffect, useState } from 'react';
import { getHeartState, onHeartEvent, onHeartState } from '../../../lib/heartApi';
import type { HeartEvent, HeartSnapshot } from '../../../types/heart';

/** 最近事件缓冲上限：卡片只展示最近几条，不承担历史回放 */
const MAX_RECENT_EVENTS = 6;

export interface UseHeartStateResult {
  snapshot: HeartSnapshot | null;
  /** 页面打开期间收到的低频事件，最新在前 */
  recentEvents: HeartEvent[];
  /** 最近一次快照落地的本地时间（epoch ms），用于在空闲期推算运行时长 */
  receivedAt: number;
  /** 首帧拉取失败的原因；事件订阅失败只打日志，不置这里 */
  error: string | null;
}

export function useHeartState(): UseHeartStateResult {
  const [snapshot, setSnapshot] = useState<HeartSnapshot | null>(null);
  const [recentEvents, setRecentEvents] = useState<HeartEvent[]>([]);
  const [receivedAt, setReceivedAt] = useState(0);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let active = true;
    let unlistenState: (() => void) | undefined;
    let unlistenEvent: (() => void) | undefined;
    // 首帧拉取与事件推送可能交错到达，只接受序号更新的快照
    let lastSeq = -1;

    const applySnapshot = (next: HeartSnapshot) => {
      if (!active || next.seq < lastSeq) return;
      lastSeq = next.seq;
      setSnapshot(next);
      setReceivedAt(Date.now());
      setError(null);
    };

    getHeartState()
      .then(applySnapshot)
      .catch((e) => {
        if (active) setError(e instanceof Error ? e.message : String(e));
      });

    onHeartState(applySnapshot)
      .then((fn) => {
        // 订阅是异步的，返回前可能已卸载
        if (active) unlistenState = fn;
        else fn();
      })
      .catch((e) => console.error('订阅 heart-state 失败:', e));

    onHeartEvent((event) => {
      if (!active) return;
      setRecentEvents((prev) => [event, ...prev].slice(0, MAX_RECENT_EVENTS));
    })
      .then((fn) => {
        if (active) unlistenEvent = fn;
        else fn();
      })
      .catch((e) => console.error('订阅 heart-event 失败:', e));

    return () => {
      active = false;
      unlistenState?.();
      unlistenEvent?.();
    };
  }, []);

  return { snapshot, recentEvents, receivedAt, error };
}
