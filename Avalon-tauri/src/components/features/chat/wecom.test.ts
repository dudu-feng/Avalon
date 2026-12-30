import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { expect, it, vi } from 'vitest';
import type { HistoryMessage, MessageOrigin } from '../../../types/chat';
import { createStore, applyEvent } from './useChatStore';
import { displaySender, displaySource, filterBySource, mapHistoryMessages } from './store/reducer';
import { MessageBubble } from './MessageBubble';
vi.mock('../../../hooks/useCodeTheme', () => ({ useCodeTheme: () => ({ codeTheme: 'light', cycle: vi.fn() }) }));

const usage = { input_tokens: 1, output_tokens: 1, total_tokens: 2 };
const origin: MessageOrigin = { source: 'wecom', bot_id: 'synthetic-bot', sender_id: 'opaque:USER', trust: 'owner', run_id: 'wecom-run' };

it('企微历史筛选保留整轮用户、工具和回复及机器人范围，不混入其他来源', () => {
  const history: HistoryMessage[] = [
    { role: 'user', time: 't', content: '桌面问题' },
    { role: 'assistant', time: 't', content: '桌面回复', token_usage: usage },
    { role: 'user', time: 't', content: '企微问题', meta: origin },
    { role: 'tool', time: 't', name: 'synthetic', tool_call_id: 'tool', success: true, content: '工具结果', origin },
    { role: 'assistant', time: 't', content: '企微回复', token_usage: usage, origin },
    { role: 'user', time: 't', content: 'QQ问题', meta: { source: 'qq' } },
  ];
  const before = JSON.stringify(history);
  const messages = mapHistoryMessages(history, 'session', 'cur');
  const selected = filterBySource(messages, 'wecom');
  expect(selected.map(message => message.role)).toEqual(['user', 'tool', 'assistant']);
  for (const message of selected) expect(message).toMatchObject({ origin });
  expect(filterBySource(messages, 'desktop')).toHaveLength(2);
  expect(filterBySource(messages, 'qq')).toHaveLength(1);
  expect(JSON.stringify(history)).toBe(before);
  expect(displaySource(origin)).toBe('wecom');
  expect(displaySource({ sender: 'wecom:synthetic', source: 'unknown' } as unknown as MessageOrigin)).toBe('wecom');
  expect(displaySender(origin)).toBe('opaque:USER');
});

it('旧式无 origin 的工具和回复跟随企微用户，缺 bot_id 的旧历史仍不回退桌面', () => {
  const messages = mapHistoryMessages([
    { role: 'user', time: 't', content: '企微问题', meta: { source: 'wecom', sender_id: 'USER' } },
    { role: 'tool', time: 't', name: 'synthetic', tool_call_id: 't', content: '工具结果', success: true },
    { role: 'assistant', time: 't', content: '企微回复', token_usage: usage },
    { role: 'user', time: 't', content: '桌面问题' },
  ], 'session', 'cur');
  expect(filterBySource(messages, 'wecom').map(message => message.role)).toEqual(['user', 'tool', 'assistant']);
  expect(filterBySource(messages, 'desktop')).toHaveLength(1);
});

it('首步纯工具调用不留空白气泡，后续思考在工具前独立显示', () => {
  const call = { id: 'one', name: 'get_owner_contact', arguments: {} };
  const assistant = { role: 'assistant' as const, time: 't', content: '', token_usage: usage, origin, tool_calls: [call] };
  const messages = mapHistoryMessages([
    { role: 'user', time: 't', content: '企微问题', meta: origin },
    assistant,
    { role: 'tool', time: 't', name: call.name, tool_call_id: 'one', content: '结果', success: true, origin },
    { ...assistant, reasoning_content: '合成思考', tool_calls: [{ ...call, id: 'two' }] },
    { role: 'tool', time: 't', name: call.name, tool_call_id: 'two', content: '结果', success: true, origin },
    { role: 'assistant', time: 't', content: '回答', token_usage: usage, origin },
  ], 'session', 'cur');
  const selected = filterBySource(messages, 'wecom');
  expect(selected.map(m => m.role)).toEqual(['user', 'tool', 'assistant', 'tool', 'assistant']);
  expect(selected[2]).toMatchObject({ thought: '合成思考', content: '' });
  expect(renderToStaticMarkup(createElement(MessageBubble, { message: selected[2] }))).toContain('思考过程');
});

it('企微首步直接调用工具时，实时卡片不会归入上一条桌面消息', () => {
  const store = createStore();
  applyEvent(store, { type: 'round_start' }, 'wecom', 'wecom-run');
  applyEvent(store, { type: 'tool_call', id: 'one', tool_name: 'get_owner_contact' }, 'wecom', 'wecom-run');
  expect(filterBySource(store.state.messages, 'wecom')).toMatchObject([{ role: 'tool' }]);
  expect(filterBySource(store.state.messages, 'desktop')).toHaveLength(0);
});

