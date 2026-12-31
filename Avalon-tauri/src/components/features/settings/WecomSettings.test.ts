import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { createHookHarness, deferred, flushHooks } from '../../../test/hookHarness';
import type { AppConfig, ChannelBinding, ChannelStatus, WecomConfig } from '../../../types/config';

const hooks = vi.hoisted(() => ({ current: null as unknown as ReturnType<typeof createHookHarness> }));
vi.mock('react', async () => ({ ...await vi.importActual('react'),
  useState: (...args: unknown[]) => (hooks.current.react.useState as Function)(...args),
  useEffect: (...args: unknown[]) => (hooks.current.react.useEffect as Function)(...args),
  useRef: (...args: unknown[]) => (hooks.current.react.useRef as Function)(...args),
  useCallback: (...args: unknown[]) => (hooks.current.react.useCallback as Function)(...args),
}));
vi.mock('../../ui', () => ({ Badge: 'badge', Button: 'button', Card: 'card', ConfirmDialog: 'confirm', Dropdown: 'dropdown', Input: 'input' }));
vi.mock('../../../lib/channelApi', () => ({
  getWecomStatus: vi.fn(), getChannelBinding: vi.fn(), startWecom: vi.fn(), stopWecom: vi.fn(),
  pairChannel: vi.fn(), unbindChannel: vi.fn(),
}));
import { getChannelBinding, getWecomStatus, pairChannel, startWecom, stopWecom, unbindChannel } from '../../../lib/channelApi';
import { WecomSettings } from './WecomSettings';
import { ChannelBindingCard } from './ChannelBindingCard';
import { ChannelPanel } from '../../../pages/SettingsPage/panels/ChannelPanel';

const config: WecomConfig = { enabled: true, bot_id: 'synthetic-bot', secret: 'synthetic-secret', show_thinking: false, reply_attachments: false };
const empty: ChannelBinding = { bound: false, owner_id: null, code: null, expires_in: 0 };
function walk(node: any): any[] {
  return Array.isArray(node) ? node.flatMap(walk) : node?.props ? [node, ...walk(node.props.children), ...walk(node.props.footer)] : [node];
}
const text = (view: any) => walk(view).filter(node => typeof node === 'string' || typeof node === 'number').join('');
const button = (view: any, label: string) => walk(view).find(node => node?.type === 'button' && node.props.children === label)!;
const render = (dirty = false, value = config) => hooks.current.render(() => WecomSettings({ config: value, dirty, onChange: vi.fn() }));

beforeEach(() => {
  vi.resetAllMocks();
  vi.useFakeTimers();
  vi.setSystemTime(new Date('2026-12-29T12:00:00Z'));
  vi.stubGlobal('window', globalThis);
  hooks.current = createHookHarness();
  vi.mocked(getWecomStatus).mockResolvedValue({ state: 'running' });
  vi.mocked(getChannelBinding).mockResolvedValue(empty);
  vi.mocked(startWecom).mockResolvedValue();
  vi.mocked(stopWecom).mockResolvedValue();
  vi.mocked(pairChannel).mockResolvedValue({ ...empty, code: 'SYNTHETIC-CODE', expires_in: 300 });
  vi.mocked(unbindChannel).mockResolvedValue();
});
afterEach(() => { hooks.current.dispose(); vi.useRealTimers(); vi.unstubAllGlobals(); });

it('挂载和轮询只查询状态，不连接、不停止、不生成配对码；卸载清理轮询', async () => {
  render(false, { enabled: false, bot_id: '', secret: '', show_thinking: false, reply_attachments: false }); await flushHooks();
  expect(getWecomStatus).toHaveBeenCalledTimes(1);
  const card = walk(render()).find(node => node?.type === ChannelBindingCard)!;
  expect(card.props).toMatchObject({ channel: 'wecom', label: '企业微信', dirty: false });
  await vi.advanceTimersByTimeAsync(3000);
  expect(getWecomStatus).toHaveBeenCalledTimes(2);
  for (const action of [startWecom, stopWecom, pairChannel, unbindChannel]) expect(action).not.toHaveBeenCalled();
  hooks.current.dispose();
  await vi.advanceTimersByTimeAsync(6000);
  expect(getWecomStatus).toHaveBeenCalledTimes(2);
});

