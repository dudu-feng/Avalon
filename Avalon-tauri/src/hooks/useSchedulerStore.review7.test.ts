import { beforeEach, expect, it, vi } from 'vitest';
import type { ScheduledTask, TaskRunMeta } from '../types/scheduler';
import { notificationSummary } from '../lib/schedulerStatus';

vi.mock('react', () => ({
  useEffect: () => {},
  useSyncExternalStore: (_subscribe: unknown, snapshot: () => unknown) => snapshot(),
}));
vi.mock('../lib/schedulerApi', () => ({
  listScheduledTasks: vi.fn(), getUnreadTaskCount: vi.fn(),
  createScheduledTask: vi.fn(), deleteScheduledTask: vi.fn(), markTaskRead: vi.fn(),
  toggleScheduledTask: vi.fn(), updateScheduledTask: vi.fn(),
  onTaskFinished: vi.fn(), onTaskNotification: vi.fn(), onTaskRunUpdated: vi.fn(),
}));
import { listScheduledTasks, getUnreadTaskCount } from '../lib/schedulerApi';
const list = vi.mocked(listScheduledTasks);
const unread = vi.mocked(getUnreadTaskCount);
const task: ScheduledTask = {
  id: 'task-test', source: 'user', name: '保留任务', prompt: '运行',
  schedule: { type: 'once', at: '2020-01-01 10:00:17' }, enabled: true,
  created_at: '2026-12-24', last_run_at: null, runs: [], notify_channel: 'none',
};
beforeEach(() => { vi.resetModules(); vi.clearAllMocks(); unread.mockResolvedValue(0); });

it('读取异常保留上次列表并显示错误，后续成功清除错误', async () => {
  const store = await import('./useSchedulerStore');
  list.mockResolvedValueOnce([task]); await store.refreshScheduler();
  const log = vi.spyOn(console, 'error').mockImplementation(() => {});
  list.mockRejectedValueOnce(new Error('任务文件待恢复')); await store.refreshScheduler();
  expect(store.useScheduler()).toMatchObject({ tasks: [task], loaded: true, error: 'Error: 任务文件待恢复' });
  list.mockResolvedValueOnce([task]); await store.refreshScheduler();
  expect(store.useScheduler().error).toBeNull(); log.mockRestore();
});
it('迟到旧读取不覆盖较新任务和通知状态', async () => {
  const store = await import('./useSchedulerStore');
  let finish!: (tasks: ScheduledTask[]) => void;
  list.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
  const old = store.refreshScheduler();
  const changed = { ...task, name: '当前任务', runs: [{ triggered_at: 'now', status: 'succeeded', read: false, notify_status: 'unconfirmed' }] } as ScheduledTask;
  list.mockResolvedValueOnce([changed]); await store.refreshScheduler();
  finish([task]); await old;
  expect(store.useScheduler().tasks).toEqual([changed]);
});
it('旧通知记录缺状态时不推断成功或明确失败', () => {
  const old: TaskRunMeta = { triggered_at: 'old', status: 'succeeded', read: true };
  expect(notificationSummary(JSON.parse(JSON.stringify(old)))).toBe('通知状态未记录');
  expect(notificationSummary({ ...old, notify_error: '旧回执缺失' })).toBe('旧通知记录有错误，送达状态未记录');
  expect(notificationSummary({ ...old, notify_status: 'unconfirmed' })).toContain('未确认');
  expect(notificationSummary({ ...old, notify_status: 'failed' })).toBe('通知被明确拒绝');
  expect(notificationSummary({ ...old, notify_status: 'event_emitted' })).toBe('桌面通知事件已发出');
  expect(notificationSummary({ ...old, notify_status: 'cancelled' })).toBe('本轮通知已取消');
});
