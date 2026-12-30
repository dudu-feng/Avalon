import { useCallback, useEffect, useRef, useState } from 'react';
import { Badge, Button, Card, ConfirmDialog, Dropdown, Input } from '../../ui';
import { getWecomBinding, getWecomStatus, pairWecom, startWecom, stopWecom, unbindWecom } from '../../../lib/channelApi';
import type { BadgeVariant } from '../../../types';
import type { ChannelStatus, WecomBinding, WecomConfig } from '../../../types/config';
import styles from './FeishuSettings.module.css';

export interface WecomSettingsProps {
  config: WecomConfig;
  onChange: (next: WecomConfig) => void;
  dirty: boolean;
}

const ENABLED_OPTIONS = [
  { value: 'true', label: '启用（随应用自动连接）' },
  { value: 'false', label: '停用' },
];
const THINKING_OPTIONS = [
  { value: 'false', label: '关闭（默认）' },
  { value: 'true', label: '开启' },
];
const POLL_MS = 3000;

function describe(status: ChannelStatus | null): { label: string; variant: BadgeVariant } {
  switch (status?.state) {
    case 'running': return { label: '运行中', variant: 'filled' };
    case 'connecting': return { label: '连接中…', variant: 'outline' };
    case 'reconnecting': return { label: '重连中…', variant: 'outline' };
    case 'stopped': return { label: '已停止', variant: 'muted' };
    case 'disabled': return { label: '未启用', variant: 'muted' };
    case 'error': return { label: '连接错误', variant: 'outline' };
    default: return { label: '查询中…', variant: 'muted' };
  }
}

type BindingSnapshot = { value: WecomBinding; expiresAt: number; hadCode: boolean };