it('旧配置缺少企微时默认禁用，修改透传 wecom 配置并注册渠道组件', () => {
  const update = vi.fn();
  const panel = ChannelPanel({ config: {} as AppConfig, update, dirty: false });
  const settings = walk(panel).find(node => node?.type === WecomSettings);
  expect(settings.props.config).toEqual({ enabled: false, bot_id: '', secret: '', show_thinking: false, reply_attachments: false });
  settings.props.onChange(config);
  expect(update).toHaveBeenCalledWith('wecom', config);
});

it('旧企微配置缺少 show_thinking 时补默认关闭，保留已有凭据和启用状态', () => {
  const legacy = { enabled: true, bot_id: 'legacy-bot', secret: 'synthetic-secret' };
  const panel = ChannelPanel({ config: { wecom: legacy } as AppConfig, update: vi.fn(), dirty: false });
  const settings = walk(panel).find(node => node?.type === WecomSettings);
  expect(settings.props.config).toEqual({ ...legacy, show_thinking: false, reply_attachments: false });
});

it('不提供开放范围配置，说明私聊群聊共享主会话并跟随思考设置', () => {
  const change = vi.fn();
  const view = (value: WecomConfig) => hooks.current.render(() => WecomSettings({ config: value, dirty: false, onChange: change }));
  const copy = text(view(config));
  expect(copy).toContain('私聊与群聊均可使用，群聊需 @ 机器人');
  expect(copy).toContain('群聊和成员私聊与桌面共享主会话');
  expect(copy).toContain('主人在群聊中保留主人身份，思考过程展示跟随设置');
  expect(copy).toContain('省略目标时发给已绑定的主人');
  expect(copy).toContain('目标会话需先给机器人发过消息');
  for (const removed of ['开放范围', 'allowed_users', 'allowed_groups', 'access_bot_id', '添加成员', '添加群聊', '更正账号', '手工保存']) {
    expect(copy).not.toContain(removed);
  }
  const input = walk(view(config)).find(node => node?.type === 'input' && node.props.label === 'Bot ID bot_id');
  input.props.onChange({ currentTarget: { value: 'new-bot' } });
  expect(change).toHaveBeenLastCalledWith({ ...config, bot_id: 'new-bot' });
  expect(startWecom).not.toHaveBeenCalled();
  expect(stopWecom).not.toHaveBeenCalled();
});

it.each([false, true])('展示思考过程开关当前为 %s 时透传相反布尔值并保留其他配置', current => {
  const change = vi.fn();
  const value = { ...config, show_thinking: current };
  const view = hooks.current.render(() => WecomSettings({ config: value, dirty: false, onChange: change }));
  const toggle = walk(view).find(node => node?.type === 'dropdown' && node.props.label === '展示思考过程 show_thinking');
  expect(toggle.props.value).toBe(String(current));
  expect(toggle.props.options).toContainEqual({ value: 'false', label: '关闭（默认）' });
  expect(text(view)).toContain('展示思考过程默认关闭');
  expect(text(view)).toContain('已绑定主人在私聊和群聊中均按轮次展示模型返回的思考和工具调用状态');
  expect(text(view)).toContain('最多保留最近 8 轮，每轮最多 8 次调用');
  expect(text(view)).toContain('工具记录不含参数和返回原文');
  expect(text(view)).toContain('关闭时仅显示通用等待提示和回复正文');
  toggle.props.onChange(String(!current));
  expect(change).toHaveBeenCalledExactlyOnceWith({ ...value, show_thinking: !current });
  expect(startWecom).not.toHaveBeenCalled();
});

