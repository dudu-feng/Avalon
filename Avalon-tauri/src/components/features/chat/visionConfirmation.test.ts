import { describe, expect, it } from 'vitest';
import { confirmImagePlan, missingImageRecipients, readImageAcknowledgements } from './visionConfirmation';
import type { ImageSendPlan } from './visionConfirmation';

function storage(fail = false): Storage {
  const values = new Map<string, string>();
  return {
    get length() { return values.size; },
    key: (index) => [...values.keys()][index] ?? null,
    clear: () => values.clear(), removeItem: (key) => { values.delete(key); },
    getItem: (key) => { if (fail) throw Error('disabled'); return values.get(key) ?? null; },
    setItem: (key, value) => { if (fail) throw Error('disabled'); values.set(key, value); },
  };
}
function plan(ids: string[], required = true): ImageSendPlan {
  return { confirm_before_send: required, recipients: ids.map((id) => ({ id, name: '相同名称', model: 'model', service: 'https://example.test' })) };
}

describe('review6 桌面图片确认', () => {
  it('双接收方必须全部确认，旧名称记录不能替代接收方身份', () => {
    const s = storage(); s.setItem('avalon.vision.acknowledged_models', '["相同名称"]');
    expect(missingImageRecipients(plan(['a', 'b']), s).map((r) => r.id)).toEqual(['a', 'b']);
    confirmImagePlan(plan(['a']), plan(['a']), s);
    expect(missingImageRecipients(plan(['a', 'b']), s).map((r) => r.id)).toEqual(['b']);
    expect(confirmImagePlan(plan(['a', 'b']), plan(['a', 'b']), s)).toEqual({ ready: true, acknowledgements: ['a', 'b'] });
    expect(missingImageRecipients(plan(['a', 'b']), s)).toEqual([]);
  });
  it('弹窗期间同名服务地址或模型身份变化，拒绝旧确认且不记住新目标', () => {
    const s = storage();
    expect(confirmImagePlan(plan(['old']), plan(['new']), s)).toEqual({ ready: false, acknowledgements: [] });
    expect(readImageAcknowledgements(s)).toEqual([]);
  });
  it('取消保持没有确认；重复打开仍需同意，关闭确认和无接收方正常发送', () => {
    const s = storage(); expect(missingImageRecipients(plan(['a']), s)).toHaveLength(1);
    expect(missingImageRecipients(plan(['a']), s)).toHaveLength(1);
    expect(confirmImagePlan(plan(['old']), plan(['new'], false), s)).toEqual({ ready: true, acknowledgements: [] });
    expect(missingImageRecipients(plan([]), s)).toEqual([]);
  });
  it('存储不可用时本次明确确认可发送，下次仍需确认', () => {
    const s = storage(true);
    expect(confirmImagePlan(plan(['a']), plan(['a']), s)).toEqual({ ready: true, acknowledgements: ['a'] });
    expect(missingImageRecipients(plan(['a']), s)).toHaveLength(1);
  });
});
