// 引擎事件 → store 状态的纯归约逻辑。

import type {
  ChatMessage,
  EngineEvent,
  HistoryMessage,
  MessageSource,
  MessageOrigin,
  TokenUsage,
} from '../../../../types/chat';
import { nextId, setState } from './core';
import type { ChatStore, StreamState } from './types';

type AssistantMessage = Extract<ChatMessage, { role: 'assistant' }>;
type ToolMessage = Extract<ChatMessage, { role: 'tool' }>;
type CompressMessage = Extract<ChatMessage, { role: 'compress' }>;

/** 与 MessageOrigin::public_run_error 一致；旧错误链只投影为固定说明。 */
export function publicRunError(raw?: string): string {
  const messages = [
    '模型请求失败，本轮登记的附件未发送',
    '模型请求失败，本轮回复未完成',
    '模型请求失败，服务拒绝授权，请检查模型凭据和访问权限。',
    '模型请求失败，服务响应超时。',
    '模型请求失败，服务限流或额度不足。',
    '模型请求失败，模型服务暂时异常。',
    '模型请求失败，服务未接受请求。',
    '模型请求失败，等待模型响应超时。',
    '模型请求失败，无法连接模型服务。',
    '模型请求失败，读取响应流时中断。',
    '模型工具调用未正常结束，本轮调用未执行，登记的附件未发送。',
    '模型回复未正常结束，本轮登记的附件未发送。',
    '模型回复未正常结束，以上是部分回复。',
    '附件保存失败，本轮登记的附件未发送',
    '本轮工具调用均已被阻止，请查看工具结果并核对上次执行情况。',
    '本轮上下文超出模型输入预算。',
    '本轮已停止，但停止记录未能保存。请核对后再操作。',
    '本轮工具已执行，但结果未能保存。请核对后再操作。',
    '本轮未能完成或保存，请核对会话后重试。',
    '本轮未能完成或保存，请点击“重试恢复”查看已保存的消息，再决定是否重发。',
  ];
  return messages.find((message) => raw?.startsWith(message)) ?? '本轮未完成';
}

function senderId(origin?: MessageOrigin | null): string | undefined {
  const id = typeof origin?.sender_id === 'string' && origin.sender_id.trim()
    ? origin.sender_id : origin?.sender;
  return typeof id === 'string' ? id.trim() : undefined;
}

/** 仅展示当前渠道的原始 ID，不从同名的其他渠道推断身份。 */
export function displaySender(origin?: MessageOrigin | null): string | undefined {
  const source = displaySource(origin);
  if (source !== 'feishu' && source !== 'qq' && source !== 'wecom') return;
  const id = senderId(origin);
  if (!id) return;
  // 企微 userid 是不透明值，可能包含冒号，不能按通讯录规范键拆解。
  if (source === 'wecom') return id;
  const raw = id.startsWith(`${source}:`) ? id.slice(source.length + 1) : id;
  return raw && !raw.includes(':') ? raw : undefined;
}

/** 与后端旧来源解码一致的只读展示投影，不改写历史 origin。 */
export function displaySource(origin?: MessageOrigin | null): MessageSource {
  const parse = (value: unknown): MessageSource | undefined => {
    if (typeof value !== 'string') return;
    switch (value.trim().toLowerCase()) {
      case 'app': case 'desktop': return 'desktop';
      case 'scheduler': case 'task': return 'task';
      case 'feishu': return 'feishu';
      case 'qq': return 'qq';
      case 'wecom': return 'wecom';
    }
  };
  const sender = senderId(origin);
  return parse(origin?.source)
    ?? parse(sender?.includes(':') ? sender.split(':')[0] : undefined)
    ?? (typeof origin?.task_id === 'string' && origin.task_id.trim() ? 'task' : 'desktop');
}

export function filterBySource(messages: ChatMessage[], filter: 'all' | MessageSource): ChatMessage[] {
  if (filter === 'all') return messages;
  let current: MessageSource = 'desktop';
  return messages.filter((message) => {
    const origin = 'origin' in message ? message.origin : undefined;
    if (message.role === 'user' || origin) current = displaySource(origin);
    return current === filter;
  });
}

/** 后端历史消息（user/assistant/tool 平铺）→ 前端展示消息（逐条直映，无归并）。
 *  key 区分会话内的来源（块号 / 'cur'）。 */
