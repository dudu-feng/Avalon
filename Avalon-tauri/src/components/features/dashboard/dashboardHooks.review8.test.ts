import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { createHookHarness, deferred, flushHooks } from '../../../test/hookHarness';
import type { ScheduledTask } from '../../../types/scheduler';
import type { HeartSnapshot } from '../../../types/heart';

const hooks = vi.hoisted(() => ({ current: null as unknown as ReturnType<typeof createHookHarness> }));
vi.mock('react', async () => ({ ...await vi.importActual('react'),
  useState: (...args: unknown[]) => (hooks.current.react.useState as Function)(...args),
  useEffect: (...args: unknown[]) => (hooks.current.react.useEffect as Function)(...args),
  useRef: (...args: unknown[]) => (hooks.current.react.useRef as Function)(...args),
  useMemo: (...args: unknown[]) => (hooks.current.react.useMemo as Function)(...args),
  useCallback: (...args: unknown[]) => (hooks.current.react.useCallback as Function)(...args),
}));
vi.mock('../../../lib/chatApi', () => ({ ensureSessionInitialized: vi.fn(), listSessions: vi.fn(), getContextUsage: vi.fn() }));
vi.mock('../../../lib/schedulerApi', () => ({ listScheduledTasks: vi.fn(), onTaskFinished: vi.fn() }));
vi.mock('../../../lib/settingsApi', () => ({ getConfig: vi.fn() }));
vi.mock('../../../lib/usageApi', () => ({ queryDailyUsage: vi.fn() }));
vi.mock('../../../lib/heartApi', () => ({ getHeartState: vi.fn(), onHeartState: vi.fn(), onHeartEvent: vi.fn() }));
import { ensureSessionInitialized, getContextUsage, listSessions } from '../../../lib/chatApi';
import { listScheduledTasks, onTaskFinished } from '../../../lib/schedulerApi';
import { getConfig } from '../../../lib/settingsApi';
import { queryDailyUsage } from '../../../lib/usageApi';
import { getHeartState, onHeartEvent, onHeartState } from '../../../lib/heartApi';
import { useDashboard } from './useDashboard';
import { useHeartState } from './useHeartState';

const task = { id: 'synthetic-task', enabled: true, runs: [] } as unknown as ScheduledTask;
const first = { seq: 2, health: [{ component: 'synthetic-dir', ok: true }] } as HeartSnapshot;
const last = { ...first, seq: 3, health: [{ ...first.health[0], ok: false }] } as HeartSnapshot;
let finish: () => void;
beforeEach(() => {
  vi.resetAllMocks(); hooks.current = createHookHarness();
  vi.spyOn(console, 'error').mockImplementation(() => {});
  vi.mocked(ensureSessionInitialized).mockResolvedValue(undefined);
  vi.mocked(listSessions).mockResolvedValue([{ id: 'synthetic-session' }] as never);
  vi.mocked(getContextUsage).mockResolvedValue({ used_tokens: 7, threshold: 100 } as never);
  vi.mocked(getConfig).mockResolvedValue({ active_model: 'synthetic-model', models: [{ name: 'synthetic-model', modelname: 'synthetic' }] } as never);
  vi.mocked(listScheduledTasks).mockResolvedValue([task]);
  vi.mocked(queryDailyUsage).mockResolvedValue([]);
  vi.mocked(onTaskFinished).mockImplementation(async (cb) => { finish = cb as () => void; return vi.fn<() => void>(); });
  vi.mocked(onHeartState).mockResolvedValue(vi.fn());
  vi.mocked(onHeartEvent).mockResolvedValue(vi.fn());
  vi.mocked(getHeartState).mockResolvedValue(first);
});
afterEach(() => { hooks.current.dispose(); vi.restoreAllMocks(); });
const dashboard = () => hooks.current.render(useDashboard);
const heart = () => hooks.current.render(useHeartState);

it('任务单源失败不丢会话、模型和上下文，并暴露独立错误', async () => {
  vi.mocked(listScheduledTasks).mockRejectedValue(new Error('合成任务文件待恢复'));
  dashboard(); await flushHooks();
  expect(dashboard().runStatus).toMatchObject({ sessionCount: 1, modelCount: 1, contextUsage: { used_tokens: 7 } });
  expect(dashboard().errors.tasks).toContain('合成任务文件待恢复');
  expect(dashboard().errors.config).toBeNull();
  expect(dashboard().loading).toBe(false);
});

