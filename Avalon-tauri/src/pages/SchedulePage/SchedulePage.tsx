// 定时任务页面：任务卡片列表 + 创建表单（Modal）+ 执行历史（Modal）。
//
// 任务不再是独立会话：每次触发以 source=task 的 user 消息写入统一主会话，
// 「历史」从主会话中按 origin.task_id 筛出该任务的轮次回放；
// 新执行经全局事件 task-finished 刷新未读角标，结果按 notify_channel 主动通知。

import { useEffect, useState } from 'react';
import { PageContainer, Badge, Button, Input, Modal, ConfirmDialog } from '../../components/ui';
import { MessageList } from '../../components/features/chat';
import { loadTaskMessages } from '../../components/features/chat/useChatStore';
import { useScheduler, refreshScheduler } from '../../hooks/useSchedulerStore';
import { retryInterruptedTask, reloadScheduledTasks, type ScheduleKind } from '../../lib/schedulerApi';
import type { ChatMessage } from '../../types/chat';
import { notificationSummary } from '../../lib/schedulerStatus';
import type {
  ScheduledTask,
  RunStatus,
  ScheduleType,
  TaskNotifyChannel,
  TaskReadRun,
} from '../../types/scheduler';
import styles from './SchedulePage.module.css';

function operationMessage(error: unknown): string {
  if (error && typeof error === 'object' && 'message' in error) return String(error.message);
  return String(error);
}

const WEEKDAYS = ['周一', '周二', '周三', '周四', '周五', '周六', '周日'];
const RUN_STATUS_LABELS: Record<RunStatus, string> = {
  running: '执行中',
  succeeded: '成功',
  failed: '失败',
  interrupted: '执行中断',
  stopped: '已停止',
};

/** 新建/编辑表单的提交契约（通知目标空串在提交前归一为 null） */
type TaskFormSubmit = (
  name: string,
  prompt: string,
  scheduleType: ScheduleKind,
  value: string,
  notifyChannel: TaskNotifyChannel,
  notifyTarget: string | null,
) => Promise<void>;

/** 触发方式 → 人类可读 */
function humanSchedule(s: ScheduleType): string {
  switch (s.type) {
    case 'once':
      return `一次性 · ${s.at}`;
    case 'daily':
      return `每天 · ${s.time}`;
    case 'weekly':
      return `每周${WEEKDAYS[s.weekday - 1] ?? s.weekday} · ${s.time}`;
  }
}

/** 任务未读执行数 */
function unreadOf(task: ScheduledTask): number {
  return task.runs.filter((r) => !r.read).length;
}

/** 上次执行摘要 */
function lastRunText(task: ScheduledTask): string {
  if (task.runs.length === 0) return '尚未执行';
  const last = task.runs[task.runs.length - 1];
  const base = `${last.triggered_at} · ${RUN_STATUS_LABELS[last.status]}`;
  return `${base} · ${notificationSummary(last)}`;
}

