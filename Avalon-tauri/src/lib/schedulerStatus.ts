import type { NotifyStatus, TaskRunMeta } from '../types/scheduler';

const LABELS: Record<NotifyStatus, string> = {
  not_requested: '未请求通知',
  confirmed: '通知已确认',
  event_emitted: '桌面通知事件已发出',
  failed: '通知被明确拒绝',
  not_attempted: '通知未发起',
  cancelled: '本轮通知已取消',
  unconfirmed: '通知未确认，请核对收件渠道',
};

export function notificationSummary(run: TaskRunMeta): string {
  if (run.notify_status) return LABELS[run.notify_status];
  return run.notify_error ? '旧通知记录有错误，送达状态未记录' : '通知状态未记录';
}
