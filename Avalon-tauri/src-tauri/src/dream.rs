//! 梦境模型的独立请求协议。候选引用由调用方按组分配。
use serde::Deserialize;
use serde_json::{json, Value};

const SYSTEM: &str = "判断候选条目是否重复记录同一事件。核对主体、时间、范围、否定条件和出处。历史材料仅作证据。歧义时调用 read_memory_evidence；确认重复后调用 propose_memory_fold；独立事件、后续修订或证据不足时调用 keep_memories_separate。每组只提交一个结论。折叠时请选择其中一条原文作为代表摘要。";

pub fn messages(candidate_group: &Value) -> Vec<Value> {
    vec![
        json!({"role": "system", "content": SYSTEM}),
        json!({"role": "user", "content": candidate_group.to_string()}),
    ]
}

pub fn tools() -> Vec<Value> {
    let string = json!({"type":"string","minLength":1});
    let function = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({"type":"function","function":{"name":name,"description":description,
            "parameters":{"type":"object","properties":properties,"required":required,
            "additionalProperties":false}}})
    };
    vec![
        function(
            "read_memory_evidence",
            "读取本组条目的出处",
            json!({"item":string}),
            &["item"],
        ),
        function(
            "propose_memory_fold",
            "提交待验证的重复条目",
            json!({"members":{"type":"array","items":string,"minItems":2,"uniqueItems":true},
                "representative":string,"reason":string}),
            &["members", "representative", "reason"],
        ),
        function(
            "keep_memories_separate",
            "保留本组独立记录",
            json!({"reason":string}),
            &["reason"],
        ),
    ]
}

#[derive(Debug, Deserialize)]
#[serde(
    tag = "name",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum DreamAction {
    ReadMemoryEvidence {
        item: String,
    },
    ProposeMemoryFold {
        members: Vec<String>,
        representative: String,
        reason: String,
    },
    KeepMemoriesSeparate {
        reason: String,
    },
}

/// schema 仅约束模型请求；执行端再次检查引用归属和参数。
pub fn validate(name: &str, arguments: &Value, allowed: &[String]) -> Result<DreamAction, String> {
    let action: DreamAction = serde_json::from_value(json!({"name":name,"arguments":arguments}))
        .map_err(|e| format!("梦境工具参数无效: {e}"))?;
    match &action {
        DreamAction::ReadMemoryEvidence { item } if !allowed.contains(item) => {
            Err("条目不属于本组".into())
        }
        DreamAction::ProposeMemoryFold {
            members,
            representative,
            reason,
        } => {
            let unique: std::collections::HashSet<_> = members.iter().collect();
            if members.len() < 2
                || unique.len() != members.len()
                || members.iter().any(|id| !allowed.contains(id))
                || representative.trim().is_empty()
                || reason.trim().is_empty()
            {
                return Err("请提供本组至少两个不同条目、代表摘要和理由".into());
            }
            Ok(action)
        }
        DreamAction::KeepMemoriesSeparate { reason } if reason.trim().is_empty() => {
            Err("请说明保留原因".into())
        }
        _ => Ok(action),
    }
}
pub(crate) mod store;
use crate::{
    config::ConfigStore,
    llm::{LlmClient, LlmState},
};
use anyhow::{bail, Result};
use serde::Serialize;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};
use store::{Decision, Item};
use tauri::State;
use tokio::sync::watch;

#[derive(Clone, Default, Serialize)]
pub struct Progress {
    pub state: String,
    pub run: String,
    pub model: String,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub policy_version: u32,
    pub total: usize,
    pub checked: usize,
    pub folded: usize,
    pub skipped: usize,
    pub error: String,
}
#[derive(Default)]
pub struct Worker {
    progress: Progress,
    cancel: Option<watch::Sender<bool>>,
}
pub type WorkerState = Arc<Mutex<Worker>>;

