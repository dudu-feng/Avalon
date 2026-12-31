// 压缩编排：调用 LLM 生成普通压缩块，并在块数超限时维护单层阶段记忆。
//
// 底层转录、提示词与结构化解析分别在 compress / prompt / llm 模块，本文件只负责读写时序。
//
// v3 要点：
// - 压缩前按 preserve_recent_rounds 保留最近 N 轮原文，只压缩更早的完整轮次；
// - 普通块先校验，再写 raw、提交主文件、同步向量库；
// - 阶段记忆只由旧阶段记忆 + 被滚出的普通块合并而成，不向量化、不进梦境；
// - 被滚出的普通块归档到 history/{id}/chunks/{n}.json，但向量 doc 永久保留。

use anyhow::Result;
use serde_json::json;

use super::FileSessionStore;
use crate::llm::{CompressResult, CompressThread, RollingResult};
use crate::prompt::{build_compress_prompt, build_rolling_prompt};
use crate::session::compress::{
    build_transcript, format_time_range, message_time_range, parse_time_range,
};
use crate::session::types::{CompressedChunk, MemoryThread, Message, SessionData, SuperChunk};

impl FileSessionStore {
    /// 会话压缩：在受保护的末尾消息之前，按最近 N 轮保留规则压缩旧轮次。
    ///
    /// 返回是否实际写入压缩块；空会话、没有可压缩的旧轮次或摘要为空时返回 false。
    pub(super) async fn compress(&self, protected_tail: usize) -> Result<bool> {
        let mut data = self.read_current()?;
        self.recover_uncommitted_raw(&data.id, data.compress_round)?;
        if data.messages.is_empty() {
            log::debug!(target: "session", "当前会话为空，无需压缩。");
            return Ok(false);
        }

        let cfg = self.config.get();
        let keep_rounds = cfg.session_memory.preserve_recent_rounds;
        let split = split_for_compression(&data.messages, keep_rounds, protected_tail);
        if split == 0 {
            log::warn!(
                target: "session",
                "会话超过压缩阈值：当前 {} 轮，保留最近 {} 轮并保护末尾 {} 条消息后没有可压缩内容。",
                count_rounds(&data.messages),
                keep_rounds,
                protected_tail
            );
            return Ok(false);
        }

        // 1. 只压缩旧轮次 → 干净对话转录（不是存储 JSON）
        let to_compress: Vec<Message> = data.messages[..split].to_vec();
        let retained: Vec<Message> = data.messages[split..].to_vec();
        let transcript = build_transcript(&to_compress);
        let (system, user) = build_compress_prompt(&transcript);

        // 2. 调用 LLM 压缩（动态读最新配置构建 client）
        let model = cfg
            .active_model_config()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("未配置活跃模型（active_model 无效）"))?;
        let client = self.llm.client(model, cfg.llm.clone());
        let result: CompressResult = client.compress(&system, &user).await?;

