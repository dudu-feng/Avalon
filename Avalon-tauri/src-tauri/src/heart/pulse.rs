// 心跳循环
//
// 唯一时钟：用可被 Notify 打断的 sleep，而不是固定 interval。
// 固定任务（调度检查）始终按自身间隔执行；adaptive 任务与探测在空闲时降频。

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use super::types::{EventLevel, HeartEventKind, HeartTask};
use super::Heart;

pub struct Pulse {
    heart: Arc<Heart>,
}

impl Pulse {
    pub fn new(heart: Arc<Heart>) -> Self {
        Self { heart }
    }

    pub async fn run(self) {
        let heart = self.heart;
        let base = Duration::from_secs(heart.config().base_interval_secs);
        let idle_interval = Duration::from_secs(heart.config().idle_interval_secs);

        let tasks = heart.tasks_snapshot();
        let mut due: Vec<(Arc<HeartTask>, Instant)> = tasks
            .into_iter()
            .map(|task| {
                // 固定任务保持旧调度器的「启动即检查一次」；adaptive 任务错开一个周期
                let next = if task.idle_eligible {
                    Instant::now() + task.interval
                } else {
                    Instant::now()
                };
                (task, next)
            })
            .collect();

        let mut idle = heart.compute_idle();
        heart.set_idle(idle);

        // 首次 tick 就刷新，避免启动后 30s 内快照只有 system 域
        let mut last_refresh = Instant::now() - idle_interval;
        let mut last_health = Instant::now() - idle_interval;

        loop {
            let wait = next_wait(base, &due);
            let expected = Instant::now() + wait;

            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = heart.activity_notified().notified() => {
                    // 活动本身就是保活：清空闲，把 adaptive 排期拉回基线
                    if idle {
                        idle = false;
                        heart.set_idle(false);
                        heart.publish(
                            EventLevel::Info,
                            None,
                            HeartEventKind::HeartIdleChanged {
                                idle: false,
                                interval_ms: base.as_millis() as u64,
                            },
                        );
                    }
                    let now = Instant::now();
                    for (task, next) in due.iter_mut() {
                        if task.idle_eligible && *next > now + task.interval {
                            *next = now + task.interval;
                        }
                    }
                    continue;
                }
            }

            let started = Instant::now();
            let lag = started.saturating_duration_since(expected);
            if lag > base {
                heart.publish(
                    EventLevel::Warn,
                    None,
                    HeartEventKind::HeartLag {
                        lag_ms: lag.as_millis() as u64,
                        threshold_ms: base.as_millis() as u64,
                    },
                );
            }

            // 1. 空闲状态变化
            let now_idle = heart.compute_idle();
            if now_idle != idle {
                idle = now_idle;
                heart.set_idle(idle);
                let interval = if idle { idle_interval } else { base };
                heart.publish(
                    EventLevel::Info,
                    None,
                    HeartEventKind::HeartIdleChanged {
                        idle,
                        interval_ms: interval.as_millis() as u64,
                    },
                );
                let now = Instant::now();
                for (task, next) in due.iter_mut() {
                    if task.idle_eligible {
                        *next = now + if idle { idle_interval } else { task.interval };
                    }
                }
            } else {
                heart.set_idle(idle);
            }

            // 2. 执行到期任务；panic 隔离，下个周期继续
            let now = Instant::now();
            for (task, next) in due.iter_mut() {
                if now < *next {
                    continue;
                }
                let task = task.clone();
                if catch_unwind(AssertUnwindSafe(|| (task.run)())).is_err() {
                    heart.publish(
                        EventLevel::Error,
                        None,
                        HeartEventKind::Error {
                            scope: format!("heart.task.{}", task.name),
                            message: "task panic".to_string(),
                        },
                    );
                }
                let interval = if task.idle_eligible && idle {
                    idle_interval
                } else {
                    task.interval
                };
                *next = Instant::now() + interval;
            }

            // 3. Provider 拉取：忙碌每拍一次，空闲降到 idle_interval
            let refresh_every = if idle { idle_interval } else { base };
            if started.saturating_duration_since(last_refresh) >= refresh_every {
                last_refresh = started;
                heart.refresh_vitals();
            }

            // 4. 健康探测：同样参与降频
            let health_every = if idle { idle_interval } else { base };
            if started.saturating_duration_since(last_health) >= health_every {
                last_health = started;
                heart.run_health_checks(started);
            }

            // 5. 心跳本身（Debug，只发 Bus）
            heart.publish(
                EventLevel::Debug,
                None,
                HeartEventKind::HeartTick {
                    interval_ms: if idle {
                        idle_interval.as_millis() as u64
                    } else {
                        base.as_millis() as u64
                    },
                    idle,
                    busy: heart.is_busy(),
                },
            );
            heart.bump_tick();
        }
    }
}

/// 下一次唤醒 = min(基础节拍, 最近的任务到期时间)
fn next_wait(base: Duration, due: &[(Arc<HeartTask>, Instant)]) -> Duration {
    let now = Instant::now();
    let mut wait = base;
    for (_, next) in due {
        wait = wait.min(next.saturating_duration_since(now));
    }
    // 避免任务到期时间已过时 sleep(0) 空转
    wait.max(Duration::from_millis(20))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HeartConfig;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[tokio::test]
    async fn fixed_task_runs_each_interval() {
        let cfg = HeartConfig {
            base_interval_secs: 1,
            idle_interval_secs: 3,
            idle_after_ticks: 30,
            telemetry_enabled: false,
            ..HeartConfig::default()
        };
        let heart = Heart::new(cfg, PathBuf::from("unused"));
        let hits = Arc::new(AtomicUsize::new(0));

        let counter = hits.clone();
        heart.register_task(HeartTask::new(
            "fixed",
            Duration::from_millis(50),
            false,
            move || {
                counter.fetch_add(1, Ordering::Relaxed);
            },
        ));

        let pulse = tokio::spawn(Pulse::new(heart).run());

        // 任务间隔 50ms，200ms 内至少应执行两轮
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            hits.load(Ordering::Relaxed) >= 2,
            "固定任务应按自身间隔反复执行，实际 {} 次",
            hits.load(Ordering::Relaxed)
        );

        pulse.abort();
    }
}
