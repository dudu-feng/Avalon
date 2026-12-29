import { listen } from "@tauri-apps/api/event";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { beforeEach, describe, expect, it, vi } from "vitest";

import * as chatApi from "../../../lib/chatApi";
import type { DeliveryAttachment, EngineEvent, HistoryMessage, MessageSource, SessionEventPayload, TokenUsage } from "../../../types/chat";
import { MessageBubble } from "./MessageBubble";
import { SessionList } from "./SessionList";
import { applyEvent as reduceEvent, createStore, getChatStore, initSessionEvents, loadEarlier, send, switchSession, type ChatStore } from "./useChatStore";
import { runInit, refreshSessions, restoreWithSessionRefresh } from "./store/lifecycle";
import { newSession, deleteSession, renameSession } from "./store/actions";
import { mapHistoryMessages } from "./store/reducer";

vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn().mockResolvedValue(() => {}) }));
vi.mock("../../../lib/chatApi");
vi.mock("./MarkdownContent", () => ({ MarkdownContent: () => null }));
vi.mock("../../../lib/streamPerf", async (importOriginal) => ({
  ...await importOriginal<typeof import("../../../lib/streamPerf")>(),
  streamPerfEnabled: false,
}));

function applyEvent(store: ChatStore, event: EngineEvent, source: MessageSource, runId = "run-1") {
  reduceEvent(store, event, source, runId);
}

function toolCall(id: string, name = "read_file"): EngineEvent {
  return { type: "tool_call", id, tool_name: name };
}

function toolResult(result: string, id?: string): Extract<EngineEvent, { type: "tool_result" }> {
  return { type: "tool_result", id, tool_name: "read_file", success: true, result };
}

describe("memory_review4 压缩结果", () => {
  it.each([
    {success:true,error:null,outcome:'completed' as const,expected:'上下文已压缩'},
    {success:false,error:'上下文压缩失败，原始记录已保留，请稍后重试。',outcome:'failed' as const,expected:'原始记录已保留'},
  ])('渲染真实事件结构 $outcome', ({success,error,outcome,expected}) => {
    const store=createStore();
    applyEvent(store,{type:'compress_start'},'desktop');
    applyEvent(store,{type:'compress_done',success,error,outcome},'desktop');
    const html=renderToStaticMarkup(createElement(MessageBubble,{message:store.state.messages[0]}));
    expect(html).toContain(expected);expect(html).not.toContain('REVIEW4_BODY_718');
  });
  it.each(['skipped','stopped'])("%s 收尾不显示成功或失败", (outcome) => {
    const store=createStore();
    applyEvent(store,{type:'compress_start'},'desktop');
    applyEvent(store,JSON.parse(JSON.stringify({type:'compress_done',success:false,error:null,outcome})),'desktop');
    expect(store.state.messages.filter(m=>m.role==='compress')).toHaveLength(0);
  });
});

describe("memory_review4 待恢复项", () => {
  it("已知待恢复项不调用普通切换 IPC", async () => {
    vi.clearAllMocks();
    const store = createStore();
    store.state = { ...store.state, activeId: "current", sessions: [{id:"pending",title:"旧会话",status:"inactive",created_at:1}] };
    await switchSession(store, "pending");
    expect(chatApi.switchSession).not.toHaveBeenCalled();
    expect(store.state.activeId).toBe("current");
    expect(store.state.sessionError).toContain("待恢复");
  });

  it("侧栏标明待恢复且不允许选择", () => {
    const html = renderToStaticMarkup(createElement(SessionList, {
      sessions: [{id:"pending",title:"旧会话",status:"inactive",created_at:1}],
      activeId:"current", onSelect:vi.fn(), onRename:vi.fn(), onDelete:vi.fn(),
    }));
    expect(html).toContain("待恢复");
    expect(html).toContain('aria-disabled="true"');
  });
});

const ARTIFACT = { id: "artifact", chars: 1200, bytes: 1400 };

const USAGE: TokenUsage = {
  input_tokens: 1,
  output_tokens: 2,
  total_tokens: 3,
};

function done(message: string): Extract<EngineEvent, { type: "done" }> {
  return {
    type: "done",
    result: {
      thought: "",
      message,
      tool_calls: [],
      usage: USAGE,
      model: "test-model",
    },
  };
}

