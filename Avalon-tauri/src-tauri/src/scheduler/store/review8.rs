use super::*;
use crate::tool::scheduler_tools::update_scheduled_task;
use serde_json::json;

struct Fixture {
    root: PathBuf,
    store: TaskStore,
    task: ScheduledTask,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "avalon-scheduler-review8-{:032x}",
            rand::random::<u128>()
        ));
        fs::create_dir(&root).unwrap();
        let store = TaskStore::new(root.join("tasks.json"));
        let task = store
            .create(
                TaskSource::User,
                "原任务",
                "合成输入",
                super::super::parse_schedule("once", "2020-01-01 10:00").unwrap(),
                TaskNotifyChannel::Qq,
                Some("old-user"),
            )
            .unwrap();
        Self { root, store, task }
    }
    fn args(&self) -> serde_json::Value {
        json!({"task_id":self.task.id,"name":"改名","prompt":self.task.prompt,"schedule_type":"once","schedule_value":"2020-01-01 10:00"})
    }
    fn saved(&self) -> ScheduledTask {
        TaskStore::new(self.root.join("tasks.json"))
            .list()
            .remove(0)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

#[test]
fn stale_claim_cannot_start_or_settle_a_different_run() {
    let f = Fixture::new();
    let (mut stale, index) = f.store.claim_run(&f.task.id, None).unwrap().unwrap();
    stale.runs[index].id = "previous-run".into();
    assert!(f.store.can_start(&stale, index).is_err());
    assert!(f
        .store
        .finish_claimed(&stale, index, RunStatus::Stopped)
        .is_err());
    assert_eq!(f.saved().runs[index].status, RunStatus::Running);
}

#[test]
fn scheduler_review8_tool_omission_preserves_notification_after_reopen() {
    let f = Fixture::new();
    assert!(update_scheduled_task(&f.args(), &f.store).contains("已更新"));
    assert_eq!(f.saved().notify_channel, TaskNotifyChannel::Qq);
    assert_eq!(f.saved().notify_target.as_deref(), Some("old-user"));
    for channel in [TaskNotifyChannel::None, TaskNotifyChannel::Desktop] {
        let task = f
            .store
            .create(
                TaskSource::User,
                "旧设置",
                "合成输入",
                f.task.schedule.clone(),
                channel,
                Some("inactive-legacy-target"),
            )
            .unwrap();
        let mut args = f.args();
        args["task_id"] = json!(task.id);
        assert!(update_scheduled_task(&args, &f.store).contains("已更新"));
        let current = f
            .store
            .list()
            .into_iter()
            .find(|t| t.id == task.id)
            .unwrap();
        assert_eq!(current.notify_channel, channel);
        assert_eq!(
            current.notify_target.as_deref(),
            Some("inactive-legacy-target")
        );
        assert_eq!(current.notify_version, 0);
    }
}

#[test]
fn scheduler_review8_stale_definition_is_rejected_without_reverting_destination() {
    let f = Fixture::new();
    let mut newer = f.args();
    newer["notify_channel"] = json!("qq");
    newer["notify_target"] = json!("new-user");
    assert!(update_scheduled_task(&newer, &f.store).contains("已更新"));
    let mut stale = f.args();
    stale["expected_revision"] = json!(0);
    stale["notify_channel"] = json!("qq");
    stale["notify_target"] = json!("old-user");
    assert!(update_scheduled_task(&stale, &f.store).contains("冲突"));
    assert_eq!(f.saved().notify_target.as_deref(), Some("new-user"));
}

#[test]
fn scheduler_review8_explicit_none_clears_notification_and_target() {
    let f = Fixture::new();
    let mut args = f.args();
    args["notify_channel"] = json!("none");
    assert!(update_scheduled_task(&args, &f.store).contains("已更新"));
    assert_eq!(f.saved().notify_channel, TaskNotifyChannel::None);
    assert_eq!(f.saved().notify_target, None);
}

#[test]
fn scheduler_review8_invalid_notification_input_does_not_silently_disable() {
    for invalid in [json!(null), json!(""), json!(42)] {
        let f = Fixture::new();
        let mut args = f.args();
        args["notify_channel"] = invalid;
        assert!(update_scheduled_task(&args, &f.store).contains("参数错误"));
        assert_eq!(f.saved().notify_target.as_deref(), Some("old-user"));
    }
}

#[test]
fn scheduler_review8_notification_patch_distinguishes_clear_change_and_omission() {
    for target in [json!(null), json!(""), json!("   "), json!("new-user")] {
        let f = Fixture::new();
        let mut args = f.args();
        args["notify_target"] = target.clone();
        assert!(update_scheduled_task(&args, &f.store).contains("已更新"));
        assert_eq!(f.saved().notify_channel, TaskNotifyChannel::Qq);
        assert_eq!(
            f.saved().notify_target.as_deref(),
            if target == json!("new-user") {
                Some("new-user")
            } else {
                None
            }
        );
    }
    let f = Fixture::new();
    let mut args = f.args();
    args["notify_channel"] = json!("feishu");
    assert!(update_scheduled_task(&args, &f.store).contains("已更新"));
    assert_eq!(f.saved().notify_channel, TaskNotifyChannel::Feishu);
    assert_eq!(f.saved().notify_target, None);
    args["notify_target"] = json!("new-chat");
    assert!(update_scheduled_task(&args, &f.store).contains("已更新"));
    assert_eq!(f.saved().notify_target.as_deref(), Some("new-chat"));
}

#[test]
fn scheduler_review8_only_definition_changes_advance_revision() {
    let f = Fixture::new();
    let (claimed, index) = f.store.claim_run(&f.task.id, None).unwrap().unwrap();
    f.store
        .finish_claimed(&claimed, index, RunStatus::Succeeded)
        .unwrap();
    let displayed = [super::super::TaskReadRun {
        index,
        id: claimed.runs[index].id.clone(),
        triggered_at: claimed.runs[index].triggered_at.clone(),
        status: RunStatus::Succeeded,
    }];
    f.store.mark_read_displayed(&f.task.id, &displayed).unwrap();
    assert_eq!(f.saved().definition_revision, 0);
    let mut args = f.args();
    args["expected_revision"] = json!(0);
    assert!(update_scheduled_task(&args, &f.store).contains("已更新"));
    assert_eq!(f.saved().definition_revision, 1);
    args["expected_revision"] = json!(1);
    assert!(update_scheduled_task(&args, &f.store).contains("已更新"));
    assert_eq!(f.saved().definition_revision, 1);
    f.store.toggle(&f.task.id, false).unwrap();
    assert_eq!(f.saved().definition_revision, 2);
    let before = fs::read(f.root.join("tasks.json")).unwrap();
    let error = f
        .store
        .update_definition(
            &f.task.id,
            Some(1),
            "旧表单",
            &f.task.prompt,
            f.task.schedule.clone(),
            Some(TaskNotifyChannel::None),
            Some(None),
        )
        .unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<DefinitionConflict>()
            .unwrap()
            .latest
            .definition_revision,
        2
    );
    assert_eq!(fs::read(f.root.join("tasks.json")).unwrap(), before);
}