        // 3. 组装结构化压缩块并规范化
        let round = data
            .compress_round
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("块号溢出"))?;
        let Some(chunk) = generated_chunk(round, &to_compress, result)? else {
            log::warn!(target: "session", "压缩结果为空，保留原消息不落盘。");
            return Ok(false);
        };

        let uses_turns = self.solidify_current_round(&data)?;
        data.compress_round = round;
        data.compressed.push(chunk.clone());

        // 4. 原始块跟随主文件布局，不能凭第一条消息的运行 ID 推断格式。
        if uses_turns {
            self.write_raw_chunk(&data.id, round, &to_compress)?;
        } else {
            self.write_legacy_raw_chunk(&data.id, round, &to_compress)?;
        }
        #[cfg(test)]
        if self
            .interrupt_after_raw
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            anyhow::bail!("测试中断：raw 已发布，current 尚未提交");
        }

        // 5. 保留未压缩的最近轮次和受保护的末尾；锚点失效，等待 provider 重新锚定
        data.messages = retained;
        data.stats.last_input_tokens = 0;
        data.stats.last_output_tokens = 0;
        if let Err(error) = self.write_current(&data) {
            let path = self
                .history_dir()
                .join(&data.id)
                .join("raw")
                .join(format!("{round}.json"));
            // 只移除本次创建且尚未提交的块；失败遗留由下一次受控压缩隔离。
            if let Err(cleanup) = std::fs::remove_file(path) {
                log::warn!(target: "session", "未提交块清理失败: {cleanup}");
            }
            return Err(error);
        }

        // 6. 同步向量库（best-effort）：压缩块此时已落盘，向量写入失败只影响检索，
        //    不能反过来把调用方判成“压缩失败”——否则预检会拿旧上下文继续请求。
        let doc_text = chunk.index_text();
        if !doc_text.is_empty() {
            let doc_id = format!("{}_chunk_{round}", data.id);
            if let Err(e) = self.vector.insert_indexed(
                &doc_id,
                &chunk.embed_text(),
                &doc_text,
                &chunk.keywords,
                chunk.time_range.as_deref().unwrap_or_default(),
            ) {
                log::warn!(target: "session", "压缩块同步向量库失败（不影响压缩结果）: {e:#}");
            }
        }

        log::info!(
            target: "session",
            "当前会话已压缩旧轮次：块 {round}，{} 条消息 → 摘要，保留 {} 条最近消息，现有 {} 个压缩记录",
            to_compress.len(),
            data.messages.len(),
            data.compressed.len()
        );

        // 7. 阶段记忆检查：失败只影响长期记忆，压缩本身已提交，不能向上报错
        if let Err(e) = self.progressive_summarize(&mut data).await {
            log::warn!(target: "session", "阶段记忆更新失败（压缩块已保存）: {e:#}");
        }

        Ok(true)
    }

    /// 阶段记忆：compressed 超 max_chunks 时，把旧阶段记忆 + 最旧块合并成新的阶段记忆。
    ///
    /// 只有一层，不再对摘要反复做二级嵌套。旧普通块归档但向量 doc 保留；
    /// 阶段记忆本身不写向量、不进 BM25、不参与梦境。
    async fn progressive_summarize(&self, data: &mut SessionData) -> Result<()> {
        let max_chunks = self.config.get().session_memory.max_chunks;
        let merge_batch = rolling_merge_count(data.compressed.len(), max_chunks);
        if merge_batch == 0 {
            return Ok(());
        }

        let merged_from = rolling_sources(data, merge_batch)?;
        let old_stage = data.super_compressed.as_ref();
        let old_chunks = &data.compressed[..merge_batch];
        let payload = json!({
            "old_stage": old_stage.map(stage_payload),
            "new_chunks": old_chunks.iter().map(CompressedChunk::to_v3_value).collect::<Result<Vec<_>>>()?,
        });
        let (system, user) = build_rolling_prompt(&payload.to_string());

        let cfg = self.config.get();
        let model = cfg
            .active_model_config()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("未配置活跃模型（active_model 无效）"))?;
        let client = self.llm.client(model, cfg.llm.clone());
        let result = client.roll_stage(&system, &user).await?;
        let merged_stage = merge_stage_chunk(old_stage, old_chunks, result, merged_from);
        let merged_num = merged_stage.chunk.clone();
        let mut raw = merged_stage.to_v3_value()?;

        // 归档旧普通块：写 chunks/{chunk}.json，向量 doc 保留供检索
        self.archive_chunks(&data.id, old_chunks)?;

        // 所有来源块已经安全归档；current 提交失败时仍保留原内存快照。
        let mut next = data.clone();
        next.super_compressed = Some(merged_stage);
        next.compressed.drain(..merge_batch);
        next.stats.last_input_tokens = 0;
        next.stats.last_output_tokens = 0;
        self.write_current(&next)?;
        *data = next;

        // 追溯记录不能覆盖旧版 merged_summary；它不是普通摘要的替代来源。
        let path = self
            .history_dir()
            .join(&data.id)
            .join("raw")
            .join(format!("{merged_num}.json"));
        raw["type"] = json!("stage_memory");
        raw["created_at"] = json!(chrono::Local::now().to_rfc3339());
        if let Ok(file) = std::fs::File::create_new(path) {
            let _ = serde_json::to_writer_pretty(file, &raw);
        }

        log::info!(target: "session",
            "[StageMemory] 旧阶段记忆 + {merge_batch} 个块 → {merged_num}（compressed 剩余 {} 块）",
            data.compressed.len()
        );
        Ok(())
    }

    /// 归档普通块到 history/{id}/chunks/{chunk}.json。
    pub(super) fn archive_chunks(
        &self,
        session_id: &str,
        chunks: &[CompressedChunk],
    ) -> Result<()> {
        let chunk_dir = self.history_dir().join(session_id).join("chunks");
        std::fs::create_dir_all(&chunk_dir)
            .map_err(|e| anyhow::anyhow!("创建 chunks 目录失败: {}: {e}", chunk_dir.display()))?;
        for chunk in chunks {
            let path = chunk_dir.join(format!("{}.json", chunk.chunk));
            // 旧会话在正常聊天中不迁移，避免失败重试时内嵌块与归档块版本冲突。
            let value = if chunk.schema_version >= 3 {
                chunk.to_v3_value()?
            } else {
                serde_json::to_value(chunk)?
            };
            let content = serde_json::to_string_pretty(&value)?;
            if path.try_exists()? {
                let saved: CompressedChunk = serde_json::from_slice(&std::fs::read(&path)?)?;
                anyhow::ensure!(
                    serde_json::to_value(&saved)? == serde_json::to_value(chunk)?,
                    "归档块冲突，原件已保留"
                );
                continue;
            }
            self.write_atomic(&path, content.as_bytes())?;
        }
        Ok(())
    }
}