describe("applyEvent 事件归约", () => {
  let store: ChatStore;

  beforeEach(() => {
    store = createStore();
  });

  it("没有流式槽位时增量事件被忽略", () => {
    const before = store.state;
    applyEvent(store, { type: "message_delta", delta: "x" }, "desktop");
    expect(store.state).toBe(before);
  });

  it("增量只更新 streaming，不触碰 messages", () => {
    applyEvent(store, { type: "round_start" }, "desktop");
    const messagesBefore = store.state.messages;

    applyEvent(store, { type: "message_delta", delta: "你" }, "desktop");
    applyEvent(store, { type: "thought_delta", delta: "想" }, "desktop");

    expect(store.state.messages).toBe(messagesBefore);
    expect(store.state.streaming?.content).toBe("你");
    expect(store.state.streaming?.thought).toBe("想");
  });

  it("round_start 封口上一轮并开新气泡", () => {
    applyEvent(store, { type: "round_start" }, "desktop");
    applyEvent(store, { type: "message_delta", delta: "第一轮" }, "desktop");
    applyEvent(store, { type: "round_start" }, "desktop");

    expect(store.state.messages).toHaveLength(1);
    const first = store.state.messages[0];
    expect(first.role).toBe("assistant");
    if (first.role === "assistant") {
      expect(first.content).toBe("第一轮");
    }
    expect(store.state.streaming?.content).toBe("");
  });

  it("tool_call 先落 assistant 再追加运行中工具卡片，tool_result 回填", () => {
    applyEvent(store, { type: "round_start" }, "desktop");
    applyEvent(store, { type: "thought_delta", delta: "先查文件" }, "desktop");
    applyEvent(
      store,
      { type: "tool_call", id: "call_1", tool_name: "read_file", arguments: { path: "a.txt" } },
      "desktop",
    );

    expect(store.state.streaming).toBeNull();
    expect(store.state.messages.map((m) => m.role)).toEqual(["assistant", "tool"]);
    const tool = store.state.messages[1];
    if (tool.role === "tool") {
      expect(tool.tool.status).toBe("running");
      expect(tool.tool.toolName).toBe("read_file");
      expect(tool.tool.arguments).toEqual({ path: "a.txt" });
    }

    applyEvent(
      store,
      { type: "tool_result", tool_name: "read_file", success: true, result: "内容" },
      "desktop",
    );
    const updated = store.state.messages[1];
    if (updated.role === "tool") {
      expect(updated.tool.status).toBe("success");
      expect(updated.tool.result).toBe("内容");
    }
  });

  it("同名工具结果乱序到达时按 run 和 ID 回填，重复结果不覆盖", () => {
    applyEvent(store, toolCall("shared"), "desktop", "older");
    applyEvent(store, toolCall("shared"), "desktop", "active");
    applyEvent(store, toolCall("second"), "desktop", "active");

    applyEvent(store, {
      ...toolResult("first", "shared"),
      status: "blocked",
      duration_ms: null,
      queue_ms: 12,
    }, "desktop", "active");
    expect(store.state.messages).toMatchObject([
      { tool: { runId: "older", status: "running" } },
      { tool: { runId: "active", status: "blocked", result: "first", durationMs: undefined, queueMs: 12 } },
      { tool: { runId: "active", status: "running" } },
    ]);

    const before = store.state;
    applyEvent(store, toolResult("duplicate", "shared"), "desktop", "active");
    applyEvent(store, toolResult("unknown ID", "unknown"), "desktop", "active");
    expect(store.state).toBe(before);

    applyEvent(store, { ...toolResult("second", "second"), duration_ms: 0 }, "desktop", "active");
    expect(store.state.messages[2]).toMatchObject({ tool: { status: "success", result: "second", durationMs: 0 } });
  });

  it("实时工具结果使用事件携带的会话 ID，缺少会话 ID 时只保留预览", () => {
    applyEvent(store, toolCall("with-session"), "desktop");
    applyEvent(store, toolCall("without-session"), "desktop");
    applyEvent(store, {
      ...toolResult("preview", "with-session"), artifact: ARTIFACT, session_id: "event-session",
    }, "desktop");
    applyEvent(store, {
      ...toolResult("legacy preview", "without-session"), artifact: ARTIFACT,
    }, "desktop");

    expect(store.state.messages).toMatchObject([
      { tool: { result: "preview", artifact: { ...ARTIFACT, sessionId: "event-session" } } },
      { tool: { result: "legacy preview", artifact: undefined } },
    ]);
  });

  it("旧结果仅回填当前 run 中唯一的同名待处理工具", () => {
    applyEvent(store, toolCall("older"), "task", "older");
    applyEvent(store, toolCall("first"), "task");
    applyEvent(store, toolCall("second"), "task");
    applyEvent(store, toolCall("other", "write_file"), "task");

    const before = store.state;
    applyEvent(store, toolResult("ambiguous"), "task");
    expect(store.state).toBe(before);

    applyEvent(store, toolResult("first", "first"), "task");
    applyEvent(store, { ...toolResult("legacy failure"), success: false }, "task");
    expect(store.state.messages).toMatchObject([
      { tool: { status: "running" } },
      { tool: { status: "success", result: "first" } },
      { tool: { status: "failed", result: "legacy failure" } },
      { tool: { status: "running" } },
    ]);

    const after = store.state;
    applyEvent(store, toolResult("legacy duplicate"), "task");
    expect(store.state).toBe(after);
  });

  it("历史工具优先使用持久化状态，旧消息根据 success 恢复状态", () => {
    const legacy = {
      role: "tool" as const,
      time: "2026-12-08-10:00:00",
      tool_call_id: "call_1",
      name: "read_file",
      success: false,
      content: "结果",
    };
    expect(mapHistoryMessages([
      legacy,
      { ...legacy, success: true },
      { ...legacy, status: "cancelled" },
      { ...legacy, status: "uncertain" },
    ], "session", "cur")).toMatchObject([
      { tool: { status: "failed" } },
      { tool: { status: "success" } },
      { tool: { status: "cancelled" } },
      { tool: { status: "uncertain" } },
    ]);
  });

  it("空气泡的 tool_call 不生成空 assistant 消息", () => {
    applyEvent(store, { type: "round_start" }, "desktop");
    applyEvent(
      store,
      { type: "tool_call", id: "call_1", tool_name: "read_file", arguments: {} },
      "desktop",
    );

    expect(store.state.messages.map((m) => m.role)).toEqual(["tool"]);
    expect(store.state.streaming).toBeNull();
  });

  it("done 只提交当前轮正文，不使用跨轮累加的 result.message", () => {
    applyEvent(store, { type: "round_start" }, "desktop");
    applyEvent(store, { type: "message_delta", delta: "本轮流式" }, "desktop");
    applyEvent(store, done("跨轮累加正文"), "desktop");

    expect(store.state.messages).toHaveLength(1);
    const msg = store.state.messages[0];
    if (msg.role === "assistant") {
      expect(msg.content).toBe("本轮流式");
      expect(msg.status).toBe("done");
    }
  });

  it("没有流式事件时 done 用 result.message 兜底，空结果不落空气泡", () => {
    applyEvent(store, done("最终回复"), "desktop");
    expect(store.state.messages).toHaveLength(1);
    const msg = store.state.messages[0];
    if (msg.role === "assistant") {
      expect(msg.content).toBe("最终回复");
    }
    expect(store.state.streaming).toBeNull();

    const fresh = createStore();
    applyEvent(fresh, done(""), "desktop");
    expect(fresh.state.messages).toHaveLength(0);
  });

  it("error 事件把已生成内容落成错误消息", () => {
    applyEvent(store, { type: "round_start" }, "desktop");
    applyEvent(store, { type: "message_delta", delta: "半截" }, "desktop");
    applyEvent(store, { type: "error", code: 500, message: "连接中断" }, "desktop");

    expect(store.state.streaming).toBeNull();
    const msg = store.state.messages[0];
    if (msg.role === "assistant") {
      expect(msg.status).toBe("error");
      expect(msg.error).toBe("连接中断");
      expect(msg.content).toBe("半截");
    }
  });

  it("停止事件和重新加载历史都保留部分回复并显示已停止", () => {
    applyEvent(store, { type: "round_start" }, "desktop");
    applyEvent(store, { type: "message_delta", delta: "已经处理了一部分" }, "desktop");
    applyEvent(store, { type: "stopped" }, "desktop");
    expect(store.state.streaming).toBeNull();
    expect(store.state.messages).toMatchObject([
      { role: "assistant", content: "已经处理了一部分", status: "stopped" },
    ]);

    const messages = mapHistoryMessages([
      {
        role: "assistant",
        time: "2026-12-08-10:00:00",
        content: "已经处理了一部分",
        token_usage: USAGE,
        origin: { source: "desktop", run_status: "stopped" },
      },
    ], "session", "cur");
    expect(messages).toMatchObject([
      { role: "assistant", content: "已经处理了一部分", status: "stopped" },
    ]);
  });

  it.each([
    { name: "带正文及诊断", content: "已经生成的部分回复", thought: "原有思考", runError: "连接中断" },
    { name: "仅思考及诊断", content: "", thought: "原有思考", runError: "连接中断" },
    { name: "空正文及诊断", content: "", thought: "", runError: "连接中断" },
    { name: "带正文但缺少诊断", content: "已经生成的部分回复", thought: "原有思考", runError: undefined },
    { name: "仅思考但缺少诊断", content: "", thought: "原有思考", runError: undefined },
    { name: "空正文且缺少诊断", content: "", thought: "", runError: undefined },
  ])("failed 历史回放保留内容并显示错误：$name", ({ content, thought, runError }) => {
    const messages = mapHistoryMessages([{
      role: "assistant",
      time: "2026-12-08-10:00:00",
      content,
      reasoning_content: thought,
      token_usage: USAGE,
      origin: { source: "desktop", run_status: "failed", run_error: runError },
    }], "session", "cur");
    const error = "本轮未完成";

    expect(messages).toHaveLength(1);
    expect(messages[0]).toMatchObject({ role: "assistant", content, thought, status: "error", error });
    expect(renderToStaticMarkup(createElement(MessageBubble, { message: messages[0] }))).toContain(error);
  });

  it.each([
    { raw: "附件保存失败，本轮登记的附件未发送: REVIEW3_PATH_567", expected: "附件保存失败，本轮登记的附件未发送" },
    { raw: "模型请求失败，本轮回复未完成: REVIEW3_PROVIDER_632", expected: "模型请求失败，本轮回复未完成" },
    { raw: "本轮上下文超出模型输入预算。REVIEW3_PROVIDER_632", expected: "本轮上下文超出模型输入预算。" },
    { raw: "本轮工具调用均已被阻止，请查看工具结果并核对上次执行情况。", expected: "本轮工具调用均已被阻止，请查看工具结果并核对上次执行情况。" },
    { raw: "REVIEW3_PROVIDER_632", expected: "本轮未完成" },
  ])("session_recovery 旧失败说明移除内部诊断：$raw", ({ raw, expected }) => {
    const messages = mapHistoryMessages([{
      role: "assistant", time: "t", content: "部分回复", token_usage: USAGE,
      origin: { source: "desktop", run_status: "failed", run_error: raw },
    }], "session", "cur");
    expect(messages[0]).toMatchObject({ status: "error", content: "部分回复", error: expected });
    const html = renderToStaticMarkup(createElement(MessageBubble, { message: messages[0] }));
    expect(html).toContain(expected);
    expect(html).not.toContain("REVIEW3_");
  });

  it.each([
    { name: "无 origin 的旧历史", origin: undefined, status: "done" },
    { name: "无运行状态的旧历史", origin: { source: "desktop" }, status: "done" },
    { name: "已完成历史", origin: { source: "desktop", run_status: "completed", run_error: "过期诊断" }, status: "done" },
    { name: "已停止历史", origin: { source: "desktop", run_status: "stopped", run_error: "过期诊断" }, status: "stopped" },
  ] as const)("历史回放保留原有状态语义：$name", ({ origin, status }) => {
    const messages = mapHistoryMessages([{
      role: "assistant",
      time: "2026-12-08-10:00:00",
      content: "原有正文",
      reasoning_content: "原有思考",
      token_usage: USAGE,
      origin,
    }], "session", "cur");

    expect(messages).toHaveLength(1);
    expect(messages[0]).toMatchObject({
      role: "assistant", content: "原有正文", thought: "原有思考", status, error: undefined,
    });
    const html = renderToStaticMarkup(createElement(MessageBubble, { message: messages[0] }));
    expect(html).not.toContain("过期诊断");
    expect(html).not.toContain("本轮未完成");
    if (status === "stopped") expect(html).toContain("已停止");
    else expect(html).not.toContain("已停止");
  });

  it("压缩提示先 running，compress_done 回填失败原因", () => {
    applyEvent(store, { type: "compress_start" }, "desktop");
    expect(store.state.messages[0]?.role).toBe("compress");

    applyEvent(store, { type: "compress_done", success: false, error: "模型不可用" }, "desktop");
    const msg = store.state.messages[0];
    if (msg.role === "compress") {
      expect(msg.status).toBe("error");
      expect(msg.error).toBe("模型不可用");
    }
  });
});