#[test]
fn scheduler_review8_displayed_read_boundary_preserves_later_run_and_running_completion() {
    let f = Fixture::new();
    let (first, i) = f.store.claim_run(&f.task.id, None).unwrap().unwrap();
    f.store
        .finish_run(&f.task.id, i, RunStatus::Interrupted)
        .unwrap();
    let first_run = &first.runs[i];
    let displayed = [super::super::TaskReadRun {
        index: i,
        id: first_run.id.clone(),
        triggered_at: first_run.triggered_at.clone(),
        status: RunStatus::Interrupted,
    }];
    let (later, j) = f.store.claim_run(&f.task.id, Some(i)).unwrap().unwrap();
    let running = [super::super::TaskReadRun {
        index: j,
        id: later.runs[j].id.clone(),
        triggered_at: later.runs[j].triggered_at.clone(),
        status: RunStatus::Running,
    }];
    f.store
        .finish_run(&f.task.id, j, RunStatus::Succeeded)
        .unwrap();
    f.store.mark_read_displayed(&f.task.id, &displayed).unwrap();
    f.store.mark_read_displayed(&f.task.id, &running).unwrap();
    assert!(f.saved().runs[i].read);
    assert!(!f.saved().runs[j].read);
    assert_eq!(f.saved().definition_revision, 0);
}