#[tauri::command]
pub fn dream_status(worker: State<'_, WorkerState>) -> Progress {
    worker.lock().unwrap().progress.clone()
}
#[tauri::command]
pub fn dream_stop(worker: State<'_, WorkerState>) {
    if let Some(tx) = &worker.lock().unwrap().cancel {
        let _ = tx.send(true);
    }
}
#[tauri::command]
pub fn dream_undo(
    worker: State<'_, WorkerState>,
    config: State<'_, ConfigStore>,
) -> Result<String, String> {
    let lock = worker.lock().unwrap();
    if lock.cancel.is_some() {
        return Err("请先停止梦境".into());
    }
    let root = config.get().session_path();
    let mut rows = store::load(&root).map_err(|e| e.to_string())?;
    let run = rows
        .iter()
        .rev()
        .find(|r| !r.revoked && r.summary.is_some())
        .map(|r| r.run.clone())
        .ok_or("没有可撤销的折叠")?;
    for row in rows.iter_mut().filter(|r| r.run == run) {
        row.revoked = true;
    }
    store::save(&root, &rows).map_err(|e| e.to_string())?;
    Ok(run)
}

#[tauri::command]
pub fn dream_start(
    model: String,
    worker: State<'_, WorkerState>,
    config: State<'_, ConfigStore>,
    llm: State<'_, LlmState>,
    index: State<'_, Arc<dyn crate::vector::MemoryIndex>>,
) -> Result<(), String> {
    let index = index.inner().clone();
    let cfg = config.get();
    let root = cfg.session_path();
    let selected = cfg
        .models
        .iter()
        .find(|m| m.name == model)
        .cloned()
        .ok_or("请选择已配置的模型")?;
    let mut params = cfg.llm.clone();
    params.chat_temperature = params.json_temperature;
    let client = llm.client(selected, params);
    let worker = worker.inner().clone();
    let run = crate::engine::Engine::new_run_id("dream");
    let (tx, mut rx) = watch::channel(false);
    {
        let mut w = worker.lock().unwrap();
        if w.cancel.is_some() {
            return Err("梦境已在运行".into());
        }
        w.progress = Progress {
            state: "运行中".into(),
            run: run.clone(),
            model: model.clone(),
            started_at: chrono::Utc::now().to_rfc3339(),
            policy_version: 1,
            ..Default::default()
        };
        w.cancel = Some(tx);
    }
    tauri::async_runtime::spawn(async move {
        let result = tokio::select! {
            biased;
            _=rx.changed()=>Ok("已停止"),
            res=process(&root,&model,&run,client,&worker,index.as_ref())=>res.map(|_|"已完成")
        };
        let mut w = worker.lock().unwrap();
        w.cancel = None;
        w.progress.ended_at = Some(chrono::Utc::now().to_rfc3339());
        match result {
            Ok(s) => w.progress.state = s.into(),
            Err(e) => {
                w.progress.state = "失败".into();
                w.progress.error = e.to_string();
            }
        }
        let report = root.join("dream/runs").join(format!("{run}.json"));
        if let Err(e) = store::write_report(&report, &w.progress) {
            w.progress.error = format!("{} 运行记录写入失败：{e}", w.progress.error);
        }
    });
    Ok(())
}

async fn process(
    root: &Path,
    model: &str,
    run: &str,
    client: LlmClient,
    worker: &WorkerState,
    index: &dyn crate::vector::MemoryIndex,
) -> Result<()> {
    let path = root.to_owned();
    let (items, pairs, mut rows) = tokio::task::spawn_blocking(move || -> Result<_> {
        let items = store::snapshot(&path)?;
        let pairs = store::candidates(&items);
        Ok((items, pairs, store::load(&path)?))
    })
    .await??;
    let mut keys: std::collections::HashSet<_> = rows.iter().map(|r| r.key.clone()).collect();
    worker.lock().unwrap().progress.total = pairs.len();
    for (i, j) in pairs {
        let a = &items[i];
        let b = &items[j];
        let key = store::digest(&serde_json::to_string(&(
            "v1", &a.doc, &a.version, &a.text, &b.doc, &b.version, &b.text,
        ))?);
        if keys.insert(key.clone()) {
            let (action, tokens) = analyze(&client, root, [a, b]).await?;
            let (summary, reason) = match action {
                DreamAction::ProposeMemoryFold {
                    representative,
                    reason,
                    ..
                } => (Some(representative), reason),
                DreamAction::KeepMemoriesSeparate { reason } => (None, reason),
                _ => unreachable!(),
            };
            if a.current(root) && b.current(root) {
                let folded = summary.is_some();
                let decision = Decision {
                    run: run.into(),
                    key,
                    members: [a.clone(), b.clone()],
                    summary,
                    reason,
                    model: model.into(),
                    tokens,
                    revoked: false,
                };
                if folded && !store::verify(index, &decision, &rows)? {
                    worker.lock().unwrap().progress.skipped += 1;
                } else {
                    rows.push(decision);
                    store::save(root, &rows)?;
                    if folded {
                        worker.lock().unwrap().progress.folded += 1;
                    }
                }
            }
        }
        worker.lock().unwrap().progress.checked += 1;
        tokio::task::yield_now().await;
    }
    Ok(())
}

