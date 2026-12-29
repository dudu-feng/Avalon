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
