// 数据运维控制台命令封装。
//
// 体检/计划/执行/历史都走语义化函数；执行进度经 Channel 推送。

import { Channel, invoke } from '@tauri-apps/api/core';
import type {
  MaintenanceBackup,
  MaintenanceOverview,
  MaintenancePlan,
  MaintenanceProgress,
  MaintenanceReport,
  MaintenanceRestoreReport,
  MaintenanceRunRecord,
} from '../types/maintenance';

/** 扫描配置、会话、向量与文件域，返回体检结果 */
export async function getMaintenanceOverview(): Promise<MaintenanceOverview> {
  return invoke<MaintenanceOverview>('maintenance_overview');
}

/** 预览将要处理的数据量、备份与空闲要求 */
export async function planMaintenance(
  actionIds: string[],
  backup?: boolean,
): Promise<MaintenancePlan> {
  return invoke<MaintenancePlan>('maintenance_plan', { actionIds, backup });
}

/** 独占执行维护操作；onEvent 接收逐步骤进度 */
export async function runMaintenance(
  actionIds: string[],
  backup: boolean | null,
  onEvent: (p: MaintenanceProgress) => void,
): Promise<MaintenanceReport> {
  const channel = new Channel<MaintenanceProgress>();
  channel.onmessage = onEvent;
  return invoke<MaintenanceReport>('run_maintenance', {
    request: { action_ids: actionIds, backup },
    onEvent: channel,
  });
}

/** 读取运行记录（新的在前） */
export async function getMaintenanceHistory(limit?: number): Promise<MaintenanceRunRecord[]> {
  return invoke<MaintenanceRunRecord[]>('maintenance_history', { limit });
}

/** 请求取消当前维护运行；返回 false 表示当前没有运行中的任务 */
export async function cancelMaintenance(): Promise<boolean> {
  return invoke<boolean>('cancel_maintenance');
}

/** 列出可恢复的备份 */
export async function getMaintenanceBackups(): Promise<MaintenanceBackup[]> {
  return invoke<MaintenanceBackup[]>('maintenance_backups');
}

/** 从指定运行备份恢复（覆盖前会生成安全备份） */
export async function restoreMaintenanceBackup(
  runId: string,
): Promise<MaintenanceRestoreReport> {
  return invoke<MaintenanceRestoreReport>('restore_maintenance_backup', { runId });
}