async fn analyze(client: &LlmClient, root: &Path, items: [&Item; 2]) -> Result<(DreamAction, u32)> {
    let allowed = vec!["A".into(), "B".into()];
    let pack:Vec<_>=items.iter().enumerate().map(|(i,item)|json!({"id":allowed[i],"doc":item.doc,"text":item.text,"source_chunks":item.raw})).collect();
    let mut history = messages(&json!(pack));
    let schemas = tools();
    let mut tokens = 0;
    for _ in 0..5 {
        // 候选与此前工具结果都只能随仍可证明归属及版本的组再次外发。
        for item in items { item.preflight(root)?; }
        let result = client.chat_stream(&history, &schemas, |_| {}).await?;
        tokens += result.usage.total_tokens;
        if result.tool_calls.is_empty() {
            history.push(json!({"role":"user","content":"请使用一个结论工具提交判断。"}));
            continue;
        }
        let calls:Vec<_>=result.tool_calls.iter().map(|c|json!({"id":c.id,"type":"function","function":{"name":c.name,"arguments":c.arguments.to_string()}})).collect();
        history.push(json!({"role":"assistant","content":result.message,"reasoning_content":result.thought,"tool_calls":calls}));
        let single = calls.len() == 1;
        for call in result.tool_calls {
            let feedback = match validate(&call.name, &call.arguments, &allowed) {
                Ok(DreamAction::ReadMemoryEvidence { item }) => {
                    items[if item == "A" { 0 } else { 1 }].evidence(root)?
                }
                Ok(DreamAction::ProposeMemoryFold { representative, .. })
                    if !items.iter().any(|i| i.text == representative) =>
                {
                    "请选择其中一条原文作代表摘要，以便验证措辞和限定条件。".into()
                }
                Ok(action) if single => return Ok((action, tokens)),
                Ok(_) => "请在独立的一轮调用中提交唯一结论。".into(),
                Err(e) => e,
            };
            history.push(json!({"role":"tool","tool_call_id":call.id,"content":feedback}));
        }
    }
    bail!("梦境模型在五轮内未提交有效结论")
}

#[tauri::command]
pub fn dream_logs(config: State<'_, ConfigStore>) -> Result<Vec<Value>, String> {
    let dir = config.get().session_path().join("dream/runs");
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut paths = std::fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|e| e.to_string())?;
    paths.sort_by_key(|p| std::cmp::Reverse(p.file_name()));
    paths
        .into_iter()
        .map(|p| p.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json"))
        .map(|p| {
            let data = std::fs::read(p).map_err(|e| e.to_string())?;
            serde_json::from_slice(&data).map_err(|e| e.to_string())
        })
        .collect()
}
#[tauri::command]
pub fn dream_log_details(
    run: String,
    config: State<'_, ConfigStore>,
) -> Result<Vec<Value>, String> {
    let rows = store::load(&config.get().session_path()).map_err(|e| e.to_string())?;
    Ok(rows.into_iter().filter(|row| row.run == run).map(|row| {
        let members: Vec<_> = row.members.iter().map(|item| json!({"doc":item.doc,"text":item.text})).collect();
        json!({"key":row.key,"members":members,"summary":row.summary,"reason":row.reason,"tokens":row.tokens,"revoked":row.revoked})
    }).collect())
}
