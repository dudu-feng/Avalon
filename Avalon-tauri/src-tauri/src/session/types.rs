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
    Wecom,
    Task,
}

impl MessageSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Desktop => "桌面",
            Self::Feishu => "飞书",
            Self::Qq => "QQ",
            Self::Wecom => "企业微信",
            Self::Task => "定时任务",
        }
    }

    /// 渠道前缀：feishu / qq；桌面与任务没有渠道前缀
    pub fn channel_prefix(self) -> Option<&'static str> {
        match self {
            Self::Feishu => Some("feishu"),
            Self::Qq => Some("qq"),
            Self::Wecom => Some("wecom"),
            _ => None,
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "desktop" | "app" => Some(Self::Desktop),
            "feishu" => Some(Self::Feishu),
            "qq" => Some(Self::Qq),
            "wecom" => Some(Self::Wecom),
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
    /// 仅企微使用的机器人身份，不能从当前配置补齐旧记录。
    pub bot_id: Option<String>,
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
            bot_id: None,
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

    pub(crate) fn platform_sender(&self) -> Option<&str> {
        crate::channel::contact::raw_sender_id(self.source.channel_prefix()?, self.sender_id.as_deref()?)
    }

    /// 通讯录键始终包含渠道范围；企微额外包含机器人范围。
    pub(crate) fn contact_id(&self) -> Option<String> {
        let user = self.platform_sender()?;
        if self.source == MessageSource::Wecom {
            crate::channel::contact::wecom_contact_id(self.bot_id.as_deref()?, user)
        } else {
            Some(format!("{}:{user}", self.source.channel_prefix()?))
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
            "模型请求失败，服务拒绝授权，请检查模型凭据和访问权限。",
            "模型请求失败，服务响应超时。",
            "模型请求失败，服务限流或额度不足。",
            "模型请求失败，模型服务暂时异常。",
            "模型请求失败，服务未接受请求。",
            "模型请求失败，等待模型响应超时。",
            "模型请求失败，无法连接模型服务。",
            "模型请求失败，读取响应流时中断。",
            "模型工具调用未正常结束，本轮调用未执行，登记的附件未发送。",
            "模型回复未正常结束，本轮登记的附件未发送。",
            "模型回复未正常结束，以上是部分回复。",
            "附件保存失败，本轮登记的附件未发送",
            "本轮工具调用均已被阻止，请查看工具结果并核对上次执行情况。",
            "本轮上下文超出模型输入预算。",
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
            ("bot_id", &self.bot_id),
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
            bot_id: take_string(&mut map, "bot_id"),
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
                "source", "trust", "run_id", "bot_id", "chat_id", "chat_type", "sender_id", "sender_name",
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
    /// 0/1 = 旧数据，2 = 旧结构化摘要，3 = 精简事件块（磁盘用 to_v3_value）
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
        std::iter::once(&self.title)
            .chain(&self.summary)
            .chain(&self.keywords)
            .map(|s| s.trim())
            .find(|s| !s.is_empty())
            .unwrap_or_default()
            .chars()
            .take(30)
            .collect()
    }

    /// 显式磁盘投影，不改变通用 serde；旧正文只搬移，绝不套用模型生成预算。
    /// 局部序号与 raw 的实际归属、长度由维护层在转换前核实。
    pub(crate) fn to_v3_value(&self) -> anyhow::Result<Value> {
        anyhow::ensure!(self.schema_version <= 3, "未知普通块版本");
        anyhow::ensure!(
            self.chunk.parse::<usize>().is_ok_and(|n| n > 0 && n.to_string() == self.chunk),
            "普通块编号无效"
        );
        anyhow::ensure!(self.merged_from_chunks.is_empty(), "普通块存在未核验的合并来源");
        anyhow::ensure!(self.source_message_ids.len() <= 1, "普通块存在多个消息范围");
        validate_local_ids(&self.source_message_ids)?;
        let mut summary: Vec<_> = nonblank(&self.summary)
            .chain(nonblank(&self.tool_outcomes))
            .collect();
        anyhow::ensure!(!summary.is_empty(), "普通块缺少摘要");
        let mut title = self.title.trim();
        if title.is_empty() {
            title = summary[0].trim();
        } else if title.chars().count() > 30 && !summary.contains(&title) {
            // v2 的省略号可能使标题达到 31 字；正文保留整个旧标题。
            summary.push(title);
        }
        let mut facts: Vec<_> = nonblank(&self.facts).map(str::to_owned).collect();
        facts.extend(nonblank(&self.decisions).map(|d| format!("已决定：{d}")));
        // 12 个的上限只用于新摘要生成，迁移和后续写回都保留历史关键词。
        let keywords: Vec<_> = nonblank(&self.keywords).collect();
        let title: String = title.chars().take(30).collect();
        let mut value = serde_json::json!({
            "schema_version": 3, "chunk": self.chunk, "title": title.trim_end(),
            "summary": summary, "keywords": keywords, "facts": facts,
            "open_tasks": nonblank(&self.open_tasks).collect::<Vec<_>>(),
        });
        finish_v3_value(&mut value, self.time_range.as_deref())?;
        Ok(value)
    }

    /// 语义输入按字符而非 token 计费，不截断条件、否定或文件名。
    pub fn embed_text(&self) -> String {
        self.render_excerpt(450, true)
    }

    /// 首行留给无字面匹配的卡片；标题也入 BM25，关键词另行加权。
    /// 旧合并摘要仅有标题不算有效正文。展示预算不限制索引与全文回读。
    pub fn index_text(&self) -> String {
        let mut lines: Vec<_> = nonblank(&self.summary)
            .chain(nonblank(&self.tool_outcomes))
            .chain(nonblank(&self.facts))
            .chain(nonblank(&self.decisions))
            .chain(nonblank(&self.open_tasks))
            .collect();
        let title = self.title.trim();
        if !lines.is_empty() && !title.is_empty() && !lines.contains(&title) {
            lines.insert(1, title);
        }
        lines.join("\n")
    }

    pub fn brief_text(&self, max_tokens: usize) -> String {
        self.render_excerpt(max_tokens, false)
    }

    fn render_excerpt(&self, limit: usize, embedding: bool) -> String {
        let mut text = Excerpt::new(limit, embedding);
        let mut summary = nonblank(&self.summary).chain(nonblank(&self.tool_outcomes));
        let first = summary.next().unwrap_or_default();
        let title = self.effective_title();
        let shown = !first.contains(&title) && text.push("标题：", &title);
        if !text.push_main("摘要：", first) && !shown {
            text.push("标题：", &title);
        }
        for decision in nonblank(&self.decisions) {
            text.push("决定：", decision);
        }
        for fact in nonblank(&self.facts).filter(|s| important_fact(s)) {
            text.push("事实：", fact);
        }
        if embedding {
            for keyword in nonblank(&self.keywords).take(12) {
                text.push("", keyword);
            }
        }
        for task in nonblank(&self.open_tasks) {
            text.push("当时未完成（以后续消息为准）：", task);
        }
        for fact in nonblank(&self.facts).filter(|s| !important_fact(s)) {
            text.push("事实：", fact);
        }
        for item in summary {
            text.push("摘要：", item);
        }
        text.body
    }

    /// 仅用于 v2 兼容路径，不能对已有 v3 正文重套旧预算或补造关键词。
    pub fn normalize(&mut self) {
        if self.schema_version >= 3 {
            return;
        }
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
        if self.schema_version >= 3 {
            return false;
        }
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
    /// 会话的阶段只能覆盖已滚出的连续前缀，不能从 merged_ 名称反推来源。
    pub(crate) fn validate_sources(&self) -> anyhow::Result<()> {
        let refs = &self.merged_from_chunks;
        anyhow::ensure!(
            !refs.is_empty()
                && self.chunk == format!("merged_1_{}", refs.len())
                && refs.iter().enumerate().all(|(i, n)| *n == (i + 1).to_string()),
            "阶段来源缺失、不连续或与块号不符"
        );
        Ok(())
    }

    fn overview_with_title(&self) -> Vec<String> {
        let mut items: Vec<_> = nonblank(&self.overview).map(str::to_owned).collect();
        let title = self.title.trim();
        if !title.is_empty() && !items.iter().any(|s| s.contains(title)) {
            if let Some(first) = items.first_mut() {
                *first = format!("{title}：{first}");
            } else {
                items.push(title.to_owned());
            }
        }
        items
    }

    pub(crate) fn to_v3_value(&self) -> anyhow::Result<Value> {
        anyhow::ensure!(self.schema_version <= 3, "未知阶段版本");
        self.validate_sources()?;
        validate_local_ids(&self.source_message_ids)?;
        let mut overview = self.overview_with_title();
        anyhow::ensure!(!overview.is_empty(), "阶段缺少概述");
        anyhow::ensure!(
            self.threads.iter().all(|t| !t.topic.trim().is_empty() && !t.state.trim().is_empty()),
            "阶段线索缺少主题或状态"
        );
        // 旧阶段可能只在关键词中保留专名。按首次出现顺序保留，避免把关联词写成事实。
        let mut seen = std::collections::HashSet::new();
        let mut related = Vec::new();
        for word in nonblank(&self.keywords)
            .map(str::trim)
            .filter(|w| seen.insert(*w))
        {
            // v2 可能把旧标题或概述裁成 20 字加省略号，作为兜底关键词。
            let covered = std::iter::once(&self.title)
                .chain(overview.first())
                .chain(&self.overview)
                .chain(&self.durable_facts)
                .any(|s| s.contains(word) || clip_chars(s.trim(), 20) == word)
                || self
                    .threads
                    .iter()
                    .any(|t| t.topic.contains(word) || t.state.contains(word));
            if !covered {
                related.push(word);
            }
        }
        if !related.is_empty() {
            overview.push(format!("相关词：{}", related.join("、")));
        }
        let mut value = serde_json::json!({
            "schema_version": 3, "chunk": self.chunk, "merged_from_chunks": self.merged_from_chunks,
            "overview": overview, "durable_facts": nonblank(&self.durable_facts).collect::<Vec<_>>(),
            "threads": self.threads,
        });
        finish_v3_value(&mut value, self.time_range.as_deref())?;
        Ok(value)
    }

    pub fn brief_text(&self, max_tokens: usize) -> String {
        let mut text = Excerpt::new(max_tokens, false);
        let overview = self.overview_with_title();
        if let Some(first) = overview.first() {
            text.push_main("- 早期主线：", first);
        }
        for fact in nonblank(&self.durable_facts).filter(|s| important_fact(s)) {
            text.push("- 长期事实：", fact);
        }
        for thread in &self.threads {
            let topic = thread.topic.trim();
            let state = thread.state.trim();
            let line = match (topic.is_empty(), state.is_empty()) {
                (false, false) => format!("{topic}：{state}"),
                (false, true) => topic.to_string(),
                (true, false) => state.to_string(),
                _ => continue,
            };
            text.push("- 当时未完结（以后续消息为准）：", &line);
        }
        for fact in nonblank(&self.durable_facts).filter(|s| !important_fact(s)) {
            text.push("- 长期事实：", fact);
        }
        for item in overview.iter().skip(1) {
            text.push("- 主线：", item);
        }
        text.body
    }

    /// 旧版阶段规范化。v3 不再生成独立标题或关键词。
    pub fn normalize(&mut self) {
        if self.schema_version >= 3 {
            return;
        }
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
        if self.schema_version >= 3 {
            return false;
        }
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

fn nonblank(items: &[String]) -> impl Iterator<Item = &str> {
    items.iter().map(String::as_str).filter(|s| !s.trim().is_empty())
}

fn validate_local_ids(ids: &[String]) -> anyhow::Result<()> {
    for id in ids {
        anyhow::ensure!(
            id.strip_prefix("#1..#").and_then(|n| n.parse::<usize>().ok())
                .is_some_and(|n| n > 0 && *id == format!("#1..#{n}")),
            "存在不能省略的独立消息来源"
        );
    }
    Ok(())
}

fn finish_v3_value(value: &mut Value, range: Option<&str>) -> anyhow::Result<()> {
    if let Some(range) = range.filter(|r| !r.trim().is_empty()) {
        let (start, end) = super::compress::parse_time_range(range)
            .ok_or_else(|| anyhow::anyhow!("压缩块日期范围无效"))?;
        value["time_range"] = Value::String(super::compress::format_time_range(start, end));
    }
    value.as_object_mut().unwrap().retain(|_, v| !v.as_array().is_some_and(Vec::is_empty));
    Ok(())
}

/// 新提示要求把决定和限制排在前面；旧块中的明确限制也优先展示。
fn important_fact(s: &str) -> bool {
    ["决定", "已定", "撤销", "约束", "限制", "禁止", "不", "仅", "必须", "允许", "需要", "不得", "勿"]
        .iter().any(|word| s.contains(*word))
}

/// 完整条目试放，不合预算就跳过该条，继续尝试后面的短项。
struct Excerpt {
    body: String,
    limit: usize,
    embedding: bool,
}

impl Excerpt {
    fn new(limit: usize, embedding: bool) -> Self {
        Self { body: String::new(), limit, embedding }
    }

    // 旧数据首条可能是一整段，放不下时只取完整首句，不按字符强截。
    fn push_main(&mut self, label: &str, item: &str) -> bool {
        if self.push(label, item) {
            return true;
        }
        let first = item.split_inclusive(['。', '！', '？', '\n']).next().unwrap_or_default();
        first.len() < item.len() && self.push(label, first)
    }

    fn push(&mut self, label: &str, item: &str) -> bool {
        let item = item.trim();
        if item.is_empty() || self.limit == 0 {
            return false;
        }
        let before = self.body.len();
        if before > 0 {
            self.body.push('\n');
        }
        if !self.embedding {
            self.body.push_str(label);
        }
        self.body.push_str(item);
        let cost = if self.embedding {
            self.body.chars().count()
        } else {
            super::context::estimate_text_tokens(&self.body)
        };
        if cost > self.limit {
            self.body.truncate(before);
            return false;
        }
        true
    }
}

#[cfg(test)]
mod v3_chunk_tests {
    use super::*;
    use crate::session::context::estimate_text_tokens;
    use serde_json::json;

    #[test]
    fn event_projection_preserves_late_results_and_legacy_serde() {
        let long = "正文".repeat(1200);
        let chunk: CompressedChunk = serde_json::from_value(json!({
            "schema_version":2, "chunk":8, "title":"独有主题", "summary":["完成",long],
            "facts":["旧事实"], "decisions":["不自动发送","不自动发送"],
            "tool_outcomes":["output-8.log E808"], "source_message_ids":["#1..#6"],
            "keywords":["K-8"], "open_tasks":[], "token_count":3300
        })).unwrap();
        let value = chunk.to_v3_value().unwrap();
        assert_eq!(value, json!({
            "schema_version":3, "chunk":"8", "title":"独有主题", "summary":["完成",long,"output-8.log E808"],
            "facts":["旧事实","已决定：不自动发送","已决定：不自动发送"], "keywords":["K-8"]
        }));
        assert_eq!(serde_json::to_value(&chunk).unwrap()["token_count"], 3300);
        let mut loaded: CompressedChunk = serde_json::from_value(value.clone()).unwrap();
        loaded.normalize();
        assert!(!loaded.backfill_v2());
        assert_eq!(loaded.to_v3_value().unwrap(), value);
        let body = loaded.index_text();
        assert_eq!(body.lines().next(), Some("完成"));
        for term in ["独有主题", "不自动发送", "output-8.log E808"] {
            assert!(body.contains(term));
            assert!(loaded.embed_text().contains(term));
        }
        assert!(loaded.embed_text().chars().count() <= 450);
        assert!(loaded.embed_text().contains("K-8"));
        assert!(!loaded.brief_text(450).contains("K-8"));
    }

    #[test]
    fn stage_projection_preserves_unique_keywords_and_checks_sources() {
        let mut stage: SuperChunk = serde_json::from_value(json!({
            "schema_version":2, "chunk":"merged_1_2", "merged_from_chunks":["1","2"],
            "title":"项目甲", "overview":["实现验证"], "keywords":["项目甲"],
            "source_message_ids":["#1..#2","#1..#4"], "token_count":99, "generation":2
        })).unwrap();
        let value = stage.to_v3_value().unwrap();
        assert_eq!(value, json!({
            "schema_version":3, "chunk":"merged_1_2", "merged_from_chunks":["1","2"],
            "overview":["项目甲：实现验证"]
        }));
        let loaded: SuperChunk = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(loaded.to_v3_value().unwrap(), value);
        let long = "旧阶段专名".repeat(30);
        stage.overview = vec!["概述".repeat(20)];
        stage.durable_facts.push("保留事实".into());
        stage.threads.push(MemoryThread {
            topic: "线索".into(),
            state: "待办".into(),
        });
        stage.keywords.extend([
            clip_chars(&stage.overview[0], 20),
            "事实".into(),
            "线索".into(),
            "待办".into(),
            " 专名 ".into(),
            long.clone(),
            "专名".into(),
            " ".into(),
        ]);
        let value = stage.to_v3_value().unwrap();
        assert_eq!(
            value["overview"],
            json!([
                format!("项目甲：{}", stage.overview[0]),
                format!("相关词：专名、{long}")
            ])
        );
        assert!(value.get("keywords").is_none());
        let loaded: SuperChunk = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(loaded.to_v3_value().unwrap(), value);
        for refs in [vec![], vec!["1"], vec!["2", "1"], vec!["1", "1"], vec!["1", "3"]] {
            stage.merged_from_chunks = refs.into_iter().map(str::to_string).collect();
            assert!(stage.to_v3_value().is_err());
        }
    }

    #[test]
    fn event_refuses_conflicting_or_independent_sources() {
        let mut chunk: CompressedChunk = serde_json::from_value(json!({
            "chunk":"1", "summary":["摘要"], "merged_from_chunks":["1"]
        })).unwrap();
        assert!(chunk.to_v3_value().is_err());
        chunk.merged_from_chunks.clear();
        for id in ["external", "#1..#0", "#1..#03", "#2..#3"] {
            chunk.source_message_ids = vec![id.into()];
            assert!(chunk.to_v3_value().is_err());
        }
    }

    #[test]
    fn budget_skips_oversize_entries_but_keeps_conditions_and_historical_tasks() {
        let chunk = CompressedChunk {
            title: "配对验证".into(),
            summary: vec!["配对验证".into(), "成果".repeat(200)],
            facts: vec!["不能".repeat(400), "仅允许本地，不得外发".into()],
            open_tasks: vec!["检查旧记录".into()],
            ..Default::default()
        };
        let brief = chunk.brief_text(75);
        assert_eq!(brief.matches("配对验证").count(), 1);
        assert!(brief.contains("仅允许本地，不得外发"));
        assert!(!brief.contains("不能"));
        assert!(brief.contains("当时未完成") && brief.contains("检查旧记录"));
        assert!(estimate_text_tokens(&brief) <= 75);
        assert!(chunk.brief_text(0).is_empty());
        let stage = SuperChunk {
            overview: vec![format!("更新完成。{}", "细节".repeat(500)), "其他主线".into()],
            durable_facts: vec!["超长".repeat(500), "禁止重试".into()],
            keywords: vec!["不展示的锚点".into()],
            ..Default::default()
        };
        let brief = stage.brief_text(70);
        for term in ["更新完成。", "禁止重试", "其他主线"] {
            assert!(brief.contains(term));
        }
        assert!(!brief.contains("不展示的锚点"));
        assert!(estimate_text_tokens(&brief) <= 70);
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
pub(crate) fn deserialize_super_compressed<'de, D>(d: D) -> Result<Option<SuperChunk>, D::Error>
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

/// 执行时保留原参数，持久化和公开展示只使用脱敏副本。
pub(crate) fn visible_tool_arguments(name: &str, arguments: &Value) -> Value {
    if name == "create_reply_file" {
        serde_json::json!({"name": arguments.get("name").and_then(Value::as_str)})
    } else if name == "install_skill" {
        let mut public = arguments.clone();
        if let Some(Value::String(link)) = public.get_mut("url") {
            *link = match url::Url::parse(link) {
                Ok(mut parsed) => {
                    let _ = parsed.set_username("");
                    let _ = parsed.set_password(None);
                    parsed.set_query(None);
                    parsed.set_fragment(None);
                    parsed.to_string()
                }
                Err(_) => "[链接无法安全展示]".into(),
            };
        }
        public
    } else {
        arguments.clone()
    }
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
    /// 引擎和 IPC 兼容视图；磁盘格式由 store::turns 统一写入。
    #[serde(default, alias="turns", deserialize_with="super::store::turns::deserialize_messages")]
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
