import { useEffect } from 'react';
import { Button, Card, ProgressBar } from '../../../components/ui';
import { CONTACTS, STRUCTURE, VECTOR, type MaintenanceAction } from '../../../types/maintenance';
import type { useMaintenance } from '../hooks/useMaintenance';
import styles from '../SettingsPage.module.css';

interface Props {
  maintenance: ReturnType<typeof useMaintenance>;
  dirty: boolean;
}

const actions: Record<string, string> = {
  [STRUCTURE]: '重构会话结构', [VECTOR]: '重建向量记忆库', [CONTACTS]: '转换通讯录结构',
};
const statuses = { ok: '完成', partial: '部分完成', failed: '失败', cancelled: '已取消' };

function Errors({ errors }: { errors?: string[] }) {
  if (!errors?.length) return null;
  return <ul className={styles.warningList}>{errors.map((error, i) => <li key={i}>{error}</li>)}</ul>;
}

export function MaintenancePanel({ maintenance, dirty }: Props) {
  const { check, result, busy, progress, cancelling, executing, backups, runs, historyError,
    loadingHistory, loadHistory, prepare, cancelRun } = maintenance;
  const disabled = dirty || busy !== null;
  const buildingIndex = busy === VECTOR && progress?.phase === 'apply';
  // 离开标签页即关闭记录，运行结束时不再加载已收起的内容。
  useEffect(() => () => { void loadHistory(false); }, [loadHistory]);

  function feedback(action: MaintenanceAction) {
    if (busy === action) {
      return (
        <div className={styles.maintenanceFeedback} role="status">
          <ProgressBar value={!buildingIndex && progress?.total ? progress.processed / progress.total * 100 : undefined} />
          <div className={styles.maintain}>
            {buildingIndex ? '正在重新向量化并构建索引…' : progress ? `${progress.current} ${progress.total ? `${progress.processed}/${progress.total}` : ''}`
              : executing ? '正在处理，请稍候…' : action === CONTACTS ? '正在检查通讯录…' : '正在检查会话数据…'}
            {executing && !buildingIndex && <Button size="sm" variant="ghost" disabled={cancelling} onClick={cancelRun}>
              {cancelling ? '正在取消…' : '取消操作'}
            </Button>}
          </div>
        </div>
      );
    }
    if (result?.action === action) return (
      <div className={styles.maintenanceFeedback} role="status">
        {result.message}<Errors errors={result.errors} />
      </div>
    );
    if (!check?.action_ids.includes(action)) return null;
    if (action === STRUCTURE) return (
      <div className={styles.maintenanceFeedback} role="status">
        {check.state === 'blocked' ? '检查发现问题，已保留原件，无法重构。' : !check.items ? '无需重构。' : ''}
        {check.notes.join(' ')}
      </div>
    );
    if (action === CONTACTS) return (
      <div className={styles.maintenanceFeedback} role="status">
        {check.state === 'blocked' ? '检查发现问题，无法转换通讯录；原件保持不变。' : !check.items ? '无需转换。' : ''}
        {check.notes.join(' ')}
      </div>
    );
    return null;
  }

  return (
    <>
      {dirty && <p className={styles.hint}>请先保存配置，再执行维护操作。仍可检查会话和通讯录结构。</p>}
      <Card title="向量记忆库" description="用当前和已归档会话的记忆重新生成向量。成功后替换原索引，聊天记录和原始记忆保持不变。">
        <div className={styles.maintenanceActions}>
          <Button variant="secondary" disabled={disabled} onClick={() => void prepare(VECTOR)}>重建向量记忆库</Button>
        </div>
        {feedback(VECTOR)}
      </Card>
      <Card title="通讯录结构" description="检查只读取通讯录。转换会先备份原件，将旧版通讯录迁移为按渠道分区的当前结构并补全缺失名称；原件备份仅用于留档查阅。">
        <div className={styles.maintenanceActions}>
          <Button variant="primary" disabled={!!busy} onClick={() => void prepare(CONTACTS, true)}>检查通讯录结构</Button>
          <Button variant="secondary" disabled={disabled} onClick={() => void prepare(CONTACTS)}>转换通讯录结构</Button>
        </div>
        {feedback(CONTACTS)}
      </Card>
      <Card title="会话结构" description="检查只读取数据。重构会先备份需要改写的文件，再将可无损转换的旧格式更新到当前版本。">
        <div className={styles.maintenanceActions}>
          <Button variant="primary" disabled={!!busy} onClick={() => void prepare(STRUCTURE, true)}>检查会话结构</Button>
          <Button variant="secondary" disabled={disabled} onClick={() => void prepare(STRUCTURE)}>重构会话结构</Button>
        </div>
        {feedback(STRUCTURE)}
      </Card>
      <Card title="维护记录">
        <details className={styles.maintenanceHistory} onToggle={event => void loadHistory(event.currentTarget.open)}>
          <summary>备份与记录</summary>
          {loadingHistory ? <p role="status">正在读取…</p> : historyError ? <p role="alert">{historyError}</p> : (
            <>
              <h3 className={styles.subheading}>原件备份</h3>
              {!backups.length && <p>暂无备份。重构会话或转换通讯录前会自动备份需要改写的文件，供查阅。</p>}
              {backups.map(file => (
                <div key={file.run_id} className={styles.itemRow}>
                  <span>{file.created_at && new Date(file.created_at).toLocaleString()} · {file.files} 个文件<br />{file.run_id}</span>
                </div>
              ))}
              <h3 className={styles.subheading}>最近运行</h3>
              {!runs.length && <p>暂无运行记录。</p>}
              {runs.map(run => (
                <div key={run.run_id} className={styles.itemRow}>
                  <div>{run.steps.map(id => actions[id] ?? id).join('、')} · {statuses[run.status]}
                    <Errors errors={run.errors} />
                  </div>
                  <time dateTime={run.started_at}>{new Date(run.started_at).toLocaleString()}</time>
                </div>
              ))}
            </>
          )}
        </details>
      </Card>
    </>
  );
}
