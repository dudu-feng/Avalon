import { useEffect, useState, type FormEvent } from 'react';
import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';
import { Button, Input, Modal } from '../../components/ui';
import {
  copyDiaryToSoul, createDiaryEntry, deleteDiaryEntry, getDiaryEntry, getFullDiaryEntry,
  listDiaryPage, updateDiaryEntry,
} from '../../lib/diaryApi';
import type { DiaryDetail, DiaryEntry, DiaryPage } from '../../types/diary';
import type { EntryCategory } from '../../types/soul';
import { diaryDate, diaryDateRange } from './diaryDates';
import styles from './SoulPage.module.css';

const EMPTY_FILTER = { query: '', from: undefined, to: undefined } as {
  query: string; from?: string; to?: string;
};

function DiaryMarkdown({ content }: { content: string }) {
  return (
    <div className={styles.diaryMarkdown}>
      <ReactMarkdown
        skipHtml
        remarkPlugins={[remarkGfm]}
        components={{
          // 历史记录是本地资料；预览不自动请求外部资源，也不跳转。
          img: ({ alt }) => <span>［图片{alt ? `：${alt}` : ''}］</span>,
          a: ({ children }) => <span>{children}</span>,
        }}
      >{content}</ReactMarkdown>
    </div>
  );
}

export function DiaryPanel() {
  const [query, setQuery] = useState('');
  const [start, setStart] = useState('');
  const [end, setEnd] = useState('');
  const [filter, setFilter] = useState(EMPTY_FILTER);
  const [page, setPage] = useState(1);
  const [refresh, setRefresh] = useState(0);
  const [data, setData] = useState<DiaryPage | null>(null);
  const [loading, setLoading] = useState(true);
  const [filterError, setFilterError] = useState('');
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const [selected, setSelected] = useState<DiaryEntry | 'new' | null>(null);

  useEffect(() => {
    let current = true;
    setLoading(true);
    setError('');
    setData(null);
    listDiaryPage(filter.query, page, filter.from, filter.to).then((result) => {
      if (current) setData(result);
    }).catch((reason: unknown) => {
      if (current) setError(String(reason));
    }).finally(() => {
      if (current) setLoading(false);
    });
    return () => { current = false; };
  }, [filter, page, refresh]);

  const search = (event: FormEvent) => {
    event.preventDefault();
    try {
      const range = diaryDateRange(start, end);
      setFilter({ query: query.trim(), ...range });
      setFilterError('');
      setPage(1);
    } catch (reason) {
      setFilterError(String(reason instanceof Error ? reason.message : reason));
    }
  };

  const reset = () => {
    setFilter(EMPTY_FILTER);
    setQuery('');
    setStart('');
    setEnd('');
    setFilterError('');
    setPage(1);
  };

  return (
    <section aria-label="日记">
      <div className={styles.diaryHeading}>
        <div>
          <h2>经历与进展</h2>
          <p>按需查阅，不进入核心提示词。</p>
        </div>
        <Button variant="primary" onClick={() => { setNotice(''); setSelected('new'); }}>新增日记</Button>
      </div>
      <form className={styles.diaryFilters} onSubmit={search}>
        <Input label="关键词" type="search" value={query} placeholder="搜索标题或正文" onChange={(e) => setQuery(e.currentTarget.value)} />
        <Input label="开始日期" type="date" value={start} onChange={(e) => setStart(e.currentTarget.value)} />
        <Input label="结束日期" type="date" value={end} onChange={(e) => setEnd(e.currentTarget.value)} />
        <div className={styles.inlineActions}>
          <Button type="submit" variant="primary">查找</Button>
          <Button type="button" variant="secondary" onClick={reset}>清除</Button>
        </div>
      </form>
      {filterError && <p role="alert" className={styles.error}>{filterError}</p>}
      {notice && <p role="status" className={styles.diaryMeta}>{notice}</p>}
      {error && <p role="alert" className={styles.error}>{error}{' '}<button type="button" onClick={() => setRefresh((n) => n + 1)}>重试</button></p>}
      <p className={styles.diaryMeta} aria-live="polite">
        {loading ? '正在读取日记…' : data ? `${data.total} 条${filter.query ? '搜索结果' : '日记'}` : ''}
        {!!data?.skipped_count && `；${data.skipped_count} 条正文不可读，未参与搜索`}
      </p>
      {data && data.items.length === 0 && (
        <p className={styles.diaryEmpty}>{filter.query || filter.from || filter.to ? '没有符合条件的日记。试试其他关键词，或清除日期筛选。' : page > 1 ? '这一页已没有日记。请返回上一页。' : '还没有日记。可新增一条，或在核心提示词中迁移旧条目。'}</p>
      )}
      {data && data.items.length > 0 && (
        <ul className={styles.diaryIndex} aria-label={filter.query ? '搜索结果' : '按创建时间排列的日记'}>
          {data.items.map((entry) => (
            <li key={entry.id}>
              <button type="button" className={styles.diaryRow} onClick={() => { setNotice(''); setSelected(entry); }}>
                <time className={styles.diaryDate} dateTime={entry.created_at ?? undefined}>
                  {diaryDate(entry.created_at)}
                </time>
                <span className={styles.diaryRowText}>
                  <strong>{entry.title}</strong>
                  {entry.excerpt && <span>{entry.excerpt}</span>}
                </span>
              </button>
            </li>
          ))}
        </ul>
      )}
      {(page > 1 || data?.has_more) && (
        <nav className={styles.toolbar} aria-label="日记分页">
          <Button size="sm" variant="secondary" onClick={() => setPage(page - 1)} disabled={page <= 1 || loading}>上一页</Button>
          <span className={styles.summary}>第 {page} 页</span>
          <Button size="sm" variant="secondary" onClick={() => setPage(page + 1)} disabled={!data?.has_more || loading}>下一页</Button>
        </nav>
      )}
      {selected && <DiaryModal key={selected === 'new' ? selected : selected.id} entry={selected === 'new' ? undefined : selected}
        onClose={() => setSelected(null)} onSaved={(message, changed) => {
          setSelected(null);
          setNotice(message);
          if (changed) { setPage(1); setRefresh((n) => n + 1); }
        }} />}
    </section>
  );
}

