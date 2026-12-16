use super::*;
use crate::session::context::{
    build_history_messages, estimate_message_tokens, estimate_messages_tokens, ContextBudget,
    MessageTokens,
};
use crate::session::SessionData;
use serde_json::json;

fn observer() -> ToolContextObserver {
    let cfg = SessionMemoryConfig::default();
    ToolContextObserver::new(&cfg, ContextBudget::from_config(None, &cfg).input_budget).unwrap()
}

#[test]
fn old_config_observes_and_off_disables_collection() {
    let cfg: SessionMemoryConfig = toml::from_str("").unwrap();
    assert_eq!(cfg.tool_context_mode, ToolContextMode::Observe);
    let off: SessionMemoryConfig = toml::from_str("tool_context_mode = 'off'").unwrap();
    assert!(ToolContextObserver::new(&off, 100).is_none());
}

#[test]
fn watermarks_and_hard_limit_are_independent() {
    let w = &observer().limits;
    assert_eq!((w.high, w.low, w.emergency), (17011, 11907, 34022));
    assert_eq!(w.target(w.high - 1, w.input), 0);
    assert_eq!(w.target(w.high, w.input), w.high - w.low);
    assert_eq!(w.target(50, w.input + 90), 90);
    let cfg = SessionMemoryConfig::default();
    assert_eq!(Watermarks::new(500_000, &cfg).high, 24_000);
    assert_eq!(Watermarks::new(0, &cfg).target(0, 1), 1);
}

#[test]
fn parallel_batch_excludes_assistant_text_and_replaces_history() {
    let mut obs = observer();
    let batch = [
        json!({"role":"assistant","content":"普通说明","tool_calls":[
            {"id":"a","function":{"arguments":"你好"}},
            {"id":"b","function":{"arguments":"abc"}}]}),
        json!({"role":"tool","tool_call_id":"a","content":"结果"}),
        json!({"role":"tool","tool_call_id":"b","content":"失败"}),
    ];
    let cost = estimate_messages_tokens(&batch)
        - estimate_message_tokens(&json!({"role":"assistant","content":"普通说明"}));
    let mut count = MessageTokens::default();
    for message in &batch {
        count.append(message, true);
    }
    obs.observe(count.tools, count.tools, 500);
    assert_eq!((obs.current.calls, obs.current.batches), (2, 1));
    assert_eq!((obs.current.arguments, obs.current.results), (3, 4));
    assert_eq!(obs.current.tokens(), cost);
    obs.observe(ToolTokens::default(), count.tools, 300);
    obs.observe(ToolTokens::default(), count.tools, obs.limits.input + 1);
    assert_eq!(obs.totals.requests, 2);
    assert_eq!(obs.totals.cumulative_request, 800);
    assert_eq!(obs.totals.cumulative_history, cost);
    assert_eq!(obs.totals.cumulative_tools, 3 * cost);
}

#[test]
fn replay_forty_calls() {
    let mut obs = observer();
    let mut messages = Vec::new();
    let mut cumulative = 0;
    let mut count = MessageTokens::default();
    obs.observe(ToolTokens::default(), count.tools, 500);
    for i in 0..40 {
        let name = ["list_dir", "search", "read_file", "write_file", "test"][i % 5];
        let args = if name == "write_file" {
            json!({"content":"文".repeat(1800)})
        } else {
            json!({"path":"src"})
        };
        messages.push(json!({"role":"assistant","content":"","tool_calls":[{
            "id":i.to_string(),"type":"function","function":{"name":name,"arguments":args.to_string()}}]}));
        messages.push(json!({"role":"tool","tool_call_id":i.to_string(),"content":"测".repeat(if name == "write_file" { 4 } else { 700 })}));
        let request = estimate_messages_tokens(&messages) + 500;
        cumulative += request - 500;
        for message in &messages[messages.len() - 2..] {
            count.append(message, true);
        }
        assert_eq!(request, count.total + 500);
        obs.observe(ToolTokens::default(), count.tools, request);
    }
    let t = &obs.totals;
    assert_eq!(t.requests, 41);
    assert_eq!(t.cumulative_request, cumulative + 41 * 500);
    // 1 + 2 + ... + 40 次重复发送的 assistant 消息头属于普通会话。
    assert_eq!(
        t.cumulative_tools,
        cumulative - 820 * estimate_message_tokens(&json!({"role":"assistant","content":""}))
    );
    assert_eq!(obs.current.results, 32 * 700 + 8 * 4);
    assert!(t.high_hits > t.emergency_hits && t.emergency_hits > 0);
    println!("{}", json!({"current": obs.current, "totals":t}));
}