/** 只轮询本地状态；连接和生成配对码必须由用户显式触发。 */
export function WecomSettings({ config, onChange, dirty }: WecomSettingsProps) {
  const [status, setStatus] = useState<ChannelStatus | null>(null);
  const [binding, setBinding] = useState<BindingSnapshot | null>(null);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [queryError, setQueryError] = useState(false);
  const [confirmUnbind, setConfirmUnbind] = useState(false);
  const [now, setNow] = useState(() => Date.now());
  const alive = useRef(false);
  const acting = useRef(false);
  const revision = useRef(0);

  const acceptBinding = useCallback((value: WecomBinding) => {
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
    const [currentStatus, currentBinding] = await Promise.allSettled([getWecomStatus(), getWecomBinding()]);
    if (!alive.current || version !== revision.current) return;
    setStatus(currentStatus.status === 'fulfilled' ? currentStatus.value : null);
    if (currentBinding.status === 'fulfilled') acceptBinding(currentBinding.value);
    else setBinding(null);
    setQueryError(currentStatus.status === 'rejected' || currentBinding.status === 'rejected');
  }, [acceptBinding]);

  useEffect(() => {
    alive.current = true;
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout>;
    const poll = async () => {
      if (!acting.current) await refresh();
      if (!cancelled) timer = setTimeout(() => void poll(), POLL_MS);
    };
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

  async function run(action: 'start' | 'stop' | 'pair' | 'unbind') {
    if (acting.current || (dirty && (action === 'start' || action === 'pair'))) return;
    acting.current = true;
    revision.current++; // 忽略操作前尚未返回的轮询。
    setBusy(true);
    setNotice(null);
    try {
      if (action === 'pair') {
        const next = await pairWecom();
        if (alive.current) acceptBinding(next);
      } else if (action === 'start') await startWecom();
      else if (action === 'stop') await stopWecom();
      else await unbindWecom();
      if (alive.current) setNotice({ start: '连接请求已完成，请核对运行状态。', stop: '已停止。', pair: '请在机器人私聊中发送下方配对命令。', unbind: '已解绑主人。' }[action]);
    } catch {
      // 不记录或回显原始 IPC 错误，避免意外包含凭据或配对信息。
      if (alive.current) setNotice('操作失败，请核对已保存的配置与渠道状态后重试。');
    } finally {
      if (alive.current) await refresh();
      acting.current = false;
      if (alive.current) setBusy(false);
    }
  }

  const { label, variant } = describe(status);
  const active = status?.state === 'running' || status?.state === 'connecting' || status?.state === 'reconnecting';
  const canConnect = config.enabled && !!config.bot_id.trim() && !!config.secret.trim();
  const remaining = Math.max(0, Math.ceil((expiresAt - now) / 1000));
  const validCode = !!code && remaining > 0 && status?.state === 'running' && !binding?.value.bound;

  return (
    <>
      <Card eyebrow="企业微信" title="连接状态" description="智能机器人 WebSocket 长连接，无需公网回调地址。私聊支持文字、引用、语音转写、图片和文件，群聊中可 @ 机器人提问。">
        <div className={styles.statusRow}>
          <Badge variant={variant}>{label}</Badge>
          <div className={styles.statusActions}>
            <Button variant="primary" size="sm" disabled={busy || dirty || !canConnect || !status} onClick={() => void run('start')}>
              {active ? '检查连接' : '连接'}
            </Button>
            {active && <Button variant="secondary" size="sm" disabled={busy} onClick={() => void run('stop')}>停止</Button>}
          </div>
        </div>
        {status?.state === 'error' && <p className={styles.error} role="alert">{config.secret ? status.message.split(config.secret).join('（密钥已隐藏）') : status.message}</p>}
        {queryError && <p className={styles.error} role="alert">暂时无法读取企微状态，正在重试。</p>}
        {notice && <p className={styles.notice} role="status">{notice}</p>}
        {dirty && <p className={styles.hint}>有未保存的改动。连接与配对使用已保存的配置，请先点右上角「保存配置」。仍可停止当前连接或解绑主人。</p>}
        {!dirty && !canConnect && <p className={styles.hint}>请启用企业微信并填写 Bot ID 与 Secret，保存配置后连接。</p>}
        {!dirty && active && <p className={styles.hint}>启用状态或凭据变更并保存后，若渠道在线会自动更新连接；修改思考展示或附件回复选项会直接生效，不中断连接。配置未变更时「检查连接」不会主动重连。</p>}
        <p className={styles.hint}>私聊与群聊均可使用，群聊需 @ 机器人。群聊和成员私聊与桌面共享主会话，主人在群聊中保留主人身份，思考过程展示跟随设置。</p>
      </Card>

      <Card eyebrow="凭证" title="企业微信智能机器人" description="在企业微信智能机器人管理中取得 Bot ID 和 Secret。">
        <div className={styles.grid}>
          <Dropdown label="启用状态 enabled" options={ENABLED_OPTIONS} value={String(config.enabled)} onChange={value => onChange({ ...config, enabled: value === 'true' })} />
          <Input label="Bot ID bot_id" value={config.bot_id} onChange={event => onChange({ ...config, bot_id: event.currentTarget.value })} />
          <Input label="Secret secret" type="password" autoComplete="new-password" value={config.secret} onChange={event => onChange({ ...config, secret: event.currentTarget.value })} />
          <Dropdown label="展示思考过程 show_thinking" options={THINKING_OPTIONS} value={String(config.show_thinking ?? false)} onChange={value => onChange({ ...config, show_thinking: value === 'true' })} />
          <Dropdown label="回复附带图片和文件 reply_attachments" options={THINKING_OPTIONS} value={String(config.reply_attachments ?? false)} onChange={value => onChange({ ...config, reply_attachments: value === 'true' })} />
        </div>
        <p className={styles.hint}>开启后，主人可在私聊或群聊中要求机器人随回复发送图片和文件。群内所有成员都能看到附件。每次最多 4 份，每份不超过 10 MiB。此开关不影响接收文件或主动发送。</p>
        <p className={styles.hint}>展示思考过程默认关闭。开启后，已绑定主人在私聊和群聊中均按轮次展示模型返回的思考和工具调用状态。最多保留最近 8 轮，每轮最多 8 次调用，内容过长时省略较早的片段。工具记录不含参数和返回原文。关闭时仅显示通用等待提示和回复正文。</p>
        <p className={styles.hint}>密码框仅遮挡显示，本地配置文件与配置备份可能包含明文密钥，请妥善保管。</p>
      </Card>

      <Card eyebrow="企业微信" title="主人绑定" description="绑定状态来自当前已保存机器人。更换 Bot ID 后需重新配对；普通私聊不会自动绑定。">
        <div className={styles.statusRow}>
          <div>
            <Badge variant={binding?.value.bound ? 'filled' : 'muted'}>{!binding ? '查询中…' : binding.value.bound ? '已绑定主人' : '未绑定主人'}</Badge>
            {binding?.value.bound && <p className={styles.hint}>主人 ID：{binding.value.owner_id ?? '暂不可用'}</p>}
          </div>
          {binding?.value.bound ? (
            <Button variant="secondary" size="sm" disabled={busy} onClick={() => setConfirmUnbind(true)}>解绑主人</Button>
          ) : (
            <Button variant="secondary" size="sm" disabled={busy || dirty || !binding || status?.state !== 'running'} onClick={() => void run('pair')}>
              {validCode ? '重新生成配对码' : '绑定主人'}
            </Button>
          )}
        </div>
        {validCode ? (
          <>
            <p className={styles.hint}>请用主人账号在当前机器人私聊中发送：<code>/bind {code}</code></p>
            <p className={styles.hint}>配对码 5 分钟内有效，剩余 {Math.floor(remaining / 60)} 分 {remaining % 60} 秒。成功后自动刷新绑定状态。</p>
          </>
        ) : binding?.hadCode && !binding.value.bound ? (
          <p className={styles.hint} role="status">配对码已过期或已失效，请连接后重新生成配对码。</p>
        ) : !binding?.value.bound && <p className={styles.hint}>连接后点击「绑定主人」，生成 5 分钟有效的一次性配对码。</p>}
        <p className={styles.hint}>已配对主人的昵称、账号可在下方通讯录中更正；解绑使用本面板的「解绑主人」。首次绑定请在此生成配对码，不能手工补填；旧机器人的主人记录需先解绑，再重新配对。</p>
        <p className={styles.hint}>主人可以用工具指定成员或群聊主动发送文字、图片和文件，省略目标时发给已绑定的主人。目标会话需先给机器人发过消息。</p>
      </Card>
      <ConfirmDialog open={confirmUnbind} title="解绑企业微信主人" description="解绑后将停止当前企微对话，之后的消息按非主人处理。重新使用时需在桌面生成配对码并完成私聊配对。" confirmText="解绑主人" danger onCancel={() => setConfirmUnbind(false)} onConfirm={() => { setConfirmUnbind(false); void run('unbind'); }} />
    </>
  );
}
