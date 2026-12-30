//! 每次渠道启动独立的授权与停止信号；克隆不会延长已撤销的资格。
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::Result;
use tokio::sync::watch;

pub(crate) type ExecutionAuthorization = Arc<dyn Fn() -> Result<()> + Send + Sync>;

#[derive(Debug, thiserror::Error)]
#[error("渠道实例或执行授权已失效，本次请求未发送")]
pub(crate) struct AuthorizationCancelled;

#[derive(Clone)]
pub(crate) struct ChannelInstance {
    id: u64,
    stop: Arc<watch::Sender<bool>>,
}

impl ChannelInstance {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let (stop, _) = watch::channel(false);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            stop: Arc::new(stop),
        }
    }
    pub(crate) fn id(&self) -> u64 {
        self.id
    }
    pub(crate) fn is_current(&self) -> bool {
        !*self.stop.borrow()
    }
    pub(crate) fn ensure_current(&self) -> Result<()> {
        if self.is_current() {
            Ok(())
        } else {
            Err(AuthorizationCancelled.into())
        }
    }
    pub(crate) fn cancel(&self) {
        self.stop.send_replace(true);
    }
    pub(crate) fn cancelled(&self) -> watch::Receiver<bool> {
        self.stop.subscribe()
    }
    pub(crate) async fn scope<T>(&self, work: impl Future<Output = T>) -> T {
        SOURCE_INSTANCE.scope(self.clone(), work).await
    }
    pub(crate) fn guard(&self) -> InstanceGuard {
        InstanceGuard(self.clone())
    }
}

pub(crate) struct InstanceGuard(ChannelInstance);
impl Drop for InstanceGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

tokio::task_local! { static SOURCE_INSTANCE: ChannelInstance; }

/// 目标 API 的生命周期、通知执行授权、源渠道必须同时有效。
/// 源检查发生在实际 HTTP 提交任务内，跨渠道工具也不能绕过停止。
#[derive(Clone, Default)]
pub(crate) struct Authorization {
    instance: Option<ChannelInstance>,
    execution: Option<ExecutionAuthorization>,
}
impl Authorization {
    /// 独立写任务不会继承调用方的 task-local，入队时固定源实例。
    pub(crate) fn capture_source() -> Self {
        Self {
            instance: SOURCE_INSTANCE.try_with(Clone::clone).ok(),
            execution: None,
        }
    }
    pub(crate) fn with_instance(mut self, instance: ChannelInstance) -> Self {
        self.instance = Some(instance);
        self
    }
    pub(crate) fn with_execution(mut self, next: ExecutionAuthorization) -> Self {
        self.execution = Some(match self.execution.take() {
            Some(previous) => Arc::new(move || {
                previous()?;
                next()
            }),
            None => next,
        });
        self
    }
    pub(crate) fn check(&self) -> Result<()> {
        if let Some(instance) = &self.instance {
            instance.ensure_current()?;
        }
        if let Some(execution) = &self.execution {
            execution().map_err(|e| e.context(AuthorizationCancelled))?;
        }
        SOURCE_INSTANCE
            .try_with(ChannelInstance::ensure_current)
            .unwrap_or(Ok(()))
    }
}

#[cfg(test)]
mod review7_c {
    use super::*;
    #[tokio::test]
    async fn revocation_reaches_clones_and_source_scope() {
        let source = ChannelInstance::new();
        let receiver = source.cancelled();
        let api = Authorization::default().with_instance(ChannelInstance::new());
        assert!(source.scope(async { api.check() }).await.is_ok());
        source.cancel();
        assert!(*receiver.borrow());
        assert!(source
            .scope(async { api.check() })
            .await
            .unwrap_err()
            .is::<AuthorizationCancelled>());
        assert!(api.check().is_ok(), "停止一个源不影响桌面和其他渠道");
    }
    #[test]
    fn composed_authorizations_keep_previous_checks() {
        let auth = Authorization::default()
            .with_execution(Arc::new(|| anyhow::bail!("cancelled")))
            .with_execution(Arc::new(|| Ok(())));
        assert!(auth.check().unwrap_err().is::<AuthorizationCancelled>());
    }
}
