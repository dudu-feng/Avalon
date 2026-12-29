import { expect, it, vi } from 'vitest';
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
import { invoke } from '@tauri-apps/api/core';
import { getWecomBinding, getWecomStatus, pairWecom, startWecom, stopWecom, unbindWecom } from './channelApi';

it('企微六个 IPC 使用固定命令且不携带草稿凭据，保留状态和绑定返回值', async () => {
  const binding = { bound: false, owner_id: null, code: 'SYNTHETIC', expires_in: 300 };
  const status = { state: 'running' };
  const calls = [
    [startWecom, 'wecom_start', undefined], [stopWecom, 'wecom_stop', undefined],
    [getWecomStatus, 'wecom_status', status], [getWecomBinding, 'wecom_binding', binding],
    [pairWecom, 'wecom_pair', binding], [unbindWecom, 'wecom_unbind', undefined],
  ] as const;
  for (const [action, command, result] of calls) {
    vi.mocked(invoke).mockReset().mockResolvedValue(result);
    expect(await action()).toBe(result);
    expect(invoke).toHaveBeenCalledExactlyOnceWith(command);
  }
});
