// 配置协议类型
//
// 与后端 config/types.rs 的 serde 序列化严格对齐（snake_case）。
// 注意：config_path 被后端 #[serde(skip)]，前端不可见、也不需回传。

export type EmbeddingMode = 'local' | 'api';
export type EmbeddingLoadMode = 'lazy' | 'eager';
export type SearchMode = 'semantic' | 'keyword' | 'hybrid';
export type ToolContextMode = 'off' | 'observe' | 'auto';
export type VectorBackend = 'memory' | 'sqlite';
export type FeishuSessionMode = 'isolated' | 'unified';
export type QqBackend = 'official' | 'onebot';
export type QqSessionMode = 'isolated' | 'unified';
export type ObserveMode = 'always' | 'lazy';

/** 本地 OCR 配置，对应后端 [vision.ocr] */
export interface OcrConfig {
  enabled: boolean;
  /** none | onnx */
  engine: string;
  /** 文本置信度达到该值才允许跳过 VLM */
  min_confidence: number;
  /** 模型目录；空字符串 = 数据目录/models/ocr */
  model_dir: string;
  /** 方向分类器：倒置（180°）文本行先转正再识别；需 cls.onnx */
  use_angle_cls: boolean;
  /** 判定倒置的概率阈值 */
  cls_threshold: number;
}

/** 视觉输入配置，对应后端 [vision] */
export interface VisionConfig {
  enabled: boolean;
  /** 视觉模型，指向 models[].name；留空 = 活跃模型（前提 supports_vision） */
  model: string;
  observe_mode: ObserveMode;
  max_edge: number;
  max_bytes: number;
  jpeg_quality: number;
  /** OpenAI 兼容 image_url.detail：auto / low / high；留空则不传 */
  detail: string;
  timeout_secs: number;
  concurrency: number;
  cache_ttl_days: number;
  /** 首次向某个视觉模型发送图片前弹确认；关闭后直接发送 */
  confirm_before_send: boolean;
  ocr: OcrConfig;
}

/** 飞书渠道配置。app_secret 敏感，可被环境变量 AVALON_FEISHU_APP_SECRET 覆盖 */
export interface FeishuConfig {
  reply_attachments: boolean;
  enabled: boolean;
  app_id: string;
  app_secret: string;
  domain: string;
  group_require_mention: boolean;
  /** 是否向触发者展示模型返回的思考与工具过程；不区分主人和非主人，默认关闭 */
  show_thinking: boolean;
  allow_users: string[];
  session_mode: FeishuSessionMode;
  /**
   * 收到图片消息后、等用户说明意图前发送的询问文本。
   * 留空 = 不询问，收到图片立即交给模型处理
   */
  image_ack_text: string;
  /** 以下为进度表情，值须是飞书 emoji_type 枚举（OnIt / DONE / ERROR…），留空 = 关闭 */
  queued_reaction: string;
  processing_reaction: string;
  done_reaction: string;
  failed_reaction: string;
  rejected_reaction: string;
}

/** QQ 开放平台官方机器人配置，对应 [qq.official] */
export interface QqOfficialConfig {
  reply_attachments: boolean;
  app_id: string;
  /** 敏感，可被环境变量 AVALON_QQ_APP_SECRET 覆盖 */
  app_secret: string;
  /** true = sandbox.api.sgroup.qq.com；false = api.bot.qq.com */
  sandbox: boolean;
  /** 群聊 + 单聊消息事件 = 1 << 25 = 33554432 */
  intents: number;
  /** C2C 是否尝试原生流式。群聊始终非流式；关闭仅用于排障 */
  stream_c2c: boolean;
  timeout_secs: number;
}

/** 企业微信智能机器人配置，对应后端 [wecom]。secret 为敏感凭据。 */
export interface WecomConfig {
  enabled: boolean;
  bot_id: string;
  secret: string;
  /** 是否展示模型返回的思考文本与公开工具进度；默认关闭 */
  show_thinking: boolean;
  reply_attachments: boolean;
}

/** 渠道当前主人绑定与一次性配对状态（飞书、QQ、企业微信统一）。 */
export interface ChannelBinding {
  bound: boolean;
  owner_id: string | null;
  code: string | null;
  expires_in: number;
}

/** 兼容旧命名；与企业微信同结构。 */

/** OneBot 11 预留配置。代码未实现，设置页只展示、不启用 */
export interface QqOnebotConfig {
  ws_url: string;
  /** 敏感，可被环境变量 AVALON_QQ_ONEBOT_TOKEN 覆盖 */
  access_token: string;
  self_id: number;
}

