// 核心提示词默认注入已启用的条目；日记在切换到对应页签后才加载。

import { useCallback, useEffect, useState } from 'react';
import {
  PageContainer,
  Tabs,
  Button,
  Badge,
  Modal,
  Input,
  ConfirmDialog,
  Switch,
} from '../../components/ui';
import {
  listSoulEntries,
  getSoulEntry,
  createSoulEntry,
  updateSoulEntry,
  deleteSoulEntry,
  setSoulEntryEnabled,
  setSoulEntryAgentEditable,
} from '../../lib/soulApi';
import type { EntryCategory, EntryKind, SoulEntry, SoulEntryDetail, SoulEntrySummary } from '../../types/soul';
import { DiaryPanel } from './DiaryPanel';
import { DiaryMigrationModal } from './DiaryMigrationModal';
import styles from './SoulPage.module.css';

type Tab = EntryCategory;

const TABS = [
  { value: 'soul', label: '灵魂' },
  { value: 'profile', label: '用户画像' },
];

const KIND_LABEL: Record<EntryKind, string> = {
  system: '系统',
  seed: '初始',
  user: '自定义',
};

const KIND_VARIANT: Record<EntryKind, 'muted' | 'outline' | 'filled'> = {
  system: 'muted',
  seed: 'outline',
  user: 'filled',
};

const SECTIONS = [
  { value: 'core', label: '核心提示词' },
  { value: 'diary', label: '日记' },
];

export function SoulPage() {
  const [section, setSection] = useState('core');
  return (
    <PageContainer title="灵魂与日记" description="核心保存长期设定，日记记录值得回顾的经历。">
      <Tabs options={SECTIONS} value={section} onChange={setSection} />
      {section === 'core' ? <CorePanel /> : <DiaryPanel />}
    </PageContainer>
  );
}

function CorePanel() {
  const [tab, setTab] = useState<Tab>('soul');
  const [entries, setEntries] = useState<SoulEntrySummary[]>([]);
  const [migrationOpen, setMigrationOpen] = useState(false);
  const [loaded, setLoaded] = useState(false);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState('');

  const [viewing, setViewing] = useState<SoulEntryDetail | null>(null);
  const [editing, setEditing] = useState<SoulEntryDetail | null>(null);
  const [creating, setCreating] = useState(false);
  const [confirmDelete, setConfirmDelete] = useState<SoulEntry | null>(null);
  const [changingPermission, setChangingPermission] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    setLoading(true);
    setError('');
    try {
      setEntries(await listSoulEntries());
      setLoaded(true);
    } catch (e) {
      setError(String(e));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    refresh();
  }, [refresh]);

  const visible = entries.filter((e) => e.category === tab);
  const enabled = visible.filter((entry) => entry.enabled);
  const usedChars = enabled.reduce((sum, entry) => sum + (entry.char_count ?? 0), 0);
  const charBudget = tab === 'soul' ? 4_000 : 3_000;

  const openView = async (entry: SoulEntry) => {
    setError('');
    try {
      setViewing(await getSoulEntry(entry.id));
    } catch (e) {
      setError(String(e));
    }
  };

  const openEdit = async (entry: SoulEntry) => {
    setError('');
    // 已在查看同一条目时直接转入编辑，避免重复拉取正文
    if (viewing && viewing.id === entry.id) {
      setEditing(viewing);
      setViewing(null);
      return;
    }
    try {
      setEditing(await getSoulEntry(entry.id));
    } catch (e) {
      setError(String(e));
    }
  };

  const openCreate = () => {
    setError('');
    setCreating(true);
  };

  const closeAll = () => {
    setViewing(null);
    setEditing(null);
    setCreating(false);
  };

  const toggleEnabled = async (entry: SoulEntry) => {
    setError('');
    try {
      await setSoulEntryEnabled(entry.id, !entry.enabled);
      await refresh();
    } catch (e) {
      setError(String(e));
    }
  };

  const toggleAgentEditable = async (entry: SoulEntry) => {
    if (changingPermission) return;
    setError('');
    setChangingPermission(entry.id);
    try {
      const updated = await setSoulEntryAgentEditable(entry.id, !entry.agent_editable);
      setEntries((current) => current.map((item) => item.id === updated.id
        ? { ...item, agent_editable: updated.agent_editable }
        : item));
    } catch (e) {
      setError(String(e));
    } finally {
      setChangingPermission(null);
    }
  };

  const submitForm = async (title: string, content: string, agentEditable: boolean) => {
    if (editing) {
      await updateSoulEntry(editing.id, title, content);
    } else {
      await createSoulEntry(tab, title, content, agentEditable);
    }
    closeAll();
    await refresh();
  };

  const doDelete = async () => {
    if (!confirmDelete) return;
    const id = confirmDelete.id;
    setConfirmDelete(null);
    await deleteSoulEntry(id);
    await refresh();
  };

  return (
    <section aria-label="核心提示词" className={styles.corePanel}>
      <p className={styles.diaryMeta}>启用的条目会进入提示词；编辑权限可逐条设置。</p>
      <Tabs options={TABS} value={tab} onChange={(v) => setTab(v as Tab)} />

      <div className={styles.toolbar}>
        <span className={styles.summary}>
          {loading && !loaded ? '加载中…' : `${visible.length} 条；启用正文 ${usedChars.toLocaleString()} / 建议 ${charBudget.toLocaleString()} 字符`}
          {usedChars > charBudget && '（超出建议）'}
          {enabled.some((entry) => entry.char_count == null) && '（部分正文不可读）'}
        </span>
        <div className={styles.inlineActions}>
          <Button variant="secondary" size="sm" onClick={() => setMigrationOpen(true)}>迁移旧条目</Button>
          <Button variant="primary" size="sm" onClick={openCreate}>新增条目</Button>
        </div>
      </div>

      {error && <p className={styles.error}>{error}</p>}

      {loaded && visible.length === 0 ? (
        <div className={styles.empty}>
          <p className={styles.emptyTitle}>还没有条目</p>
          <p className={styles.emptyHint}>通过「新增条目」添加长期设定。经历和进展可记录在日记。</p>
        </div>
      ) : (
        <div className={styles.list}>
          {visible.map((entry) => (
            <div key={entry.id} className={styles.row}>
              <button type="button" className={styles.rowMain} onClick={() => openView(entry)}>
                <span className={styles.rowTitle}>{entry.title}</span>
                <Badge variant={KIND_VARIANT[entry.kind]}>{KIND_LABEL[entry.kind]}</Badge>
                <span className={styles.summary}>{entry.char_count == null ? '正文不可读' : `${entry.char_count} 字符`}</span>
              </button>
              <div className={styles.rowActions}>
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={changingPermission !== null}
                  onClick={() => toggleAgentEditable(entry)}
                  aria-label={`${entry.agent_editable ? '锁定' : '允许智能体编辑'}「${entry.title}」`}
                  title={entry.enabled ? '点击切换智能体编辑权限' : '停用时智能体无法修改；点击设置重新启用后的编辑权限'}
                >
                  {entry.agent_editable ? (entry.enabled ? '智能体可编辑' : '启用后可编辑') : '智能体只读'}
                </Button>
                <Button variant="secondary" size="sm" onClick={() => openEdit(entry)}>
                  编辑
                </Button>
                {entry.kind === 'user' && (
                  <Button variant="danger" size="sm" onClick={() => setConfirmDelete(entry)}>
                    删除
                  </Button>
                )}
                <Switch
                  checked={entry.enabled}
                  onChange={() => toggleEnabled(entry)}
                  aria-label={`${entry.enabled ? '停用' : '启用'}「${entry.title}」的注入`}
                />
              </div>
            </div>
          ))}
        </div>
      )}

      {viewing && (
        <ViewModal
          detail={viewing}
          onEdit={() => {
            setEditing(viewing);
            setViewing(null);
          }}
          onClose={() => setViewing(null)}
        />
      )}

      {(creating || editing) && (
        <EntryFormModal
          key={editing ? editing.id : 'create'}
          title={editing ? '编辑条目' : '新增条目'}
          initial={editing ?? undefined}
          onSubmit={submitForm}
          onClose={closeAll}
        />
      )}

      <ConfirmDialog
        open={confirmDelete != null}
        title="删除条目"
        description={`确定删除「${confirmDelete?.title ?? ''}」？此操作不可撤销。`}
        confirmText="删除"
        danger
        onConfirm={doDelete}
        onCancel={() => setConfirmDelete(null)}
      />
      {migrationOpen && <DiaryMigrationModal onClose={() => setMigrationOpen(false)} onChanged={() => void refresh()} />}
    </section>
  );
}

