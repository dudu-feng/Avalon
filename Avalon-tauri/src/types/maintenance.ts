// 数据维护的后端返回类型（字段与 Rust snake_case 一致）。

export const STRUCTURE = 'session.chunks_v2_backfill';
export const VECTOR = 'vector.rebuild';
export type MaintenanceAction = typeof STRUCTURE | typeof VECTOR;

export type MaintenanceItemState = 'ok' | 'pending' | 'warning' | 'blocked' | 'unknown';

export type MaintenanceRunStatus = 'ok' | 'partial' | 'failed' | 'cancelled';

export type MaintenanceProgressPhase = 'prepare' | 'backup' | 'apply' | 'verify';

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

export interface MaintenancePlan {
  state: MaintenanceItemState;
  can_run: boolean;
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
