// 维护服务：体检、计划、独占执行与记录。
//
// 执行通过 Engine 的全局单写者队列获得独占许可：有对话运行或排队时直接拒绝，
// 避免重建向量库与正在进行的会话写入互相踩踏。实际执行体在 spawn_blocking 中。

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{bail, Result};

use crate::config::ConfigStore;
use crate::engine::Engine;
use crate::session::FileSessionStore;
use crate::vector::VectorStore;

use super::backup::BackupWriter;
use super::journal::{self, MaintenanceState};
use super::registry::{self, BundleDef, StepDef};
use super::types::{
    BundleStatus, CheckResult, Domain, DomainStatus, ItemState, ItemStatus, MaintenanceCtx,
    MaintenanceOverview, MaintenancePlan, MaintenanceProgress, MaintenanceReport, ProgressPhase,
    ProgressSink, RunMaintenanceRequest, RunRecord, RunStatus, StepReport,
};

/// 维护台单次最多保留的历史记录条数
const HISTORY_LIMIT: usize = 20;

pub struct MaintenanceService {
    config: ConfigStore,
    sessions: Arc<FileSessionStore>,
    vector: Arc<dyn VectorStore>,
    engine: Arc<Engine>,
    running: AtomicBool,
    run_seq: AtomicU64,
}

impl MaintenanceService {
    pub fn new(
        config: ConfigStore,
        sessions: Arc<FileSessionStore>,
        vector: Arc<dyn VectorStore>,
        engine: Arc<Engine>,
    ) -> Self {
        Self {
            config,
            sessions,
            vector,
            engine,
            running: AtomicBool::new(false),
            run_seq: AtomicU64::new(0),
        }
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
        mark_stale_vector(&mut checks, &state);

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
        let run_id = self.new_run_id(steps[0].id);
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
        let mut ctx = self.ctx();
        if let Some(cell) = backup_cell.as_ref() {
            ctx = ctx.with_backup(cell);
        }

        let mut reports = Vec::new();

        for step in steps {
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

            match apply(&ctx, &sink) {
                Ok(outcome) => {
                    let status = if outcome.errors.is_empty() {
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
        let status = overall_status(&reports);
        let changed = reports.iter().map(|r| r.changed).sum();
        let errors: Vec<String> = reports
            .iter()
            .flat_map(|r| r.errors.iter().cloned())
            .collect();
        let backup_path = backup_cell.as_ref().and_then(|cell| {
            let writer = cell.borrow();
            (writer.files() > 0).then(|| writer.path().display().to_string())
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

    // ============ 内部 ============

    fn ctx(&self) -> MaintenanceCtx<'_> {
        MaintenanceCtx::new(&self.config, &self.sessions, self.vector.as_ref())
    }

    fn new_run_id(&self, step_id: &str) -> String {
        let seq = self.run_seq.fetch_add(1, Ordering::Relaxed);
        let prefix = step_id.split('.').next().unwrap_or("run");
        format!(
            "{}-{prefix}-{seq}",
            chrono::Local::now().format("%Y%m%d-%H%M%S")
        )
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

/// 回填成功但之后没有重建过向量时，即使块数一致也提示重建：
/// v2 元信息会改变 embed_text，旧索引不再对应当前内容。
fn mark_stale_vector(checks: &mut [(&'static StepDef, CheckResult)], state: &MaintenanceState) {
    let Some(backfill) = state.applied("session.chunks_v2_backfill", 1) else {
        return;
    };
    if backfill.changed == 0 {
        return;
    }
    let stale = state
        .applied("vector.rebuild", 1)
        .map(|vector| vector.applied_at <= backfill.applied_at)
        .unwrap_or(true);
    if !stale {
        return;
    }
    if let Some((_, check)) = checks
        .iter_mut()
        .find(|(step, _)| step.id == "vector.rebuild")
    {
        if check.state != ItemState::Unknown {
            check.state = check.state.worst(ItemState::Pending);
            check.detail = format!("{}；上次重建早于 v2 回填，建议重建", check.detail);
        }
    }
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