export function SchedulePage() {
  const { tasks, unread, loaded, error, create, remove, toggle, update, markRead } = useScheduler();

  // 表单：creating=新建，editing=编辑某任务（二者互斥）
  const [creating, setCreating] = useState(false);
  const [editing, setEditing] = useState<ScheduledTask | null>(null);

  // 删除确认
  const [confirmDelete, setConfirmDelete] = useState<ScheduledTask | null>(null);
  const [confirmRetry, setConfirmRetry] = useState<ScheduledTask | null>(null);
  const [retryError, setRetryError] = useState('');
  const [operationError, setOperationError] = useState('');

  // 执行历史（内部 TaskHistoryModal 用 useChat 驱动，可继续对话）
  const [viewing, setViewing] = useState<ScheduledTask | null>(null);

  const openCreate = () => {
    setEditing(null);
    setCreating(true);
  };

  const openEdit = (task: ScheduledTask) => {
    setCreating(false);
    setEditing(task);
  };

  const closeForm = () => {
    setCreating(false);
    setEditing(null);
  };

  // 提交：编辑走 update，新建走 create（TaskFormModal 内部处理校验/loading/错误）
  const submitForm: TaskFormSubmit = editing
    ? (name, prompt, scheduleType, value, notifyChannel, notifyTarget) =>
        update(editing.id, name, prompt, scheduleType, value, notifyChannel, notifyTarget, editing.definition_revision ?? 0)
    : (name, prompt, scheduleType, value, notifyChannel, notifyTarget) =>
        create(name, prompt, scheduleType, value, notifyChannel, notifyTarget);

  const viewHistory = (task: ScheduledTask) => {
    setViewing(task);
  };

  const doDelete = async () => {
    if (!confirmDelete) return;
    setOperationError('');
    try {
      await remove(confirmDelete.id);
      setConfirmDelete(null);
    } catch (e) {
      setOperationError(`删除「${confirmDelete.name}」失败：${operationMessage(e)}`);
    }
  };

  const doToggle = async (task: ScheduledTask) => {
    setOperationError('');
    try { await toggle(task.id, !task.enabled); }
    catch (e) { setOperationError(`${task.enabled ? '停用' : '启用'}「${task.name}」失败：${operationMessage(e)}`); }
  };

  const doRetry = async () => {
    if (!confirmRetry) return;
    const task = confirmRetry;
    setConfirmRetry(null);
    setRetryError('');
    try {
      await retryInterruptedTask(task.id, task.runs.length - 1);
    } catch (e) {
      setRetryError(String(e));
    }
  };

  return (
    <PageContainer
      title="定时任务"
      description="把重复的事交给 Avalon，在指定时间自动执行一次对话。"
    >
      {error && <div role="alert">
        <p>{error}</p>
        <p>原有任务文件会保留。请先备份并修复原文件，再重新加载。</p>
        <Button onClick={async () => {
          try { await reloadScheduledTasks(); setRetryError(''); }
          catch (e) { setRetryError(String(e)); }
          await refreshScheduler();
        }}>修复后重新加载</Button>
      </div>}
      <div className={styles.toolbar}>
        <span className={styles.summary}>
          {loaded ? `${tasks.length} 个任务` : '加载中…'}
          {unread > 0 && <Badge variant="filled">{unread} 未读</Badge>}
        </span>
        <Button variant="primary" onClick={openCreate}>
          ＋ 新建任务
        </Button>
      </div>
      {retryError && <p className={styles.error} role="alert">{retryError}</p>}
      {operationError && !confirmDelete && <p className={styles.error} role="alert">{operationError}</p>}

      {loaded && !error && tasks.length === 0 ? (
        <div className={styles.empty}>
          <p className={styles.emptyTitle}>还没有定时任务</p>
          <p className={styles.emptyHint}>点右上角「新建任务」，让 Avalon 按时替你做事。</p>
        </div>
      ) : (
        <div className={styles.grid}>
          {tasks.map((task) => {
            const u = unreadOf(task);
            return (
              <div key={task.id} className={styles.taskCard}>
                <div className={styles.cardHead}>
                  <span className={styles.cardName}>{task.name}</span>
                  <div className={styles.badges}>
                    <Badge variant={task.enabled ? 'filled' : 'muted'}>
                      {task.enabled ? '已启用' : '已停用'}
                    </Badge>
                    {task.source === 'agent' && <Badge variant="outline">agent</Badge>}
                    {u > 0 && <Badge variant="filled">{u}</Badge>}
                  </div>
                </div>
                <p className={styles.cardSchedule}>{humanSchedule(task.schedule)}</p>
                <p className={styles.cardPrompt}>{task.prompt}</p>
                <p className={styles.cardMeta}>{lastRunText(task)}</p>
                {task.runs[task.runs.length - 1]?.status === 'running' && (
                  <p className={styles.formHint}>停用只影响未来排程，当前执行仍会继续。修改通知设置或删除任务会取消尚未发出的本轮通知。</p>
                )}
                <div className={styles.cardActions}>
                  {task.runs[task.runs.length - 1]?.status === 'interrupted' && (
                    <Button variant="secondary" size="sm" onClick={() => setConfirmRetry(task)}>
                      手动重跑
                    </Button>
                  )}
                  <Button variant="secondary" size="sm" onClick={() => viewHistory(task)}>
                    历史
                  </Button>
                  <Button variant="ghost" size="sm" onClick={() => openEdit(task)}>
                    编辑
                  </Button>
                  <Button
                    variant="ghost"
                    size="sm"
                    onClick={() => doToggle(task)}
                  >
                    {task.enabled ? '停用' : '启用'}
                  </Button>
                  <Button variant="danger" size="sm" onClick={() => { setOperationError(''); setConfirmDelete(task); }}>
                    删除
                  </Button>
                </div>
              </div>
            );
          })}
        </div>
      )}

      {/* 新建 / 编辑表单（复用 TaskFormModal） */}
      {(creating || editing) && (
        <TaskFormModal
          key={editing ? editing.id : 'create'}
          title={editing ? '编辑定时任务' : '新建定时任务'}
          initial={editing ?? undefined}
          onSubmit={submitForm}
          onClose={closeForm}
        />
      )}

      {/* 执行历史：从统一主会话中筛出该任务的轮次 */}
      {viewing && (
        <TaskHistoryModal key={viewing.id} task={viewing} markRead={markRead} onClose={() => setViewing(null)} />
      )}

      {/* 删除确认 */}
      <ConfirmDialog
        open={confirmDelete != null}
        title="删除定时任务"
        description={<>
          <p>{`确定删除「${confirmDelete?.name ?? ''}」？将停止后续排程并取消尚未发出的本轮通知；已经开始的执行仍会完成。`}</p>
          {operationError && <p role="alert">{operationError}</p>}
        </>}
        confirmText="删除"
        danger
        onConfirm={doDelete}
        onCancel={() => setConfirmDelete(null)}
      />
      <ConfirmDialog
        open={confirmRetry != null}
        title="重跑中断任务"
        description={`「${confirmRetry?.name ?? ''}」可能已经完成了部分操作。确定按当前任务设置重新执行一次？`}
        confirmText="重跑"
        onConfirm={doRetry}
        onCancel={() => setConfirmRetry(null)}
      />
    </PageContainer>
  );
}

