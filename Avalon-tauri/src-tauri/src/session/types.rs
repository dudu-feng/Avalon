// 会话模块数据结构定义
//
// SessionData 是会话文件的 JSON 结构（current/{channel}.json 与 history/{id}/index.json 的内容）；
// Message 是判别联合消息（user/assistant/tool 三种形态，对齐 OpenAI 消息模型），是记忆落库的载体。

#![allow(dead_code)] // session 模块供未来 engine/tool 引用，当前无调用方，接入后移除

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::engine::ToolExecutionStatus;
use crate::llm::{TokenUsage, ToolCall};

/// 消息来源。渠道只作为消息属性存在，不再参与会话文件分区。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MessageSource {
    #[default]
    Desktop,
    Feishu,
    Qq,
    Task,
}

impl MessageSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Desktop => "桌面",
            Self::Feishu => "飞书",
            Self::Qq => "QQ",
            Self::Task => "定时任务",
        }
    }

    /// 渠道前缀：feishu / qq；桌面与任务没有渠道前缀
    pub fn channel_prefix(self) -> Option<&'static str> {
        match self {
            Self::Feishu => Some("feishu"),
            Self::Qq => Some("qq"),
            _ => None,
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "desktop" | "app" => Some(Self::Desktop),
            "feishu" => Some(Self::Feishu),
            "qq" => Some(Self::Qq),
            "task" | "scheduler" => Some(Self::Task),
            _ => None,
        }
    }
}

/// 当前发言人的可信级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TrustLevel {
    Owner,
    Known,
    External,
    /// 旧数据无法判断主人身份时使用；新写入的消息不允许 Unknown
    #[default]
    Unknown,
}

impl TrustLevel {
    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::Owner => Some("主人"),
            Self::Known => Some("联系人"),
            Self::External => Some("非主人"),
            Self::Unknown => None,
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "owner" => Some(Self::Owner),
            "known" => Some(Self::Known),
            "external" | "non_owner" | "non-owner" => Some(Self::External),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

/// 一条消息或一次 run 的来源描述。
///
/// 字段名在存储层继续叫 `meta`，旧会话文件可直接读取；未知字段（附件快照等）
/// 收进 `extra`，序列化时原样展开，前端仍然能读到 `meta.attachments`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageOrigin {
    pub source: MessageSource,
    pub trust: TrustLevel,
    pub run_id: Option<String>,
    pub chat_id: Option<String>,
    pub chat_type: Option<String>,
    pub sender_id: Option<String>,
    pub sender_name: Option<String>,
    pub message_id: Option<String>,
    pub task_id: Option<String>,
    pub task_name: Option<String>,
    /// 旧字段与附件快照等扩展信息；不做强类型约束
    pub extra: Map<String, Value>,
}

// 仅供序列化保留原始字段，绝不作为授信标记；解码时始终以实际输入重建。
// 放在已有 extra 中，保持跨工程的 struct literal 兼容。
const ORIGIN_RAW: &str = "\0avalon_origin_raw";

impl Default for MessageOrigin {
    fn default() -> Self {
        Self {
            source: MessageSource::Desktop,
            trust: TrustLevel::Owner,
            run_id: None,
            chat_id: None,
            chat_type: None,
            sender_id: None,
            sender_name: None,
            message_id: None,
            task_id: None,
            task_name: None,
            extra: Map::new(),
        }
    }
}

impl MessageOrigin {
    pub fn new(source: MessageSource, trust: TrustLevel) -> Self {
        Self {
            source,
            trust,
            ..Self::default()
        }
    }

    pub fn desktop_owner() -> Self {
        Self::new(MessageSource::Desktop, TrustLevel::Owner)
    }

    pub fn task_owner(task_id: Option<String>, task_name: Option<String>) -> Self {
        Self {
            task_id,
            task_name,
            ..Self::new(MessageSource::Task, TrustLevel::Owner)
        }
    }

    pub fn with_trust(mut self, trust: TrustLevel) -> Self {
        self.trust = trust;
        self
    }

    pub fn is_stopped(&self) -> bool {
        self.extra.get("run_status").and_then(Value::as_str) == Some("stopped")
    }

