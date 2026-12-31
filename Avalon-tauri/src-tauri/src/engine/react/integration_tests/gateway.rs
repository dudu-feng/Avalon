//! 消息入口的行为基线。使用真实会话与队列，仅替换模型和通知平台。
use super::review7_b_network::{good, Site};
use super::*;
use crate::scheduler::{
    parse_schedule, scheduler::execute_claimed, RunStatus, ScheduledTask, TaskNotifyChannel,
    TaskSource, TaskStore,
};

fn due_task(f: &Fixture) -> (Arc<TaskStore>, ScheduledTask) {
    let store = Arc::new(TaskStore::new(f.root.join("tasks.json")));
    let task = store
        .create(
            TaskSource::User,
            "合成提醒",
            "task-input",
            parse_schedule("once", "2020-01-01").unwrap(),
            TaskNotifyChannel::Qq,
            Some("U1"),
        )
        .unwrap();
    (store, task)
}

#[tokio::test]
async fn desktop_and_task_share_history_but_only_task_notifies() {
    let site = Site::new().await;
    let f = Fixture::new(&site.listener);
    let engine = review7_b::engine(&f);
    let session = f.on_disk().id;
    let gateway = crate::gateway::MessageGateway::new(engine.clone());
    let desktop = gateway.desktop();
    let mut events = Vec::new();
    let work = desktop.submit(
        UserInput::plain("desktop-input"),
        Some("desktop-one".into()),
        session.clone(),
        |event| match event {
            EngineEvent::MessageDelta { .. } => events.push("delta"),
            EngineEvent::Done { .. } => {
                assert_eq!(f.on_disk().messages.len(), 2, "Done 之前必须已提交");
                events.push("done");
            }
            _ => {}
        },
    );
    let (result, requests) = site.serve(work, |_, _| good()).await;
    assert_eq!(result.unwrap(), RunOutcome::Completed);
    assert_eq!(events, ["delta", "done"]);
    assert_eq!(requests.len(), 1);
    assert!(requests[0].0.ends_with("completions"));

    let (store, task) = due_task(&f);
    let (task, index) = store.claim_run(&task.id, None).unwrap().unwrap();
    let work = execute_claimed(
        gateway.task(),
        store.clone(),
        site.notifier(&f),
        &task,
        index,
    );
    let (result, requests) = site
        .serve(work, |path, _| {
            if path.contains("/messages") {
                assert_eq!(store.list()[0].runs[index].status, RunStatus::Succeeded);
                assert!(engine.active_runs().is_empty());
            }
            good()
        })
        .await;
    assert_eq!(result.unwrap(), RunStatus::Succeeded);
    let mut models = requests.iter().filter(|(p, _)| p.ends_with("completions"));
    let body = models.next().unwrap().1["messages"].to_string();
    assert!(body.contains("desktop-input") && body.contains("task-input"));
    assert!(models.next().is_none());
    assert_eq!(
        requests
            .iter()
            .filter(|(p, _)| p.contains("/messages"))
            .count(),
        1
    );
    let disk = f.on_disk();
    assert_eq!(disk.id, session);
    assert_eq!(disk.messages.len(), 4);
    let users: Vec<_> = disk
        .messages
        .iter()
        .filter_map(|m| match m {
            Message::User { meta, .. } => meta.as_ref(),
            _ => None,
        })
        .collect();
    assert_eq!(users.len(), 2);
    assert_eq!(users[0].source, MessageSource::Desktop);
    assert_eq!(users[0].run_id.as_deref(), Some("desktop-one"));
    assert_eq!(users[1].source, MessageSource::Task);
    assert_eq!(users[1].task_id.as_deref(), Some(task.id.as_str()));
    assert_ne!(users[1].run_id.as_ref().unwrap(), &task.runs[index].id);
    assert!(users.iter().all(|u| u.trust == TrustLevel::Owner));
    assert_eq!(engine.pending_count(), 0);
}

