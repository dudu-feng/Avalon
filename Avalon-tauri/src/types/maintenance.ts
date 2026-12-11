// 数据运维控制台的后端返回类型（字段与 Rust snake_case 一致）。

export type MaintenanceDomain = 'config' | 'session' | 'vector' | 'files' | 'dream';

export type MaintenanceItemState = 'ok' | 'pending' | 'warning' | 'blocked' | 'unknown';

export type MaintenanceRisk = 'safe' | 'rewrite' | 'destructive';

export type MaintenanceRunStatus = 'ok' | 'partial' | 'failed' | 'cancelled';

export type MaintenanceProgressPhase = 'prepare' | 'backup' | 'apply' | 'verify';

export interface MaintenanceItem {
  id: string;
  label: string;
  description: string;
  state: MaintenanceItemState;
  detail: string;
  risk: MaintenanceRisk;
  action_label: string | null;
  available: boolean;
  blocked_reason: string | null;
  auto_at_startup: boolean;
  /** 高级/破坏性入口：折叠展示，不进入推荐组合 */
  advanced: boolean;
}

export interface MaintenanceDomainStatus {
  domain: MaintenanceDomain;
  label: string;
  state: MaintenanceItemState;
  summary: string;
  items: MaintenanceItem[];
}

export interface MaintenanceBundleStatus {
  id: string;
  label: string;
  description: string;
  state: MaintenanceItemState;
  detail: string;
  action_ids: string[];
  available: boolean;
}

export interface MaintenanceRunRecord {
  run_id: string;
  bundle: string | null;
  steps: string[];
  app_version: string;
  started_at: string;
  finished_at: string;
  status: MaintenanceRunStatus;
  changed: number;
  errors: string[];
  backup: string | null;
}

export interface MaintenanceOverview {
  app_version: string;
  data_root: string;
  config_path: string;
  scanned_at: string;
  domains: MaintenanceDomainStatus[];
  recommended: MaintenanceBundleStatus[];
  recent_runs: MaintenanceRunRecord[];
}

export interface MaintenancePlan {
  action_ids: string[];
  files: number;
  items: number;
  bytes: number;
  backup_bytes: number;
  needs_idle: boolean;
  will_backup: boolean;
  notes: string[];
  requirements: string[];
}

export interface MaintenanceProgress {
  run_id: string;
  action_id: string;
  phase: MaintenanceProgressPhase;
  processed: number;
  total: number;
  current: string;
  message: string | null;
}

export interface MaintenanceStepReport {
  action_id: string;
  status: MaintenanceRunStatus;
  processed: number;
  changed: number;
  skipped: number;
  errors: string[];
}

export interface MaintenanceReport {
  run_id: string;
  status: MaintenanceRunStatus;
  steps: MaintenanceStepReport[];
  backup_path: string | null;
  started_at: string;
  finished_at: string;
}

export interface MaintenanceBackup {
  run_id: string;
  files: number;
  bytes: number;
  created_at: string;
}

export interface MaintenanceRestoreReport {
  run_id: string;
  files: number;
  bytes: number;
  safety_backup: string | null;
  errors: string[];
}