    /// 只返回固定说明；旧记录的技术后缀不进入界面、上下文或压缩转录。
    pub fn public_run_error(raw: &str) -> &'static str {
        const MESSAGES: &[&str] = &[
            "模型请求失败，本轮登记的附件未发送",
            "模型请求失败，本轮回复未完成",
            "模型工具调用未正常结束，本轮调用未执行，登记的附件未发送。",
            "模型回复未正常结束，本轮登记的附件未发送。",
            "模型回复未正常结束，以上是部分回复。",
            "附件保存失败，本轮登记的附件未发送",
        ];
        MESSAGES.iter().copied().find(|message| raw.starts_with(message)).unwrap_or("本轮未完成")
    }

    pub fn run_error(&self) -> Option<&str> {
        (self.extra.get("run_status").and_then(Value::as_str) == Some("failed")).then(|| {
            Self::public_run_error(self.extra.get("run_error").and_then(Value::as_str).unwrap_or_default())
        })
    }

    /// 类型字段是展示投影；只有业务实际修改过的字段才使用投影值写回。
    fn projected_fields(&self) -> Map<String, Value> {
        let mut map = self.extra.clone();
        map.remove(ORIGIN_RAW);
        map.insert("source".into(), serde_json::json!(self.source));
        map.insert("trust".into(), serde_json::json!(self.trust));
        for (key, value) in [
            ("run_id", &self.run_id),
            ("chat_id", &self.chat_id),
            ("chat_type", &self.chat_type),
            ("sender_id", &self.sender_id),
            ("sender_name", &self.sender_name),
            ("message_id", &self.message_id),
            ("task_id", &self.task_id),
            ("task_name", &self.task_name),
        ] {
            map.remove(key);
            if let Some(value) = value {
                map.insert(key.into(), Value::String(value.clone()));
            }
        }
        map
    }

    /// 从旧 `meta` JSON 反序列化：识别已知字段，保留原始证据供再次写出。
    pub fn from_value(value: Value) -> Self {
        let original = value.clone();
        let Value::Object(mut map) = value else {
            let mut origin = Self::default();
            origin.extra.insert(ORIGIN_RAW.into(), original);
            return origin;
        };

        let sender_id = take_string(&mut map, "sender_id");
        let sender = take_string(&mut map, "sender");
        let task_id = take_string(&mut map, "task_id");
        let explicit_source = take_string(&mut map, "source");

        let source = explicit_source
            .as_deref()
            .and_then(MessageSource::parse)
            .or_else(|| {
                sender_id
                    .as_deref()
                    .or(sender.as_deref())
                    .and_then(|raw| raw.split_once(':').map(|(prefix, _)| prefix))
                    .and_then(MessageSource::parse)
            })
            .or_else(|| task_id.is_some().then_some(MessageSource::Task))
            .unwrap_or(MessageSource::Desktop);

        let trust = take_string(&mut map, "trust")
            .as_deref()
            .and_then(TrustLevel::parse)
            .unwrap_or(match source {
                MessageSource::Desktop | MessageSource::Task => TrustLevel::Owner,
                _ => TrustLevel::Unknown,
            });

        // 旧字段 sender 与 sender_id 语义重复；保留进 extra 以兼容历史展示
        if let Some(sender) = sender {
            map.entry("sender".to_string())
                .or_insert(Value::String(sender));
        }

        // 历史里即使出现同名扩展字段，也不能替换本次解码看到的证据。
        map.insert(ORIGIN_RAW.into(), original);
        Self {
            source,
            trust,
            run_id: take_string(&mut map, "run_id"),
            chat_id: take_string(&mut map, "chat_id"),
            chat_type: take_string(&mut map, "chat_type"),
            sender_id,
            sender_name: take_string(&mut map, "sender_name"),
            message_id: take_string(&mut map, "message_id"),
            task_id,
            task_name: take_string(&mut map, "task_name"),
            extra: map,
        }
    }
}

impl Serialize for MessageOrigin {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut fields = self.projected_fields();
        if let Some(raw) = self.extra.get(ORIGIN_RAW) {
            let Some(original) = raw.as_object() else {
                // 非对象旧来源没有可安全补齐的字段，按原样保全。
                return raw.serialize(serializer);
            };
            let baseline = Self::from_value(raw.clone()).projected_fields();
            for key in [
                "source", "trust", "run_id", "chat_id", "chat_type", "sender_id", "sender_name",
                "sender", "message_id", "task_id", "task_name",
            ] {
                if fields.get(key) == baseline.get(key) {
                    fields.remove(key);
                    if let Some(value) = original.get(key) {
                        fields.insert(key.into(), value.clone());
                    }
                }
            }
            if let Some(value) = original.get(ORIGIN_RAW) {
                fields.insert(ORIGIN_RAW.into(), value.clone());
            }
        }
        fields.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for MessageOrigin {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(Self::from_value(Value::deserialize(deserializer)?))
    }
}

fn take_string(map: &mut Map<String, Value>, key: &str) -> Option<String> {
    map.remove(key)
        .and_then(|v| v.as_str().map(str::trim).map(str::to_string))
        .filter(|s| !s.is_empty())
}

/// 会话状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionStatus {
    Active,
    Inactive,
    Archived,
}

/// 普通压缩块（事件记忆）：chunk="2"。
///
/// v2 起新增 title/schema_version；旧数据缺字段时由派生视图兜底。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompressedChunk {
    /// 0/1 = 旧数据，2 = v2 格式
    #[serde(default)]
    pub schema_version: u8,
    /// 块编号（普通 "2"）。
    /// 自定义反序列化兼容 Python 的 int（普通）/ str（合并）混用，统一存 String。
    #[serde(default, deserialize_with = "deserialize_chunk")]
    pub chunk: String,
    /// 主题名，≤30 字；旧块读取时由 summary[0] 派生
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub summary: Vec<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    /// 仅合并块有：被合并的旧块编号列表
    #[serde(default)]
    pub merged_from_chunks: Vec<String>,

    // ---- 结构化摘要（旧数据缺失时为空，渲染层回退 summary） ----
    /// 稳定事实
    #[serde(default)]
    pub facts: Vec<String>,
    /// 已做出的决定
    #[serde(default)]
    pub decisions: Vec<String>,
    /// 未完成 / 待办
    #[serde(default)]
    pub open_tasks: Vec<String>,
    /// 工具执行的关键结果
    #[serde(default)]
    pub tool_outcomes: Vec<String>,
    /// 来源消息序号范围，如 ["#1..#42"]
    #[serde(default)]
    pub source_message_ids: Vec<String>,
    /// 覆盖的时间范围，如 "2026-11-01 ~ 2026-11-03"
    #[serde(default)]
    pub time_range: Option<String>,
    /// 压缩输入的估算 token 数
    #[serde(default)]
    pub token_count: Option<usize>,
}

impl CompressedChunk {
    /// 主题名：新数据直接使用；旧数据从 summary / keywords 派生
    pub fn effective_title(&self) -> String {
        let title = self.title.trim();
        if !title.is_empty() {
            return clip_chars(title, 30);
        }
        if let Some(first) = self.summary.iter().map(|s| s.trim()).find(|s| !s.is_empty()) {
            return clip_chars(first, 30);
        }
        self.keywords
            .iter()
            .map(|s| s.trim())
            .find(|s| !s.is_empty())
            .map(|s| clip_chars(s, 30))
            .unwrap_or_default()
    }

