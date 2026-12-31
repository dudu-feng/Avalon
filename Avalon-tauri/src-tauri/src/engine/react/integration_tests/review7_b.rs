use super::*;
use crate::engine::Engine;
use crate::scheduler::scheduler::execute_claimed;
use crate::scheduler::{
    parse_schedule, RunStatus, TaskNotifier, TaskNotifyChannel as Ch, TaskSource, TaskStore,
};
use crate::tool::registry::ToolSet;

pub(super) fn engine(f: &Fixture) -> Arc<Engine> {
    Arc::new(Engine::new(
        f.config.clone(),
        f.llm.clone(),
        Arc::new(PromptAssembler::new(Arc::new(SoulRegistry::new(
            f.root.join("soul"),
        )))),
        Arc::new(
            ToolSet::new()
                .with_config(f.config.clone())
                .with_contacts(f.contacts.clone()),
        ),
        f.session.clone(),
        f.usage.clone(),
        Arc::new(f.vision.snapshot(f.config.get())),
        f.contacts.clone(),
    ))
}
#[derive(Default)]
struct Notices(std::sync::Mutex<Vec<String>>);
#[async_trait::async_trait]
impl TaskNotifier for Notices {
    async fn notify(&self, _: Ch, target: Option<&str>, _: &str, _: &str) -> anyhow::Result<()> {
        self.0
            .lock()
            .unwrap()
            .push(target.unwrap_or("default").into());
        Ok(())
    }
}
fn create(s: &TaskStore, at: &str) -> crate::scheduler::ScheduledTask {
    s.create(
        TaskSource::User,
        "任务",
        "运行",
        parse_schedule("once", at).unwrap(),
        Ch::Qq,
        Some("A"),
    )
    .unwrap()
}
#[tokio::test]
async fn equivalent_once_formats_do_not_reopen_finished_tasks() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Fixture::new(&server);
    for (a, b) in [
        ("2020-01-01 10:00", "2020-01-01T10:00:00"),
        ("2020-01-01 10:00:17", "2020-01-01T10:00:17"),
        ("2020-01-01", "2020-01-01T00:00"),
    ] {
        let path = f.root.join("semantics.json");
        let s = TaskStore::new(path.clone());
        let t = create(&s, a);
        let (t, i) = s.claim_run(&t.id, None).unwrap().unwrap();
        s.finish_claimed(&t, i, RunStatus::Succeeded).unwrap();
        let s = TaskStore::new(path.clone());
        s.update(
            &t.id,
            "改名",
            "运行",
            parse_schedule("once", b).unwrap(),
            Ch::Qq,
            Some("A"),
        )
        .unwrap();
        assert!(
            TaskStore::new(path.clone()).due_tasks().is_empty(),
            "{a} -> {b}"
        );
        std::fs::remove_file(path).unwrap();
    }
}
async fn changed_during_model(case: &str) {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Fixture::new(&server);
    let path = f.root.join("tasks.json");
    let s = Arc::new(TaskStore::new(path.clone()));
    let t = create(&s, "2020-01-01 10:00");
    let (t, i) = s.claim_run(&t.id, None).unwrap().unwrap();
    let n = Arc::new(Notices::default());
    let e = engine(&f);
    let ingress = crate::gateway::MessageGateway::new(e.clone()).task();
    let work = execute_claimed(ingress, s.clone(), n.clone(), &t, i);
    let response = async {
        let (stream, _) = read_request(&server).await;
        match case {
            "target" => {
                s.update(&t.id, "任务", "运行", t.schedule.clone(), Ch::Qq, Some("B"))
                    .unwrap();
            }
            "off" => {
                s.update(&t.id, "任务", "运行", t.schedule.clone(), Ch::None, None)
                    .unwrap();
            }
            "delete" => s.delete(&t.id).unwrap(),
            "rename" => {
                s.update(&t.id, "新名", "运行", t.schedule.clone(), Ch::Qq, Some("A"))
                    .unwrap();
            }
            "disable" => s.toggle(&t.id, false).unwrap(),
            "finish_error" => std::fs::create_dir(path.with_extension("json.tmp")).unwrap(),
            _ => unreachable!(),
        }
        respond_sse(stream, json!({"content":"done"}), "stop").await;
    };
    let (r, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(work, response)
    })
    .await
    .unwrap();
    assert_eq!(e.pending_count(), 0);
    let sent = n.0.lock().unwrap().clone();
    if case == "finish_error" {
        assert!(r.is_err(), "保存终态失败不能广播成功");
        assert!(sent.is_empty());
        std::fs::remove_dir(path.with_extension("json.tmp")).unwrap();
    } else {
        assert_eq!(r.unwrap(), RunStatus::Succeeded);
        assert_eq!(
            sent,
            if matches!(case, "rename" | "disable") {
                vec!["A"]
            } else {
                vec![]
            },
            "{case}"
        );
    }
    let disk = TaskStore::new(path);
    if case == "finish_error" {
        assert_eq!(disk.list()[0].runs[i].status, RunStatus::Running);
    } else if case == "delete" {
        assert!(disk.list().is_empty());
    }
    assert_eq!(f.on_disk().messages.len(), 2);
}
#[tokio::test]
async fn changing_notification_target_cancels_old_delivery() {
    changed_during_model("target").await;
}
#[tokio::test]
async fn disabling_notification_cancels_old_delivery() {
    changed_during_model("off").await;
}
#[tokio::test]
async fn deleting_running_task_cancels_old_delivery() {
    changed_during_model("delete").await;
}
#[tokio::test]
async fn failed_finish_never_notifies_or_reports_success() {
    changed_during_model("finish_error").await;
}
#[tokio::test]
async fn renaming_or_disabling_schedule_preserves_current_delivery() {
    for c in ["rename", "disable"] {
        changed_during_model(c).await;
    }
}
