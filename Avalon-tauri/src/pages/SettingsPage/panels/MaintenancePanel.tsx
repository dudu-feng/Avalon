// 数据运维控制台：按域展示体检结果、推荐操作、执行进度与运行记录。
//
// 只有后端声明了 apply 的步骤才显示执行按钮；其余步骤展示状态与阻塞原因，
// 避免给人一种“这里点一下就能迁移”的错觉。

import { Badge, Button, Card, ProgressBar } from '../../../components/ui';
import type { BadgeVariant } from '../../../types';
import type {
  MaintenanceItem,
  MaintenanceItemState,
  MaintenanceProgressPhase,
  MaintenanceRunStatus,
} from '../../../types/maintenance';
import type { useMaintenance } from '../hooks/useMaintenance';
import styles from '../SettingsPage.module.css';

interface Props {
  maintenance: ReturnType<typeof useMaintenance>;
  dirty: boolean;
}

const STATE_META: Record<
  MaintenanceItemState,
  { label: string; variant: BadgeVariant }
> = {
  ok: { label: '正常', variant: 'muted' },
  pending: { label: '待处理', variant: 'filled' },
  warning: { label: '需注意', variant: 'outline' },
  blocked: { label: '不可用', variant: 'outline' },
  unknown: { label: '未知', variant: 'outline' },
};

const RUN_META: Record<
  MaintenanceRunStatus,
  { label: string; variant: BadgeVariant }
> = {
  ok: { label: '成功', variant: 'muted' },
  partial: { label: '部分成功', variant: 'outline' },
  failed: { label: '失败', variant: 'filled' },
  cancelled: { label: '已取消', variant: 'outline' },
};

const PHASE_LABEL: Record<MaintenanceProgressPhase, string> = {
  prepare: '准备',
  backup: '备份',
  apply: '执行',
  verify: '校验',
};

const RISK_LABEL: Record<string, string> = {
  safe: '安全',
  rewrite: '改写',
  destructive: '破坏性',
};

function StateBadge({ state }: { state: MaintenanceItemState }) {
  const meta = STATE_META[state];
  return <Badge variant={meta.variant}>{meta.label}</Badge>;
}

function RunBadge({ status }: { status: MaintenanceRunStatus }) {
  const meta = RUN_META[status];
  return <Badge variant={meta.variant}>{meta.label}</Badge>;
}

function ItemRow({
  item,
  busy,
  onRun,
}: {
  item: MaintenanceItem;
  busy: boolean;
  onRun: (item: MaintenanceItem) => void;
}) {
  return (
    <div className={styles.itemRow}>
      <div className={styles.itemMain}>
        <span className={styles.itemTitle}>
          {item.label}
          <StateBadge state={item.state} />
          {item.risk !== 'safe' && (
            <Badge variant="outline">{RISK_LABEL[item.risk]}</Badge>
          )}
          {item.auto_at_startup && <Badge variant="muted">启动自动</Badge>}
        </span>
        <span className={styles.itemDetail}>{item.description}</span>
        <span className={styles.itemDetail}>{item.detail}</span>
        {!item.available && item.blocked_reason && (
          <span className={styles.itemBlocked}>{item.blocked_reason}</span>
        )}
      </div>
      <div className={styles.itemActions}>
        {item.available ? (
          <Button
            variant="secondary"
            size="sm"
            disabled={busy}
            onClick={() => onRun(item)}
          >
            {item.action_label ?? '执行'}
          </Button>
        ) : (
          <span className={styles.maintenanceMeta}>仅展示</span>
        )}
      </div>
    </div>
  );
}

