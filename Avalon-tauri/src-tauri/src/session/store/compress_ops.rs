// 压缩编排：调用 LLM 生成普通压缩块，并在块数超限时维护单层阶段记忆。
//
// 底层转录、提示词与结构化解析分别在 compress / prompt / llm 模块，本文件只负责读写时序。
//
// v2 要点：
// - 压缩前按 preserve_recent_rounds 保留最近 N 轮原文，只压缩更早的完整轮次；
// - 普通块先 normalize，再写 raw、写 chunks 归档、写向量库；
// - 阶段记忆只由旧阶段记忆 + 被滚出的普通块合并而成，不向量化、不进梦境；
// - 被滚出的普通块归档到 history/{id}/chunks/{n}.json，但向量 doc 永久保留。

use anyhow::Result;
use serde_json::json;

use super::{dedup_keep_order, extract_chunk_nums, FileSessionStore};
use crate::llm::{CompressResult, CompressThread};
use crate::prompt::{build_compress_prompt, build_rolling_prompt};
use crate::session::compress::{build_transcript, message_time_range};
use crate::session::context::estimate_text_tokens;
use crate::session::types::{
    CompressedChunk, MemoryThread, Message, SessionData, SuperChunk,
};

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
        let round = data.compress_round + 1;
        let mut chunk = CompressedChunk {
            schema_version: 2,
            chunk: round.to_string(),
            title: result.title,
            summary: result.summary,
            keywords: result.keywords,
            merged_from_chunks: Vec::new(),
            facts: result.facts,
            decisions: result.decisions,
            open_tasks: result.open_tasks,
            tool_outcomes: result.tool_outcomes,
            source_message_ids: vec![format!("#1..#{}", to_compress.len())],
            time_range: message_time_range(&to_compress).or(result.time_range),
            token_count: Some(estimate_text_tokens(&transcript)),
        };
        chunk.normalize();

        // 空结果不能清空原消息，否则会话内容会静默丢失
        if chunk.is_empty() {
            log::warn!(target: "session", "压缩结果为空，保留原消息不落盘。");
            return Ok(false);
        }

        self.solidify_current_round(&data)?;
        data.compress_round = round;
        data.compressed.push(chunk.clone());

        // 4. 写 raw（全部被压缩消息，带元信息）
        self.write_raw_chunk(&data.id, round, &to_compress)?;
        #[cfg(test)]
        if self.interrupt_after_raw.swap(false, std::sync::atomic::Ordering::Relaxed) {
            anyhow::bail!("测试中断：raw 已发布，current 尚未提交");
        }

        // 5. 保留未压缩的最近轮次和受保护的末尾；锚点失效，等待 provider 重新锚定
        data.messages = retained;
        data.stats.last_input_tokens = 0;
        data.stats.last_output_tokens = 0;
        if let Err(error) = self.write_current(&data) {
            let path = self.history_dir().join(&data.id).join("raw").join(format!("{round}.json"));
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
            let timestamp = self.doc_timestamp(&data.id);
            if let Err(e) = self.vector.insert_indexed(
                &doc_id,
                &chunk.embed_text(),
                &doc_text,
                &chunk.keywords,
                &timestamp,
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

        let old_stage = data.super_compressed.clone();
        let old_chunks: Vec<CompressedChunk> = data.compressed[..merge_batch].to_vec();
        let recent_chunks: Vec<CompressedChunk> = data.compressed[merge_batch..].to_vec();

        let payload = json!({
            "old_stage": old_stage.as_ref().map(stage_payload),
            "new_chunks": old_chunks.iter().map(chunk_payload).collect::<Vec<_>>(),
        });
        let (system, user) = build_rolling_prompt(&payload.to_string());

        let cfg = self.config.get();
        let model = cfg
            .active_model_config()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("未配置活跃模型（active_model 无效）"))?;
        let client = self.llm.client(model, cfg.llm.clone());
        let merged_result: CompressResult = match client.compress(&system, &user).await {
            Ok(r) => r,
            Err(e) => {
                log::warn!(target: "session", "阶段记忆调用失败: {e}");
                return Ok(());
            }
        };

        // 来源块：旧阶段记忆覆盖的块 + 本次合并的块
        let mut merged_from: Vec<String> = Vec::new();
        if let Some(stage) = &old_stage {
            if stage.merged_from_chunks.is_empty() {
                merged_from.push(stage.chunk.clone());
            } else {
                merged_from.extend(stage.merged_from_chunks.iter().cloned());
            }
        }
        merged_from.extend(old_chunks.iter().map(|c| c.chunk.clone()));
        dedup_keep_order(&mut merged_from);

        // 覆盖范围包含旧阶段记忆代表的更早块，避免编号只显示本次合并的尾部
        let nums: Vec<u64> = merged_from
            .iter()
            .flat_map(|c| extract_chunk_nums(c))
            .collect();
        let start = nums.iter().min().copied().unwrap_or(1);
        let end = nums.iter().max().copied().unwrap_or(merge_batch as u64);
        let merged_num = format!("merged_{start}_{end}");

        let merged_stage = merge_stage_chunk(
            merged_num.clone(),
            old_stage.as_ref(),
            &old_chunks,
            merged_result,
            merged_from,
        );
        if merged_stage.is_empty() {
            log::warn!(target: "session", "阶段记忆结果为空，保留原压缩块不更新。");
            return Ok(());
        }

        // 归档旧普通块：写 chunks/{chunk}.json，向量 doc 保留供检索
        self.archive_chunks(&data.id, &old_chunks)?;

        // 所有来源块已经安全归档；current 提交失败时仍保留原内存快照。
        let mut next = data.clone();
        next.super_compressed = Some(merged_stage.clone());
        next.compressed = recent_chunks;
        self.write_current(&next)?;
        *data = next;

        // 写 raw（stage_memory）：保存本次滚动输入与输出，便于追溯
        let raw_dir = self.history_dir().join(&data.id).join("raw");
        if std::fs::create_dir_all(&raw_dir).is_ok() {
            let raw = json!({
                "type": "stage_memory",
                "created_at": chrono::Local::now().to_rfc3339(),
                "merged_from_chunks": merged_stage.merged_from_chunks,
                "title": merged_stage.title,
                "overview": merged_stage.overview,
                "durable_facts": merged_stage.durable_facts,
                "threads": merged_stage.threads,
                "keywords": merged_stage.keywords,
                "time_range": merged_stage.time_range,
            });
            if let Ok(content) = serde_json::to_string_pretty(&raw) {
                let _ = std::fs::write(raw_dir.join(format!("{merged_num}.json")), content);
            }
        }

        log::info!(target: "session",
            "[StageMemory] 旧阶段记忆 + {} 个块 → {merged_num}（覆盖 {start}~{end}，compressed 剩余 {} 块）",
            old_chunks.len(),
            data.compressed.len()
        );
        Ok(())
    }

    /// 归档普通块到 history/{id}/chunks/{chunk}.json。
    pub(super) fn archive_chunks(&self, session_id: &str, chunks: &[CompressedChunk]) -> Result<()> {
        let chunk_dir = self.history_dir().join(session_id).join("chunks");
        std::fs::create_dir_all(&chunk_dir)
            .map_err(|e| anyhow::anyhow!("创建 chunks 目录失败: {}: {e}", chunk_dir.display()))?;
        for chunk in chunks {
            let path = chunk_dir.join(format!("{}.json", chunk.chunk));
            let content = serde_json::to_string_pretty(chunk)
                .map_err(|e| anyhow::anyhow!("序列化归档块失败: {e}"))?;
            if path.try_exists()? {
                let saved: CompressedChunk = serde_json::from_slice(&std::fs::read(&path)?)?;
                anyhow::ensure!(serde_json::to_value(&saved)? == serde_json::to_value(chunk)?, "归档块冲突，原件已保留");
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

/// 普通压缩块 → 阶段记忆提示词的结构化载荷
fn chunk_payload(chunk: &CompressedChunk) -> serde_json::Value {
    json!({
        "chunk": chunk.chunk,
        "title": chunk.effective_title(),
        "summary": chunk.summary,
        "keywords": chunk.keywords,
        "facts": chunk.facts,
        "decisions": chunk.decisions,
        "open_tasks": chunk.open_tasks,
        "tool_outcomes": chunk.tool_outcomes,
        "time_range": chunk.time_range,
    })
}

/// 旧阶段记忆 → 提示词载荷
fn stage_payload(stage: &SuperChunk) -> serde_json::Value {
    json!({
        "chunk": stage.chunk,
        "title": stage.title,
        "overview": stage.overview,
        "durable_facts": stage.durable_facts,
        "threads": stage.threads,
        "keywords": stage.keywords,
        "time_range": stage.time_range,
    })
}

/// 组装阶段记忆：模型输出优先，缺项时回退到旧阶段记忆 + 被合并块的字段拼接。
fn merge_stage_chunk(
    chunk: String,
    old_stage: Option<&SuperChunk>,
    old_chunks: &[CompressedChunk],
    result: CompressResult,
    merged_from: Vec<String>,
) -> SuperChunk {
    let fallback_overview = || -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Some(stage) = old_stage {
            out.extend(stage.overview.iter().cloned());
        }
        for c in old_chunks {
            for item in &c.summary {
                out.push(item.clone());
            }
        }
        dedup_keep_order(&mut out);
        out.truncate(4);
        out
    };
    let fallback_facts = || -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Some(stage) = old_stage {
            out.extend(stage.durable_facts.iter().cloned());
        }
        for c in old_chunks {
            out.extend(c.facts.iter().cloned());
            out.extend(c.decisions.iter().cloned());
        }
        dedup_keep_order(&mut out);
        out.truncate(10);
        out
    };
    let fallback_threads = || -> Vec<MemoryThread> {
        let mut out: Vec<MemoryThread> = Vec::new();
        if let Some(stage) = old_stage {
            out.extend(stage.threads.iter().cloned());
        }
        for c in old_chunks {
            for task in &c.open_tasks {
                out.push(MemoryThread {
                    topic: task.clone(),
                    state: String::new(),
                });
            }
        }
        let mut seen = std::collections::HashSet::new();
        out.retain(|t| seen.insert((t.topic.clone(), t.state.clone())));
        out.truncate(6);
        out
    };
    let fallback_keywords = || -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Some(stage) = old_stage {
            out.extend(stage.keywords.iter().cloned());
        }
        for c in old_chunks {
            out.extend(c.keywords.iter().cloned());
        }
        dedup_keep_order(&mut out);
        out.truncate(20);
        out
    };

    // 解析失败时 from_fallback_text 也会给出 title/summary；阶段记忆字段全空时
    // 视为模型未产出有效阶段结果，标题也回退到来源块，避免把 JSON 片段当标题。
    let model_has_stage =
        !result.overview.is_empty() || !result.durable_facts.is_empty() || !result.threads.is_empty();
    let title = if model_has_stage && !result.title.trim().is_empty() {
        result.title
    } else {
        old_stage
            .map(|s| s.title.clone())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| old_chunks.first().map(|c| c.effective_title()))
            .unwrap_or_default()
    };
    let overview = if result.overview.is_empty() {
        fallback_overview()
    } else {
        result.overview
    };
    let durable_facts = if result.durable_facts.is_empty() {
        fallback_facts()
    } else {
        result.durable_facts
    };
    let threads = if result.threads.is_empty() {
        fallback_threads()
    } else {
        result
            .threads
            .into_iter()
            .map(|CompressThread { topic, state }| MemoryThread { topic, state })
            .collect()
    };
    let keywords = if result.keywords.is_empty() {
        fallback_keywords()
    } else {
        result.keywords
    };

    let mut source_message_ids: Vec<String> = Vec::new();
    if let Some(stage) = old_stage {
        source_message_ids.extend(stage.source_message_ids.iter().cloned());
    }
    for c in old_chunks {
        source_message_ids.extend(c.source_message_ids.iter().cloned());
    }
    dedup_keep_order(&mut source_message_ids);
    // 每次滚动都会带入旧阶段的范围；只保留首尾样本，避免字段随代数无限增长。
    if source_message_ids.len() > 16 {
        let first = source_message_ids.first().cloned().unwrap_or_default();
        let last = source_message_ids.last().cloned().unwrap_or_default();
        source_message_ids = vec![first, last];
    }

    let time_range = combine_time_ranges(
        old_stage.and_then(|s| s.time_range.as_deref()),
        old_chunks.iter().filter_map(|c| c.time_range.as_deref()),
    );
    let token_count = Some(
        old_stage
            .and_then(|s| s.token_count)
            .unwrap_or(0)
            .saturating_add(old_chunks.iter().filter_map(|c| c.token_count).sum::<usize>()),
    );
    let generation = old_stage.map(|s| s.generation.saturating_add(1)).unwrap_or(1);

    let mut out = SuperChunk {
        schema_version: 2,
        chunk,
        title,
        overview,
        durable_facts,
        threads,
        keywords,
        merged_from_chunks: merged_from,
        source_message_ids,
        time_range,
        token_count,
        generation,
    };
    out.normalize();
    out
}

