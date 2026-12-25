// store 生命周期：初始化、会话/用量刷新、后台来源事件回填。

import { listen } from '@tauri-apps/api/event';
import type { CurrentSession, SessionEventPayload } from '../../../../types/chat';
import * as streamPerf from '../../../../lib/streamPerf';
import {
  ensureSessionInitialized,
  getContextUsage,
  getCurrentSession,
  listSessions,
  loadSessionHistory,
} from '../../../../lib/chatApi';
import { nextId, setSessions, setState, store } from './core';
import { applyEvent, mapHistoryMessages, newStream, prependHistoryMessages, streamToMessage } from './reducer';
import { desktopRunIds } from './runs';
import { enqueueBackgroundDelta, flushStreams } from './streaming';
import type { ChatStore } from './types';

/** 幂等初始化：StrictMode 双挂载 / 切页回来自动复用同一桶，只在首次真正拉历史。
 *  同步置位 initStarted（在第一个 await 之前），第二次调用必然直接返回 —— 同 useSchedulerStore 的写法。
 *  原来那个只服务于卸载的 cancelled 标志刻意删掉：状态已不属于组件，卸载绝不能取消写入。 */
export function ensureInit(store: ChatStore) {
  if (store.initStarted) return;
  store.initStarted = true;
  void runInit(store);
}

/** 仅识别后端明确标记的会话格式错误，避免显示内部异常或误导网络故障。 */
export function sessionReadError(error: unknown, fallback: string) {
  const message = error instanceof Error ? error.message : error;
  return typeof message === 'string' && message.startsWith('会话结构异常')
    ? '会话结构异常，请在设置 → 数据维护中检查会话结构。' : fallback;
}

/** 已确认当前身份时先显示尾部，历史页读取失败不回退到旧会话。 */
export async function loadCurrentTimeline(store: ChatStore, s: CurrentSession, epoch: number) {
  if (epoch !== store.epoch) return;
  if (!s.id || s.status !== 'active') throw new Error('当前没有可确认的活跃会话');
  store.sessionFingerprint = JSON.stringify(s);
  const pendingCompression = store.state.historySessionId === s.id
    ? store.state.messages.filter((message) => message.role === 'compress' && message.status === 'running') : [];
  const base = [...mapHistoryMessages(s.messages, s.id, 'cur'), ...pendingCompression];
  setState(store, {
    messages: base, streaming: null, historySessionId: s.id, activeId: s.id,
    earliestChunk: null, hasEarlier: false, sessionError: null, sessionUncertain: false,
  });
  if (s.compress_round === 0) return;
  try {
    const hist = await loadSessionHistory(s.id, null);
    if (epoch !== store.epoch || store.state.historySessionId !== s.id) return;
    setState(store, {
      messages: prependHistoryMessages(mapHistoryMessages(hist.messages, s.id, String(hist.chunk ?? 'cur')), base),
      earliestChunk: hist.chunk, hasEarlier: hist.has_earlier,
    });
  } catch (error) {
    console.error('load_session_history 失败:', error);
    if (epoch === store.epoch && store.state.historySessionId === s.id) {
      setState(store, { sessionError: sessionReadError(error, '较早的历史记录暂时无法读取，已保留当前消息。请重试。') });
    }
  }
}

/** 命令可能在部分提交后报错，重新核对身份，不能盲目回滚旧界面。 */
export async function recoverSessionOperation(store: ChatStore, epoch: number, cause?: unknown) {
  try {
    const session = await getCurrentSession();
    if (epoch !== store.epoch) return;
    if (session.id && session.status === 'active' && JSON.stringify(session) === store.sessionFingerprint) {
      setState(store, { activeId: session.id, sessionUncertain: false, sessionError: sessionReadError(cause, '操作未完成，当前会话已保留。请重试。') });
    } else {
      await loadCurrentTimeline(store, session, epoch);
      if (epoch === store.epoch && !store.state.sessionError) {
        setState(store, { sessionError: sessionReadError(cause, '操作未完成，已恢复实际会话。请核对后继续。') });
      }
    }
    await refreshSessions(store);
    void refreshUsage(store);
  } catch (error) {
    console.error('恢复当前会话失败:', error);
    if (epoch === store.epoch) setState(store, {
      sessionUncertain: true, activeId: '', streaming: null,
      sessionError: sessionReadError(error, '无法确认当前会话，已暂停发送。请重试恢复。'),
    });
  }
}

