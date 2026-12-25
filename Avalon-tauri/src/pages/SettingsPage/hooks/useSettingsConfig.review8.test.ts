import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { createHookHarness, deferred, flushHooks } from '../../../test/hookHarness';

const hooks = vi.hoisted(() => ({ current: null as unknown as ReturnType<typeof createHookHarness> }));
vi.mock('react', () => ({
  useState: (...args: unknown[]) => (hooks.current.react.useState as Function)(...args),
  useEffect: (...args: unknown[]) => (hooks.current.react.useEffect as Function)(...args),
  useRef: (...args: unknown[]) => (hooks.current.react.useRef as Function)(...args),
  useCallback: (...args: unknown[]) => (hooks.current.react.useCallback as Function)(...args),
}));
vi.mock('../../../lib/settingsApi', () => ({ getConfig: vi.fn(), saveConfig: vi.fn() }));
import { getConfig, saveConfig } from '../../../lib/settingsApi';
import { useSettingsConfig } from './useSettingsConfig';
const render = () => hooks.current.render(useSettingsConfig);

beforeEach(() => {
  vi.resetAllMocks(); hooks.current = createHookHarness();
  vi.mocked(getConfig).mockResolvedValue({ llm: { timeout_secs: 120 } } as never);
  vi.mocked(saveConfig).mockResolvedValue([]);
});
afterEach(() => hooks.current.dispose());

it('当前版本保存成功清脏，连续保存只提交一次', async () => {
  render(); await flushHooks();
  render().update('llm', { timeout_secs: 130 } as never);
  const pending = deferred<string[]>(); vi.mocked(saveConfig).mockReturnValue(pending.promise);
  const save = render().handleSave();
  void render().handleSave();
  expect(saveConfig).toHaveBeenCalledTimes(1);
  pending.resolve([]); await save;
  expect(render()).toMatchObject({ dirty: false, saved: true, saving: false });
});

it.each(['success', 'failure'] as const)('提交140后编辑150，旧%s回执保留150未保存状态', async (result) => {
  render(); await flushHooks();
  render().update('llm', { timeout_secs: 140 } as never);
  const pending = deferred<string[]>(); vi.mocked(saveConfig).mockReturnValueOnce(pending.promise);
  const save = render().handleSave();
  render().update('llm', { timeout_secs: 150 } as never);
  expect(vi.mocked(saveConfig).mock.calls[0][0].llm.timeout_secs).toBe(140);
  if (result === 'success') pending.resolve([]); else pending.reject(new Error('合成拒写'));
  await save;
  expect(render()).toMatchObject({ config: { llm: { timeout_secs: 150 } }, dirty: true, saved: false, saving: false });
  await render().handleSave();
  expect(vi.mocked(saveConfig).mock.calls[1][0].llm.timeout_secs).toBe(150);
  expect(render()).toMatchObject({ dirty: false, saved: true });
});

it('恢复替换已加载配置后，旧保存回执不能将恢复版本标为已保存', async () => {
  render(); await flushHooks();
  render().update('llm', { timeout_secs: 140 } as never);
  const pending = deferred<string[]>(); vi.mocked(saveConfig).mockReturnValueOnce(pending.promise);
  const save = render().handleSave();
  expect(render().replaceLoaded).toBeTypeOf('function');
  render().replaceLoaded({ llm: { timeout_secs: 150 } } as never);
  expect(render()).toMatchObject({ config: { llm: { timeout_secs: 150 } }, dirty: false, saved: false });
  pending.resolve([]); await save;
  expect(render()).toMatchObject({ config: { llm: { timeout_secs: 150 } }, dirty: false, saved: false });
  render().update('llm', { timeout_secs: 160 } as never);
  await render().handleSave();
  expect(vi.mocked(saveConfig).mock.calls[1][0].llm.timeout_secs).toBe(160);
  expect(render()).toMatchObject({ dirty: false, saved: true });
});

it('mutate也推进编辑版本，失败回执保留错误且允许重试', async () => {
  render(); await flushHooks();
  render().update('llm', { timeout_secs: 140 } as never);
  const pending = deferred<string[]>(); vi.mocked(saveConfig).mockReturnValueOnce(pending.promise);
  const save = render().handleSave();
  render().mutate((c) => ({ ...c, llm: { ...c.llm, timeout_secs: 150 } }));
  pending.reject(new Error('合成保存失败')); await save;
  expect(render().warnings.join(' ')).toContain('合成保存失败');
  expect(render()).toMatchObject({ dirty: true, saved: false, saving: false });
});

it('保存冲突同步恢复状态，重新读取期间的编辑保留为草稿', async () => {
  render(); await flushHooks();
  render().update('llm', { timeout_secs: 140 } as never);
  vi.mocked(saveConfig).mockRejectedValueOnce('冲突');
  vi.mocked(getConfig).mockResolvedValueOnce({ runtime_status: { recovery_required: true } } as never);
  await render().handleSave();
  expect(render().config?.runtime_status?.recovery_required).toBe(true);
  expect(render().config?.llm.timeout_secs).toBe(140);
  const pending = deferred<never>();
  const reload = render().reload(() => pending.promise);
  render().update('llm', { timeout_secs: 150 } as never);
  pending.resolve({ llm: { timeout_secs: 130 }, runtime_status: { isolated_boot: true } } as never);
  await reload;
  expect(render()).toMatchObject({ dirty: true, config: { llm: { timeout_secs: 150 }, runtime_status: { isolated_boot: true } } });
});
