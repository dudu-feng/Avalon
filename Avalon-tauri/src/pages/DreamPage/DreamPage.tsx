import { useCallback, useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import {
  PageContainer,
  Card,
  Badge,
  Button,
  Dropdown,
  Drawer,
  ProgressBar,
  Modal,
} from '../../components/ui';
import type { AppConfig } from '../../types/config';
import './dream.css';

interface Progress {
  state: string;
  checked: number;
  total: number;
  folded: number;
  skipped: number;
  error: string;
}

interface Report extends Progress {
  run: string;
  started_at: string;
  model: string;
  ended_at?: string;
}

interface Decision {
  key: string;
  members: { doc: string; text: string }[];
  summary: string | null;
  reason: string;
  tokens: number;
  revoked: boolean;
}

function badgeVariant(state: string): 'filled' | 'muted' | 'outline' {
  if (state === '运行中') return 'filled';
  if (state === '失败') return 'outline';
  return 'muted';
}

function formatTime(iso?: string): string {
  if (!iso) return '—';
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return iso;
  return date.toLocaleString('zh-CN', {
    month: 'numeric',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
  });
}

function formatDuration(start: string, end?: string): string {
  const from = new Date(start).getTime();
  const to = end ? new Date(end).getTime() : Date.now();
  if (Number.isNaN(from) || Number.isNaN(to) || to < from) return '';
  const seconds = Math.round((to - from) / 1000);
  if (seconds < 60) return `${seconds} 秒`;
  const rest = seconds % 60;
  return `${Math.floor(seconds / 60)} 分${rest ? ` ${rest} 秒` : ''}`;
}

/** 单条历史运行：概要常显，逐组决策在模态框中查看。 */
function RunCard({ report, onOpen }: { report: Report; onOpen: () => void }) {
  const duration = formatDuration(report.started_at, report.ended_at);

  return (
    <article className="dream-run">
      <header className="dream-run-head">
        <div className="dream-run-title">
          <Badge variant={badgeVariant(report.state)}>{report.state}</Badge>
          <time className="dream-run-time" dateTime={report.started_at}>
            {formatTime(report.started_at)}
          </time>
        </div>
        <span className="dream-run-folded">折叠 {report.folded} 组</span>
      </header>

      <p className="dream-run-meta">
        {report.model} · 检查 {report.checked}/{report.total} 组 · 跳过 {report.skipped ?? 0} 组
        {duration && ` · 耗时 ${duration}`}
      </p>

      {report.error && (
        <p className="dream-alert" role="alert">
          {report.error}
        </p>
      )}

      <div className="dream-run-foot">
        <Button size="sm" variant="secondary" onClick={onOpen}>
          查看详情
        </Button>
      </div>
    </article>
  );
}

/** 逐组决策模态框：打开时按运行记录拉取详情。 */
function RunDetailModal({ report, onClose }: { report: Report | null; onClose: () => void }) {
  const [rows, setRows] = useState<Decision[]>();
  const [error, setError] = useState('');

  useEffect(() => {
    if (!report) return;
    let active = true;
    setRows(undefined);
    setError('');
    invoke<Decision[]>('dream_log_details', { run: report.run })
      .then((result) => {
        if (active) setRows(result);
      })
      .catch((e) => {
        if (active) setError(String(e));
      });
    return () => {
      active = false;
    };
  }, [report]);

  return (
    <Modal
      open={report !== null}
      onClose={onClose}
      title="梦境详情"
      description={
        report
          ? `${report.state} · ${formatTime(report.started_at)} · ${report.model}`
          : undefined
      }
      width={720}
      footer={
        <Button variant="secondary" onClick={onClose}>
          关闭
        </Button>
      }
    >
      {report && (
        <div className="dream-modal">
          <div className="dream-modal-summary">
            <div>
              <strong>
                {report.checked}/{report.total}
              </strong>
              <span>检查 · 组</span>
            </div>
            <div>
              <strong>{report.folded}</strong>
              <span>折叠 · 组</span>
            </div>
            <div>
              <strong>{report.skipped ?? 0}</strong>
              <span>验证跳过 · 组</span>
            </div>
            <div>
              <strong>{formatDuration(report.started_at, report.ended_at) || '—'}</strong>
              <span>耗时</span>
            </div>
          </div>

          {report.error && (
            <p className="dream-alert" role="alert">
              {report.error}
            </p>
          )}

          {error ? (
            <p className="dream-alert" role="alert">
              {error}
            </p>
          ) : !rows ? (
            <p className="dream-run-hint">正在读取详情…</p>
          ) : rows.length === 0 ? (
            <div className="dream-modal-empty">
              <p className="dream-logs-empty-title">没有逐组决策</p>
              <p className="dream-logs-empty-hint">本轮没有写入新的逐组决策。</p>
            </div>
          ) : (
            <div className="dream-modal-decisions">
              {rows.map((row) => (
                <section key={row.key} className="dream-decision">
                  <div className="dream-decision-head">
                    <Badge variant={row.summary ? 'filled' : 'outline'}>
                      {row.summary ? '折叠重复记忆' : '保留独立记忆'}
                    </Badge>
                    {row.revoked && <Badge variant="muted">已撤销</Badge>}
                    <span className="dream-decision-tokens">{row.tokens} tokens</span>
                  </div>
                  {row.members.map((member) => (
                    <div key={member.doc} className="dream-member">
                      <span className="dream-member-doc">{member.doc}</span>
                      <p className="dream-member-text">{member.text}</p>
                    </div>
                  ))}
                  {row.summary && (
                    <p className="dream-decision-note">
                      <b>代表摘要</b>
                      {row.summary}
                    </p>
                  )}
                  <p className="dream-decision-note">
                    <b>判断理由</b>
                    {row.reason}
                  </p>
                </section>
              ))}
            </div>
          )}
        </div>
      )}
    </Modal>
  );
}

export default function DreamPage() {
  const [config, setConfig] = useState<AppConfig>();
  const [view, setView] = useState<'home' | 'logs'>('home');
  const [logs, setLogs] = useState<Report[]>([]);
  const [model, setModel] = useState('');
  const [progress, setProgress] = useState<Progress>();
  const [notice, setNotice] = useState('');
  const [pending, setPending] = useState(false);
  const [detail, setDetail] = useState<Report | null>(null);

  useEffect(() => {
    invoke<AppConfig>('get_config')
      .then((c) => {
        setConfig(c);
        const saved = localStorage.getItem('dream.model');
        const preferred =
          saved && c.models.some((m) => m.name === saved) ? saved : c.active_model;
        const valid = c.models.some((m) => m.name === preferred)
          ? preferred
          : (c.models[0]?.name ?? '');
        setModel(valid);
      })
      .catch((e) => setNotice(String(e)));
  }, []);

  const refresh = useCallback(async () => {
    setProgress(await invoke<Progress>('dream_status'));
  }, []);

  const loadLogs = useCallback(async () => {
    try {
      setLogs(await invoke<Report[]>('dream_logs'));
    } catch (e) {
      setNotice(String(e));
    }
  }, []);

  const running = progress?.state === '运行中';

  useEffect(() => {
    const read = () => refresh().catch((e) => setNotice(String(e)));
    void read();
    if (running) {
      const timer = window.setInterval(read, 1000);
      return () => window.clearInterval(timer);
    }
  }, [refresh, running]);

  useEffect(() => {
    void loadLogs();
  }, [loadLogs]);

  useEffect(() => {
    if (view === 'logs') void loadLogs();
  }, [view, loadLogs, running]);

  async function act(command: 'dream_start' | 'dream_stop' | 'dream_undo') {
    setPending(true);
    setNotice('');
    try {
      await invoke(command, command === 'dream_start' ? { model } : {});
      await refresh();
      await loadLogs();
      if (command === 'dream_undo') setNotice('已撤销上一批折叠。');
    } catch (e) {
      setNotice(String(e));
    } finally {
      setPending(false);
    }
  }

  const stateLabel = progress?.state || '尚未开始';
  const percent =
    progress && progress.total > 0
      ? Math.round((progress.checked / progress.total) * 100)
      : undefined;
  const percentText =
    percent !== undefined ? `${percent}%` : running ? '准备中' : '—';
  const last = logs[0];

  const note = progress?.error
    ? '本轮梦境未能完成，详情见下方提示。'
    : running
      ? progress && progress.total > 0
        ? `已检查 ${progress.checked}/${progress.total} 组，折叠 ${progress.folded} 组。`
        : '正在读取记忆候选…'
      : progress?.state === '已完成'
        ? `本轮检查 ${progress.total} 组，折叠 ${progress.folded} 组。`
        : progress?.state === '已停止'
          ? '梦境已停止，已完成的结论仍然有效。'
          : '点按「开始梦境」，让它比对重复、折叠冗余，醒来时记忆更清晰。';

  const panelTitle = running
    ? '正在整理记忆'
    : progress?.state === '失败'
      ? '梦境中断'
      : '记忆折叠';

  return (
    <PageContainer
      title="梦境"
      description="在你休息时整理记忆碎片：比对重复、折叠冗余，醒来时记忆更清晰。"
    >
      <div className="dream-page">
        <div className="dream-board">
          {/* 舞台：角色动画 + 当前状态 */}
          <section className="dream-stage" aria-label="DeepSeek 娘">
            <span className="dream-moon" aria-hidden="true" />
            <div className="dream-figure">
              <div
                role="img"
                aria-label={running ? 'DeepSeek 娘正在睡觉' : 'DeepSeek 娘正在吃白米饭'}
                className={`dream-sprite ${running ? 'asleep' : ''}`}
              />
              {running && (
                <div className="dream-zzz" aria-hidden="true">
                  <span>z</span>
                  <span>z</span>
                  <span>z</span>
                </div>
              )}
            </div>
            <p className="dream-caption">
              <span className={`dream-dot ${running ? 'running' : ''}`} aria-hidden="true" />
              {running ? 'DeepSeek 娘正在睡觉' : 'DeepSeek 娘正在吃白米饭'}
            </p>
          </section>

          {/* 面板：进度、统计、模型与操作 */}
          <Card eyebrow="梦境进程" title={panelTitle} className="dream-panel">
            <div className="dream-status">
              <Badge variant={badgeVariant(stateLabel)}>{stateLabel}</Badge>
              <span className="dream-percent">{percentText}</span>
            </div>

            <ProgressBar
              value={running && !progress?.total ? undefined : (percent ?? 0)}
              aria-label="梦境进度"
            />

            <p className="dream-note">{note}</p>

            <div className="dream-stats">
              <div className="dream-stat">
                <span className="dream-stat-value">{progress?.checked ?? 0}</span>
                <span className="dream-stat-label">已检查 · 组</span>
              </div>
              <div className="dream-stat">
                <span className="dream-stat-value">{progress?.folded ?? 0}</span>
                <span className="dream-stat-label">已折叠 · 组</span>
              </div>
              <div className="dream-stat">
                <span className="dream-stat-value">{progress?.skipped ?? 0}</span>
                <span className="dream-stat-label">验证跳过 · 组</span>
              </div>
            </div>

            <div className="dream-section">
              <Dropdown
                label="梦境模型"
                value={model}
                disabled={running}
                options={(config?.models ?? []).map((m) => ({
                  value: m.name,
                  label: m.name,
                }))}
                placeholder={config ? '暂无可用模型' : '加载中…'}
                onChange={(v) => {
                  setModel(v);
                  localStorage.setItem('dream.model', v);
                }}
              />
            </div>

            {(notice || progress?.error) && (
              <p className="dream-alert" role="status">
                {notice || progress?.error}
              </p>
            )}

            <div className="dream-actions">
              <Button
                className="dream-primary"
                variant={running ? 'secondary' : 'primary'}
                disabled={pending || (!running && !model)}
                onClick={() => void act(running ? 'dream_stop' : 'dream_start')}
              >
                {running ? '停止梦境' : '开始梦境'}
              </Button>
              <Button
                variant="ghost"
                disabled={running || pending}
                onClick={() => void act('dream_undo')}
              >
                撤销折叠
              </Button>
            </div>

            <button type="button" className="dream-logs-link" onClick={() => setView('logs')}>
              <span className="dream-logs-label">梦境日志</span>
              <span className="dream-logs-meta">
                {last
                  ? `上次 ${formatTime(last.started_at)} · 折叠 ${last.folded} 组`
                  : '暂无记录'}
              </span>
              <span className="dream-logs-arrow" aria-hidden="true">
                →
              </span>
            </button>
          </Card>
        </div>

        <Drawer
          open={view === 'logs'}
          title="梦境日志"
          width={440}
          side="right"
          onClose={() => setView('home')}
        >
          <div className="dream-logs">
            {running && (
              <p className="dream-live" role="status">
                <span className="dream-dot running" aria-hidden="true" />
                运行中 · 已检查 {progress?.checked}/{progress?.total} 组
              </p>
            )}
            {logs.length === 0 ? (
              <div className="dream-logs-empty">
                <span className="dream-logs-empty-icon" aria-hidden="true">
                  ☾
                </span>
                <p className="dream-logs-empty-title">还没有梦境记录</p>
                <p className="dream-logs-empty-hint">完成一次梦境后，这里的逐组决策会保留下来。</p>
              </div>
            ) : (
              logs.map((report) => (
                <RunCard key={report.run} report={report} onOpen={() => setDetail(report)} />
              ))
            )}
          </div>
        </Drawer>

        <RunDetailModal report={detail} onClose={() => setDetail(null)} />
      </div>
    </PageContainer>
  );
}
