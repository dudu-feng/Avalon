import { beforeEach, expect, it, vi } from 'vitest';
import { renderToStaticMarkup } from 'react-dom/server';
import { createElement } from 'react';
import type { UseDashboardResult } from './useDashboard';
import type { HeartSnapshot } from '../../../types/heart';
import { emptySnapshot } from './dashboardData';

vi.mock('./useHeartState', () => ({ useHeartState: vi.fn() }));
vi.mock('./index', async () => ({
  ...await vi.importActual('./dashboardData'),
  useDashboard: vi.fn(),
  HeartStatusCard: () => null, ModelRankCard: () => null, RunStatusCard: () => null,
  TaskStatsCard: () => null, UsageTrendCard: () => null,
}));
import { useDashboard } from './index';
import { useHeartState } from './useHeartState';
import { DashboardPage } from '../../../pages/DashboardPage/DashboardPage';
import { HeartStatusCard } from './HeartStatusCard';

beforeEach(() => vi.resetAllMocks());
it('仪表盘消费者逐源展示错误并保留重读入口', () => {
  vi.mocked(useDashboard).mockReturnValue({
    ...emptySnapshot(7), rows: [], rangeDays: 7, setRangeDays: vi.fn(), refresh: vi.fn(), loading: false, refreshing: false,
    errors: { tasks: '合成任务读取失败', usage: '合成用量读取失败', context: null, config: null, sessions: null, subscription: null },
  } satisfies UseDashboardResult);
  const html = renderToStaticMarkup(createElement(DashboardPage));
  expect(html).toContain('role="alert"');
  expect(html).toContain('定时任务：合成任务读取失败');
  expect(html).toContain('用量：合成用量读取失败');
  expect(html).toContain('重新读取');
});
it('Heart已有快照时仍显示监听失败，健康结果继续可见', () => {
  const snapshot: HeartSnapshot = {
    schema_version: 1, seq: 3, updated_at: '2026-12-24T00:00:00Z', uptime_secs: 0, interval_ms: 30000,
    idle: false, busy: false, domains: {}, health: [{ component: 'data_dir', ok: false, detail: '合成目录不可用', checked_at: '2026-12-24T00:00:00Z' }],
  };
  vi.mocked(useHeartState).mockReturnValue({ snapshot, recentEvents: [], receivedAt: Date.now(), error: '合成监听失败' });
  const html = renderToStaticMarkup(createElement(HeartStatusCard));
  expect(html).toContain('role="alert"');
  expect(html).toContain('合成监听失败');
  expect(html).toContain('合成目录不可用');
});
