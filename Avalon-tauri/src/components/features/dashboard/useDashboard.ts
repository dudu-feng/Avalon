// 仪表盘取数编排：各来源独立保留最后成功值和错误，所有入口共用来源版本。

import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { ensureSessionInitialized, getContextUsage, listSessions } from '../../../lib/chatApi';
import { listScheduledTasks, onTaskFinished } from '../../../lib/schedulerApi';
import { getConfig } from '../../../lib/settingsApi';
import { queryDailyUsage } from '../../../lib/usageApi';
import type { ContextUsage, SessionMeta } from '../../../types/chat';
import type { AppConfig } from '../../../types/config';
import type { DashboardKpis, DashboardRange, DashboardRunStatus, ModelUsage, TrendPoint } from '../../../types/dashboard';
import type { ScheduledTask } from '../../../types/scheduler';
import type { DailyUsageRow } from '../../../types/usage';
import { computeDashboard } from './dashboardData';

type FetchMode = 'initial' | 'refresh' | 'silent';
type DataSource = 'usage' | 'sessions' | 'context' | 'config' | 'tasks';
export type DashboardErrors = Record<DataSource | 'subscription', string | null>;

export interface UseDashboardResult {
  kpis: DashboardKpis;
  trends: TrendPoint[];
  modelRanking: ModelUsage[];
  runStatus: DashboardRunStatus;
  rows: DailyUsageRow[];
  errors: DashboardErrors;
  rangeDays: DashboardRange;
  setRangeDays: (d: DashboardRange) => void;
  refresh: () => void;
  loading: boolean;
  refreshing: boolean;
}

export function useDashboard(): UseDashboardResult {
  const [rangeDays, setRangeDays] = useState<DashboardRange>(7);
  const [rows, setRows] = useState<DailyUsageRow[]>([]);
  const [sessions, setSessions] = useState<SessionMeta[]>([]);
  const [contextUsage, setContextUsage] = useState<ContextUsage | null>(null);
  const [config, setConfig] = useState<AppConfig | null>(null);
  const [tasks, setTasks] = useState<ScheduledTask[]>([]);
  const [errors, setErrors] = useState<DashboardErrors>({
    usage: null, sessions: null, context: null, config: null, tasks: null, subscription: null,
  });
  const [loaded, setLoaded] = useState<Record<DataSource, boolean>>({
    usage: false, sessions: false, context: false, config: false, tasks: false,
  });
  const [refreshing, setRefreshing] = useState(false);
  const aliveRef = useRef(true);
  const lifecycleRef = useRef(0);
  const rangeRef = useRef<DashboardRange>(rangeDays);
  const usageLoadedRef = useRef(false);
  const versions = useRef<Record<DataSource, number>>({ usage: 0, sessions: 0, context: 0, config: 0, tasks: 0 });
  const refreshSeqRef = useRef(0);

  useEffect(() => {
    aliveRef.current = true;
    lifecycleRef.current++;
    return () => {
      aliveRef.current = false;
      lifecycleRef.current++;
    };
  }, []);

  useEffect(() => { rangeRef.current = rangeDays; }, [rangeDays]);

  // 首帧、手动刷新和事件都经过这里；旧成功和旧失败均不能回灌。
  const fetchSource = useCallback(async <T,>(source: DataSource, read: () => Promise<T>, commit: (data: T) => void) => {
    const version = ++versions.current[source];
    const lifecycle = lifecycleRef.current;
    const current = () => aliveRef.current && lifecycle === lifecycleRef.current && version === versions.current[source];
    try {
      const data = await read();
      if (!current()) return;
      commit(data);
      setErrors((old) => ({ ...old, [source]: null }));
    } catch (e) {
      if (!current()) return;
      setErrors((old) => ({ ...old, [source]: e instanceof Error ? e.message : String(e) }));
      console.error(`仪表盘 ${source} 加载失败:`, e);
    } finally {
      if (current()) {
        if (source === 'usage') usageLoadedRef.current = true;
        setLoaded((old) => ({ ...old, [source]: true }));
      }
    }
  }, []);

  const fetchUsage = useCallback(async (days: DashboardRange, mode: FetchMode) => {
    const lifecycle = lifecycleRef.current;
    const refreshSeq = mode === 'refresh' ? ++refreshSeqRef.current : 0;
    if (mode === 'refresh') setRefreshing(true);
    try {
      await fetchSource('usage', () => queryDailyUsage(days * 2), setRows);
    } finally {
      if (aliveRef.current && lifecycle === lifecycleRef.current) {
        // silent 可抢占数据版本，但不抢占手动刷新指示器的收尾责任。
        if (mode === 'refresh' && refreshSeq === refreshSeqRef.current) setRefreshing(false);
      }
    }
  }, [fetchSource]);

  const fetchTasks = useCallback(() => fetchSource('tasks', listScheduledTasks, setTasks), [fetchSource]);
  const fetchStatic = useCallback(() => Promise.all([
    fetchSource('sessions', listSessions, setSessions),
    fetchSource('context', async () => {
      // 只有上下文依赖会话初始化，不能阻断其他来源。
      await ensureSessionInitialized();
      return getContextUsage();
    }, setContextUsage),
    fetchSource('config', getConfig, setConfig),
    fetchTasks(),
  ]), [fetchSource, fetchTasks]);

  useEffect(() => {
    void fetchStatic();
  }, [fetchStatic]);

  useEffect(() => {
    void fetchUsage(rangeDays, usageLoadedRef.current ? 'refresh' : 'initial');
  }, [rangeDays, fetchUsage]);

  useEffect(() => {
    let cancelled = false;
    let unlisten: (() => void) | undefined;
    onTaskFinished(() => {
      if (cancelled) return;
      void fetchUsage(rangeRef.current, 'silent');
      void fetchTasks();
    }).then((fn) => {
      if (cancelled) fn();
      else {
        unlisten = fn;
        setErrors((old) => ({ ...old, subscription: null }));
      }
    }).catch((e) => {
      if (cancelled) return;
      setErrors((old) => ({ ...old, subscription: e instanceof Error ? e.message : String(e) }));
      console.error('订阅 task-finished 失败:', e);
    });
    return () => { cancelled = true; unlisten?.(); };
  }, [fetchUsage, fetchTasks]);

  const refresh = useCallback(() => {
    void fetchUsage(rangeRef.current, 'refresh');
    void fetchStatic();
  }, [fetchUsage, fetchStatic]);

  const snapshot = useMemo(
    () => computeDashboard({ rows, sessions, contextUsage, config, tasks, rangeDays }),
    [rows, sessions, contextUsage, config, tasks, rangeDays],
  );

  return {
    ...snapshot, rows, errors, rangeDays, setRangeDays, refresh,
    loading: Object.values(loaded).some((ready) => !ready),
    refreshing,
  };
}
