import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { deferred, flushHooks } from '../test/hookHarness';

vi.mock('react', () => ({ useEffect: () => {}, useSyncExternalStore: (_: unknown, read: () => unknown) => read() }));
vi.mock('../lib/schedulerApi', () => ({
  listScheduledTasks: vi.fn(), getUnreadTaskCount: vi.fn(),
  createScheduledTask: vi.fn(), deleteScheduledTask: vi.fn(), markTaskRead: vi.fn(),
  toggleScheduledTask: vi.fn(), updateScheduledTask: vi.fn(),
  onTaskFinished: vi.fn(), onTaskNotification: vi.fn(), onTaskRunUpdated: vi.fn(),
}));
import { getUnreadTaskCount, listScheduledTasks, onTaskFinished, onTaskNotification, onTaskRunUpdated } from '../lib/schedulerApi';
const registrations = [onTaskFinished, onTaskRunUpdated, onTaskNotification].map((fn) => vi.mocked(fn));

beforeEach(() => {
  vi.resetModules(); vi.resetAllMocks();
  vi.spyOn(console, 'error').mockImplementation(() => {});
  vi.mocked(listScheduledTasks).mockResolvedValue([]);
  vi.mocked(getUnreadTaskCount).mockResolvedValue(0);
});
afterEach(() => { vi.restoreAllMocks(); vi.unstubAllGlobals(); });

it.each([0, 1, 2, 3, 4, 5, 6, 7])('局部监听失败组合 %i 仅重补缺项，事件各执行一次', async (mask) => {
  const callbacks: unknown[][] = [[], [], []];
  const shown = vi.fn();
  vi.stubGlobal('Notification', class { static permission = 'granted'; constructor(...args: unknown[]) { shown(...args); } });
  registrations.forEach((fn, i) => {
    let first = true;
    fn.mockImplementation((cb: unknown) => {
      if (first && (mask & (1 << i))) { first = false; return Promise.reject(new Error('synthetic listen failure')); }
      callbacks[i].push(cb);
      return Promise.resolve(vi.fn());
    });
  });
  const store = await import('./useSchedulerStore');
  store.initScheduler(); store.initScheduler(); await flushHooks();
  store.initScheduler(); await flushHooks();
  store.initScheduler(); await flushHooks();
  expect(callbacks.map((items) => items.length)).toEqual([1, 1, 1]);
  registrations.forEach((fn, i) => expect(fn).toHaveBeenCalledTimes(mask & (1 << i) ? 2 : 1));
  (callbacks[0][0] as () => void)(); await flushHooks();
  (callbacks[1][0] as () => void)(); await flushHooks();
  expect(listScheduledTasks).toHaveBeenCalledTimes(2);
  (callbacks[2][0] as (v: unknown) => void)({ title: '合成通知', body: '合成完成' });
  expect(shown).toHaveBeenCalledTimes(1);
});

it('注册尚未返回时重复初始化不重复订阅，迟到成功被保留', async () => {
  const pending = registrations.map(() => deferred<() => void>());
  registrations.forEach((fn, i) => fn.mockReturnValue(pending[i].promise));
  const store = await import('./useSchedulerStore');
  store.initScheduler(); store.initScheduler(); await flushHooks();
  registrations.forEach((fn) => expect(fn).toHaveBeenCalledTimes(1));
  pending.forEach((item) => item.resolve(vi.fn())); await flushHooks();
  store.initScheduler(); await flushHooks();
  registrations.forEach((fn) => expect(fn).toHaveBeenCalledTimes(1));
});
