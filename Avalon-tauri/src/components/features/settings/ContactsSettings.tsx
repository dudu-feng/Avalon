import { useEffect, useState } from 'react';
import { Badge, Button, Card, ConfirmDialog, Input, Modal, Tabs } from '../../ui';
import { deleteContact, listContacts, reloadContacts, updateContact } from '../../../lib/contactApi';
import type { ChannelView, Contact, ContactChannel, ContactKind } from '../../../types/contact';
import styles from './ContactsSettings.module.css';

const CHANNELS: { key: ContactChannel; label: string }[] = [
  { key: 'feishu', label: '飞书' },
  { key: 'qq', label: 'QQ' },
  { key: 'wecom', label: '企业微信' },
];
const CHANNEL_OPTIONS = CHANNELS.map(({ key, label }) => ({ value: key, label }));
const KIND_OPTIONS = [
  { value: 'user', label: '用户' },
  { value: 'private', label: '私聊' },
  { value: 'group', label: '群聊' },
];
const KIND_LABEL: Record<ContactKind, string> = {
  user: '用户',
  private: '私聊',
  group: '群聊',
};
const NAME_MAX_CHARS = 100;
const REMARK_MAX_CHARS = 4000;

interface EditTarget {
  kind: ContactKind;
  contact: Contact;
  isOwner: boolean;
}

interface DeleteTarget {
  kind: ContactKind;
  contact: Contact;
}

function recordsOf(view: ChannelView, kind: ContactKind): { contact: Contact; isOwner: boolean }[] {
  if (kind === 'user') {
    return [
      ...(view.owner_user ? [{ contact: view.owner_user, isOwner: true }] : []),
      ...view.users.map(contact => ({ contact, isOwner: false })),
    ];
  }
  if (kind === 'private') {
    return [
      ...(view.owner_private ? [{ contact: view.owner_private, isOwner: true }] : []),
      ...view.private_chats.map(contact => ({ contact, isOwner: false })),
    ];
  }
  return view.groups.map(contact => ({ contact, isOwner: false }));
}

function replaceContact(view: ChannelView, kind: ContactKind, updated: Contact): ChannelView {
  const same = (contact: Contact) => contact.id === updated.id;
  if (kind === 'user') {
    return {
      ...view,
      owner_user: view.owner_user && same(view.owner_user) ? updated : view.owner_user,
      users: view.users.map(contact => (same(contact) ? updated : contact)),
    };
  }
  if (kind === 'private') {
    return {
      ...view,
      owner_private: view.owner_private && same(view.owner_private) ? updated : view.owner_private,
      private_chats: view.private_chats.map(contact => (same(contact) ? updated : contact)),
    };
  }
  return {
    ...view,
    groups: view.groups.map(contact => (same(contact) ? updated : contact)),
  };
}

/**
 * 按渠道管理通讯录：浏览用户、私聊和群聊，搜索名称 / 原始 ID / 备注，编辑名称和备注，
 * 删除普通记录。主人绑定与解绑统一在对应渠道设置中完成。
 */