describe("桌面交付附件", () => {
  const attachment: DeliveryAttachment = {
    id: "attachment-1", name: "交付清单.csv", mime: "text/csv", size: 42, kind: "file",
  };
  const delivery = { message_id: "desktop-1", attachments: [attachment], content: "", thought: "" };

  it("空文本可提交交付文件，纯附件回复进入时间线并显示另存按钮", async () => {
    const store = createStore();
    const path = "upload/list.csv";
    vi.mocked(chatApi.chat).mockImplementationOnce(async (text, _runId, vision, emit, paths) => {
      expect(text).toBe("");
      expect(vision).toEqual([]);
      expect(paths).toEqual([path]);
      emit({ ...done(""), delivery });
      emit(done("重复的终止事件"));
    });

    await send(store, "", [], [{ path, name: attachment.name }]);
    expect(store.state.messages).toHaveLength(2);
    const [user, assistant] = store.state.messages;
    expect(user).toMatchObject({ role: "user", content: "", deliveryFileNames: [attachment.name] });
    expect(assistant).toMatchObject({
      role: "assistant", id: delivery.message_id, content: "", thought: "", deliveryAttachments: [attachment],
    });
    expect(store.state.streaming).toBeNull();
    expect(renderToStaticMarkup(createElement(MessageBubble, { message: user }))).toContain(attachment.name);
    expect(renderToStaticMarkup(createElement(MessageBubble, { message: assistant }))).toContain(`另存 ${attachment.name}`);
  });

  it.each([true, false])("命令与 Channel 以任意顺序返回时附件只落一次，命令先到=%s", async (commandFirst) => {
    const store = createStore();
    const committed = { ...done(""), delivery };
    if (commandFirst) vi.mocked(chatApi.getCurrentSession).mockResolvedValueOnce({
      id: 'synthetic', status: 'active', compress_round: 0,
      messages: [
        {role:'user',time:'t',content:'生成 CSV'},
        {role:'assistant',time:'t',content:'',token_usage:USAGE,origin:{source:'desktop',desktop_delivery:delivery}},
      ],
    });
    let late!: (event: EngineEvent) => void;
    vi.mocked(chatApi.chat).mockImplementationOnce(async (_text, _id, _vision, emit) => {
      late = emit;
      if (!commandFirst) emit(committed);
      return committed;
    });
    await send(store, "生成 CSV");
    expect(store.state.messages).toHaveLength(2);
    expect(store.state.messages[1]).toMatchObject({ id: delivery.message_id, deliveryAttachments: [attachment] });
    expect(store.state.streaming).toBeNull();
    late(committed);
    expect(store.state.messages).toHaveLength(2);
    store.epoch++;
    store.state = { ...store.state, messages: [] };
    late(committed);
    expect(store.state.messages).toEqual([]);
  });

  it("助手图片只保留查看原图入口", () => {
    const messages = mapHistoryMessages([{
      role: "assistant", time: "today", content: "", token_usage: USAGE,
      origin: { source: "desktop", desktop_delivery: { message_id: "photo-message", attachments: [
        { id: "photo", name: "原图.jpg", kind: "image", mime: "image/jpeg", size: 42, caption: "图片说明" },
      ] } },
    }], "session", "cur");
    const html = renderToStaticMarkup(createElement(MessageBubble, { message: messages[0] }));
    expect(html).toContain("查看原图 原图.jpg");
    expect(html).not.toMatch(/另存|图片说明|42 B/);
  });

  it("同一张图片可供模型看图和原件回传，消息气泡只显示一次", async () => {
    const store = createStore();
    const image = {
      path: "upload/original.png", original_name: "original.png", mime: "image/png", size: 42, sha256: "image-hash",
    };
    const file = { path: image.path, name: image.original_name };
    vi.mocked(chatApi.chat).mockImplementationOnce(async (_text, _runId, vision, emit, paths) => {
      expect(vision).toEqual([image]);
      expect(paths).toEqual([image.path]);
      emit(done("收到"));
    });

    await send(store, "请回传原图", [image], [file]);
    const user = store.state.messages[0];
    expect(user).toMatchObject({ role: "user", attachments: [image], deliveryFileNames: [file.name] });
    expect(renderToStaticMarkup(createElement(MessageBubble, { message: user }))).not.toContain("本轮附件");
  });

  it("重复 Done 只保留一条交付消息，已有正文和最终正文各显示一次", () => {
    const store = createStore();
    applyEvent(store, { type: "round_start" }, "desktop");
    applyEvent(store, { type: "message_delta", delta: "前一轮正文" }, "desktop");
    applyEvent(store, toolCall("attach-1", "attach_file"), "desktop");
    const event: EngineEvent = {
      ...done("前一轮正文最终正文"),
      delivery: { ...delivery, content: "最终正文", thought: "最终思考" },
    };
    applyEvent(store, event, "desktop");
    const before = store.state;
    applyEvent(store, event, "desktop");
    expect(store.state).toBe(before);
    expect(store.state.messages).toMatchObject([
      { role: "assistant", content: "前一轮正文" },
      { role: "tool" },
      { role: "assistant", id: delivery.message_id, content: "最终正文", thought: "最终思考" },
    ]);
  });

  it("历史从元数据恢复文件，复用交付消息 ID 和原有正文", async () => {
    const store = createStore();
    const history: HistoryMessage[] = [
      { role: "user", time: "today", content: "", meta: { source: "desktop", delivery_files: [attachment] } },
      {
        role: "assistant", time: "today", content: "历史正文", reasoning_content: "历史思考", token_usage: USAGE,
        origin: { source: "desktop", desktop_delivery: { message_id: delivery.message_id, attachments: [attachment] } },
      },
      { role: "assistant", time: "today", content: "旧回复", token_usage: USAGE },
    ];
    vi.mocked(chatApi.getCurrentSession).mockResolvedValueOnce({
      id: "session", status: "active", messages: history, compress_round: 1,
    });
    vi.mocked(chatApi.loadSessionHistory).mockResolvedValueOnce({
      chunk: 1, messages: [history[1]], has_earlier: false,
    });

    await runInit(store);
    expect(store.state.messages).toMatchObject([
      { role: "user", content: "", deliveryFileNames: [attachment.name] },
      { role: "assistant", id: delivery.message_id, content: "历史正文", thought: "历史思考", deliveryAttachments: [attachment] },
      { role: "assistant", id: "hist-session-cur-2", content: "旧回复" },
    ]);
    const before = store.state;
    applyEvent(store, { ...done(""), delivery }, "desktop");
    expect(store.state).toBe(before);
  });
});