/** 查看模态框：只读展示标题 + 正文，底部可转入编辑 */
function ViewModal({
  detail,
  onEdit,
  onClose,
}: {
  detail: SoulEntryDetail;
  onEdit: () => void;
  onClose: () => void;
}) {
  return (
    <Modal
      open
      onClose={onClose}
      title={detail.title}
      width={640}
      footer={
        <>
          <Button variant="secondary" onClick={onClose}>
            关闭
          </Button>
          <Button variant="primary" onClick={onEdit}>
            编辑
          </Button>
        </>
      }
    >
      <p className={styles.viewContent}>{detail.content}</p>
    </Modal>
  );
}

/** 新增/编辑共用的条目表单：initial 为空则新增，否则预填编辑 */
function EntryFormModal({
  title,
  initial,
  onSubmit,
  onClose,
}: {
  title: string;
  initial?: SoulEntryDetail;
  onSubmit: (title: string, content: string, agentEditable: boolean) => Promise<void>;
  onClose: () => void;
}) {
  const [titleValue, setTitleValue] = useState(initial?.title ?? '');
  const [contentValue, setContentValue] = useState(initial?.content ?? '');
  const [agentEditable, setAgentEditable] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState('');

  const submit = async () => {
    setError('');
    if (!titleValue.trim()) {
      setError('请填写条目标题');
      return;
    }
    if (!contentValue.trim()) {
      setError('请填写条目内容');
      return;
    }
    setSubmitting(true);
    try {
      await onSubmit(titleValue.trim(), contentValue.trim(), agentEditable);
    } catch (e) {
      setError(String(e));
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Modal
      open
      onClose={onClose}
      title={title}
      width={520}
      footer={
        <>
          <Button variant="secondary" onClick={onClose}>
            取消
          </Button>
          <Button variant="primary" onClick={submit} disabled={submitting}>
            {submitting ? '保存中…' : '保存'}
          </Button>
        </>
      }
    >
      <div className={styles.form}>
        <Input
          label="条目标题"
          value={titleValue}
          placeholder="例如：偏好与习惯"
          onChange={(e) => setTitleValue(e.currentTarget.value)}
        />
        <label className={styles.fieldLabel} htmlFor="entry-content">
          条目内容
        </label>
        <textarea
          id="entry-content"
          className={styles.textarea}
          value={contentValue}
          rows={8}
          placeholder="描述这条内容"
          onChange={(e) => setContentValue(e.currentTarget.value)}
        />
        {!initial && (
          <label className={styles.fieldLabel}>
            <input type="checkbox" checked={agentEditable} onChange={(e) => setAgentEditable(e.currentTarget.checked)} />
            {' '}允许智能体编辑此条目
          </label>
        )}
        {error && <p className={styles.error}>{error}</p>}
      </div>
    </Modal>
  );
}
