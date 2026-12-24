import { describe, expect, it } from 'vitest';
import { useModelOperations } from './useModelOperations';
import { VECTOR_BACKENDS } from '../constants';
import type { AppConfig } from '../../../types/config';
import type { ConfirmState } from '../types';

function setup() {
  let config = {
    models: [
      { name: 'a', url: 'http://127.0.0.1:1/a', key: 'a', modelname: 'a' },
      { name: 'b', url: 'http://127.0.0.1:1/b', key: 'b', modelname: 'b' },
    ], active_model: 'b', vision: { model: 'b' },
  } as AppConfig;
  let confirm: ConfirmState | null = null;
  const ops = useModelOperations(config, (key, value) => { config = { ...config, [key]: value }; },
    (fn) => { config = fn(config); }, (value) => { confirm = value; });
  return { ops, current: () => config, confirm: () => confirm };
}

describe('模型引用与已实现后端', () => {
  it('改名在同一次变更更新活跃和视觉引用，地址及凭据保持该项', () => {
    const f = setup();
    f.ops.updateModel(1, { ...f.current().models[1], name: 'b2' });
    expect(f.current().active_model).toBe('b2');
    expect(f.current().vision.model).toBe('b2');
    expect(f.current().models[1].url).toBe('http://127.0.0.1:1/b');
    expect(f.current().models[1].key).toBe('b');
  });
  it('删除需确认，并明确更新视觉引用', async () => {
    const f = setup();
    f.ops.removeModel(1);
    expect(f.current().models).toHaveLength(2);
    await f.confirm()?.action();
    expect(f.current().models).toHaveLength(1);
    expect(f.current().active_model).toBe('a');
    expect(f.current().vision.model).toBe('');
  });
  it('下拉框只提供可构建的memory后端', () => {
    expect(VECTOR_BACKENDS.map((item) => item.value)).toEqual(['memory']);
  });
});
