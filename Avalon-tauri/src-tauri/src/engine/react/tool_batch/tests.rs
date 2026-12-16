use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;

use serde_json::json;
use tokio::sync::{watch, Semaphore};

use super::*;
use crate::session::MessageOrigin;

struct TestTools {
    active: AtomicUsize,
    peak: AtomicUsize,
    starts: Mutex<Vec<usize>>,
    gates: Vec<Semaphore>,
}

impl TestTools {
    fn new(count: usize, permits: usize) -> Self {
        Self {
            active: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            starts: Mutex::new(Vec::new()),
            gates: (0..count).map(|_| Semaphore::new(permits)).collect(),
        }
    }
}

#[async_trait::async_trait]
impl ToolRegistry for TestTools {
    fn get_tools_schema(&self, _: &ToolContext) -> Vec<Value> {
        vec![json!({"function": {"name": "read_file"}})]
    }

    async fn invoke_tool_result(
        &self,
        _: &ToolContext,
        name: &str,
        args: &Value,
    ) -> Result<String, String> {
        let index = args["index"].as_u64().unwrap() as usize;
        self.starts.lock().unwrap().push(index);
        let active = self.active.fetch_add(1, Relaxed) + 1;
        self.peak.fetch_max(active, Relaxed);
        if name == "write_file" {
            assert_eq!(active, 1);
        }
        self.gates[index].acquire().await.unwrap().forget();
        if let Some(delay_ms) = args["delay_ms"].as_u64() {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        self.active.fetch_sub(1, Relaxed);
        if name == "write_file" || args["fail"] == true {
            Err(format!("故障 {index}"))
        } else {
            Ok(format!("结果 {index}"))
        }
    }
}

fn call(index: usize, name: &str, fail: bool) -> ToolCall {
    ToolCall {
        id: index.to_string(),
        name: name.into(),
        arguments: json!({"index": index, "fail": fail}),
    }
}

async fn wait_for_starts(tools: &TestTools, count: usize) {
    while tools.starts.lock().unwrap().len() < count {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn parallel_reads_fill_slots_in_order_and_respect_write_barriers() {
    let tools = TestTools::new(6, 0);
    let ctx = ToolContext::from_origin(&MessageOrigin::desktop_owner());
    let schema = tools.get_tools_schema(&ctx);
    let calls: Vec<_> = (0..6)
        .map(|i| call(i, if i == 4 { "write_file" } else { "read_file" }, i == 1))
        .collect();
    let (_stop, cancel) = watch::channel(false);
    let mut failures = ToolFailureCounts::new();
    let mut completions = Vec::new();
    let mut on_event = |event| {
        if let EngineEvent::ToolResult {
            id,
            duration_ms: Some(_),
            ..
        } = event
        {
            completions.push(id);
        }
    };
    let run = execute(
        &tools,
        &ctx,
        &schema,
        &calls,
        2,
        &mut failures,
        &cancel,
        None,
        crate::engine::react::first_result::Intent::Preserve,
        &mut on_event,
        |_, raw| (raw.into(), None),
    );
    let drive = async {
        wait_for_starts(&tools, 2).await;
        tools.gates[1].add_permits(1);
        wait_for_starts(&tools, 3).await;
        tools.gates[2].add_permits(1);
        wait_for_starts(&tools, 4).await;
        tools.gates[3].add_permits(1);
        assert_eq!(tools.starts.lock().unwrap().len(), 4);
        tools.gates[0].add_permits(1);
        wait_for_starts(&tools, 5).await;
        assert_eq!(&*tools.starts.lock().unwrap(), &[0, 1, 2, 3, 4]);
        tools.gates[4].add_permits(1);
        wait_for_starts(&tools, 6).await;
        tools.gates[5].add_permits(1);
    };
    let (results, ()) =
        tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(run, drive) })
            .await
            .unwrap();
    assert_eq!(tools.peak.load(Relaxed), 2);
    assert_eq!(&completions[..2], &["1", "2"]);
    assert_eq!(&completions[4..], &["4", "5"]);
    assert_eq!(
        results
            .iter()
            .map(|r| r.content.as_str())
            .collect::<Vec<_>>(),
        ["结果 0", "故障 1", "结果 2", "结果 3", "故障 4", "结果 5"]
    );
}

#[tokio::test]
async fn stop_waits_for_started_tools_and_cancels_the_rest() {
    let tools = TestTools::new(4, 0);
    let ctx = ToolContext::from_origin(&MessageOrigin::desktop_owner());
    let schema = tools.get_tools_schema(&ctx);
    let calls: Vec<_> = (0..4).map(|i| call(i, "read_file", false)).collect();
    let (stop, cancel) = watch::channel(false);
    let mut failures = ToolFailureCounts::new();
    let mut observed = ToolBatchExecution::default();
    let mut on_event = |_| {};
    let run = execute(
        &tools,
        &ctx,
        &schema,
        &calls,
        2,
        &mut failures,
        &cancel,
        Some(&mut observed),
        crate::engine::react::first_result::Intent::Preserve,
        &mut on_event,
        |_, raw| (raw.into(), None),
    );
    let drive = async {
        wait_for_starts(&tools, 2).await;
        stop.send(true).unwrap();
        tools.gates[0].add_permits(1);
        tools.gates[1].add_permits(1);
    };
    let (results, ()) =
        tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(run, drive) })
            .await
            .unwrap();
    assert_eq!(
        (
            observed.executed_calls,
            observed.cancelled_calls,
            observed.blocked_calls
        ),
        (2, 2, 0)
    );
    assert_eq!(&*tools.starts.lock().unwrap(), &[0, 1]);
    assert!(failures.is_empty());
    assert_eq!(
        results.iter().map(|r| r.status).collect::<Vec<_>>(),
        [
            ToolExecutionStatus::Success,
            ToolExecutionStatus::Success,
            ToolExecutionStatus::Cancelled,
            ToolExecutionStatus::Cancelled
        ]
    );
}

