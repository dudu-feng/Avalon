// 异步 LLM 客户端
//
// 只依赖 config::{ModelConfig, LlmParams}（依赖反转），不 import 工具/会话/提示词模块。
// 提供两个调用入口：chat_stream（带 tools 的流式，单模型 ReAct）/ compress（非流式 JSON）。

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use serde_json::{json, Value};

use crate::config::{LlmParams, ModelConfig};

use super::parser::parse_llm_json;
use super::types::*;

/// 共享 HTTP 客户端状态（复用连接池，避免每次请求重建）。
/// Clone 为浅拷贝（reqwest::Client 内部 Arc），供 session 等模块克隆共享。
/// 建立连接（TCP + TLS）的超时：只罩握手阶段，不随流式时长累积。
const CONNECT_TIMEOUT_SECS: u64 = 30;

#[derive(Clone)]
pub struct LlmState {
    http: reqwest::Client,
}

impl LlmState {
    /// 构造共享 HTTP 客户端。
    /// 连接级超时在这里定死：connect_timeout 只罩握手；read_timeout 按 timeout_secs 做
    /// 逐块空闲超时（每收到一块就重置）。流式请求绝不能套「总超时」—— 思考/长回答的流
    /// 会超过 timeout_secs，reqwest 会在流中间掐断连接，表现为「读取流失败」。
    pub fn new(timeout_secs: u64) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
            .read_timeout(Duration::from_secs(timeout_secs))
            .build()
            .expect("构建 HTTP 客户端失败");
        Self { http }
    }

    /// 从配置快照构建客户端（配置变更后重建即生效，替代 Python 单例 refresh_models）
    pub fn client(&self, model: ModelConfig, params: LlmParams) -> LlmClient {
        LlmClient::new(self.http.clone(), model, params)
    }
}

/// 正常正文结束与正常工具调用结束需要分别校验，缺失或未知原因均视为未完成。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum FinishReason {
    Stop,
    ToolCalls,
    #[default]
    Incomplete,
}

/// 仅保存状态码，不读取供应商错误正文。
#[derive(Debug, thiserror::Error)]
#[error("LLM 请求失败（HTTP {0}）")]
pub(crate) struct ModelHttpStatus(pub u16);

pub struct LlmClient {
    http: reqwest::Client,
    model: ModelConfig,
    params: LlmParams,
}