export function ContactsSettings() {
  const [channel, setChannel] = useState<ContactChannel>('feishu');
  const [kind, setKind] = useState<ContactKind>('user');
  const [view, setView] = useState<ChannelView | null>(null);
  const [query, setQuery] = useState('');
  const [reload, setReload] = useState(0);
  const [loading, setLoading] = useState(false);
  const [recovering, setRecovering] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

  const [editing, setEditing] = useState<EditTarget | null>(null);
  const [draftName, setDraftName] = useState('');
  const [draftRemark, setDraftRemark] = useState('');
  const [saving, setSaving] = useState(false);
  const [confirmDiscard, setConfirmDiscard] = useState(false);
  const [deleting, setDeleting] = useState<DeleteTarget | null>(null);

  const channelLabel = CHANNELS.find(item => item.key === channel)?.label ?? channel;
  const status = view?.status;
  const legacyVersion = status?.legacy_version;
  const recoveryRequired = status?.recovery_required ?? false;
  const blocked = Boolean(status && (recoveryRequired || legacyVersion));

  useEffect(() => {
    let alive = true;
    setLoading(true);
    setError(null);
    void (async () => {
      try {
        const res = await listContacts(channel);
        if (alive) setView(res);
      } catch (e) {
        if (alive) setError(String(e));
      } finally {
        if (alive) setLoading(false);
      }
    })();
    return () => { alive = false; };
  }, [channel, reload]);

  const all = view ? recordsOf(view, kind) : [];
  const needle = query.trim().toLowerCase();
  const filtered = needle
    ? all.filter(({ contact }) =>
      contact.name.toLowerCase().includes(needle)
      || contact.id.toLowerCase().includes(needle)
      || contact.remark.toLowerCase().includes(needle))
    : all;
  const editingDirty = Boolean(editing && (
    draftName.trim() !== editing.contact.name || draftRemark !== editing.contact.remark
  ));

  function switchChannel(next: string) {
    if (next === channel) return;
    setChannel(next as ContactChannel);
    setView(null);
    setEditing(null);
    setDeleting(null);
    setError(null);
    setNotice(null);
  }

  function openEdit(kind: ContactKind, contact: Contact, isOwner: boolean) {
    setEditing({ kind, contact, isOwner });
    setDraftName(contact.name);
    setDraftRemark(contact.remark);
    setError(null);
    setNotice(null);
  }

  function requestCloseEdit() {
    if (saving) return;
    setError(null);
    if (editingDirty) {
      setConfirmDiscard(true);
      return;
    }
    setEditing(null);
  }

  async function handleSave() {
    if (!editing || !editingDirty || blocked || saving) return;
    const name = draftName.trim();
    if (!name) return;
    setSaving(true);
    setError(null);
    setNotice(null);
    try {
      const updated = await updateContact(channel, editing.kind, editing.contact.id, {
        ...(name !== editing.contact.name && { name }),
        ...(draftRemark !== editing.contact.remark && { remark: draftRemark }),
      });
      setView(prev => (prev ? replaceContact(prev, editing.kind, updated) : prev));
      setEditing(null);
      setNotice(`已保存：${updated.name}`);
    } catch (e) {
      setError(String(e));
    } finally {
      setSaving(false);
    }
  }

  async function handleDelete() {
    if (!deleting || blocked) return;
    const target = deleting;
    setDeleting(null);
    setError(null);
    setNotice(null);
    try {
      await deleteContact(channel, target.kind, target.contact.id);
      setNotice(`已删除：${target.contact.name}`);
      setReload(n => n + 1);
    } catch (e) {
      setError(String(e));
    }
  }

  async function handleReload() {
    setRecovering(true);
    setError(null);
    setNotice(null);
    try {
      await reloadContacts();
      setNotice('已重新读取通讯录');
    } catch (e) {
      setError(String(e));
    } finally {
      setReload(n => n + 1);
      setRecovering(false);
    }
  }

  if (legacyVersion) {
    return (
      <Card eyebrow="渠道" title="通讯录" description="按渠道管理用户、私聊与群聊。">
        <div role="status" className={styles.noticeBox}>
          <p className={styles.warning}>
            通讯录仍是旧版结构（version={legacyVersion}），转换前不会登记新消息、绑定主人或接受编辑。
            请前往「设置 → 数据维护」先备份原件并转换通讯录，完成后点击下方按钮重新读取。
          </p>
          {status?.file_path && <p className={styles.id}>{status.file_path}</p>}
          <Button variant="secondary" disabled={recovering} onClick={() => void handleReload()}>
            {recovering ? '读取中…' : '重新读取'}
          </Button>
          {error && <p className={styles.error}>{error}</p>}
          {notice && <p className={styles.notice}>{notice}</p>}
        </div>
      </Card>
    );
  }

  return (
    <Card
      eyebrow="渠道"
      title="通讯录"
      description="按渠道浏览用户、私聊和群聊，维护名称与备注。主人身份只能在对应渠道设置中通过配对码绑定或解绑。"
    >
      {recoveryRequired && (
        <div role="status">
          <p className={styles.error}>
            通讯录待恢复：读取原文件失败，已暂停自动登记、主人绑定和资料修改。
            原始材料已保留，请先备份主文件及同目录的 .bad 文件，再修复以下主文件并重新读取。
          </p>
          <p className={styles.id}>{status?.file_path}</p>
          <p className={styles.hint}>不会自动选择备份或根据联系人猜测主人。主文件缺失时，请先恢复到上述位置。</p>
          <Button variant="secondary" disabled={recovering || loading} onClick={() => void handleReload()}>
            {recovering ? '读取中…' : '重新读取修复文件'}
          </Button>
        </div>
      )}

      <div className={styles.channelBar}>
        <Tabs options={CHANNEL_OPTIONS} value={channel} onChange={switchChannel} />
        {view?.bot_id && <span className={styles.scope}>当前机器人范围：{view.bot_id}</span>}
      </div>

      <div className={styles.kindBar}>
        <Tabs options={KIND_OPTIONS} value={kind} onChange={value => setKind(value as ContactKind)} />
      </div>

      <div className={styles.toolbar}>
        <Input
          className={styles.search}
          placeholder="按名称 / 原始 ID / 备注搜索"
          value={query}
          onChange={e => setQuery(e.currentTarget.value)}
        />
        <Button variant="secondary" onClick={() => setReload(n => n + 1)} disabled={loading || recovering}>
          {loading ? '刷新中…' : '刷新'}
        </Button>
      </div>

      <p className={styles.meta}>
        {channelLabel} · {KIND_LABEL[kind]}，共 {all.length} 条
        {needle && `，匹配 ${filtered.length} 条`}
        {loading && view && ' · 正在更新…'}
      </p>

      {!editing && error && <p className={styles.error}>{error}</p>}
      {notice && <p className={styles.notice}>{notice}</p>}

      {!blocked && kind === 'user' && !view?.owner_user && (
        <p className={styles.emptyHint}>
          该渠道尚未绑定主人。请到{channelLabel}设置生成配对码，并用本人账号私聊发送 /bind &lt;配对码&gt;。
        </p>
      )}
      {!blocked && kind === 'private' && (
        <p className={styles.emptyHint}>
          {view?.owner_private
            ? '主人私聊已登记。'
            : view?.bound
              ? '主人私聊尚未登记，等待已绑定主人的真实私聊消息自动补齐，不会从普通私聊推测。'
              : '尚未绑定主人，暂无主人私聊。'}
        </p>
      )}
      {!blocked && kind === 'group' && all.length === 0 && (
        <p className={styles.emptyHint}>该渠道暂无群聊记录。机器人收到群消息后会自动登记。</p>
      )}

      {blocked ? (
        <p className={styles.hint}>待恢复或待转换期间暂不显示和修改原通讯录内容。</p>
      ) : loading && !view ? (
        <p className={styles.hint}>正在读取通讯录…</p>
      ) : filtered.length === 0 ? (
        <p className={styles.hint}>
          {needle
            ? `当前分类没有匹配「${query.trim()}」的记录。`
            : kind === 'user' && !view?.owner_user
              ? '暂无普通用户记录。收到渠道消息后会自动登记。'
              : kind === 'private' && !view?.owner_private && view?.private_chats.length === 0
                ? '暂无其他私聊记录。'
                : `暂无${KIND_LABEL[kind]}记录。`}
        </p>
      ) : (
        <ul className={styles.list}>
          {filtered.map(({ contact, isOwner }) => (
            <li key={`${kind}:${contact.id}`} className={styles.item}>
              <div className={styles.itemHead}>
                <div className={styles.identity}>
                  {isOwner && (
                    <Badge variant="filled">{kind === 'user' ? '主人' : '主人私聊'}</Badge>
                  )}
                  <span className={styles.name}>{contact.name}</span>
                  <span className={styles.id}>{contact.id}</span>
                </div>
                <div className={styles.actions}>
                  <Button variant="secondary" size="sm" onClick={() => openEdit(kind, contact, isOwner)}>
                    编辑
                  </Button>
                  {!isOwner && (
                    <Button variant="danger" size="sm" onClick={() => setDeleting({ kind, contact })}>
                      删除
                    </Button>
                  )}
                </div>
              </div>
              <p className={styles.remark}>{contact.remark || '暂无备注'}</p>
            </li>
          ))}
        </ul>
      )}

      <p className={styles.hint}>
        删除只影响所选普通记录；再次收到对应消息时会自动登记，历史不受影响。主人与主人私聊没有删除入口，需到{channelLabel}设置中解绑。
        普通用户不能在通讯录中升级为主人，也不能替换主人账号。
      </p>

      <Modal
        open={Boolean(editing)}
        onClose={requestCloseEdit}
        title={editing ? `编辑${KIND_LABEL[editing.kind]}：${editing.contact.name}` : '编辑通讯录'}
        description={editing ? `${channelLabel} · ${editing.contact.id}` : undefined}
        width={560}
        footer={
          <>
            <Button variant="secondary" onClick={requestCloseEdit} disabled={saving}>
              取消
            </Button>
            <Button onClick={() => void handleSave()} disabled={saving || blocked || !editingDirty || !draftName.trim()}>
              {saving ? '保存中…' : '保存'}
            </Button>
          </>
        }
      >
        {error && <p role="alert" className={styles.error}>{error}</p>}
        <p className={styles.fieldLabel}>
          渠道：{channelLabel} · 类型：{KIND_LABEL[editing?.kind ?? kind]}
          {editing?.isOwner ? (editing.kind === 'user' ? '（主人）' : '（主人私聊）') : ''}
        </p>
        <Input
          label="名称 name"
          value={draftName}
          maxLength={NAME_MAX_CHARS}
          onChange={e => setDraftName(e.currentTarget.value)}
        />
        <p className={styles.hint}>名称不能为空，不能使用系统自动代称格式（类型-YYYYMMDD-序号），也不能包含换行或控制字符。</p>
        <div className={styles.field}>
          <label className={styles.fieldLabel} htmlFor="contact-remark">备注 remark</label>
          <textarea
            id="contact-remark"
            className={styles.textarea}
            value={draftRemark}
            maxLength={REMARK_MAX_CHARS}
            placeholder="可填写用于识别该联系人或会话的备注，留空表示清空"
            onChange={e => setDraftRemark(e.currentTarget.value)}
          />
        </div>
        <p className={styles.hint}>名称和备注只用于识别与理解；来源行只展示名称，不展示备注。</p>
      </Modal>

      <ConfirmDialog
        open={confirmDiscard}
        title="放弃未保存的修改？"
        description="当前名称或备注尚未保存，关闭后草稿将丢失。"
        confirmText="放弃修改"
        danger
        onCancel={() => setConfirmDiscard(false)}
        onConfirm={() => { setConfirmDiscard(false); setEditing(null); }}
      />

      <ConfirmDialog
        open={Boolean(deleting)}
        title={deleting ? `删除${KIND_LABEL[deleting.kind]}？` : '删除记录'}
        description={deleting
          ? `将删除「${deleting.contact.name}」（${deleting.contact.id}）。只影响这条普通记录；再次收到对应消息时会自动登记，历史不受影响。`
          : ''}
        confirmText="删除"
        danger
        onCancel={() => setDeleting(null)}
        onConfirm={() => void handleDelete()}
      />
    </Card>
  );
}