    /// 语义检索文本：title + summary + keywords，硬截断 450 字，
    /// 保证本地 bge-small-zh 的 512 token 窗口不被截断。
    pub fn embed_text(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        let title = self.effective_title();
        if !title.is_empty() {
            parts.push(title);
        }
        let summary: Vec<&str> = self
            .summary
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if !summary.is_empty() {
            parts.push(summary.join("；"));
        }
        let keywords: Vec<&str> = self
            .keywords
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .take(12)
            .collect();
        if !keywords.is_empty() {
            parts.push(format!("关键词：{}", keywords.join("、")));
        }
        clip_chars(&parts.join("\n"), 450)
    }

    /// BM25 / 详情 / 梦境文本：纯内容行，每行一条，整块 ≤1800 字。
    /// 不拼标题和关键词，保证梦境 digest 与逐行去重语义稳定。
    pub fn index_text(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        let mut used = 0usize;
        let sections: [(&Vec<String>, usize, usize); 5] = [
            (&self.summary, 3, 120),
            (&self.facts, 8, 80),
            (&self.decisions, 6, 100),
            (&self.open_tasks, 6, 100),
            (&self.tool_outcomes, 5, 100),
        ];
        for (items, count, per_item) in sections {
            for item in items.iter().filter_map(|s| clean_item(s)).take(count) {
                let item = clip_chars(&item, per_item);
                let cost = item.chars().count() + 1;
                if used + cost > 1800 {
                    return parts.join("\n");
                }
                used += cost;
                parts.push(item);
            }
        }
        parts.join("\n")
    }

    /// 注入文本：A 级字段必注，B 级字段在预算内追加；C 级（tool_outcomes 等）不注入。
    pub fn brief_text(&self, max_tokens: usize) -> String {
        let mut lines: Vec<String> = Vec::new();
        let title = self.effective_title();
        if !title.is_empty() {
            lines.push(format!("标题：{title}"));
        }
        let summary = self
            .summary
            .iter()
            .filter_map(|s| clean_item(s))
            .collect::<Vec<_>>()
            .join("；");
        if !summary.is_empty() {
            lines.push(format!("摘要：{}", clip_chars(&summary, 300)));
        }
        let open: Vec<String> = self
            .open_tasks
            .iter()
            .filter_map(|s| clean_item(s))
            .take(2)
            .collect();
        if !open.is_empty() {
            lines.push(format!("未完成：{}", clip_chars(&open.join("；"), 200)));
        }
        let keywords: Vec<String> = self
            .keywords
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .take(8)
            .map(|s| clip_chars(s, 20))
            .collect();
        if !keywords.is_empty() {
            lines.push(format!("关键词：{}", keywords.join("、")));
        }

        // B 级：预算还有空间才追加
        let decisions: Vec<String> = self
            .decisions
            .iter()
            .filter_map(|s| clean_item(s))
            .take(2)
            .collect();
        if !decisions.is_empty() {
            lines.push(format!("决定：{}", clip_chars(&decisions.join("；"), 200)));
        }
        let facts: Vec<String> = self
            .facts
            .iter()
            .filter_map(|s| clean_item(s))
            .take(2)
            .collect();
        if !facts.is_empty() {
            lines.push(format!("事实：{}", clip_chars(&facts.join("；"), 160)));
        }

        fit_token_budget(lines, max_tokens)
    }

    /// 解析后强制规范化：清洗、去空、去重、裁剪、派生 title / summary。
    pub fn normalize(&mut self) {
        self.schema_version = self.schema_version.max(2);
        self.title = clip_chars(&clean_item(&self.title).unwrap_or_default(), 30);
        self.summary = clean_items(&self.summary, 3, 120, 300);
        self.keywords = clean_keywords(&self.keywords, 12, 20, 120);
        self.facts = clean_items(&self.facts, 8, 80, 400);
        self.decisions = clean_items(&self.decisions, 6, 100, 360);
        self.open_tasks = clean_items(&self.open_tasks, 6, 100, 360);
        self.tool_outcomes = clean_items(&self.tool_outcomes, 5, 100, 300);
        self.merged_from_chunks = clean_items(&self.merged_from_chunks, usize::MAX, 80, usize::MAX);
        self.source_message_ids =
            clean_items(&self.source_message_ids, usize::MAX, 80, usize::MAX);

        if self.title.is_empty() {
            self.title = self.effective_title();
        }
        if self.summary.is_empty() {
            let mut fallback: Vec<String> = Vec::new();
            fallback.extend(self.facts.iter().take(1).cloned());
            fallback.extend(self.decisions.iter().take(1).cloned());
            if !fallback.is_empty() {
                self.summary = clean_items(&fallback, 2, 120, 300);
            }
        }
        if self.keywords.is_empty() {
            if !self.title.is_empty() {
                self.keywords.push(clip_chars(&self.title, 20));
            }
            log::warn!(target: "session", "压缩块 {} 的关键词为空，已用标题兜底", self.chunk);
        }

        // 整块正文上限：超限时按 tool_outcomes → facts → decisions → summary 顺序削。
        // 注意不能拿 index_text() 判断：它自身会在 1800 字处停止追加，永远不超过上限。
        while self.body_chars() > 1800 {
            if !self.tool_outcomes.is_empty() {
                self.tool_outcomes.pop();
            } else if !self.facts.is_empty() {
                self.facts.pop();
            } else if !self.decisions.is_empty() {
                self.decisions.pop();
            } else if self.summary.len() > 1 {
                self.summary.pop();
            } else if !self.keywords.is_empty() {
                self.keywords.pop();
            } else {
                break;
            }
        }
    }