it('单步遗漏思考增量时用终态补齐，多步不把首段思考重放到最后', () => {
  for (const withTool of [false, true]) {
    const store = createStore();
    applyEvent(store, { type: 'round_start' }, 'wecom', 'wecom-run');
    if (withTool) {
      applyEvent(store, { type: 'thought_delta', delta: '首段' }, 'wecom', 'wecom-run');
      applyEvent(store, { type: 'tool_call', id: 'one', tool_name: 'get_owner_contact' }, 'wecom', 'wecom-run');
      applyEvent(store, { type: 'round_start' }, 'wecom', 'wecom-run');
    }
    applyEvent(store, { type: 'message_delta', delta: '答复' }, 'wecom', 'wecom-run');
    applyEvent(store, { type: 'done', result: { thought: '首段', message: '答复', tool_calls: [], usage, model: 'test' } }, 'wecom', 'wecom-run');
    const replies = filterBySource(store.state.messages, 'wecom').filter(m => m.role === 'assistant');
    expect(replies.map(m => m.thought)).toEqual(withTool ? ['首段', ''] : ['首段']);
  }
});

it('企微等待首帧时显示状态，失败回放只展示固定分类', () => {
  const [message] = mapHistoryMessages([{
    role: 'assistant', time: 't', content: '', token_usage: usage,
    origin: { ...origin, run_status: 'failed', run_error: '模型请求失败，服务限流或额度不足。内部诊断' },
  }], 'session', 'cur');
  const html = renderToStaticMarkup(createElement(MessageBubble, { message }));
  expect(html).toContain('服务限流或额度不足');
  expect(html).not.toContain('内部诊断');
  const waiting = renderToStaticMarkup(createElement(MessageBubble, { message: {
    role: 'assistant', id: 'live', status: 'streaming', thought: '', content: '', origin,
  } }));
  expect(waiting).toContain('正在等待模型响应');
  expect(waiting).not.toContain('思考过程');
});

it('实时企微回复提交后仍有来源徽章与筛选标记，用户显示原始发送者', () => {
  const store = createStore();
  applyEvent(store, { type: 'round_start' }, 'wecom', 'wecom-run');
  applyEvent(store, { type: 'message_delta', delta: '企微实时回答' }, 'wecom', 'wecom-run');
  expect(store.state.streaming?.source).toBe('wecom');
  applyEvent(store, { type: 'done', result: { thought: '', message: '企微实时回答', tool_calls: [], usage, model: 'synthetic' } }, 'wecom', 'wecom-run');
  const [message] = filterBySource(store.state.messages, 'wecom');
  const html = renderToStaticMarkup(createElement(MessageBubble, { message }));
  expect(html).toContain('data-source="wecom"');
  expect(html).toContain('企业微信');
  expect(html).toContain('企微实时回答');
  const [user] = mapHistoryMessages([{ role: 'user', time: 't', content: '企微输入', meta: origin }], 'session', 'cur');
  const userHtml = renderToStaticMarkup(createElement(MessageBubble, { message: user }));
  expect(userHtml).toContain('opaque:USER');
  expect(userHtml).not.toContain('外部');
  const [external] = mapHistoryMessages([{ role: 'user', time: 't', content: '合成旧消息', meta: { ...origin, trust: 'external' } }], 'session', 'cur');
  expect(renderToStaticMarkup(createElement(MessageBubble, { message: external }))).toContain('外部');
});

it.each(['owner', 'external'] as const)('企微群聊按实际发言人显示群与身份 %s', (trust) => {
  const [message] = mapHistoryMessages([{
    role: 'user', time: 't', content: '群聊提问',
    meta: { ...origin, chat_type: 'group', chat_id: 'room:A', trust },
  }], 'session', 'cur');
  const html = renderToStaticMarkup(createElement(MessageBubble, { message }));
  expect(html).toContain('企业微信群聊');
  expect(html).toContain('room:A');
  expect(html).toContain('opaque:USER');
  expect(html).not.toContain('仅本条消息');
  expect(html.includes('外部')).toBe(trust !== 'owner');
});


it('企微仅附件回复保留文件和图片并查询每项的渠道投递状态', () => {
  const attachments = [
    { id: 'file', kind: 'file' as const, name: '报告.csv', mime: 'text/csv', size: 25 },
    { id: 'photo', kind: 'image' as const, name: '图片.png', mime: 'image/png', size: 80 },
  ];
  const [message] = mapHistoryMessages([{
    role: 'assistant', time: 't', content: '', token_usage: usage,
    origin: { ...origin, desktop_delivery: { message_id: 'attached', attachments } },
  }], 'session', 'cur');
  const html = renderToStaticMarkup(createElement(MessageBubble, { message }));
  expect(html).toContain('另存 报告.csv');
  expect(html).toContain('查看原图 图片.png');
  expect(html.match(/正在查询投递状态/g)).toHaveLength(2);
});
