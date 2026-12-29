// 数据维护命令封装。
//
// 体检/计划/执行/历史都走语义化函数；执行进度经 Channel 推送。

import { Channel, invoke } from '@tauri-apps/api/core';
import type {
  MaintenanceBackup,
  MaintenanceAction,
  MaintenancePlan,
  MaintenanceProgress,
  MaintenanceReport,
  MaintenanceRunRecord,
} from '../types/maintenance';

/** 预览将要处理的数据量、备份与空闲要求 */
export async function planMaintenance(
  action: MaintenanceAction,
): Promise<MaintenancePlan> {
  return invoke<MaintenancePlan>('maintenance_plan', { actionIds: [action] });
}

/** 独占执行维护操作；onEvent 接收逐步骤进度 */
export async function runMaintenance(
  action: MaintenanceAction,
  onEvent: (p: MaintenanceProgress) => void,
): Promise<MaintenanceReport> {
  const channel = new Channel<MaintenanceProgress>();
  channel.onmessage = onEvent;
  return invoke<MaintenanceReport>('run_maintenance', {
    request: { action_ids: [action] },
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

/** 列出供查阅的原件备份 */
export async function getMaintenanceBackups(): Promise<MaintenanceBackup[]> {
  return invoke<MaintenanceBackup[]>('maintenance_backups');
}
