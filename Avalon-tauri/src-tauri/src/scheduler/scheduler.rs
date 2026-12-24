// 心跳只负责登记；执行主体与桌面事件分开，测试复用正式路径。
use super::{RunStatus, ScheduledTask, TaskNotifier, TaskStore};
use crate::engine::{Engine, EngineEvent, ReplyTarget, RunContext, RunOutcome, UserInput};
use crate::heart::{EventLevel, Heart, HeartEventKind};
use crate::session::MessageOrigin;
use std::sync::Arc;
use tauri::{AppHandle, Emitter};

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
    pub fn check_due(&self) {
        for task in self.store.due_tasks() {
            if self.engine.pending_count() > 0 {
                continue;
            }
            match self.store.claim_run(&task.id, None) {
                Ok(Some((claimed, index))) => self.spawn_run(claimed, index),
                Ok(None) => {}
                Err(error) => {
                    log::error!(target: "scheduler", "登记任务 {} 失败: {error:#}", task.id)
                }
            }
        }
    }
    pub fn retry_interrupted(&self, id: &str, index: usize) -> anyhow::Result<()> {
        let (task, index) = self
            .store
            .claim_run(id, Some(index))?
            .ok_or_else(|| anyhow::anyhow!("该任务的最新执行记录已变化，请刷新后再试"))?;
        self.spawn_run(task, index);
        Ok(())
    }
    fn spawn_run(&self, task: ScheduledTask, index: usize) {
        let _ = self.app.emit("task-run-updated", &task.id);
        let engine = self.engine.clone();
        let store = self.store.clone();
        let app = self.app.clone();
        let notifier = self.notifier.clone();
        let heart = self.heart.clone();
        heart.note_activity("task");
        tauri::async_runtime::spawn(async move {
            let started = std::time::Instant::now();
            heart.publish(
                EventLevel::Info,
                Some(task.id.clone()),
                HeartEventKind::TaskTriggered {
                    task_id: task.id.clone(),
                    name: task.name.clone(),
                },
            );
            let result = execute_claimed(engine, store, notifier, &task, index).await;
            match result {
                Ok(status) => {
                    heart.publish(
                        if status == RunStatus::Failed {
                            EventLevel::Warn
                        } else {
                            EventLevel::Info
                        },
                        Some(task.id.clone()),
                        HeartEventKind::TaskFinished {
                            task_id: task.id.clone(),
                            ok: status == RunStatus::Succeeded,
                            stopped: status == RunStatus::Stopped,
                            duration_ms: started.elapsed().as_millis() as u64,
                        },
                    );
                    let _ = app.emit("task-finished", &task.id);
                }
                Err(error) => {
                    log::error!(target: "scheduler", "任务 {} 收尾未完成: {error:#}", task.id)
                }
            }
            let _ = app.emit("task-run-updated", &task.id);
        });
    }
}

pub(crate) async fn execute_claimed(
    engine: Arc<Engine>,
    store: Arc<TaskStore>,
    notifier: Arc<dyn TaskNotifier>,
    task: &ScheduledTask,
    index: usize,
) -> anyhow::Result<RunStatus> {
    if store.check_execution(task, index, false).is_err() {
        store.finish_claimed(task, index, RunStatus::Stopped)?;
        return Ok(RunStatus::Stopped);
    }
    if let Err(error) = engine.init_session().await {
        store.finish_claimed(task, index, RunStatus::Failed)?;
        return Err(error);
    }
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
    let mut text = String::new();
    let result = engine
        .run_with_input(input, run, |event| {
            if let EngineEvent::Done { result, .. } = event {
                text = result.message;
            }
        })
        .await;
    let status = match result {
        Ok(RunOutcome::Completed) => RunStatus::Succeeded,
        Ok(RunOutcome::Stopped) => RunStatus::Stopped,
        Err(error) => {
            log::error!(target: "scheduler", "任务 {} 执行失败: {error:#}", task.id);
            RunStatus::Failed
        }
    };
    store.finish_claimed(task, index, status)?;
    if status == RunStatus::Succeeded
        && task.notify_channel != super::TaskNotifyChannel::None
        && !text.trim().is_empty()
    {
        let authorization: super::notifier::NotificationAuthorization = {
            let store = store.clone();
            let task = task.clone();
            Arc::new(move || {
                store.check_execution(&task, index, true).map_err(|error| {
                    error.context(crate::channel::common::lifecycle::AuthorizationCancelled)
                })
            })
        };
        use super::NotifyStatus;
        if let Err(error) = authorization() {
            store.record_notification(
                task,
                index,
                NotifyStatus::Cancelled,
                Some(format!("{error:#}")),
            )?;
            return Ok(status);
        }
        let destination =
            match notifier.resolve_target(task.notify_channel, task.notify_target.as_deref()) {
                Ok(target) => target,
                Err(error) => {
                    store.record_notification(
                        task,
                        index,
                        NotifyStatus::NotAttempted,
                        Some(format!("{error:#}")),
                    )?;
                    return Ok(status);
                }
            };
        let authorization: super::notifier::NotificationAuthorization = {
            let notifier = notifier.clone();
            let task = task.clone();
            let destination = destination.clone();
            Arc::new(move || {
                authorization()?;
                if notifier
                    .resolve_target(task.notify_channel, task.notify_target.as_deref())
                    .ok()
                    .as_ref()
                    != Some(&destination)
                {
                    return Err(crate::channel::common::lifecycle::AuthorizationCancelled.into());
                }
                Ok(())
            })
        };
        // 发送前持久登记待核对。崩溃或回执保存失败后重开仍不能自动重发。
        store.begin_notification(task, index, destination)?;
        let result = notifier
            .notify_authorized(
                task.notify_channel,
                task.notify_target.as_deref(),
                task.notify_title(),
                text.trim(),
                authorization,
            )
            .await;
        let (notify_status, error) = match result {
            Ok(()) => (
                if task.notify_channel == super::TaskNotifyChannel::Desktop {
                    NotifyStatus::EventEmitted
                } else {
                    NotifyStatus::Confirmed
                },
                None,
            ),
            Err(error) => (
                super::notifier::failure_status(&error),
                Some(format!("{error:#}")),
            ),
        };
        store.record_notification(task, index, notify_status, error)?;
    }
    Ok(status)
}
