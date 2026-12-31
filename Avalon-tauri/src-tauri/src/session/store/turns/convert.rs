//! 从运行时视图按用户输入分轮。旧格式的推断和字段清理仅供显式维护调用。
use super::*;

fn check_fields(value: &Value, allowed: &str) -> Result<()> {
    for key in value.as_object().context("期望对象")?.keys() {
        ensure!(
            allowed.split_ascii_whitespace().any(|k| k == key),
            "存在未识别字段 {key}，已保留原件"
        );
    }
    Ok(())
}

pub(in crate::session::store) fn check_chunk_fields(c: &Value) -> Result<()> {
    check_fields(c,"schema_version chunk title summary keywords merged_from_chunks facts decisions open_tasks tool_outcomes source_message_ids time_range token_count")
}

fn nonempty(s: &Option<String>) -> Option<String> {
    s.clone().filter(|v| !v.trim().is_empty())
}

fn input(origin: &MessageOrigin, legacy: bool) -> Result<Option<Input>> {
    let mut input = Input::default();
    if origin.source.channel_prefix().is_some() {
        input.message_id = nonempty(&origin.message_id);
    }
    if origin.source == MessageSource::Qq {
        input.msg_idx = origin
            .extra
            .get("msg_idx")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
    if let Some(v) = origin.extra.get("attachments").filter(|v| !v.is_null()) {
        for item in v.as_array().context("用户附件不是数组")? {
            check_fields(item,"path name mime size sha256 width height original_name kind observation caption ocr_text labels observation_model observed_at")?;
            let path = item["path"].as_str().context("附件没有可核实的路径")?;
            validate_path(path)?;
            let mut notes = Vec::new();
            for (key, label) in [
                ("observation", ""),
                ("caption", "说明："),
                ("ocr_text", "OCR："),
                ("labels", "标签："),
                ("observation_model", "观察模型："),
                ("observed_at", "观察时间："),
            ] {
                if !legacy && matches!(key, "observation_model" | "observed_at") {
                    continue;
                }
                let text = match &item[key] {
                    Value::Null => continue,
                    Value::String(s) => s.clone(),
                    Value::Array(a) if key == "labels" => a
                        .iter()
                        .map(|x| x.as_str().context("无效标签"))
                        .collect::<Result<Vec<_>>>()?
                        .join("、"),
                    _ => bail!("附件观察字段无效：{key}"),
                };
                if !text.trim().is_empty() && !notes.contains(&text) {
                    notes.push(format!("{label}{text}"));
                }
            }
            input.attachments.push(Attachment {
                path: path.to_owned(),
                observation: (!notes.is_empty()).then(|| notes.join("\n")),
            });
        }
    }
    if let Some(paths) = origin.extra.get("input_paths") {
        for item in paths.as_array().context("输入路径无效")? {
            let path = item.as_str().context("输入路径无效")?;
            validate_path(path)?;
            if !input.attachments.iter().any(|a| a.path == path) {
                input.attachments.push(Attachment {
                    path: path.to_owned(),
                    observation: None,
                });
            }
        }
    } else if origin
        .extra
        .get("delivery_files")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        bail!("旧交付候选缺少可核实的输入路径");
    }
    Ok(
        (input.message_id.is_some() || input.msg_idx.is_some() || !input.attachments.is_empty())
            .then_some(input),
    )
}

fn output(origin: &MessageOrigin) -> Result<Option<Output>> {
    let Some(value) = origin.extra.get("desktop_delivery") else {
        return Ok(None);
    };
    check_fields(value, "message_id attachments")?;
    let mut delivery = value.clone();
    for item in delivery["attachments"]
        .as_array_mut()
        .context("交付附件不是数组")?
    {
        let obj = item.as_object_mut().context("交付附件无效")?;
        obj.remove("mime");
        obj.remove("kind");
        if obj
            .get("caption")
            .and_then(Value::as_str)
            .is_some_and(str::is_empty)
        {
            obj.remove("caption");
        }
    }
    if let Some(at) = origin.extra.get("channel_delivery_at") {
        delivery["channel_delivery_at"] = at.clone();
    }
    let delivery: Delivery = serde_json::from_value(delivery)?;
    delivery.validate(origin)?;
    Ok(Some(Output { delivery }))
}

