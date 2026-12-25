// 仅响应用户操作。切换设置标签时保留正在执行的任务和结果。
import { useCallback, useRef, useState } from 'react';
import {
  cancelMaintenance, getMaintenanceBackups, getMaintenanceHistory,
  planMaintenance, restoreMaintenanceBackup, runMaintenance,
} from '../../../lib/maintenanceApi';
import {
  STRUCTURE, VECTOR, type MaintenanceAction, type MaintenanceBackup,
  type MaintenancePlan, type MaintenanceProgress, type MaintenanceRunRecord,
} from '../../../types/maintenance';
import { getChatStore } from '../../../components/features/chat/useChatStore';
import { restoreWithSessionRefresh } from '../../../components/features/chat/store/lifecycle';
import type { ConfirmState } from '../types';

interface Result {
  action: MaintenanceAction;
  message: string;
  errors?: string[];
}

export function useMaintenance(requestConfirm: (state: ConfirmState) => void) {
  const [check, setCheck] = useState<MaintenancePlan | null>(null);
  const [result, setResult] = useState<Result | null>(null);
  const [busy, setBusy] = useState<MaintenanceAction | null>(null);
  const [progress, setProgress] = useState<MaintenanceProgress | null>(null);
  const [executing, setExecuting] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const [backups, setBackups] = useState<MaintenanceBackup[]>([]);
  const [runs, setRuns] = useState<MaintenanceRunRecord[]>([]);
  const [historyError, setHistoryError] = useState('');
  const [loadingHistory, setLoadingHistory] = useState(false);
  const historyOpen = useRef(false);
  const historyVersion = useRef(0);

  const loadHistory = useCallback(async (open: boolean) => {
    historyOpen.current = open;
    const version = ++historyVersion.current;
    setLoadingHistory(open);
    if (!open) return;
    setHistoryError('');
    try {
      const [files, records] = await Promise.all([getMaintenanceBackups(), getMaintenanceHistory()]);
      if (version !== historyVersion.current) return;
      setBackups(files);
      setRuns(records);
    } catch (e) {
      if (version === historyVersion.current) setHistoryError(`读取备份和记录失败。${String(e)}`);
    } finally {
      if (version === historyVersion.current) setLoadingHistory(false);
    }
  }, []);

  async function execute(action: MaintenanceAction, restoreId?: string) {
    setBusy(action);
    setExecuting(true);
    setResult(null);
    if (action === STRUCTURE) setCheck(null);
    try {
      if (restoreId) {
        const restored = await restoreWithSessionRefresh(getChatStore(), () => restoreMaintenanceBackup(restoreId));
        setResult({ action, errors: restored.errors, message: restored.errors.length
          ? `恢复未完成。已恢复 ${restored.files} 个文件。`
          : `已恢复 ${restored.files} 个文件。可按需重建向量记忆库。` });
        return;
      }
      const run = () => runMaintenance(action, setProgress);
      const report = action === STRUCTURE ? await restoreWithSessionRefresh(getChatStore(), run) : await run();
      const step = report.steps[0];
      const count = step.changed;
      const message = {
        ok: action === VECTOR ? `已将 ${count} 条会话记忆重新向量化并入库。`
          : count ? `已转换 ${count} 项。原件已备份，可按需重建向量记忆库。` : '会话结构没有变化，无需重构。',
        cancelled: `已取消，已完成的 ${count} 项变更保留。`,
        failed: action === VECTOR ? '向量重建失败，请查看原因。' : '会话结构重构失败，请查看原因。',
        partial: `已完成 ${count} 项变更，其余项目未能完成。`,
      }[report.status];
      setResult({ action, message, errors: step.errors });
    } catch (e) {
      setResult({ action, message: '操作未完成。', errors: [String(e)] });
    } finally {
      setBusy(null);
      setExecuting(false);
      setProgress(null);
      setCancelling(false);
      if (historyOpen.current) void loadHistory(true);
    }
  }

  async function prepare(action: MaintenanceAction, checkOnly = false) {
    if (busy) return;
    setBusy(action);
    setResult(null);
    if (action === STRUCTURE) setCheck(null);
    try {
      const plan = await planMaintenance(action);
      if (action === STRUCTURE) {
        setCheck(plan);
        if (checkOnly || !plan.can_run || !plan.will_backup) return;
      } else if (!plan.can_run) {
        setResult({ action, message: '暂时无法重建向量记忆库。', errors: plan.notes });
        return;
      }
      const structure = action === STRUCTURE;
      requestConfirm({
        title: structure ? '重构会话结构' : '重建向量记忆库',
        description: (structure
          ? `${plan.notes.join(' ')}。将先备份需要改写的文件，保留原始消息和无法无损转换的内容。`
          : `${plan.items ? '将从当前及归档会话重新生成向量，成功后替换原索引。' : '没有可向量化的记忆，继续将用空索引替换原索引。'}聊天记录保持不变。${plan.notes.join(' ')}`)
          + ' 请在对话和排队消息结束后执行。',
        confirmText: structure ? '备份并重构' : '确认重建',
        danger: structure,
        action: () => void execute(action),
      });
    } catch (e) {
      setResult({ action, message: '检查未完成。', errors: [String(e)] });
    } finally {
      setBusy(null);
    }
  }

  function restoreBackup(id: string) {
    if (busy) return;
    requestConfirm({
      title: '恢复会话备份',
      description: `将用备份 ${id} 覆盖对应文件，并先另存当前版本。旧渠道会话会恢复为独立归档。会话身份、压缩轮次或原始记录不匹配时会中止。`,
      confirmText: '确认恢复', danger: true,
      action: () => void execute(STRUCTURE, id),
    });
  }

  async function cancelRun() {
    if (!busy || cancelling) return;
    setCancelling(true);
    try {
      if (!(await cancelMaintenance())) setCancelling(false);
    } catch (e) {
      setCancelling(false);
      setResult({ action: busy, message: '未能取消任务。', errors: [String(e)] });
    }
  }

  return { check, result, busy, progress, executing, cancelling, backups, runs, historyError,
    loadingHistory, loadHistory, prepare, restoreBackup, cancelRun };
}
