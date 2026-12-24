use super::*;

fn due_task(store: &TaskStore) -> ScheduledTask {
    let at = (chrono::Local::now() - chrono::Duration::minutes(5))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    store
        .create(
            TaskSource::User,
            "测试",
            "测试",
            ScheduleType::Once { at },
            TaskNotifyChannel::None,
            None,
        )
        .unwrap()
}

fn test_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "avalon-scheduler-{}-{name}.json",
        std::process::id()
    ))
}

#[test]
fn claim_survives_restart_and_manual_retry_creates_one_record() {
    let path = test_path("interrupted");
    let store = TaskStore::new(path.clone());
    let task = due_task(&store);
    let (_, first) = store.claim_run(&task.id, None).unwrap().unwrap();
    assert!(store.claim_run(&task.id, None).unwrap().is_none());
    drop(store);

    let store = TaskStore::new(path.clone());
    store.recover_interrupted().unwrap();
    assert_eq!(store.list()[0].runs[first].status, RunStatus::Interrupted);
    assert_eq!(store.unread_count(), 1);
    assert!(store.claim_run(&task.id, None).unwrap().is_none());
    let (_, retry) = store.claim_run(&task.id, Some(first)).unwrap().unwrap();
    assert!(store.claim_run(&task.id, Some(first)).unwrap().is_none());
    store
        .finish_run(&task.id, retry, RunStatus::Succeeded)
        .unwrap();
    let task = &store.list()[0];
    assert_eq!(task.runs[first].status, RunStatus::Interrupted);
    assert_eq!(task.runs[retry].status, RunStatus::Succeeded);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn notification_failure_does_not_change_the_result_or_reopen_the_schedule() {
    let path = test_path("notify");
    let store = TaskStore::new(path.clone());
    let task = due_task(&store);
    let (_, index) = store.claim_run(&task.id, None).unwrap().unwrap();
    store
        .finish_run(&task.id, index, RunStatus::Succeeded)
        .unwrap();
    assert!(store.claim_run(&task.id, None).unwrap().is_none());
    store
        .record_notify_error(&task.id, index, "超时".into())
        .unwrap();
    drop(store);

    let store = TaskStore::new(path.clone());
    assert!(store.due_tasks().is_empty());
    let result = &store.list()[0].runs[index];
    assert_eq!(result.status, RunStatus::Succeeded);
    assert_eq!(result.notify_error.as_deref(), Some("超时"));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn failed_claim_leaves_the_task_available_and_creates_no_run() {
    let path = test_path("claim");
    let store = TaskStore::new(path.clone());
    let task = due_task(&store);
    let blocked = path.with_extension("json.tmp");
    std::fs::create_dir(&blocked).unwrap();
    assert!(store.claim_run(&task.id, None).is_err());
    assert!(store.list()[0].runs.is_empty());
    assert_eq!(store.due_tasks().len(), 1);
    std::fs::remove_dir(blocked).unwrap();
    std::fs::remove_file(path).unwrap();
}