fn sender(origin: &MessageOrigin) -> Result<Option<String>> {
    let Some(prefix) = origin.source.channel_prefix() else {
        return Ok(None);
    };
    let mut selected = None;
    for id in [
        origin.sender_id.as_deref(),
        origin.extra.get("sender").and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    {
        let raw =
            crate::channel::contact::raw_sender_id(prefix, id).context("渠道发送者前缀冲突")?;
        ensure!(selected.is_none_or(|x| x == raw), "渠道发送者不一致");
        selected = Some(raw);
    }
    Ok(selected.map(str::to_owned))
}

fn owner(origin: &MessageOrigin) -> Option<bool> {
    match origin.trust {
        TrustLevel::Owner => Some(true),
        TrustLevel::Known | TrustLevel::External => Some(false),
        TrustLevel::Unknown => None,
    }
}

fn pack_one(batch: &[Message], historical_id: Option<String>) -> Result<Turn> {
    let Message::User {
        time,
        content,
        meta: Some(user),
    } = &batch[0]
    else {
        bail!("缺少可验证的用户输入来源")
    };
    let channel = user.source.channel_prefix().is_some();
    let unverified = user.source == MessageSource::Desktop && user.trust == TrustLevel::Unknown;
    ensure!(
        channel || unverified || user.trust == TrustLevel::Owner,
        "不能将未知来源转换为主人"
    );
    let legacy = historical_id.is_some();
    // 部分旧文件只有响应或工具记录带运行 ID，其余记录仍须逐条核对一致性。
    let existing = nonempty(&user.run_id).or_else(|| {
        if !legacy {
            return None;
        }
        batch.iter().find_map(|m| match m {
            Message::Assistant {
                origin: Some(o), ..
            }
            | Message::Tool {
                origin: Some(o), ..
            } => nonempty(&o.run_id),
            _ => None,
        })
    });
    let mut turn = Turn {
        turn_id: existing.or(historical_id).context("缺少轮次 ID")?,
        source: user.source,
        unverified,
        bot_id: user.bot_id.clone(),
        model: None,
        status: None,
        error: None,
        chat_id: channel.then(|| nonempty(&user.chat_id)).flatten(),
        chat_type: channel.then(|| nonempty(&user.chat_type)).flatten(),
        sender_id: sender(user)?,
        is_owner: channel.then(|| owner(user)).flatten(),
        task_id: (user.source == MessageSource::Task)
            .then(|| nonempty(&user.task_id))
            .flatten(),
        messages: vec![Entry::User {
            time: time.clone(),
            content: content.clone(),
            meta: input(user, legacy)?,
        }],
    };
    turn.origin()?;
    let mut pending = HashMap::new();
    let mut ids = HashSet::new();
    for (i, m) in batch.iter().enumerate().skip(1) {
        let saved = match m {
            Message::User { .. } => unreachable!(),
            Message::Tool { origin, .. } | Message::Assistant { origin, .. } => origin.as_ref(),
        };
        if let Some(o) = saved {
            // 仅报告冲突字段和轮内位置，避免把身份、运行 ID 或消息正文写入错误。
            for (field, matches) in [
                ("source", o.source == user.source),
                ("bot_id", o.bot_id == user.bot_id),
                ("trust", owner(o) == owner(user)),
                ("chat_id", o.chat_id == user.chat_id),
                ("chat_type", o.chat_type == user.chat_type),
                ("sender_id", sender(o)? == turn.sender_id),
                ("task_id", o.task_id == user.task_id),
                (
                    "message_id",
                    !channel || o.message_id.is_none() || o.message_id == user.message_id,
                ),
                (
                    "run_id",
                    o.run_id.as_ref().is_none_or(|id| id == &turn.turn_id),
                ),
            ] {
                ensure!(matches, "轮内第 {} 条消息的 {field} 不一致", i + 1);
            }
            if let Some(status) = o.extra.get("run_status") {
                ensure!(i + 1 == batch.len(), "轮次终态之后仍有消息");
                turn.status = Some(serde_json::from_value(status.clone())?);
                if let Some(error) = o.run_error() {
                    turn.error = Some(error.to_owned());
                }
            }
        } else {
            ensure!(
                matches!(m, Message::Assistant { .. }),
                "缺少工具结果来源，不能补授回读权限"
            );
        }
        let entry = match m {
            Message::User { .. } => unreachable!(),
            Message::Assistant {
                time,
                content,
                reasoning_content,
                tool_calls,
                token_usage,
                model,
                ..
            } => {
                ensure!(pending.is_empty(), "工具调用缺少结果");
                if !model.is_empty() {
                    ensure!(
                        turn.model.as_ref().is_none_or(|old| old == model),
                        "轮内主模型不一致"
                    );
                    turn.model = Some(model.clone());
                }
                let calls = tool_calls.as_deref().unwrap_or_default();
                for call in calls {
                    ensure!(
                        !call.id.trim().is_empty()
                            && !call.name.trim().is_empty()
                            && !call.arguments.is_null()
                            && ids.insert(&call.id),
                        "工具调用 ID、名称或参数无效"
                    );
                    pending.insert(call.id.as_str(), call);
                }
                let meta = saved.map(output).transpose()?.flatten();
                let reasoning_content = nonempty(reasoning_content);
                let token_usage = token_usage.for_history();
                if matches!(turn.status, Some(End::Stopped | End::Failed))
                    && content.is_empty()
                    && reasoning_content.is_none()
                    && token_usage.is_none()
                    && meta.is_none()
                    && calls.is_empty()
                    && model.is_empty()
                {
                    continue;
                }
                let mut tool_calls = calls.to_vec();
                if legacy {
                    for call in &mut tool_calls {
                        call.arguments = visible_tool_arguments(&call.name, &call.arguments);
                    }
                }
                Entry::Assistant {
                    time: time.clone(),
                    content: content.clone(),
                    reasoning_content,
                    tool_calls,
                    token_usage,
                    meta,
                }
            }
            Message::Tool {
                time,
                content,
                tool_call_id,
                name,
                arguments,
                success,
                status,
                artifact,
                model_projection,
                ..
            } => {
                let call = pending
                    .remove(tool_call_id.as_str())
                    .context("孤立或重复工具结果")?;
                ensure!(
                    call.name == *name && (arguments.is_null() || call.arguments == *arguments),
                    "工具调用与结果不一致"
                );
                let status = status.unwrap_or(if *success {
                    ToolExecutionStatus::Success
                } else {
                    ToolExecutionStatus::Failed
                });
                ensure!(
                    (status == ToolExecutionStatus::Success) == *success,
                    "工具执行状态冲突"
                );
                let projection = nonempty(model_projection)
                    .filter(|p| p != content && artifact.is_some() && *success);
                Entry::Tool {
                    time: time.clone(),
                    content: content.clone(),
                    tool_call_id: tool_call_id.clone(),
                    status,
                    artifact: artifact.clone(),
                    model_projection: projection,
                }
            }
        };
        turn.messages.push(entry);
    }
    ensure!(pending.is_empty(), "工具调用缺少结果");
    Ok(turn)
}

pub(super) fn pack(messages: &[Message], history: Option<&str>) -> Result<Vec<Turn>> {
    let mut turns = Vec::new();
    let mut ids = HashSet::new();
    let mut remaining = messages;
    while !remaining.is_empty() {
        let n = remaining
            .iter()
            .skip(1)
            .take_while(|m| !matches!(m, Message::User { .. }))
            .count()
            + 1;
        let (batch, tail) = remaining.split_at(n);
        let index = turns.len() + 1;
        let turn = pack_one(batch, history.map(|h| format!("history_{h}_{index}")))
            .with_context(|| format!("第 {index} 轮无法存档"))?;
        ensure!(ids.insert(turn.turn_id.clone()), "轮次 ID 重复");
        turns.push(turn);
        remaining = tail;
    }
    Ok(turns)
}

// 旧版读写可能给附件输入补上 desktop/owner，但同轮工具仍无来源。
// 只要用户或工具缺乏来源证据，就不能把整轮按主人存档。
fn upgrade_history(mut value: Value, id: &str, part: &str) -> Result<Value> {
    if id.strip_prefix("app_").is_some_and(|ts| {
        ts.len() == 19 && chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%d-%H_%M_%S").is_ok()
    }) {
        let records = value.as_array_mut().context("旧消息不是数组")?;
        for group in records.chunk_by_mut(|_, next| next["role"] != "user") {
            let mut inferred = false;
            for m in group.iter_mut() {
                let key = match m["role"].as_str() {
                    Some("user") if m["meta"].is_null() || attachments_only(&m["meta"]) => "meta",
                    Some("tool") if m["origin"].is_null() => "origin",
                    _ => continue,
                };
                inferred = true;
                m[key]["source"] = json!("desktop");
                m[key]["trust"] = json!("unknown");
            }
            if inferred {
                for m in group {
                    let key = if m["role"] == "user" {
                        "meta"
                    } else {
                        "origin"
                    };
                    let Some(o) = m.get_mut(key).filter(|o| o.is_object()) else {
                        continue;
                    };
                    // 不覆盖非法字段或其他来源，后续仍须核对每条消息的身份、运行标识和工具配对。
                    if matches!(o["source"].as_str(), Some("desktop" | "app"))
                        && (o.get("trust").is_none() || o["trust"] == "owner")
                    {
                        o["trust"] = json!("unknown");
                    }
                }
            }
        }
    }
    upgrade_messages(value, &format!("{id}_{part}"))
}

fn attachments_only(meta: &Value) -> bool {
    meta.as_object()
        .is_some_and(|obj| obj.len() == 1 && meta["attachments"].is_array())
}

pub(super) fn upgrade_messages(value: Value, location: &str) -> Result<Value> {
    let records = value.as_array().context("旧消息不是数组")?;
    for m in records {
        let key = match m["role"].as_str() {
            Some("user") => {
                check_fields(m, "role time content meta")?;
                "meta"
            }
            Some("assistant") => {
                for call in m["tool_calls"].as_array().into_iter().flatten() {
                    check_fields(call, "id name arguments")?;
                }
                if let Some(usage) = m.get("token_usage") {
                    check_fields(usage, "input_tokens output_tokens total_tokens cached_tokens reasoning_tokens cache_usage")?;
                }
                check_fields(
                    m,
                    "role time content reasoning_content tool_calls token_usage model origin",
                )?;
                "origin"
            }
            Some("tool") => {
                if let Some(reference) = m.get("artifact").filter(|r| !r.is_null()) {
                    check_fields(reference, "id bytes chars")?;
                }
                check_fields(m,"role time content tool_call_id name arguments success status artifact model_projection origin")?;
                "origin"
            }
            _ => bail!("原始记录混合新旧结构或角色无效"),
        };
        if let Some(o) = m.get(key).filter(|o| !o.is_null()) {
            ensure!(
                super::super::recall::identifiable_source(o),
                "旧消息来源不可验证"
            );
            check_fields(o,"source trust run_id bot_id sender sender_id sender_name chat_id chat_type task_id task_name message_id msg_idx content_type attachments delivery_files input_paths desktop_delivery channel_delivery_at run_status run_error")?;
        } else {
            ensure!(m["role"] == "assistant", "旧输入或工具结果缺少来源");
        }
    }
    let messages: Vec<Message> = serde_json::from_value(value)?;
    Ok(serde_json::to_value(pack(&messages, Some(location))?)?)
}

pub(in crate::session::store) fn upgrade_raw(
    value: &Value,
    id: &str,
    chunk: usize,
) -> Result<Value> {
    let messages = if value.is_object() {
        ensure!(
            value["kind"] == "messages"
                && value["session_id"] == id
                && value["chunk"].as_str() == Some(chunk.to_string().as_str()),
            "原始块归属不符"
        );
        check_fields(
            value,
            "kind session_id chunk created_at messages artifact_ids",
        )?;
        if let Some(refs) = value.get("artifact_ids") {
            for item in refs.as_array().context("工具引用清单无效")? {
                ensure!(
                    item.is_string()
                        && value["messages"].as_array().is_some_and(|list| list
                            .iter()
                            .any(|m| m["role"] == "tool" && m["artifact"]["id"] == *item)),
                    "工具引用清单有孤立记录"
                );
            }
        }
        &value["messages"]
    } else {
        value
    };
    ensure!(
        messages.as_array().is_some_and(|a| !a.is_empty()),
        "原始块为空或类型错误"
    );
    if value.is_array() && messages[0].get("turn_id").is_some() {
        expand(serde_json::from_value(messages.clone())?)?;
        return Ok(messages.clone());
    }
    upgrade_history(messages.clone(), id, &chunk.to_string())
}

pub(in crate::session::store) fn upgrade_session(value: &Value) -> Result<Value> {
    let data = decode_session(value.clone())?;
    let mut out = value.clone();
    let obj = out.as_object_mut().context("会话不是对象")?;
    if let Some(messages) = obj.remove("messages") {
        obj.insert("turns".into(), upgrade_history(messages, &data.id, "tail")?);
    }
    for c in value["compressed"].as_array().into_iter().flatten() {
        check_chunk_fields(c)?;
    }
    let stage = &value["super_compressed"];
    // 直接从原件迁移。兼容展示的 from_legacy 会裁剪长文本，不能用作维护输入。
    let stage = match stage {
        Value::Null => None,
        Value::Array(items) if items.is_empty() => None,
        Value::Object(fields) if fields.is_empty() => None,
        Value::Object(_) if stage_value_is_legacy(stage) => {
            check_chunk_fields(stage)?;
            let old: CompressedChunk = serde_json::from_value(stage.clone())?;
            let mut overview = old.summary;
            overview.extend(old.tool_outcomes);
            let mut durable_facts = old.facts;
            durable_facts.extend(old.decisions.into_iter().map(|d| format!("已决定：{d}")));
            let threads = old
                .open_tasks
                .into_iter()
                .map(|topic| MemoryThread {
                    topic,
                    state: "待办".into(),
                })
                .collect();
            Some(SuperChunk {
                chunk: old.chunk,
                title: old.title,
                overview,
                durable_facts,
                threads,
                keywords: old.keywords,
                merged_from_chunks: old.merged_from_chunks,
                source_message_ids: old.source_message_ids,
                time_range: old.time_range,
                ..Default::default()
            })
        }
        Value::Object(_) => {
            check_fields(stage,"schema_version chunk title overview durable_facts threads keywords merged_from_chunks source_message_ids time_range token_count generation")?;
            for thread in stage["threads"].as_array().into_iter().flatten() {
                check_fields(thread, "topic state")?;
            }
            Some(serde_json::from_value(stage.clone())?)
        }
        _ => bail!("旧阶段数组需先核实内容"),
    };
    let chunks = data
        .compressed
        .iter()
        .enumerate()
        .map(|(i, chunk)| {
            chunk
                .to_v3_value()
                .with_context(|| format!("第 {} 个内嵌普通块", i + 1))
        })
        .collect::<Result<Vec<_>>>()?;
    obj.insert("compressed".into(), Value::Array(chunks));
    obj.insert(
        "super_compressed".into(),
        serde_json::to_value(
            stage
                .as_ref()
                .map(SuperChunk::to_v3_value)
                .transpose()
                .context("阶段摘要")?,
        )?,
    );
    obj.entry("compress_round")
        .or_insert(json!(data.compress_round));
    obj.entry("title").or_insert(json!(data.title));
    if let Some(stats) = value.get("stats") {
        check_fields(
            stats,
            "last_input_tokens last_output_tokens last_model last_request_at",
        )?;
    }
    let mut stats = data.stats;
    if &out != value || stats.last_model.is_empty() || stats.last_input_tokens == 0 {
        stats.last_input_tokens = 0;
        stats.last_output_tokens = 0;
    }
    out["stats"] = json!(stats);
    decode_session(out.clone())?;
    Ok(out)
}