describe("历史工具结果", () => {
  const message = {
    role: "tool" as const,
    time: "2026-12-08-10:00:00",
    tool_call_id: "call_1",
    name: "read_file",
    success: true,
    content: "preview",
    artifact: ARTIFACT,
  };

  it("当前消息和逐步加载的历史使用历史响应的会话 ID", async () => {
    const store = createStore();
    vi.mocked(chatApi.getCurrentSession).mockResolvedValueOnce({
      id: "actual", status: "active", messages: [message], compress_round: 2,
    });
    vi.mocked(chatApi.loadSessionHistory)
      .mockResolvedValueOnce({ chunk: 2, messages: [message], has_earlier: true })
      .mockResolvedValueOnce({ chunk: 1, messages: [message], has_earlier: false });

    await runInit(store);
    await loadEarlier(store);

    expect(chatApi.loadSessionHistory).toHaveBeenLastCalledWith("actual", 2);
    expect(store.state.messages.map((m) => m.id)).toEqual([
      "hist-actual-1-0", "hist-actual-2-0", "hist-actual-cur-0",
    ]);
    expect(store.state.messages).toMatchObject(Array.from({ length: 3 }, () => ({
      tool: { result: "preview", artifact: { ...ARTIFACT, sessionId: "actual" } },
    })));
  });

  it("切换后使用返回的会话 ID，并丢弃切换前发起的历史块请求", async () => {
    const store = createStore();
    vi.mocked(chatApi.getCurrentSession).mockResolvedValueOnce({
      id: "old", status: "active", messages: [], compress_round: 2,
    });
    type HistoryChunk = Awaited<ReturnType<typeof chatApi.loadSessionHistory>>;
    let resolveOlder!: (history: HistoryChunk) => void;
    const older = new Promise<HistoryChunk>((resolve) => { resolveOlder = resolve; });
    vi.mocked(chatApi.loadSessionHistory)
      .mockResolvedValueOnce({ chunk: 2, messages: [message], has_earlier: true })
      .mockReturnValueOnce(older)
      .mockResolvedValueOnce({ chunk: 2, messages: [message], has_earlier: false });
    vi.mocked(chatApi.switchSession).mockResolvedValueOnce({
      id: "actual", status: "active", messages: [], compress_round: 2,
    });
    vi.mocked(chatApi.listSessions).mockResolvedValueOnce([]);

    await runInit(store);
    const pending = loadEarlier(store);
    await switchSession(store, "requested");
    resolveOlder({ chunk: 1, messages: [message], has_earlier: false });
    await pending;

    expect(chatApi.loadSessionHistory).toHaveBeenLastCalledWith("actual", null);
    expect(store.state.messages).toMatchObject([
      { tool: { artifact: { sessionId: "actual" } } },
    ]);
    expect(store.state.earliestChunk).toBe(2);
  });
});

