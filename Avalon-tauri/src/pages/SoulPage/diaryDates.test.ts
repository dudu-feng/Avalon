import { describe, expect, it } from 'vitest';
import { diaryDate, diaryDateRange } from './diaryDates';

describe('日记日期', () => {
  it('使用本地午夜，包含结束当天并跨年', () => {
    expect(diaryDateRange('2026-12-31', '2026-12-31')).toEqual({
      from: new Date(2026, 11, 31).toISOString(),
      to: new Date(2027, 0, 1).toISOString(),
    });
  });

  it('支持单边筛选，拒绝反向日期区间', () => {
    expect(diaryDateRange('', '2026-01-01')).toEqual({ to: new Date(2026, 0, 2).toISOString() });
    expect(diaryDateRange('2026-01-01', '')).toEqual({ from: new Date(2026, 0, 1).toISOString() });
    expect(() => diaryDateRange('2026-01-02', '2026-01-01')).toThrow('开始日期不能晚于结束日期');
    expect(diaryDate(null)).toBe('日期未知');
  });
});