    /// 无损补齐 v2 元信息：只写 schema_version/title/keywords，不调用 normalize，
    /// 不裁剪 summary/facts/decisions 等既有内容。返回是否有字段变化。
    pub fn backfill_v2(&mut self) -> bool {
        let mut changed = false;
        if self.schema_version < 2 {
            self.schema_version = 2;
            changed = true;
        }
        if self.title.trim().is_empty() {
            let title = self.effective_title();
            if !title.is_empty() {
                self.title = title;
                changed = true;
            }
        }
        // 与 normalize 的关键词兜底一致：空关键词用标题补齐，便于检索。
        if self.keywords.is_empty() && !self.title.trim().is_empty() {
            self.keywords.push(clip_chars(self.title.trim(), 20));
            changed = true;
        }
        changed
    }

    /// 所有存储字段的字符总量（不含 title/chunk 元信息）。
    fn body_chars(&self) -> usize {
        let lists: [&Vec<String>; 6] = [
            &self.summary,
            &self.keywords,
            &self.facts,
            &self.decisions,
            &self.open_tasks,
            &self.tool_outcomes,
        ];
        lists
            .iter()
            .flat_map(|list| list.iter())
            .map(|s| s.chars().count() + 1)
            .sum()
    }

    /// 无任何正文内容
    pub fn is_empty(&self) -> bool {
        self.summary.is_empty()
            && self.facts.is_empty()
            && self.decisions.is_empty()
            && self.open_tasks.is_empty()
            && self.tool_outcomes.is_empty()
    }
}

/// 阶段记忆（原“超级压缩块”）：覆盖已被滚动合并的旧普通块。
///
/// 它不是事件清单，而是“那段时间整体在做什么、哪些长期事实仍有效、
/// 哪些线索未结束”。不向量化、不进 BM25、不参与梦境。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SuperChunk {
    /// 2 = 阶段记忆格式
    #[serde(default)]
    pub schema_version: u8,
    /// merged_{start}_{end}
    #[serde(default, deserialize_with = "deserialize_chunk")]
    pub chunk: String,
    /// 阶段名，≤40 字
    #[serde(default)]
    pub title: String,
    /// 2–4 条阶段叙事，合计 ≤600 字
    #[serde(default)]
    pub overview: Vec<String>,
    /// 跨阶段仍有效的长期事实与已定方案，≤10 条 / 500 字
    #[serde(default)]
    pub durable_facts: Vec<String>,
    /// 跨阶段未完结线索，≤6 条
    #[serde(default)]
    pub threads: Vec<MemoryThread>,
    /// 10–20 个检索锚点
    #[serde(default)]
    pub keywords: Vec<String>,
    /// 覆盖的原始普通块编号（含旧阶段记忆展开后的编号）
    #[serde(default)]
    pub merged_from_chunks: Vec<String>,
    /// 原始消息序号范围
    #[serde(default)]
    pub source_message_ids: Vec<String>,
    /// 由代码计算，不信任模型
    #[serde(default)]
    pub time_range: Option<String>,
    /// 覆盖的原始 token 总量
    #[serde(default)]
    pub token_count: Option<usize>,
    /// 滚动代数：首次为 1，只用于日志/指标
    #[serde(default)]
    pub generation: u32,
}

/// 阶段记忆中的一条跨阶段线索。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemoryThread {
    /// ≤30 字
    #[serde(default)]
    pub topic: String,
    /// ≤60 字
    #[serde(default)]
    pub state: String,
}

impl SuperChunk {
    /// 注入卡片：固定预算内按 title → overview → threads → durable_facts → keywords 渲染。
    pub fn brief_text(&self, max_tokens: usize) -> String {
        let mut lines: Vec<String> = Vec::new();
        if !self.title.trim().is_empty() {
            lines.push(clip_chars(self.title.trim(), 40));
        }
        for item in self
            .overview
            .iter()
            .filter_map(|s| clean_item(s))
            .take(2)
        {
            lines.push(format!("- 主线：{}", clip_chars(&item, 120)));
        }
        for thread in self.threads.iter().take(2) {
            let topic = thread.topic.trim();
            let state = thread.state.trim();
            if topic.is_empty() && state.is_empty() {
                continue;
            }
            let text = match (topic.is_empty(), state.is_empty()) {
                (false, false) => format!("{topic}：{state}"),
                (false, true) => topic.to_string(),
                (true, false) => state.to_string(),
                _ => continue,
            };
            lines.push(format!("- 未完结：{}", clip_chars(&text, 100)));
        }
        for fact in self
            .durable_facts
            .iter()
            .filter_map(|s| clean_item(s))
            .take(3)
        {
            lines.push(format!("- 长期事实：{}", clip_chars(&fact, 80)));
        }
        let keywords: Vec<String> = self
            .keywords
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .take(6)
            .map(|s| clip_chars(s, 20))
            .collect();
        if !keywords.is_empty() {
            lines.push(format!("- 检索词：{}", keywords.join("、")));
        }
        fit_token_budget(lines, max_tokens)
    }