export async function runInit(store: ChatStore) {
  const epoch = ++store.epoch;
  try {
    await ensureSessionInitialized();
    const session = await getCurrentSession();
    await loadCurrentTimeline(store, session, epoch);
  } catch (error) {
    console.error('get_current_session 失败:', error);
    if (epoch === store.epoch) setState(store, {
      streaming: null, activeId: '', sessionUncertain: true,
      sessionError: sessionReadError(error, '无法确认当前会话，已暂停发送。请重试恢复。'),
    });
  } finally {
    store.initDone = true;
    setState(store, { initialLoading: false });
  }
}

/** 恢复期间禁止会话写操作；包括部分失败在内，结束后以磁盘身份重载。 */
export async function restoreWithSessionRefresh<T>(store: ChatStore, operation: () => Promise<T>): Promise<T> {
  if (store.state.isBusy || store.state.activeSource || store.state.compressing || store.state.resetting || store.state.switching) {
    throw new Error('请等待当前对话或会话操作结束后再恢复');
  }
  ++store.epoch;
  setState(store, { resetting: true, sessionUncertain: true, sessionError: '正在恢复并重新读取会话，请稍候。' });
  try {
    return await operation();
  } finally {
    const epoch = ++store.epoch;
    try {
      const session = await getCurrentSession();
      await loadCurrentTimeline(store, session, epoch);
      await refreshSessions(store);
      void refreshUsage(store);
    } catch (error) {
      console.error('恢复后读取当前会话失败:', error);
      if (epoch === store.epoch) setState(store, {
        activeId: '', sessionUncertain: true, streaming: null,
        sessionError: sessionReadError(error, '无法确认恢复后的会话，已暂停发送。请重试恢复。'),
      });
    } finally {
      setState(store, { resetting: false, initialLoading: false });
      await flushStaleRefresh();
    }
  }
}

/** 拉取会话历史列表（挂载 + 新建/切换/删除/重命名后刷新） */
export async function refreshSessions(store: ChatStore) {
  const epoch = store.epoch;
  const requestId = ++store.sessionsRequestId;
  try {
    const sessions = await listSessions();
    if (epoch === store.epoch && requestId === store.sessionsRequestId) setSessions(store, sessions);
  } catch (e) {
    console.error('list_sessions 失败:', e);
    if (epoch === store.epoch && requestId === store.sessionsRequestId) setState(store, { sessionsLoading: false });
  }
}

/** 拉取当前会话上下文用量，避免较早的查询覆盖压缩后的值。 */
export async function refreshUsage(store: ChatStore) {
  const requestId = ++store.usageRequestId;
  try {
    const contextUsage = await getContextUsage();
    if (requestId === store.usageRequestId) setState(store, { contextUsage });
  } catch (e) {
    console.error('get_context_usage 失败:', e);
  }
}

/** 后台来源（飞书 / QQ / 定时任务）结束后回填时间线。
 *  session-updated 在每次 run 收尾时广播；桌面自己的 run 由命令流渲染，这里跳过。
 *  仍在执行时不回填，避免和正在累积的流式内容互相覆盖。 */
let syncing = false;
/** 桌面轮次执行期间有后台轮次结束：收尾后补一次回填，避免时间线缺消息 */
let staleWhileBusy = false;

function refreshBlocked() {
  return store.state.isBusy || store.state.switching || store.state.resetting || !!bgRunId;
}

async function refreshFromServer() {
  staleWhileBusy = true;
  if (syncing || refreshBlocked()) return;
  syncing = true;
  try {
    do {
      staleWhileBusy = false;
      await runInit(store);
      await refreshSessions(store);
      void refreshUsage(store);
    } while (staleWhileBusy && !refreshBlocked());
  } finally {
    syncing = false;
  }
}

/** 当前正在实时渲染的后台 run（飞书 / QQ / 任务） */
let bgRunId = '';
let bgPerfToken = 0;
const backgroundRuns = new Map<string, { sessionId: string; finished: boolean }>();
function rememberBackgroundRun(runId: string, finished: boolean) {
  backgroundRuns.set(runId, { sessionId: backgroundRuns.get(runId)?.sessionId ?? store.state.historySessionId, finished });
  if (backgroundRuns.size > 128) backgroundRuns.delete(backgroundRuns.keys().next().value!);
}