impl LlmClient {
    pub fn new(http: reqwest::Client, model: ModelConfig, params: LlmParams) -> Self {
        Self {
            http,
            model,
            params,
        }
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.model.url.trim_end_matches('/'))
    }

    /// 对话层：带 tools 的流式调用。
    /// `messages` 由调用方构造（含 system/user/历史 assistant(tool_calls)/tool 消息），
    /// 流式推正文（content）/思考（reasoning_content），流结束产出 ChatResult（含 tool_calls）。
    pub async fn chat_stream(
        &self,
        messages: &[Value],
        tools: &[Value],
        on_event: impl FnMut(StreamEvent),
    ) -> Result<ChatResult> {
        self.chat_stream_observed(messages, tools, None, on_event)
            .await
            .map(|(result, _)| result)
    }

    pub(crate) async fn chat_stream_observed(
        &self,
        messages: &[Value],
        tools: &[Value],
        mut json_elapsed: Option<&mut Duration>,
        mut on_event: impl FnMut(StreamEvent),
    ) -> Result<(ChatResult, FinishReason)> {
        let started = json_elapsed.as_ref().map(|_| Instant::now());
        let mut body = json!({
            "model": self.model.modelname,
            "messages": messages,
            "temperature": self.params.chat_temperature,
            "stream": true,
            "stream_options": {"include_usage": true},
        });
        if !tools.is_empty() {
            body["tools"] = json!(tools);
            body["tool_choice"] = json!("auto");
        }

        if let (Some(elapsed), Some(started)) = (&mut json_elapsed, started) {
            **elapsed += started.elapsed();
        }
        let resp = self.post(&body, true, json_elapsed).await?;

        let mut usage = TokenUsage::default();
        let mut finish_reason = FinishReason::Incomplete;
        let mut thought = String::new();
        let mut message = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        // 字节缓冲：TCP 可能在任意字节处切分，一个汉字/emoji 跨 chunk 时逐块 lossy 解码
        // 会变成不可还原的 U+FFFD。只在完整 SSE 事件边界解码。
        let mut byte_buf: Vec<u8> = Vec::new();
        let mut sse_buf = String::new();
        let mut stream = resp.bytes_stream();

        'read: while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| error.without_url()).context("读取流失败")?;
            byte_buf.extend_from_slice(&chunk);

            // 只解码最后一个完整事件之前的字节，残缺事件的尾部（可能截断多字节字符）继续累积
            if let Some(end) = last_sse_event_end(&byte_buf) {
                sse_buf.push_str(&String::from_utf8_lossy(&byte_buf[..end]));
                byte_buf.drain(..end);

                while let Some((event, rest)) = take_sse_event(&sse_buf) {
                    // [DONE] 后不再等代理关闭 HTTP 流，仍由 finish_reason 判断回复是否完整。
                    if event.lines().find_map(|line| line.trim().strip_prefix("data:"))
                        .is_some_and(|data| data.trim() == "[DONE]")
                    {
                        sse_buf.clear();
                        byte_buf.clear();
                        break 'read;
                    }
                    sse_buf = rest;
                    if let Some(delta) = sse_delta(&event, &mut finish_reason) {
                        apply_delta(
                            &delta,
                            &mut thought,
                            &mut message,
                            &mut tool_calls,
                            &mut on_event,
                        );
                    }
                    if let Some(u) = sse_usage(&event) {
                        usage = u;
                    }
                }
            }
        }

        // 流结束后把剩余字节交给事件解析（可能是无尾随空行的最后一个事件）
        if !byte_buf.is_empty() {
            sse_buf.push_str(&String::from_utf8_lossy(&byte_buf));
            byte_buf.clear();
        }

        // 处理无尾随空行的残余事件（通常是最后一个 usage / [DONE]）；
        if !sse_buf.trim().is_empty() {
            if let Some(delta) = sse_delta(&sse_buf, &mut finish_reason) {
                apply_delta(
                    &delta,
                    &mut thought,
                    &mut message,
                    &mut tool_calls,
                    &mut on_event,
                );
            }
            if let Some(u) = sse_usage(&sse_buf) {
                usage = u;
            }
        }

        // 工具调用 arguments 在流式阶段是 JSON 字符串片段，此处统一解析为 Value
        for tc in &mut tool_calls {
            if let Some(s) = tc.arguments.as_str() {
                tc.arguments = serde_json::from_str(s).unwrap_or(Value::Null);
            }
        }

        let result = ChatResult {
            thought,
            message,
            tool_calls,
            usage,
            model: self.model.modelname.clone(),
        };
        on_event(StreamEvent::Done {
            result: result.clone(),
        });
        Ok((result, finish_reason))
    }

    async fn compression_response(&self, system: &str, user: &str) -> Result<(String, TokenUsage)> {
        let (content, usage, reason) = self.invoke_json(system, Some(user)).await?;
        anyhow::ensure!(reason.as_deref().is_none_or(|r| r == "stop"), "压缩响应未完整结束（finish_reason={reason:?}）");
        Ok((content, usage))
    }

    /// 普通块兼容旧供应商的纯文本摘要，但不把残缺 JSON 当成正文。
    pub async fn compress(&self, system_prompt: &str, user_prompt: &str) -> Result<CompressResult> {
        let (content, usage) = self.compression_response(system_prompt, user_prompt).await?;
        let mut result: CompressResult = match parse_llm_json(&content) {
            Ok(parsed) => parsed,
            Err(_) if !content.contains(['{', '[', '`']) => {
                CompressResult::from_fallback_text(&content, usage.clone())
            }
            Err(error) => return Err(error),
        };
        result.usage = usage;
        Ok(result)
    }

    pub(crate) async fn roll_stage(&self, system: &str, user: &str) -> Result<RollingResult> {
        let (content, _) = self.compression_response(system, user).await?;
        RollingResult::parse(&content)
    }

    /// 视觉层：非流式调用，messages 的 content 可以是 text + image_url 数组。
    /// 优先 JSON 模式（观察结果要求结构化），失败或空内容时降级为普通模式。
    pub async fn vision(&self, messages: &[Value]) -> Result<(String, TokenUsage)> {
        self.vision_authorized(messages, || Ok(())).await
    }

    /// 每次实际请求前复核调用方授权，包括 JSON 模式失败或空内容后的兼容重试。
    pub(crate) async fn vision_authorized(
        &self,
        messages: &[Value],
        authorize: impl Fn() -> Result<()> + Send + Sync,
    ) -> Result<(String, TokenUsage)> {
        authorize()?;
        let (content, usage, _) = match self.invoke(messages, true).await {
            Ok(result) if !result.0.trim().is_empty() => Ok(result),
            Ok(_) | Err(_) => {
                authorize()?;
                self.invoke(messages, false).await
            }
        }?;
        Ok((content, usage))
    }

    /// 发送请求并校验状态码，返回响应体。
    /// `streaming` 决定是否套「总超时」：非流式（compress / JSON 动作）要总超时防挂起；
    /// 流式不能套 —— 长思考/长回答会超过 timeout_secs，总超时会在流中间掐断连接。
    /// 流式的空闲检测由客户端级 read_timeout 承担（见 LlmState::new）。
    async fn post(
        &self,
        body: &Value,
        streaming: bool,
        json_elapsed: Option<&mut Duration>,
    ) -> Result<reqwest::Response> {
        let builder = self.http.post(self.endpoint()).bearer_auth(&self.model.key);
        let started = json_elapsed.as_ref().map(|_| Instant::now());
        let mut req = builder.json(body);
        if let (Some(elapsed), Some(started)) = (json_elapsed, started) {
            *elapsed += started.elapsed();
        }
        if !streaming {
            req = req.timeout(Duration::from_secs(self.params.timeout_secs));
        }

        let resp = req.send().await.map_err(|error| error.without_url()).context("请求 LLM 失败")?;

        if !resp.status().is_success() {
            // 任意服务正文不能进入公开错误链或另一家模型的输入。
            return Err(ModelHttpStatus(resp.status().as_u16()).into());
        }
        Ok(resp)
    }

    /// 非流式 JSON 调用：优先 response_format=json_object，空 content / 异常时降级重试
    async fn invoke_json(
        &self,
        system_prompt: &str,
        user_prompt: Option<&str>,
    ) -> Result<(String, TokenUsage, Option<String>)> {
        let mut messages = vec![json!({"role": "system", "content": system_prompt})];
        if let Some(u) = user_prompt {
            messages.push(json!({"role": "user", "content": u}));
        }

        match self.invoke(&messages, true).await {
            // 明确未完成时交给压缩层拒绝，不因空正文降级掩盖结束原因。
            Ok(result) if !result.0.trim().is_empty() || result.2.as_deref().is_some_and(|r| r != "stop") => Ok(result),
            Ok(_) | Err(_) => self.invoke(&messages, false).await,
        }
    }

    /// 单次非流式调用，保留结束原因供压缩提交前核对。
    async fn invoke(&self, messages: &[Value], json_mode: bool) -> Result<(String, TokenUsage, Option<String>)> {
        let mut body = json!({
            "model": self.model.modelname,
            "messages": messages,
            "temperature": self.params.json_temperature,
            "stream": false,
        });
        if json_mode {
            body["response_format"] = json!({"type": "json_object"});
        }

        let resp = self.post(&body, false, None).await?;
        let v: Value = resp.json().await.map_err(|error| error.without_url()).context("解析响应 JSON 失败")?;

        let content = v["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let usage = parse_usage(v.get("usage").filter(|u| u.is_object()).unwrap_or(&v));
        let reason = v["choices"][0]["finish_reason"].as_str().map(str::to_string);
        Ok((content, usage, reason))
    }
}

