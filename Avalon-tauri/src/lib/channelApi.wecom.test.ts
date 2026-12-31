import { expect, it, vi } from 'vitest';
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
import { invoke } from '@tauri-apps/api/core';
import { getChannelBinding, getWecomStatus, pairChannel, startWecom, stopWecom, unbindChannel } from './channelApi';

it('渠道连接与统一绑定 IPC 使用固定命令且不携带草稿凭据', async () => {
  const binding = { bound: false, owner_id: null, code: 'SYNTHETIC', expires_in: 300 };
  const status = { state: 'running' };
  const calls = [
    [startWecom, 'wecom_start', undefined, []], [stopWecom, 'wecom_stop', undefined, []],
    [getWecomStatus, 'wecom_status', status, []],
    [() => getChannelBinding('wecom'), 'channel_binding', binding, [{ channel: 'wecom' }]],
    [() => pairChannel('wecom'), 'channel_pair', binding, [{ channel: 'wecom' }]],
    [() => unbindChannel('wecom'), 'channel_unbind', undefined, [{ channel: 'wecom' }]],
  ] as const;
  for (const [action, command, result, args] of calls) {
    vi.mocked(invoke).mockReset().mockResolvedValue(result);
    expect(await (action as () => Promise<unknown>)()).toBe(result);
    expect(invoke).toHaveBeenCalledExactlyOnceWith(command, ...args);
  }
});