#[tokio::test]
async fn stopped_side_effect_with_an_error_preserves_its_diagnostic() {
    let tools = TestTools::new(2, 0);
    let ctx = ToolContext::from_origin(&MessageOrigin::desktop_owner());
    let schema = tools.get_tools_schema(&ctx);
    let calls = [call(0, "write_file", false), call(1, "read_file", false)];
    let (stop, cancel) = watch::channel(false);
    let mut failures = ToolFailureCounts::new();
    let mut on_event = |_| {};
    let run = execute(
        &tools,
        &ctx,
        &schema,
        &calls,
        4,
        &mut failures,
        &cancel,
        None,
        crate::engine::react::first_result::Intent::Preserve,
        &mut on_event,
        |_, raw| (raw.into(), None),
    );
    let drive = async {
        wait_for_starts(&tools, 1).await;
        stop.send(true).unwrap();
        tools.gates[0].add_permits(1);
    };
    let (results, ()) =
        tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(run, drive) })
            .await
            .unwrap();
    assert_eq!(&*tools.starts.lock().unwrap(), &[0]);
    assert_eq!(results[0].status, ToolExecutionStatus::Uncertain);
    assert!(results[0].content.contains("故障 0"));
    assert_eq!(results[1].status, ToolExecutionStatus::Cancelled);
}

#[tokio::test]
async fn repeated_arguments_cannot_race_past_the_failure_limit() {
    let tools = TestTools::new(2, 8);
    let ctx = ToolContext::from_origin(&MessageOrigin::desktop_owner());
    let schema = tools.get_tools_schema(&ctx);
    let calls = (0..7)
        .map(|i| ToolCall {
            id: i.to_string(),
            ..call(if i == 6 { 1 } else { 0 }, "read_file", i != 6)
        })
        .collect::<Vec<_>>();
    let (_stop, cancel) = watch::channel(false);
    let mut failures = ToolFailureCounts::new();
    let mut observed = ToolBatchExecution::default();
    let results = execute(
        &tools,
        &ctx,
        &schema,
        &calls,
        4,
        &mut failures,
        &cancel,
        Some(&mut observed),
        crate::engine::react::first_result::Intent::Preserve,
        &mut |_| {},
        |_, raw| (raw.into(), None),
    )
    .await;
    assert!(results[4].content.starts_with(TOOL_RETRY_BLOCKED));
    assert_eq!(
        (
            observed.executed_calls,
            observed.cancelled_calls,
            observed.blocked_calls
        ),
        (6, 0, 1)
    );
    assert_eq!(results[4].status, ToolExecutionStatus::Failed);
    assert_eq!(results[5].status, ToolExecutionStatus::Blocked);
    assert_eq!(results[6].status, ToolExecutionStatus::Success);
    assert_eq!(&*tools.starts.lock().unwrap(), &[0, 0, 0, 0, 0, 1]);
}