// ============ SSE 解析辅助 ============

/// 字节缓冲中最后一个完整 SSE 事件的结束下标（含空行）。
/// 用于在解码 UTF-8 之前切开：残缺事件可能以半个多字节字符结尾。
fn last_sse_event_end(buf: &[u8]) -> Option<usize> {
    let lf = buf.windows(2).rposition(|w| w == b"\n\n").map(|i| i + 2);
    let crlf = buf.windows(3).rposition(|w| w == b"\n\r\n").map(|i| i + 3);
    lf.max(crlf)
}

/// 从缓冲区提取一个完整 SSE 事件（以空行分隔），返回 (事件, 剩余)。
pub(crate) fn take_sse_event(buf: &str) -> Option<(String, String)> {
    // 同一块可能混用 CRLF 和 LF。按最早空行切开，避免把思考与后续工具帧合并。
    let (idx, len) = [buf.find("\n\n").map(|i| (i, 2)), buf.find("\n\r\n").map(|i| (i, 3))]
        .into_iter()
        .flatten()
        .min()?;
    Some((buf[..idx].trim_end_matches('\r').to_string(), buf[idx + len..].to_string()))
}

/// 从 SSE 事件中提取 delta 对象（choices[0].delta，无则返回 None）。
fn sse_delta(event: &str, finish_reason: &mut FinishReason) -> Option<Value> {
    for line in event.lines() {
        let line = line.trim();
        if let Some(data) = line.strip_prefix("data:") {
            let data = data.trim();
            if data == "[DONE]" {
                return None;
            }
            let v: Value = serde_json::from_str(data).ok()?;
            let choice = &v["choices"][0];
            if let Some(reason) = choice["finish_reason"].as_str() {
                *finish_reason = match reason {
                    "stop" => FinishReason::Stop,
                    "tool_calls" => FinishReason::ToolCalls,
                    _ => FinishReason::Incomplete,
                };
            }
            return choice.get("delta").cloned();
        }
    }
    None
}