/// 合并多个时间范围（`YYYY-MM-DD` 或 `YYYY-MM-DD ~ YYYY-MM-DD`），取最早/最晚日期。
fn combine_time_ranges<'a>(
    first: Option<&'a str>,
    rest: impl Iterator<Item = &'a str>,
) -> Option<String> {
    let mut dates: Vec<&str> = Vec::new();
    for range in first.into_iter().chain(rest) {
        for part in range.split('~') {
            let part = part.trim();
            if part.len() >= 10 {
                dates.push(part);
            }
        }
    }
    if dates.is_empty() {
        return None;
    }
    dates.sort_unstable();
    let first = dates.first()?;
    let last = dates.last()?;
    if first == last {
        Some((*first).to_string())
    } else {
        Some(format!("{first} ~ {last}"))
    }
}

#[cfg(test)]
mod stage_tests {
    use super::*;
    use crate::llm::TokenUsage;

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
    fn stage_merge_falls_back_to_source_fields() {
        let chunks = vec![chunk("1", "第一段", "事实一"), chunk("2", "第二段", "事实二")];
        let merged = merge_stage_chunk(
            "merged_1_2".to_string(),
            None,
            &chunks,
            CompressResult {
                usage: TokenUsage::default(),
                ..Default::default()
            },
            vec!["1".to_string(), "2".to_string()],
        );
        assert_eq!(merged.title, "块1");
        assert!(merged.overview.iter().any(|s| s.contains("第一段")));
        assert!(merged.durable_facts.iter().any(|s| s.contains("事实二")));
        assert!(merged.threads.iter().any(|t| t.topic.contains("继续2")));
        assert_eq!(merged.time_range.as_deref(), Some("2026-11-01 ~ 2026-11-02"));
        assert_eq!(merged.token_count, Some(200));
        assert_eq!(merged.generation, 1);
        assert!(merged.merged_from_chunks.contains(&"1".to_string()));
    }

