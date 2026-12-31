// 维护服务：只读检查、独占执行与记录。
//
// 执行通过 Engine 的全局单写者队列获得独占许可：有对话运行或排队时直接拒绝，
// 避免重建向量库与正在进行的会话写入互相踩踏。实际执行体在 spawn_blocking 中。

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{bail, Result};

use crate::channel::contact::ContactStore;
use crate::config::ConfigStore;
use crate::engine::Engine;
use crate::session::FileSessionStore;
use crate::vector::VectorStore;

use super::backup::{self, BackupWriter};
use super::journal::{self, MaintenanceState};
use super::registry::{self, StepDef};
use super::types::{
    BackupInfo, CheckResult, ItemState, MaintenanceCtx, MaintenancePlan, MaintenanceProgress,
    MaintenanceReport, ProgressPhase, ProgressSink, RestoreReport, RunMaintenanceRequest,
    RunRecord, RunStatus, StepApply, StepReport,
};

/// 备份保留数量（与天数同时满足才删除）
const BACKUP_KEEP: usize = 10;
/// 备份保留天数
const BACKUP_MAX_AGE_DAYS: i64 = 30;

pub struct MaintenanceService {
    config: ConfigStore,
    sessions: Arc<FileSessionStore>,
    vector: Arc<dyn VectorStore>,
    engine: Arc<Engine>,
    contacts: Arc<ContactStore>,
    running: AtomicBool,
    /// 当前运行的协作式取消标志；每次 run 开始时复位
    cancel: AtomicBool,
    /// 仅测试在已恢复指定文件数后请求取消，验证部分发布的持久状态。
    #[cfg(test)]
    pub(crate) cancel_restore_after: std::sync::atomic::AtomicUsize,
}

