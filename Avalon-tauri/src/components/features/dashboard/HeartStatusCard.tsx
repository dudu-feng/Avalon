// 系统心跳：只读展示心脏的实时快照。
//
// 数据来自 get_heart_state（首帧）+ heart-state（状态变化）+ heart-event（低频业务事件）。
// 卡片不做任何写操作，也不轮询；空闲时快照可能长时间不更新，运行时长由本地时间补偿。

import { useEffect, useState } from 'react';
import type { BadgeVariant } from '../../../types';
import type { ChannelStatus } from '../../../types/config';
import type { HeartEvent, HeartSnapshot } from '../../../types/heart';
import { isHeartSchemaCompatible } from '../../../types/heart';
import { Badge, Card } from '../../ui';
import { useHeartState } from './useHeartState';
import styles from './HeartStatusCard.module.css';

const HEALTH_LABELS: Record<string, string> = {
  channels: '渠道',
  data_dir: '数据目录',
  model_config: '模型配置',
};

const CHANNEL_LABELS: Record<string, string> = {
  feishu: '飞书',
  qq: 'QQ',
  wecom: '企业微信',
};

const STATE_LABELS: Record<string, string> = {
  disabled: '未启用',
  stopped: '已停止',
  connecting: '连接中',
  running: '运行中',
  reconnecting: '重连中',
  error: '连接错误',
};

const SOURCE_LABELS: Record<string, string> = {
  desktop: '桌面',
  feishu: '飞书',
  qq: 'QQ',
  wecom: '企业微信',
  task: '定时任务',
};

function healthLabel(component: string): string {
  return HEALTH_LABELS[component] ?? component;
}

/** 渠道状态 → 徽标文案与样式（与设置页口径一致） */
function describeChannel(status: ChannelStatus | undefined): {
  label: string;
  variant: BadgeVariant;
} {
  switch (status?.state) {
    case 'running':
      return { label: '运行中', variant: 'filled' };
    case 'connecting':
      return { label: '连接中…', variant: 'outline' };
    case 'reconnecting':
      return { label: '重连中…', variant: 'outline' };
    case 'stopped':
      return { label: '已停止', variant: 'muted' };
    case 'error':
      return { label: '连接错误', variant: 'outline' };
    case 'disabled':
      return { label: '未启用', variant: 'muted' };
    default:
      return { label: '—', variant: 'muted' };
  }
}

function describeOverall(snapshot: HeartSnapshot): { label: string; variant: BadgeVariant } {
  if (snapshot.busy) return { label: '忙碌', variant: 'filled' };
  if (snapshot.idle) return { label: '空闲降频', variant: 'muted' };
  return { label: '空闲', variant: 'outline' };
}

function formatUptime(secs: number): string {
  if (secs < 60) return `${secs} 秒`;
  const hours = Math.floor(secs / 3600);
  const minutes = Math.floor((secs % 3600) / 60);
  if (hours > 0) return `${hours} 小时 ${minutes} 分`;
  return `${minutes} 分 ${secs % 60} 秒`;
}

/**
 * 运行时长。
 *
 * 快照只在状态变化时推送，空闲时可能长时间不更新；这里用本地时钟补足。
 * 显示到秒时就必须逐秒跳（否则数字自相矛盾），因此独立成子组件：
 * 每秒只重渲染这一行，不牵连整张卡片与仪表盘。
 * 超过 1 小时只显示到分钟，渲染频率不变但文案保持粗颗粒度。
 */
function Uptime({ baseSeconds, receivedAt }: { baseSeconds: number; receivedAt: number }) {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const id = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(id);
  }, []);

  const secs = baseSeconds + Math.max(0, Math.floor((now - receivedAt) / 1000));
  return <>{formatUptime(secs)}</>;
}

function formatInterval(ms: number): string {
  return ms % 1000 === 0 ? `${ms / 1000} 秒` : `${ms} ms`;
}

/** RFC3339 本地时间 → HH:MM:SS；格式异常时原样返回 */
function formatClock(ts: string): string {
  const match = /T(\d{2}:\d{2}:\d{2})/.exec(ts);
  return match ? match[1] : ts;
}

function sourceLabel(source: string): string {
  return SOURCE_LABELS[source] ?? source;
}

/** 事件 → 一行摘要；只处理 heart-event 实际转发的 7 类 */
function eventLabel(event: HeartEvent): string {
  switch (event.kind) {
    case 'run_started':
      return `对话开始 · ${sourceLabel(event.source)}`;
    case 'run_finished':
      return `对话${event.ok ? '完成' : '失败'} · ${sourceLabel(event.source)}`;
    case 'channel_state':
      return `${CHANNEL_LABELS[event.channel] ?? event.channel} · ${
        STATE_LABELS[event.state] ?? event.state
      }`;
    case 'task_triggered':
      return `任务触发 · ${event.name}`;
    case 'task_finished':
      return `任务${event.ok ? '完成' : '失败'}`;
    case 'health_changed':
      return `${healthLabel(event.component)}${event.ok ? '正常' : '异常'}`;
    case 'error':
      return event.scope === 'channel.delivery'
        ? `渠道投递异常 · ${event.message}`
        : `错误 · ${event.scope}`;
    default:
      return event.kind;
  }
}

