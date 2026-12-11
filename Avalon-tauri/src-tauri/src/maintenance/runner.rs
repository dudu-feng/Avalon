// 维护服务：体检、计划、独占执行与记录。
//
// 执行通过 Engine 的全局单写者队列获得独占许可：有对话运行或排队时直接拒绝，
// 避免重建向量库与正在进行的会话写入互相踩踏。实际执行体在 spawn_blocking 中。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{bail, Result};

use crate::config::ConfigStore;
use crate::engine::Engine;
use crate::session::FileSessionStore;
use crate::vector::VectorStore;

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

        let checks: Vec<(&'static StepDef, CheckResult)> = registry::STEPS
            .iter()
            .map(|step| (step, (step.check)(&ctx)))
            .collect();

        let domains = Domain::ALL
            .iter()
            .map(|domain| self.domain_status(*domain, &checks, &state))
            .collect();

        let bundles: Vec<BundleStatus> = registry::BUNDLES
            .iter()
            .map(|bundle| self.bundle_status(bundle, &checks))
            .collect();
        let recommended = bundles
            .iter()
            .filter(|b| b.available && b.state != ItemState::Ok)
            .cloned()
            .collect();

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
                }
            })
            .collect();

        let state = items
            .iter()
            .fold(ItemState::Ok, |acc, item| acc.worst(item.state));
        let attention = items.iter().filter(|i| i.state != ItemState::Ok).count();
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
        // P1 的可执行步骤都不改写数据（向量重建不备份）；保留字段供 P2 备份流程读取
        let _backup = request.backup;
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
        let ctx = self.ctx();
        let run_id = self.new_run_id(steps[0].id);
        let started_at = chrono::Local::now().to_rfc3339();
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
                Err(e) => reports.push(StepReport {
                    action_id: step.id.to_string(),
                    status: RunStatus::Failed,
                    processed: 0,
                    changed: 0,
                    skipped: 0,
                    errors: vec![format!("{e:#}")],
                }),
            }
        }

        let finished_at = chrono::Local::now().to_rfc3339();
        let status = overall_status(&reports);
        let changed = reports.iter().map(|r| r.changed).sum();
        let errors: Vec<String> = reports
            .iter()
            .flat_map(|r| r.errors.iter().cloned())
            .collect();

        let record = RunRecord {
            run_id: run_id.clone(),
            bundle: None,
            steps: request.action_ids.clone(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            started_at: started_at.clone(),
            finished_at: finished_at.clone(),
            status,
            changed,
            errors: errors.clone(),
            backup: None,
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
            backup_path: None,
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
