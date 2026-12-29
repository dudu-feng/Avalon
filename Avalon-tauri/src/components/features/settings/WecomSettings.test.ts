import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { createHookHarness, deferred, flushHooks } from '../../../test/hookHarness';
import type { AppConfig, ChannelStatus, WecomBinding, WecomConfig } from '../../../types/config';

const hooks = vi.hoisted(() => ({ current: null as unknown as ReturnType<typeof createHookHarness> }));
vi.mock('react', async () => ({ ...await vi.importActual('react'),
  useState: (...args: unknown[]) => (hooks.current.react.useState as Function)(...args),
  useEffect: (...args: unknown[]) => (hooks.current.react.useEffect as Function)(...args),
  useRef: (...args: unknown[]) => (hooks.current.react.useRef as Function)(...args),
  useCallback: (...args: unknown[]) => (hooks.current.react.useCallback as Function)(...args),
}));
vi.mock('../../ui', () => ({ Badge: 'badge', Button: 'button', Card: 'card', ConfirmDialog: 'confirm', Dropdown: 'dropdown', Input: 'input', Modal: 'modal' }));
vi.mock('../../../lib/channelApi', () => ({ getWecomStatus: vi.fn(), getWecomBinding: vi.fn(), startWecom: vi.fn(), stopWecom: vi.fn(), pairWecom: vi.fn(), unbindWecom: vi.fn() }));
vi.mock('../../../lib/contactApi', () => ({ listContacts: vi.fn(), deleteContact: vi.fn(), reloadContacts: vi.fn(), updateContact: vi.fn(), updateOwner: vi.fn() }));
import { getWecomBinding, getWecomStatus, pairWecom, startWecom, stopWecom, unbindWecom } from '../../../lib/channelApi';
import { listContacts, updateOwner } from '../../../lib/contactApi';
import { WecomSettings } from './WecomSettings';
import { ContactsSettings } from './ContactsSettings';
import { ChannelPanel } from '../../../pages/SettingsPage/panels/ChannelPanel';

const config: WecomConfig = { enabled: true, bot_id: 'synthetic-bot', secret: 'synthetic-secret' };
const empty: WecomBinding = { bound: false, owner_id: null, code: null, expires_in: 0 };
const paired: WecomBinding = { ...empty, code: 'SYNTHETIC-CODE', expires_in: 300 };
function walk(node: any): any[] {
  return Array.isArray(node) ? node.flatMap(walk) : node?.props ? [node, ...walk(node.props.children)] : [node];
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
  vi.mocked(getWecomBinding).mockResolvedValue(empty);
  vi.mocked(startWecom).mockResolvedValue();
  vi.mocked(stopWecom).mockResolvedValue();
  vi.mocked(pairWecom).mockResolvedValue(paired);
  vi.mocked(unbindWecom).mockResolvedValue();
});
afterEach(() => { hooks.current.dispose(); vi.useRealTimers(); vi.unstubAllGlobals(); });

it('挂载和轮询只查询状态，不连接、不停止、不生成配对码；卸载清理轮询', async () => {
  render(false, { enabled: false, bot_id: '', secret: '' }); await flushHooks();
  expect(getWecomStatus).toHaveBeenCalledTimes(1);
  expect(getWecomBinding).toHaveBeenCalledTimes(1);
  await vi.advanceTimersByTimeAsync(3000);
  expect(getWecomStatus).toHaveBeenCalledTimes(2);
  for (const action of [startWecom, stopWecom, pairWecom, unbindWecom]) expect(action).not.toHaveBeenCalled();
  hooks.current.dispose();
  await vi.advanceTimersByTimeAsync(6000);
  expect(getWecomStatus).toHaveBeenCalledTimes(2);
});