/// 累加一个 delta 增量：正文 / 思考 / 工具调用，并推流式事件。
pub(crate) fn apply_delta(
    delta: &Value,
    thought: &mut String,
    message: &mut String,
    tool_calls: &mut Vec<ToolCall>,
    on_event: &mut dyn FnMut(StreamEvent),
) {
    // 正文增量（content）
    if let Some(c) = delta.get("content").and_then(Value::as_str) {
        if !c.is_empty() {
            message.push_str(c);
            on_event(StreamEvent::MessageDelta {
                delta: c.to_string(),
            });
        }
    }

    // 兼容两种文本字段，同帧同时提供时只取一份，不把结构化元数据当作文本。
    if let Some(r) = ["reasoning_content", "reasoning"].into_iter().find_map(|key| {
        delta.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
    }) {
        thought.push_str(r);
        on_event(StreamEvent::ThoughtDelta {
            delta: r.to_string(),
        });
    }

    // 工具调用增量（tool_calls 数组，按 index 累加；首片带 id/name，arguments 跨 chunk 拼接）
    if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
        for tc in tcs {
            let index = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            // index 来自远端，不能按它无界扩容（伪造超大 index 会耗尽内存）
            const MAX_TOOL_CALLS: usize = 64;
            if index >= MAX_TOOL_CALLS {
                log::warn!(target: "llm", "忽略越界 tool_call index: {index}");
                continue;
            }
            while tool_calls.len() <= index {
                tool_calls.push(ToolCall {
                    id: String::new(),
                    name: String::new(),
                    arguments: Value::Null,
                });
            }
            let slot = &mut tool_calls[index];
            if let Some(id) = tc.get("id").and_then(Value::as_str) {
                slot.id = id.to_string();
            }
            if let Some(f) = tc.get("function") {
                if let Some(name) = f.get("name").and_then(Value::as_str) {
                    slot.name = name.to_string();
                }
                if let Some(args) = f.get("arguments").and_then(Value::as_str) {
                    // arguments 是 JSON 字符串片段，跨 chunk 拼接
                    match slot.arguments.as_str() {
                        Some(existing) => {
                            slot.arguments = Value::String(format!("{existing}{args}"));
                        }
                        None => {
                            slot.arguments = Value::String(args.to_string());
                        }
                    }
                }
            }
        }
    }
}

