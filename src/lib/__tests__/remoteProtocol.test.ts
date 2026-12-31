// 远程协议 TS 镜像 ↔ Rust protocol.rs 的 golden 镜像测试
// (2026-09-15,任务 1-C 后续:四种带数据响应帧吸收进 DownPayload)。
//
// 镜像先例:id_cn_entropy_mirror.rs ↔ scrubber 镜像、agent_binding.rs ↔
// agentBindingPrefix.test.ts —— 常量与字符串全集两侧同值,改动必须同 PR。
// Rust 侧对应用例:protocol.rs tests(limit_constants_match_server_spec_
// section_8 / closed_reason_serializes_exact_spec_strings /
// up_cmd_tag_strings_match_spec_v1_set /
// down_payload_is_droppable_matches_serialized_probe 等)。
import { describe, it, expect } from "vitest";
import {
  PROTOCOL_VERSION,
  MAX_FRAME_BYTES,
  MAX_OUTBOUND_BUFFER,
  MAX_FRAME_RATE_PER_SEC,
  downPayloadIsDroppable,
  appFrameIsDroppable,
  type AppFrame,
  type DownPayload,
  type RemoteCmd,
  type ClosedReason,
  type AgentEventState,
  type RemoteErrorCode,
  type GrantKind,
} from "../remoteProtocol";
import type { LlmEvent } from "../llmTypes";

// ─── 限额常量(锁 Rust protocol.rs 同值常量 / 服务端规格 §8)─────────────

describe("限额常量 ↔ Rust / 规格 §8 golden", () => {
  it("四个常量与 Rust 同值", () => {
    expect(PROTOCOL_VERSION).toBe(1);
    expect(MAX_FRAME_BYTES).toBe(256 * 1024);
    expect(MAX_OUTBOUND_BUFFER).toBe(256);
    expect(MAX_FRAME_RATE_PER_SEC).toBe(100);
  });
});

// ─── 字符串全集(锁 Rust serde tag / rename_all 输出)─────────────────────

describe("wire 字符串全集 ↔ Rust golden(穷举绑定:类型漂移 = 编译错)", () => {
  // Record<T, true> 全集映射:remoteProtocol.ts 的 union 增删成员时
  // 编译器直接报 missing/excess key,测试不可能假绿;运行期再断言
  // 键数与 Rust serde tag 输出对齐。
  it("DownPayload kind 全集(10 个,含四种带数据响应帧)", () => {
    // 与 Rust DownPayload variant 的 snake_case tag 一一对应
    const DOWN_KINDS: Record<DownPayload["kind"], true> = {
      event: true,
      agent_status: true,
      agent_event: true,
      snapshot: true,
      ack: true,
      error: true,
      sessions_list: true,
      session_read: true,
      chat_new: true,
      notice: true,
    };
    expect(Object.keys(DOWN_KINDS)).toHaveLength(10);
  });

  it("RemoteCmd cmd 全集(设计 §3.3 v1,11 个)", () => {
    const UP_CMDS: Record<RemoteCmd["cmd"], true> = {
      chat_send: true,
      chat_abort: true,
      chat_new: true,
      agents_snapshot: true,
      grant_respond: true,
      agent_command: true,
      interaction_answer: true,
      sessions_list: true,
      session_read: true,
      snapshot_req: true,
      ping: true,
    };
    expect(Object.keys(UP_CMDS)).toHaveLength(11);
  });

  it("ClosedReason / AgentEventState / RemoteErrorCode / GrantKind 全集", () => {
    const CLOSED_REASONS: Record<ClosedReason, true> = {
      auth: true,
      entitlement: true,
      replaced: true,
      shutdown: true,
      slow_consumer: true,
      protocol: true,
      idle_timeout: true,
    };
    const AGENT_STATES: Record<AgentEventState, true> = {
      waiting: true,
      idle: true,
      running: true,
      resolved: true,
      appeared: true,
      exited: true,
      status_update: true,
    };
    const ERROR_CODES: Record<RemoteErrorCode, true> = {
      entitlement: true,
      busy: true,
      invalid: true,
      internal: true,
    };
    const GRANT_KINDS: Record<GrantKind, true> = {
      tui_control: true,
      agent_config_edit: true,
    };
    expect(Object.keys(CLOSED_REASONS)).toHaveLength(7);
    expect(Object.keys(AGENT_STATES)).toHaveLength(7);
    expect(Object.keys(ERROR_CODES)).toHaveLength(4);
    expect(Object.keys(GRANT_KINDS)).toHaveLength(2);
  });
});

// ─── 带数据响应帧 wire 形状(与 1-C inbound.rs 组帧逐字段一致)────────────