it('会话初始化失败只影响上下文，其余来源独立成功', async () => {
  vi.mocked(ensureSessionInitialized).mockRejectedValue(new Error('合成初始化失败'));
  dashboard(); await flushHooks();
  expect(dashboard().runStatus).toMatchObject({ sessionCount: 1, modelCount: 1, totalTaskCount: 1 });
  expect(dashboard().errors.context).toContain('合成初始化失败');
});

it.each(['initial', 'refresh', 'event'] as const)('较旧 %s 任务回包或失败不能覆盖新刷新', async (entry) => {
  const old = deferred<ScheduledTask[]>();
  if (entry === 'initial') vi.mocked(listScheduledTasks).mockReturnValueOnce(old.promise);
  dashboard(); await flushHooks();
  if (entry !== 'initial') {
    vi.mocked(listScheduledTasks).mockReturnValueOnce(old.promise);
    if (entry === 'refresh') dashboard().refresh(); else finish();
    await flushHooks();
  }
  vi.mocked(listScheduledTasks).mockResolvedValue([task, { ...task, id: 'new-task' }]);
  if (entry === 'event') dashboard().refresh(); else finish();
  await flushHooks();
  expect(dashboard().runStatus.totalTaskCount).toBe(2);
  old.resolve([]); await flushHooks();
  expect(dashboard().runStatus.totalTaskCount).toBe(2);
  expect(dashboard().errors.tasks).toBeNull();
});

it('事件已补齐新任务时无需等待被取代的首帧才能退出骨架', async () => {
  const old = deferred<ScheduledTask[]>();
  vi.mocked(listScheduledTasks).mockReturnValueOnce(old.promise);
  dashboard(); await flushHooks();
  expect(dashboard().loading).toBe(true);
  finish(); await flushHooks();
  expect(dashboard().runStatus.totalTaskCount).toBe(1);
  expect(dashboard().loading).toBe(false);
  old.resolve([]); await flushHooks();
  expect(dashboard().runStatus.totalTaskCount).toBe(1);
});

it('刷新失败保留最后成功值，各源错误分别清理，旧失败不回灌', async () => {
  dashboard(); await flushHooks();
  const old = deferred<ScheduledTask[]>();
  vi.mocked(listScheduledTasks).mockReturnValueOnce(old.promise);
  dashboard().refresh(); await flushHooks();
  vi.mocked(listScheduledTasks).mockRejectedValueOnce(new Error('合成任务读取失败'));
  vi.mocked(queryDailyUsage).mockRejectedValueOnce(new Error('合成用量读取失败'));
  dashboard().refresh(); await flushHooks();
  expect(dashboard().runStatus.totalTaskCount).toBe(1);
  expect(dashboard().errors.tasks).toContain('合成任务读取失败');
  expect(dashboard().errors.usage).toContain('合成用量读取失败');
  dashboard().refresh(); await flushHooks();
  old.reject(new Error('迟到合成错误')); await flushHooks();
  expect(dashboard().errors.tasks).toBeNull();
  expect(dashboard().errors.usage).toBeNull();
});

it('仪表盘卸载时迟到事件监听完成立即解绑且不刷新', async () => {
  const late = deferred<() => void>(); const off = vi.fn();
  vi.mocked(onTaskFinished).mockReturnValue(late.promise);
  dashboard(); await flushHooks(); hooks.current.dispose();
  late.resolve(off); await flushHooks();
  expect(off).toHaveBeenCalledTimes(1);
  const count = vi.mocked(listScheduledTasks).mock.calls.length;
  vi.mocked(onTaskFinished).mock.calls[0][0]({} as never); await flushHooks();
  expect(listScheduledTasks).toHaveBeenCalledTimes(count);
});

