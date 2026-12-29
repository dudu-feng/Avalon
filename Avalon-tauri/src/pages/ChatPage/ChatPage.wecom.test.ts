import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { createHookHarness, flushHooks } from '../../test/hookHarness';
import type { ChatMessage } from '../../types/chat';

const h = vi.hoisted(() => ({
  current: null as unknown as ReturnType<typeof createHookHarness>,
  ui: { isBusy: false, activeSource: 'wecom' as string | null, hasStreaming: true },
  send: vi.fn(),
}));
vi.mock('react', async () => ({ ...await vi.importActual('react'),
  useState: (...args: unknown[]) => (h.current.react.useState as Function)(...args),
  useEffect: (...args: unknown[]) => (h.current.react.useEffect as Function)(...args),
  useMemo: (...args: unknown[]) => (h.current.react.useMemo as Function)(...args),
}));
const messages: ChatMessage[] = [
  { id: 'desktop', role: 'user', status: 'done', content: '桌面问题' },
  { id: 'wecom', role: 'user', status: 'done', content: '企微问题', origin: { source: 'wecom', bot_id: 'synthetic-bot' } },
  { id: 'reply', role: 'assistant', status: 'done', content: '企微回答', thought: '', origin: { source: 'wecom' } },
];
vi.mock('../../components/features/chat', () => ({
  useChatMessages: () => messages,
  useChatUi: () => h.ui,
  useChatActions: () => ({ send: h.send }),
  MessageList: 'messages', ChatInput: 'composer', SessionList: 'sessions',
}));
vi.mock('../../components/ui', () => ({ Button: 'button', Drawer: 'drawer' }));
vi.mock('../../lib/fileApi', () => ({ visionStatus: vi.fn(async () => ({ enabled: false })) }));
vi.mock('../../lib/settingsApi', () => ({ getConfig: vi.fn(async () => ({ models: [], active_model: '' })), setActiveModel: vi.fn() }));
import { ChatPage } from './ChatPage';

function walk(node: any): any[] { return Array.isArray(node) ? node.flatMap(walk) : node?.props ? [node, ...walk(node.props.children)] : [node]; }
const render = () => h.current.render(() => ChatPage());
const list = (view: any) => walk(view).find(node => node?.type === 'messages');
const chip = (view: any, label: string) => walk(view).find(node => node?.type === 'button' && node.props.children === label);

beforeEach(() => {
  vi.clearAllMocks(); h.current = createHookHarness();
  h.ui = { isBusy: false, activeSource: 'wecom', hasStreaming: true };
});
afterEach(() => h.current.dispose());

it('企微筛选覆盖历史和实时流式，只读渠道视图不会显示桌面 composer', async () => {
  const first = render(); await flushHooks();
  expect(walk(first).some(node => node?.type === 'composer')).toBe(true);
  chip(first, '企业微信').props.onClick();
  let view = render();
  expect(list(view).props.messages.map((message: ChatMessage) => message.id)).toEqual(['wecom', 'reply']);
  expect(list(view).props.streamingVisible).toBe(true);
  expect(list(view).props.streamPresent).toBe(true);
  expect(walk(view).some(node => node?.type === 'composer')).toBe(false);
  expect(walk(view).filter(node => typeof node === 'string').join('')).toContain('仅查看企业微信历史消息');
  h.ui.activeSource = 'qq'; view = render();
  expect(list(view).props.streamingVisible).toBe(false);
  expect(list(view).props.streamPresent).toBe(false);
  // 桌面正在执行时，企微视图同样不能被当成桌面输入入口。
  h.ui.isBusy = true; view = render();
  expect(walk(view).some(node => node?.type === 'composer')).toBe(false);
  chip(view, '桌面').props.onClick();
  view = render();
  expect(walk(view).some(node => node?.type === 'composer')).toBe(true);
  expect(list(view).props.messages.map((message: ChatMessage) => message.id)).toEqual(['desktop']);
  expect(h.send).not.toHaveBeenCalled();
});
