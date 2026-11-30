// 进程内事件总线
//
// 只承载低频事件（run 生命周期、渠道状态、健康变化）。发布方不感知订阅方，
// 订阅方落后时由 broadcast 给出 Lagged —— 状态以 Vitals 为准，丢几条事件不影响。

use std::sync::Arc;

use tokio::sync::broadcast;

use super::types::HeartEvent;

pub struct Bus {
    tx: broadcast::Sender<Arc<HeartEvent>>,
}

impl Bus {
    pub fn new(capacity: usize) -> Self {
        // 容量兜底：0 会让 broadcast 直接 panic
        let capacity = capacity.max(1);
        let (tx, _) = broadcast::channel(capacity);
        Self { tx }
    }

    /// 发布事件。没有订阅者是正常情况（例如启动早期），忽略即可
    pub fn publish(&self, event: Arc<HeartEvent>) {
        let _ = self.tx.send(event);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<HeartEvent>> {
        self.tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heart::types::EventLevel;
    use crate::heart::HeartEventKind;

    fn event(seq: u64) -> Arc<HeartEvent> {
        Arc::new(HeartEvent {
            seq,
            ts: "t".to_string(),
            level: EventLevel::Info,
            trace_id: None,
            kind: HeartEventKind::HeartStarted {
                interval_ms: 30_000,
            },
        })
    }

    #[tokio::test]
    async fn delivers_to_all_subscribers() {
        let bus = Bus::new(8);
        let mut a = bus.subscribe();
        let mut b = bus.subscribe();

        bus.publish(event(1));

        assert_eq!(a.recv().await.expect("a 应收到").seq, 1);
        assert_eq!(b.recv().await.expect("b 应收到").seq, 1);
    }

    #[tokio::test]
    async fn publishing_without_subscriber_is_ignored() {
        let bus = Bus::new(8);
        bus.publish(event(1));

        let mut rx = bus.subscribe();
        bus.publish(event(2));
        assert_eq!(rx.recv().await.expect("应收到").seq, 2);
    }

    #[tokio::test]
    async fn lagged_receiver_can_continue() {
        let bus = Bus::new(1);
        let mut rx = bus.subscribe();

        for seq in 1..=3 {
            bus.publish(event(seq));
        }

        match rx.recv().await {
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                assert!(skipped >= 1, "应报告落后条数");
            }
            other => panic!("应先得到 Lagged: {other:?}"),
        }

        // 先追上当前尾部，避免新事件又被覆盖
        loop {
            match rx.recv().await {
                Ok(_) => break,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    panic!("总线不应关闭")
                }
            }
        }

        bus.publish(event(4));
        let got = rx.recv().await.expect("恢复后应收到新事件");
        assert_eq!(got.seq, 4);
    }
}