/// 从 SSE 事件中提取 usage（无则返回 None）。
pub(crate) fn sse_usage(event: &str) -> Option<TokenUsage> {
    for line in event.lines() {
        let line = line.trim();
        if let Some(data) = line.strip_prefix("data:") {
            let data = data.trim();
            if data == "[DONE]" {
                continue;
            }
            let v: Value = serde_json::from_str(data).ok()?;
            if let Some(u) = v.get("usage").filter(|u| {
                ["prompt_tokens", "completion_tokens", "total_tokens"]
                    .into_iter()
                    .any(|key| u[key].as_u64().is_some_and(|n| u32::try_from(n).is_ok()))
            }) {
                return Some(parse_usage(u));
            }
        }
    }
    None
}

/// 从 usage 对象提取 token 用量（OpenAI 字段名）。
pub(crate) fn parse_usage(u: &Value) -> TokenUsage {
    let input = u["prompt_tokens"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok());
    let cached = u["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok());
    let count = |v: &Value| v.as_u64().and_then(|n| u32::try_from(n).ok());
    super::ReportedUsage {
        input_tokens: input,
        output_tokens: count(&u["completion_tokens"]),
        total_tokens: count(&u["total_tokens"]),
        reasoning_tokens: count(&u["completion_tokens_details"]["reasoning_tokens"]),
        cached_tokens: cached.filter(|n| input.is_some_and(|i| *n <= i)),
    }.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn interleaved_tool_deltas_keep_ids_and_arguments_paired() {
        let mut calls = Vec::new();
        let mut thought = String::new();
        let mut message = String::new();
        let deltas = [
            json!({"tool_calls": [{"index": 0, "id": "a", "function": {
                "name": "read_file", "arguments": "{\"file_path\":\""
            }}]}),
            json!({"tool_calls": [
                {"index": 1, "id": "b", "function": {
                    "name": "read_file", "arguments": "{\"file_path\":\""
                }},
                {"index": 0, "function": {"arguments": "a.txt\"}"}}
            ]}),
            json!({"tool_calls": [
                {"index": 1, "function": {"arguments": "b.txt\"}"}}
            ]}),
        ];
        apply_delta(
            &deltas[0],
            &mut thought,
            &mut message,
            &mut calls,
            &mut |_| {},
        );
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "a");
        for delta in &deltas[1..] {
            apply_delta(delta, &mut thought, &mut message, &mut calls, &mut |_| {});
        }
        assert_eq!(calls.len(), 2);
        for (call, (id, path)) in calls.iter().zip([("a", "a.txt"), ("b", "b.txt")]) {
            assert_eq!(call.id, id);
            assert_eq!(call.name, "read_file");
            let args: Value = serde_json::from_str(call.arguments.as_str().unwrap()).unwrap();
            assert_eq!(args, json!({"file_path": path}));
        }
    }

    #[test]
    fn cache_usage_distinguishes_missing_zero_and_invalid() {
        let missing = parse_usage(&json!({"prompt_tokens": 10}));
        assert!(missing.cache_usage.is_none());
        let zero = parse_usage(
            &json!({"prompt_tokens": 10, "prompt_tokens_details": {"cached_tokens": 0}}),
        );
        assert_eq!(zero.cache_usage.unwrap().cached_tokens, 0);
        let partial = parse_usage(
            &json!({"prompt_tokens": 20, "prompt_tokens_details": {"cached_tokens": 4}}),
        );
        let mut aggregate = missing;
        aggregate += &zero;
        aggregate += &partial;
        let cache = aggregate.cache_usage.unwrap();
        assert_eq!(
            (cache.input_tokens, cache.cached_tokens, cache.samples),
            (30, 4, 2)
        );
        for invalid in [
            json!(-1),
            json!(11),
            json!(4_294_967_296_u64),
            json!(null),
            json!("0"),
        ] {
            let usage = parse_usage(
                &json!({"prompt_tokens": 10, "prompt_tokens_details": {"cached_tokens": invalid}}),
            );
            assert!(usage.cache_usage.is_none());
        }
        for empty in ["null", "{}", "[]"] {
            assert!(sse_usage(&format!("data: {{\"usage\":{empty}}}")).is_none());
        }
    }
}
