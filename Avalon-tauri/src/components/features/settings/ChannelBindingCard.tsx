import { useCallback, useEffect, useRef, useState } from 'react';
import { Badge, Button, Card, ConfirmDialog } from '../../ui';
import { getChannelBinding, pairChannel, unbindChannel } from '../../../lib/channelApi';
import type { ChannelBinding, ChannelStatus } from '../../../types/config';
import styles from './FeishuSettings.module.css';

const POLL_MS = 3000;

type BindingSnapshot = { value: ChannelBinding; expiresAt: number; hadCode: boolean };

export interface ChannelBindingCardProps {
  channel: 'feishu' | 'qq' | 'wecom';
  label: string;
  status: ChannelStatus | null;
  dirty: boolean;
}

/** 三个渠道统一的主人配对与解绑入口。 */
export function ChannelBindingCard({ channel, label, status, dirty }: ChannelBindingCardProps) {
  const [binding, setBinding] = useState<BindingSnapshot | null>(null);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [queryError, setQueryError] = useState(false);
  const [confirmUnbind, setConfirmUnbind] = useState(false);
  const [now, setNow] = useState(() => Date.now());
  const alive = useRef(false);
  const acting = useRef(false);
  const revision = useRef(0);

  const acceptBinding = useCallback((value: ChannelBinding) => {
    const receivedAt = Date.now();
    setNow(receivedAt);
    setBinding(previous => ({
      value,
      expiresAt: value.code ? receivedAt + Math.max(0, Math.min(300, value.expires_in)) * 1000 : 0,
      hadCode: !value.bound && (!!value.code || !!previous?.hadCode),
    }));
  }, []);

  const refresh = useCallback(async () => {
    const version = ++revision.current;
    try {
      const current = await getChannelBinding(channel);
      if (!alive.current || version !== revision.current) return;
      acceptBinding(current);
      setQueryError(false);
    } catch {
      if (!alive.current || version !== revision.current) return;
      setBinding(null);
      setQueryError(true);
    }
  }, [acceptBinding, channel]);

  useEffect(() => {
    alive.current = true;
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout>;
    const poll = async () => {
      if (!acting.current) await refresh();
      if (!cancelled) timer = setTimeout(() => void poll(), POLL_MS);
    };
    setBinding(null);
    setNotice(null);
    setQueryError(false);
    void poll();
    return () => {
      cancelled = true;
      alive.current = false;
      revision.current++;
      clearTimeout(timer);
    };
  }, [refresh]);

  const code = binding?.value.code;
  const expiresAt = binding?.expiresAt ?? 0;
  useEffect(() => {
    if (!code || expiresAt <= Date.now()) return;
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [code, expiresAt]);

  async function run(action: 'pair' | 'unbind') {
    if (acting.current || (dirty && action === 'pair')) return;
    acting.current = true;
    revision.current++;
    setBusy(true);
    setNotice(null);
    try {
      if (action === 'pair') {
        const next = await pairChannel(channel);
        if (alive.current) acceptBinding(next);
      } else {
        await unbindChannel(channel);
      }
      if (alive.current) {
        setNotice(action === 'pair'
          ? `请在${label}机器人私聊中发送下方配对命令。`
          : '已解绑主人，原主人记录已删除。');
      }
    } catch {
      // 不记录或回显原始 IPC 错误，避免意外包含凭据或配对信息。
      if (alive.current) setNotice('操作失败，请核对已保存的配置与渠道状态后重试。');
    } finally {
      if (alive.current) await refresh();
      acting.current = false;
      if (alive.current) setBusy(false);
    }
  }

  const bound = binding?.value.bound ?? false;
  const remaining = Math.max(0, Math.ceil((expiresAt - now) / 1000));
  const validCode = !!code && remaining > 0 && status?.state === 'running' && !bound;

  return (
    <>
      <Card
        eyebrow={label}
        title="主人绑定"
        description="绑定状态来自当前已保存的渠道配置。普通私聊不会自动绑定，请先生成配对码并在私聊发送绑定指令。"
      >
        <div className={styles.statusRow}>
          <div>
            <Badge variant={bound ? 'filled' : 'muted'}>{!binding ? '查询中…' : bound ? '已绑定主人' : '未绑定主人'}</Badge>
            {bound && <p className={styles.hint}>主人 ID：{binding?.value.owner_id ?? '暂不可用'}</p>}
          </div>
          {bound ? (
            <Button variant="secondary" size="sm" disabled={busy} onClick={() => setConfirmUnbind(true)}>解绑主人</Button>
          ) : (
            <Button
              variant="secondary"
              size="sm"
              disabled={busy || dirty || !binding || status?.state !== 'running'}
              onClick={() => void run('pair')}
            >
              {validCode ? '重新生成配对码' : '绑定主人'}
            </Button>
          )}
        </div>
        {queryError && <p className={styles.error} role="alert">暂时无法读取绑定状态，正在重试。</p>}
        {notice && <p className={styles.notice} role="status">{notice}</p>}
        {validCode ? (
          <>
            <p className={styles.hint}>请在{label}私聊中发送：<code>/bind {code}</code></p>
            <p className={styles.hint}>配对码 5 分钟内有效，剩余 {Math.floor(remaining / 60)} 分 {remaining % 60} 秒。成功后自动刷新绑定状态。</p>
          </>
        ) : binding?.hadCode && !bound ? (
          <p className={styles.hint} role="status">配对码已过期或已失效，请连接后重新生成配对码。</p>
        ) : !bound && <p className={styles.hint}>点击「绑定主人」，生成 5 分钟有效的一次性配对码。</p>}
        {dirty && <p className={styles.hint}>有未保存的改动。配对使用已保存的配置，请先点右上角「保存配置」；仍可解绑主人。</p>}
        <p className={styles.hint}>
          请先生成配对码，将 <code>/bind &lt;配对码&gt;</code> 作为首次私聊消息发送。
          如果该账号已作为普通用户登记，包括曾在群里发言并使用相同平台 ID，不能直接绑定为主人。
        </p>
        <p className={styles.hint}>
          解绑会删除该渠道的主人用户和主人私聊两条记录，不降级为普通用户，也不删除其他联系人或历史。
          解绑后原主人再次发送普通消息时会按普通用户自动登记，此后不能升级为主人。更换主人须先解绑再配对。
        </p>
        <p className={styles.hint}>主人的名称和备注可在「设置 → 通讯录」维护，绑定身份只能在对应渠道设置中变更。</p>
      </Card>
      <ConfirmDialog
        open={confirmUnbind}
        title={`解绑${label}主人`}
        description="解绑后将删除该渠道的主人用户和主人私聊，原主人的后续普通消息会按普通消息自动登记，旧授权失效；不会保留主人身份。重新使用时须重新生成配对码并完成私聊配对。"
        confirmText="解绑主人"
        danger
        onCancel={() => setConfirmUnbind(false)}
        onConfirm={() => { setConfirmUnbind(false); void run('unbind'); }}
      />
    </>
  );
}