type Mode = 'view' | 'edit' | 'copy' | 'delete';

function DiaryModal({ entry, onClose, onSaved }: {
  entry?: DiaryEntry;
  onClose: () => void;
  onSaved: (message: string, changed: boolean) => void;
}) {
  const [mode, setMode] = useState<Mode>(entry ? 'view' : 'edit');
  const [detail, setDetail] = useState<DiaryDetail | null>(null);
  const [title, setTitle] = useState('');
  const [content, setContent] = useState('');
  const [category, setCategory] = useState<EntryCategory>('soul');
  const [busy, setBusy] = useState(!!entry);
  const [error, setError] = useState('');
  const [reload, setReload] = useState(0);

  useEffect(() => {
    if (!entry) return;
    let current = true;
    setBusy(true);
    setDetail(null);
    setError('');
    getDiaryEntry(entry.id).then((result) => {
      if (current) setDetail(result);
    }).catch((reason: unknown) => {
      if (current) setError(String(reason));
    }).finally(() => {
      if (current) setBusy(false);
    });
    return () => { current = false; };
  }, [entry, reload]);

  const run = async (action: () => Promise<void>) => {
    if (busy) return;
    setBusy(true);
    setError('');
    try { await action(); } catch (reason) { setError(String(reason)); } finally { setBusy(false); }
  };

  const loadMore = () => run(async () => {
    if (!detail || detail.next_offset === null) return;
    const next = await getDiaryEntry(detail.id, detail.next_offset, detail.revision);
    setDetail({ ...next, content: detail.content + next.content });
  });

  const prepare = (nextMode: 'edit' | 'copy') => run(async () => {
    if (!detail) return;
    const full = detail.next_offset === null ? detail : await getFullDiaryEntry(detail.id, detail.revision);
    setDetail(full);
    setTitle(full.title);
    setContent(full.content);
    setMode(nextMode);
  });

  const save = () => run(async () => {
    if (!title.trim() || !content.trim()) throw new Error('请填写标题和正文');
    if (detail) {
      const result = await updateDiaryEntry(detail.id, detail.revision, title, content);
      onSaved(result.changed ? '日记已保存。' : '日记没有改动。', result.changed);
    } else {
      await createDiaryEntry(title, content);
      onSaved('日记已新增。', true);
    }
  });

  const copy = () => run(async () => {
    if (!detail) return;
    await copyDiaryToSoul(detail.id, detail.revision, category);
    onSaved('已复制为停用、锁定的核心条目。原日记仍保留。', false);
  });

  const remove = () => run(async () => {
    if (!detail) return;
    await deleteDiaryEntry(detail.id, detail.revision);
    onSaved('日记已移至回收目录。', true);
  });

  const cancelMode = () => { setMode('view'); setError(''); };
  const close = () => { if (!busy || (mode === 'view' && !detail)) onClose(); };

  return (
    <Modal open onClose={close} width={700}
      title={mode === 'edit' ? (entry ? '编辑日记' : '新增日记') : mode === 'copy' ? '复制为核心条目' : mode === 'delete' ? '删除日记' : detail?.title ?? entry?.title}
      footer={mode === 'view' ? <>
        <Button variant="secondary" onClick={close}>关闭</Button>
        {detail && <>
          <Button variant="danger" disabled={busy} onClick={() => { setError(''); setMode('delete'); }}>删除</Button>
          <Button variant="secondary" disabled={busy} onClick={() => void prepare('copy')}>复制为核心</Button>
          <Button variant="primary" disabled={busy} onClick={() => void prepare('edit')}>编辑</Button>
        </>}
      </> : <>
        <Button variant="secondary" disabled={busy} onClick={entry ? cancelMode : onClose}>{entry ? '返回日记' : '取消'}</Button>
        <Button variant={mode === 'delete' ? 'danger' : 'primary'} disabled={busy}
          onClick={() => void (mode === 'edit' ? save() : mode === 'copy' ? copy() : remove())}>
          {busy ? '处理中…' : mode === 'edit' ? '保存' : mode === 'copy' ? '复制为停用核心' : '移至回收目录'}
        </Button>
      </>}>
      {mode === 'view' && detail && <>
        <p className={styles.diaryMeta}>
          {detail.created_at ? `创建于 ${diaryDate(detail.created_at, true)}` : '原创建时间未知'}
          {detail.imported_at && `；导入于 ${diaryDate(detail.imported_at, true)}`}
          {`；${detail.total_chars} 字符`}
        </p>
        <DiaryMarkdown content={detail.content} />
        {detail.next_offset !== null && <div className={styles.toolbar}>
          <span className={styles.summary}>已读 {detail.next_offset} / {detail.total_chars} 字符</span>
          <Button variant="secondary" disabled={busy} onClick={() => void loadMore()}>继续读取</Button>
        </div>}
      </>}
      {mode === 'view' && busy && <p role="status" className={styles.diaryMeta}>正在读取正文…</p>}
      {mode === 'edit' && <div className={styles.form}>
        <Input label="标题" value={title} onChange={(e) => setTitle(e.currentTarget.value)} />
        <label className={styles.fieldLabel} htmlFor="diary-content">正文（Markdown）</label>
        <textarea id="diary-content" className={styles.textarea} rows={10} value={content} onChange={(e) => setContent(e.currentTarget.value)} />
      </div>}
      {mode === 'copy' && detail && <div className={styles.form}>
        <p className={styles.diaryMeta}>原日记保留。新条目默认停用且不允许智能体编辑，手动启用后才会进入提示词。</p>
        <label className={styles.fieldLabel} htmlFor="diary-copy-category">核心分类</label>
        <select id="diary-copy-category" className={styles.categorySelect} value={category} onChange={(e) => setCategory(e.currentTarget.value as EntryCategory)}>
          <option value="soul">灵魂</option><option value="profile">用户画像</option>
        </select>
        <strong>{detail.title}</strong>
        <pre className={styles.diaryRaw}>{detail.content}</pre>
      </div>}
      {mode === 'delete' && detail && <p>将「{detail.title}」移至回收目录？列表与搜索将不再展示这条日记。</p>}
      {error && <div role="alert" className={styles.error}>
        {error}
        {mode === 'view' && <Button size="sm" variant="secondary" disabled={busy} onClick={() => setReload((n) => n + 1)}>重新读取</Button>}
      </div>}
    </Modal>
  );
}