/// 保留末尾 `protected_tail` 条消息，并按 `keep_rounds` 处理其前面的轮次。
///
/// 一轮从 User 消息开始，到下一个 User 之前的全部 Assistant/Tool 结束。
/// 当旧轮次不足 keep_rounds 时，预算兜底至少压缩最旧的一轮（至少 2 轮时）。
fn split_for_compression(messages: &[Message], keep_rounds: usize, protected_tail: usize) -> usize {
    let messages = &messages[..messages.len().saturating_sub(protected_tail)];
    if keep_rounds == 0 {
        return messages.len();
    }
    let user_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter_map(|(i, m)| matches!(m, Message::User { .. }).then_some(i))
        .collect();
    if user_indices.is_empty() {
        // 没有 User 边界（旧数据 / 仅有工具消息），整体压缩
        return messages.len();
    }
    if user_indices.len() > keep_rounds {
        return user_indices[user_indices.len() - keep_rounds];
    }
    if user_indices.len() >= 2 {
        // 预算兜底：至少压缩最旧一轮，保留当前轮
        return user_indices[1];
    }
    0
}

fn count_rounds(messages: &[Message]) -> usize {
    messages
        .iter()
        .filter(|m| matches!(m, Message::User { .. }))
        .count()
}

fn rolling_merge_count(chunks: usize, max_chunks: usize) -> usize {
    // 0 沿用关闭滚动合并的语义。调低上限时，一次至少合并超出的块。
    if max_chunks == 0 || chunks <= max_chunks {
        return 0;
    }
    (max_chunks / 2).max(chunks - max_chunks)
}

