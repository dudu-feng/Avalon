import { beforeEach, describe, expect, it, vi } from 'vitest';
import * as api from '../../../lib/chatApi';
import { createStore, send } from './useChatStore';
vi.mock('../../../lib/chatApi');
vi.mock('../../../lib/streamPerf', async (original) => ({ ...await original<typeof import('../../../lib/streamPerf')>(), streamPerfEnabled: false }));
beforeEach(() => vi.clearAllMocks());
describe('review6 图片发送收尾', () => {
  it('计划过期被后端拒绝时返回失败，供输入框保留文字和附件', async () => {
    vi.mocked(api.chat).mockRejectedValueOnce(new Error('图片接收方已变化，请重新确认'));
    const store = createStore();
    expect(await Reflect.apply(send, undefined, [store, '保留输入', [{ path: 'fixture.png' }], [], ['old-recipient']])).toBe(false);
    expect(store.state.isBusy).toBe(false);
    expect(api.chat).toHaveBeenCalledWith('保留输入', expect.any(String), [{ path: 'fixture.png' }], expect.any(Function), [], ['old-recipient'], '');
  });
  it('忙碌时返回失败且不调用后端', async () => {
    const store = createStore();store.state = { ...store.state, isBusy: true };
    expect(await send(store, '保留输入')).toBe(false);
    expect(api.chat).not.toHaveBeenCalled();
  });
});