    /// 解析后强制规范化。
    pub fn normalize(&mut self) {
        self.schema_version = self.schema_version.max(2);
        self.title = clip_chars(&clean_item(&self.title).unwrap_or_default(), 40);
        self.overview = clean_items(&self.overview, 4, 200, 600);
        self.durable_facts = clean_items(&self.durable_facts, 10, 80, 500);
        self.keywords = clean_keywords(&self.keywords, 20, 20, 200);
        self.merged_from_chunks = clean_items(&self.merged_from_chunks, usize::MAX, 80, usize::MAX);
        self.source_message_ids =
            clean_items(&self.source_message_ids, usize::MAX, 80, usize::MAX);

        let mut threads: Vec<MemoryThread> = Vec::new();
        for thread in std::mem::take(&mut self.threads) {
            let topic = clip_chars(&clean_item(&thread.topic).unwrap_or_default(), 30);
            let state = clip_chars(&clean_item(&thread.state).unwrap_or_default(), 60);
            if topic.is_empty() && state.is_empty() {
                continue;
            }
            if threads
                .iter()
                .any(|t| t.topic == topic && t.state == state)
            {
                continue;
            }
            threads.push(MemoryThread { topic, state });
            if threads.len() >= 6 {
                break;
            }
        }
        self.threads = threads;

        if self.overview.is_empty() && !self.durable_facts.is_empty() {
            self.overview = self.durable_facts.iter().take(2).cloned().collect();
        }
        if self.keywords.is_empty() {
            let mut fallback: Vec<String> = Vec::new();
            if !self.title.is_empty() {
                fallback.push(self.title.clone());
            }
            fallback.extend(self.overview.iter().take(2).cloned());
            self.keywords = clean_keywords(&fallback, 20, 20, 200);
        }
        if self.title.is_empty() {
            if let Some(first) = self.overview.first() {
                self.title = clip_chars(first, 40);
            } else if let Some(first) = self.durable_facts.first() {
                self.title = clip_chars(first, 40);
            }
        }

        while self.body_chars() > 1800 && !self.overview.is_empty() && self.overview.len() > 1 {
            self.overview.pop();
        }
        while self.body_chars() > 1800 && !self.threads.is_empty() {
            self.threads.pop();
        }
        while self.body_chars() > 1800 && !self.durable_facts.is_empty() {
            self.durable_facts.pop();
        }
        while self.body_chars() > 1800 && !self.keywords.is_empty() {
            self.keywords.pop();
        }
    }

    /// overview / durable_facts / threads 全空时视为空块，不注入、不落盘。
    pub fn is_empty(&self) -> bool {
        self.overview.is_empty() && self.durable_facts.is_empty() && self.threads.is_empty()
    }

    /// 无损补齐 v2 元信息：不调用 normalize，不裁剪既有叙事与长期事实。
    pub fn backfill_v2(&mut self) -> bool {
        let mut changed = false;
        if self.schema_version < 2 {
            self.schema_version = 2;
            changed = true;
        }
        if self.title.trim().is_empty() {
            let title = self
                .overview
                .iter()
                .chain(self.durable_facts.iter())
                .map(|s| s.trim())
                .find(|s| !s.is_empty())
                .map(|s| clip_chars(s, 40))
                .unwrap_or_default();
            if !title.is_empty() {
                self.title = title;
                changed = true;
            }
        }
        if self.keywords.is_empty() && !self.title.trim().is_empty() {
            self.keywords.push(clip_chars(self.title.trim(), 20));
            changed = true;
        }
        changed
    }

    /// 旧普通块结构 → 阶段记忆。tool_outcomes 丢弃，细节由归档块与 raw 承担。
    pub fn from_legacy(chunk: CompressedChunk) -> Self {
        let title = chunk.effective_title();
        let overview = chunk.summary;
        let mut durable_facts = chunk.facts;
        durable_facts.extend(chunk.decisions);
        let threads = chunk
            .open_tasks
            .into_iter()
            .filter_map(|task| {
                let task = clean_item(&task)?;
                Some(MemoryThread {
                    topic: clip_chars(&task, 30),
                    state: String::new(),
                })
            })
            .collect();
        let keywords = chunk.keywords;
        let mut out = Self {
            schema_version: 2,
            chunk: chunk.chunk,
            title,
            overview,
            durable_facts,
            threads,
            keywords,
            merged_from_chunks: chunk.merged_from_chunks,
            source_message_ids: chunk.source_message_ids,
            time_range: chunk.time_range,
            token_count: chunk.token_count,
            generation: 1,
        };
        out.normalize();
        out
    }

    fn body_chars(&self) -> usize {
        let threads: usize = self
            .threads
            .iter()
            .map(|t| t.topic.chars().count() + t.state.chars().count() + 2)
            .sum();
        self.overview.iter().map(|s| s.chars().count() + 1).sum::<usize>()
            + self
                .durable_facts
                .iter()
                .map(|s| s.chars().count() + 1)
                .sum::<usize>()
            + threads
            + self.keywords.iter().map(|s| s.chars().count() + 1).sum::<usize>()
    }
}

/// 按 token 预算裁剪行：先整行丢弃尾部，单行仍超限时按字符硬截断。
fn fit_token_budget(lines: Vec<String>, max_tokens: usize) -> String {
    let mut lines = lines;
    while lines.len() > 1
        && crate::session::context::estimate_text_tokens(&lines.join("\n")) > max_tokens
    {
        lines.pop();
    }
    let out = lines.join("\n");
    if max_tokens == 0 {
        return String::new();
    }
    if crate::session::context::estimate_text_tokens(&out) > max_tokens {
        clip_chars(&out, max_tokens)
    } else {
        out
    }
}

/// 清洗单条：去项目符号、编号、引号与首尾空白；占位词返回 None。
fn clean_item(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if s.is_empty() {
        return None;
    }
    s = s.trim_start_matches(['-', '*', '•', '·']).trim();
    if let Some((head, rest)) = s.split_once('.') {
        let rest = rest.trim();
        if !head.is_empty()
            && head.chars().all(|c| c.is_ascii_digit())
            && !rest.is_empty()
            && !rest.starts_with(|c: char| c.is_ascii_digit())
        {
            s = rest;
        }
    }
    let s = s.trim_matches(['"', '\'', '“', '”', '‘', '’', '`']).trim();
    if s.is_empty()
        || matches!(
            s.to_ascii_lowercase().as_str(),
            "无" | "暂无" | "略" | "n/a" | "none" | "null" | "无内容"
        )
    {
        return None;
    }
    Some(s.to_string())
}