#[tokio::test]
async fn automatic_claim_waits_for_both_running_and_waiting_tickets() {
    use crate::scheduler::scheduler::claim_due;
    let site = Site::new().await;
    let f = Fixture::new(&site.listener);
    let engine = review7_b::engine(&f);
    let ingress = crate::gateway::MessageGateway::new(engine.clone()).task();
    let (store, task) = due_task(&f);
    let held = engine.queue.acquire(9).await;
    let check_deferred = || {
        assert!(engine.active_runs().is_empty());
        assert!(claim_due(&ingress, &store, &task.id).unwrap().is_none());
        let saved = store.list();
        assert_eq!(saved[0].last_run_at, task.last_run_at);
        assert!(saved[0].runs.is_empty());
    };
    check_deferred();
    let mut waiting = std::pin::pin!(engine.queue.acquire(0));
    assert!(futures_util::poll!(waiting.as_mut()).is_pending());
    drop(held);
    assert!(!engine.is_busy());
    check_deferred();
    let desktop_permit = waiting.await;
    check_deferred();
    drop(desktop_permit);
    assert!(claim_due(&ingress, &store, &task.id).unwrap().is_some());
    assert!(claim_due(&ingress, &store, &task.id).unwrap().is_none());
    assert_eq!(store.list()[0].runs.len(), 1);
}

#[tokio::test]
async fn interrupted_retry_can_queue_and_init_failure_is_settled_without_model() {
    let site = Site::new().await;
    let f = Fixture::new(&site.listener);
    let engine = review7_b::engine(&f);
    let ingress = crate::gateway::MessageGateway::new(engine.clone()).task();
    let (store, task) = due_task(&f);
    let (_, first) = store.claim_run(&task.id, None).unwrap().unwrap();
    store.recover_interrupted().unwrap();
    let held = engine.queue.acquire(0).await;
    assert!(ingress.has_pending());
    let (retry, index) = store.claim_run(&task.id, Some(first)).unwrap().unwrap();
    assert_ne!(retry.runs[first].id, retry.runs[index].id);
    let mut work = std::pin::pin!(execute_claimed(
        ingress,
        store.clone(),
        site.notifier(&f),
        &retry,
        index,
    ));
    assert!(futures_util::poll!(work.as_mut()).is_pending());
    // 仅在本测试的临时数据目录制造不可读的主会话。
    let path = f.config.get().session_path().join("current/main.json");
    std::fs::rename(&path, path.with_extension("saved")).unwrap();
    std::fs::create_dir(&path).unwrap();
    drop(held);
    let (result, seen) = site.serve(work, |_, _| good()).await;
    assert!(result.is_err());
    assert!(seen.is_empty());
    let saved = store.list();
    assert_eq!(saved[0].runs[first].status, RunStatus::Interrupted);
    assert_eq!(saved[0].runs[index].status, RunStatus::Failed);
    assert!(engine.active_runs().is_empty());
    assert_eq!(engine.pending_count(), 0);
}

#[derive(PartialEq)]
enum WaitingFor {
    Init,
    Execution,
    StoppedHistory,
}

