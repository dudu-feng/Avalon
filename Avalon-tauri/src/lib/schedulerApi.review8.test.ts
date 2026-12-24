import { beforeEach, expect, it, vi } from 'vitest';
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn() }));
import { invoke } from '@tauri-apps/api/core';
import { markTaskRead, updateScheduledTask } from './schedulerApi';
beforeEach(() => vi.clearAllMocks());
it('编辑IPC携带打开版本及显式通知目标', async () => {
  await updateScheduledTask('synthetic-task', '合成任务', '合成输入', 'daily', '09:00', 'none', null, 7);
  expect(invoke).toHaveBeenCalledWith('update_scheduled_task', {
    taskId: 'synthetic-task', name: '合成任务', prompt: '合成输入', scheduleType: 'daily', scheduleValue: '09:00', notifyChannel: 'none', notifyTarget: null, expectedRevision: 7,
  });
});
it('已读IPC只传明确展示边界', async () => {
  const displayedRuns = [{ index: 2, id: 'synthetic-run', triggered_at: 'synthetic', status: 'succeeded' as const }];
  await markTaskRead('synthetic-task', displayedRuns);
  expect(invoke).toHaveBeenCalledWith('mark_task_read', { taskId: 'synthetic-task', displayedRuns });
});
