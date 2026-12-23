// 数据运维控制台：体检加载、计划预览、确认与执行进度。

import { useCallback, useEffect, useState } from 'react';
import {
  cancelMaintenance,
  getMaintenanceBackups,
  getMaintenanceOverview,
  planMaintenance,
  restoreMaintenanceBackup,
  runMaintenance,
} from '../../../lib/maintenanceApi';
import type {
  MaintenanceBackup,
  MaintenanceOverview,
  MaintenancePlan,
  MaintenanceProgress,
  MaintenanceReport,
} from '../../../types/maintenance';
import type { ConfirmState } from '../types';
import { getChatStore } from '../../../components/features/chat/useChatStore';
import { restoreWithSessionRefresh } from '../../../components/features/chat/store/lifecycle';

function errorText(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

export function useMaintenance(requestConfirm: (state: ConfirmState) => void) {
  const [overview, setOverview] = useState<MaintenanceOverview | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [planning, setPlanning] = useState(false);
  const [running, setRunning] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const [restoring, setRestoring] = useState(false);
  const [progress, setProgress] = useState<MaintenanceProgress | null>(null);
  const [report, setReport] = useState<MaintenanceReport | null>(null);
  const [backups, setBackups] = useState<MaintenanceBackup[]>([]);
  const [notice, setNotice] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    setLoading(true);
    try {
      const next = await getMaintenanceOverview();
      setOverview(next);
      setError(null);
    } catch (e) {
      setError(`体检失败: ${errorText(e)}`);
    } finally {
      setLoading(false);
    }
  }, []);

  const refreshBackups = useCallback(async () => {
    try {
      setBackups(await getMaintenanceBackups());
    } catch (e) {
      setError(`读取备份目录失败: ${errorText(e)}`);
    }
  }, []);

  useEffect(() => {
    void refresh();
    void refreshBackups();
  }, [refresh, refreshBackups]);

  /** 先取计划，再把数据量、空闲要求放进确认框 */
  async function previewAndRun(
    actionIds: string[],
    title: string,
    backup?: boolean,
  ) {
    if (running || planning) return;
    setError(null);
    setReport(null);
    setPlanning(true);
    try {
      const plan = await planMaintenance(actionIds, backup);
      requestConfirm({
        title,
        description: describePlan(plan, overview, actionIds),
        confirmText: plan.will_backup ? '备份并执行' : '执行',
        danger: hasRewrite(actionIds, overview),
        action: () => {
          void execute(actionIds, backup ?? null);
        },
      });
    } catch (e) {
      setError(`生成计划失败: ${errorText(e)}`);
    } finally {
      setPlanning(false);
    }
  }

  async function execute(actionIds: string[], backup: boolean | null) {
    setRunning(true);
    setCancelling(false);
    setProgress(null);
    setReport(null);
    setError(null);
    try {
      const result = await runMaintenance(actionIds, backup, setProgress);
      setReport(result);
      await Promise.all([refresh(), refreshBackups()]);
    } catch (e) {
      setError(`执行失败: ${errorText(e)}`);
    } finally {
      setRunning(false);
      setProgress(null);
    }
  }

  async function cancelRun() {
    if (!running || cancelling) return;
    setCancelling(true);
    try {
      if (!(await cancelMaintenance())) {
        setError('当前没有可取消的维护任务');
      }
    } catch (e) {
      setError(`取消失败: ${errorText(e)}`);
    } finally {
      setCancelling(false);
    }
  }

  function restoreBackup(runId: string) {
    if (running || planning || restoring) return;
    requestConfirm({
      title: `从备份 ${runId} 恢复`,
      description:
        '恢复会覆盖对应会话的备份文件，并先保存当前版本。当前会话身份、压缩轮次或原始记录不匹配时会中止；执行期间暂停会话操作，结束后重新读取会话。',
      confirmText: '确认恢复',
      danger: true,
      action: () => {
        void executeRestore(runId);
      },
    });
  }

  async function executeRestore(runId: string) {
    setRestoring(true);
    setNotice(null);
    setError(null);
    try {
      const result = await restoreWithSessionRefresh(getChatStore(), () => restoreMaintenanceBackup(runId));
      const failed =
        result.errors.length > 0 ? `，${result.errors.length} 个文件失败` : '';
      const safety = result.safety_backup
        ? `；恢复前版本已保存到 ${result.safety_backup}`
        : '';
      setNotice(`已从 ${runId} 恢复 ${result.files} 个文件${failed}${safety}`);
      await Promise.all([refresh(), refreshBackups()]);
    } catch (e) {
      setError(`恢复失败: ${errorText(e)}`);
    } finally {
      setRestoring(false);
    }
  }

  return {
    overview,
    loading,
    error,
    planning,
    running,
    cancelling,
    restoring,
    progress,
    report,
    backups,
    notice,
    refresh,
    previewAndRun,
    cancelRun,
    restoreBackup,
    clearError: () => setError(null),
    clearNotice: () => setNotice(null),
  };
}

function describePlan(
  plan: MaintenancePlan,
  overview: MaintenanceOverview | null,
  actionIds: string[],
): string {
  const labels = actionIds.map((id) => findItemLabel(overview, id) ?? id);
  const lines = [`将执行：${labels.join('、')}`];
  if (plan.notes.length > 0) lines.push(plan.notes.join('；'));
  if (plan.requirements.length > 0) lines.push(plan.requirements.join('；'));
  if (plan.will_backup) {
    if (plan.backup_bytes > 0) {
      lines.push(`备份空间上限约 ${formatBytes(plan.backup_bytes)}`);
    }
    lines.push('执行前会备份将被改写的文件，失败时可按备份人工恢复');
  }
  if (hasDestructive(actionIds, overview)) {
    lines.push(
      '紧凑化会按 v2 字段上限裁剪旧块摘要，可能丢失部分细节；原始转录不受影响，可通过 read_memory_chunk 找回',
    );
  }
  return `${lines.join('；')}。`;
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) {
    return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  }
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

function findItemLabel(overview: MaintenanceOverview | null, id: string): string | null {
  const item = overview?.domains
    .flatMap((domain) => domain.items)
    .find((entry) => entry.id === id);
  return item?.label ?? null;
}

function hasRewrite(actionIds: string[], overview: MaintenanceOverview | null): boolean {
  if (!overview) return false;
  const items = overview.domains.flatMap((domain) => domain.items);
  return actionIds.some((id) => {
    const item = items.find((entry) => entry.id === id);
    return item != null && item.risk !== 'safe';
  });
}

function hasDestructive(actionIds: string[], overview: MaintenanceOverview | null): boolean {
  if (!overview) return false;
  const items = overview.domains.flatMap((domain) => domain.items);
  return actionIds.some((id) => {
    const item = items.find((entry) => entry.id === id);
    return item?.risk === 'destructive';
  });
}