/** 新建/编辑共用的任务表单：initial 为空则新建，否则预填编辑；内部处理校验、loading 与错误显示 */
export function TaskFormModal({
  title,
  initial,
  onSubmit,
  onClose,
}: {
  title: string;
  initial?: ScheduledTask;
  onSubmit: TaskFormSubmit;
  onClose: () => void;
}) {
  const init = initial?.schedule;
  const [name, setName] = useState(initial?.name ?? '');
  const [prompt, setPrompt] = useState(initial?.prompt ?? '');
  const [scheduleType, setScheduleType] = useState<ScheduleKind>(init?.type ?? 'once');
  const [notifyChannel, setNotifyChannel] = useState<TaskNotifyChannel>(
    initial?.notify_channel ?? 'none',
  );
  const [notifyTarget, setNotifyTarget] = useState(initial?.notify_target ?? '');
  const [onceValue, setOnceValue] = useState(
    init && init.type === 'once' ? init.at.replace(' ', 'T') : '',
  );
  const [dailyTime, setDailyTime] = useState(init && init.type === 'daily' ? init.time : '');
  const [weeklyDay, setWeeklyDay] = useState(
    init && init.type === 'weekly' ? String(init.weekday) : '1',
  );
  const [weeklyTime, setWeeklyTime] = useState(
    init && init.type === 'weekly' ? init.time : '',
  );
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState('');
  const [latest, setLatest] = useState<ScheduledTask | null>(null);

  const submit = async () => {
    setError('');
    setLatest(null);
    let value = '';
    if (scheduleType === 'once') {
      value = onceValue.replace('T', ' ');
      if (!onceValue) {
        setError('请选择执行时间');
        return;
      }
    } else if (scheduleType === 'daily') {
      value = dailyTime;
      if (!dailyTime) {
        setError('请选择执行时间');
        return;
      }
    } else {
      value = `${weeklyDay} ${weeklyTime}`;
      if (!weeklyTime) {
        setError('请选择执行时间');
        return;
      }
    }
    if (!name.trim()) {
      setError('请填写任务名称');
      return;
    }
    if (!prompt.trim()) {
      setError('请填写任务内容');
      return;
    }
    setSubmitting(true);
    try {
      await onSubmit(
        name.trim(),
        prompt.trim(),
        scheduleType,
        value,
        notifyChannel,
        notifyTarget.trim() || null,
      );
      onClose();
    } catch (e) {
      setError(operationMessage(e));
      if (e && typeof e === 'object' && 'latest' in e && e.latest) {
        setLatest(e.latest as ScheduledTask);
      }
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Modal
      open
      onClose={onClose}
      title={title}
      width={480}
      footer={
        <>
          <Button variant="secondary" onClick={onClose}>
            取消
          </Button>
          <Button variant="primary" onClick={submit} disabled={submitting}>
            {submitting ? '保存中…' : '保存'}
          </Button>
        </>
      }
    >
      <div className={styles.form}>
        <Input
          label="任务名称"
          value={name}
          placeholder="例如：每日晨报"
          onChange={(e) => setName(e.currentTarget.value)}
        />
        <label className={styles.fieldLabel} htmlFor="task-prompt">
          任务内容
        </label>
        <textarea
          id="task-prompt"
          className={styles.textarea}
          value={prompt}
          rows={4}
          placeholder="描述要做什么，agent 每次触发时按此执行"
          onChange={(e) => setPrompt(e.currentTarget.value)}
        />

        <span className={styles.fieldLabel}>触发方式</span>
        <div className={styles.scheduleTypeRow}>
          {(
            [
              ['once', '一次性'],
              ['daily', '每天'],
              ['weekly', '每周'],
            ] as [ScheduleKind, string][]
          ).map(([k, label]) => (
            <button
              key={k}
              type="button"
              className={[styles.typeChip, scheduleType === k && styles.typeChipActive]
                .filter(Boolean)
                .join(' ')}
              onClick={() => setScheduleType(k)}
            >
              {label}
            </button>
          ))}
        </div>

        <div className={styles.scheduleValueRow}>
          {scheduleType === 'once' && (
            <input
              type="datetime-local"
              step={1}
              className={styles.field}
              value={onceValue}
              onChange={(e) => setOnceValue(e.currentTarget.value)}
            />
          )}
          {scheduleType === 'daily' && (
            <input
              type="time"
              className={styles.field}
              value={dailyTime}
              onChange={(e) => setDailyTime(e.currentTarget.value)}
            />
          )}
          {scheduleType === 'weekly' && (
            <>
              <select
                className={styles.select}
                value={weeklyDay}
                onChange={(e) => setWeeklyDay(e.currentTarget.value)}
              >
                {WEEKDAYS.map((w, i) => (
                  <option key={w} value={String(i + 1)}>
                    {w}
                  </option>
                ))}
              </select>
              <input
                type="time"
                className={styles.field}
                value={weeklyTime}
                onChange={(e) => setWeeklyTime(e.currentTarget.value)}
              />
            </>
          )}
        </div>

        <span className={styles.fieldLabel}>结果通知</span>
        <div className={styles.scheduleValueRow}>
          <select
            className={styles.select}
            value={notifyChannel}
            onChange={(e) => {
              setNotifyChannel(e.currentTarget.value as TaskNotifyChannel);
              setNotifyTarget('');
            }}
          >
            <option value="none">不通知（只写入会话）</option>
            <option value="desktop">桌面通知</option>
            <option value="feishu">飞书</option>
            <option value="qq">QQ</option>
          </select>
          {(notifyChannel === 'feishu' || notifyChannel === 'qq') && (
            <input
              className={styles.field}
              value={notifyTarget}
              placeholder={
                notifyChannel === 'feishu'
                  ? '会话 chat_id 或 open_id，留空发给主人'
                  : '群号（group:群号）或 QQ 号，留空发给主人'
              }
              onChange={(e) => setNotifyTarget(e.currentTarget.value)}
            />
          )}
        </div>
        <p className={styles.formHint}>
          任务结果同时写入统一会话；若任务内容里已自行调用发送工具，这里选「不通知」以免重复。
        </p>

        {error && <p className={styles.error} role="alert">{error}</p>}
        {latest && <div role="alert">
          <p>草稿已保留。请核对最新定义，关闭后重新编辑：</p>
          <p>{latest.name} · {humanSchedule(latest.schedule)} · {latest.enabled ? '已启用' : '已停用'}</p>
          <p>{latest.prompt}</p>
          <p>通知：{latest.notify_channel} · {latest.notify_target || '默认主人'}</p>
        </div>}
      </div>
    </Modal>
  );
}

/** 执行历史模态框：从统一主会话中按 origin.task_id 筛出该任务的轮次回放。
 *  任务内容与模型结论都在主会话时间线里；这里只读，继续对话请回主会话。 */
export function TaskHistoryModal({ task, onClose, markRead }: {
  task: ScheduledTask;
  onClose: () => void;
  markRead: (id: string, displayedRuns: TaskReadRun[]) => Promise<void>;
}) {
  const [messages, setMessages] = useState<ChatMessage[]>([]);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState('');
  const [readError, setReadError] = useState('');
  const [attempt, setAttempt] = useState(0);
  const [historyVersion, setHistoryVersion] = useState(0);
  const [displayedRuns] = useState<TaskReadRun[]>(() => task.runs.flatMap((run, index) =>
    !run.read && run.status !== 'running'
      ? [{ index, id: run.id ?? '', triggered_at: run.triggered_at, status: run.status }] : []));

  useEffect(() => {
    let alive = true;
    setLoading(true);
    setLoadError('');
    loadTaskMessages(task.id)
      .then((msgs) => {
        if (alive) { setMessages(msgs); setHistoryVersion(n => n + 1); }
      })
      .catch((e) => { if (alive) setLoadError(`读取执行历史失败：${operationMessage(e)}`); })
      .finally(() => { if (alive) setLoading(false); });
    return () => { alive = false; };
  }, [task.id, attempt]);

  // 在消息已经提交到视图的 effect 中确认，只携打开时展示范围，不清除后来结果。
  useEffect(() => {
    if (loading || loadError || messages.length === 0 || displayedRuns.length === 0) return;
    let alive = true;
    setReadError('');
    void markRead(task.id, displayedRuns).catch((e) => {
      if (alive) setReadError(`标记已读失败：${operationMessage(e)}`);
    });
    return () => { alive = false; };
  }, [task.id, loading, loadError, messages, displayedRuns, historyVersion]);

  return (
    <Modal open onClose={onClose} title={`执行历史 · ${task.name}`} width={680}>
      <div className={styles.historyView}>
        {!loading && !loadError && messages.length > 0 && displayedRuns.map(run => (
          <p key={`${run.index}-${run.id}`} className={styles.formHint}>
            {run.triggered_at} · {RUN_STATUS_LABELS[run.status]}
          </p>
        ))}
        {loadError ? <div role="alert">
          <p>{loadError}</p>
          <Button onClick={() => setAttempt(n => n + 1)}>重新读取</Button>
        </div> : !loading && messages.length === 0 ? (
          <p className={styles.formHint}>
            当前主会话未找到该任务的未压缩消息。任务可能尚未执行、记录已归档或已切换主会话，请在主会话核对；未读标记保留。
          </p>
        ) : (
          <MessageList messages={messages} loading={loading} resetKey={task.id} />
        )}
        {readError && <div role="alert">
          <p>{readError}</p>
          <Button onClick={() => setAttempt(n => n + 1)}>重新读取</Button>
        </div>}
      </div>
    </Modal>
  );
}
