use super::*;
use crate::session::context::estimate_text_tokens;
#[tokio::test]
async fn review4_projection() {
    for count in [64, 65] {
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fixture = Fixture::with_config(&provider, |cfg| {
            cfg.models[0].context_window = Some(20_000);
            cfg.models[0].max_output_tokens = Some(512);
            cfg.session_memory.safety_margin_ratio = 0.0;
            cfg.session_memory.compress_threshold = 0;
            cfg.session_memory.compress_trigger_ratio = 1.0;
            cfg.session_memory.tool_context_mode = ToolContextMode::Auto;
            cfg.tools.workspace_roots = Some(vec![cfg.paths.data_root.display().to_string()]);
        });
        let original = "旧文件内容".repeat(500);
        let mut history = Vec::new();
        let session_id = fixture.session.get_current_session().unwrap().id;
        for index in 0..9 {
            let mut origin = MessageOrigin::desktop_owner();
            origin.run_id = Some(format!("old_run_{index}"));
            let call = crate::llm::ToolCall {
                id: "old_call".into(),
                name: "read_file".into(),
                arguments: json!({"file_path": format!("archive_{index}.txt")}),
            };
            let id = format!("archive_ref_{index}");
            let reference = fixture
                .session
                .write_tool_artifact(&session_id, &id, &original)
                .unwrap();
            let preview = build_preview(&id, &original).unwrap();
            let mut tool = history::tool_entry(
                &call.id,
                &call.name,
                call.arguments.clone(),
                true,
                &preview,
                Some(reference),
                &origin,
            );
            if let Message::Tool { status, .. } = &mut tool {
                *status = Some(ToolExecutionStatus::Success);
            }
            let response = |message: &str, tool_calls| ChatResult {
                message: message.into(),
                thought: String::new(),
                tool_calls,
                usage: Default::default(),
                model: String::new(),
            };
            history.extend([
                history::user_entry("检查文件", Some(origin.clone()), ""),
                history::assistant_entry(&response("", vec![call]), &origin),
                tool,
                history::assistant_entry(&response("检查完成", Vec::new()), &origin),
            ]);
        }
        fixture.session.update_current_session(&history).unwrap();
        let tools = crate::tool::ToolSet::new()
            .with_config(fixture.config.clone())
            .with_session(fixture.session.clone());
        // 根据当前固定说明与工具定义设置预算，保持高水位场景，避免文案增长将其变成硬预算测试。
        let mut baseline = build_history_messages(&fixture.on_disk());
        baseline.insert(
            0,
            json!({"role":"system","content":fixture.prompt.assemble_stable_prompt().unwrap()}),
        );
        baseline.push(json!({"role":"user","content":"fixture question"}));
        let request_tokens = estimate_messages_tokens(&baseline)
            + estimate_tools_tokens(&tools.get_tools_schema(&ToolContext::owner_desktop()));
        let mut cfg = fixture.config.get();
        let budget = ContextBudget::from_config(Some(&cfg.models[0]), &cfg.session_memory);
        cfg.models[0].context_window =
            Some(request_tokens * 10 / 9 + budget.max_output_tokens + budget.safety_margin);
        fixture.config.save(cfg).unwrap();
        let live = fixture.root.join("live.txt");
        std::fs::write(&live, "本轮内容").unwrap();
        let (_stop, mut cancel) = watch::channel(false);
        let old_results = |request: &Value| -> Vec<Value> {
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["tool_call_id"] == "old_call")
                .cloned()
                .collect()
        };
        let root = fixture.config.get().session_path();
        let raw = root.join("history").join(&session_id).join("raw");
        std::fs::create_dir_all(&raw).unwrap();
        for n in 1..=count {
            std::fs::write(
                raw.join(format!("{n}.json")),
                serde_json::to_vec(&[history::user_entry(&format!("原文{n}"), None, "t")]).unwrap(),
            )
            .unwrap();
        }
        let mut d = fixture.on_disk();
        d.compress_round = count;
        std::fs::write(
            root.join("current/main.json"),
            serde_json::to_vec(&d).unwrap(),
        )
        .unwrap();
        let run = fixture.run(&tools, &mut cancel, |_| {});
        let serve = async {
            let (stream, first) = read_request(&provider).await;
            let bodies = old_results(&first);
            let short = bodies[5]["content"].as_str().unwrap();
            if count == 64 {
                assert!(short.starts_with("历史读取成功") && short.contains("archive_ref_5"));
            } else {
                assert!(!short.starts_with("历史读取成功"));
                assert!(!short.contains("[完整结果: artifact:"));
                assert!(short.contains("旧文件内容旧文件内容"));
            }
            respond_sse(stream,json!({"tool_calls":[sse_tool_call(0,"page","read_tool_result",json!({"artifact_id":"archive_ref_5","limit":10}))]}),"tool_calls").await;
            let (stream, next) = read_request(&provider).await;
            let result = next["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap();
            println!("R4 projection raw={count} receipt={short} result={result}");
            if count == 64 {
                assert!(result.contains("旧文件内容"));
            } else {
                assert!(result.contains("记录不可用"));
            }
            respond_sse(stream, json!({"content":"ok"}), "stop").await;
        };
        let (r, ()) =
            tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(run, serve) })
                .await
                .unwrap();
        r.unwrap();
    }
}
#[test]
fn memory_cap() {
    let mut d = SessionData::empty();
    d.super_compressed =
        serde_json::from_value(json!({"chunk":"merged_1_1","overview":["长期事实".repeat(60)]}))
            .unwrap();
    let mut cfg = default_config();
    cfg.session_memory.memory_budget_ratio = 0.;
    let mut b = ContextBudget::from_config(None, &cfg.session_memory);
    assert_eq!(b.memory_tokens, 0);
    let block = render_memory_block_with_budget(&d, 1, 0);
    let n = estimate_text_tokens(&block);
    assert_eq!(n, 0);
    b.input_budget = 100;
    assert!(plan_context("system", &d, &json!("hi"), &[], b, 1).is_ok());
    assert!(plan_context("system", &SessionData::empty(), &json!("hi"), &[], b, 1).is_ok());
    d.super_compressed = None;
    d.compressed = serde_json::from_value(json!([{"chunk":1,"summary":["x"]}])).unwrap();
    let hint = estimate_text_tokens(&render_memory_block_with_budget(&d, 1, 0));
    assert_eq!(hint, 0);
    d.super_compressed =
        serde_json::from_value(json!({"chunk":"merged_1_1","overview":["长期事实".repeat(60)]}))
            .unwrap();
    let full = render_memory_block_with_budget(&d, 1, usize::MAX);
    let tokens = estimate_text_tokens(&full);
    for budget in [0, 1, 20, tokens - 1, tokens, tokens + 1] {
        let rendered = render_memory_block_with_budget(&d, 1, budget);
        assert!(estimate_text_tokens(&rendered) <= budget);
        if budget >= tokens {
            assert_eq!(rendered, full);
        }
    }
}
