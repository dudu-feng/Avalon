import { beforeEach, describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { chat } from './chatApi';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
  Channel: class { onmessage?: (event: unknown) => void; },
}));
const ipc = vi.mocked(invoke);
beforeEach(() => ipc.mockReset());

describe('review6 图片接收方确认 IPC', () => {
  it('传递本次接收方身份，保留附件和交付文件', async () => {
    await Reflect.apply(chat, undefined, ['图片', 'run', [{ path: 'fixture.png' }], vi.fn(), ['fixture.png'], ['recipient-a', 'recipient-b']]);
    expect(ipc).toHaveBeenCalledWith('chat', expect.objectContaining({
      attachments: [{ path: 'fixture.png' }], deliveryFiles: ['fixture.png'], imageAcknowledgements: ['recipient-a', 'recipient-b'],
    }));
  });
  it('没有确认时明确传空数组，后端独立判断', async () => {
    await chat('图片', 'run', [{ path: 'fixture.png' }], vi.fn());
    expect(ipc).toHaveBeenCalledWith('chat', expect.objectContaining({ imageAcknowledgements: [] }));
  });
});