export function mapHistoryMessages(msgs: HistoryMessage[], sessionId: string, key: string): ChatMessage[] {
  const out: ChatMessage[] = [];
  const idPrefix = `hist-${sessionId}-${key}`;
  let idx = 0;

  for (const m of msgs) {
    if (m.role === 'user') {
      out.push({
        id: `${idPrefix}-${idx++}`,
        role: 'user',
        status: 'done',
        content: m.content,
        attachments: Array.isArray(m.meta?.attachments)
          ? m.meta.attachments.filter((item) => typeof item?.path === 'string' && item.path.trim())
          : undefined,
        deliveryFileNames: m.meta?.delivery_files?.map((file) => file.name),
        origin: m.meta ?? null,
        time: m.time,
      });
    } else if (m.role === 'assistant') {
      const delivery = m.origin?.desktop_delivery;
      const historyId = `${idPrefix}-${idx++}`;
      // 纯工具调用已有独立卡片，回放与实时一致。仅有思考的消息仍需展示。
      if (m.tool_calls?.length && !m.content.trim() && !m.reasoning_content?.trim()
          && !delivery && m.origin?.run_status !== 'failed' && m.origin?.run_status !== 'stopped') {
        continue;
      }
      out.push({
        id: delivery?.message_id ?? historyId,
        role: 'assistant',
        deliveryAttachments: delivery?.attachments,
        status: m.origin?.run_status === 'failed' ? 'error'
          : m.origin?.run_status === 'stopped' ? 'stopped' : 'done',
        error: m.origin?.run_status === 'failed' ? publicRunError(m.origin.run_error) : undefined,
        thought: m.reasoning_content ?? '',
        content: m.content,
        tokenUsage: m.token_usage,
        origin: m.origin ?? null,
        time: m.time,
      });
    } else {
      // role === 'tool'：独立折叠卡片，参数/状态/结果自包含，不依附 assistant
      out.push({
        id: `${idPrefix}-${idx++}`,
        role: 'tool',
        tool: {
          id: m.tool_call_id,
          runId: m.origin?.run_id,
          toolName: m.name,
          arguments: m.arguments,
          status: m.status ?? (m.success ? 'success' : 'failed'),
          result: m.content,
          artifact: m.artifact ? { ...m.artifact, sessionId } : undefined,
        },
        origin: m.origin ?? null,
        time: m.time,
      });
    }
  }
  return out;
}

/** 压缩块可能包含时间线中已出现的交付消息，按持久化 ID 保留一份。 */
export function prependHistoryMessages(older: ChatMessage[], current: ChatMessage[]): ChatMessage[] {
  const deliveredIds = new Set(current.filter((message) =>
    message.role === 'assistant' && message.deliveryAttachments,
  ).map((message) => message.id));
  return [...older.filter((message) => !deliveredIds.has(message.id)), ...current];
}

/** 新建一个空的流式气泡（首轮由 send 预创建，后续轮由 round_start 触发） */
export function newStream(id: string, source: MessageSource): StreamState {
  return { id, content: '', thought: '', source };
}

/** 流式内容 → 提交后的 assistant 消息（done / error 时沿用同一个 id） */
export function streamToMessage(
  stream: StreamState,
  patch: { status?: 'done' | 'error' | 'stopped'; content?: string; error?: string; usage?: TokenUsage },
): AssistantMessage {
  return {
    id: stream.id,
    role: 'assistant',
    status: patch.status ?? 'done',
    thought: stream.thought,
    content: patch.content ?? stream.content,
    error: patch.error,
    tokenUsage: patch.usage,
    // 非桌面来源保留标记：done 提交后来源筛选 / 徽章不必等后端回填才正确
    origin: stream.source === 'desktop' ? null : { source: stream.source },
  };
}

