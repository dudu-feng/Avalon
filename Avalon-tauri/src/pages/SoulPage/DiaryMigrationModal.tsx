import { useEffect, useState } from 'react';
import { Button, Modal } from '../../components/ui';
import {
  executeDiaryMigration, listDiaryMigrationBackups, previewDiaryMigration,
  recoverDiaryMigration, restoreDiaryMigration,
} from '../../lib/diaryApi';
import type { DiaryMigrationBackup, DiaryMigrationPreview, DiaryMigrationResult } from '../../types/diary';
import { diaryDate } from './diaryDates';
import styles from './SoulPage.module.css';

const STATUS_LABEL: Record<DiaryMigrationBackup['status'], string> = {
  pending: '迁移未完成', completed: '已迁移', restoring: '恢复未完成', restored: '已恢复',
};

export function DiaryMigrationModal({ onClose, onChanged }: {
  onClose: () => void;
  onChanged: () => void;
}) {
  const [preview, setPreview] = useState<DiaryMigrationPreview | null>(null);
  const [backups, setBackups] = useState<DiaryMigrationBackup[]>([]);
  const [selected, setSelected] = useState<string[]>([]);
  const [confirmed, setConfirmed] = useState(false);
  const [backupAction, setBackupAction] = useState<{ backup: DiaryMigrationBackup; action: 'recover' | 'restore' } | null>(null);
  const [refresh, setRefresh] = useState(0);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');

  useEffect(() => {
    let current = true;
    setLoading(true);
    setPreview(null);
    setBackups([]);
    Promise.allSettled([previewDiaryMigration(), listDiaryMigrationBackups()]).then(([p, b]) => {
      if (!current) return;
      if (p.status === 'fulfilled') {
        setPreview(p.value);
        setSelected(p.value.entries.filter((item) => item.eligible && item.recommended).map((item) => item.id));
        setConfirmed(false);
      }
      if (b.status === 'fulfilled') setBackups(b.value);
      const errors = [p, b].flatMap((outcome) => outcome.status === 'rejected' ? [String(outcome.reason)] : []);
      if (errors.length) setError(errors.join('；'));
      setLoading(false);
    });
    return () => { current = false; };
  }, [refresh]);

  const affectsPrompt = preview?.entries.some((item) => item.enabled && selected.includes(item.id)) ?? false;
  const pending = backups.some((backup) => backup.status === 'pending' || backup.status === 'restoring');
  const close = () => { if (!busy) onClose(); };

  const run = async (action: () => Promise<DiaryMigrationResult>, describe: (count: number) => string) => {
    if (loading || busy) return;
    setBusy(true);
    setError('');
    setNotice('');
    try {
      const result = await action();
      setNotice(describe(result.migrated.length));
      setBackupAction(null);
    } catch (reason) {
      setError(String(reason));
    } finally {
      // 命令报错也可能已处理前几项；重新读取真实状态和恢复入口。
      onChanged();
      setLoading(true);
      setRefresh((value) => value + 1);
      setBusy(false);
    }
  };

  return (
    <Modal open onClose={close} title="迁移旧条目" width={750}
      description="把经历型条目移到日记。只有勾选后确认的条目会迁移；迁移前会备份原文。"
      footer={<>
        <Button variant="secondary" onClick={close} disabled={busy}>关闭</Button>
        {backupAction ? <>
          <Button variant="secondary" disabled={busy} onClick={() => setBackupAction(null)}>返回</Button>
          <Button variant="primary" disabled={busy || loading} onClick={() => {
            const { backup, action } = backupAction;
            void run(() => (action === 'restore' ? restoreDiaryMigration : recoverDiaryMigration)(backup.backup_id),
              (count) => `${action === 'restore' || backup.status === 'restoring' ? '已恢复' : '已迁移'} ${count} 条。`);
          }}>{busy ? '处理中…' : backupAction.action === 'restore'
            ? (backupAction.backup.status === 'pending' ? '确认撤回迁移' : '确认恢复')
            : '确认继续'}</Button>
        </> : <Button variant="primary" disabled={busy || loading || !preview || !selected.length || pending || (affectsPrompt && !confirmed)}
          onClick={() => {
            if (preview) void run(() => executeDiaryMigration(preview.snapshot, selected, confirmed), (count) => `已迁移 ${count} 条，可在日记中查阅。`);
          }}>{busy ? '迁移中…' : `迁移${selected.length ? ` ${selected.length} 条` : ''}`}</Button>}
      </>}>
      {error && <div className={styles.inlineActions} role="alert">
        <p className={styles.error}>{error}</p>
        <Button size="sm" variant="secondary" disabled={busy || loading} onClick={() => { setError(''); setRefresh((n) => n + 1); }}>重新预览</Button>
      </div>}
      {notice && <p role="status" className={styles.diaryMeta}>{notice}</p>}
      {loading && <p role="status" className={styles.diaryMeta}>正在读取迁移预览和备份…</p>}
      {backupAction ? <div className={styles.form}>
        <p>{backupAction.action === 'restore'
          ? '恢复会把原条目放回核心，并移除本次迁移新建且未改动的日记副本。若条目或副本已改动，系统会拒绝覆盖。原先启用的核心将重新进入提示词。'
          : '继续这次未完成的操作。若发现与备份冲突的改动，系统会保留数据并停止。'}</p>
        <p className={styles.diaryMeta}>{diaryDate(backupAction.backup.created_at, true)} 的备份，共 {backupAction.backup.entries.length} 条</p>
        <ul>{backupAction.backup.entries.map((item) => <li key={item.source_soul_id}>{item.title}</li>)}</ul>
      </div> : <>
        {pending && <p className={styles.migrationWarning}>有未完成的操作。处理下方备份后才能发起新的迁移。</p>}
        {preview && (!preview.entries.some((item) => item.eligible) ? <p className={styles.diaryMeta}>没有可迁移的自定义条目。</p> : <ul className={styles.migrationIndex}>
          {preview.entries.map((item) => <li key={item.id}>
            <label className={styles.migrationRow}>
              <input type="checkbox" checked={selected.includes(item.id)} disabled={!item.eligible || busy}
                onChange={(event) => {
                  const checked = event.currentTarget.checked;
                  setSelected((ids) => checked ? [...ids, item.id] : ids.filter((id) => id !== item.id));
                  setConfirmed(false);
                }} />
              <span>
                <strong>{item.title}</strong>
                <span>{item.category === 'soul' ? '灵魂' : '用户画像'} / {item.enabled ? '已启用' : '已停用'} / {item.char_count} 字符{item.recommended && ' / 建议迁移'}</span>
                <span>{item.impact}</span>
              </span>
            </label>
          </li>)}
        </ul>)}
        {affectsPrompt && <label className={styles.migrationWarning}>
          <input type="checkbox" checked={confirmed} disabled={busy} onChange={(event) => setConfirmed(event.currentTarget.checked)} />
          {' '}我确认：所选的启用条目迁移后将退出核心提示词。
        </label>}
        {backups.length > 0 && <section aria-label="迁移备份">
          <h3 className={styles.backupHeading}>迁移备份</h3>
          <ul className={styles.migrationIndex}>
            {backups.map((backup) => <li key={backup.backup_id} className={styles.backupRow}>
              <span>{diaryDate(backup.created_at, true)} / {backup.entries.length} 条 / {STATUS_LABEL[backup.status]}</span>
              {(backup.status === 'pending' || backup.status === 'restoring') && <Button size="sm" variant="secondary" disabled={busy} onClick={() => setBackupAction({ backup, action: 'recover' })}>继续操作</Button>}
              {backup.status === 'pending' && <Button size="sm" variant="secondary" disabled={busy} onClick={() => setBackupAction({ backup, action: 'restore' })}>撤回迁移</Button>}
              {backup.status === 'completed' && <Button size="sm" variant="secondary" disabled={busy || pending} onClick={() => setBackupAction({ backup, action: 'restore' })}>恢复到核心</Button>}
            </li>)}
          </ul>
        </section>}
      </>}
    </Modal>
  );
}