    #[test]
    fn stage_merge_uses_model_output_when_present() {
        let chunks = vec![chunk("1", "第一段", "事实一")];
        let result = CompressResult {
            title: "新阶段".to_string(),
            overview: vec!["模型综述".to_string()],
            durable_facts: vec!["模型事实".to_string()],
            threads: vec![CompressThread {
                topic: "模型线索".to_string(),
                state: "进行中".to_string(),
            }],
            keywords: vec!["模型关键词".to_string()],
            usage: TokenUsage::default(),
            ..Default::default()
        };
        let merged = merge_stage_chunk(
            "merged_1_1".to_string(),
            None,
            &chunks,
            result,
            vec!["1".to_string()],
        );
        assert_eq!(merged.title, "新阶段");
        assert_eq!(merged.overview, vec!["模型综述"]);
        assert_eq!(merged.durable_facts, vec!["模型事实"]);
        assert_eq!(merged.threads[0].topic, "模型线索");
        assert!(merged.keywords.iter().any(|s| s == "模型关键词"));
    }

    #[test]
    fn time_ranges_combine_by_earliest_and_latest() {
        assert_eq!(
            combine_time_ranges(Some("2026-11-03"), ["2026-11-01 ~ 2026-11-02"].into_iter())
                .as_deref(),
            Some("2026-11-01 ~ 2026-11-03")
        );
        assert_eq!(
            combine_time_ranges(None, ["2026-11-05"].into_iter()).as_deref(),
            Some("2026-11-05")
        );
    }
}
