// TaskStore：定时任务的持久化存储（内存累计 + 原子写，对齐 UsageStore 模式）
//
// 被三方共享：Scheduler（读到期任务）、ToolSet（agent 经 tool 增删查）、commands（用户 UI 增删查）。
// 护栏集中在 create：prompt 长度 + agent 数量上限（source=Agent 时）。

use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::{anyhow, Context, Result};

use super::{RunStatus, ScheduleType, ScheduledTask, TaskNotifyChannel, TaskRunMeta, TaskSource};

/// agent 创建的任务数量上限（护栏）
pub const AGENT_TASK_LIMIT: usize = 10;
/// 任务内容最大长度（字符）
pub const PROMPT_MAX_CHARS: usize = 500;
/// 任务名称最大长度（字符）
pub const NAME_MAX_CHARS: usize = 50;

/// 通知目标去空白；空字符串视为未指定（走主人默认）
fn normalize_target(target: Option<&str>) -> Option<String> {
    target
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

/// 校验 name/prompt 非空与长度，返回 trim 后的 (name, prompt)
fn validate_name_prompt(name: &str, prompt: &str) -> Result<(String, String)> {
    let name = name.trim();
    if name.is_empty() {
        return Err(anyhow!("任务名称不能为空"));
    }
    if name.chars().count() > NAME_MAX_CHARS {
        return Err(anyhow!("任务名称过长（上限 {} 字符）", NAME_MAX_CHARS));
    }
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Err(anyhow!("任务内容不能为空"));
    }
    if prompt.chars().count() > PROMPT_MAX_CHARS {
        return Err(anyhow!("任务内容过长（上限 {} 字符）", PROMPT_MAX_CHARS));
    }
    Ok((name.to_string(), prompt.to_string()))
}

pub struct TaskStore {
    path: PathBuf,
    inner: Mutex<Vec<ScheduledTask>>,
}