describe("工具事件流", () => {
  it("桌面命令流按 run 和 ID 回填，终止后忽略工具结果并保留压缩事件", async () => {
    const store = createStore();
    vi.mocked(chatApi.chat).mockImplementationOnce(async (_text, runId, _attachments, emit) => {
      emit(toolCall("first"));
      emit(toolCall("second"));
      emit(toolResult("first result", "first"));
      expect(store.state.messages.slice(1)).toMatchObject([
        { tool: { runId, id: "first", status: "success", result: "first result" } },
        { tool: { runId, id: "second", status: "running" } },
      ]);

      emit(done(""));
      const before = store.state;
      emit(toolResult("late result", "second"));
      expect(store.state).toBe(before);
      emit({ type: "compress_start" });
      emit({ type: "compress_done", success: true });
    });

    await send(store, "hello");
    expect(store.state.messages.slice(1)).toMatchObject([
      { tool: { id: "first", status: "success", result: "first result" } },
      { tool: { id: "second", status: "running" } },
      { role: "compress", status: "done" },
    ]);
  });

  it("后台广播拒绝旧 run 的结果，终止后的结果不会重新开启流式槽位", async () => {
    const store = getChatStore();
    vi.mocked(chatApi.getCurrentSession).mockResolvedValue({
      id: "session", status: "active", messages: [], compress_round: 0,
    });
    vi.mocked(chatApi.listSessions).mockResolvedValue([]);
    initSessionEvents();
    const listener = vi.mocked(listen<SessionEventPayload>).mock.calls.find(([name]) => name === "session-event");
    if (!listener) throw new Error("Missing session-event listener");
    const [event, receive] = listener;
    const emit = (runId: string, engineEvent: EngineEvent) => receive({
      event, id: 0, payload: { run_id: runId, origin: { source: "qq" }, event: engineEvent },
    });

    emit("older", toolCall("shared"));
    emit("active", toolCall("shared"));
    emit("active", toolCall("second"));
    const before = store.state;
    emit("older", toolResult("late old run result", "shared"));
    expect(store.state).toBe(before);

    emit("active", toolResult("active result", "shared"));
    expect(store.state.messages.filter((message) => message.role === "tool")).toMatchObject([
      { tool: { runId: "older", id: "shared", status: "running" } },
      { tool: { runId: "active", id: "shared", status: "success", result: "active result" } },
      { tool: { runId: "active", id: "second", status: "running" } },
    ]);

    emit("active", { type: "stopped" });
    const stopped = store.state;
    emit("active", toolResult("late terminal result", "second"));
    expect(store.state).toBe(stopped);
    expect(store.state.activeSource).toBeNull();
    await vi.waitFor(() => expect(store.state.initialLoading).toBe(false));
  });
});