/// 清洗、去重、按条数/单条/总量裁剪。
fn clean_items(items: &[String], count: usize, per_item: usize, total: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut used = 0usize;
    for item in items.iter().filter_map(|s| clean_item(s)) {
        let item = clip_chars(&item, per_item);
        let key: String = item
            .chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(|c| c.to_lowercase())
            .collect();
        if key.is_empty() || out.iter().any(|existing| dedup_key(existing) == key) {
            continue;
        }
        let cost = item.chars().count() + 1;
        if total != usize::MAX && used + cost > total {
            break;
        }
        used += cost;
        out.push(item);
        if out.len() >= count {
            break;
        }
    }
    out
}

fn clean_keywords(
    items: &[String],
    count: usize,
    per_item: usize,
    total: usize,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut used = 0usize;
    for item in items.iter().filter_map(|s| clean_item(s)) {
        let item = clip_chars(&item, per_item);
        let key = dedup_key(&item);
        if key.is_empty() || out.iter().any(|existing| dedup_key(existing) == key) {
            continue;
        }
        let cost = item.chars().count() + 1;
        if total != usize::MAX && used + cost > total {
            break;
        }
        used += cost;
        out.push(item);
        if out.len() >= count {
            break;
        }
    }
    out
}

fn dedup_key(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// 按字符截断，超长加省略号。
fn clip_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{out}…")
    } else {
        out
    }
}

/// chunk 字段反序列化：接受 int 或 str，统一转 String（读旧 Python 数据兼容）
fn deserialize_chunk<'de, D>(d: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Int(i64),
        Str(String),
    }
    match Raw::deserialize(d)? {
        Raw::Int(n) => Ok(n.to_string()),
        Raw::Str(s) => Ok(s),
    }
}

/// 判断磁盘上的阶段记忆是否为旧形状（需要转换后写回）：
/// - 非空数组（旧 Python 端把合并块列表放在这里）；
/// - 非空对象但既无 `overview`，`schema_version` 也小于 2。
///
/// null / 空数组 / 空对象视为“无阶段记忆”，不算旧数据。
pub fn stage_value_is_legacy(stage: &Value) -> bool {
    match stage {
        Value::Null => false,
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => {
            if map.is_empty() {
                return false;
            }
            let has_new_shape = map.contains_key("overview")
                || map
                    .get("schema_version")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    >= 2;
            !has_new_shape
        }
        _ => false,
    }
}

/// 判断整个会话 JSON 的 `super_compressed` 是否为旧形状。
pub fn super_value_is_legacy(session: &Value) -> bool {
    session
        .get("super_compressed")
        .is_some_and(stage_value_is_legacy)
}

/// super_compressed 反序列化：
/// null / 空数组 []（Python 旧数据）→ None；
/// 含 overview/schema_version≥2 的对象 → SuperChunk；
/// 其余对象（旧超级压缩块）→ CompressedChunk → SuperChunk::from_legacy。
fn deserialize_super_compressed<'de, D>(d: D) -> Result<Option<SuperChunk>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(d)?;
    match value {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Array(arr) if arr.is_empty() => Ok(None),
        serde_json::Value::Array(arr) => {
            // 极旧 Python 数据偶尔把块数组放在这里，取最后一个当摘要
            let Some(last) = arr.into_iter().last() else {
                return Ok(None);
            };
            Ok(non_empty_stage(legacy_to_super(last).map_err(serde::de::Error::custom)?))
        }
        serde_json::Value::Object(_) => {
            let stage = if !stage_value_is_legacy(&value) {
                serde_json::from_value::<SuperChunk>(value).map_err(serde::de::Error::custom)?
            } else {
                legacy_to_super(value).map_err(serde::de::Error::custom)?
            };
            Ok(non_empty_stage(stage))
        }
        _ => Err(serde::de::Error::custom(
            "super_compressed 期望对象或空数组",
        )),
    }
}

fn legacy_to_super(value: serde_json::Value) -> Result<SuperChunk, serde_json::Error> {
    let legacy = serde_json::from_value::<CompressedChunk>(value)?;
    Ok(SuperChunk::from_legacy(legacy))
}

/// 空阶段记忆等价于 None，避免旧 `{}` 数据把空会话误判为“有记忆”。
fn non_empty_stage(stage: SuperChunk) -> Option<SuperChunk> {
    (!stage.is_empty()).then_some(stage)
}

/// 会话请求统计（provider 返回的真实用量，作为下一次请求的锚点）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionStats {
    /// 最近一次真实请求的 input_tokens
    #[serde(default)]
    pub last_input_tokens: usize,
    /// 最近一次真实请求的 output_tokens
    #[serde(default)]
    pub last_output_tokens: usize,
    /// 最近一次请求使用的模型
    #[serde(default)]
    pub last_model: String,
    /// 最近一次请求时间（RFC 3339）
    #[serde(default)]
    pub last_request_at: String,
}

/// 工具结果 artifact 引用：会话里只存预览，全文留在 artifacts/{session_id}/{id}.txt
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactRef {
    /// 逻辑 id，写入预览末尾的 `[完整结果: artifact:{id}]`
    pub id: String,
    /// 全文的字符数
    pub chars: usize,
    /// 全文的字节数
    pub bytes: usize,
}

/// 会话文件结构（current/{channel}.json 与 history/{id}/index.json 的内容）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionData {
    pub id: String,
    pub status: SessionStatus,
    /// 会话标题（归档时由首条 user 消息截断生成，空则前端回退时间戳）
    #[serde(default)]
    pub title: String,
    /// 已压缩轮数（下一普通块的 chunk 编号）
    #[serde(default)]
    pub compress_round: usize,
    #[serde(default)]
    pub compressed: Vec<CompressedChunk>,
    /// 阶段记忆（0 或 1 个）：旧普通块滚动合并后的整体叙事
    /// 反序列化兼容 Python 旧数据 `[]` 与旧超级压缩块结构
    #[serde(default, deserialize_with = "deserialize_super_compressed")]
    pub super_compressed: Option<SuperChunk>,
    /// 当前未压缩的消息（user/assistant/tool 平铺）
    #[serde(default)]
    pub messages: Vec<Message>,
    /// 最近一次请求的统计与估算校准
    #[serde(default)]
    pub stats: SessionStats,
}