describe("带数据响应帧 wire 形状", () => {
  it("cmd 回执类:kind 与 cmd 同名 + cmd_id 对账字段存在", () => {
    const sessionsList: DownPayload = {
      kind: "sessions_list",
      cmd_id: "c1",
      sessions: [{ session_id: "s1", total_events: 3 }],
    };
    expect(sessionsList.kind).toBe("sessions_list");
    const sessionRead: DownPayload = {
      kind: "session_read",
      cmd_id: "c2",
      session_id: "s1",
      events: [{ kind: "user-input" }],
    };
    expect(sessionRead.session_id).toBe("s1");
    const chatNew: DownPayload = {
      kind: "chat_new",
      cmd_id: "c3",
      conversation_id: "conv-new",
    };
    expect(chatNew.conversation_id).toBe("conv-new");
  });

  it("notice 非命令响应:有 conversation_id、无 cmd_id", () => {
    const notice: DownPayload = {
      kind: "notice",
      conversation_id: "conv-1",
      text: "输出过长已截断",
    };
    expect("cmd_id" in notice).toBe(false);
  });

  it("event 帧携带 generation(代次防护)", () => {
    const event: DownPayload = {
      kind: "event",
      conversation_id: "conv-1",
      generation: 3,
      event: {
        kind: "text_delta",
        conversation_id: "conv-1",
        message_id: "m1",
        delta: "hi",
        ts: 42,
      } as LlmEvent,
    };
    expect(event.kind === "event" && event.generation).toBe(3);
  });
});

// ─── 分级丢弃判定 parity(镜像 Rust down_payload_is_droppable_
//     matches_serialized_probe 的全部用例)─────────────────────────────

function deltaEvent(kind: "text_delta" | "reasoning_delta"): DownPayload {
  return {
    kind: "event",
    conversation_id: "conv-1",
    generation: 1,
    event: {
      kind,
      conversation_id: "conv-1",
      message_id: "m1",
      delta: "x",
      ts: 0,
    } as LlmEvent,
  };
}

function appFrame(payload: unknown): AppFrame {
  return { v: 1, type: "app", payload };
}

describe("isDroppable ↔ Rust is_droppable / app_frame_is_droppable parity", () => {
  const cases: Array<[DownPayload, boolean]> = [
    [deltaEvent("text_delta"), true],
    [deltaEvent("reasoning_delta"), true],
    // 授权类事件:同为 event 帧,绝不丢
    [
      {
        kind: "event",
        conversation_id: "conv-1",
        generation: 1,
        event: {
          kind: "tui_control_grant_requested",
          conversation_id: "conv-1",
          tab_id: "t1",
          agent_id: "kimi-code",
          pid: 8152,
          ts: 0,
        } as LlmEvent,
      },
      false,
    ],
    // 非增量事件:不丢
    [
      {
        kind: "event",
        conversation_id: "conv-1",
        generation: 1,
        event: {
          kind: "chat_finished",
          conversation_id: "conv-1",
          finish_reason: "done",
          error: null,
          warnings: null,
          ts: 0,
        } as LlmEvent,
      },
      false,
    ],
    [{ kind: "agent_status", agents: [] }, false],
    [
      {
        kind: "agent_event",
        tab_id: "t1",
        agent_id: "a",
        state: "idle",
        excerpt: "",
        options: [],
      },
      false,
    ],
    [
      {
        kind: "snapshot",
        conversations: [],
        tasks: [],
        coding_mode: false,
        device: { device_id: "d", device_name: "n", app_version: "v" },
        page: 1,
        has_more: false,
      },
      false,
    ],
    [{ kind: "ack", cmd_id: "c" }, false],
    [{ kind: "error", cmd_id: "c", code: "internal", message: "m" }, false],
    // 带数据的响应帧(四种):响应类一律不丢
    [{ kind: "sessions_list", cmd_id: "c", sessions: [] }, false],
    [{ kind: "session_read", cmd_id: "c", session_id: "s", events: [] }, false],
    [{ kind: "chat_new", cmd_id: "c", conversation_id: "conv" }, false],
    [{ kind: "notice", conversation_id: "conv", text: "t" }, false],
  ];

  it("typed 判定与 Rust 逐用例一致", () => {
    for (const [payload, expect_droppable] of cases) {
      expect(downPayloadIsDroppable(payload), JSON.stringify(payload)).toBe(expect_droppable);
    }
  });

  it("信封层(Value)判定与 typed 判定逐用例一致", () => {
    for (const [payload, expect_droppable] of cases) {
      expect(appFrameIsDroppable(appFrame(payload)), JSON.stringify(payload)).toBe(
        expect_droppable,
      );
    }
  });

  it("未知 / 缺字段形态 fail-safe 按不丢处理", () => {
    for (const raw of [
      { kind: "future_kind" },
      { kind: "event" }, // 缺 event.kind
      { kind: "event", event: { kind: "tool_call_started" } },
      {},
      null,
    ]) {
      expect(appFrameIsDroppable(appFrame(raw))).toBe(false);
    }
  });
});