impl MaintenanceService {
    pub fn new(
        config: ConfigStore,
        sessions: Arc<FileSessionStore>,
        vector: Arc<dyn VectorStore>,
        engine: Arc<Engine>,
        contacts: Arc<ContactStore>,
    ) -> Self {
        Self {
            config,
            sessions,
            vector,
            engine,
            contacts,
            running: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            #[cfg(test)]
            cancel_restore_after: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// 请求取消当前运行。没有运行中的任务时返回 false。
    pub fn cancel_current(&self) -> bool {
        if !self.running.load(Ordering::SeqCst) {
            return false;
        }
        self.cancel.store(true, Ordering::SeqCst);
        true
    }

    /// 每次只读用户选择的目标。结构检查不碰向量库，也不加载备份和记录。
    pub fn plan(&self, action_ids: &[String], _backup: Option<bool>) -> Result<MaintenancePlan> {
        self.config.ensure_ready()?;
        let step = registry::resolve(action_ids)?;
        let mut check = (step.check)(&self.ctx());
        // 来源校验失败无法执行。仅索引状态文件异常时仍可从完整来源重建。
        let can_run = !matches!(check.state, ItemState::Blocked | ItemState::Unknown)
            && (!step.needs_backup || check.items > 0);
        if step.id == registry::VECTOR {
            let cfg = self.config.get();
            mark_stale_vector(
                &mut check,
                &journal::load_state(&journal::root(&cfg)),
                crate::session::store::index_state::dirty(&cfg.data_root()),
            );
        }
        let will_backup = step.needs_backup && can_run;
        Ok(MaintenancePlan {
            can_run,
            action_ids: action_ids.to_vec(),
            state: check.state,
            files: check.files,
            items: check.items,
            bytes: check.bytes,
            will_backup,
            backup_bytes: if will_backup { check.bytes } else { 0 },
            needs_idle: true,
            notes: vec![check.detail],
            requirements: vec!["请在对话和排队消息结束后执行。".into()],
        })
    }

    // ============ 执行 ============

    /// 独占执行。回调会被移动到阻塞线程，因此必须是 `'static`。
    pub async fn run<F>(
        self: &Arc<Self>,
        request: RunMaintenanceRequest,
        on_progress: F,
    ) -> Result<MaintenanceReport>
    where
        F: Fn(MaintenanceProgress) + Send + Sync + 'static,
    {
        let step = registry::resolve(&request.action_ids)?;
        if step.needs_backup && request.backup == Some(false) {
            bail!(
                "{}必须先备份",
                if step.id == registry::CONTACTS {
                    "转换通讯录"
                } else {
                    "重构会话结构"
                }
            );
        }
        self.run_step(step, on_progress).await
    }

    pub(crate) async fn run_step<F>(
        self: &Arc<Self>,
        step: &'static StepDef,
        on_progress: F,
    ) -> Result<MaintenanceReport>
    where
        F: Fn(MaintenanceProgress) + Send + Sync + 'static,
    {
        let _guard = self.begin_run()?;
        self.cancel.store(false, Ordering::SeqCst);
        let this = self.clone();
        self.engine
            .run_maintenance(move || this.execute(step, &on_progress))
            .await
    }

    fn execute(
        &self,
        step: &StepDef,
        on_progress: &(dyn Fn(MaintenanceProgress) + Send + Sync),
    ) -> Result<MaintenanceReport> {
        self.config.ensure_ready()?;
        let run_id = self.new_run_id(step.id);
        let started_at = chrono::Local::now().to_rfc3339();
        let cfg = self.config.get();
        let will_backup = step.needs_backup;
        let backup_cell = will_backup.then(|| {
            RefCell::new(BackupWriter::new(
                journal::root(&cfg).join("backups").join(&run_id),
                cfg.data_root(),
            ))
        });
        // 独占分配失败仍按步骤失败报告，保留原先维护台的错误呈现与重试入口。
        let mut ctx = self.ctx().with_cancel(&self.cancel);
        if let Some(cell) = backup_cell.as_ref() {
            ctx = ctx.with_backup(cell);
        }

        let sink = ProgressSink::new(&run_id, step.id, on_progress);
        if !will_backup {
            sink.emit(ProgressPhase::Prepare, 0, 0, "准备维护");
        }
        let outcome = (step.apply)(&ctx, &sink).unwrap_or_else(|e| StepApply {
            errors: vec![format!("{e:#}")],
            ..Default::default()
        });
        let run_id = sink.run_id().to_owned();
        let status = if outcome.cancelled {
            RunStatus::Cancelled
        } else if outcome.errors.is_empty() {
            RunStatus::Ok
        } else if outcome.changed == 0 {
            RunStatus::Failed
        } else {
            RunStatus::Partial
        };
        let changed = outcome.changed;
        let finished_at = chrono::Local::now().to_rfc3339();
        let backup_path = backup_cell.as_ref().and_then(|cell| {
            let writer = cell.borrow();
            writer
                .is_published()
                .then(|| writer.path().display().to_string())
        });
        if let Some(cell) = backup_cell.as_ref() {
            let writer = cell.borrow();
            if writer.files() > 0 {
                log::info!(
                    target: "maintenance",
                    "已备份 {} 个文件（{} 字节）到 {}",
                    writer.files(),
                    writer.bytes(),
                    writer.path().display()
                );
            }
        }
        if backup_path.is_some() {
            let backup_root = journal::root(&cfg).join("backups");
            let prune = backup::prune(&backup_root, BACKUP_KEEP, BACKUP_MAX_AGE_DAYS, &run_id);
            if prune.removed > 0 {
                log::info!(
                    target: "maintenance",
                    "按保留策略清理 {} 个旧备份（保留最近 {BACKUP_KEEP} 个且 {BACKUP_MAX_AGE_DAYS} 天内）",
                    prune.removed
                );
            }
            for error in prune.errors {
                log::warn!(target: "maintenance", "{error}");
            }
        }

        let record = RunRecord {
            run_id: run_id.clone(),
            bundle: None,
            steps: vec![step.id.to_string()],
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            started_at: started_at.clone(),
            finished_at: finished_at.clone(),
            status,
            changed,
            errors: outcome.errors.clone(),
            backup: backup_path.clone(),
        };
        let root = journal::root(&self.config.get());
        // 重复结构转换无变化时不触碰日志、状态或已有索引脏标记。
        let unchanged = matches!(step.id, registry::STRUCTURE | registry::CONTACTS)
            && status == RunStatus::Ok
            && changed == 0;
        if !unchanged {
            if let Err(e) = journal::append_run(&root, &record) {
                log::warn!(target: "maintenance", "写入运行记录失败: {e:#}");
            }
        }

        if status == RunStatus::Ok && !unchanged {
            let mut state = journal::load_state(&root);
            state.record(step.id, 1, status, changed, outcome.skipped);
            if let Err(e) = journal::save_state(&root, &state) {
                log::warn!(target: "maintenance", "写入维护状态失败: {e:#}");
            }
        }

        Ok(MaintenanceReport {
            run_id,
            status,
            steps: vec![StepReport {
                action_id: step.id.to_owned(),
                status,
                processed: outcome.processed,
                changed,
                skipped: outcome.skipped,
                errors: outcome.errors,
            }],
            backup_path,
            started_at,
            finished_at,
        })
    }

    pub fn history(&self, limit: usize) -> Vec<RunRecord> {
        let root = journal::root(&self.config.get());
        journal::recent_runs(&root, limit.clamp(1, 200))
    }

    // ============ 备份与恢复 ============

    /// 列出备份目录，新的在前。
    pub fn backups(&self) -> Vec<BackupInfo> {
        let root = journal::root(&self.config.get()).join("backups");
        backup::list(&root)
            .into_iter()
            .map(|entry| BackupInfo {
                run_id: entry.run_id,
                files: entry.files,
                bytes: entry.bytes,
                created_at: entry
                    .modified
                    .map(|time| chrono::DateTime::<chrono::Local>::from(time).to_rfc3339())
                    .unwrap_or_default(),
            })
            .collect()
    }

    /// 从某次备份恢复。恢复前先把将被覆盖的当前文件复制到安全备份目录。
    pub async fn restore(self: &Arc<Self>, run_id: &str) -> Result<RestoreReport> {
        if !backup::valid_backup_id(run_id) {
            bail!("非法的备份标识: {run_id}");
        }
        let _guard = self.begin_run()?;
        self.cancel.store(false, Ordering::SeqCst);
        let this = self.clone();
        let run_id = run_id.to_string();
        self.engine
            .run_maintenance(move || this.restore_sync(&run_id))
            .await
    }

    fn restore_sync(&self, run_id: &str) -> Result<RestoreReport> {
        let cfg = self.config.get();
        self.config.ensure_ready()?;
        let data_root = cfg.data_root();
        let backup_root = journal::root(&cfg).join("backups");
        let source = backup_root.join(run_id);
        if !source.is_dir() {
            bail!("备份不存在或已被清理: {run_id}");
        }

        let mut verified = backup::validate(&source)?;
        let archived = verified.archive_targets(&source)?;
        if !verified.manifested {
            log::info!(target: "maintenance", "恢复旧无清单备份 {run_id}：仅通过只读结构预检，无法追溯历史内容完整性");
        }
        // 全部目标先预检，随后全部保护；任何失败均发生在第一笔覆盖之前。
        for file in &verified.files {
            backup::ensure_safe_path(&data_root, &file.relative)?;
            let target = data_root.join(&file.relative);
            match std::fs::symlink_metadata(&target) {
                Ok(meta) if meta.is_file() => {}
                Ok(_) => bail!("恢复目标不是普通文件: {}", target.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => bail!("检查恢复目标失败 {}: {e}", target.display()),
            }
        }
        self.sessions.preflight_restore(
            &source,
            &archived,
            &verified
                .files
                .iter()
                .map(|file| file.relative.clone())
                .collect::<Vec<_>>(),
        )?;
        let mut safety = BackupWriter::new(
            backup_root.join(self.new_run_id("pre-restore")),
            data_root.clone(),
        );
        safety.reserve_unique()?;
        for file in &verified.files {
            let target = data_root.join(&file.relative);
            match std::fs::symlink_metadata(&target) {
                Ok(meta) if meta.is_file() => safety.backup(&target)?,
                Ok(_) => bail!("恢复目标不是普通文件: {}", target.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => bail!("检查恢复目标失败 {}: {e}", target.display()),
            }
        }
        safety.publish()?;
        let safety_backup = safety
            .is_published()
            .then(|| safety.path().display().to_string());

        // 实际变化先留下可靠脏状态；后续 Partial、取消或日志写入失败都不能抹除。
        let mut has_changes = false;
        for file in &verified.files {
            let original = match std::fs::read(data_root.join(&file.relative)) {
                Ok(bytes) => Some(bytes),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            };
            if archived.contains_key(&file.relative)
                || original.as_deref()
                    != Some(std::fs::read(source.join(&file.relative))?.as_slice())
            {
                has_changes = true;
            }
        }
        if has_changes {
            self.sessions.mark_index_source_dirty()?;
        }

        // ② 同目录临时写入、sync、按预检摘要核验后原子替换，逐文件记录失败。
        let mut report = RestoreReport {
            run_id: run_id.to_string(),
            files: 0,
            bytes: 0,
            safety_backup: safety_backup.clone(),
            errors: Vec::new(),
        };
        for file in &verified.files {
            if self.cancel.load(Ordering::Relaxed) {
                report
                    .errors
                    .push("恢复已取消；已恢复文件保留，索引仍需重建".into());
                break;
            }
            let from = source.join(&file.relative);
            let target = data_root.join(&file.relative);
            let restored =
                backup::ensure_safe_path(&data_root, &file.relative).and_then(|()| match archived
                    .get(&file.relative)
                {
                    Some(bytes) => {
                        backup::atomic_write(&target, bytes).map(|()| bytes.len() as u64)
                    }
                    None => backup::copy_verified_expected(&from, &target, file),
                });
            match restored {
                Ok(bytes) => {
                    report.files += 1;
                    report.bytes += bytes;
                    #[cfg(test)]
                    if self.cancel_restore_after.load(Ordering::Relaxed) == report.files {
                        self.cancel.store(true, Ordering::Relaxed);
                    }
                }
                Err(e) => report
                    .errors
                    .push(format!("恢复失败 {}: {e:#}", target.display())),
            }
        }

        let status = if report.errors.is_empty() {
            RunStatus::Ok
        } else if report.files > 0 {
            RunStatus::Partial
        } else {
            RunStatus::Failed
        };
        let now = chrono::Local::now().to_rfc3339();
        let record = RunRecord {
            run_id: self.new_run_id("restore"),
            bundle: None,
            steps: vec!["maintenance.restore".to_string()],
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            started_at: now.clone(),
            finished_at: now,
            status,
            changed: report.files,
            errors: report.errors.clone(),
            backup: safety_backup,
        };
        if let Err(e) = journal::append_run(&journal::root(&cfg), &record) {
            log::warn!(target: "maintenance", "写入恢复记录失败: {e:#}");
        }
        Ok(report)
    }

    // ============ 内部 ============

    fn ctx(&self) -> MaintenanceCtx<'_> {
        MaintenanceCtx::new(&self.config, &self.sessions, self.vector.as_ref())
            .with_contacts(self.contacts.as_ref())
    }

    fn new_run_id(&self, step_id: &str) -> String {
        let prefix = step_id.split('.').next().unwrap_or("run");
        backup::new_id(prefix)
    }

    fn begin_run(&self) -> Result<RunGuard<'_>> {
        if self
            .running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            bail!("已有维护任务正在执行，请等待完成");
        }
        Ok(RunGuard(&self.running))
    }
}

struct RunGuard<'a>(&'a AtomicBool);

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// 来源内容与索引 ID 集合是独立证据；脏状态不覆盖来源扫描的 Unknown。
fn mark_stale_vector(
    check: &mut CheckResult,
    state: &MaintenanceState,
    source_state: Result<Option<bool>>,
) {
    if check.state == ItemState::Unknown {
        return;
    }
    let stale = match source_state {
        Ok(Some(dirty)) => dirty,
        // 旧版本没有持久来源状态时，仅兼容读取原执行记录；下一次改写或完整重建即固化新状态。
        Ok(None) => state
            .applied("session.chunks_v2_backfill", 1)
            .is_some_and(|backfill| {
                backfill.changed > 0
                    && state
                        .applied("vector.rebuild", 1)
                        .is_none_or(|vector| vector.applied_at <= backfill.applied_at)
            }),
        Err(error) => {
            check.state = ItemState::Unknown;
            check.detail = format!("{}；索引来源状态无法读取: {error:#}", check.detail);
            return;
        }
    };
    if stale {
        check.state = check.state.worst(ItemState::Pending);
        check.detail = format!("{}；来源内容已改写，需完整重建索引", check.detail);
    }
}
