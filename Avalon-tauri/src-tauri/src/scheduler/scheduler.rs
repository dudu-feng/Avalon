// Scheduler：定时任务调度（L3 静默层调度 + L2 静默执行）
//
// 每次 check_due 检查到期任务，逐个 spawn 一次任务 run（作为 source=task 的 user 消息
// 写入 main），完成后记录执行元数据 + 发全局事件通知前端（未读角标），并按
// notify_channel 投递结果。检查节奏由 Heart 的固定周期任务驱动（30s）。
// 并发安全：全局队列有正在执行 / 排队中的消息时跳过本次触发（skip if busy）。

use std::sync::Arc;

use tauri::{AppHandle, Emitter};

use crate::engine::{Engine, EngineEvent, ReplyTarget, RunContext, RunOutcome, UserInput};
use crate::heart::{EventLevel, Heart, HeartEventKind};
use crate::session::MessageOrigin;

use super::store::TaskStore;
use super::{RunStatus, ScheduledTask, TaskNotifier};

pub struct Scheduler {
    engine: Arc<Engine>,
    store: Arc<TaskStore>,
    app: AppHandle,
    notifier: Arc<dyn TaskNotifier>,
    heart: Arc<Heart>,
}

impl Scheduler {
    pub fn new(
        engine: Arc<Engine>,
        store: Arc<TaskStore>,
        app: AppHandle,
        notifier: Arc<dyn TaskNotifier>,
        heart: Arc<Heart>,
    ) -> Self {
        Self {
            engine,
            store,
            app,
            notifier,
            heart,
        }
    }

    /// 检查到期任务并逐个 spawn，静默执行 + 全局事件通知。
    ///
    /// Heart 每 30s 扫描并登记到期任务，模型执行和通知在后台运行。
    pub fn check_due(&self) {
        for task in self.store.due_tasks() {
            // 统一会话只有一个写者：任一来源正在执行 / 排队时，任务本次直接跳过，
            // 不积压。30 秒后下一次检查仍到期，会再尝试
            if self.engine.pending_count() > 0 {
                log::debug!(target: "scheduler", "消息队列忙碌，跳过任务本次触发 {}", task.id);
                continue;
            }
            match self.store.claim_run(&task.id, None) {
                Ok(Some((claimed, run_index))) => self.spawn_run(claimed, run_index),
                Ok(None) => {}
                Err(error) => {
                    log::error!(target: "scheduler", "登记任务 {} 失败: {error:#}", task.id);
                }
            }
        }
    }

    pub fn retry_interrupted(&self, id: &str, run_index: usize) -> anyhow::Result<()> {
        let (task, run_index) = self
            .store
            .claim_run(id, Some(run_index))?
            .ok_or_else(|| anyhow::anyhow!("该任务的最新执行记录已变化，请刷新后再试"))?;
        self.spawn_run(task, run_index);
        Ok(())
    }

    fn spawn_run(&self, task: ScheduledTask, run_index: usize) {
        let _ = self.app.emit("task-run-updated", &task.id);
        let engine = self.engine.clone();
        let store = self.store.clone();
        let app = self.app.clone();
        let notifier = self.notifier.clone();
        let heart = self.heart.clone();
        self.heart.note_activity("task");
        tauri::async_runtime::spawn(async move {
            let started = std::time::Instant::now();
            log::info!(target: "scheduler", "触发任务 {} ({})", task.id, task.name);
            heart.publish(
                EventLevel::Info,
                Some(task.id.clone()),
                HeartEventKind::TaskTriggered {
                    task_id: task.id.clone(),
                    name: task.name.clone(),
                },
            );

            if let Err(e) = engine.init_session().await {
                log::warn!(target: "scheduler", "初始化主会话失败 {}: {e:#}", task.id);
            }

            // 任务不自动回复触发渠道；需要通知时由 notify_channel 在 run 后投递
            let origin = MessageOrigin::task_owner(Some(task.id.clone()), Some(task.name.clone()));
            let run = RunContext::new(
                Engine::new_run_id("task"),
                origin.clone(),
                ReplyTarget::None,
            );
            let input = UserInput {
                for_model: &task.prompt,
                for_history: &task.prompt,
                meta: Some(origin),
                attachments: Vec::new(),
                delivery_files: Vec::new(),
                image_acknowledgements: Vec::new(),
            };

            // 静默：过程事件不推前端，仅收集最终回复用于通知
            let mut final_text = String::new();
            let result = engine
                .run_with_input(input, run, |ev| {
                    if let EngineEvent::Done { result, .. } = ev {
                        final_text = result.message;
                    }
                })
                .await;

            // 失败原因必须落日志 —— 之前只把 Failed 记进 store，
            // 用户看到红点却查不出为什么失败
            let status = match &result {
                Ok(RunOutcome::Completed) => {
                    log::info!(target: "scheduler", "任务 {} 执行完成", task.id);
                    RunStatus::Succeeded
                }
                Ok(RunOutcome::Stopped) => RunStatus::Stopped,
                Err(e) => {
                    log::error!(target: "scheduler", "任务 {} 执行失败: {e:#}", task.id);
                    RunStatus::Failed
                }
            };

            if let Err(e) = store.finish_run(&task.id, run_index, status) {
                log::error!(target: "scheduler", "保存任务 {} 执行结果失败: {e:#}", task.id);
            }

            heart.publish(
                if result.is_ok() {
                    EventLevel::Info
                } else {
                    EventLevel::Warn
                },
                Some(task.id.clone()),
                HeartEventKind::TaskFinished {
                    task_id: task.id.clone(),
                    ok: status == RunStatus::Succeeded,
                    stopped: status == RunStatus::Stopped,
                    duration_ms: started.elapsed().as_millis() as u64,
                },
            );

            let _ = app.emit("task-finished", task.id.clone());

            // 执行结果先落盘，通知失败只更新对应执行记录的通知错误。
            if status == RunStatus::Succeeded && task.notify_channel != super::TaskNotifyChannel::None {
                let body = final_text.trim();
                if body.is_empty() {
                    log::warn!(target: "scheduler", "任务 {} 没有最终回复，跳过通知", task.id);
                } else if let Err(error) = notifier
                    .notify(
                        task.notify_channel,
                        task.notify_target.as_deref(),
                        task.notify_title(),
                        body,
                    )
                    .await
                {
                    log::warn!(target: "scheduler", "任务 {} 结果通知发送失败: {error:#}", task.id);
                    if let Err(e) =
                        store.record_notify_error(&task.id, run_index, format!("{error:#}"))
                    {
                        log::error!(target: "scheduler", "保存任务 {} 的通知错误失败: {e:#}", task.id);
                    }
                    let _ = app.emit("task-run-updated", &task.id);
                }
            }
        });
    }
}