/** QQ 渠道配置，对应后端 [qq] */
export interface QqConfig {
  enabled: boolean;
  backend: QqBackend;
  session_mode: QqSessionMode;
  /** 群聊是否只响应 @ 机器人的消息 */
  group_require_mention: boolean;
  /** 允许对话的用户 openid 白名单，空数组 = 不限制 */
  allow_users: string[];
  /** 收到纯图片后、等用户说明意图前发送的询问文本；留空 = 立即处理 */
  image_ack_text: string;
  official: QqOfficialConfig;
  onebot: QqOnebotConfig;
}

/**
 * 联网搜索（AnySearch）配置，对应后端 [search] 段。
 * 注意与 SearchMode 区分：那个是会话记忆的检索模式，这个是搜互联网。
 * api_key 敏感，可被环境变量 ANYSEARCH_API_KEY 覆盖；留空则匿名调用
 */
export interface SearchConfig {
  enabled: boolean;
  api_key: string;
  base_url: string;
  max_results: number;
  zone: string;
  timeout_secs: number;
  extract_limit: number;
}

/**
 * Agent 基础工具（文件 / 终端）的沙箱配置，对应后端 [tools] 段。
 *
 * workspace_roots 是三态的，不能简化成 string[]：
 *   undefined / null → 后端用默认工作区 data_root/workspace
 *   []               → 禁止全部文件操作
 *   非空数组          → 只允许列出的目录
 * 后端对 None 用了 skip_serializing_if，所以「没配过」时这个字段确实不存在
 */
export interface ToolsConfig {
  workspace_roots?: string[] | null;
  shell_allowlist: string[];
}

/** 模型列表项：连接 + 鉴权 + 模型名，逐模型独立 */
export interface ModelConfig {
  name: string;
  url: string;
  key: string;
  modelname: string;
  /** 是否支持图片输入。必须与提供商的真实能力一致 */
  supports_vision: boolean;
  /** 上下文窗口（token）。缺省回退 session_memory.context_window */
  context_window?: number;
  /** 单次请求预留的最大输出 token。缺省回退 session_memory.max_output_tokens */
  max_output_tokens?: number;
  /** 是否允许在 auto 模式下超出输入硬预算时合并工具链。缺省关闭 */
  tool_context_chain_merge?: boolean;
}

/** 顶层配置：整体映射 Avalon-config.toml */
export interface AppConfig {
  runtime_status?: {
    config_path?: string;
    recovery_required: boolean;
    isolated_boot?: boolean;
    restart_required: boolean;
    message: string;
    inbound_storage_error?: string | null;
    environment_credentials: string[];
  };
  paths: {
    data_root: string;
    file_root: string;
  };
  models: ModelConfig[];
  active_model: string;
  /** 全局 LLM 行为参数（所有模型共享） */
  llm: {
    chat_temperature: number;
    json_temperature: number;
    timeout_secs: number;
  };
  embedding: {
    mode: EmbeddingMode;
    local_model: string;
    device: string;
    load_mode: EmbeddingLoadMode;
    api_key: string;
    api_model: string;
    api_base_url: string;
  };
  tool_execution?: {
    parallel_enabled: boolean;
    max_parallel: number;
  };
  session_memory: {
    /** 旧版绝对阈值；0 = 仅按预算比例触发 */
    compress_threshold: number;
    max_chunks: number;
    context_chunks: number;
    /** 压缩时保留最近 N 轮原文（0 = 全部压缩） */
    preserve_recent_rounds: number;
    search_mode: SearchMode;
    context_window: number;
    max_output_tokens: number;
    safety_margin_ratio: number;
    compress_trigger_ratio: number;
    memory_budget_ratio: number;
    /** 工具结果超过该字节数时写入 artifact，只把预览放回上下文 */
    artifact_threshold_bytes: number;
    tool_context_mode: ToolContextMode;
    tool_context_budget_ratio: number;
    tool_context_max_tokens: number;
    tool_context_low_water_ratio: number;
    tool_context_emergency_ratio: number;
  };
  whisper: {
    model_name: string;
    device: string;
  };
  vector: {
    backend: VectorBackend;
  };
  feishu: FeishuConfig;
  qq: QqConfig;
  wecom: WecomConfig;
  search: SearchConfig;
  tools: ToolsConfig;
  vision: VisionConfig;
}

/**
 * 渠道运行状态。对应后端 ChannelStatus 的 #[serde(tag = "state")]，
 * 只有 error 变体带 message
 */
export type ChannelStatus =
  | { state: 'disabled' }
  | { state: 'stopped' }
  | { state: 'connecting' }
  | { state: 'running' }
  | { state: 'reconnecting' }
  | { state: 'error'; message: string };