it('StrictMode重新挂载后旧用量首帧不能解锁新首帧等待', async () => {
  const old = deferred<never[]>(), current = deferred<never[]>();
  vi.mocked(queryDailyUsage).mockReturnValueOnce(old.promise).mockReturnValueOnce(current.promise);
  dashboard(); await flushHooks(); hooks.current.dispose();
  dashboard(); await flushHooks();
  old.resolve([]); await flushHooks();
  expect(dashboard().loading).toBe(true);
  current.resolve([]); await flushHooks();
  expect(dashboard().loading).toBe(false);
});

it('配置和会话各自失败保留上次值，成功来源仍更新', async () => {
  dashboard(); await flushHooks();
  vi.mocked(getConfig).mockRejectedValueOnce(new Error('合成配置读取失败'));
  vi.mocked(listSessions).mockRejectedValueOnce(new Error('合成会话读取失败'));
  vi.mocked(getContextUsage).mockResolvedValueOnce({ used_tokens: 17, threshold: 100 } as never);
  dashboard().refresh(); await flushHooks();
  expect(dashboard().runStatus).toMatchObject({ sessionCount: 1, modelCount: 1, contextUsage: { used_tokens: 17 } });
  expect(dashboard().errors.config).toContain('合成配置读取失败');
  expect(dashboard().errors.sessions).toContain('合成会话读取失败');
  expect(dashboard().errors.context).toBeNull();
});

it('Heart 两个监听完成后才补读，填补注册间隙中的健康变化', async () => {
  const stateReady = deferred<() => void>(); const eventReady = deferred<() => void>();
  vi.mocked(onHeartState).mockReturnValue(stateReady.promise);
  vi.mocked(onHeartEvent).mockReturnValue(eventReady.promise);
  heart(); await flushHooks();
  expect(getHeartState).not.toHaveBeenCalled();
  stateReady.resolve(vi.fn()); await flushHooks();
  expect(getHeartState).not.toHaveBeenCalled();
  vi.mocked(getHeartState).mockResolvedValue(last);
  eventReady.resolve(vi.fn()); await flushHooks();
  expect(getHeartState).toHaveBeenCalledTimes(1);
  expect(heart().snapshot?.health[0].ok).toBe(false);
});

it('Heart 拒绝旧序号、事件缓冲有界并解绑', async () => {
  const read = deferred<HeartSnapshot>();
  vi.mocked(getHeartState).mockReturnValue(read.promise);
  const offState = vi.fn(), offEvent = vi.fn();
  vi.mocked(onHeartState).mockResolvedValue(offState); vi.mocked(onHeartEvent).mockResolvedValue(offEvent);
  heart(); await flushHooks();
  const state = vi.mocked(onHeartState).mock.calls[0][0];
  const event = vi.mocked(onHeartEvent).mock.calls[0][0];
  state(last); read.resolve(first); await flushHooks();
  expect(heart().snapshot?.seq).toBe(3);
  state(first); expect(heart().snapshot?.health[0].ok).toBe(false);
  for (let i = 0; i < 12; i++) event({ seq: 10 + i } as never);
  expect(heart().recentEvents).toHaveLength(6);
  hooks.current.dispose(); expect(offState).toHaveBeenCalledTimes(1); expect(offEvent).toHaveBeenCalledTimes(1);
  state({ ...last, seq: 99 }); expect(heart().snapshot?.seq).toBe(3);
});

it.each(['state', 'event', 'both'])('Heart %s订阅失败仍完成补读并公开失败，不由成功快照清掉', async (failed) => {
  if (failed !== 'event') vi.mocked(onHeartState).mockRejectedValue(new Error('合成监听失败'));
  if (failed !== 'state') vi.mocked(onHeartEvent).mockRejectedValue(new Error('合成监听失败'));
  heart(); await flushHooks();
  expect(getHeartState).toHaveBeenCalledTimes(1);
  expect(heart().snapshot?.seq).toBe(2);
  expect(heart().error).toContain('合成监听失败');
});

it('Heart 卸载后的迟到注册只解绑，不发起首帧读取', async () => {
  const late = deferred<() => void>(); const off = vi.fn();
  vi.mocked(onHeartState).mockReturnValue(late.promise);
  heart(); hooks.current.dispose(); late.resolve(off); await flushHooks();
  expect(off).toHaveBeenCalledTimes(1); expect(getHeartState).not.toHaveBeenCalled();
});