async fn delete_before_admission(stage: WaitingFor) {
    let site = Site::new().await;
    let f = Fixture::new(&site.listener);
    let engine = review7_b::engine(&f);
    let (store, task) = due_task(&f);
    let (task, index) = store.claim_run(&task.id, None).unwrap().unwrap();
    let held = engine.queue.acquire(0).await;
    let gateway = crate::gateway::MessageGateway::new(engine.clone());
    let mut work = std::pin::pin!(execute_claimed(
        gateway.task(),
        store.clone(),
        site.notifier(&f),
        &task,
        index
    ));
    assert!(futures_util::poll!(work.as_mut()).is_pending());
    assert!(engine.active_runs().is_empty());
    if stage == WaitingFor::Init {
        store.delete(&task.id).unwrap();
        drop(held);
    } else {
        // 在初始化票据之后插入控制操作，确保任务已登记但尚未取得运行许可。
        let mut control = std::pin::pin!(engine.queue.acquire(0));
        assert!(futures_util::poll!(control.as_mut()).is_pending());
        drop(held);
        assert!(futures_util::poll!(work.as_mut()).is_pending());
        let control = tokio::time::timeout(Duration::from_secs(2), control)
            .await
            .unwrap();
        let active = engine.active_runs();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].origin.task_id.as_deref(), Some(task.id.as_str()));
        assert!(matches!(active[0].reply, crate::engine::ReplyTarget::None));
        if stage == WaitingFor::StoppedHistory {
            gateway.desktop().stop(&active[0].run_id);
            // 让停止分支撤掉原票据，排队等待补写历史。
            assert!(futures_util::poll!(work.as_mut()).is_pending());
        }
        store.delete(&task.id).unwrap();
        drop(control);
    }
    let (result, seen) = site.serve(work, |_, _| good()).await;
    assert!(seen.is_empty(), "删除后不应调用模型或通知平台");
    assert_eq!(result.unwrap(), RunStatus::Stopped);
    // 已删除任务在列表中不可见，直接核对原执行记录的持久状态。
    let bytes = std::fs::read(f.root.join("tasks.json")).unwrap();
    let saved: Vec<ScheduledTask> = serde_json::from_slice(&bytes).unwrap();
    assert!(saved[0].deleted);
    assert_eq!(saved[0].runs[index].id, task.runs[index].id);
    assert_eq!(saved[0].runs[index].status, RunStatus::Stopped);
    assert!(f.on_disk().messages.is_empty());
    assert!(engine.active_runs().is_empty());
    assert_eq!(engine.pending_count(), 0);
}

#[tokio::test]
async fn deleted_while_waiting_for_init() {
    delete_before_admission(WaitingFor::Init).await;
}

#[tokio::test]
async fn deleted_while_waiting_for_execution() {
    delete_before_admission(WaitingFor::Execution).await;
}

#[tokio::test]
async fn deleted_while_waiting_to_save_stopped_input() {
    delete_before_admission(WaitingFor::StoppedHistory).await;
}

#[tokio::test]
async fn duplicate_desktop_id_does_not_replace_original_stop_sender() {
    let site = Site::new().await;
    let f = Fixture::new(&site.listener);
    let engine = review7_b::engine(&f);
    let held = engine.queue.acquire(0).await;
    let desktop = crate::gateway::MessageGateway::new(engine.clone()).desktop();
    let session = f.on_disk().id;
    let mut first = std::pin::pin!(desktop.submit(
        UserInput::plain("first"),
        Some("same-id".into()),
        session.clone(),
        |_| {},
    ));
    assert!(futures_util::poll!(first.as_mut()).is_pending());
    let duplicate = desktop.submit(
        UserInput::plain("second"),
        Some("same-id".into()),
        session,
        |_| panic!("重复消息不能产生事件"),
    );
    assert!(tokio::time::timeout(Duration::from_secs(2), duplicate)
        .await
        .unwrap()
        .is_err());
    let (pending, active) = desktop.active();
    assert_eq!(pending, 2);
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].run_id, "same-id");
    assert!(matches!(
        active[0].reply,
        crate::engine::ReplyTarget::Desktop
    ));
    desktop.stop("same-id");
    assert!(futures_util::poll!(first.as_mut()).is_pending());
    assert!(f.on_disk().messages.is_empty());
    drop(held);
    let (outcome, seen) = site.serve(first, |_, _| good()).await;
    assert_eq!(outcome.unwrap(), RunOutcome::Stopped);
    assert!(seen.is_empty());
    let disk = f.on_disk();
    assert_eq!(
        disk.messages
            .iter()
            .filter(|m| matches!(m, Message::User { .. }))
            .count(),
        1
    );
    assert!(matches!(&disk.messages[0], Message::User { content, .. } if content == "first"));
    assert!(engine.active_runs().is_empty());
    assert_eq!(engine.pending_count(), 0);
}
