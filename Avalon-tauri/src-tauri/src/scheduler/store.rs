// 定时任务存储：校验候选快照，持久化成功后才发布内存。
use super::{RunStatus, ScheduleType, ScheduledTask, TaskNotifyChannel, TaskRunMeta, TaskSource};
use anyhow::{anyhow, bail, Context, Result};
use std::{
    collections::HashSet,
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};
pub const AGENT_TASK_LIMIT: usize = 10;
pub const PROMPT_MAX_CHARS: usize = 500;
pub const NAME_MAX_CHARS: usize = 50;

#[derive(Debug)]
pub struct DefinitionConflict {
    pub latest: ScheduledTask,
}
impl std::fmt::Display for DefinitionConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "任务定义冲突：后台已修改，请核对最新定义后重新编辑（当前版本 {}）",
            self.latest.definition_revision
        )
    }
}
impl std::error::Error for DefinitionConflict {}

fn bump_revision(task: &mut ScheduledTask) -> Result<()> {
    task.definition_revision = task
        .definition_revision
        .checked_add(1)
        .ok_or_else(|| anyhow!("任务定义版本已达上限"))?;
    Ok(())
}
fn normalize_target(target: Option<&str>) -> Option<String> {
    target
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}
fn validate_name_prompt(name: &str, prompt: &str) -> Result<(String, String)> {
    let (name, prompt) = (name.trim(), prompt.trim());
    if name.is_empty() {
        bail!("任务名称不能为空");
    }
    if name.chars().count() > NAME_MAX_CHARS {
        bail!("任务名称过长（上限 {NAME_MAX_CHARS} 字符）");
    }
    if prompt.is_empty() {
        bail!("任务内容不能为空");
    }
    if prompt.chars().count() > PROMPT_MAX_CHARS {
        bail!("任务内容过长（上限 {PROMPT_MAX_CHARS} 字符）");
    }
    Ok((name.into(), prompt.into()))
}
struct State {
    tasks: Vec<ScheduledTask>,
    bytes: Option<Vec<u8>>,
    recovery: Option<String>,
}
pub struct TaskStore {
    path: PathBuf,
    inner: Mutex<State>,
    #[cfg(test)]
    failure: std::sync::atomic::AtomicU8,
}
fn validate(tasks: &[ScheduledTask]) -> Result<()> {
    let mut ids = HashSet::new();
    for t in tasks {
        if t.id.trim().is_empty() || !ids.insert(&t.id) {
            bail!("任务 ID 缺失或重复，请保留原件并修复冲突");
        }
    }
    Ok(())
}
fn disk_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).context("读取任务文件失败"),
    }
}
fn has_pending(path: &Path) -> Result<bool> {
    if fs::symlink_metadata(path.with_extension("json.tmp")).is_ok() {
        return Ok(true);
    }
    let Some(parent) = path.parent().filter(|p| p.exists()) else {
        return Ok(false);
    };
    let prefix = format!(
        "{}.tmp-",
        path.file_name().unwrap_or_default().to_string_lossy()
    );
    for e in fs::read_dir(parent)? {
        if e?.file_name().to_string_lossy().starts_with(&prefix) {
            return Ok(true);
        }
    }
    Ok(false)
}
fn load(path: &Path, allow_missing: bool) -> Result<State> {
    if has_pending(path)? {
        bail!("发现未确认的任务临时文件，请先保全并人工核对");
    }
    let bytes = disk_bytes(path)?;
    let tasks = match &bytes {
        Some(bytes) => serde_json::from_slice(bytes).context("任务文件格式异常")?,
        None if allow_missing => Vec::new(),
        None => bail!("原任务文件缺失，不能将恢复操作视为首次初始化"),
    };
    validate(&tasks)?;
    Ok(State {
        tasks,
        bytes,
        recovery: None,
    })
}
fn unique_id(tasks: &[ScheduledTask], mut next: impl FnMut() -> String) -> String {
    loop {
        let id = next();
        if !tasks.iter().any(|t| t.id == id) {
            return id;
        }
    }
}
impl TaskStore {
    pub fn new(path: PathBuf) -> Self {
        let state = load(&path, true).unwrap_or_else(|e| State {
            tasks: Vec::new(),
            bytes: None,
            recovery: Some(format!("定时任务待恢复：{e:#}")),
        });
        Self {
            path,
            inner: Mutex::new(state),
            #[cfg(test)]
            failure: std::sync::atomic::AtomicU8::new(0),
        }
    }
    /// 用户修复原文件后显式重读，不自动挑选备份或清理临时材料。
    pub fn reload(&self) -> Result<()> {
        let mut current = self.inner.lock().unwrap();
        if current
            .tasks
            .iter()
            .any(|task| task.runs.iter().any(|run| run.status == RunStatus::Running))
        {
            bail!("仍有执行中或尚未确认结束的任务，请等本轮结束后重新加载；若执行已中断，请重启应用恢复记录");
        }
        match load(&self.path, false) {
            Ok(next) => {
                *current = next;
                Ok(())
            }
            Err(e) => {
                current.recovery = Some(format!("定时任务待恢复：{e:#}"));
                Err(e)
            }
        }
    }
    pub fn checked_list(&self) -> Result<Vec<ScheduledTask>> {
        let current = self.inner.lock().unwrap();
        Self::ready(&current)?;
        Ok(Self::sorted(&current.tasks))
    }
    fn sorted(tasks: &[ScheduledTask]) -> Vec<ScheduledTask> {
        let mut tasks: Vec<_> = tasks.iter().filter(|t| !t.deleted).cloned().collect();
        tasks.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        tasks
    }
    pub fn list(&self) -> Vec<ScheduledTask> {
        Self::sorted(&self.inner.lock().unwrap().tasks)
    }
    fn ready(current: &State) -> Result<()> {
        if let Some(reason) = &current.recovery {
            bail!("{reason}");
        }
        Ok(())
    }
    fn transaction<T>(
        &self,
        change: impl FnOnce(&mut Vec<ScheduledTask>) -> Result<T>,
    ) -> Result<T> {
        let mut current = self.inner.lock().unwrap();
        Self::ready(&current)?;
        let mut candidate = current.tasks.clone();
        let result = change(&mut candidate)?;
        validate(&candidate)?;
        if has_pending(&self.path)? {
            bail!("发现未确认的任务临时文件，已保留原数据");
        }
        if disk_bytes(&self.path)? != current.bytes {
            current.recovery = Some("定时任务待恢复：磁盘内容已变化，请保全原件后重新加载".into());
            bail!("任务文件已变化，停止写入");
        }
        // 不变更的扫描、已读和恢复无需重写文件；仍先核对磁盘及未知临时件。
        if candidate == current.tasks {
            return Ok(result);
        }
        let bytes = serde_json::to_vec_pretty(&candidate)?;
        if let Err(e) = self.write_locked(&bytes) {
            // 替换后的同步失败不能继续使用旧内存，也不能盲目重试外部动作。
            if disk_bytes(&self.path).ok().flatten().as_deref() == Some(bytes.as_slice()) {
                current.tasks = candidate;
                current.bytes = Some(bytes);
                current.recovery =
                    Some("定时任务待恢复：文件已替换但保存确认失败，请重新加载".into());
            }
            return Err(e);
        }
        current.tasks = candidate;
        current.bytes = Some(bytes);
        Ok(result)
    }
    pub fn recover_interrupted(&self) -> Result<()> {
        self.transaction(|tasks| {
            for run in tasks.iter_mut().flat_map(|t| &mut t.runs) {
                if run.status == RunStatus::Running {
                    run.status = RunStatus::Interrupted;
                    run.read = false;
                }
            }
            Ok(())
        })
    }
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
        self.transaction(|tasks| {
            if source == TaskSource::Agent
                && tasks
                    .iter()
                    .filter(|t| !t.deleted && t.source == TaskSource::Agent)
                    .count()
                    >= AGENT_TASK_LIMIT
            {
                bail!("智能体创建的任务已达上限（{AGENT_TASK_LIMIT}），请先删除部分");
            }
            let task = ScheduledTask {
                id: unique_id(tasks, || format!("task_{:032x}", rand::random::<u128>())),
                deleted: false,
                notify_version: 0,
                definition_revision: 0,
                extra: Default::default(),
                source,
                name,
                prompt,
                schedule,
                enabled: true,
                created_at: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
                last_run_at: None,
                runs: Vec::new(),
                notify_channel,
                notify_target,
            };
            tasks.push(task.clone());
            Ok(task)
        })
    }
    pub fn delete(&self, id: &str) -> Result<()> {
        self.transaction(|tasks| {
            let t = Self::task_mut(tasks, id)?;
            if t.deleted {
                bail!("任务已删除");
            }
            bump_revision(t)?;
            t.deleted = true;
            t.enabled = false;
            Ok(())
        })
    }
    pub fn toggle(&self, id: &str, enabled: bool) -> Result<()> {
        self.transaction(|tasks| {
            let task = Self::task_mut(tasks, id)?;
            if task.deleted {
                bail!("任务已删除");
            }
            if task.enabled != enabled {
                bump_revision(task)?;
                task.enabled = enabled;
            }
            Ok(())
        })
    }
    // 旧永久回归仍通过原测试入口验证相同的事务和通知撤销保护。
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn update(
        &self,
        id: &str,
        name: &str,
        prompt: &str,
        schedule: ScheduleType,
        notify_channel: TaskNotifyChannel,
        notify_target: Option<&str>,
    ) -> Result<ScheduledTask> {
        self.update_definition(
            id,
            None,
            name,
            prompt,
            schedule,
            Some(notify_channel),
            Some(notify_target),
        )
    }

    /// 通知字段缺失保留；显式目标 None 清空。切换渠道不沿用旧目标。
    #[allow(clippy::too_many_arguments)]
    pub fn update_definition(
        &self,
        id: &str,
        expected_revision: Option<u64>,
        name: &str,
        prompt: &str,
        schedule: ScheduleType,
        notify_channel: Option<TaskNotifyChannel>,
        notify_target: Option<Option<&str>>,
    ) -> Result<ScheduledTask> {
        let (name, prompt) = validate_name_prompt(name, prompt)?;
        self.transaction(|tasks| {
            let t = Self::task_mut(tasks, id)?;
            if expected_revision.is_some_and(|revision| revision != t.definition_revision) {
                return Err(DefinitionConflict { latest: t.clone() }.into());
            }
            if t.deleted {
                bail!("任务已删除");
            }
            let channel = notify_channel.unwrap_or(t.notify_channel);
            let target = if notify_channel.is_none() && notify_target.is_none() {
                t.notify_target.clone()
            } else if matches!(
                channel,
                TaskNotifyChannel::None | TaskNotifyChannel::Desktop
            ) {
                None
            } else {
                match notify_target {
                    Some(target) => normalize_target(target),
                    None if channel != t.notify_channel => None,
                    None => t.notify_target.clone(),
                }
            };
            if !super::same_schedule(&t.schedule, &schedule)? {
                t.last_run_at = None;
            }
            let notification_changed = t.notify_channel != channel || t.notify_target != target;
            if notification_changed {
                t.notify_version = t
                    .notify_version
                    .checked_add(1)
                    .ok_or_else(|| anyhow!("通知配置版本已达上限"))?;
            }
            if t.name != name
                || t.prompt != prompt
                || t.schedule != schedule
                || notification_changed
            {
                bump_revision(t)?;
            }
            t.name = name;
            t.prompt = prompt;
            t.schedule = schedule;
            t.notify_channel = channel;
            t.notify_target = target;
            Ok(t.clone())
        })
    }
    pub fn due_tasks(&self) -> Vec<ScheduledTask> {
        let current = self.inner.lock().unwrap();
        if current.recovery.is_some() {
            return Vec::new();
        }
        let now = chrono::Local::now();
        current
            .tasks
            .iter()
            .filter(|t| super::is_due(t, now))
            .cloned()
            .collect()
    }
    pub(crate) fn claim_run(
        &self,
        id: &str,
        retry_of: Option<usize>,
    ) -> Result<Option<(ScheduledTask, usize)>> {
        self.transaction(|tasks| {
            let Some(task) = tasks.iter_mut().find(|t| t.id == id) else {
                return Ok(None);
            };
            if task.deleted {
                return Ok(None);
            }
            let now = chrono::Local::now();
            let due = super::is_due(task, now);
            let eligible = match retry_of {
                None => due,
                Some(i) => {
                    task.runs.len().checked_sub(1) == Some(i)
                        && task.runs[i].status == RunStatus::Interrupted
                }
            };
            if !eligible {
                return Ok(None);
            }
            let ts = now.format("%Y-%m-%d %H:%M:%S").to_string();
            if due {
                task.last_run_at = Some(ts.clone());
            }
            let index = task.runs.len();
            let run_id = loop {
                let id = format!("run_{:032x}", rand::random::<u128>());
                if !task.runs.iter().any(|run| run.id == id) {
                    break id;
                }
            };
            task.runs.push(TaskRunMeta {
                id: run_id,
                notify_version: task.notify_version,
                triggered_at: ts,
                status: RunStatus::Running,
                read: true,
                notify_error: None,
                notify_status: Some(super::NotifyStatus::NotRequested),
                notify_channel: Some(task.notify_channel),
                notify_destination: task.notify_target.clone(),
                extra: Default::default(),
            });
            Ok(Some((task.clone(), index)))
        })
    }
    /// 核对持久执行身份，避免用旧索引操作重载后的另一轮记录。
    fn execution<'a>(
        current: &'a State,
        task: &ScheduledTask,
        i: usize,
    ) -> Result<(&'a ScheduledTask, &'a TaskRunMeta)> {
        Self::ready(current)?;
        let saved = current
            .tasks
            .iter()
            .find(|t| t.id == task.id)
            .ok_or_else(|| anyhow!("任务已不存在"))?;
        let expected = task.runs.get(i).ok_or_else(|| anyhow!("执行记录不存在"))?;
        let run = saved
            .runs
            .get(i)
            .filter(|r| !expected.id.is_empty() && r.id == expected.id)
            .ok_or_else(|| anyhow!("执行身份已变化"))?;
        Ok((saved, run))
    }

    /// 只有删除表示正常撤销。身份冲突、存储故障不能当作停止成功。
    pub(crate) fn can_start(&self, task: &ScheduledTask, i: usize) -> Result<bool> {
        let current = self.inner.lock().unwrap();
        let (saved, run) = Self::execution(&current, task, i)?;
        if run.status != RunStatus::Running {
            bail!("执行记录已结束");
        }
        Ok(!saved.deleted)
    }

    pub(crate) fn check_notification(&self, task: &ScheduledTask, i: usize) -> Result<()> {
        let current = self.inner.lock().unwrap();
        let (saved, run) = Self::execution(&current, task, i)?;
        if saved.deleted {
            bail!("任务已删除，取消未开始的操作");
        }
        if run.status != RunStatus::Succeeded || saved.notify_version != task.runs[i].notify_version
        {
            bail!("执行结果或通知配置已变化，取消本轮通知");
        }
        Ok(())
    }
    pub(crate) fn finish_claimed(
        &self,
        task: &ScheduledTask,
        i: usize,
        status: RunStatus,
    ) -> Result<()> {
        self.transaction(|tasks| {
            let expected = task.runs.get(i).ok_or_else(|| anyhow!("执行记录不存在"))?;
            let run = Self::task_mut(tasks, &task.id)?
                .runs
                .get_mut(i)
                .filter(|r| !expected.id.is_empty() && r.id == expected.id)
                .ok_or_else(|| anyhow!("执行身份已变化，拒绝写入"))?;
            if run.status != RunStatus::Running && run.status != status {
                bail!("执行状态已变化");
            }
            run.status = status;
            run.read = false;
            Ok(())
        })
    }
    pub(crate) fn begin_notification(
        &self,
        task: &ScheduledTask,
        i: usize,
        destination: Option<String>,
    ) -> Result<()> {
        self.transaction(|tasks| {
            let expected = task.runs.get(i).ok_or_else(|| anyhow!("执行记录不存在"))?;
            let run = Self::task_mut(tasks, &task.id)?
                .runs
                .get_mut(i)
                .filter(|run| !expected.id.is_empty() && run.id == expected.id)
                .ok_or_else(|| anyhow!("通知执行身份已变化"))?;
            if run.notify_status != Some(super::NotifyStatus::NotRequested) {
                bail!("本轮通知已登记，禁止自动再次发送");
            }
            run.notify_status = Some(super::NotifyStatus::Unconfirmed);
            run.notify_destination = destination;
            Ok(())
        })
    }
    pub(crate) fn record_notification(
        &self,
        task: &ScheduledTask,
        i: usize,
        status: super::NotifyStatus,
        error: Option<String>,
    ) -> Result<()> {
        self.transaction(|tasks| {
            let expected = task.runs.get(i).ok_or_else(|| anyhow!("执行记录不存在"))?;
            let run = Self::task_mut(tasks, &task.id)?
                .runs
                .get_mut(i)
                .filter(|run| !expected.id.is_empty() && run.id == expected.id)
                .ok_or_else(|| anyhow!("通知执行身份已变化，拒绝写入"))?;
            run.notify_status = Some(status);
            run.notify_error = error;
            Ok(())
        })
    }
    #[cfg(test)]
    pub(super) fn finish_run(&self, id: &str, i: usize, status: RunStatus) -> Result<()> {
        self.update_run(id, i, |r| {
            r.status = status;
            r.read = false;
        })
    }
    #[cfg(test)]
    pub(super) fn record_notify_error(&self, id: &str, i: usize, error: String) -> Result<()> {
        self.update_run(id, i, |r| r.notify_error = Some(error))
    }
    #[cfg(test)]
    fn update_run(&self, id: &str, i: usize, f: impl FnOnce(&mut TaskRunMeta)) -> Result<()> {
        self.transaction(|tasks| {
            let run = Self::task_mut(tasks, id)?
                .runs
                .get_mut(i)
                .ok_or_else(|| anyhow!("执行记录不存在，请刷新后核对"))?;
            f(run);
            Ok(())
        })
    }
    fn task_mut<'a>(tasks: &'a mut [ScheduledTask], id: &str) -> Result<&'a mut ScheduledTask> {
        tasks
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| anyhow!("任务 '{id}' 不存在"))
    }
    #[cfg(test)]
    pub(crate) fn mark_read(&self, id: &str) -> Result<()> {
        let displayed = self
            .checked_list()?
            .into_iter()
            .find(|t| t.id == id)
            .ok_or_else(|| anyhow!("任务不存在"))?
            .runs
            .into_iter()
            .enumerate()
            .map(|(index, r)| super::TaskReadRun {
                index,
                id: r.id,
                triggered_at: r.triggered_at,
                status: r.status,
            })
            .collect::<Vec<_>>();
        self.mark_read_displayed(id, &displayed)
    }
    pub fn mark_read_displayed(&self, id: &str, displayed: &[super::TaskReadRun]) -> Result<()> {
        self.transaction(|tasks| {
            let task = Self::task_mut(tasks, id)?;
            for shown in displayed {
                let Some(run) = task.runs.get_mut(shown.index) else {
                    continue;
                };
                // 旧记录没有 id，仍必须与展示时的索引、时间和终态同时匹配。
                if shown.status != RunStatus::Running
                    && run.id == shown.id
                    && run.triggered_at == shown.triggered_at
                    && run.status == shown.status
                {
                    run.read = true;
                }
            }
            Ok(())
        })
    }
    pub fn unread_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap()
            .tasks
            .iter()
            .filter(|t| !t.deleted)
            .flat_map(|t| &t.runs)
            .filter(|r| !r.read)
            .count()
    }
    fn write_locked(&self, bytes: &[u8]) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let (tmp, mut file) = loop {
            let tmp = self.path.with_file_name(format!(
                "{}.tmp-{:032x}",
                self.path.file_name().unwrap_or_default().to_string_lossy(),
                rand::random::<u128>()
            ));
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
            {
                Ok(f) => break (tmp, f),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).context("创建任务临时文件失败"),
            }
        };
        let result = (|| -> Result<()> {
            self.fail_at(1)?;
            file.write_all(bytes)?;
            self.fail_at(2)?;
            file.sync_all()?;
            drop(file);
            self.fail_at(3)?;
            fs::rename(&tmp, &self.path).context("替换任务文件失败")?;
            self.fail_at(4)?;
            #[cfg(unix)]
            fs::File::open(self.path.parent().unwrap_or(Path::new(".")))?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }
    fn fail_at(&self, _point: u8) -> Result<()> {
        #[cfg(test)]
        if self.failure.load(std::sync::atomic::Ordering::Relaxed) == _point {
            bail!("测试：任务保存故障 {_point}");
        }
        Ok(())
    }
}
#[cfg(test)]
mod review7_a;
#[cfg(test)]
mod review8;
#[cfg(test)]
mod tests;
