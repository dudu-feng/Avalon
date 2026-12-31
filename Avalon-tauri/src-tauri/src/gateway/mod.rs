//! 主会话消息入口。只在后端装配时分发各来源的能力，运行登记和排队仍归 Engine。
use std::sync::Arc;

use anyhow::Result;

use crate::engine::{Engine, EngineEvent, ReplyTarget, RunContext, RunOutcome, UserInput};
use crate::session::MessageOrigin;

#[derive(Clone)]
pub(crate) struct MessageGateway {
    engine: Arc<Engine>,
}

pub(crate) struct DesktopIngress(MessageGateway);

#[derive(Clone)]
pub(crate) struct TaskIngress(MessageGateway);

impl MessageGateway {
    pub(crate) fn new(engine: Arc<Engine>) -> Self {
        Self { engine }
    }

    pub(crate) fn desktop(&self) -> DesktopIngress {
        DesktopIngress(self.clone())
    }

    pub(crate) fn task(&self) -> TaskIngress {
        TaskIngress(self.clone())
    }

    async fn submit_main(
        &self,
        input: UserInput<'_>,
        run: RunContext,
        can_start: crate::engine::StartCheck<'_>,
        on_event: impl FnMut(EngineEvent) + Send,
    ) -> Result<RunOutcome> {
        self.engine
            .run_main(input, run, on_event, None, can_start)
            .await
    }
}

impl DesktopIngress {
    pub(crate) async fn submit(
        &self,
        input: UserInput<'_>,
        run_id: Option<String>,
        expected_session_id: String,
        on_event: impl FnMut(EngineEvent) + Send,
    ) -> Result<RunOutcome> {
        let id = run_id
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| Engine::new_run_id("desktop"));
        let mut run = RunContext::desktop(id);
        run.expected_session_id = Some(expected_session_id);
        self.0.submit_main(input, run, None, on_event).await
    }

    pub(crate) fn stop(&self, run_id: &str) {
        self.0.engine.stop_chat(run_id);
    }

    pub(crate) fn active(&self) -> (usize, Vec<RunContext>) {
        (self.0.engine.pending_count(), self.0.engine.active_runs())
    }
}

impl TaskIngress {
    /// 队列还包括会话控制和维护操作，不能用活动聊天数代替。
    pub(crate) fn has_pending(&self) -> bool {
        self.0.engine.pending_count() > 0
    }

    pub(crate) async fn prepare_main(&self) -> Result<()> {
        self.0.engine.init_session().await
    }

    pub(crate) async fn submit(
        &self,
        task_id: &str,
        prompt: &str,
        can_start: impl Fn() -> Result<bool> + Sync + Send,
        on_event: impl FnMut(EngineEvent) + Send,
    ) -> Result<RunOutcome> {
        let run = RunContext::new(
            Engine::new_run_id("task"),
            MessageOrigin::task_owner(Some(task_id.to_owned()), None),
            ReplyTarget::None,
        );
        self.0
            .submit_main(UserInput::plain(prompt), run, Some(&can_start), on_event)
            .await
    }
}
