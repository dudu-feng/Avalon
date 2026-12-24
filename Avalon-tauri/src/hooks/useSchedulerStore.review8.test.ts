import { beforeEach, expect, it, vi } from 'vitest';
import type { ScheduledTask, TaskReadRun } from '../types/scheduler';

vi.mock('react', () => ({ useEffect() {}, useSyncExternalStore: (_: unknown, snapshot: () => unknown) => snapshot() }));
vi.mock('../lib/schedulerApi', () => ({
  listScheduledTasks: vi.fn(), getUnreadTaskCount: vi.fn(), createScheduledTask: vi.fn(),
  deleteScheduledTask: vi.fn(), markTaskRead: vi.fn(), toggleScheduledTask: vi.fn(), updateScheduledTask: vi.fn(),
  onTaskFinished: vi.fn(), onTaskNotification: vi.fn(), onTaskRunUpdated: vi.fn(),
}));
import { listScheduledTasks, getUnreadTaskCount, deleteScheduledTask, toggleScheduledTask, markTaskRead, updateScheduledTask } from '../lib/schedulerApi';
const task: ScheduledTask = { id: 'task-test', source: 'user', name: '磁盘任务', prompt: '合成输入', schedule: { type: 'daily', time: '09:00' }, enabled: true, created_at: 'synthetic', last_run_at: null, runs: [], notify_channel: 'qq', notify_target: 'synthetic-user' };
beforeEach(() => { vi.resetModules(); vi.clearAllMocks(); vi.mocked(listScheduledTasks).mockResolvedValue([task]); vi.mocked(getUnreadTaskCount).mockResolvedValue(1); });

it.each(['remove', 'toggle', 'markRead'] as const)('F27/F19 %s 失败后重读权威列表且继续返回原操作错误', async operation => {
  const store = await import('./useSchedulerStore');
  await store.refreshScheduler();
  vi.mocked(listScheduledTasks).mockResolvedValue([{ ...task, name: '重读结果' }]);
  const error = new Error('合成保存故障');
  const api = operation === 'remove' ? deleteScheduledTask : operation === 'toggle' ? toggleScheduledTask : markTaskRead;
  vi.mocked(api).mockRejectedValueOnce(error);
  const s = store.useScheduler();
  const displayed: TaskReadRun[] = [{ index: 0, id: '', triggered_at: 'old', status: 'succeeded' }];
  const action = operation === 'remove' ? s.remove(task.id) : operation === 'toggle' ? s.toggle(task.id, false) : s.markRead(task.id, displayed);
  await expect(action).rejects.toBe(error);
  expect(store.useScheduler().tasks[0].name).toBe('重读结果');
  expect(listScheduledTasks).toHaveBeenCalledTimes(2);
  expect(api).toHaveBeenCalledTimes(1);
  if (operation === 'markRead') expect(markTaskRead).toHaveBeenCalledWith(task.id, displayed);
});

it('F7 条件更新冲突返回原冲突及最新列表，不自动重试', async () => {
  const store = await import('./useSchedulerStore');
  const error = { message: '任务定义冲突', latest: { ...task, definition_revision: 4 } };
  vi.mocked(updateScheduledTask).mockRejectedValueOnce(error);
  await expect(store.useScheduler().update(task.id, task.name, task.prompt, 'daily', '09:00', 'qq', 'synthetic-user', 3)).rejects.toBe(error);
  expect(updateScheduledTask).toHaveBeenCalledWith(task.id, task.name, task.prompt, 'daily', '09:00', 'qq', 'synthetic-user', 3);
  expect(updateScheduledTask).toHaveBeenCalledTimes(1);
  expect(listScheduledTasks).toHaveBeenCalledTimes(1);
});
