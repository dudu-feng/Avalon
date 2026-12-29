import { Suspense } from 'react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { createHookHarness, deferred, flushHooks } from '../../../test/hookHarness';

const h = vi.hoisted(() => ({ current: null as unknown as ReturnType<typeof createHookHarness> }));
vi.mock('react', async () => ({ ...await vi.importActual('react'),
  useState: (...args: unknown[]) => (h.current.react.useState as Function)(...args),
  useEffect: (...args: unknown[]) => (h.current.react.useEffect as Function)(...args),
}));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn() }));
vi.mock('../../ui', () => ({ Card: 'card', Button: 'button', PageContainer: 'page', Skeleton: 'skeleton' }));
vi.mock('../../layout', () => ({ MainLayout: 'layout', Sidebar: 'sidebar', Header: 'header' }));
vi.mock('../../ui/ThemeToggle', () => ({ ThemeToggle: 'theme-toggle' }));
vi.mock('../../../hooks/useTheme', () => ({ useTheme: () => ({ mode: 'light', setMode: vi.fn() }) }));
vi.mock('../../../pages', () => ({ pages: [
  { id: 'dashboard', label: '仪表盘', component: 'dashboard-page' },
  { id: 'settings', label: '设置', component: 'settings-page' },
  { id: 'chat', label: '对话', component: 'chat-page' },
] }));
vi.mock('../../../lib/chatApi', () => ({ ensureSessionInitialized: vi.fn(async () => {}) }));
import { listen } from '@tauri-apps/api/event';
import App from '../../../App';
import { ChannelDeliveryNotice } from './ChannelDeliveryNotice';

const message = '企业微信回复未送达或送达未确认，请核对会话和企微记录，勿重复发送。';
function walk(node: any): any[] { return Array.isArray(node) ? node.flatMap(walk) : node?.props ? [node, ...walk(node.props.children)] : [node]; }
const button = (view: any, text: string) => walk(view).find(node => node?.type === 'button' && node.props.children === text);
const content = (view: any) => walk(view).filter(node => typeof node === 'string').join('');
const render = (onOpenChat = vi.fn()) => h.current.render(() => ChannelDeliveryNotice({ onOpenChat }));
function fire(channel = 'wecom', index = 0, text = 'SYNTHETIC_PRIVATE_PAYLOAD') {
  vi.mocked(listen).mock.calls[index][1]({ event: 'channel-delivery-warning', id: 1, payload: { run_id: 'synthetic-run', channel, message: text } });
}

beforeEach(() => {
  vi.resetAllMocks(); h.current = createHookHarness();
  vi.mocked(listen).mockResolvedValue(vi.fn());
});
afterEach(() => h.current.dispose());

it('首次挂载只订阅一次，非企微事件不展示，企微仅显示固定公开文案', async () => {
  expect(render()).toBeNull(); await flushHooks();
  expect(listen).toHaveBeenCalledExactlyOnceWith('channel-delivery-warning', expect.any(Function));
  fire('qq'); expect(render()).toBeNull();
  fire('wecom');
  const view = render();
  expect(view?.props.role).toBe('alert');
  expect(content(view)).toContain(message);
  expect(content(view)).not.toContain('SYNTHETIC_PRIVATE_PAYLOAD');
  expect(content(view)).not.toContain('synthetic-run');
  expect(listen).toHaveBeenCalledTimes(1);
});

it('提示不会自动消失，查看会话后保留，关闭后下一次异常重新显示', async () => {
  const open = vi.fn(); render(open); await flushHooks(); fire();
  const view = render(open);
  button(view, '查看会话').props.onClick();
  expect(open).toHaveBeenCalledTimes(1);
  expect(content(render(open))).toContain(message);
  button(render(open), '关闭').props.onClick();
  expect(render(open)).toBeNull();
  fire('wecom', 0, 'OTHER_PRIVATE_TEXT');
  expect(content(render(open))).toContain(message);
  expect(listen).toHaveBeenCalledTimes(1);
});

it('卸载清理已注册监听并忽略迟到事件', async () => {
  const stop = vi.fn(); vi.mocked(listen).mockResolvedValueOnce(stop);
  render(); await flushHooks(); h.current.dispose();
  expect(stop).toHaveBeenCalledTimes(1);
  fire(); expect(render()).toBeNull();
});

it('异步注册在卸载后完成时立即解绑，StrictMode重新挂载不复用旧监听', async () => {
  const first = deferred<() => void>(); const stopOld = vi.fn(), stopCurrent = vi.fn();
  vi.mocked(listen).mockReturnValueOnce(first.promise).mockResolvedValueOnce(stopCurrent);
  render(); h.current.dispose(); render(); await flushHooks();
  first.resolve(stopOld); await flushHooks();
  expect(stopOld).toHaveBeenCalledTimes(1);
  fire('wecom', 0); expect(render()).toBeNull();
  fire('wecom', 1); expect(content(render())).toContain(message);
  h.current.dispose(); expect(stopCurrent).toHaveBeenCalledTimes(1);
});

it('App在页面Suspense前常驻提示，查看会话从设置页切换至chat', async () => {
  const app = () => h.current.render(App);
  let view = app(); await flushHooks();
  const sidebar = view.props.sidebar;
  sidebar.props.onSelect('settings'); view = app();
  expect(walk(view).some(node => node?.type === 'settings-page')).toBe(true);
  const notice = walk(view).find(node => node?.type === ChannelDeliveryNotice);
  const children = view.props.children;
  expect(children[0].type).toBe(ChannelDeliveryNotice);
  expect(children[1].type).toBe(Suspense);
  notice.props.onOpenChat(); view = app();
  expect(walk(view).some(node => node?.type === 'chat-page')).toBe(true);
  expect(walk(view).some(node => node?.type === ChannelDeliveryNotice)).toBe(true);
});