/** 后台来源的流式事件：以 run_id 归组追加到同一时间线；结束时从后端回填权威历史 */
function applyBackgroundEvent(payload: SessionEventPayload) {
  const { run_id: runId, event } = payload;
  // 压缩属于独立过程提示，不能占用正文槽或作废正在回填的历史。
  if (event.type === 'compress_start' || event.type === 'compress_done') {
    const run = backgroundRuns.get(runId);
    if (run && run.sessionId !== store.state.historySessionId) return;
    if (!run) rememberBackgroundRun(runId, false);
    flushStreams();
    applyEvent(store, event, payload.origin.source, runId);
    return;
  }
  if (backgroundRuns.get(runId)?.finished) return;
  if (runId !== bgRunId) {
    // 排队中的别轮停止不拥有当前正文；迟到终态/工具结果也不能重新占槽。
    if (event.type === 'tool_result') return;
    if (event.type === 'done' || event.type === 'stopped' || event.type === 'error') {
      void refreshFromServer();
      return;
    }
  }
  // 新 run 先占一个流式槽位，避免事件串进桌面轮次的气泡
  if (runId !== bgRunId) {
    flushStreams(); // 上一轮（若有）残余增量先落进时间线
    ++store.epoch; // 作废在飞的 runInit：它拿到的是上一轮结束时的历史，不能冲掉本轮流式内容
    if (bgRunId) rememberBackgroundRun(bgRunId, true);
    rememberBackgroundRun(runId, false);
    bgRunId = runId;
    bgPerfToken = streamPerf.beginStreamRun(payload.origin.source);
    const stale = store.state.streaming;
    setState(store, {
      // 单写者前提下一般不会有残留；存在时属于上一轮未收尾的内容，先落成消息
      messages: stale ? [...store.state.messages, streamToMessage(stale, {})] : store.state.messages,
      streaming: newStream(nextId(store), payload.origin.source),
      activeSource: payload.origin.source,
    });
  }

  // 与桌面流共用合帧策略：增量先进缓冲，done / error / 工具事件立即冲刷
  if (event.type === 'message_delta' || event.type === 'thought_delta') {
    enqueueBackgroundDelta(runId, payload.origin.source, event);
    return;
  }

  flushStreams();
  applyEvent(store, event, payload.origin.source, runId);

  if (event.type === 'done' || event.type === 'stopped' || event.type === 'error') {
    rememberBackgroundRun(runId, true);
    bgRunId = '';
    setState(store, { activeSource: null });
    if (streamPerf.streamPerfEnabled) {
      window.setTimeout(() => streamPerf.endStreamRun(bgPerfToken), 0);
    }
    void refreshFromServer();
  }
}

let eventsStarted = false;

/** 应用级订阅：只注册一次，卸载页面不影响。 */
export function initSessionEvents() {
  if (eventsStarted) return;
  eventsStarted = true;
  // 后台来源实时流：桌面轮次进行中时不插入，结束后由 session-updated 统一回填
  listen<SessionEventPayload>('session-event', (event) => {
    const payload = event.payload;
    if (!payload) return;
    // 自己的命令流已在渲染：桌面 run 收尾后 currentRunId 会被清空，
    // 必须用 desktopRunIds 再兜一层，避免晚到的收尾广播被当成后台轮次重复落库。
    if (payload.run_id === store.currentRunId || desktopRunIds.has(payload.run_id)) return;
    if (store.state.isBusy || store.state.switching || store.state.resetting) {
      staleWhileBusy = true;
      return;
    }
    applyBackgroundEvent(payload);
  }).catch((e) => console.error('订阅 session-event 失败:', e));
  listen<{ run_id?: string; maintenance_restore?: boolean }>('session-updated', (event) => {
    if (event.payload?.maintenance_restore) {
      // 发起窗口由恢复入口同步；其它窗口作废旧查询并立即暂停发送。
      if (store.state.resetting || store.state.switching) {
        staleWhileBusy = true;
        return;
      }
      ++store.epoch;
      setState(store, { activeId: '', sessionUncertain: true, sessionError: '正在重新读取恢复后的会话。' });
      if (store.state.isBusy) {
        staleWhileBusy = true;
      } else {
        void runInit(store).then(() => {
          void refreshSessions(store);
          void refreshUsage(store);
        });
      }
      return;
    }
    const runId = event.payload?.run_id ?? '';
    // 自己发起的 run 由命令流渲染，收尾的这条广播跳过
    // （currentRunId 收尾后会被清空，desktopRunIds 才是持久标记）
    if (runId && (runId === store.currentRunId || desktopRunIds.has(runId))) return;
    if (store.state.isBusy) {
      staleWhileBusy = true;
      return;
    }
    void refreshFromServer();
  }).catch((e) => console.error('订阅 session-updated 失败:', e));
}

/** send 收尾时调用：执行期间错过的后台轮次补一次回填 */
export async function flushStaleRefresh() {
  if (!staleWhileBusy) return;
  await refreshFromServer();
}
