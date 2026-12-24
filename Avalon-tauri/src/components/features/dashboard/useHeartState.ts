// 心脏快照订阅。
//
// heart-state 只在状态变化时推送；先完成两个 listen，再主动补读首帧，
// 覆盖注册间隙内的变化。卡片卸载后立即取消订阅，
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
  /** 首帧读取或事件订阅失败的原因 */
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
    const subscriptionErrors: string[] = [];
    let readError: string | null = null;
    const showErrors = () => {
      if (active) setError([...subscriptionErrors, readError].filter(Boolean).join('；') || null);
    };
    const subscriptionFailed = (event: string, e: unknown) => {
      if (!active) return;
      subscriptionErrors.push(`订阅 ${event} 失败: ${e instanceof Error ? e.message : String(e)}`);
      showErrors();
    };

    const applySnapshot = (next: HeartSnapshot) => {
      if (!active || next.seq < lastSeq) return;
      lastSeq = next.seq;
      setSnapshot(next);
      setReceivedAt(Date.now());
      readError = null;
      showErrors();
    };

    const stateReady = onHeartState(applySnapshot)
      .then((fn) => {
        // 订阅是异步的，返回前可能已卸载
        if (active) unlistenState = fn;
        else fn();
      })
      .catch((e) => subscriptionFailed('heart-state', e));

    const eventReady = onHeartEvent((event) => {
      if (!active) return;
      setRecentEvents((prev) => [event, ...prev].slice(0, MAX_RECENT_EVENTS));
    })
      .then((fn) => {
        if (active) unlistenEvent = fn;
        else fn();
      })
      .catch((e) => subscriptionFailed('heart-event', e));

    void Promise.all([stateReady, eventReady]).then(async () => {
      if (!active) return;
      try {
        applySnapshot(await getHeartState());
      } catch (e) {
        readError = e instanceof Error ? e.message : String(e);
        showErrors();
      }
    });

    return () => {
      active = false;
      unlistenState?.();
      unlistenEvent?.();
    };
  }, []);

  return { snapshot, recentEvents, receivedAt, error };
}
