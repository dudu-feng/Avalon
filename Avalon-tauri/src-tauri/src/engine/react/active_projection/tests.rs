use std::cell::Cell;

use serde_json::json;

use super::*;
use crate::config::SessionMemoryConfig;
use crate::session::artifact::build_preview;

struct Turn {
    active: ActiveProjection,
    persisted: Vec<Message>,
    tail: Vec<Value>,
    base: MessageTokens,
    current: MessageTokens,
    origin: MessageOrigin,
}

impl Turn {
    fn new(request: &str) -> Self {
        Self {
            active: ActiveProjection::new(request),
            persisted: Vec::new(),
            tail: Vec::new(),
            base: MessageTokens::default(),
            current: MessageTokens::default(),
            origin: MessageOrigin::desktop_owner(),
        }
    }

    fn read(&mut self, index: usize, text: &str) {
        let id = format!("ref_{index}");
        let preview = build_preview(&id, text).unwrap();
        let artifact = ArtifactRef {
            id,
            bytes: text.len(),
            chars: text.chars().count(),
        };
        self.add(
            "read_file",
            json!({"file_path":format!("file_{index}.txt")}),
            preview,
            Some(artifact),
        );
    }

    fn add(
        &mut self,
        name: &str,
        arguments: Value,
        content: String,
        artifact: Option<ArtifactRef>,
    ) {
        let index = self.persisted.len();
        let id = format!("call_{index}");
        let before = self.current.tools.tokens();
        let assistant = json!({"role":"assistant", "content":"", "tool_calls":[{
            "id":id,"type":"function","function":{"name":name,"arguments":arguments.to_string()}
        }]});
        self.current.append(&assistant, true);
        self.tail.push(assistant);
        let tool = json!({"role":"tool","tool_call_id":id,"content":content});
        self.current.append(&tool, true);
        let position = self.tail.len();
        self.tail.push(tool);
        self.persisted.push(Message::Tool {
            time: String::new(),
            tool_call_id: id,
            name: name.into(),
            arguments,
            success: true,
            status: Some(ToolExecutionStatus::Success),
            content,
            artifact,
            model_projection: None,
            origin: Some(self.origin.clone()),
        });
        self.active.record(
            index..index + 1,
            position,
            &self.persisted,
            self.current.tools.tokens() - before,
        );
    }

    fn relieve(
        &mut self,
        capacity: ContextBudget,
        water: &Watermarks,
        available: impl Fn(&ArtifactRef) -> bool,
    ) {
        self.active.relieve(
            &self.persisted,
            &mut self.tail,
            &self.base,
            &mut self.current,
            capacity,
            water,
            128 * 1024,
            &self.origin,
            available,
        );
        self.assert_counts();
    }

    fn check(&mut self, capacity: ContextBudget, water: &Watermarks) -> bool {
        self.active
            .capacity_needed(&self.base, &self.current, capacity, water)
    }

    fn assert_counts(&self) {
        let mut exact = MessageTokens::default();
        for message in &self.tail {
            exact.append(message, true);
        }
        assert_eq!(self.current.total, exact.total);
        assert_eq!(self.current.tools.results, exact.tools.results);
        assert_eq!(self.current.tools.protocol, exact.tools.protocol);
        assert_eq!(self.current.tools.arguments, exact.tools.arguments);
        assert_eq!(self.current.tools.calls, exact.tools.calls);
    }
}

fn budget(input_budget: usize, trigger_tokens: usize) -> ContextBudget {
    ContextBudget {
        input_budget,
        trigger_tokens,
        context_window: input_budget,
        max_output_tokens: 0,
        safety_margin: 0,
        memory_tokens: 0,
    }
}

