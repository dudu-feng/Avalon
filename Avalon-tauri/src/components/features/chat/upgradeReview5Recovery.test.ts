import { listen } from '@tauri-apps/api/event';
import { expect, it, vi } from 'vitest';
import * as chatApi from '../../../lib/chatApi';
import { getChatStore, initSessionEvents, send } from './useChatStore';

vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn().mockResolvedValue(() => {}) }));
vi.mock('../../../lib/chatApi');

it('upgrade_review5 其它窗口的恢复广播暂停发送并重新加载', async () => {
  const store = getChatStore();
  store.state = {...store.state, activeId: 'old', initialLoading: false};
  let read!: (value: Awaited<ReturnType<typeof chatApi.getCurrentSession>>) => void;
  vi.mocked(chatApi.getCurrentSession).mockReturnValueOnce(new Promise(r => { read = r; }));
  vi.mocked(chatApi.listSessions).mockResolvedValue([]);
  initSessionEvents();
  const listener = vi.mocked(listen<{maintenance_restore?: boolean}>).mock.calls.find(([name]) => name === 'session-updated');
  if (!listener) throw new Error('Missing session-updated listener');
  listener[1]({event: 'session-updated', id: 0, payload: {maintenance_restore: true}});
  expect(store.state.sessionUncertain).toBe(true);
  expect(store.state.activeId).toBe('');
  await send(store, 'must wait');
  expect(chatApi.chat).not.toHaveBeenCalled();
  await vi.waitFor(() => expect(read).toBeDefined());
  read({id: 'restored', status: 'active', messages: [], compress_round: 0});
  await vi.waitFor(() => expect(store.state.activeId).toBe('restored'));
  expect(store.state.sessionUncertain).toBe(false);
});