#[cfg(test)]
#[test]
fn rolling_merge_keeps_the_configured_maximum_even_after_lowering_it() {
    assert_eq!(rolling_merge_count(2, 1), 1);
    assert_eq!(rolling_merge_count(9, 2), 7);
    assert_eq!(rolling_merge_count(11, 10), 5);
    assert_eq!(rolling_merge_count(3, 0), 0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::TokenUsage;

    fn user(content: &str) -> Message {
        Message::User {
            time: "2026-11-01-10:00:00".to_string(),
            content: content.to_string(),
            meta: None,
        }
    }

    fn assistant(content: &str) -> Message {
        Message::Assistant {
            time: "2026-11-01-10:00:01".to_string(),
            content: content.to_string(),
            reasoning_content: None,
            tool_calls: None,
            token_usage: TokenUsage::default(),
            model: "test".to_string(),
            origin: None,
        }
    }

    #[test]
    fn split_keeps_recent_rounds() {
        let messages = vec![
            user("u1"),
            assistant("a1"),
            user("u2"),
            assistant("a2"),
            user("u3"),
            assistant("a3"),
        ];
        // 保留最近 2 轮 → 压缩 u1/a1
        assert_eq!(split_for_compression(&messages, 2, 0), 2);
        // 保留最近 1 轮 → 压缩 u1/a1/u2/a2
        assert_eq!(split_for_compression(&messages, 1, 0), 4);
        // 0 表示全部压缩
        assert_eq!(split_for_compression(&messages, 0, 0), 6);
    }

    #[test]
    fn split_applies_round_retention_before_protected_tail() {
        let messages = vec![
            user("u1"),
            assistant("a1"),
            user("u2"),
            assistant("a2"),
            user("active"),
            assistant("active"),
        ];
        assert_eq!(split_for_compression(&messages, 0, 2), 4);
        assert_eq!(split_for_compression(&messages, 1, 2), 2);
        assert_eq!(split_for_compression(&messages, 1, 4), 0);
        assert_eq!(split_for_compression(&messages, 0, messages.len()), 0);
        assert_eq!(split_for_compression(&messages, 0, usize::MAX), 0);
    }

    #[test]
    fn split_falls_back_to_oldest_round_when_not_enough_rounds() {
        let messages = vec![user("u1"), assistant("a1"), user("u2"), assistant("a2")];
        assert_eq!(split_for_compression(&messages, 2, 0), 2);
        let single = vec![user("u1"), assistant("a1")];
        assert_eq!(split_for_compression(&single, 2, 0), 0);
    }

    #[test]
    fn split_handles_messages_without_user_boundary() {
        let messages = vec![assistant("a1"), assistant("a2")];
        assert_eq!(split_for_compression(&messages, 2, 0), 2);
        assert_eq!(split_for_compression(&messages, 2, 1), 1);
    }

    #[test]
    fn count_rounds_counts_user_messages() {
        let messages = vec![user("u1"), assistant("a1"), user("u2")];
        assert_eq!(count_rounds(&messages), 2);
    }
}

/// 只对新生成的块应用预算，超限时跳过整条，不截断条件、否定和错误码。
fn generated_chunk(
    round: usize,
    messages: &[Message],
    result: CompressResult,
) -> Result<Option<CompressedChunk>> {
    fn items(values: Vec<String>) -> impl Iterator<Item = String> {
        values.into_iter().map(|s| s.trim().to_owned()).filter(|s| {
            !s.is_empty() && !matches!(s.as_str(), "无" | "暂无" | "略" | "无内容" | "null" | "N/A")
        })
    }
    let mut summary = items(result.summary).chain(items(result.tool_outcomes));
    let Some(first) = summary.next() else {
        return Ok(None);
    };
    let title = result.title.trim();
    let title: String = (if title.is_empty() {
        first.as_str()
    } else {
        title
    })
    .chars()
    .take(30)
    .collect();
    let mut remaining = 1800usize
        .checked_sub(title.chars().count() + first.chars().count())
        .ok_or_else(|| anyhow::anyhow!("摘要首条超过生成预算，保留原文"))?;
    let mut chunk = CompressedChunk {
        schema_version: 3,
        chunk: round.to_string(),
        title,
        summary: vec![first],
        time_range: message_time_range(messages),
        ..Default::default()
    };
    let mut add = |dest: &mut Vec<String>, item: String| {
        let size = item.chars().count();
        if size <= remaining && !dest.contains(&item) {
            remaining -= size;
            dest.push(item);
        }
    };
    for decision in items(result.decisions) {
        add(&mut chunk.facts, format!("已决定：{decision}"));
    }
    for fact in items(result.facts) {
        add(&mut chunk.facts, fact);
    }
    for task in items(result.open_tasks) {
        add(&mut chunk.open_tasks, task);
    }
    for item in summary {
        add(&mut chunk.summary, item);
    }
    for keyword in items(result.keywords) {
        if chunk.keywords.len() == 12 {
            break;
        }
        add(&mut chunk.keywords, keyword);
    }
    Ok(Some(chunk))
}

/// 核对整个已提交边界，既不能由块名补造来源，也不能将近期窗口计入阶段。
fn rolling_sources(data: &SessionData, batch: usize) -> Result<Vec<String>> {
    anyhow::ensure!(
        batch > 0 && batch <= data.compressed.len(),
        "阶段滚动批次无效"
    );
    let mut sources = Vec::new();
    if let Some(stage) = &data.super_compressed {
        stage.validate_sources()?;
        sources.clone_from(&stage.merged_from_chunks);
    }
    let previous = sources.len();
    anyhow::ensure!(
        previous + data.compressed.len() == data.compress_round,
        "阶段来源与已提交块数不符"
    );
    for (i, chunk) in data.compressed.iter().enumerate() {
        anyhow::ensure!(
            chunk.chunk == (previous + i + 1).to_string() && chunk.merged_from_chunks.is_empty(),
            "普通块来源不连续或含旧合并来源"
        );
        if i < batch {
            sources.push(chunk.chunk.clone());
        }
    }
    Ok(sources)
}

/// 旧阶段仍将标题和关键词送入更新，v3 不再生成、累积这些字段。
fn stage_payload(stage: &SuperChunk) -> serde_json::Value {
    let mut payload = json!({
        "chunk": stage.chunk,
        "overview": stage.overview,
        "durable_facts": stage.durable_facts,
        "threads": stage.threads,
        "time_range": stage.time_range,
    });
    if !stage.title.trim().is_empty() {
        payload["title"] = json!(stage.title);
    }
    if !stage.keywords.is_empty() {
        payload["keywords"] = json!(stage.keywords);
    }
    payload
}

/// 模型必须明确给出三个数组；空事实、空线索即代表已撤销或已结束。
fn merge_stage_chunk(
    old: Option<&SuperChunk>,
    chunks: &[CompressedChunk],
    result: RollingResult,
    sources: Vec<String>,
) -> SuperChunk {
    let dates = old
        .into_iter()
        .map(|s| s.time_range.as_deref())
        .chain(chunks.iter().map(|c| c.time_range.as_deref()));
    SuperChunk {
        schema_version: 3,
        chunk: format!("merged_1_{}", sources.len()),
        merged_from_chunks: sources,
        overview: result.overview,
        durable_facts: result.durable_facts,
        threads: result
            .threads
            .into_iter()
            .map(|CompressThread { topic, state }| MemoryThread { topic, state })
            .collect(),
        time_range: combine_time_ranges(dates),
        ..Default::default()
    }
}

/// 一项缺失或无效就不能断言知道整个阶段的覆盖范围。
pub(super) fn combine_time_ranges<'a>(
    mut ranges: impl Iterator<Item = Option<&'a str>>,
) -> Option<String> {
    let (mut start, mut end) = parse_time_range(ranges.next()??)?;
    for range in ranges {
        let (a, b) = parse_time_range(range?)?;
        start = start.min(a);
        end = end.max(b);
    }
    Some(format_time_range(start, end))
}

