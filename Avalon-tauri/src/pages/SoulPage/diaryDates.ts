// 日期输入按用户本地日历解释，结束当天通过下一天的本地午夜纳入。
export function diaryDateRange(start: string, end: string) {
  if (start && end && start > end) throw new Error('开始日期不能晚于结束日期');
  const from = start ? new Date(`${start}T00:00:00`).toISOString() : undefined;
  const last = end ? new Date(`${end}T00:00:00`) : undefined;
  if (last) last.setDate(last.getDate() + 1);
  return { from, to: last?.toISOString() };
}

const dayFormat = new Intl.DateTimeFormat('zh-CN', { dateStyle: 'medium' });
const timeFormat = new Intl.DateTimeFormat('zh-CN', { dateStyle: 'medium', timeStyle: 'short' });

export function diaryDate(value: string | null, withTime = false) {
  if (!value) return '日期未知';
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? '日期未知' : (withTime ? timeFormat : dayFormat).format(date);
}
