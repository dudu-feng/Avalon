import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { expect, it, vi } from 'vitest';
import type { ChannelStatus } from '../../../types/config';
import type { HeartEvent, HeartSnapshot } from '../../../types/heart';
const h = vi.hoisted(() => ({ value: {} as any }));
vi.mock('./useHeartState', () => ({ useHeartState: () => h.value }));
import { HeartStatusCard } from './HeartStatusCard';

it.each([
  ['running', '运行中'], ['connecting', '连接中…'], ['reconnecting', '重连中…'],
  ['stopped', '已停止'], ['disabled', '未启用'], ['error', '连接错误'],
] as const)('心跳显示企业微信 %s 状态及渠道与对话事件的中文来源', (state, label) => {
  const status = { state, message: '合成错误' } as ChannelStatus;
  const snapshot: HeartSnapshot = {
    schema_version: 1, seq: 1, updated_at: '2026-12-29T12:00:00Z', uptime_secs: 10,
    interval_ms: 30000, idle: false, busy: false,
    domains: { channels: { wecom: status } }, health: [],
  };
  const recentEvents: HeartEvent[] = [
    { seq: 1, ts: snapshot.updated_at, level: 'info', kind: 'channel_state', channel: 'wecom', state },
    { seq: 2, ts: snapshot.updated_at, level: 'info', kind: 'run_started', source: 'wecom', run_id: 'wecom-synthetic' },
  ];
  h.value = { snapshot, recentEvents, receivedAt: Date.now(), error: null };
  const html = renderToStaticMarkup(createElement(HeartStatusCard));
  expect(html).toContain('企业微信');
  expect(html).toContain(label);
  expect(html).toContain('企业微信 · ');
  expect(html).toContain('对话开始 · 企业微信');
});

it('渠道投递错误直接显示公开说明并可查看完整提示，其他错误不展示内部详情', () => {
  const message = '本轮消息投递未完成或送达未确认，请核对企业微信记录，勿自动重发。';
  const snapshot: HeartSnapshot = {
    schema_version: 1, seq: 1, updated_at: '2026-12-29T12:00:00Z', uptime_secs: 10,
    interval_ms: 30000, idle: false, busy: false, domains: {}, health: [],
  };
  const recentEvents: HeartEvent[] = [
    { seq: 1, ts: snapshot.updated_at, level: 'error', kind: 'error', scope: 'channel.delivery', message },
    { seq: 2, ts: snapshot.updated_at, level: 'error', kind: 'error', scope: 'engine', message: 'SYNTHETIC_INTERNAL_DETAILS' },
  ];
  h.value = { snapshot, recentEvents, receivedAt: Date.now(), error: null };
  const html = renderToStaticMarkup(createElement(HeartStatusCard));
  expect(html).toContain(`渠道投递异常 · ${message}`);
  expect(html).toContain(`title="渠道投递异常 · ${message}"`);
  expect(html).toContain('错误 · engine');
  expect(html).not.toContain('SYNTHETIC_INTERNAL_DETAILS');
});