#[cfg(test)]
mod stage_tests {
    use super::*;

    #[test]
    fn generated_content_has_one_budget_and_ignores_model_metadata() {
        let result = CompressResult {
            title: "标题".repeat(25),
            summary: vec!["事件".into(), "过长".repeat(1000), "成功".into()],
            decisions: vec!["不自动发布".into()],
            tool_outcomes: vec!["E427".into()],
            keywords: (0..20).map(|n| format!("file_{n}.md")).collect(),
            time_range: Some("2000-01-01".into()),
            ..Default::default()
        };
        let chunk = generated_chunk(3, &[], result).unwrap().unwrap();
        assert_eq!(chunk.title.chars().count(), 30);
        assert_eq!(chunk.summary, ["事件", "成功", "E427"]);
        assert_eq!(chunk.keywords.len(), 12);
        assert_eq!(chunk.facts, ["已决定：不自动发布"]);
        assert!(chunk.time_range.is_none());
        assert!(chunk.source_message_ids.is_empty() && chunk.token_count.is_none());
        assert!(generated_chunk(3, &[], CompressResult::default())
            .unwrap()
            .is_none());
    }

    fn chunk(n: &str, summary: &str, fact: &str) -> CompressedChunk {
        CompressedChunk {
            schema_version: 2,
            chunk: n.to_string(),
            title: format!("块{n}"),
            summary: vec![summary.to_string()],
            facts: vec![fact.to_string()],
            open_tasks: vec![format!("继续{n}")],
            time_range: Some(format!("2026-11-0{n}")),
            token_count: Some(100),
            ..Default::default()
        }
    }