/** 事件路由：增量只改 streaming；轮次边界 / 工具 / 压缩事件才写 messages。 */
export function applyEvent(store: ChatStore, ev: EngineEvent, source: MessageSource, runId: string) {
  const st = store.state;

  // 增量：只替换流式对象，messages / ui 引用保持不变
  if (ev.type === 'message_delta' || ev.type === 'thought_delta') {
    const stream = st.streaming;
    if (!stream) return;
    const next: StreamState =
      ev.type === 'message_delta'
        ? { ...stream, content: stream.content + ev.delta }
        : { ...stream, thought: stream.thought + ev.delta };
    setState(store, { streaming: next });
    return;
  }

  // 轮次边界：封口上一轮、开新气泡（第一轮复用 send 预创建的空气泡）
  if (ev.type === 'round_start') {
    const stream = st.streaming;
    if (!stream) {
      setState(store, { streaming: newStream(nextId(store), source) });
      return;
    }
    if (!stream.content && !stream.thought) return;
    setState(store, {
      messages: [...st.messages, streamToMessage(stream, {})],
      streaming: newStream(nextId(store), source),
    });
    return;
  }

  // 工具发起：先把当前轮 assistant 落成消息（保证 assistant → tool 的顺序），
  // 再追加独立 tool 卡片；流式槽位留空，下一轮 round_start 再开新气泡。
  if (ev.type === 'tool_call') {
    const stream = st.streaming;
    // 只有本轮真的产出了思考 / 正文才落成 assistant 消息；空气泡直接丢弃，
    // 否则时间线里会多出一条没有任何内容的 assistant 气泡
    const hasContent = !!stream && (!!stream.content.trim() || !!stream.thought.trim());
    const messages = stream && hasContent
      ? [...st.messages, streamToMessage(stream, {})]
      : st.messages;
    setState(store, {
      messages: [
        ...messages,
        {
          id: nextId(store),
          role: 'tool',
          // 后台用户消息在结束后才回填，首步直接调用工具时不能沿用上一轮来源。
          origin: source === 'desktop' ? null : { source },
          tool: { id: ev.id, runId, toolName: ev.tool_name, arguments: ev.arguments, status: 'running' },
        },
      ],
      streaming: null,
    });
    return;
  }

  // 优先按 run 和调用 ID 定位。旧事件缺少 ID 时，同一 run 内只能有一张同名待处理卡片。
  if (ev.type === 'tool_result') {
    let idx = -1;
    for (let i = st.messages.length - 1; i >= 0; i--) {
      const message = st.messages[i];
      if (message.role !== 'tool' || message.tool.runId !== runId) continue;
      const { tool } = message;
      if (ev.id != null) {
        if (tool.id !== ev.id) continue;
        if (tool.status !== 'running') return;
        idx = i;
        break;
      }
      if (tool.status === 'running' && tool.toolName === ev.tool_name) {
        if (idx >= 0) return;
        idx = i;
      }
    }
    if (idx < 0) return;
    const copy = [...st.messages];
    const current = copy[idx] as ToolMessage;
    copy[idx] = {
      ...current,
      tool: {
        ...current.tool,
        result: ev.result,
        artifact: ev.artifact && ev.session_id ? { ...ev.artifact, sessionId: ev.session_id } : undefined,
        status: ev.status ?? (ev.success ? 'success' : 'failed'),
        durationMs: ev.duration_ms ?? undefined,
        queueMs: ev.queue_ms,
      },
    };
    setState(store, { messages: copy });
    return;
  }

  // 压缩开始：追加独立提示气泡（running），compress_done 再回填完成/失败
  if (ev.type === 'compress_start') {
    if (st.messages.some((message) => message.role === 'compress' && message.runId === runId && message.status === 'running')) return;
    setState(store, {
      messages: [...st.messages, { id: nextId(store), role: 'compress', runId, status: 'running' }],
    });
    return;
  }

  // 压缩结束：更新最后一条 compress 气泡的状态与错误信息
  if (ev.type === 'compress_done') {
    let idx = st.messages.length - 1;
    while (idx >= 0) {
      const message = st.messages[idx];
      if (message.role === 'compress' && message.runId === runId) break;
      idx--;
    }
    if (idx < 0) return;
    const copy = [...st.messages];
    const current = copy[idx] as CompressMessage;
    if (ev.outcome === 'skipped' || ev.outcome === 'stopped') {
      copy.splice(idx, 1);
      setState(store, { messages: copy });
      return;
    }
    copy[idx] = {
      ...current,
      status: ev.success ? 'done' : 'error',
      error: ev.error ?? undefined,
    };
    setState(store, { messages: copy });
    return;
  }

  if (ev.type === 'done') {
    const delivery = ev.delivery;
    if (delivery) {
      if (st.messages.some((message) => message.id === delivery.message_id)) return;
      // 交付事件携带已提交的最后一条消息，避免回放 result.message 的跨轮正文。
      const message: AssistantMessage = {
        ...streamToMessage(newStream(delivery.message_id, source), { usage: ev.result.usage }),
        content: delivery.content,
        thought: delivery.thought,
        deliveryAttachments: delivery.attachments,
      };
      setState(store, { messages: [...st.messages, message], streaming: null });
      return;
    }

    let stream = st.streaming;
    // 单次请求可能错过开头的增量。工具已封口的多步回复不能重播跨步累计值。
    if ((!stream?.thought || !stream.content)
        && !st.messages.some((message) => message.role === 'tool' && message.tool.runId === runId)) {
      if (ev.result.thought || ev.result.message) {
        stream = {
          ...(stream ?? newStream(nextId(store), source)),
          thought: stream?.thought || ev.result.thought,
          content: stream?.content || ev.result.message,
        };
      }
    }
    if (!stream || (!stream.content && !stream.thought)) {
      setState(store, { streaming: null });
      return;
    }
    const message = streamToMessage(stream, { usage: ev.result.usage });
    setState(store, { messages: [...st.messages, message], streaming: null });
    return;
  }

  if (ev.type === 'stopped') {
    const stream = st.streaming ?? newStream(nextId(store), source);
    const message = streamToMessage(stream, { status: 'stopped' });
    setState(store, { messages: [...st.messages, message], streaming: null });
    return;
  }

  if (ev.type === 'error') {
    const stream = st.streaming ?? newStream(nextId(store), source);
    const message = streamToMessage(stream, { status: 'error', error: ev.message });
    setState(store, { messages: [...st.messages, message], streaming: null });
  }
}