impl SessionData {
    /// 空会话（inactive，未初始化 / 归档重置）
    pub fn empty() -> Self {
        Self {
            id: String::new(),
            status: SessionStatus::Inactive,
            title: String::new(),
            compress_round: 0,
            compressed: Vec::new(),
            super_compressed: None,
            messages: Vec::new(),
            stats: SessionStats::default(),
        }
    }

    /// 新建活跃会话（id = {channel}_{timestamp}）
    pub fn new_active(id: String) -> Self {
        // 初始标题 = id 的时间戳部分（去掉 {channel}_ 前缀），归档时若未手动改名则被首条消息覆盖
        let title = super::session_timestamp(&id).to_string();
        Self {
            id,
            status: SessionStatus::Active,
            title,
            compress_round: 0,
            compressed: Vec::new(),
            super_compressed: None,
            messages: Vec::new(),
            stats: SessionStats::default(),
        }
    }
}

/// 会话列表元信息（list_sessions 返回）
#[derive(Debug, Clone, Serialize)]
pub struct SessionMeta {
    pub id: String,
    pub title: String,
    pub status: SessionStatus,
    /// 创建时间（epoch 秒，由 id 时间戳解析，供前端时间分组）
    pub created_at: i64,
}

/// 渐进式加载历史块的结果（load_session_history 命令返回）
#[derive(Debug, Clone, Serialize)]
pub struct LoadHistoryResult {
    /// 本次返回的块号；None 表示无更早历史可加载
    pub chunk: Option<u64>,
    pub messages: Vec<Message>,
    /// 是否还有比本块更早的块（前端据此决定是否继续显示加载入口）
    pub has_earlier: bool,
}

/// 一条会话消息（判别联合：user/assistant/tool 结构各异，对齐 OpenAI 消息模型）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum Message {
    /// 用户输入（只有正文，无思考/用量）
    User {
        time: String,
        content: String,
        /// 来源元信息（字段名沿用 meta 以兼容旧文件）：飞书消息带 message_id /
        /// chat_id / chat_type / sender_id，附件快照放在 extra 的 attachments 里。
        /// 桌面端没有渠道来源时仍会写入 desktop/owner 的默认 origin。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        meta: Option<MessageOrigin>,
    },
    /// 智能体回复（对齐 OpenAI assistant 消息：正文 + 思考 + 工具调用 + 用量）
    Assistant {
        time: String,
        content: String,
        /// 思考过程（DeepSeek reasoning_content，非空才落盘）
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
        /// 本轮发起的工具调用（无则省略；arguments 为 JSON 对象）
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_calls: Option<Vec<ToolCall>>,
        #[serde(default)]
        token_usage: TokenUsage,
        /// 生成该回复的模型名（供各模型 token 报表归集）
        #[serde(default)]
        model: String,
        /// 只供前端归组/回复路由，不进入模型上下文
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<MessageOrigin>,
    },
    /// 工具执行结果（对齐 OpenAI tool 消息；大结果 content 存预览，全文见 artifact）
    Tool {
        time: String,
        tool_call_id: String,
        name: String,
        /// 本次调用的参数（JSON 对象，自包含；旧数据缺失时反序列化为 Null）
        #[serde(default)]
        arguments: serde_json::Value,
        success: bool,
        /// 细分执行状态；旧消息仅记录 success。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<ToolExecutionStatus>,
        content: String,
        /// 大体积结果落盘后的引用；短结果或旧数据为 None
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artifact: Option<ArtifactRef>,
        /// 历史模型上下文可选用的纯文本；content 仍保留原始预览。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_projection: Option<String>,
        /// 只供前端归组/回复路由，不进入模型上下文
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<MessageOrigin>,
    },
}

/// 当前会话上下文用量（get_context_usage 命令返回）
#[derive(Debug, Clone, Serialize)]
pub struct ContextUsage {
    /// 最近有效请求的 input + output；无有效锚点时估算当前上下文。
    pub used_tokens: usize,
    /// 当前预算触发线（input_budget × compress_trigger_ratio，受旧绝对阈值约束）。
    pub threshold: usize,
    pub estimated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::context::{estimate_text_tokens, render_memory_block};

    #[test]
    fn tool_message_status_round_trips_and_is_optional_for_legacy_data() {
        let legacy = serde_json::json!({
            "role": "tool",
            "time": "2026-12-15-10:00:00",
            "tool_call_id": "call_1",
            "name": "test_tool",
            "success": false,
            "content": "result"
        });
        let mut message: Message = serde_json::from_value(legacy).unwrap();
        assert!(matches!(
            &message,
            Message::Tool {
                status: None,
                success: false,
                ..
            }
        ));
        assert!(serde_json::to_value(&message)
            .unwrap()
            .get("status")
            .is_none());

        if let Message::Tool { status, .. } = &mut message {
            *status = Some(ToolExecutionStatus::Uncertain);
        }
        let encoded = serde_json::to_value(&message).unwrap();
        let decoded: Message = serde_json::from_value(encoded).unwrap();
        assert!(matches!(
            decoded,
            Message::Tool {
                status: Some(ToolExecutionStatus::Uncertain),
                success: false,
                ..
            }
        ));
    }