describe("upgrade_review5 维护恢复同步", () => {
  const session = { id: 'actual', status: 'active' as const, compress_round: 0, messages: [{role: 'user' as const, time: 't', content: 'restored'}] };
  beforeEach(() => {
    vi.resetAllMocks();
    vi.mocked(chatApi.listSessions).mockResolvedValue([]);
    vi.spyOn(console, 'error').mockImplementation(() => {});
  });
  it('恢复期间和重新读取期间均拒绝发送', async () => {
    const store = createStore();
    store.state = {...store.state, activeId: 'before', initialLoading: false};
    let finish!: () => void;
    let read!: (value: typeof session) => void;
    vi.mocked(chatApi.getCurrentSession).mockReturnValueOnce(new Promise(r => { read = r; }));
    const restoring = restoreWithSessionRefresh(store, () => new Promise<void>(r => { finish = r; }));
    expect(store.state.resetting).toBe(true);
    await send(store, 'during restore');
    expect(chatApi.chat).not.toHaveBeenCalled();
    await renameSession(store, 'before', 'unsafe rename');
    await deleteSession(store, 'archive');
    expect(chatApi.renameSession).not.toHaveBeenCalled();
    expect(chatApi.deleteSession).not.toHaveBeenCalled();
    finish();
    await vi.waitFor(() => expect(chatApi.getCurrentSession).toHaveBeenCalled());
    await send(store, 'during read');
    expect(chatApi.chat).not.toHaveBeenCalled();
    read(session);
    await restoring;
    expect(store.state.activeId).toBe('actual');
    expect(store.state.messages).toMatchObject([{content: 'restored'}]);
    expect(store.state.resetting).toBe(false);
    expect(store.state.sessionUncertain).toBe(false);
  });
  it('部分恢复报错后仍按实际磁盘会话刷新', async () => {
    const store = createStore();
    vi.mocked(chatApi.getCurrentSession).mockResolvedValueOnce(session);
    await expect(restoreWithSessionRefresh(store, async () => { throw new Error('partial'); })).rejects.toThrow('partial');
    expect(store.state.activeId).toBe('actual');
    expect(store.state.messages).toMatchObject([{content: 'restored'}]);
    expect(store.state.resetting).toBe(false);
  });
  it('读取失败保留暂停状态，不能继续向旧会话发送', async () => {
    const store = createStore();
    store.state = {...store.state, activeId: 'old', initialLoading: false};
    vi.mocked(chatApi.getCurrentSession).mockRejectedValueOnce(new Error('unreadable'));
    await restoreWithSessionRefresh(store, async () => ({files: 1}));
    expect(store.state.sessionUncertain).toBe(true);
    expect(store.state.activeId).toBe('');
    expect(store.state.sessionError).toContain('暂停发送');
    await send(store, 'unsafe');
    expect(chatApi.chat).not.toHaveBeenCalled();
  });
  it('恢复前启动的旧读取晚到时不覆盖恢复结果', async () => {
    const store = createStore();
    let oldRead!: (value: typeof session) => void;
    vi.mocked(chatApi.getCurrentSession).mockReturnValueOnce(new Promise(r => { oldRead = r; }));
    const oldInit = runInit(store);
    await vi.waitFor(() => expect(oldRead).toBeDefined());
    vi.mocked(chatApi.getCurrentSession).mockResolvedValueOnce(session);
    await restoreWithSessionRefresh(store, async () => ({files: 1}));
    oldRead({...session, id: 'stale', messages: []});
    await oldInit;
    expect(store.state.activeId).toBe('actual');
    expect(store.state.messages).toMatchObject([{content: 'restored'}]);
    expect(store.state.sessionUncertain).toBe(false);
  });
  it('已有会话操作或对话时不发起恢复', async () => {
    for (const patch of [{isBusy: true}, {resetting: true}, {switching: true}, {activeSource: 'qq' as const}]) {
      const store = createStore();
      store.state = {...store.state, ...patch};
      const operation = vi.fn().mockResolvedValue({});
      await expect(restoreWithSessionRefresh(store, operation)).rejects.toThrow();
      expect(operation).not.toHaveBeenCalled();
    }
  });
});