export function MaintenancePanel({ maintenance, dirty }: Props) {
  const {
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
    clearError,
    clearNotice,
  } = maintenance;
  const busy = running || planning || restoring;
  const allItems = overview?.domains.flatMap((domain) => domain.items) ?? [];
  const advancedItems = allItems.filter((item) => item.advanced);

  function labelOf(actionId: string): string {
    if (actionId === 'maintenance.restore') return '从备份恢复';
    const item = allItems.find((entry) => entry.id === actionId);
    return item?.label ?? actionId;
  }

  function runItem(item: MaintenanceItem) {
    void previewAndRun([item.id], item.action_label ?? item.label);
  }

  return (
    <div className={styles.maintenanceStack}>
      <Card
        eyebrow="数据体检"
        title={
          loading && !overview
            ? '正在扫描数据…'
            : overview
              ? `共 ${overview.domains.length} 个数据域`
              : '尚未完成扫描'
        }
        description="只读检查配置、会话、向量索引与文件目录；不会自动改写任何数据。"
      >
        <div className={styles.maintain}>
          <Button
            variant="secondary"
            size="sm"
            onClick={() => void refresh()}
            disabled={loading || busy}
          >
            {loading ? '扫描中…' : '重新体检'}
          </Button>
          {overview && (
            <span className={styles.maintenanceMeta}>
              版本 {overview.app_version} · 扫描于 {formatTime(overview.scanned_at)}
            </span>
          )}
        </div>

        {overview && (
          <div className={styles.maintenancePaths}>
            <span>数据目录：{overview.data_root}</span>
            <span>配置文件：{overview.config_path}</span>
          </div>
        )}

        {dirty && (
          <p className={styles.maintenanceHint}>
            设置页有未保存的改动。维护操作读取的是已保存的配置，建议先保存再执行。
          </p>
        )}

        {error && (
          <div className={styles.maintenanceError}>
            <span>{error}</span>
            <Button variant="ghost" size="sm" onClick={clearError}>
              关闭
            </Button>
          </div>
        )}
      </Card>

      {running && (
        <Card eyebrow="执行中" title="维护任务正在独占运行">
          <div className={styles.maintenanceProgress}>
            <ProgressBar
              value={
                progress && progress.total > 0
                  ? (progress.processed / progress.total) * 100
                  : undefined
              }
            />
            <p className={styles.rebuildResult}>
              {progress
                ? `${PHASE_LABEL[progress.phase]} · ${labelOf(progress.action_id)} ${progress.processed}/${progress.total}${progress.current ? ` — ${progress.current}` : ''}`
                : '正在获取独占许可…'}
            </p>
          </div>
          <div className={styles.maintain}>
            <Button
              variant="secondary"
              size="sm"
              disabled={cancelling}
              onClick={() => void cancelRun()}
            >
              {cancelling ? '正在取消…' : '取消执行'}
            </Button>
            <span className={styles.maintenanceMeta}>
              取消会在当前批次/步骤边界生效；已完成的文件不会回滚
            </span>
          </div>
          <p className={styles.maintenanceHint}>
            执行期间请勿进行对话；有消息运行或排队时后端会拒绝执行。
          </p>
        </Card>
      )}

      {notice && (
        <Card
          variant="sunken"
          eyebrow="恢复结果"
          title="备份恢复完成"
          description={notice}
        >
          <div className={styles.maintain}>
            <Button variant="ghost" size="sm" onClick={clearNotice}>
              关闭
            </Button>
          </div>
        </Card>
      )}

      {report && (
        <Card
          eyebrow="本次结果"
          title={`运行 ${report.run_id}`}
          description={`${formatTime(report.started_at)} → ${formatTime(report.finished_at)}`}
        >
          <div className={styles.maintenanceResultHeader}>
            <RunBadge status={report.status} />
            {report.backup_path && (
              <span className={styles.maintenanceMeta}>
                备份：{report.backup_path}
              </span>
            )}
          </div>
          <div className={styles.itemList}>
            {report.steps.map((step) => (
              <div key={step.action_id} className={styles.itemRow}>
                <div className={styles.itemMain}>
                  <span className={styles.itemTitle}>
                    {labelOf(step.action_id)}
                    <RunBadge status={step.status} />
                  </span>
                  <span className={styles.itemDetail}>
                    处理 {step.processed}，变更 {step.changed}，跳过 {step.skipped}
                  </span>
                  {step.errors.length > 0 && (
                    <ul className={styles.maintenanceErrors}>
                      {step.errors.map((message, i) => (
                        <li key={i}>{message}</li>
                      ))}
                    </ul>
                  )}
                </div>
              </div>
            ))}
          </div>
        </Card>
      )}

      {overview && overview.recommended.length > 0 && (
        <Card
          eyebrow="推荐"
          title="建议执行"
          description="这些组合会根据当前数据状态自动判断是否值得执行。"
        >
          <div className={styles.itemList}>
            {overview.recommended.map((bundle) => (
              <div key={bundle.id} className={styles.itemRow}>
                <div className={styles.itemMain}>
                  <span className={styles.itemTitle}>
                    {bundle.label}
                    <StateBadge state={bundle.state} />
                  </span>
                  <span className={styles.itemDetail}>{bundle.description}</span>
                  <span className={styles.itemDetail}>{bundle.detail}</span>
                </div>
                <div className={styles.itemActions}>
                  <Button
                    variant="primary"
                    size="sm"
                    disabled={busy || !bundle.available}
                    onClick={() => void previewAndRun(bundle.action_ids, bundle.label)}
                  >
                    执行
                  </Button>
                </div>
              </div>
            ))}
          </div>
        </Card>
      )}

      {overview &&
        overview.domains.map((domain) => {
          const visibleItems = domain.items.filter((item) => !item.advanced);
          return (
            <Card
              key={domain.domain}
              eyebrow={domain.label}
              title={domain.summary}
              description={`共 ${visibleItems.length} 个检查项`}
            >
              <div className={styles.itemList}>
                {visibleItems.map((item) => (
                  <ItemRow
                    key={item.id}
                    item={item}
                    busy={busy}
                    onRun={runItem}
                  />
                ))}
              </div>
            </Card>
          );
        })}

      {advancedItems.length > 0 && (
        <details className={styles.advancedBox}>
          <summary className={styles.advancedSummary}>高级操作</summary>
          <p className={styles.maintenanceHint}>
            破坏性维护默认折叠，不进入推荐组合。执行前会备份将被改写的文件；
            失败时可按备份人工恢复，或直接重跑无损回填。
          </p>
          <div className={styles.itemList}>
            {advancedItems.map((item) => (
              <ItemRow key={item.id} item={item} busy={busy} onRun={runItem} />
            ))}
          </div>
        </details>
      )}

      {overview && overview.recent_runs.length > 0 && (
        <Card
          eyebrow="记录"
          title="最近运行"
          description="运行记录保存在 data/maintenance/journal.jsonl，可人工追溯。"
        >
          <div className={styles.itemList}>
            {overview.recent_runs.map((run) => (
              <div key={run.run_id} className={styles.itemRow}>
                <div className={styles.itemMain}>
                  <span className={styles.itemTitle}>
                    {run.run_id}
                    <RunBadge status={run.status} />
                  </span>
                  <span className={styles.itemDetail}>
                    {run.steps.map(labelOf).join('、')} · 变更 {run.changed}
                    {run.errors.length > 0
                      ? ` · ${run.errors.length} 个错误`
                      : ''}
                  </span>
                  {run.backup && (
                    <span className={styles.itemDetail}>备份：{run.backup}</span>
                  )}
                </div>
                <span className={styles.maintenanceMeta}>
                  {formatTime(run.started_at)}
                </span>
              </div>
            ))}
          </div>
        </Card>
      )}

      {backups.length > 0 && (
        <Card
          eyebrow="恢复"
          title="可恢复备份"
          description="备份只包含维护操作会改写的文件。恢复会覆盖当前同名文件，执行前自动另存一份安全备份。"
        >
          <div className={styles.itemList}>
            {backups.map((backup) => (
              <div key={backup.run_id} className={styles.itemRow}>
                <div className={styles.itemMain}>
                  <span className={styles.itemTitle}>{backup.run_id}</span>
                  <span className={styles.itemDetail}>
                    {backup.files} 个文件 · {formatBytes(backup.bytes)}
                    {backup.created_at
                      ? ` · ${formatTime(backup.created_at)}`
                      : ''}
                  </span>
                </div>
                <div className={styles.itemActions}>
                  <Button
                    variant="secondary"
                    size="sm"
                    disabled={busy}
                    onClick={() => restoreBackup(backup.run_id)}
                  >
                    {restoring ? '恢复中…' : '恢复'}
                  </Button>
                </div>
              </div>
            ))}
          </div>
        </Card>
      )}
    </div>
  );
}

function formatTime(value: string): string {
  return value.replace('T', ' ').slice(0, 19);
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) {
    return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  }
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}
