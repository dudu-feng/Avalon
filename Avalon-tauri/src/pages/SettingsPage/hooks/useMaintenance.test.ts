import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { createHookHarness, deferred, flushHooks } from '../../../test/hookHarness';
import { CONTACTS, STRUCTURE, VECTOR, type MaintenanceBackup, type MaintenancePlan } from '../../../types/maintenance';
import type { ConfirmState } from '../types';

const hooks = vi.hoisted(() => ({ current: null as unknown as ReturnType<typeof createHookHarness> }));
vi.mock('react', () => ({
  useState: (...args: unknown[]) => (hooks.current.react.useState as Function)(...args),
  useRef: (...args: unknown[]) => (hooks.current.react.useRef as Function)(...args),
  useCallback: (...args: unknown[]) => (hooks.current.react.useCallback as Function)(...args),
}));
vi.mock('../../../lib/maintenanceApi', () => ({
  getMaintenanceHistory: vi.fn(), getMaintenanceBackups: vi.fn(), planMaintenance: vi.fn(),
  runMaintenance: vi.fn(), cancelMaintenance: vi.fn(),
}));
vi.mock('../../../components/features/chat/useChatStore', () => ({ getChatStore: () => ({}) }));
vi.mock('../../../components/features/chat/store/lifecycle', () => ({
  restoreWithSessionRefresh: vi.fn((_store, operation) => operation()),
}));
import * as api from '../../../lib/maintenanceApi';
import { restoreWithSessionRefresh } from '../../../components/features/chat/store/lifecycle';
import { useMaintenance } from './useMaintenance';

const confirm = vi.fn<(state: ConfirmState) => void>();
const render = () => hooks.current.render(() => useMaintenance(confirm));
beforeEach(() => {
  vi.clearAllMocks();
  hooks.current = createHookHarness();
  vi.mocked(api.planMaintenance).mockResolvedValue({ can_run: true, will_backup: true, items: 2, notes: [] } as unknown as MaintenancePlan);
  vi.mocked(api.runMaintenance).mockResolvedValue({ status: 'ok', steps: [{ changed: 2, errors: [] }] } as never);
  vi.mocked(api.getMaintenanceHistory).mockResolvedValue([]);
});
afterEach(() => hooks.current.dispose());

it('进入设置不检查也不读取备份，手动检查不弹窗、不执行', async () => {
  render(); await flushHooks();
  expect(api.planMaintenance).not.toHaveBeenCalled();
  await render().prepare(STRUCTURE, true);
  expect(api.planMaintenance).toHaveBeenCalledExactlyOnceWith(STRUCTURE);
  expect(render().check?.items).toBe(2);
  expect(api.getMaintenanceHistory).not.toHaveBeenCalled();
  expect(api.getMaintenanceBackups).not.toHaveBeenCalled();
  expect(api.runMaintenance).not.toHaveBeenCalled();
  expect(confirm).not.toHaveBeenCalled();
});

it.each([STRUCTURE, VECTOR, CONTACTS] as const)('确认后只执行一次所选操作 %s', async action => {
  await render().prepare(action);
  expect(api.runMaintenance).not.toHaveBeenCalled();
  confirm.mock.calls[0][0].action(); await flushHooks();
  expect(api.runMaintenance).toHaveBeenCalledExactlyOnceWith(action, expect.any(Function));
  expect(restoreWithSessionRefresh).toHaveBeenCalledTimes(action === STRUCTURE ? 1 : 0);
  expect(api.getMaintenanceBackups).not.toHaveBeenCalled();
  expect(render().busy).toBeNull();
});

it('通讯录结构检查只读取计划，不直接执行且不刷新会话', async () => {
  await render().prepare(CONTACTS, true);
  expect(api.planMaintenance).toHaveBeenCalledExactlyOnceWith(CONTACTS);
  expect(render().check?.items).toBe(2);
  expect(confirm).not.toHaveBeenCalled();
  expect(api.runMaintenance).not.toHaveBeenCalled();
  expect(restoreWithSessionRefresh).not.toHaveBeenCalled();
});

it('确认转换通讯录后提示原件留档且不提供恢复', async () => {
  vi.mocked(api.runMaintenance).mockResolvedValue({ status: 'ok', steps: [{ changed: 1, errors: [] }] } as never);
  await render().prepare(CONTACTS);
  expect(confirm.mock.calls[0][0].title).toBe('转换通讯录结构');
  expect(confirm.mock.calls[0][0].description).toContain('备份只用于留档查阅，不提供恢复操作');
  confirm.mock.calls[0][0].action(); await flushHooks();
  expect(restoreWithSessionRefresh).not.toHaveBeenCalled();
  expect(render().result?.message).toContain('原件已备份留档');
  expect(render().result?.message).not.toMatch(/恢复|1 条记录/);
});

it('结构无变化或向量来源缺失时不进入执行确认', async () => {
  vi.mocked(api.planMaintenance).mockResolvedValue({ can_run: false, will_backup: false, items: 0, notes: ['缺少来源'] } as never);
  await render().prepare(STRUCTURE);
  await render().prepare(VECTOR);
  expect(confirm).not.toHaveBeenCalled();
  expect(render().result?.errors).toEqual(['缺少来源']);
});

it('会话原件可查阅，不显示旧结构恢复记录或提供恢复操作', async () => {
  vi.mocked(api.getMaintenanceBackups).mockResolvedValueOnce([{ run_id: 'original' } as MaintenanceBackup]);
  vi.mocked(api.getMaintenanceHistory).mockResolvedValueOnce([
    { steps: ['maintenance.restore'] }, { steps: [STRUCTURE] }, { steps: [VECTOR] },
  ] as never);
  await render().loadHistory(true);
  expect(render().runs.map(run => run.steps)).toEqual([[STRUCTURE], [VECTOR]]);
  expect(render().backups[0].run_id).toBe('original');
  expect(render()).not.toHaveProperty('restoreBackup');
});

it('展开记录才读取，收起后丢弃旧请求', async () => {
  const pending = deferred<MaintenanceBackup[]>();
  vi.mocked(api.getMaintenanceBackups).mockReturnValueOnce(pending.promise);
  const loading = render().loadHistory(true);
  await render().loadHistory(false);
  pending.resolve([{ run_id: 'old' } as MaintenanceBackup]); await loading;
  expect(api.getMaintenanceHistory).toHaveBeenCalledTimes(1);
  expect(render().backups).toEqual([]);
});