/// 仅显式指定目录时读取本地快照，禁止输出原始消息、路径和解析错误正文。
#[test]
#[ignore = "需要 AVALON_SESSION_SAMPLE 指向存放会话 JSON 的目录"]
fn local_snapshot_baseline() {
    let root = std::env::var_os("AVALON_SESSION_SAMPLE").expect("未指定样本目录");
    let mut samples = 0;
    let mut count = MessageTokens::default();
    let mut total = 0;
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let bytes = std::fs::read(path).unwrap();
        let Ok(data) = serde_json::from_slice::<SessionData>(&bytes) else {
            panic!("会话样本格式不匹配")
        };
        let history = build_history_messages(&data);
        for message in &history {
            count.append(message, true);
        }
        total += estimate_messages_tokens(&history);
        samples += 1;
    }
    assert!(samples > 0);
    assert_eq!(count.total, total);
    let usage = count.tools;
    println!(
        "{}",
        json!({"snapshots":samples,"history_tokens":total,"tool_tokens":usage.tokens(),"usage":usage})
    );
}

#[test]
fn tool_batch_budget_uses_projection_deltas_and_includes_protocol_overflow() {
    let prefix = 350;
    let messages = [
        json!({"role":"assistant","content":"说明","tool_calls":[
            {"id":"a","function":{"arguments":"长".repeat(150)}},
            {"id":"b","function":{"arguments":"{}"}}]}),
        json!({"role":"tool","tool_call_id":"a","content":"读取失败"}),
        json!({"role":"tool","tool_call_id":"b","content":"已取消，未执行。"}),
    ];
    let old = json!({"role":"tool","tool_call_id":"old","content":"已有结果"});
    let mut count = MessageTokens::default();
    count.append(&old, true);
    count.append(&messages[0], true);
    let request_with_calls = prefix + count.total;
    let before = count.tools;
    for message in &messages[1..] {
        count.append(message, true);
    }
    let preview = count.tools.results - before.results;
    let protocol = count.tools.protocol - before.protocol;
    let exact = prefix + estimate_message_tokens(&old) + estimate_messages_tokens(&messages);
    assert_eq!(request_with_calls + protocol + preview, exact);
    let mut obs = ToolContextObserver::new(&SessionMemoryConfig::default(), exact).unwrap();
    obs.tool_batch(
        request_with_calls,
        before,
        count.tools,
        ToolBatchExecution::default(),
    );
    assert_eq!(obs.batches.min_available_result_tokens, Some(preview));
    assert_eq!(obs.batches.over_budget_batches, 0);
    obs.tool_batch(
        request_with_calls + 1,
        before,
        count.tools,
        ToolBatchExecution::default(),
    );
    assert_eq!(obs.batches.peak_gap_tokens, 1);
    obs.tool_batch(
        exact + 3,
        before,
        count.tools,
        ToolBatchExecution {
            logical_calls: 2,
            candidate_duplicates: 1,
            executed_calls: 1,
            cancelled_calls: 1,
            peak_raw_result_bytes: 12,
            ..Default::default()
        },
    );
    assert_eq!(obs.batches.min_available_result_tokens, Some(0));
    assert_eq!(obs.batches.peak_gap_tokens, preview + protocol + 3);
    assert_eq!(obs.batches.cumulative_preview_tokens, 3 * preview);
    assert_eq!(obs.batches.over_budget_batches, 2);
    assert_eq!(obs.batches.candidate_duplicates, 1);
    assert_eq!(obs.batches.peak_raw_result_bytes, 12);
}