describe("session_recovery 会话恢复", () => {
  const user = (content: string): HistoryMessage => ({role:"user",time:"t",content});
  const session = (id: string, round = 0) => ({id,status:"active" as const,compress_round:round,messages:[user(`${id}-tail`)]});
  const page = {chunk:2,has_earlier:true,messages:[user("older")]};
  beforeEach(() => {
    vi.resetAllMocks();
    vi.mocked(chatApi.listSessions).mockResolvedValue([]);
    vi.spyOn(console,"error").mockImplementation(() => {});
  });
  async function initial() {
    const store=createStore();
    vi.mocked(chatApi.getCurrentSession).mockResolvedValueOnce(session("A",2));
    vi.mocked(chatApi.loadSessionHistory).mockResolvedValueOnce(page);
    await runInit(store);return store;
  }
  it("session_recovery_switch_timeline 保留尾部、失败及工具归属", async () => {
    const store=await initial();
    vi.mocked(chatApi.loadSessionHistory).mockClear();
    vi.mocked(chatApi.switchSession).mockResolvedValueOnce(session("B"));
    await switchSession(store,"B");
    expect(chatApi.loadSessionHistory).not.toHaveBeenCalled();
    expect(store.state.messages.map(m=>'content' in m ? m.content : undefined)).toEqual(["B-tail"]);
    expect(store.state.activeId).toBe("B");
    vi.mocked(chatApi.switchSession).mockResolvedValueOnce({...session("C",2),messages:[
      {role:"assistant",time:"t",content:"C-tail",token_usage:USAGE,origin:{source:"desktop",run_status:"failed",run_error:"本轮未完成"}},
      {role:"tool",time:"t",tool_call_id:"call",name:"read_file",success:true,content:"preview",artifact:ARTIFACT},
    ]});
    vi.mocked(chatApi.loadSessionHistory).mockResolvedValueOnce(page);
    await switchSession(store,"C");
    expect(store.state.messages.map(m=>'content' in m ? m.content : undefined)).toEqual(["older","C-tail",undefined]);
    expect(store.state.messages[1]).toMatchObject({status:"error",error:"本轮未完成"});
    expect(store.state.messages[2]).toMatchObject({tool:{artifact:{sessionId:"C"}}});
    expect(store.state.earliestChunk).toBe(2);
  });
  it("session_recovery_switch_raw_error 已切换后仍显示目标尾部", async () => {
    const store=await initial();
    vi.mocked(chatApi.switchSession).mockResolvedValueOnce(session("B",2));
    vi.mocked(chatApi.loadSessionHistory).mockRejectedValueOnce(new Error("raw error"));
    await switchSession(store,"B");
    expect(store.state.historySessionId).toBe("B");
    expect(store.state.activeId).toBe("B");
    expect(store.state.messages.map(m=>'content' in m ? m.content : undefined)).toEqual(["B-tail"]);
    expect(store.getUiSnapshot()).toHaveProperty("sessionError",expect.any(String));
    vi.mocked(chatApi.getCurrentSession).mockResolvedValueOnce(session("B",2));
    vi.mocked(chatApi.loadSessionHistory).mockResolvedValueOnce(page);
    await runInit(store);
    expect(store.state.messages.map(m=>'content' in m ? m.content : undefined)).toEqual(["older","B-tail"]);
  });
  it("session_recovery_create_rejected 同一会话保留分页位置", async () => {
    const store=await initial();const messages=store.state.messages;
    vi.mocked(chatApi.createSession).mockRejectedValueOnce(new Error("busy"));
    vi.mocked(chatApi.getCurrentSession).mockResolvedValueOnce(session("A",2));
    await newSession(store);
    expect(store.state.messages).toBe(messages);
    expect(store.state.historySessionId).toBe("A");
    expect(store.state.earliestChunk).toBe(2);
    expect(store.state.hasEarlier).toBe(true);
    expect(store.state.resetting).toBe(false);
  });
  it("session_recovery_create_partial_failure 按实际已提交会话恢复", async () => {
    const store=await initial();
    vi.mocked(chatApi.createSession).mockRejectedValueOnce(new Error("partial"));
    vi.mocked(chatApi.getCurrentSession).mockResolvedValueOnce(session("B"));
    await newSession(store);
    expect(store.state.historySessionId).toBe("B");
    expect(store.state.messages.map(m=>'content' in m ? m.content : undefined)).toEqual(["B-tail"]);
  });
  it("session_recovery_unknown_identity 拒绝发送并可重试恢复", async () => {
    const store=await initial();
    vi.mocked(chatApi.switchSession).mockRejectedValueOnce(new Error("failure"));
    vi.mocked(chatApi.getCurrentSession).mockRejectedValueOnce(new Error("unavailable"));
    await switchSession(store,"B");
    await send(store,"must wait");
    expect(chatApi.chat).not.toHaveBeenCalled();
    expect(store.getUiSnapshot()).toHaveProperty("sessionError",expect.any(String));
    vi.mocked(chatApi.getCurrentSession).mockResolvedValueOnce(session("B"));
    await runInit(store);
    expect(store.state.historySessionId).toBe("B");
  });
  it("session_recovery_init_raw_error 冷启动仍显示尾部", async () => {
    const store=createStore();
    vi.mocked(chatApi.getCurrentSession).mockResolvedValueOnce(session("B",2));
    vi.mocked(chatApi.loadSessionHistory).mockRejectedValueOnce(new Error("raw error"));
    await runInit(store);
    expect(store.state.messages.map(m=>'content' in m ? m.content : undefined)).toEqual(["B-tail"]);
    expect(store.state.historySessionId).toBe("B");
    expect(store.state.initialLoading).toBe(false);
  });
  it("session_recovery_stale_list 过期列表不覆盖当前身份", async () => {
    const store=await initial();
    let resolve!: (value: Awaited<ReturnType<typeof chatApi.listSessions>>) => void;
    vi.mocked(chatApi.listSessions).mockReturnValueOnce(new Promise(r=>{resolve=r;}));
    const old=refreshSessions(store);
    vi.mocked(chatApi.switchSession).mockResolvedValueOnce(session("B"));
    await switchSession(store,"B");
    resolve([{id:"A",title:"A",status:"active",created_at:0}]);await old;
    expect(store.state.activeId).toBe("B");
  });
});