#[test]
fn scheduler_review8_legacy_read_boundary_preserves_unknown_fields_and_later_result() {
    let f = Fixture::new();
    let (_, i) = f.store.claim_run(&f.task.id, None).unwrap().unwrap();
    f.store
        .finish_run(&f.task.id, i, RunStatus::Interrupted)
        .unwrap();
    let mut wire = serde_json::to_value(f.store.list()).unwrap();
    wire[0]
        .as_object_mut()
        .unwrap()
        .remove("definition_revision");
    wire[0]["future_definition"] = json!({"keep":"synthetic"});
    wire[0]["runs"][0].as_object_mut().unwrap().remove("id");
    wire[0]["runs"][0]["future_run"] = json!([1, 2]);
    fs::write(
        f.root.join("tasks.json"),
        serde_json::to_vec(&wire).unwrap(),
    )
    .unwrap();
    let s = TaskStore::new(f.root.join("tasks.json"));
    let legacy = &s.list()[0].runs[0];
    assert_eq!(s.list()[0].definition_revision, 0);
    let displayed = [super::super::TaskReadRun {
        index: 0,
        id: String::new(),
        triggered_at: legacy.triggered_at.clone(),
        status: legacy.status,
    }];
    let (_, j) = s.claim_run(&f.task.id, Some(0)).unwrap().unwrap();
    s.finish_run(&f.task.id, j, RunStatus::Succeeded).unwrap();
    s.mark_read_displayed(&f.task.id, &displayed).unwrap();
    assert!(s.list()[0].runs[0].read);
    assert!(!s.list()[0].runs[1].read);
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(f.root.join("tasks.json")).unwrap()).unwrap();
    assert_eq!(saved[0]["future_definition"], wire[0]["future_definition"]);
    assert_eq!(
        saved[0]["runs"][0]["future_run"],
        wire[0]["runs"][0]["future_run"]
    );
}

#[test]
fn scheduler_review8_concurrent_definition_updates_have_one_winner() {
    let f = Fixture::new();
    let barrier = std::sync::Barrier::new(2);
    let results = std::thread::scope(|scope| {
        let run = || {
            barrier.wait();
            f.store.update_definition(
                &f.task.id,
                Some(0),
                "并发修改",
                "合成输入",
                f.task.schedule.clone(),
                None,
                None,
            )
        };
        let a = scope.spawn(run);
        let b = scope.spawn(run);
        [a.join().unwrap(), b.join().unwrap()]
    });
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| result
                .as_ref()
                .is_err_and(|e| e.downcast_ref::<DefinitionConflict>().is_some()))
            .count(),
        1
    );
    assert_eq!(f.saved().notify_target.as_deref(), Some("old-user"));
}

