// 维护服务：体检、计划、独占执行与记录。
//
// 执行通过 Engine 的全局单写者队列获得独占许可：有对话运行或排队时直接拒绝，
// 避免重建向量库与正在进行的会话写入互相踩踏。实际执行体在 spawn_blocking 中。

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{bail, Result};

use crate::config::ConfigStore;
use crate::engine::Engine;
use crate::file::FileStore;
use crate::session::FileSessionStore;
use crate::vector::VectorStore;

use super::backup::{self, BackupWriter};
use super::journal::{self, MaintenanceState};
use super::registry::{self, BundleDef, StepDef};
use super::types::{
    BackupInfo, BundleStatus, CheckResult, Domain, DomainStatus, ItemState, ItemStatus,
    MaintenanceCtx, MaintenanceOverview, MaintenancePlan, MaintenanceProgress, MaintenanceReport,
    ProgressPhase, ProgressSink, RestoreReport, RunMaintenanceRequest, RunRecord, RunStatus,
    StepApply, StepReport,
};

/// 维护台单次最多保留的历史记录条数
const HISTORY_LIMIT: usize = 20;
/// 备份保留数量（与天数同时满足才删除）
const BACKUP_KEEP: usize = 10;
/// 备份保留天数
const BACKUP_MAX_AGE_DAYS: i64 = 30;

