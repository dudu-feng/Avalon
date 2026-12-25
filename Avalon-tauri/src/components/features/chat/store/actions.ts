// 会话动作：新建 / 切换 / 加载更早 / 删除 / 重命名 / 压缩 / 发送 / 停止。

import type {
  ChatMessage,
  DeliveryFileSelection,
  EngineEvent,
  HistoryMessage,
  MessageAttachment,
} from '../../../../types/chat';
import * as streamPerf from '../../../../lib/streamPerf';
import {
  chat,
  compressSession,
  createSession,
  deleteSession as deleteSessionApi,
  getCurrentSession,
  loadSessionHistory,
  renameSession as renameSessionApi,
  stopChat,
  switchSession as switchSessionApi,
} from '../../../../lib/chatApi';
import { nextId, setState } from './core';
import {
  flushStaleRefresh,
  loadCurrentTimeline,
  recoverSessionOperation,
  refreshSessions,
  refreshUsage,
  runInit,
  sessionReadError,
} from './lifecycle';
import { applyEvent, displaySource, mapHistoryMessages, newStream, prependHistoryMessages, streamToMessage } from './reducer';
import { newRunId, rememberDesktopRun } from './runs';
import { enqueueDesktopEvent, flushStreams } from './streaming';
import type { ChatStore } from './types';

/** 新建和切换只在成功确认身份后替换时间线。 */
export async function newSession(store: ChatStore) {
  const st = store.state;
  if (st.isBusy || st.activeSource !== null || st.compressing || st.resetting || st.switching) return;
  const epoch = ++store.epoch;
  setState(store, { resetting: true });
  try {
    const session = await createSession();
    await loadCurrentTimeline(store, session, epoch);
    await refreshSessions(store);
    void refreshUsage(store);
  } catch (error) {
    console.error('new_session 失败:', error);
    await recoverSessionOperation(store, epoch, error);
  } finally {
    setState(store, { resetting: false });
    await flushStaleRefresh();
  }
}

export async function switchSession(store: ChatStore, id: string) {
  const st = store.state;
  if (st.isBusy || st.activeSource !== null || st.compressing || st.resetting || st.switching || !id || (id === st.activeId && !st.sessionUncertain)) return;
  const target = st.sessions.find((s) => s.id === id);
  if (target && target.status !== 'archived' && target.id !== st.activeId) {
    setState(store, { sessionError: '此会话待恢复，暂时无法切换。原始记录已保留。' });
    return;
  }
  const epoch = ++store.epoch;
  setState(store, { switching: true });
  try {
    const session = await switchSessionApi(id);
    await loadCurrentTimeline(store, session, epoch);
    await refreshSessions(store);
    void refreshUsage(store);
  } catch (error) {
    console.error('switch_session 失败:', error);
    await recoverSessionOperation(store, epoch, error);
  } finally {
    setState(store, { switching: false });
    await flushStaleRefresh();
  }
}

export async function retrySession(store: ChatStore) {
  const st = store.state;
  if (st.isBusy || st.activeSource !== null || st.compressing || st.resetting || st.switching) return;
  setState(store, { switching: true });
  try { await runInit(store); await refreshSessions(store); void refreshUsage(store); }
  finally { setState(store, { switching: false }); }
}

/** 加载更早一块历史：以最早块号为 before_chunk 请求上一块，拼接到消息区头部 */
export async function loadEarlier(store: ChatStore) {
  const st = store.state;
  const sessionId = st.historySessionId;
  if (st.loadingEarlier || !st.hasEarlier || !sessionId || st.switching || st.resetting) return;
  setState(store, { loadingEarlier: true });
  try {
    const hist = await loadSessionHistory(sessionId, st.earliestChunk);
    const current = store.state;
    if (
      current.historySessionId !== sessionId || current.earliestChunk !== st.earliestChunk ||
      current.switching || current.resetting
    ) return;
    setState(store, {
      earliestChunk: hist.chunk,
      hasEarlier: hist.has_earlier,
      messages: hist.messages.length > 0
        ? prependHistoryMessages(
          mapHistoryMessages(hist.messages, sessionId, String(hist.chunk ?? 'cur')), current.messages,
        )
        : current.messages,
    });
  } catch (e) {
    console.error('load_session_history 失败:', e);
    if (store.state.historySessionId === sessionId) setState(store, { sessionError: sessionReadError(e, '较早的历史记录暂时无法读取，请重试。') });
  } finally {
    setState(store, { loadingEarlier: false });
  }
}

/** 删除归档会话：后端清目录 + 向量 chunk，随后刷新列表 */
export async function deleteSession(store: ChatStore, id: string) {
  if (store.state.resetting || store.state.sessionUncertain) return;
  try {
    await deleteSessionApi(id);
  } catch (e) {
    console.error('delete_session 失败:', e);
  } finally {
    await refreshSessions(store);
  }
}