export function HeartStatusCard() {
  const { snapshot, recentEvents, receivedAt, error } = useHeartState();

  const system = snapshot?.domains.system;
  const engine = snapshot?.domains.engine;
  const channels = snapshot?.domains.channels;
  const overall = snapshot ? describeOverall(snapshot) : null;
  const feishu = describeChannel(channels?.feishu);
  const qq = describeChannel(channels?.qq);
  const wecom = describeChannel(channels?.wecom);

  return (
    <Card as="section">
      <header className={styles.head}>
        <div>
          <h3 className={styles.title}>系统心跳</h3>
          <p className={styles.sub}>进程内状态中枢的实时快照</p>
        </div>
        {overall && <Badge variant={overall.variant}>{overall.label}</Badge>}
      </header>

      {snapshot && error && <p role="alert" className={styles.empty}>心跳更新不完整：{error}</p>}

      {!snapshot ? (
        <p className={styles.empty}>
          {error ? `心跳不可用：${error}` : '正在读取心跳…'}
        </p>
      ) : !isHeartSchemaCompatible(snapshot) ? (
        <p className={styles.empty}>
          心跳契约版本不匹配（v{snapshot.schema_version}），请同步升级前端与后端
        </p>
      ) : (
        <>
          <dl className={styles.metrics}>
            <div className={styles.metric}>
              <dt className={styles.metricTerm}>运行时长</dt>
              <dd className={styles.metricValue}>
                <Uptime baseSeconds={snapshot.uptime_secs} receivedAt={receivedAt} />
              </dd>
            </div>
            <div className={styles.metric}>
              <dt className={styles.metricTerm}>心搏间隔</dt>
              <dd className={styles.metricValue}>{formatInterval(snapshot.interval_ms)}</dd>
            </div>
            <div className={styles.metric}>
              <dt className={styles.metricTerm}>活跃对话</dt>
              <dd className={styles.metricValue}>{engine?.active_count ?? 0}</dd>
            </div>
            <div className={styles.metric}>
              <dt className={styles.metricTerm}>心跳节拍</dt>
              <dd className={styles.metricValue}>{system?.tick_seq ?? 0}</dd>
            </div>
          </dl>

          <div className={styles.columns}>
            <section className={styles.group}>
              <h4 className={styles.groupTitle}>渠道</h4>
              <div className={styles.channelRow}>
                <span className={styles.channelName}>飞书</span>
                <Badge variant={feishu.variant}>{feishu.label}</Badge>
              </div>
              <div className={styles.channelRow}>
                <span className={styles.channelName}>QQ</span>
                <Badge variant={qq.variant}>{qq.label}</Badge>
              </div>
              <div className={styles.channelRow}>
                <span className={styles.channelName}>企业微信</span>
                <Badge variant={wecom.variant}>{wecom.label}</Badge>
              </div>
            </section>

            <section className={styles.group}>
              <h4 className={styles.groupTitle}>健康</h4>
              {snapshot.health.length === 0 ? (
                <p className={styles.empty}>尚无探测结果</p>
              ) : (
                <ul className={styles.healthList}>
                  {snapshot.health.map((item) => (
                    <li key={item.component} className={styles.healthItem}>
                      <span className={styles.healthName}>{healthLabel(item.component)}</span>
                      <span
                        className={item.ok ? styles.healthValue : styles.healthBad}
                        title={item.ok ? undefined : item.detail}
                      >
                        {item.ok ? '正常' : (item.detail ?? '异常')}
                      </span>
                    </li>
                  ))}
                </ul>
              )}
            </section>
          </div>

          <section className={styles.events}>
            <h4 className={styles.groupTitle}>最近事件</h4>
            {recentEvents.length === 0 ? (
              <p className={styles.empty}>本次打开页面后暂无事件</p>
            ) : (
              <ul className={styles.eventList}>
                {recentEvents.slice(0, 5).map((event) => (
                  <li key={event.seq} className={styles.eventItem}>
                    <span className={styles.eventTime}>{formatClock(event.ts)}</span>
                    <span
                      className={`${styles.eventDot} ${styles[event.level]}`}
                      aria-hidden="true"
                    />
                    <span className={styles.eventText} title={eventLabel(event)}>{eventLabel(event)}</span>
                  </li>
                ))}
              </ul>
            )}
          </section>
        </>
      )}
    </Card>
  );
}