impl TaskStore {
    /// 构造：读一次文件进内存；文件不存在/损坏 → 空列表静默降级（不影响启动）
    pub fn new(path: PathBuf) -> Self {
        let tasks = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<ScheduledTask>>(&s).ok())
            .unwrap_or_default();
        Self {
            path,
            inner: Mutex::new(tasks),
        }
    }

    pub fn recover_interrupted(&self) -> Result<()> {
        let mut tasks = self.inner.lock().unwrap();
        let mut changed = false;
        for run in tasks.iter_mut().flat_map(|task| &mut task.runs) {
            if run.status == RunStatus::Running {
                run.status = RunStatus::Interrupted;
                run.read = false;
                changed = true;
            }
        }
        if changed {
            self.write_locked(&tasks)?;
        }
        Ok(())
    }

    /// 全部任务（创建时间倒序，最新在前）
    pub fn list(&self) -> Vec<ScheduledTask> {
        let mut tasks = self.inner.lock().unwrap().clone();
        tasks.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        tasks
    }

    /// 创建任务（护栏：name/prompt 非空/长度、agent 数量上限）
    pub fn create(
        &self,
        source: TaskSource,
        name: &str,
        prompt: &str,
        schedule: ScheduleType,
        notify_channel: TaskNotifyChannel,
        notify_target: Option<&str>,
    ) -> Result<ScheduledTask> {
        let (name, prompt) = validate_name_prompt(name, prompt)?;
        let notify_target = normalize_target(notify_target);

        let mut tasks = self.inner.lock().unwrap();
        if source == TaskSource::Agent {
            let count = tasks
                .iter()
                .filter(|t| t.source == TaskSource::Agent)
                .count();
            if count >= AGENT_TASK_LIMIT {
                return Err(anyhow!(
                    "智能体创建的任务已达上限（{}），请先删除部分",
                    AGENT_TASK_LIMIT
                ));
            }
        }

        let now = chrono::Local::now();
        let task = ScheduledTask {
            id: format!("task_{}", now.timestamp_millis()),
            source,
            name,
            prompt,
            schedule,
            enabled: true,
            created_at: now.format("%Y-%m-%d %H:%M:%S").to_string(),
            last_run_at: None,
            runs: Vec::new(),
            notify_channel,
            notify_target,
        };
        tasks.push(task.clone());
        self.write_locked(&tasks[..])?;
        Ok(task)
    }

    /// 删除任务
    pub fn delete(&self, id: &str) -> Result<()> {
        let mut tasks = self.inner.lock().unwrap();
        let before = tasks.len();
        tasks.retain(|t| t.id != id);
        if tasks.len() == before {
            return Err(anyhow!("任务 '{id}' 不存在"));
        }
        self.write_locked(&tasks[..])
    }

    /// 停用 / 启用
    pub fn toggle(&self, id: &str, enabled: bool) -> Result<()> {
        let mut tasks = self.inner.lock().unwrap();
        let task = tasks
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| anyhow!("任务 '{id}' 不存在"))?;
        task.enabled = enabled;
        self.write_locked(&tasks[..])
    }

    /// 编辑任务定义（name/prompt/schedule）。id 不变，执行历史（runs）保留；
    /// 仅当 schedule 变化时重置 last_run_at，让新调度立即生效（避免 once 改时间后永不触发）。
    pub fn update(
        &self,
        id: &str,
        name: &str,
        prompt: &str,
        schedule: ScheduleType,
        notify_channel: TaskNotifyChannel,
        notify_target: Option<&str>,
    ) -> Result<ScheduledTask> {
        let (name, prompt) = validate_name_prompt(name, prompt)?;
        let notify_target = normalize_target(notify_target);

        let mut tasks = self.inner.lock().unwrap();
        let task = tasks
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| anyhow!("任务 '{id}' 不存在"))?;
        if task.schedule != schedule {
            task.last_run_at = None;
        }
        task.name = name;
        task.prompt = prompt;
        task.schedule = schedule;
        task.notify_channel = notify_channel;
        task.notify_target = notify_target;
        let updated = task.clone();
        self.write_locked(&tasks[..])?;
        Ok(updated)
    }

    /// 到期且未执行的任务列表（心跳循环消费）
    pub fn due_tasks(&self) -> Vec<ScheduledTask> {
        let now = chrono::Local::now();
        self.inner
            .lock()
            .unwrap()
            .iter()
            .filter(|t| super::is_due(t, now))
            .cloned()
            .collect()
    }

    /// 在启动 Agent 前登记执行。手动重跑通过原记录序号校验，避免重复提交。
    pub(super) fn claim_run(
        &self,
        id: &str,
        retry_of: Option<usize>,
    ) -> Result<Option<(ScheduledTask, usize)>> {
        let now = chrono::Local::now();
        let mut tasks = self.inner.lock().unwrap();
        let Some(index) = tasks.iter().position(|task| task.id == id) else {
            return Ok(None);
        };
        let task = &tasks[index];
        let due = super::is_due(task, now);
        let eligible = match retry_of {
            None => due,
            Some(run_index) => {
                task.runs.len().checked_sub(1) == Some(run_index)
                    && task.runs[run_index].status == RunStatus::Interrupted
            }
        };
        if !eligible {
            return Ok(None);
        }
        let mut next = task.clone();
        let ts = now.format("%Y-%m-%d %H:%M:%S").to_string();
        if due {
            next.last_run_at = Some(ts.clone());
        }
        let run_index = next.runs.len();
        next.runs.push(TaskRunMeta {
            triggered_at: ts,
            status: RunStatus::Running,
            read: true,
            notify_error: None,
        });
        let previous = std::mem::replace(&mut tasks[index], next);
        if let Err(error) = self.write_locked(&tasks) {
            tasks[index] = previous;
            return Err(error);
        }
        Ok(Some((tasks[index].clone(), run_index)))
    }

    pub(super) fn finish_run(&self, id: &str, run_index: usize, status: RunStatus) -> Result<()> {
        self.update_run(id, run_index, |run| {
            run.status = status;
            run.read = false;
        })
    }

    pub(super) fn record_notify_error(
        &self,
        id: &str,
        run_index: usize,
        error: String,
    ) -> Result<()> {
        self.update_run(id, run_index, |run| {
            run.notify_error = Some(error);
        })
    }

    fn update_run(
        &self,
        id: &str,
        run_index: usize,
        update: impl FnOnce(&mut TaskRunMeta),
    ) -> Result<()> {
        let mut tasks = self.inner.lock().unwrap();
        if let Some(run) = tasks
            .iter_mut()
            .find(|t| t.id == id)
            .and_then(|task| task.runs.get_mut(run_index))
        {
            update(run);
            self.write_locked(&tasks)?;
        }
        Ok(())
    }

    /// 清空某任务的未读标记（前端查看执行历史后调用）
    pub fn mark_read(&self, id: &str) -> Result<()> {
        let mut tasks = self.inner.lock().unwrap();
        let task = tasks
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| anyhow!("任务 '{id}' 不存在"))?;
        for r in &mut task.runs {
            r.read = true;
        }
        self.write_locked(&tasks[..])
    }

    /// 未读执行总数（驱动侧边栏角标）
    pub fn unread_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap()
            .iter()
            .flat_map(|t| &t.runs)
            .filter(|r| !r.read)
            .count()
    }

    /// 锁内序列化 + 原子写（tmp + rename，自动建目录；与 usage store 同款）
    fn write_locked(&self, tasks: &[ScheduledTask]) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建定时任务目录失败: {}", parent.display()))?;
        }
        let content = serde_json::to_string_pretty(tasks).context("序列化定时任务失败")?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, &content)
            .with_context(|| format!("写入定时任务临时文件失败: {}", tmp.display()))?;
        std::fs::rename(&tmp, &self.path)
            .with_context(|| format!("原子替换定时任务文件失败: {}", self.path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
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
}