it('旧配置缺少企微时默认禁用，修改透传 wecom 配置并注册渠道组件', () => {
  const update = vi.fn();
  const panel = ChannelPanel({ config: {} as AppConfig, update, dirty: false });
  const settings = walk(panel).find(node => node?.type === WecomSettings);
  expect(settings.props.config).toEqual({ enabled: false, bot_id: '', secret: '' });
  settings.props.onChange(config);
  expect(update).toHaveBeenCalledWith('wecom', config);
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

it('在线显示检查连接，说明企微配置保存后自动更新且相同配置不主动重连', async () => {
  render(); await flushHooks();
  const view = render();
  expect(button(view, '检查连接')).toBeTruthy();
  expect(text(view)).toContain('企业微信配置变更并保存后，若渠道在线会自动更新连接');
  expect(text(view)).toContain('配置未变更时「检查连接」不会主动重连');
  expect(text(view)).not.toContain('重新连接');
  button(view, '检查连接').props.onClick(); await flushHooks();
  expect(startWecom).toHaveBeenCalledExactlyOnceWith();
  expect(getWecomStatus).toHaveBeenCalledTimes(2);
});

it('未保存草稿阻止连接与配对并解释先保存，仍允许停止', async () => {
  render(true); await flushHooks();
  const view = render(true);
  expect(button(view, '检查连接').props.disabled).toBe(true);
  expect(button(view, '绑定主人').props.disabled).toBe(true);
  expect(text(view)).toContain('请先点右上角「保存配置」');
  // 防止绕过 disabled 的旧回调发出命令。
  button(view, '检查连接').props.onClick();
  button(view, '绑定主人').props.onClick();
  expect(startWecom).not.toHaveBeenCalled(); expect(pairWecom).not.toHaveBeenCalled();
  expect(button(view, '停止').props.disabled).toBe(false);
  vi.mocked(getWecomStatus).mockResolvedValue({ state: 'stopped' });
  button(view, '停止').props.onClick(); await flushHooks();
  expect(stopWecom).toHaveBeenCalledTimes(1);
  expect(text(render(true))).toContain('已停止');
  expect(getWecomBinding).toHaveBeenCalledTimes(2);
});

it('保存后连接刷新状态与绑定，不传递草稿凭据；忙碌时忽略重复操作', async () => {
  vi.mocked(getWecomStatus).mockResolvedValueOnce({ state: 'stopped' });
  render(); await flushHooks();
  const pending = deferred<void>(); vi.mocked(startWecom).mockReturnValueOnce(pending.promise);
  const connect = button(render(), '连接');
  connect.props.onClick(); connect.props.onClick();
  expect(startWecom).toHaveBeenCalledExactlyOnceWith();
  expect(button(render(), '连接').props.disabled).toBe(true);
  pending.resolve(); await flushHooks();
  expect(text(render())).toContain('运行中');
  expect(getWecomStatus).toHaveBeenCalledTimes(2);
  expect(getWecomBinding).toHaveBeenCalledTimes(2);
});

it('配对显示 /bind 命令和五分钟倒计时，过期移除可用命令，轮询识别已绑定主人', async () => {
  render(); await flushHooks();
  vi.mocked(getWecomBinding).mockResolvedValue(paired);
  button(render(), '绑定主人').props.onClick(); await flushHooks();
  expect(pairWecom).toHaveBeenCalledExactlyOnceWith();
  let view = render();
  expect(text(view)).toContain('/bind SYNTHETIC-CODE');
  expect(text(view)).toContain('剩余 5 分 0 秒');
  // 暂缓下一次本地查询，验证后端尚未回包时本地倒计时也能使码失效。
  vi.mocked(getWecomBinding).mockReturnValue(new Promise(() => {}));
  await vi.advanceTimersByTimeAsync(301000);
  view = render();
  expect(text(view)).toContain('配对码已过期或已失效');
  expect(text(view)).not.toContain('/bind SYNTHETIC-CODE');
});

it('轮询绑定成功后清除配对码，dirty 时仍能经确认解绑并刷新', async () => {
  vi.mocked(getWecomBinding).mockResolvedValue(paired);
  render(); await flushHooks();
  expect(text(render())).toContain('/bind SYNTHETIC-CODE');
  vi.mocked(getWecomBinding).mockResolvedValue({ bound: true, owner_id: 'CURRENT-OWNER', code: null, expires_in: 0 });
  await vi.advanceTimersByTimeAsync(3000);
  const view = render(true);
  expect(text(view)).toContain('CURRENT-OWNER');
  expect(text(view)).not.toContain('SYNTHETIC-CODE');
  expect(button(view, '解绑主人').props.disabled).toBe(false);
  button(view, '解绑主人').props.onClick();
  const dialog = walk(render(true)).find(node => node?.type === 'confirm');
  expect(dialog.props.open).toBe(true);
  vi.mocked(getWecomBinding).mockResolvedValue(empty);
  dialog.props.onConfirm(); await flushHooks();
  expect(unbindWecom).toHaveBeenCalledExactlyOnceWith();
  expect(text(render(true))).toContain('未绑定主人');
});

it('停止后的刷新不会被较早轮询的运行中状态覆盖', async () => {
  render(); await flushHooks();
  const old = deferred<ChannelStatus>(); vi.mocked(getWecomStatus).mockReturnValueOnce(old.promise);
  await vi.advanceTimersByTimeAsync(3000);
  vi.mocked(getWecomStatus).mockResolvedValue({ state: 'stopped' });
  button(render(), '停止').props.onClick(); await flushHooks();
  old.resolve({ state: 'running' }); await flushHooks();
  expect(text(render())).toContain('已停止');
  expect(button(render(), '停止')).toBeUndefined();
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

it('通讯录企微主人使用当前 binding，只读引导配对，飞书 QQ 仍可更正', async () => {
  vi.mocked(listContacts).mockResolvedValue({ total: 0, users: [], owners: {
    wecom: { id: 'STALE-OTHER-BOT-OWNER', name: '旧机器人主人' },
    qq: { id: 'qq:QQ-OWNER', name: 'QQ 主人' },
    feishu: { id: 'feishu:FS-OWNER', name: '飞书主人' },
  }, status: { recovery_required: false, file_path: 'synthetic' } });
  vi.mocked(getWecomBinding).mockResolvedValue({ ...empty, bound: true, owner_id: 'CURRENT-OWNER' });
  hooks.current.render(ContactsSettings); await vi.advanceTimersByTimeAsync(0); await flushHooks();
  const view = hooks.current.render(ContactsSettings);
  expect(text(view)).toContain('CURRENT-OWNER');
  expect(text(view)).not.toContain('STALE-OTHER-BOT-OWNER');
  expect(text(view)).toContain('只读 · 请到上方企业微信面板解绑或配对');
  expect(walk(view).filter(node => node?.type === 'button' && node.props.children === '更正')).toHaveLength(2);
  expect(updateOwner).not.toHaveBeenCalled();
});
