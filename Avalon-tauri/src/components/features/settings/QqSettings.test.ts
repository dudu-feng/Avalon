import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { createHookHarness, flushHooks } from '../../../test/hookHarness';
import type { ChannelStatus, QqConfig } from '../../../types/config';

const hooks = vi.hoisted(() => ({ current: null as unknown as ReturnType<typeof createHookHarness> }));
vi.mock('react', async () => ({ ...await vi.importActual('react'),
  useState: (...args: unknown[]) => (hooks.current.react.useState as Function)(...args),
  useEffect: (...args: unknown[]) => (hooks.current.react.useEffect as Function)(...args),
  useRef: (...args: unknown[]) => (hooks.current.react.useRef as Function)(...args),
  useCallback: (...args: unknown[]) => (hooks.current.react.useCallback as Function)(...args),
}));
vi.mock('../../ui', () => ({ Badge: 'badge', Button: 'button', Card: 'card', Dropdown: 'dropdown', Input: 'input' }));
vi.mock('../../../lib/channelApi', () => ({
  getQqStatus: vi.fn(), getChannelBinding: vi.fn(), startQq: vi.fn(), stopQq: vi.fn(),
  testQqConnection: vi.fn(), pairChannel: vi.fn(), unbindChannel: vi.fn(),
}));
import { getQqStatus } from '../../../lib/channelApi';
import { QqSettings } from './QqSettings';
import { ChannelBindingCard } from './ChannelBindingCard';

const config: QqConfig = {
  enabled: true,
  backend: 'official',
  official: {
    app_id: 'synthetic-app', app_secret: '{{SECRET_8q6k2m1p}}', sandbox: true,
    timeout_secs: 10, intents: 33554432, stream_c2c: true, reply_attachments: false,
  },
  group_require_mention: true,
  allow_users: [],
  session_mode: 'isolated',
  image_ack_text: '已收到图片，请问需要我做什么？',
  onebot: { ws_url: '', access_token: '', self_id: 0 },
};
function walk(node: any): any[] {
  return Array.isArray(node) ? node.flatMap(walk) : node?.props ? [node, ...walk(node.props.children), ...walk(node.props.footer)] : [node];
}
const text = (view: any) => walk(view).filter(node => typeof node === 'string' || typeof node === 'number').join('');

beforeEach(() => {
  vi.resetAllMocks();
  hooks.current = createHookHarness();
  vi.mocked(getQqStatus).mockResolvedValue({ state: 'running' } as ChannelStatus);
});
afterEach(() => hooks.current.dispose());

it('QQ 设置页使用统一主人绑定卡片与配对流程说明，不再要求去通讯录手工保存', async () => {
  const view = hooks.current.render(() => QqSettings({ config, onChange: vi.fn(), dirty: false }));
  await flushHooks();
  const rendered = hooks.current.render(() => QqSettings({ config, onChange: vi.fn(), dirty: false }));
  const card = walk(rendered).find(node => node?.type === ChannelBindingCard);
  expect(card?.props).toMatchObject({ channel: 'qq', label: 'QQ', dirty: false });
  expect(card?.props.status).toEqual({ state: 'running' });
  const copy = text(rendered);
  expect(copy).toContain('普通私聊不会自动绑定');
  expect(copy).toContain('主人绑定');
  expect(copy).not.toContain('手工保存');
  expect(copy).not.toContain('首位符合准入条件的私聊者会自动绑定');
  expect(view).toBeTruthy();
});