    #[test]
    fn tool_message_projection_round_trips_as_optional_plain_text() {
        let mut encoded = serde_json::json!({
            "role": "tool",
            "time": "2026-12-15-10:00:00",
            "tool_call_id": "call_1",
            "name": "test_tool",
            "success": true,
            "content": "预览"
        });
        for value in [encoded.clone(), {
            let mut value = encoded.clone();
            value["model_projection"] = Value::Null;
            value
        }] {
            let message: Message = serde_json::from_value(value).unwrap();
            assert!(matches!(
                &message,
                Message::Tool {
                    model_projection: None,
                    ..
                }
            ));
            assert!(serde_json::to_value(message)
                .unwrap()
                .get("model_projection")
                .is_none());
        }

        encoded["model_projection"] = Value::String("纯文本\n投影".into());
        let message: Message = serde_json::from_value(encoded).unwrap();
        let encoded = serde_json::to_value(message).unwrap();
        assert_eq!(encoded["model_projection"], "纯文本\n投影");
        assert_eq!(encoded["content"], "预览");
    }

    #[test]
    fn normalize_cleans_and_derives_title() {
        let mut chunk = CompressedChunk {
            chunk: "1".to_string(),
            summary: vec![
                "  1. 用户讨论了压缩方案  ".to_string(),
                "用户讨论了压缩方案".to_string(),
                "无".to_string(),
            ],
            facts: vec!["长期使用 DeepSeek".to_string()],
            ..Default::default()
        };
        chunk.normalize();
        assert_eq!(chunk.schema_version, 2);
        assert_eq!(chunk.title, "用户讨论了压缩方案");
        assert_eq!(chunk.summary, vec!["用户讨论了压缩方案"]);
        assert_eq!(chunk.keywords, vec!["用户讨论了压缩方案"]);
    }

    #[test]
    fn embed_text_respects_embedding_limit() {
        let mut chunk = CompressedChunk {
            chunk: "1".to_string(),
            title: "主题".to_string(),
            summary: vec!["字".repeat(120); 3],
            keywords: (0..12).map(|i| format!("关键词{i}")).collect(),
            ..Default::default()
        };
        chunk.normalize();
        assert!(chunk.embed_text().chars().count() <= 451);
        assert!(chunk.index_text().chars().count() <= 1800);
    }

    #[test]
    fn brief_text_stays_within_budget() {
        let mut chunk = CompressedChunk {
            chunk: "1".to_string(),
            title: "主题".to_string(),
            summary: vec!["字".repeat(120); 3],
            open_tasks: vec!["任务".repeat(50); 6],
            keywords: (0..12).map(|i| format!("关键词{i}")).collect(),
            facts: vec!["事实".repeat(40); 8],
            decisions: vec!["决定".repeat(50); 6],
            ..Default::default()
        };
        chunk.normalize();
        assert!(chunk.body_chars() <= 1800);
        let brief = chunk.brief_text(crate::session::context::CHUNK_BRIEF_TOKENS);
        assert!(estimate_text_tokens(&brief) <= crate::session::context::CHUNK_BRIEF_TOKENS);
    }

    #[test]
    fn legacy_super_chunk_is_converted_by_shape() {
        let value = serde_json::json!({
            "id": "main_2026-11-01-10_00_00",
            "status": "inactive",
            "super_compressed": {
                "chunk": "merged_1_3",
                "summary": ["旧超级摘要"],
                "facts": ["长期事实"],
                "decisions": ["旧决定"],
                "open_tasks": ["未完成任务"],
                "tool_outcomes": ["应丢弃"],
                "keywords": ["旧关键词"],
                "time_range": "2026-11-01 ~ 2026-11-03"
            }
        });
        let data: SessionData = serde_json::from_value(value).unwrap();
        let stage = data.super_compressed.unwrap();
        assert_eq!(stage.schema_version, 2);
        assert_eq!(stage.chunk, "merged_1_3");
        assert_eq!(stage.overview, vec!["旧超级摘要"]);
        assert!(stage.durable_facts.iter().any(|s| s == "旧决定"));
        assert_eq!(stage.threads[0].topic, "未完成任务");
        assert!(!stage.durable_facts.iter().any(|s| s == "应丢弃"));
    }

    #[test]
    fn memory_block_has_fixed_shape() {
        let mut data = SessionData::empty();
        data.compressed = vec![CompressedChunk {
            chunk: "1".to_string(),
            title: "块一".to_string(),
            summary: vec!["摘要".to_string()],
            keywords: vec!["关键词".to_string()],
            ..Default::default()
        }];
        data.super_compressed = Some(SuperChunk {
            chunk: "merged_1_2".to_string(),
            title: "阶段".to_string(),
            overview: vec!["阶段综述".to_string()],
            keywords: vec!["阶段词".to_string()],
            ..Default::default()
        });
        let block = render_memory_block(&data, 5);
        assert!(block.contains("[阶段记忆]"));
        assert!(block.contains("[近期摘要]"));
        assert!(block.contains("- 块 1"));
        // 空字段不出现
        assert!(!block.contains("工具结果"));
        assert!(!block.contains("未完成："));
    }

    #[test]
    fn super_brief_stays_within_budget() {
        let mut stage = SuperChunk {
            chunk: "merged_1_9".to_string(),
            title: "阶段".to_string(),
            overview: vec!["综述".repeat(200); 4],
            durable_facts: vec!["事实".repeat(40); 10],
            threads: (0..6)
                .map(|i| MemoryThread {
                    topic: format!("线索{i}"),
                    state: "进行中".repeat(15),
                })
                .collect(),
            keywords: (0..20).map(|i| format!("关键词{i}")).collect(),
            ..Default::default()
        };
        stage.normalize();
        let brief = stage.brief_text(crate::session::context::SUPER_BRIEF_TOKENS);
        assert!(estimate_text_tokens(&brief) <= crate::session::context::SUPER_BRIEF_TOKENS);
    }
}