#[test]
fn scheduler_review8_stale_form_cannot_restore_closed_notification_or_old_schedule() {
    for (channel, schedule) in [
        (
            TaskNotifyChannel::None,
            f_schedule("once", "2020-01-02 10:00"),
        ),
        (TaskNotifyChannel::Qq, f_schedule("daily", "10:00")),
    ] {
        let f = Fixture::new();
        let changed = f
            .store
            .update_definition(
                &f.task.id,
                Some(0),
                "后台定义",
                &f.task.prompt,
                schedule.clone(),
                Some(channel),
                Some(None),
            )
            .unwrap();
        let before = fs::read(f.root.join("tasks.json")).unwrap();
        assert!(f
            .store
            .update_definition(
                &f.task.id,
                Some(0),
                "旧表单仅改名",
                &f.task.prompt,
                f.task.schedule.clone(),
                Some(f.task.notify_channel),
                Some(f.task.notify_target.as_deref())
            )
            .is_err());
        assert_eq!(fs::read(f.root.join("tasks.json")).unwrap(), before);
        assert_eq!(f.saved().schedule, schedule);
        assert_eq!(f.saved().notify_channel, channel);
        assert_eq!(f.saved().definition_revision, changed.definition_revision);
    }
}
fn f_schedule(kind: &str, value: &str) -> ScheduleType {
    super::super::parse_schedule(kind, value).unwrap()
}

#[test]
fn scheduler_review8_revision_preserves_current_delivery_guards_and_submitted_receipt() {
    let f = Fixture::new();
    let (claimed, index) = f.store.claim_run(&f.task.id, None).unwrap().unwrap();
    f.store
        .finish_claimed(&claimed, index, RunStatus::Succeeded)
        .unwrap();
    let mut args = f.args();
    args["expected_revision"] = json!(0);
    assert!(update_scheduled_task(&args, &f.store).contains("已更新"));
    assert!(
        f.store.check_notification(&claimed, index).is_ok(),
        "仅改名、省略通知应保留已登记通知"
    );
    f.store.toggle(&f.task.id, false).unwrap();
    assert!(
        f.store.check_notification(&claimed, index).is_ok(),
        "停用未来计划不撤销本轮通知"
    );
    f.store
        .begin_notification(&claimed, index, Some("old-user".into()))
        .unwrap();
    args["expected_revision"] = json!(2);
    args["notify_target"] = json!("new-user");
    assert!(update_scheduled_task(&args, &f.store).contains("已更新"));
    assert!(
        f.store.check_notification(&claimed, index).is_err(),
        "目标变化必须撤销尚未提交的发送许可"
    );
    f.store
        .record_notification(&claimed, index, super::super::NotifyStatus::Confirmed, None)
        .unwrap();
    assert_eq!(
        f.saved().runs[index].notify_status,
        Some(super::super::NotifyStatus::Confirmed)
    );
    assert_eq!(
        f.saved().runs[index].notify_destination.as_deref(),
        Some("old-user"),
        "已提交回执仍归原目标"
    );
    assert!(f
        .store
        .begin_notification(&claimed, index, Some("new-user".into()))
        .is_err());
}

#[test]
fn scheduler_review8_failed_definition_and_displayed_read_do_not_publish() {
    let f = Fixture::new();
    let (claimed, index) = f.store.claim_run(&f.task.id, None).unwrap().unwrap();
    f.store
        .finish_claimed(&claimed, index, RunStatus::Succeeded)
        .unwrap();
    let displayed = [super::super::TaskReadRun {
        index,
        id: claimed.runs[index].id.clone(),
        triggered_at: claimed.runs[index].triggered_at.clone(),
        status: RunStatus::Succeeded,
    }];
    f.store
        .failure
        .store(3, std::sync::atomic::Ordering::Relaxed);
    assert!(f
        .store
        .update_definition(
            &f.task.id,
            Some(0),
            "写入失败",
            "合成输入",
            f.task.schedule.clone(),
            None,
            None
        )
        .is_err());
    assert!(f.store.mark_read_displayed(&f.task.id, &displayed).is_err());
    assert_eq!(f.saved().definition_revision, 0);
    assert_eq!(f.saved().name, "原任务");
    assert!(!f.saved().runs[index].read);
    f.store
        .failure
        .store(0, std::sync::atomic::Ordering::Relaxed);
    f.store.mark_read_displayed(&f.task.id, &displayed).unwrap();
    assert!(f.saved().runs[index].read);
}
