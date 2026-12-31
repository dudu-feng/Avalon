import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { createHookHarness, flushHooks } from '../../../test/hookHarness';
import type { ChannelBinding, ChannelStatus } from '../../../types/config';

const hooks = vi.hoisted(() => ({ current: null as unknown as ReturnType<typeof createHookHarness> }));
vi.mock('react', async () => ({ ...await vi.importActual('react'),
  useState: (...args: unknown[]) => (hooks.current.react.useState as Function)(...args),
  useEffect: (...args: unknown[]) => (hooks.current.react.useEffect as Function)(...args),
  useRef: (...args: unknown[]) => (hooks.current.react.useRef as Function)(...args),
  useCallback: (...args: unknown[]) => (hooks.current.react.useCallback as Function)(...args),
}));
vi.mock('../../ui', () => ({ Badge: 'badge', Button: 'button', Card: 'card', ConfirmDialog: 'confirm' }));
vi.mock('../../../lib/channelApi', () => ({ getChannelBinding: vi.fn(), pairChannel: vi.fn(), unbindChannel: vi.fn() }));
import { getChannelBinding, pairChannel, unbindChannel } from '../../../lib/channelApi';
import { ChannelBindingCard } from './ChannelBindingCard';

const empty: ChannelBinding = { bound: false, owner_id: null, code: null, expires_in: 0 };
const paired: ChannelBinding = { ...empty, code: 'SYNTHETIC-CODE', expires_in: 300 };
const running: ChannelStatus = { state: 'running' };
function walk(node: any): any[] {
  return Array.isArray(node) ? node.flatMap(walk) : node?.props ? [node, ...walk(node.props.children), ...walk(node.props.footer)] : [node];
}
const text = (view: any) => walk(view).filter(node => typeof node === 'string' || typeof node === 'number').join('');
const button = (view: any, label: string) => walk(view).find(node => node?.type === 'button' && node.props.children === label);
const render = (channel: 'feishu' | 'qq' | 'wecom' = 'wecom', status: ChannelStatus | null = running, dirty = false) =>
  hooks.current.render(() => ChannelBindingCard({ channel, label: '企业微信', status, dirty }));

beforeEach(() => {
  vi.resetAllMocks();
  vi.useFakeTimers();
  vi.setSystemTime(new Date('2026-12-29T12:00:00Z'));
  hooks.current = createHookHarness();
  vi.mocked(getChannelBinding).mockResolvedValue(empty);
  vi.mocked(pairChannel).mockResolvedValue(paired);
  vi.mocked(unbindChannel).mockResolvedValue();
});
afterEach(() => { hooks.current.dispose(); vi.useRealTimers(); });

it('挂载只查询当前渠道绑定，平台未运行时不显示配对入口；卸载后停止轮询', async () => {
  render('qq', { state: 'stopped' }); await flushHooks();
  expect(getChannelBinding).toHaveBeenCalledExactlyOnceWith('qq');
  let view = render('qq', { state: 'stopped' });
  expect(button(view, '绑定主人').props.disabled).toBe(true);
  expect(text(view)).toContain('未绑定主人');
  await vi.advanceTimersByTimeAsync(3000);
  expect(getChannelBinding).toHaveBeenCalledTimes(2);
  hooks.current.dispose();
  await vi.advanceTimersByTimeAsync(6000);
  expect(getChannelBinding).toHaveBeenCalledTimes(2);
  expect(pairChannel).not.toHaveBeenCalled();
  expect(unbindChannel).not.toHaveBeenCalled();
});

it('生成配对码显示 /bind 命令和五分钟倒计时，过期后移除命令并可重新生成', async () => {
  render(); await flushHooks();
  vi.mocked(getChannelBinding).mockResolvedValue(paired);
  button(render(), '绑定主人').props.onClick(); await flushHooks();
  expect(pairChannel).toHaveBeenCalledExactlyOnceWith('wecom');
  let view = render();
  expect(text(view)).toContain('/bind SYNTHETIC-CODE');
  expect(text(view)).toContain('剩余 5 分 0 秒');
  vi.mocked(getChannelBinding).mockReturnValue(new Promise(() => {}));
  await vi.advanceTimersByTimeAsync(301000);
  view = render();
  expect(text(view)).toContain('配对码已过期或已失效');
  expect(text(view)).not.toContain('/bind SYNTHETIC-CODE');
  expect(button(view, '绑定主人')).toBeTruthy();
});

it('轮询识别绑定成功后清除配对码，未保存草稿仍可经确认解绑', async () => {
  vi.mocked(getChannelBinding).mockResolvedValue(paired);
  render(); await flushHooks();
  expect(text(render())).toContain('/bind SYNTHETIC-CODE');
  vi.mocked(getChannelBinding).mockResolvedValue({ bound: true, owner_id: 'CURRENT-OWNER', code: null, expires_in: 0 });
  await vi.advanceTimersByTimeAsync(3000);
  const view = render('wecom', running, true);
  expect(text(view)).toContain('CURRENT-OWNER');
  expect(text(view)).not.toContain('SYNTHETIC-CODE');
  const unbind = button(view, '解绑主人');
  expect(unbind.props.disabled).toBe(false);
  unbind.props.onClick();
  const dialog = walk(render('wecom', running, true)).find(node => node?.type === 'confirm');
  expect(dialog.props.title).toContain('解绑企业微信主人');
  vi.mocked(getChannelBinding).mockResolvedValue(empty);
  dialog.props.onConfirm(); await flushHooks();
  expect(unbindChannel).toHaveBeenCalledExactlyOnceWith('wecom');
  const after = render('wecom', running, true);
  expect(text(after)).toContain('未绑定主人');
  expect(text(after)).toContain('已解绑主人');
});

it('未保存草稿禁用配对但不禁用解绑，错误不回显凭据信息', async () => {
  vi.mocked(getChannelBinding).mockResolvedValue({ ...empty, bound: true, owner_id: 'OWNER' });
  render('wecom', running, true); await flushHooks();
  let view = render('wecom', running, true);
  expect(button(view, '解绑主人').props.disabled).toBe(false);
  vi.mocked(getChannelBinding).mockResolvedValue(empty);
  vi.mocked(pairChannel).mockRejectedValue(new Error('内部凭据 secret-token 拒绝'));
  // 刷新为未绑定后再生成配对码：失败文案不包含原始 IPC 错误。
  await vi.advanceTimersByTimeAsync(3000);
  view = render('wecom', running, true);
  expect(button(view, '绑定主人').props.disabled).toBe(true);
  const free = render('wecom', running, false);
  button(free, '绑定主人').props.onClick(); await flushHooks();
  const failed = render('wecom', running, false);
  expect(text(failed)).toContain('操作失败，请核对已保存的配置与渠道状态后重试。');
  expect(text(failed)).not.toContain('secret-token');
});

it('说明首次私聊配对、普通账号冲突、解绑删除两条记录且不降级', async () => {
  render(); await flushHooks();
  const copy = text(render());
  expect(copy).toContain('/bind <配对码>');
  expect(copy).toContain('作为首次私聊消息发送');
  expect(copy).toContain('已作为普通用户登记');
  expect(copy).toContain('不能直接绑定为主人');
  expect(copy).toContain('删除该渠道的主人用户和主人私聊两条记录');
  expect(copy).toContain('不降级为普通用户');
  expect(copy).toContain('更换主人须先解绑再配对');
});