it.each([
  ['running', '运行中'], ['connecting', '连接中…'], ['reconnecting', '重连中…'],
  ['stopped', '已停止'], ['disabled', '未启用'], ['error', '连接错误'],
])('展示 %s 状态，不创建额外测试连接', async (state, label) => {
  vi.mocked(getWecomStatus).mockResolvedValue({ state, message: '合成错误' } as ChannelStatus);
  render(); await flushHooks();
  const view = render();
  expect(text(view)).toContain(label);
  expect(text(view)).not.toContain('测试连接');
  expect(!!button(view, '停止')).toBe(['running', 'connecting', 'reconnecting'].includes(state));
});

it('在线显示检查连接，相同配置不主动重连，忙碌时忽略重复操作', async () => {
  render(); await flushHooks();
  const view = render();
  expect(button(view, '检查连接')).toBeTruthy();
  expect(text(view)).toContain('配置未变更时「检查连接」不会主动重连');
  expect(text(view)).not.toContain('重新连接');
  button(view, '检查连接').props.onClick(); await flushHooks();
  expect(startWecom).toHaveBeenCalledExactlyOnceWith();
  expect(getWecomStatus).toHaveBeenCalledTimes(2);

  vi.mocked(getWecomStatus).mockResolvedValue({ state: 'stopped' });
  await vi.advanceTimersByTimeAsync(3000); await flushHooks();
  const pending = deferred<void>(); vi.mocked(startWecom).mockReturnValueOnce(pending.promise);
  const connect = button(render(), '连接');
  connect.props.onClick(); connect.props.onClick();
  expect(startWecom).toHaveBeenCalledTimes(2);
  expect(button(render(), '连接').props.disabled).toBe(true);
  vi.mocked(getWecomStatus).mockResolvedValue({ state: 'running' });
  pending.resolve(); await flushHooks();
  expect(text(render())).toContain('运行中');
});

it('未保存草稿阻止连接并解释先保存，绑定卡片收到草稿标记，仍允许停止', async () => {
  render(true); await flushHooks();
  const view = render(true);
  expect(button(view, '检查连接').props.disabled).toBe(true);
  expect(text(view)).toContain('请先点右上角「保存配置」');
  const card = walk(view).find(node => node?.type === ChannelBindingCard)!;
  expect(card.props.dirty).toBe(true);
  button(view, '检查连接').props.onClick();
  expect(startWecom).not.toHaveBeenCalled();
  expect(button(view, '停止').props.disabled).toBe(false);
  vi.mocked(getWecomStatus).mockResolvedValue({ state: 'stopped' });
  button(view, '停止').props.onClick(); await flushHooks();
  expect(stopWecom).toHaveBeenCalledTimes(1);
  expect(text(render(true))).toContain('已停止');
});

it('Secret 使用密码框，编辑原值且失败不显示或记录原始凭据错误', async () => {
  const change = vi.fn();
  const view = hooks.current.render(() => WecomSettings({ config, dirty: false, onChange: change }));
  const input = walk(view).find(node => node?.props?.label === 'Secret secret');
  expect(input.props.type).toBe('password');
  input.props.onChange({ currentTarget: { value: 'replacement-secret' } });
  expect(change).toHaveBeenCalledWith({ ...config, secret: 'replacement-secret' });
  await flushHooks();
  const log = vi.spyOn(console, 'error');
  vi.mocked(startWecom).mockRejectedValue(new Error(`拒绝 ${config.secret}`));
  button(render(), '检查连接').props.onClick(); await flushHooks();
  expect(text(render())).toContain('操作失败');
  expect(text(render())).not.toContain(config.secret);
  expect(log).not.toHaveBeenCalled(); log.mockRestore();
});

it.each([false, true])('附件回复开关独立保存，当前为 %s', current => {
  const value = { ...config, reply_attachments: current };
  const change = vi.fn();
  const view = hooks.current.render(() => WecomSettings({ config: value, dirty: false, onChange: change }));
  const toggle = walk(view).find(node => node?.type === 'dropdown' && node.props.label.includes('reply_attachments'));
  expect(toggle.props.value).toBe(String(current));
  expect(text(view)).toContain('群内所有成员都能看到附件');
  toggle.props.onChange(String(!current));
  expect(change).toHaveBeenCalledExactlyOnceWith({ ...value, reply_attachments: !current });
});