#[tokio::test]
async fn compares_a_fixed_latency_batch_at_serial_and_file_limits() {
    let ctx = ToolContext::from_origin(&MessageOrigin::desktop_owner());
    let calls = (0..6)
        .map(|i| {
            let mut call = call(i, "read_file", false);
            call.arguments["delay_ms"] = json!(30);
            call
        })
        .collect::<Vec<_>>();
    let (_stop, cancel) = watch::channel(false);
    for limit in [1, 4] {
        let tools = TestTools::new(calls.len(), 1);
        let started = Instant::now();
        let results = execute(
            &tools,
            &ctx,
            &tools.get_tools_schema(&ctx),
            &calls,
            limit,
            &mut ToolFailureCounts::new(),
            &cancel,
            None,
            crate::engine::react::first_result::Intent::Preserve,
            &mut |_| {},
            |_, raw| (raw.into(), None),
        )
        .await;
        let peak = tools.peak.load(Relaxed);
        assert_eq!(peak, limit);
        assert!(results
            .iter()
            .all(|result| result.status == ToolExecutionStatus::Success));
        // 只记录墙钟时间。测试校验并发上限，避免在繁忙机器上用时间比作断言。
        eprintln!(
            "模拟读取：上限 {limit}，峰值 {peak}，耗时 {} ms",
            started.elapsed().as_millis()
        );
    }
}

#[test]
fn tool_ids_are_unique_across_batches() {
    let mut ids = HashSet::new();
    assert!(validate_calls(&[call(0, "read_file", false)], &mut ids).is_ok());
    assert!(validate_calls(&[call(0, "read_file", false)], &mut ids).is_err());
    assert!(validate_calls(&[call(1, "", false)], &mut ids).is_err());
}

#[tokio::test]
async fn candidate_duplicates_respect_write_boundaries_even_when_execution_is_serial() {
    let ctx = ToolContext::from_origin(&MessageOrigin::desktop_owner());
    let mut calls = [
        call(0, "read_file", false),
        call(1, "read_file", false),
        call(2, "write_file", false),
        call(3, "read_file", false),
    ];
    calls[1].arguments = serde_json::from_str(r#"{"fail":false,"index":0}"#).unwrap();
    calls[3].arguments = calls[0].arguments.clone();
    let (_stop, cancel) = watch::channel(false);
    for (limit, offered, expected) in [(1, true, 1), (4, true, 1), (4, false, 0)] {
        let tools = TestTools::new(4, 3);
        let schema = if offered {
            tools.get_tools_schema(&ctx)
        } else {
            vec![]
        };
        let mut observed = ToolBatchExecution::default();
        let results = execute(
            &tools,
            &ctx,
            &schema,
            &calls,
            limit,
            &mut ToolFailureCounts::new(),
            &cancel,
            Some(&mut observed),
            crate::engine::react::first_result::Intent::Preserve,
            &mut |_| {},
            |_, raw| (raw.into(), None),
        )
        .await;
        assert_eq!(observed.candidate_duplicates, expected);
        assert_eq!(observed.logical_calls, 4);
        assert_eq!(observed.executed_calls, 4);
        assert_eq!(results[3].content, "结果 0");
        assert_eq!(*tools.starts.lock().unwrap(), [0, 0, 2, 0]);
        assert_eq!(observed.peak_raw_result_bytes, "结果 0".len());
    }
}