/** 重命名会话标题（活跃或归档均可），随后刷新列表 */
export async function renameSession(store: ChatStore, id: string, title: string) {
  if (store.state.resetting || store.state.sessionUncertain) return;
  const trimmed = title.trim();
  if (!trimmed) return;
  try {
    await renameSessionApi(id, trimmed);
  } catch (e) {
    console.error('rename_session 失败:', e);
  } finally {
    await refreshSessions(store);
  }
}

/** 停止当前请求：唤醒排队或模型等待，已启动的工具完成后收尾。
 *  后端会保存部分回复和已完成的工具，send 结束后重拉历史对齐。
 *  刻意不在这里清 isBusy —— 由 send 的 finally 在后端返回后清，避免停止瞬间就允许再次发送。 */
export function stop(store: ChatStore) {
  if (!store.state.isBusy) return;
  store.stopRequested = true;
  if (store.currentRunId) void stopChat(store.currentRunId);
}

/** 主动压缩当前会话上下文：写入压缩块后刷新用量，再结束压缩状态。
 *  错误向上抛给调用方（ChatInput 确认框的 handleCompress 兜底 console.error）。 */
export async function compressNow(store: ChatStore) {
  const st = store.state;
  if (
    st.isBusy ||
    st.activeSource !== null ||
    st.compressing ||
    st.sessionUncertain ||
    st.resetting ||
    st.switching
  ) {
    return;
  }
  setState(store, { compressing: true });
  try {
    if (await compressSession()) await refreshUsage(store);
  } catch (error) {
    const hint = sessionReadError(error, '');
    if (hint) setState(store, { sessionError: hint });
    throw error;
  } finally {
    setState(store, { compressing: false });
  }
}

/** 发送一条消息：推 user + 空 assistant，跑 chat，逐事件组装进模块状态。
 *  事件回调写的是模块状态而非组件 setState —— 页面卸载后事件照样累积，这是本 store 存在的理由。 */