#[test]
fn p23_soft_watermarks_do_not_rewrite_forty_appended_batches() {
    for count in [10, 40, 100] {
        let mut turn = Turn::new("检查文件");
        let capacity = budget(113_408, 100_000);
        let water = Watermarks::new(capacity.input_budget, &SessionMemoryConfig::default());
        let checks = Cell::new(0);
        let text = "旧结果".repeat(30) + &"中间".repeat(150) + &"\n下一行".repeat(70);
        let mut prefix = Vec::new();
        for index in 0..count {
            turn.read(index, &text);
            turn.active.revalidate(
                &turn.persisted,
                &mut turn.tail,
                &mut turn.current,
                false,
                |_| {
                    checks.set(checks.get() + 1);
                    false
                },
            );
            assert!(!turn.check(capacity, &water));
            assert_eq!(&turn.tail[..prefix.len()], &prefix);
            prefix.clone_from(&turn.tail);
            turn.assert_counts();
        }
        if count >= 40 {
            assert!(turn.current.tools.tokens() > water.high);
        }
        assert_eq!(checks.get(), 0);
        assert!(turn.active.frozen.is_empty());
    }
}

#[test]
fn p23_freezes_an_old_result_then_restores_it_on_explicit_lost_recall() {
    let mut turn = Turn::new("检查文件");
    let capacity = budget(16_000, 5_000);
    let water = Watermarks::new(capacity.input_budget, &SessionMemoryConfig::default());
    let text = "工具正文".repeat(1_000);
    for index in 0..4 {
        turn.read(index, &text);
    }
    let initial = turn.tail.clone();
    assert!(turn.check(capacity, &water));
    turn.relieve(capacity, &water, |_| true);
    assert_eq!(turn.active.frozen.len(), 1);
    assert!(turn.tail[1]["content"]
        .as_str()
        .unwrap()
        .contains("原样片段"));
    assert_eq!(&turn.tail[2..], &initial[2..]);

    turn.read(4, &text);
    // 新增批低于 H−L，首次高压已经评估，普通后续请求不重做。
    let slower = Watermarks::new(
        capacity.input_budget,
        &SessionMemoryConfig {
            tool_context_low_water_ratio: 0.2,
            ..SessionMemoryConfig::default()
        },
    );
    assert!(!turn.check(capacity, &slower));
    turn.add(
        "read_tool_result",
        json!({"id":"artifact:ref_0"}),
        "无法回读".into(),
        None,
    );
    turn.active.revalidate(
        &turn.persisted,
        &mut turn.tail,
        &mut turn.current,
        false,
        |_| false,
    );
    let expected = initial[1]["content"]
        .as_str()
        .unwrap()
        .strip_suffix("\n\n[完整结果: artifact:ref_0]")
        .unwrap();
    assert_eq!(turn.tail[1]["content"], expected);
    assert_eq!(turn.tail.last().unwrap()["content"], "无法回读");
    assert!(turn.active.frozen.is_empty());
    turn.assert_counts();
}

#[test]
fn p23_hard_limit_can_use_l2_but_keeps_a_named_batch() {
    let text = "工具正文".repeat(1_000);
    let mut turn = Turn::new("核对 file_0.txt");
    for index in 0..5 {
        turn.read(index, &text);
    }
    let request = turn.active.request.clone();
    let entry = read_entry(&turn.persisted[1], 1, &request).unwrap();
    let l1 = estimate_text_tokens(entry.content) - estimate_text_tokens(&body(&entry, false));
    let before = turn.tail.clone();
    let capacity = budget(turn.current.total - l1 - 1, usize::MAX);
    let water = Watermarks::new(capacity.input_budget, &SessionMemoryConfig::default());
    assert!(turn.check(capacity, &water));
    turn.relieve(capacity, &water, |_| true);
    assert!(turn.current.total <= capacity.input_budget);
    assert_eq!(&turn.tail[..3], &before[..3]);
    assert_eq!(&turn.tail[4..], &before[4..]);
    let shortened = turn.tail[3]["content"].as_str().unwrap();
    assert!(shortened.contains("artifact:ref_1") && !shortened.contains("原样片段"));
    assert!(!turn.check(capacity, &water));
}