    #[test]
    fn stage_rolls_only_verified_prefix_and_does_not_revive_closed_threads() {
        let mut data = SessionData::empty();
        data.compress_round = 3;
        data.compressed = vec![
            chunk("1", "开始", "原决定"),
            chunk("2", "完成", "撤销"),
            chunk("3", "近期", "近期事实"),
        ];
        let first = RollingResult::parse(
            &json!({
                "overview":["开始"],"durable_facts":["原决定"],
                "threads":[{"topic":"事项","state":"待办"}]
            })
            .to_string(),
        )
        .unwrap();
        let sources = rolling_sources(&data, 1).unwrap();
        let old = merge_stage_chunk(None, &data.compressed[..1], first, sources);
        assert_eq!(old.threads[0].state, "待办");
        assert_eq!(old.chunk, "merged_1_1");
        data.super_compressed = Some(old);
        data.compressed.remove(0);
        let second = RollingResult::parse(
            &json!({
                "overview":["已完成，原决定撤销"],"durable_facts":[],"threads":[]
            })
            .to_string(),
        )
        .unwrap();
        let merged = merge_stage_chunk(
            data.super_compressed.as_ref(),
            &data.compressed[..1],
            second,
            rolling_sources(&data, 1).unwrap(),
        );
        assert_eq!(merged.merged_from_chunks, ["1", "2"]);
        assert_eq!(
            merged.time_range.as_deref(),
            Some("2026-11-01 ~ 2026-11-02")
        );
        assert!(merged.threads.is_empty() && merged.durable_facts.is_empty());
        assert_eq!(merged.to_v3_value().unwrap().as_object().unwrap().len(), 5);
        assert!(stage_payload(&merged).get("title").is_none());
        assert!(stage_payload(&merged).get("keywords").is_none());
        data.compressed[1].chunk = "2".into();
        assert!(rolling_sources(&data, 1).is_err());
        data.compressed[1].chunk = "3".into();
        data.super_compressed
            .as_mut()
            .unwrap()
            .merged_from_chunks
            .clear();
        assert!(rolling_sources(&data, 1).is_err());
    }

    #[test]
    fn stage_rejects_incomplete_responses_instead_of_restoring_old_state() {
        for bad in [
            json!({"overview":["总览"], "threads":[]}),
            json!({"overview":["总览"], "durable_facts":[]}),
            json!({"overview":[], "durable_facts":[], "threads":[]}),
            json!({"overview":[" "], "durable_facts":[], "threads":[]}),
            json!({"overview":["总览"], "durable_facts":null, "threads":[]}),
            json!({"overview":["总览"], "durable_facts":[], "threads":[{"topic":"t"}]}),
            json!({"overview":["总览"], "durable_facts":[], "threads":[["t", "s"]]}),
            json!({"overview":["总览"], "durable_facts":[], "threads":[{"topic":" ", "state":"s"}]}),
        ] {
            assert!(RollingResult::parse(&bad.to_string()).is_err(), "{bad}");
        }
        assert!(RollingResult::parse("纯文本不能覆盖阶段").is_err());
    }

    #[test]
    fn time_ranges_require_every_source_and_use_earliest_and_latest() {
        let ranges = [Some("2026-11-03"), Some("2026-10-31 ~ 2026-11-02")];
        assert_eq!(
            combine_time_ranges(ranges.into_iter()).as_deref(),
            Some("2026-10-31 ~ 2026-11-03")
        );
        for invalid in [None, Some("2026-02-29"), Some("2026-11-05 ~ 2026-11-04")] {
            assert!(combine_time_ranges([Some("2026-11-05"), invalid].into_iter()).is_none());
        }
    }
}
