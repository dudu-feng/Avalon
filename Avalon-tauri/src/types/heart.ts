// 心脏模块协议类型（对齐后端 heart::{HeartSnapshot, HeartEvent} 的 serde 输出，snake_case）
//
// 契约来源：src-tauri/src/heart/types.rs 与 lib.rs 中注册的 Provider。
// 后端 domains 是 BTreeMap<String, Value>，这里只对当前已知的 7 个域做类型化；
// 新增域不会破坏这里的类型（未知域按 unknown 透传）。
// schema_version 变化表示域字段可能有破坏性调整，消费方先校验再使用。

import type { RunContext } from './chat';
import type { ChannelStatus } from './config';
import type { DailyUsageRow } from './usage';

/** 快照契约版本，与后端 HEART_SCHEMA_VERSION 保持一致 */
export const HEART_SCHEMA_VERSION = 1;

/** 健康探测结果（对应后端 HealthItem） */
export interface HealthItem {
  component: string;
  ok: boolean;
  /** 不健康时的说明；健康时字段被 serde 省略 */
  detail?: string;
  /** RFC3339 本地时间 */
  checked_at: string;
}

/** system 域：心脏自身与配置 */
export interface SystemDomain {
  /** 应用版本（CARGO_PKG_VERSION） */
  version: string;
  base_interval_ms: number;
  idle_interval_ms: number;
  tick_seq: number;
}

/** engine 域：执行队列与活跃模型 */
export interface EngineDomain {
  /** 正在执行 + 排队中的数量 */
  pending: number;
  busy: boolean;
  active_count: number;
  active_runs: RunContext[];
  /** 配置中的活跃模型名，未配置时为空串 */
  model: string;
}

/** channels 域：各渠道的当前状态 */
export interface ChannelsDomain {
  feishu?: ChannelStatus;
  qq?: ChannelStatus;
  wecom?: ChannelStatus;
}

/** scheduler 域：任务总量与轻量索引 */
export interface SchedulerDomain {
  total: number;
  enabled: number;
  unread: number;
  items: Array<{
    id: string;
    name: string;
    enabled: boolean;
    last_run_at: string | null;
  }>;
}

/** session 域：当前会话上下文用量（对应 ContextUsage） */
export interface SessionDomain {
  used_tokens: number;
  threshold: number;
}

/** usage 域：最近一天的用量行（对应 query_daily(1)） */
export type UsageDomain = DailyUsageRow[];

/** vision 域：视觉服务状态 */
export interface VisionDomain {
  enabled: boolean;
  available: boolean;
  model: string;
}

/** 当前已知域。未列出的域通过索引签名透传为 unknown */
export interface KnownHeartDomains {
  system?: SystemDomain;
  engine?: EngineDomain;
  channels?: ChannelsDomain;
  scheduler?: SchedulerDomain;
  session?: SessionDomain;
  usage?: UsageDomain;
  vision?: VisionDomain;
}

export type HeartDomains = KnownHeartDomains & Record<string, unknown>;

/** 心脏状态快照（get_heart_state 返回、heart-state 事件载荷） */
export interface HeartSnapshot {
  schema_version: number;
  seq: number;
  /** RFC3339 本地时间 */
  updated_at: string;
  uptime_secs: number;
  /** 当前心搏间隔：忙碌 30s，空闲 90s */
  interval_ms: number;
  idle: boolean;
  busy: boolean;
  domains: HeartDomains;
  health: HealthItem[];
}

/** 快照契约是否兼容当前前端类型 */
export function isHeartSchemaCompatible(snapshot: HeartSnapshot): boolean {
  return snapshot.schema_version === HEART_SCHEMA_VERSION;
}

export type HeartEventLevel = 'debug' | 'info' | 'warn' | 'error';

/**
 * 事件种类（对齐后端 HeartEventKind，15 个变体）。
 *
 * 注意：heart-event 只转发其中 7 类（run_started / run_finished / channel_state /
 * task_triggered / task_finished / health_changed / error）。其余变体只走 Bus 与
 * telemetry；类型保留完整枚举，避免后端调整转发范围时前端类型提前失效。
 */
export type HeartEventKind =
  // —— 心脏自身 ——
  | { kind: 'heart_started'; interval_ms: number }
  | { kind: 'heart_idle_changed'; idle: boolean; interval_ms: number }
  | { kind: 'heart_tick'; interval_ms: number; idle: boolean; busy: boolean }
  | { kind: 'heart_lag'; lag_ms: number; threshold_ms: number }
  | { kind: 'state_changed'; domain: string; version: number }
  | { kind: 'health_changed'; component: string; ok: boolean; detail?: string }
  // —— 引擎 ——
  | { kind: 'run_queued'; run_id: string; source: string }
  | { kind: 'run_started'; run_id: string; source: string }
  | { kind: 'run_finished'; run_id: string; source: string; ok: boolean; duration_ms: number }
  | { kind: 'tool_invoked'; run_id: string; tool_call_id?: string; tool: string; ok: boolean; duration_ms: number }
  // —— 渠道 ——
  | { kind: 'channel_state'; channel: string; state: string }
  // —— 定时任务 ——
  | { kind: 'task_triggered'; task_id: string; name: string }
  | { kind: 'task_finished'; task_id: string; ok: boolean; duration_ms: number }
  // —— 模块生命周期 / 错误 ——
  | { kind: 'module_state'; module: string; phase: string }
  | { kind: 'error'; scope: string; message: string };

/** 事件信封 + 平铺业务字段（对应后端 HeartEvent 的 serde flatten） */
export type HeartEvent = {
  seq: number;
  /** RFC3339 本地时间 */
  ts: string;
  level: HeartEventLevel;
  /** 关联 ID（run_id / task_id 等），无则省略 */
  trace_id?: string;
} & HeartEventKind;
