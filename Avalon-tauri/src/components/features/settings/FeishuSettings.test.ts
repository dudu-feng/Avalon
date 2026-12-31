import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { createHookHarness } from '../../../test/hookHarness';
import type { AppConfig, FeishuConfig } from '../../../types/config';

const hooks = vi.hoisted(() => ({ current: null as unknown as ReturnType<typeof createHookHarness> }));
vi.mock('react', async () => ({ ...await vi.importActual('react'),
  useState: (...args: unknown[]) => (hooks.current.react.useState as Function)(...args),
  useEffect: (...args: unknown[]) => (hooks.current.react.useEffect as Function)(...args),
  useRef: (...args: unknown[]) => (hooks.current.react.useRef as Function)(...args),
  useCallback: (...args: unknown[]) => (hooks.current.react.useCallback as Function)(...args),
}));
vi.mock('../../ui', () => ({ Badge: 'badge', Button: 'button', Card: 'card', Dropdown: 'dropdown', Input: 'input' }));
vi.mock('../../../lib/channelApi', () => ({
  getFeishuStatus: vi.fn(),
  startFeishu: vi.fn(),
  stopFeishu: vi.fn(),
  testFeishuConnection: vi.fn(),
}));
import { getFeishuStatus, startFeishu, stopFeishu, testFeishuConnection } from '../../../lib/channelApi';
import { FeishuSettings } from './FeishuSettings';
import { ChannelBindingCard } from './ChannelBindingCard';
import { ChannelPanel } from '../../../pages/SettingsPage/panels/ChannelPanel';

const config: FeishuConfig = {
  reply_attachments: false,
  enabled: true,
  app_id: 'cli_fixture',
  app_secret: 'fixture-secret',
  domain: 'https://open.feishu.cn',
  group_require_mention: true,
  show_thinking: false,
  allow_users: [],
  session_mode: 'isolated',
  image_ack_text: '已收到图片，请问需要我做什么？',
  queued_reaction: 'OneSecond',
  processing_reaction: 'OnIt',
  done_reaction: 'DONE',
  failed_reaction: 'ERROR',
  rejected_reaction: 'Sigh',
};

function walk(node: any): any[] {
  return Array.isArray(node) ? node.flatMap(walk) : node?.props ? [node, ...walk(node.props.children), ...walk(node.props.footer)] : [node];
}
const text = (view: any) => walk(view).filter(node => typeof node === 'string' || typeof node === 'number').join('');

beforeEach(() => {
  vi.resetAllMocks();
  hooks.current = createHookHarness();
  vi.mocked(getFeishuStatus).mockResolvedValue({ state: 'running' });
  vi.mocked(startFeishu).mockResolvedValue();
  vi.mocked(stopFeishu).mockResolvedValue();
  vi.mocked(testFeishuConnection).mockResolvedValue();
});
afterEach(() => { hooks.current.dispose(); vi.unstubAllGlobals(); });

it('旧飞书配置缺少 show_thinking 时补默认关闭并透传渠道更新', async () => {
  const legacy = { ...config } as Partial<FeishuConfig>;
  delete legacy.show_thinking;
  const update = vi.fn();
  const panel = ChannelPanel({ config: { feishu: legacy } as AppConfig, update, dirty: false });
  const settings = walk(panel).find(node => node?.type === FeishuSettings);
  expect(settings.props.config).toEqual({ ...legacy, show_thinking: false });
  settings.props.onChange(config);
  expect(update).toHaveBeenCalledWith('feishu', config);
});

it.each([false, true])('展示思考过程开关当前为 %s 时透传相反布尔值并说明群聊引用', current => {
  const change = vi.fn();
  const value = { ...config, show_thinking: current };
  const view = hooks.current.render(() => FeishuSettings({ config: value, onChange: change, dirty: false }));
  const toggle = walk(view).find(node => node?.type === 'dropdown' && node.props.label === '展示思考过程 show_thinking');
  expect(toggle.props.value).toBe(String(current));
  expect(toggle.props.options).toContainEqual({ value: 'false', label: '关闭（默认）' });
  const copy = text(view);
  expect(copy).toContain('不区分主人与非主人');
  expect(copy).toContain('群聊中的回复会引用触发它的那条消息');
  expect(copy).toContain('修改后保存并重新连接飞书生效');
  expect(copy).toContain('主人绑定');
  expect(copy).toContain('普通私聊不会自动绑定');
  toggle.props.onChange(String(!current));
  expect(change).toHaveBeenCalledExactlyOnceWith({ ...value, show_thinking: !current });
  expect(startFeishu).not.toHaveBeenCalled();
  expect(stopFeishu).not.toHaveBeenCalled();
  expect(testFeishuConnection).not.toHaveBeenCalled();
});

it('飞书设置页挂载统一主人绑定卡片并传入当前连接状态与草稿标记', async () => {
  const view = hooks.current.render(() => FeishuSettings({ config, onChange: vi.fn(), dirty: true }));
  const card = walk(view).find(node => node?.type === ChannelBindingCard);
  expect(card?.props).toMatchObject({ channel: 'feishu', label: '飞书', dirty: true });
  expect(card?.props.status).toBeNull();
});
