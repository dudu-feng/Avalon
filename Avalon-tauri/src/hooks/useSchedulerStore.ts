// 定时任务状态 store：任务列表 + 未读角标，模块级单例（useSyncExternalStore）。
//
// 监听全局事件 task-finished，任务完成后自动刷新列表与角标。
// initScheduler 按事件幂等，挂载时只重试失败的订阅。

import { useEffect, useSyncExternalStore } from 'react';
import type { ScheduledTask, TaskNotifyChannel, TaskReadRun } from '../types/scheduler';
import {
  createScheduledTask,
  deleteScheduledTask,
  getUnreadTaskCount,
  listScheduledTasks,
  markTaskRead,
  onTaskFinished,
  onTaskNotification,
  onTaskRunUpdated,
  toggleScheduledTask,
  updateScheduledTask,
  type ScheduleKind,
} from '../lib/schedulerApi';

interface SchedulerState {
  tasks: ScheduledTask[];
  unread: number;
  loaded: boolean;
  error: string | null;
}

let state: SchedulerState = { tasks: [], unread: 0, loaded: false, error: null };
let refreshVersion = 0;
const listeners = new Set<() => void>();

function emit() {
  listeners.forEach((l) => l());
}

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

function getSnapshot(): SchedulerState {
  return state;
}

/** 拉取任务列表 + 未读数，替换 state 触发订阅者刷新（内部吞错，不向上抛） */
export async function refreshScheduler() {
  const version = ++refreshVersion;
  try {
    const [tasks, unread] = await Promise.all([listScheduledTasks(), getUnreadTaskCount()]);
    if (version !== refreshVersion) return;
    state = { tasks, unread, loaded: true, error: null };
    emit();
  } catch (e) {
    if (version !== refreshVersion) return;
    state = { ...state, loaded: true, error: String(e) };
    emit();
    console.error('刷新定时任务失败:', e);
  }
}

interface EventSubscription {
  pending: boolean;
  unlisten?: () => void;
}

// 应用级订阅与模块同寿命，不随页面卸载释放。各项独立保留成功或进行中的注册。
const finishedSubscription: EventSubscription = { pending: false };
const runSubscription: EventSubscription = { pending: false };
const notificationSubscription: EventSubscription = { pending: false };

function ensureSubscription(slot: EventSubscription, event: string, register: () => Promise<() => void>) {
  if (slot.pending || slot.unlisten) return;
  slot.pending = true;
  register()
    .then((unlisten) => { slot.unlisten = unlisten; })
    .catch((e) => console.error(`订阅 ${event} 失败:`, e))
    .finally(() => { slot.pending = false; });
}

/** 应用级初始化：成功项保留，失败项在下次初始化时重试。 */
export function initScheduler() {
  ensureSubscription(finishedSubscription, 'task-finished', () => onTaskFinished(() => {
    void refreshScheduler();
  }));
  ensureSubscription(runSubscription, 'task-run-updated', () => onTaskRunUpdated(() => {
    void refreshScheduler();
  }));
  // 任务 notify_channel = desktop 时后端广播；WebView 的 Notification 会落到系统通知中心。
  // 权限未授予时先请求一次；失败只记日志，不影响任务本身。
  ensureSubscription(notificationSubscription, 'task-notification', () => onTaskNotification(({ title, body }) => {
    try {
      if (typeof Notification === 'undefined') return;
      if (Notification.permission === 'granted') {
        new Notification(title, { body });
      } else if (Notification.permission !== 'denied') {
        void Notification.requestPermission().then((p) => {
          if (p === 'granted') new Notification(title, { body });
        });
      }
    } catch (e) {
      console.error('显示任务通知失败:', e);
    }
  }));
}

/** 组件用：读状态 + 操作（操作后自动刷新） */
export function useScheduler() {
  const s = useSyncExternalStore(subscribe, getSnapshot);

  useEffect(() => {
    initScheduler();
    // 每次挂载都刷新：页面切走再切回时重新拉取，避免拿到启动时的旧快照
    refreshScheduler();
  }, []);

  const create = async (
    name: string,
    prompt: string,
    scheduleType: ScheduleKind,
    scheduleValue: string,
    notifyChannel: TaskNotifyChannel = 'none',
    notifyTarget: string | null = null,
  ) => {
    await createScheduledTask(
      name,
      prompt,
      scheduleType,
      scheduleValue,
      notifyChannel,
      notifyTarget,
    );
    await refreshScheduler();
  };
  const remove = async (id: string) => {
    try { await deleteScheduledTask(id); }
    finally { await refreshScheduler(); }
  };
  const toggle = async (id: string, enabled: boolean) => {
    try { await toggleScheduledTask(id, enabled); }
    finally { await refreshScheduler(); }
  };
  const update = async (
    id: string,
    name: string,
    prompt: string,
    scheduleType: ScheduleKind,
    scheduleValue: string,
    notifyChannel: TaskNotifyChannel,
    notifyTarget: string | null,
    expectedRevision: number,
  ) => {
    try {
      await updateScheduledTask(
        id, name, prompt, scheduleType, scheduleValue, notifyChannel, notifyTarget, expectedRevision,
      );
    } finally { await refreshScheduler(); }
  };
  const markRead = async (id: string, displayedRuns: TaskReadRun[]) => {
    try { await markTaskRead(id, displayedRuns); }
    finally { await refreshScheduler(); }
  };

  return { ...s, create, remove, toggle, update, markRead };
}