export async function send(
  store: ChatStore,
  text: string,
  attachments: MessageAttachment[] = [],
  deliveryFiles: DeliveryFileSelection[] = [],
  imageAcknowledgements: string[] = [],
) {
  const st = store.state;
  const trimmed = text.trim();
  // activeSource ≠ null：后台来源（飞书/QQ/定时任务）正在占用流式槽位，
  // 此时发桌面消息会和后台流写同一个 streaming 对象，双方内容会互相穿插。
  if (
    (!trimmed && attachments.length === 0 && deliveryFiles.length === 0) ||
    st.isBusy ||
    st.activeSource !== null ||
    st.compressing ||
    st.sessionUncertain ||
    st.resetting ||
    st.switching
  ) {
    return false;
  }

  store.stopRequested = false;
  const perfToken = streamPerf.beginStreamRun('desktop');

  const userMsg: ChatMessage = {
    id: nextId(store),
    role: 'user',
    content: trimmed,
    status: 'done',
    attachments: attachments.length > 0 ? attachments : undefined,
    deliveryFileNames: deliveryFiles.length > 0 ? deliveryFiles.map((file) => file.name) : undefined,
  };
  const assistantId = nextId(store);

  // 守卫判断与置位之间不能有 await，否则连点回车会双发。
  // 守卫读的是模块状态的当前值，不是渲染时的闭包快照 —— 旧实现把 isBusy 放进 useCallback 依赖，
  // 调用方持有一份旧 send 就能并发发两条。
  const runEpoch = ++store.epoch; // 本条会追加消息，作废在飞的 init 写入
  const runId = newRunId();
  rememberDesktopRun(runId); // 广播按这个 id 识别「自己的轮次」，不依赖会被提前清空的 currentRunId
  store.currentRunId = runId;
  setState(store, {
    messages: [...st.messages, userMsg],
    // 空流式气泡先占位：后续增量只更新它，不再复制 messages 数组
    streaming: newStream(assistantId, 'desktop'),
    isBusy: true,
  });

  // 本轮是否已收尾：invoke 回复与 Channel 事件没有严格先后保证，
  // 收尾后晚到的 done / error 不能再落一次，否则同一条回复会出现两遍。
  let finalized = false;
  let receivedTerminal = false;
  let saved = false;
  let terminalId = '';

  try {
    const receive = (ev: EngineEvent) => {
      // 停止请求发出后仍接收已启动工具的结果，直到收到终止事件。
      const terminal = ev.type === 'done' || ev.type === 'stopped' || ev.type === 'error';
      if (store.epoch !== runEpoch) return;
      if (finalized && ev.type !== 'compress_start' && ev.type !== 'compress_done') return;
      if (receivedTerminal && (terminal || ev.type === 'tool_result')) return;
      if (terminal) receivedTerminal = true;
      enqueueDesktopEvent(store, runEpoch, runId, ev);
      if (terminal) {
        const last = store.state.messages[store.state.messages.length - 1];
        if (last?.role === 'assistant') terminalId = last.id;
      }
    };
    const committed = await chat(
      trimmed,
      runId,
      attachments.map((a) => ({ path: a.path })),
      receive,
      deliveryFiles.map((file) => file.path),
      imageAcknowledgements,
      st.historySessionId || st.activeId,
    );
    saved = true;
    const missingTerminal = !receivedTerminal;
    if (committed?.delivery) receive(committed);
    // 普通 Done 的正文是跨轮累计值。通道缺终态时，以已落盘历史补齐正文和工具。
    if (missingTerminal) {
      finalized = true;
      flushStreams();
      try {
        const session = await getCurrentSession();
        if (store.epoch === runEpoch) await loadCurrentTimeline(store, session, runEpoch);
      } catch (error) {
        // 命令已经保存成功，回读失败不能诱导重发已执行的工具。
        setState(store, { sessionUncertain: true, sessionError: '本轮已执行，' + sessionReadError(error, '但历史暂时无法读取。请重试恢复后继续。') });
      }
    }
  } catch (cause) {
    finalized = true;
    flushStreams();
    const publicCause = cause instanceof Error ? cause.message : typeof cause === 'string' ? cause : '';
    const configHint = publicCause.startsWith('当前处于配置恢复模式')
      ? '当前处于配置恢复模式，输入尚未执行。请重启应用后再发送。'
      : publicCause.startsWith('配置待恢复') ? '主配置待恢复，输入尚未执行。请在设置中修复并重新读取主配置。' : '';
    if (configHint && !receivedTerminal && !store.stopRequested && store.state.messages.length === st.messages.length + 1) {
      // 配置保护在模型调用前拒绝了输入，移除乐观气泡并让输入框保留草稿和附件。
      setState(store, { messages: st.messages, streaming: null, sessionError: configHint });
      return false;
    }
    const structureHint = sessionReadError(cause, '');
    if (structureHint) {
      setState(store, { sessionUncertain: true, sessionError: structureHint });
    } else if (publicCause.startsWith('当前会话已变化')) {
      setState(store, { activeId: '', sessionUncertain: true, sessionError: '当前会话已变化，输入尚未执行。请重试恢复后再发送。' });
    }
    const error = store.stopRequested
      ? '本轮已停止，但停止记录未能保存。请核对后再操作。'
      : store.state.messages.some((message) => message.role === 'tool' && message.tool.runId === runId && (message.tool.status === 'success' || message.tool.status === 'failed' || message.tool.status === 'uncertain'))
        ? '本轮工具已执行，但结果未能保存。请核对后再操作。'
        : '本轮未能完成或保存，请点击“重试恢复”查看已保存的消息，再决定是否重发。';
    if (!store.state.sessionError) setState(store, { sessionError: '请先重试恢复，核对已保存的消息和工具执行结果。' });
    const terminal = store.state.messages.find((message) => message.id === terminalId);
    if (terminal?.role === 'assistant') {
      setState(store, {
        messages: store.state.messages.map((message) => message === terminal ? { ...terminal, status: 'error', error } : message),
        streaming: null,
      });
    } else {
      applyEvent(store, { type: 'error', code: 1, message: error }, 'desktop', runId);
    }
  } finally {
    // 收尾前把缓冲里的增量落进状态，包括停止时已收到的部分回复。
    flushStreams();
    // 后端正常收尾一定会发 done；没收到时把已有内容落成普通消息，避免光标一直闪
    if (!store.stopRequested && store.state.streaming) {
      const stream = store.state.streaming;
      setState(store, {
        messages: [...store.state.messages, streamToMessage(stream, {})],
        streaming: null,
      });
    }
    // 兜底提交（或 done 已处理）之后本轮即告收尾：晚到的收尾事件一律丢弃
    finalized = true;
    if (store.stopRequested) {
      store.stopRequested = false;
      if (saved) await runInit(store);
    }
    if (store.currentRunId === runId) store.currentRunId = '';
    setState(store, { isBusy: false });
    void refreshUsage(store);
    flushStaleRefresh();
    // 等最后一帧绘制完再输出 summary（dev-only）
    if (streamPerf.streamPerfEnabled) {
      window.setTimeout(() => streamPerf.endStreamRun(perfToken), 0);
    }
  }
  return saved;
}

/** 读取某个定时任务在主会话里的消息（execution history 视图）。
 *  以 user 消息的 origin.task_id 为组边界：后续 assistant / tool 都归入该组，
 *  直到下一条 user 消息。压缩进历史块的部分不在当前消息里，此视图只展示未压缩段。 */
export async function loadTaskMessages(taskId: string): Promise<ChatMessage[]> {
  const s = await getCurrentSession();
  const picked: HistoryMessage[] = [];
  let inTask = false;
  for (const m of s.messages) {
    if (m.role === 'user') {
      inTask = displaySource(m.meta) === 'task' && m.meta?.task_id === taskId;
      if (inTask) picked.push(m);
    } else if (inTask) {
      picked.push(m);
    }
  }
  return mapHistoryMessages(picked, s.id, `task-${taskId}`);
}
