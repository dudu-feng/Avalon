import { useEffect, useRef, useState } from 'react';
import { Badge, Button, Card, Dropdown, Input } from '../../ui';
import { getWecomStatus, startWecom, stopWecom } from '../../../lib/channelApi';
import type { BadgeVariant } from '../../../types';
import type { ChannelStatus, WecomConfig } from '../../../types/config';
import { ChannelBindingCard } from './ChannelBindingCard';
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

/** 只轮询本地状态；连接和生成配对码必须由用户显式触发。 */
export function WecomSettings({ config, onChange, dirty }: WecomSettingsProps) {
  const [status, setStatus] = useState<ChannelStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [queryError, setQueryError] = useState(false);
  const acting = useRef(false);

  useEffect(() => {
    let alive = true;
    const poll = () => {
      getWecomStatus()
        .then(current => {
          if (!alive) return;
          setStatus(current);
          setQueryError(false);
        })
        .catch(() => {
          if (!alive) return;
          setStatus(null);
          setQueryError(true);
        });
    };
    poll();
    const timer = setInterval(poll, POLL_MS);
    return () => {
      alive = false;
      clearInterval(timer);
    };
  }, []);

  async function run(action: 'start' | 'stop') {
    if (acting.current || (dirty && action === 'start')) return;
    acting.current = true;
    setBusy(true);
    setNotice(null);
    try {
      if (action === 'start') await startWecom();
      else await stopWecom();
      setNotice(action === 'start' ? '连接请求已完成，请核对运行状态。' : '已停止。');
    } catch {
      // 不记录或回显原始 IPC 错误，避免意外包含凭据或配对信息。
      setNotice('操作失败，请核对已保存的配置与渠道状态后重试。');
    } finally {
      try {
        setStatus(await getWecomStatus());
      } catch {
        setStatus(null);
        setQueryError(true);
      }
      acting.current = false;
      setBusy(false);
    }
  }

  const { label, variant } = describe(status);
  const active = status?.state === 'running' || status?.state === 'connecting' || status?.state === 'reconnecting';
  const canConnect = config.enabled && !!config.bot_id.trim() && !!config.secret.trim();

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

      <ChannelBindingCard channel="wecom" label="企业微信" status={status} dirty={dirty} />

      <Card eyebrow="企业微信" title="主动发送" description="绑定主人后，主人可以在对话中要求机器人向指定成员或群聊发送消息。">
        <p className={styles.hint}>主人可以用工具指定成员或群聊主动发送文字、图片和文件，省略目标时发给已绑定的主人。目标会话需先给机器人发过消息，成员和群聊的名称可在「设置 → 通讯录」维护。</p>
      </Card>
    </>
  );
}