pub struct MaintenanceService {
    config: ConfigStore,
    sessions: Arc<FileSessionStore>,
    vector: Arc<dyn VectorStore>,
    files: Arc<FileStore>,
    engine: Arc<Engine>,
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
        files: Arc<FileStore>,
        engine: Arc<Engine>,
    ) -> Self {
        Self {
            config,
            sessions,
            vector,
            files,
            engine,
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

    // ============ 体检 ============

    pub fn overview(&self) -> Result<MaintenanceOverview> {
        let cfg = self.config.get();
        let root = journal::root(&cfg);
        let state = journal::load_state(&root);
        let ctx = self.ctx();

        let mut checks: Vec<(&'static StepDef, CheckResult)> = registry::STEPS
            .iter()
            .map(|step| (step, (step.check)(&ctx)))
            .collect();
        mark_stale_vector(
            &mut checks,
            &state,
            crate::session::store::index_state::dirty(&cfg.data_root()),
        );

        let domains = Domain::ALL
            .iter()
            .map(|domain| self.domain_status(*domain, &checks, &state))
            .collect();

        let bundles: Vec<BundleStatus> = registry::BUNDLES
            .iter()
            .map(|bundle| self.bundle_status(bundle, &checks))
            .collect();
        let mut recommended: Vec<BundleStatus> = bundles
            .iter()
            .filter(|b| b.available && b.state != ItemState::Ok)
            .cloned()
            .collect();
        // 有旧块时优先推荐 memory_v2（回填 + 重建）；否则只推荐独立的向量刷新
        if recommended.iter().any(|b| b.id == "bundle.memory_v2") {
            let backfill_pending = checks.iter().any(|(step, check)| {
                step.id == "session.chunks_v2_backfill" && check.state != ItemState::Ok
            });
            if backfill_pending {
                recommended.retain(|b| b.id != "bundle.vector_refresh");
            } else {
                recommended.retain(|b| b.id != "bundle.memory_v2");
            }
        }

        Ok(MaintenanceOverview {
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            data_root: cfg.data_root().display().to_string(),
            config_path: cfg.config_path.display().to_string(),
            scanned_at: chrono::Local::now().to_rfc3339(),
            domains,
            recommended,
            recent_runs: journal::recent_runs(&root, HISTORY_LIMIT),
        })
    }

    fn domain_status(
        &self,
        domain: Domain,
        checks: &[(&'static StepDef, CheckResult)],
        state: &MaintenanceState,
    ) -> DomainStatus {
        let items: Vec<ItemStatus> = checks
            .iter()
            .filter(|(step, _)| step.domain == domain)
            .map(|(step, check)| {
                let available = step.apply.is_some();
                let blocked_reason = if available {
                    None
                } else if step.auto_at_startup {
                    Some("启动时自动执行，此处仅展示状态".to_string())
                } else if step.action_label.is_some() {
                    Some("执行入口将在后续版本接入".to_string())
                } else {
                    Some("仅检测，无需执行".to_string())
                };
                // state.json 只补充“上次执行时间”，是否完成仍以当前扫描/marker 为准
                let detail = match state.applied(step.id, step.version) {
                    Some(record) => {
                        format!("{}（上次执行：{}）", check.detail, record.applied_at)
                    }
                    None => check.detail.clone(),
                };
                ItemStatus {
                    id: step.id.to_string(),
                    label: step.label.to_string(),
                    description: step.description.to_string(),
                    state: check.state,
                    detail,
                    risk: step.risk,
                    action_label: step.action_label.map(str::to_string),
                    available,
                    blocked_reason,
                    auto_at_startup: step.auto_at_startup,
                    advanced: step.advanced,
                }
            })
            .collect();

        // 高级/破坏性入口默认折叠，不参与域级标题与待处理计数
        let primary = || items.iter().filter(|item| !item.advanced);
        let state = primary().fold(ItemState::Ok, |acc, item| acc.worst(item.state));
        let attention = primary().filter(|item| item.state != ItemState::Ok).count();
        let summary = if attention == 0 {
            "全部正常".to_string()
        } else {
            let noun = match state {
                ItemState::Pending => "待处理",
                ItemState::Warning => "需注意",
                ItemState::Blocked => "不可用",
                ItemState::Unknown => "无法检测",
                ItemState::Ok => "正常",
            };
            format!("{attention} 项{noun}")
        };

        DomainStatus {
            domain,
            label: domain.label().to_string(),
            state,
            summary,
            items,
        }
    }

    fn bundle_status(
        &self,
        bundle: &'static BundleDef,
        checks: &[(&'static StepDef, CheckResult)],
    ) -> BundleStatus {
        let members: Vec<&'static StepDef> = bundle
            .action_ids
            .iter()
            .filter_map(|id| registry::step(id))
            .collect();
        let state = members.iter().fold(ItemState::Ok, |acc, step| {
            let check = checks
                .iter()
                .find(|(s, _)| s.id == step.id)
                .map(|(_, c)| c.state)
                .unwrap_or(ItemState::Unknown);
            acc.worst(check)
        });
        let available = !members.is_empty() && members.iter().all(|s| s.apply.is_some());
        let detail = if members.is_empty() {
            "组合中没有可识别的步骤".to_string()
        } else if !available {
            "组成步骤尚未全部提供执行入口".to_string()
        } else if state == ItemState::Ok {
            "当前数据无需处理".to_string()
        } else {
            format!(
                "将执行：{}",
                members
                    .iter()
                    .map(|s| s.label)
                    .collect::<Vec<_>>()
                    .join("、")
            )
        };

        BundleStatus {
            id: bundle.id.to_string(),
            label: bundle.label.to_string(),
            description: bundle.description.to_string(),
            state,
            detail,
            action_ids: bundle.action_ids.iter().map(|s| s.to_string()).collect(),
            available,
        }
    }

    // ============ 计划 ============

    pub fn plan(&self, action_ids: &[String], backup: Option<bool>) -> Result<MaintenancePlan> {
        let steps = registry::resolve(action_ids)?;
        for step in &steps {
            if step.apply.is_none() {
                bail!("操作「{}」尚未提供执行入口", step.label);
            }
        }

        let ctx = self.ctx();
        let mut plan = MaintenancePlan {
            action_ids: steps.iter().map(|s| s.id.to_string()).collect(),
            needs_idle: steps.iter().any(|s| s.needs_idle),
            ..Default::default()
        };
        for step in &steps {
            let check = (step.check)(&ctx);
            plan.files += check.files;
            plan.items += check.items;
            plan.bytes += check.bytes;
        }
        let any_backup = steps.iter().any(|s| s.needs_backup);
        plan.will_backup = backup.unwrap_or(any_backup) && any_backup;
        plan.backup_bytes = if plan.will_backup { plan.bytes } else { 0 };

        if plan.needs_idle {
            plan.requirements
                .push("执行期间不能有正在运行或排队的对话".to_string());
        }
        if plan.will_backup {
            plan.requirements
                .push("执行前会备份本次会改写的文件".to_string());
        } else if any_backup {
            plan.requirements
                .push("本次未启用备份；执行失败时只能依赖重跑收敛".to_string());
        }
        plan.notes.push(format!(
            "预计检查 {} 个文件、{} 项数据，共 {}",
            plan.files,
            plan.items,
            super::steps::files::human_bytes(plan.bytes)
        ));
        Ok(plan)
    }

    // ============ 执行 ============

    /// 桌面专项迁移复用运维独占队列，但用自己的细粒度恢复记录。
    pub(crate) async fn run_exclusive<T, F>(self: &Arc<Self>, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T> + Send + 'static,
    {
        let this = self.clone();
        self.engine
            .run_maintenance(move || {
                let _guard = this.begin_run()?;
                work()
            })
            .await
    }

    /// 独占执行。回调会被移动到阻塞线程，因此必须是 `'static`。
    pub async fn run<F>(
        self: &Arc<Self>,
        request: RunMaintenanceRequest,
        on_progress: F,
    ) -> Result<MaintenanceReport>
    where
        F: Fn(MaintenanceProgress) + Send + Sync + 'static,
    {
        let _guard = self.begin_run()?;
        self.cancel.store(false, Ordering::SeqCst);
        // 先校验一次，避免抢占队列后才发现参数不可执行
        let steps = registry::resolve(&request.action_ids)?;
        for step in &steps {
            if step.apply.is_none() {
                bail!("操作「{}」尚未提供执行入口", step.label);
            }
        }

        let this = self.clone();
        self.engine
            .run_maintenance(move || this.execute(&request, &on_progress))
            .await
    }

    fn execute(
        &self,
        request: &RunMaintenanceRequest,
        on_progress: &(dyn Fn(MaintenanceProgress) + Send + Sync),
    ) -> Result<MaintenanceReport> {
        let steps = registry::resolve(&request.action_ids)?;
        let resolved_ids: Vec<&str> = steps.iter().map(|step| step.id).collect();
        let bundle = registry::BUNDLES
            .iter()
            .find(|bundle| bundle.action_ids == resolved_ids.as_slice())
            .map(|bundle| bundle.id.to_string());
        let mut run_id = self.new_run_id(steps[0].id);
        let started_at = chrono::Local::now().to_rfc3339();

        // 备份只覆盖需要备份的步骤；未启用时 ctx.backup 为 None，步骤直接改写。
        let cfg = self.config.get();
        let any_backup = steps.iter().any(|step| step.needs_backup);
        let will_backup = request.backup.unwrap_or(any_backup) && any_backup;
        let backup_cell = will_backup.then(|| {
            RefCell::new(BackupWriter::new(
                journal::root(&cfg).join("backups").join(&run_id),
                cfg.data_root(),
            ))
        });
        // 独占分配失败仍按步骤失败报告，保留原先维护台的错误呈现与重试入口。
        let backup_error = backup_cell.as_ref().and_then(|cell| {
            let mut writer = cell.borrow_mut();
            match writer.reserve_unique() {
                Ok(()) => {
                    run_id = writer
                        .path()
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned();
                    None
                }
                Err(error) => Some(format!("{error:#}")),
            }
        });
        let mut ctx = self.ctx().with_cancel(&self.cancel);
        if let Some(cell) = backup_cell.as_ref() {
            ctx = ctx.with_backup(cell);
        }

        let mut reports = Vec::new();
        let mut cancelled = false;

        for step in steps {
            if self.cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }
            let sink = ProgressSink::new(&run_id, step.id, on_progress);
            sink.emit(ProgressPhase::Prepare, 0, 0, format!("准备{}", step.label));

            let Some(apply) = step.apply else {
                reports.push(StepReport {
                    action_id: step.id.to_string(),
                    status: RunStatus::Failed,
                    processed: 0,
                    changed: 0,
                    skipped: 0,
                    errors: vec![format!("操作「{}」尚未提供执行入口", step.label)],
                });
                continue;
            };

            let outcome = if step.needs_backup {
                match &backup_error {
                    Some(error) => Err(anyhow::anyhow!(error.clone())),
                    None => apply(&ctx, &sink),
                }
            } else {
                apply(&ctx, &sink)
            };
            match outcome {
                Ok(outcome) => {
                    let status = if outcome.cancelled {
                        RunStatus::Cancelled
                    } else if outcome.errors.is_empty() {
                        RunStatus::Ok
                    } else {
                        RunStatus::Partial
                    };
                    reports.push(StepReport {
                        action_id: step.id.to_string(),
                        status,
                        processed: outcome.processed,
                        changed: outcome.changed,
                        skipped: outcome.skipped,
                        errors: outcome.errors,
                    });
                    if outcome.cancelled {
                        cancelled = true;
                        break;
                    }
                }
                Err(e) => {
                    reports.push(StepReport {
                        action_id: step.id.to_string(),
                        status: RunStatus::Failed,
                        processed: 0,
                        changed: 0,
                        skipped: 0,
                        errors: vec![format!("{e:#}")],
                    });
                    // 需要备份的步骤只在备份失败时返回 Err；此时必须中止，
                    // 不能再执行后续依赖步骤（例如回填失败后重建向量）。
                    if step.needs_backup {
                        log::warn!(
                            target: "maintenance",
                            "步骤 {} 中止执行: {e:#}",
                            step.id
                        );
                        break;
                    }
                }
            }
        }

        let finished_at = chrono::Local::now().to_rfc3339();
        let status = if cancelled {
            RunStatus::Cancelled
        } else {
            overall_status(&reports)
        };
        let changed = reports.iter().map(|r| r.changed).sum();
        let errors: Vec<String> = reports
            .iter()
            .flat_map(|r| r.errors.iter().cloned())
            .collect();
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
        if will_backup {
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
            bundle,
            steps: resolved_ids.iter().map(|id| id.to_string()).collect(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            started_at: started_at.clone(),
            finished_at: finished_at.clone(),
            status,
            changed,
            errors: errors.clone(),
            backup: backup_path.clone(),
        };
        let root = journal::root(&self.config.get());
        if let Err(e) = journal::append_run(&root, &record) {
            log::warn!(target: "maintenance", "写入运行记录失败: {e:#}");
        }

        let mut state = journal::load_state(&root);
        for report in &reports {
            if report.status == RunStatus::Ok {
                if let Some(step) = registry::step(&report.action_id) {
                    state.record(
                        step.id,
                        step.version,
                        report.status,
                        report.changed,
                        report.skipped,
                    );
                }
            }
        }
        if let Err(e) = journal::save_state(&root, &state) {
            log::warn!(target: "maintenance", "写入维护状态失败: {e:#}");
        }

        Ok(MaintenanceReport {
            run_id,
            status,
            steps: reports,
            backup_path,
            started_at,
            finished_at,
        })
    }

    pub fn history(&self, limit: usize) -> Vec<RunRecord> {
        let root = journal::root(&self.config.get());
        journal::recent_runs(&root, limit.clamp(1, 200))
    }

    /// 启动体检提醒：每天最多扫描一次，有待处理项时返回数量。
    pub fn startup_reminder(&self) -> Result<Option<usize>> {
        let root = journal::root(&self.config.get());
        if !journal::reminder_due(&root) {
            return Ok(None);
        }
        let overview = self.overview()?;
        let attention = overview
            .domains
            .iter()
            .flat_map(|domain| domain.items.iter())
            .filter(|item| !item.advanced && item.state != ItemState::Ok)
            .count();
        journal::mark_reminded(&root)?;
        Ok((attention > 0).then_some(attention))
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
        let data_root = cfg.data_root();
        let backup_root = journal::root(&cfg).join("backups");
        let source = backup_root.join(run_id);
        if !source.is_dir() {
            bail!("备份不存在或已被清理: {run_id}");
        }

        let verified = backup::validate(&source)?;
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
            if original.as_deref() != Some(std::fs::read(source.join(&file.relative))?.as_slice()) {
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
            let restored = backup::ensure_safe_path(&data_root, &file.relative)
                .and_then(|()| backup::copy_verified_expected(&from, &target, file));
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
        MaintenanceCtx::new(
            &self.config,
            &self.sessions,
            self.vector.as_ref(),
            self.files.as_ref(),
        )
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
    checks: &mut [(&'static StepDef, CheckResult)],
    state: &MaintenanceState,
    source_state: Result<Option<bool>>,
) {
    let Some((_, check)) = checks
        .iter_mut()
        .find(|(step, _)| step.id == "vector.rebuild")
    else {
        return;
    };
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

/// 启动自动步骤的执行结果。调用方负责记录日志并决定是否提示。
pub struct AutoStepOutcome {
    pub step: &'static StepDef,
    pub result: Result<StepApply>,
}

/// 按注册表顺序执行 `auto_at_startup` 步骤。
///
/// 启动阶段 Engine 尚未构造，因此直接使用只读上下文调用 apply；这些步骤
/// 自身是幂等的，并通过 marker 短路。任何失败都返回给调用方，不在这里
/// 中止启动。
pub fn run_auto_steps(
    config: &ConfigStore,
    sessions: &FileSessionStore,
    vector: &dyn VectorStore,
    files: &FileStore,
) -> Vec<AutoStepOutcome> {
    let ctx = MaintenanceCtx::new(config, sessions, vector, files);
    let noop = |_: MaintenanceProgress| {};
    registry::STEPS
        .iter()
        .filter(|step| step.auto_at_startup)
        .filter_map(|step| step.apply.map(|apply| (step, apply)))
        .map(|(step, apply)| {
            let sink = ProgressSink::new("startup", step.id, &noop);
            AutoStepOutcome {
                step,
                result: apply(&ctx, &sink),
            }
        })
        .collect()
}

fn overall_status(reports: &[StepReport]) -> RunStatus {
    let failed = reports
        .iter()
        .filter(|r| r.status == RunStatus::Failed)
        .count();
    let partial = reports
        .iter()
        .filter(|r| r.status == RunStatus::Partial)
        .count();
    if failed == 0 && partial == 0 {
        RunStatus::Ok
    } else if failed == reports.len() {
        RunStatus::Failed
    } else {
        RunStatus::Partial
    }
}
