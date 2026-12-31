// 验证 tauri wrappers 调用 invoke 时 args 包装 shape 正确(Rust 解构 `{ args }`)。
import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { invokeMock } from "../../test/setup";
import {
  createShellSession,
  writeToShell,
  shellInputIdle,
  resizeShell,
  closeShellSession,
  isSessionDisconnectedError,
  detectSystemLocale,
  syncScrollbackPersistence,
  prepareScrollbackReplay,
  readScrollbackChunk,
  discardScrollbackReplay,
  deleteScrollback,
  interactionIdleNow,
  imageAttachmentsStage,
  imageAttachmentsCleanup,
  imageAttachmentsSweep,
  shellOutputAck,
  shellOutputReset,
} from "../tauri";

describe("tauri wrappers — args wrapping", () => {
  it("createShellSession wraps under args", async () => {
    invokeMock.mockResolvedValueOnce({ session_id: "abc" });
    await createShellSession({ shell: "/bin/zsh" });
    expect(invokeMock).toHaveBeenCalledWith("create_shell_session", {
      args: { shell: "/bin/zsh" },
    });
  });

  it("writeToShell wraps", async () => {
    await writeToShell("sid1", "data\r");
    expect(invokeMock).toHaveBeenCalledWith("write_to_shell", {
      args: { session_id: "sid1", data: "data\r", input_sequence: expect.any(String) },
      completion: expect.any(Object),
    });
  });

  it("writeToShell carries an explicit shell-idle requirement", async () => {
    await writeToShell("sid1", "agent --continue\r", false, true);
    expect(invokeMock).toHaveBeenCalledWith("write_to_shell", {
      args: {
        session_id: "sid1",
        data: "agent --continue\r",
        input_sequence: expect.any(String),
        require_shell_idle: true,
      },
      completion: expect.any(Object),
    });
  });

  it("shellInputIdle wraps pane and session identity", async () => {
    invokeMock.mockResolvedValueOnce(true);
    await expect(shellInputIdle("pane-1", "session-1")).resolves.toBe(true);
    expect(invokeMock).toHaveBeenCalledWith("shell_input_idle", {
      args: { tab_id: "pane-1", session_id: "session-1" },
    });
  });

  it("shellInputIdle fails closed to false on timeout", async () => {
    vi.useFakeTimers();
    try {
      invokeMock.mockImplementationOnce(() => new Promise(() => {}));
      const pending = shellInputIdle("pane-timeout", "session-timeout", 500);
      await vi.advanceTimersByTimeAsync(500);
      await expect(pending).resolves.toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });

  it("automatic control bytes do not carry manual cancel authority", async () => {
    await writeToShell("sid1", "\x03");
    expect(invokeMock).toHaveBeenCalledWith("write_to_shell", { args: { session_id: "sid1", data: "\x03", input_sequence: expect.any(String) }, completion: expect.any(Object) });
  });

  it("resizeShell wraps", async () => {
    await resizeShell("sid1", 100, 40);
    expect(invokeMock).toHaveBeenCalledWith("resize_shell", {
      args: { session_id: "sid1", cols: 100, rows: 40 },
    });
  });

  it("closeShellSession passes session_id directly (NOT wrapped under args)", async () => {
    // 这个反例:closeShellSession Rust 端签名是 `session_id: String`,
    // 不是 `args: ...Args`,所以前端不能 wrap。但 Tauri 2 从 Rust 参数名派生
    // wire 字段名 —— 必须是 snake_case `session_id`,不能用 camelCase `sessionId`
    // (那样 serde 反序列化会失败,session 永远关不掉,PTY FD 泄漏)。
    // 回归保护:历史上 TS 错用 `{ sessionId }`,reconnect 每次都泄漏一个 FD。
    await closeShellSession("sid1");
    expect(invokeMock).toHaveBeenCalledWith("close_shell_session", {
      session_id: "sid1",
    });
  });
});

describe("isSessionDisconnectedError", () => {
  it("matches the literal string from Rust ensure_alive", () => {
    expect(isSessionDisconnectedError("session_disconnected")).toBe(true);
  });

  it("matches an Error whose message is the literal string", () => {
    expect(isSessionDisconnectedError(new Error("session_disconnected"))).toBe(
      true,
    );
  });

  it("rejects unrelated strings", () => {
    expect(isSessionDisconnectedError("write failed")).toBe(false);
    expect(isSessionDisconnectedError("")).toBe(false);
  });

  it("rejects non-string non-Error values", () => {
    expect(isSessionDisconnectedError(null)).toBe(false);
    expect(isSessionDisconnectedError(undefined)).toBe(false);
    expect(isSessionDisconnectedError(42)).toBe(false);
    expect(isSessionDisconnectedError({ message: "session_disconnected" })).toBe(
      false,
    );
  });
});

// ─── 2026-10-02 粘贴图片 P2(Task 9):图片临时落盘三命令 ─────────────────
//
// 顶层参数 camelCase(tauri-macros 默认映射,与 agents_model_bind 同惯例);
// images 条目字段 snake_case(Rust ImageArgs 无 serde rename,与
// llm_chat 的 args.images 同一 wire 形态)。
describe("image attachments wrappers (2026-10-02 Task 9)", () => {
  it("imageAttachmentsStage: camelCase 顶层参数 + snake_case 图片字段", async () => {
    invokeMock.mockResolvedValueOnce(["/home/u/.kaya/tmp-images/s1/img_x.png"]);
    const out = await imageAttachmentsStage("s1", [
      { mime: "image/png", data_base64: "QUJD" },
    ]);
    expect(invokeMock).toHaveBeenCalledWith("image_attachments_stage", {
      chatSessionId: "s1",
      images: [{ mime: "image/png", data_base64: "QUJD" }],
    });
    expect(out).toEqual(["/home/u/.kaya/tmp-images/s1/img_x.png"]);
  });

  it("imageAttachmentsCleanup: camelCase 顶层参数", async () => {
    await imageAttachmentsCleanup("s1");
    expect(invokeMock).toHaveBeenCalledWith("image_attachments_cleanup", {
      chatSessionId: "s1",
    });
  });

  it("imageAttachmentsSweep: 无参(与 probeEnv 同款 singleton 例外)", async () => {
    await imageAttachmentsSweep();
    expect(invokeMock).toHaveBeenCalledWith("image_attachments_sweep", undefined);
  });
});

// ─── round-89: terminal scrollback persistence ─────────────────────────
//
// Each `shell:output` chunk is appended to
// ~/.kaya/terminal/<tabId>.log so the xterm display buffer survives
// app restart. Default ON; toggled via Settings → 终端 →
// "scrollbackPersistence". The per-chunk append moved into the Rust
// dispatcher thread — the frontend only reads/deletes logs and syncs
// the toggle.
describe("round-89: scrollback invoke wrappers (snake_case wire)", () => {
  it("syncScrollbackPersistence passes enabled directly (NOT wrapped under args)", async () => {
    // Rust 端签名是 `enabled: bool` 顶层参数,不是 `args: ...Args`
    // —— 跟 closeShellSession 的 session_id 同一类 singleton 例外。
    await syncScrollbackPersistence(false);
    expect(invokeMock).toHaveBeenCalledWith("set_scrollback_persistence", {
      enabled: false,
    });
  });

  it("prepareScrollbackReplay wraps { args: { tab_id } } and returns the snapshot identity", async () => {
    invokeMock.mockResolvedValueOnce({ replay_id: "replay-1", truncated: false });
    const out = await prepareScrollbackReplay("tab-2");
    expect(invokeMock).toHaveBeenCalledWith("prepare_scrollback_replay", {
      args: { tab_id: "tab-2" },
    });
    expect(out).toEqual({ replay_id: "replay-1", truncated: false });
  });

  it("readScrollbackChunk wraps { args: { replay_id, offset, rows, cols } } and returns the chunk", async () => {
    invokeMock.mockResolvedValueOnce({
      data: "persisted content",
      next_offset: 17,
      done: true,
      degraded: false,
    });
    const out = await readScrollbackChunk("replay-1", 0, 24, 80);
    expect(invokeMock).toHaveBeenCalledWith("read_scrollback_chunk", {
      args: { replay_id: "replay-1", offset: 0, rows: 24, cols: 80 },
    });
    expect(out).toEqual({
      data: "persisted content",
      next_offset: 17,
      done: true,
      degraded: false,
    });
  });

  it("discardScrollbackReplay wraps { args: { replay_id } } in snake_case", async () => {
    await discardScrollbackReplay("replay-1");
    expect(invokeMock).toHaveBeenCalledWith("discard_scrollback_replay", {
      args: { replay_id: "replay-1" },
    });
  });

  it("deleteScrollback wraps { args: { tab_id } } in snake_case", async () => {
    await deleteScrollback("tab-3");
    expect(invokeMock).toHaveBeenCalledWith("delete_scrollback", {
      args: { tab_id: "tab-3" },
    });
  });
});

import { validateDir, validateShellPath, resolveEffectiveShell, probeEnv } from "../tauri";

describe("validateDir", () => {
  it("calls invoke with correct shape", async () => {
    await validateDir("/tmp/foo");
    expect(invokeMock).toHaveBeenCalledWith("validate_dir", {
      args: { path: "/tmp/foo" },
    });
  });

  it("returns the result from invoke", async () => {
    invokeMock.mockResolvedValueOnce({
      exists: true,
      is_dir: true,
      writable: true,
    });
    const r = await validateDir("/tmp/foo");
    expect(r).toEqual({ exists: true, is_dir: true, writable: true });
  });
});

// E38(2026-09-18):Shell 路径保存前校验。wire 形状与 validate_dir 同款
// (`{ args: { path } }`,snake_case);Rust 侧
// `validate_shell_path_args_deserializes_js_payload` 从另一端锁死。
describe("validateShellPath", () => {
  it("calls invoke with correct shape", async () => {
    invokeMock.mockResolvedValueOnce({ ok: true });
    await validateShellPath("/bin/zsh");
    expect(invokeMock).toHaveBeenCalledWith("validate_shell_path", {
      args: { path: "/bin/zsh" },
    });
  });

  it("returns the structured result from invoke", async () => {
    invokeMock.mockResolvedValueOnce({ ok: false, error: "not_found" });
    const r = await validateShellPath("/definitely/not/a/shell");
    expect(r).toEqual({ ok: false, error: "not_found" });
  });
});

// W01(2026-09-18,Windows 兼容):boot 调和用命令。wire 形状与
// validate_shell_path 同款(`{ args: { shell } }`,snake_case);Rust 侧
// `resolve_effective_shell_args_deserializes_js_payload` 从另一端锁死。
describe("resolveEffectiveShell", () => {
  it("calls invoke with correct shape", async () => {
    invokeMock.mockResolvedValueOnce("C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe");
    const r = await resolveEffectiveShell("/bin/zsh");
    expect(invokeMock).toHaveBeenCalledWith("resolve_effective_shell", {
      args: { shell: "/bin/zsh" },
    });
    expect(r).toBe("C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe");
  });
});

describe("probeEnv wrapper", () => {
  it("calls invoke with command 'probe_env' and NO args wrapper (singleton)", async () => {
    invokeMock.mockResolvedValueOnce("# Environment\n- OS: <test>\n");
    const result = await probeEnv();
    // Singleton exception: probe_env Rust signature has no parameters
    // beyond State, so the JS invoke is a bare string (no `args` object).
    // Same exception as get_home_dir / llm_new_conversation. The mock
    // receives the call as `invokeMock("probe_env", undefined)` —
    // `undefined` because Tauri passes the absent second arg through;
    // the critical assertion is that the call has NO `args` key, NOT
    // that the second arg is literally undefined (which would let a
    // regression to `{ args: {} }` slip through as a separate mock
    // call with the right shape).
    const calls = invokeMock.mock.calls;
    expect(calls.length).toBeGreaterThan(0);
    expect(calls[0][0]).toBe("probe_env");
    expect(calls[0][1]).toBeUndefined();
    // Lock: the call MUST NOT carry an `args` wrapper. If a future
    // refactor adds one back, this assertion fails loudly.
    expect(calls[0][1]).not.toEqual(expect.objectContaining({ args: expect.anything() }));
    expect(result).toBe("# Environment\n- OS: <test>\n");
  });
});

import {
  auditAppendEvent,
  auditListSessions,
  auditReadSession,
  auditWriteReport,
} from "../tauri";

describe("locale wrappers (singleton exceptions — no args)", () => {
  // Both Rust commands take no parameters beyond State injection, so
  // the JS side is a bare `invoke("detect_system_locale")` — same exception
  // as probeEnv / getHomeDir. If a future refactor wraps in `{ args: {} }`,
  // this test fails loudly so the singleton contract doesn't drift.
  //
  // Spec: docs/superpowers/specs/2026-07-04-i18n-design.md §4 row 10
  it("detectSystemLocale calls invoke with command 'detect_system_locale' and NO args wrapper", async () => {
    invokeMock.mockResolvedValueOnce("en-US");
    const result = await detectSystemLocale();
    const calls = invokeMock.mock.calls;
    expect(calls[calls.length - 1][0]).toBe("detect_system_locale");
    expect(calls[calls.length - 1][1]).toBeUndefined();
    expect(calls[calls.length - 1][1]).not.toEqual(
      expect.objectContaining({ args: expect.anything() }),
    );
    expect(result).toBe("en-US");
  });
});

describe("audit wrappers", () => {
  it("auditAppendEvent calls invoke with correct shape", async () => {
    await auditAppendEvent("s_abc12345", { kind: "user-input", ts: 1, sessionId: "s_abc12345", text: "hi" });
    expect(invokeMock).toHaveBeenCalledWith("audit_append_event", {
      args: { session_id: "s_abc12345", event: { kind: "user-input", ts: 1, sessionId: "s_abc12345", text: "hi" } },
    });
  });

  it("auditListSessions calls invoke with correct shape", async () => {
    invokeMock.mockResolvedValueOnce([]);
    await auditListSessions("s_current");
    expect(invokeMock).toHaveBeenCalledWith("audit_list_sessions", {
      args: { current_session_id: "s_current" },
    });
  });

  it("auditReadSession calls invoke with correct shape", async () => {
    invokeMock.mockResolvedValueOnce([]);
    await auditReadSession("s_abc12345");
    expect(invokeMock).toHaveBeenCalledWith("audit_read_session", {
      args: { session_id: "s_abc12345" },
    });
  });

  it("auditWriteReport calls invoke with correct shape", async () => {
    await auditWriteReport("s_abc12345", { sessionId: "s_abc12345", summary: {} });
    expect(invokeMock).toHaveBeenCalledWith("audit_write_report", {
      args: { session_id: "s_abc12345", report: { sessionId: "s_abc12345", summary: {} } },
    });
  });
});

import { llmChat } from "../llmClient";
import { getAppInfo } from "../appInfo";

describe("llmChat wire format (round-3: chat_session_id + debug_capture)", () => {
  // Round-3 fix 回归保护:LLM 后端搬到 Rust 之后,debug 写盘路径在
  // Rust 端。Rust 端需要 chat_session_id(用来定位 debug 目录)和
  // debug_capture(toggle 状态)两个新字段。wire 格式必须 snake_case
  // 跟 Rust `ChatArgs` 对齐(`#[serde(default)]` 兜底老 client,但
  // 新 client 必须发齐)。任何 camelCase 都让 serde 拒绝 + 历史
  // "启动失败: undefined" bug 又回来 —— 跟 chat_args_rejects_camel_case_payload
  // cargo 测试是同一道 tripwire 的两端。
  it("includes chat_session_id and debug_capture as snake_case fields", async () => {
    invokeMock.mockResolvedValueOnce("m_user_msg_1");
    await llmChat("c_conv_1", "hello", {
      model: "deepseek-v4-flash",
      reasoningModel: "deepseek-reasoner",
      thinkingEnabled: true,
      apiKey: "sk-test",
      baseUrl: "https://api.deepseek.com/v1",
      scrubLevel: "balanced",
      chatSessionId: "s_a1b2c3d4",
      debugCapture: true,
    });
    expect(invokeMock).toHaveBeenCalledWith("llm_chat", {
      args: {
        conversation_id: "c_conv_1",
        owner_view_id: expect.any(String),
        user_text: "hello",
        options: {
          runtime: "codex",
          model: "deepseek-v4-flash",
          reasoning_model: "deepseek-reasoner",
          thinking_enabled: true,
          scrub_level: "balanced",
          // Round-138: use_builtin_chat 默认 false(未传时不出现)
          use_builtin_chat: false,
          // 2026-09-22(Phase 1-d 快速决策层):decision_enabled 恒发,
          // 未传 → false(对齐 Rust `#[serde(default)]` fail closed,
          // 缺省行为 = 旧版完整回合)。
          decision_enabled: false,
        },
        chat_session_id: "s_a1b2c3d4",
        debug_capture: true,
        // 2026-08-17: coding 模式总闸恒发(未传 → false,fail closed,
        // Rust 不注册 terminal_write)。
        coding_mode: false,
        // 2026-09-06(H1): host 自动回合标记恒发(普通用户回合 → false,
        // Rust 仅在为 true 且本 conv 有 IM 在途回合时返回
        // host_turn_skipped 让位)。
        host_turn: false,
        // 2026-09-29(复审 #3): must_reply 恒发(缺省 → false,Rust
        // serde default 兜底;true = host 回合确认静默后纠偏重试一次)。
        must_reply: false,
      },
    });
  });

  it("inline 回合身份与 attempt 标识按 snake_case 上行", async () => {
    invokeMock.mockResolvedValueOnce("m_user_msg_inline");
    await llmChat("c_conv_inline", "分析配置", {
      model: "deepseek-v4-flash",
      thinkingEnabled: false,
      apiKey: "sk-test",
      chatSessionId: "s_inline",
      debugCapture: false,
      turnId: "turn-inline-1",
      inlineOptimizeAttemptId: "attempt-inline-1",
    });

    expect(invokeMock).toHaveBeenCalledWith(
      "llm_chat",
      expect.objectContaining({
        args: expect.objectContaining({
          turn_id: "turn-inline-1",
          inline_optimize_attempt_id: "attempt-inline-1",
        }),
      }),
    );
  });

  it("decisionEnabled=true 透传为 options.decision_enabled: true(2026-09-22,Phase 1-d)", async () => {
    // 快速决策层开关:options 内层字段(与 model 同级,非 args 顶层),
    // true 时 Rust llm_chat 入口先做路由判断,高置信「不需要工具」走
    // 瘦身回合。
    invokeMock.mockResolvedValueOnce("m_user_msg_decision");
    await llmChat("c_conv_decision", "x", {
      model: "m",
      thinkingEnabled: false,
      apiKey: "k",
      chatSessionId: "s_decision",
      debugCapture: false,
      decisionEnabled: true,
    });
    expect(invokeMock).toHaveBeenCalledWith("llm_chat", {
      args: expect.objectContaining({
        options: expect.objectContaining({ decision_enabled: true }),
      }),
    });
  });

  it("hostTurn=true 透传为 args 顶层 host_turn: true(2026-09-06,H1)", async () => {
    // host 自动回合(定时任务 / 授权补回合)的让位契约:
    // Rust 发现本 conv 有 IM 渠道在途回合时不 signal-prev,返回
    // `host_turn_skipped:` 前缀 Err 让前端静默放弃。与 coding_mode 同级
    // (ChatArgs 顶层,不在 options 里)。
    invokeMock.mockResolvedValueOnce("m_user_msg_host");
    await llmChat("c_conv_host", "x", {
      model: "m",
      thinkingEnabled: false,
      apiKey: "k",
      chatSessionId: "s_host",
      debugCapture: false,
      hostTurn: true,
    });
    expect(invokeMock).toHaveBeenCalledWith("llm_chat", {
      args: expect.objectContaining({
        coding_mode: false,
        host_turn: true,
      }),
    });
  });

  it("mustReply=true 透传为 args 顶层 must_reply: true(2026-09-29,复审 #3)", async () => {
    // 「必须可见答复」的 host 回合(时机询问 / 侧栏手动汇报 / 定时触发):
    // Rust 确认模型回 [silent] 后注入一次纠偏 nudge 重试。与 host_turn
    // 同级(ChatArgs 顶层,不在 options 里)。
    invokeMock.mockResolvedValueOnce("m_user_msg_mustreply");
    await llmChat("c_conv_mustreply", "x", {
      model: "m",
      thinkingEnabled: false,
      apiKey: "k",
      chatSessionId: "s_mustreply",
      debugCapture: false,
      hostTurn: true,
      mustReply: true,
    });
    expect(invokeMock).toHaveBeenCalledWith("llm_chat", {
      args: expect.objectContaining({
        host_turn: true,
        must_reply: true,
      }),
    });
  });

  it("displayContent 透传为 args 顶层 display_content(2026-10-07,IM 镜像降噪 ①)", async () => {
    // host 回合的一句话摘要:Rust 随 UserMessageCommitted.display_content
    // 扇出到 IM 镜像,UserEcho 回显摘要而非完整指令全文。缺省不上 wire
    // (undefined,Rust None → 回显 content 全文)。
    invokeMock.mockResolvedValueOnce("m_user_msg_dc");
    await llmChat("c_conv_dc", "x", {
      model: "m",
      thinkingEnabled: false,
      apiKey: "k",
      chatSessionId: "s_dc",
      debugCapture: false,
      hostTurn: true,
      displayContent: "Claude Code #1 在等待输入",
    });
    expect(invokeMock).toHaveBeenCalledWith("llm_chat", {
      args: expect.objectContaining({
        host_turn: true,
        display_content: "Claude Code #1 在等待输入",
      }),
    });
  });

  it("interactionNotice 透传为 args 顶层 interaction_notice(2026-10-07,IM 镜像降噪 ②)", async () => {
    // watcher 触发的 host 回合携带事件标记:Rust 确认本回合扇出到镜像后
    // 消费同 (tab_id, kind) 的延迟通知,不再「通知 + 镜像」双发。
    invokeMock.mockResolvedValueOnce("m_user_msg_in");
    await llmChat("c_conv_in", "x", {
      model: "m",
      thinkingEnabled: false,
      apiKey: "k",
      chatSessionId: "s_in",
      debugCapture: false,
      hostTurn: true,
      interactionNotice: { tab_id: "tab-9", kind: "waiting" },
    });
    expect(invokeMock).toHaveBeenCalledWith("llm_chat", {
      args: expect.objectContaining({
        host_turn: true,
        interaction_notice: { tab_id: "tab-9", kind: "waiting" },
      }),
    });
  });

  it("llmConvBusy wraps conversation_id under args (snake_case,同 llm_abort)", async () => {
    // 2026-09-06(H1 配套):coding 模式 fire() 开火前的预检闸;wire 形状
    // `{ args: { conversation_id } }`,返回 boolean。
    const { llmConvBusy } = await import("../llmClient");
    invokeMock.mockResolvedValueOnce(true);
    const busy = await llmConvBusy("c_conv_busy");
    expect(invokeMock).toHaveBeenCalledWith("llm_conv_busy", {
      args: { conversation_id: "c_conv_busy" },
    });
    expect(busy).toBe(true);
  });

  it("codingMode=true 透传为 coding_mode: true(Rust 才注册 terminal_write)", async () => {
    // 总闸正面用例:开关开时 wire 必须带 true,否则 Rust 侧永远不注册
    // terminal_write,coding 模式就只剩监控、chat 永远驾不了驶。
    invokeMock.mockResolvedValueOnce("m_user_msg_cm");
    await llmChat("c_conv_cm", "x", {
      model: "m",
      thinkingEnabled: false,
      apiKey: "k",
      chatSessionId: "s_cm",
      debugCapture: false,
      codingMode: true,
    });
    expect(invokeMock).toHaveBeenCalledWith("llm_chat", {
      args: expect.objectContaining({
        coding_mode: true,
      }),
    });
  });

  it("readOnlyReport=true 透传独立 snake_case 字段，普通回合缺省 false", async () => {
    invokeMock.mockResolvedValue("m_user_msg_readonly");
    await llmChat("c_conv_readonly", "x", {
      model: "m", thinkingEnabled: false, apiKey: "k",
      chatSessionId: "s_readonly", debugCapture: false, readOnlyReport: true,
    });
    expect(invokeMock).toHaveBeenLastCalledWith("llm_chat", {
      args: expect.objectContaining({ read_only_report: true }),
    });
    await llmChat("c_conv_normal", "x", {
      model: "m", thinkingEnabled: false, apiKey: "k",
      chatSessionId: "s_normal", debugCapture: false,
    });
    const payload = invokeMock.mock.calls.at(-1)?.[1] as { args: Record<string, unknown> };
    expect(payload.args.read_only_report).toBeUndefined();
  });

  it("schedules 快照以 snake_case 顶层字段透传(v41 schedule_manage)", async () => {
    // 与 tasks 同一位置(ChatArgs 顶层,不在 options 里)。字段名全
    // snake_case,与 Rust ScheduleItem wire 对齐;可选字段缺省不上 wire。
    invokeMock.mockResolvedValueOnce("m_user_msg_sch");
    await llmChat("c_conv_sch", "x", {
      model: "m",
      thinkingEnabled: false,
      apiKey: "k",
      chatSessionId: "s_sch",
      debugCapture: false,
      schedules: [
        {
          id: "sch_1",
          prompt: "巡检终端",
          kind: "interval",
          interval_minutes: 5,
          enabled: true,
          run_count: 2,
          max_runs: 10,
        },
        {
          id: "sch_2",
          prompt: "日报",
          kind: "daily",
          daily_time: "09:00",
          enabled: false,
          last_run_at: 1756857600000,
        },
      ],
    });
    expect(invokeMock).toHaveBeenCalledWith("llm_chat", {
      args: expect.objectContaining({
        schedules: [
          {
            id: "sch_1",
            prompt: "巡检终端",
            kind: "interval",
            interval_minutes: 5,
            enabled: true,
            run_count: 2,
            max_runs: 10,
          },
          {
            id: "sch_2",
            prompt: "日报",
            kind: "daily",
            daily_time: "09:00",
            enabled: false,
            last_run_at: 1756857600000,
          },
        ],
      }),
    });
  });

  it("queue_snapshot 快照以 snake_case 顶层字段透传(2026-09-19 task_queue)", async () => {
    // 与 schedules 同一位置(ChatArgs 顶层,不在 options 里);字段名与
    // Rust QueueItem wire 对齐(seq/id/title/brief/state/target_agent_id/
    // target_pane_id),report 按 item_id 引用所以带 id。
    // v50(2026-09-21 跨 Agent ToDoList):state 三态 pending/running/
    // failed;可选字段缺省 = 键不出现(对齐 Rust None)。
    invokeMock.mockResolvedValueOnce("m_user_msg_q");
    await llmChat("c_conv_q", "x", {
      model: "m",
      thinkingEnabled: false,
      apiKey: "k",
      chatSessionId: "s_q",
      debugCapture: false,
      queue_snapshot: [
        {
          seq: 1,
          id: "q_1",
          title: "联调登录页",
          brief: "验收标准:登录跳转",
          state: "pending",
          target_agent_id: "kimi-code",
          target_pane_id: "tab_1",
        },
        {
          seq: 2,
          id: "q_2",
          title: "无 pane 条目",
          brief: "b",
          state: "running",
          target_agent_id: "opencode",
        },
      ],
    });
    expect(invokeMock).toHaveBeenCalledWith("llm_chat", {
      args: expect.objectContaining({
        queue_snapshot: [
          {
            seq: 1,
            id: "q_1",
            title: "联调登录页",
            brief: "验收标准:登录跳转",
            state: "pending",
            target_agent_id: "kimi-code",
            target_pane_id: "tab_1",
          },
          {
            seq: 2,
            id: "q_2",
            title: "无 pane 条目",
            brief: "b",
            state: "running",
            target_agent_id: "opencode",
          },
        ],
      }),
    });
  });

  it("host 感知映射按原顺序走独立元数据字段，不进 user_text", async () => {
    const ids = ["z-task", "0733ef50-8261-4723-8829-22c3f8321637"];
    await llmChat("conv-perceive", "item_id: task_ref_1", {
      apiKey: "k", model: "m", thinkingEnabled: false, chatSessionId: "cs-perceive", debugCapture: false,
      hostTurn: true, queue_item_ids: ids,
    });
    const payload = invokeMock.mock.calls.find((call) => call[0] === "llm_chat")![1] as {args: {user_text: string; queue_item_ids: string[]}};
    expect(payload.args.queue_item_ids).toEqual(ids);
    expect(payload.args.user_text).not.toContain(ids[1]);
  });

  it("普通回合不能从 wrapper 启用感知映射", async () => {
    await llmChat("conv-user", "普通问题", {
      apiKey: "k", model: "m", thinkingEnabled: false, chatSessionId: "cs-user", debugCapture: false,
      queue_item_ids: ["q_1"],
    });
    const payload = invokeMock.mock.calls.find((call) => call[0] === "llm_chat")![1] as {args: {queue_item_ids?: string[]}};
    expect(payload.args.queue_item_ids).toBeUndefined();
  });

  it("preserves debug_capture=false payload exactly (toggle-off path)", async () => {
    // toggle off 也要正确发出去 —— Rust 端 if !debug_capture 短路,
    // 永远不写盘。这条测锁住 false 值的正确传递。
    invokeMock.mockResolvedValueOnce("m_user_msg_2");
    await llmChat("c_conv_2", "x", {
      model: "m",
      thinkingEnabled: false,
      apiKey: "k",
      chatSessionId: "s_off",
      debugCapture: false,
    });
    expect(invokeMock).toHaveBeenCalledWith("llm_chat", {
      args: expect.objectContaining({
        chat_session_id: "s_off",
        debug_capture: false,
      }),
    });
  });
});

describe("llmDecide wire format (2026-09-22, Phase 1-c 快速决策层)", () => {
  // llm_decide 的 args 内层全 snake_case:state_text / questions /
  // options(与 llm_chat 同一份 ChatOptions,由 buildChatOptions() 从
  // store 构造 —— 两处字段集合必须永远一致,抽函数就是为了消除漂移)。
  // Rust 侧 tripwire:decide_args_deserializes_js_payload /
  // decide_args_rejects_camel_case_payload(llm_commands.rs)。
  it("state_text / questions / options 全 snake_case;question.options 缺省 → null(Noul)", async () => {
    const { llmDecide } = await import("../llmClient");
    const { useStore } = await import("../store");
    const base = useStore.getState().llm;
    useStore.getState().setLLMConfig({
      provider: "openai-compatible",
      model: "m",
      reasoningModel: "rm",
      thinking: true,
      apiKey: "sk-x",
      baseUrl: "https://api.example.com/v1",
      maxContextMessages: 50,
    });
    try {
      invokeMock.mockResolvedValueOnce({
        answers: [{ id: "worth_notify", choice: null, noul: 0.1, confidence: 0.9 }],
      });
      const answers = await llmDecide("事件类型:idle", [
        { id: "worth_notify", instruction: "值得打断吗" },
        { id: "category", instruction: "选一类", options: ["a", "b"] },
      ]);
      expect(invokeMock).toHaveBeenCalledWith("llm_decide", {
        args: {
          state_text: "事件类型:idle",
          questions: [
            { id: "worth_notify", instruction: "值得打断吗", options: null },
            { id: "category", instruction: "选一类", options: ["a", "b"] },
          ],
          options: {
            model: "m",
            reasoning_model: "rm",
            thinking_enabled: true,
            api_key: "sk-x",
            base_url: "https://api.example.com/v1",
            scrub_level: "aggressive",
            locale: "zh-CN",
            use_builtin_chat: false,
            max_context_messages: 50,
            // 2026-09-22(Phase 1-d):buildChatOptions 同源携带
            // decision_enabled(store 默认 true);decide 侧忽略该字段,
            // 但 wire 形状必须与 llm_chat 逐字段一致(共享
            // providerOptionsWire 的意义就是消除漂移)。
            decision_enabled: true,
          },
        },
      });
      expect(answers).toEqual([
        { id: "worth_notify", choice: null, noul: 0.1, confidence: 0.9 },
      ]);
    } finally {
      useStore.getState().setLLMConfig(base);
    }
  });

  it("内置 provider(yunhou):use_builtin_chat=true 且 api_key 置空(与 runAgent 同口径)", async () => {
    const { llmDecide } = await import("../llmClient");
    const { useStore } = await import("../store");
    const base = useStore.getState().llm;
    useStore.getState().setLLMConfig({ provider: "yunhou", apiKey: "leftover-key" });
    try {
      invokeMock.mockResolvedValueOnce({ answers: [] });
      await llmDecide("state", [{ id: "q", instruction: "i" }]);
      expect(invokeMock).toHaveBeenCalledWith("llm_decide", {
        args: expect.objectContaining({
          options: expect.objectContaining({
            use_builtin_chat: true,
            // Round-138 口径:内置模式不上发残留 api_key(Rust 侧忽略,
            // wire 不携带更干净)。
            api_key: "",
          }),
        }),
      });
    } finally {
      useStore.getState().setLLMConfig(base);
    }
  });
});

// ─── coverage gap: debug_* + onShellDebug helpers ───────────────────────
//
// These wrappers round-trip snake_case fields to the Rust debug command
// surface. The Rust side no longer calls them in production (LLM-backend
// round-3 moved debug writes into `llm_commands.rs`), but the wrappers
// stay as wire-format reference + future tool surface. The
// `chat_args_rejects_camel_case_payload` cargo test is the tripwire on
// the Rust side; on the JS side we lock the snake_case shape here.
describe("debug wrappers (snake_case wire format)", () => {
  it("debugWriteTurn sends session_id/turn_index/payload/merge_response_only", async () => {
    invokeMock.mockResolvedValueOnce(undefined);
    const { debugWriteTurn } = await import("../tauri");
    await debugWriteTurn({
      sessionId: "s_dbg1",
      turnIndex: 3,
      payload: { request: { model: "deepseek-v4-flash" } },
      mergeResponseOnly: true,
    });
    expect(invokeMock).toHaveBeenCalledWith("debug_write_turn", {
      args: {
        session_id: "s_dbg1",
        turn_index: 3,
        payload: { request: { model: "deepseek-v4-flash" } },
        merge_response_only: true,
      },
    });
  });

  /// Round-23: lock the wire shape of `llm_last_persist_error`.
  /// It's a singleton exception per CLAUDE.md "Tauri command
  /// call shape" (no `args` field, returns the latest error
  /// string or `None`). The chat UI calls this on app boot and
  /// after each chat turn; if non-null, renders a banner.
  it("llmLastPersistError invokes with no args wrapper (singleton)", async () => {
    invokeMock.mockResolvedValueOnce(null);
    const { llmLastPersistError } = await import("../llmClient");
    const result = await llmLastPersistError();
    expect(result).toBeNull();
    expect(invokeMock).toHaveBeenCalledWith("llm_last_persist_error", undefined);
  });

  it("llmLastPersistError returns the error string when persist failed", async () => {
    invokeMock.mockResolvedValueOnce(
      "ConversationStore write failed: no space left on device",
    );
    const { llmLastPersistError } = await import("../llmClient");
    const result = await llmLastPersistError();
    expect(result).toMatch(/no space left on device/);
  });

  // ── Round-117: PERSIST_DROPS 计数器 wire shape ──────────────────────────
  // Singleton exception (no `args` field),per CLAUDE.md.
  // SettingsDebug 5s 轮询这个命令显示 "Persist drops: N"。
  it("llmPersistDrops invokes with no args wrapper (singleton)", async () => {
    invokeMock.mockResolvedValueOnce(0);
    const { llmPersistDrops } = await import("../llmClient");
    const result = await llmPersistDrops();
    expect(result).toBe(0);
    expect(invokeMock).toHaveBeenCalledWith("llm_persist_drops", undefined);
  });

  it("llmPersistDrops returns the drop count as a number", async () => {
    invokeMock.mockResolvedValueOnce(42);
    const { llmPersistDrops } = await import("../llmClient");
    const result = await llmPersistDrops();
    expect(result).toBe(42);
    expect(typeof result).toBe("number");
  });

  /// Round-56 (2026-06-28): lock the wire shape of `get_app_info`.
  /// Singleton exception per CLAUDE.md "Tauri command call shape"
  /// (no `args` field). The About tab and Chat empty state both
  /// read from `useStore.appInfo` — `App.tsx::useEffect` is the
  /// only call site, so this is the single tripwire that prevents
  /// any future refactor from sneaking in `{ args: {} }` and
  /// breaking the runtime.
  it("getAppInfo invokes with no args wrapper (singleton)", async () => {
    invokeMock.mockResolvedValueOnce({
      version: "1.0.4",
      product_name: "kaya",
      bundle_id: "com.kaya",
      git_commit: "abc1234",
      build_time: "2026-06-28T14:32:01Z",
      build_mode: "release",
    });
    const info = await getAppInfo();
    expect(invokeMock).toHaveBeenCalledWith("get_app_info", undefined);
    // Lock: the call MUST NOT carry an `args` wrapper. Mirrors the
    // probe_env test (line 95) and llmLastPersistError test above.
    const calls = invokeMock.mock.calls;
    const last = calls[calls.length - 1];
    expect(last[1]).toBeUndefined();
    expect(last[1]).not.toEqual(
      expect.objectContaining({ args: expect.anything() }),
    );
    // snake_case field preservation — TS type mirror of Rust AppInfo
    expect(info.version).toBe("1.0.4");
    expect(info.product_name).toBe("kaya");
    expect(info.bundle_id).toBe("com.kaya");
    expect(info.git_commit).toBe("abc1234");
    expect(info.build_time).toBe("2026-06-28T14:32:01Z");
    expect(info.build_mode).toBe("release");
  });

  it("getAppInfo rejects any future camelCase field in the Rust struct (snake_case lock)", async () => {
    // Defensive: if someone changes `AppInfo` to serialize camelCase
    // (e.g. `productName`), the runtime cast at `invoke<AppInfo>` will
    // silently coerce undefined for `product_name`, breaking the UI.
    // This test makes that drift visible: invoke with the camelCase
    // shape and assert the snake_case fields are missing — i.e. we
    // are NOT silently accepting camelCase.
    invokeMock.mockResolvedValueOnce({
      version: "1.0.4",
      productName: "kaya", // camelCase leak
      bundleId: "com.kaya", // camelCase leak
      gitCommit: "abc1234", // camelCase leak
      buildTime: "2026-06-28T14:32:01Z", // camelCase leak
      buildMode: "release", // camelCase leak
    } as unknown as Awaited<ReturnType<typeof getAppInfo>>);
    const info = await getAppInfo();
    // The snake_case fields the UI reads should be undefined here —
    // if they're not, the Rust struct silently accepted camelCase and
    // the test fails loud. This makes future "let's just rename it"
    // PRs visible.
    expect((info as unknown as { product_name?: string }).product_name).toBeUndefined();
    expect((info as unknown as { bundle_id?: string }).bundle_id).toBeUndefined();
    expect((info as unknown as { git_commit?: string }).git_commit).toBeUndefined();
    expect((info as unknown as { build_time?: string }).build_time).toBeUndefined();
    expect((info as unknown as { build_mode?: string }).build_mode).toBeUndefined();
  });

  it("debugListSessions invokes with no args wrapper (empty args)", async () => {
    invokeMock.mockResolvedValueOnce([]);
    const { debugListSessions } = await import("../tauri");
    await debugListSessions();
    expect(invokeMock).toHaveBeenCalledWith("debug_list_sessions", { args: {} });
  });

  it("debugListTurns forwards session_id", async () => {
    invokeMock.mockResolvedValueOnce([]);
    const { debugListTurns } = await import("../tauri");
    await debugListTurns("s_dbg1");
    expect(invokeMock).toHaveBeenCalledWith("debug_list_turns", {
      args: { session_id: "s_dbg1" },
    });
  });

  it("debugReadTurn forwards session_id + turn_index", async () => {
    invokeMock.mockResolvedValueOnce({ request: null, response: null });
    const { debugReadTurn } = await import("../tauri");
    await debugReadTurn("s_dbg1", 5);
    expect(invokeMock).toHaveBeenCalledWith("debug_read_turn", {
      args: { session_id: "s_dbg1", turn_index: 5 },
    });
  });

  it("debugPurgeAll invokes with empty args", async () => {
    invokeMock.mockResolvedValueOnce({ sessions_removed: 0, turns_removed: 0 });
    const { debugPurgeAll } = await import("../tauri");
    await debugPurgeAll();
    expect(invokeMock).toHaveBeenCalledWith("debug_purge_all", { args: {} });
  });
});

// ===== v1.1.7: openExternalUrl scheme allowlist + IPC 转发 =====
import { openExternalUrl } from "../tauri";
import { openUrlMock } from "../../test/setup";

describe("openExternalUrl (v1.1.7: chat link-click 走 macOS 默认浏览器)", () => {
  beforeEach(() => {
    openUrlMock.mockReset();
    openUrlMock.mockResolvedValue(undefined);
  });

  it("https://x.com → 调 openUrl('https://x.com/'),返 true", async () => {
    const ok = await openExternalUrl("https://x.com");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledTimes(1);
    expect(openUrlMock).toHaveBeenCalledWith("https://x.com/");
  });

  it("http:// 同样放行(opener:default 的 allow-open-url 也覆盖)", async () => {
    const ok = await openExternalUrl("http://example.com/path?q=1");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith("http://example.com/path?q=1");
  });

  it("mailto: 放行(users@host)", async () => {
    const ok = await openExternalUrl("mailto:hi@example.com");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith("mailto:hi@example.com");
  });

  it("tel: 放行(国际拨号 + 加号)", async () => {
    const ok = await openExternalUrl("tel:+1-555-1234");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith("tel:+1-555-1234");
  });

  it("javascript:alert(1) → 不调 opener/fallback,返 false(prompt injection 防御)", async () => {
    const windowOpen = vi.spyOn(window, "open");
    try {
      const ok = await openExternalUrl("javascript:alert(1)");
      expect(ok).toBe(false);
      expect(openUrlMock).not.toHaveBeenCalled();
      expect(windowOpen).not.toHaveBeenCalled();
    } finally {
      windowOpen.mockRestore();
    }
  });

  it("data:text/html,<script>...</script> → 不调 openUrl", async () => {
    const ok = await openExternalUrl("data:text/html,<script>alert(1)</script>");
    expect(ok).toBe(false);
    expect(openUrlMock).not.toHaveBeenCalled();
  });

  it("file:///etc/passwd → 不调 openUrl(本地文件暴露防护)", async () => {
    const ok = await openExternalUrl("file:///etc/passwd");
    expect(ok).toBe(false);
    expect(openUrlMock).not.toHaveBeenCalled();
  });

  it("vbscript: → 不调 openUrl", async () => {
    const ok = await openExternalUrl("vbscript:msgbox(1)");
    expect(ok).toBe(false);
    expect(openUrlMock).not.toHaveBeenCalled();
  });

  it("畸形 URL('not a url')静默吞,不抛、不调 openUrl", async () => {
    const ok = await openExternalUrl("not a url");
    expect(ok).toBe(false);
    expect(openUrlMock).not.toHaveBeenCalled();
  });

  it("authority / scheme 内部空白不拼接成另一个合法 URL", async () => {
    for (const malformed of ["https://exa mple.com", "http s://example.com"]) {
      const ok = await openExternalUrl(malformed);
      expect(ok).toBe(false);
    }
    expect(openUrlMock).not.toHaveBeenCalled();
  });

  it("空字符串 '' → 返 false, 0 调用", async () => {
    const ok = await openExternalUrl("");
    expect(ok).toBe(false);
    expect(openUrlMock).not.toHaveBeenCalled();
  });

  it("非 string 输入(null / undefined / 123)→ 返 false, 不抛", async () => {
    expect(await openExternalUrl(null as unknown as string)).toBe(false);
    expect(await openExternalUrl(undefined as unknown as string)).toBe(false);
    expect(await openExternalUrl(123 as unknown as string)).toBe(false);
    expect(openUrlMock).not.toHaveBeenCalled();
  });

  it("大小写不敏感:HTTPS://x.com → 放行(浏览器常见大写 scheme)", async () => {
    const ok = await openExternalUrl("HTTPS://x.com/Path");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith("https://x.com/Path");
  });

  it("openUrl IPC 失败时仍然 resolve(false),不在 WebView 内打开备用窗口", async () => {
    openUrlMock.mockRejectedValueOnce(new Error("IPC boom"));
    const windowOpen = vi.spyOn(window, "open");

    try {
      const ok = await openExternalUrl("https://x.com");

      expect(ok).toBe(false);
      expect(openUrlMock).toHaveBeenCalledTimes(1);
      expect(windowOpen).not.toHaveBeenCalled();
    } finally {
      windowOpen.mockRestore();
    }
  });

  // ===== v1.1.7 hotfix: trailing-punct canonicalize =====
  // 背景:remark-gfm autolink 不识别全角 punctuation 作为终止边界,LLM 输出
  // "(apply：https://pay.weixin.qq.com）" 时,GFM 把全角 ）吞进 href;
  // Node URL parser 进一步把全角 IDN 化塞进 hostname 让 raw 字符串里的 noise
  // 看不见。canonicalizeHttpHref 必须剥 raw 末尾的 GFM-noise 集再 parse。
  //
  // Empirically derived GFM-noise 集 (probe3 + probe5):
  //   - ASCII 半角起始符 (`(` `[` `{`)  GFM 视为 URL 一部分, 不 trim
  //   - 全角 close (`）` `〉` `》` `」` `』` `】` `〕`)  GFM 不识别, 不 trim
  //   - 全角 open (`（` `【` `〔` `〈` `《` `「` `『`)  同
  //   - 全角 sentence punct (。/，/、/；/：/！/？)  同
  //   - 引号 (U+201D / U+2019)
  // 不含 ASCII 半角 close (`)` `]` `}` `<`) —— GFM 自身就 trim 它们,ReactMarkdown
  // 不会带过来。
  it("trailing 全角 ）(用户报告)被 GFM autolink 吞:canonicalize 剥成 'https://pay.weixin.qq.com/'", async () => {
    const ok = await openExternalUrl("https://pay.weixin.qq.com）");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledTimes(1);
    expect(openUrlMock).toHaveBeenCalledWith("https://pay.weixin.qq.com/");
  });

  it("trailing 全角 」:剥成 host 干净 URL", async () => {
    const ok = await openExternalUrl("https://pay.weixin.qq.com」");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith("https://pay.weixin.qq.com/");
  });

  it("trailing 全角 『:同样剥", async () => {
    const ok = await openExternalUrl("https://pay.weixin.qq.com』");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith("https://pay.weixin.qq.com/");
  });

  it("trailing 全角 。 ideographic full stop:同样剥", async () => {
    const ok = await openExternalUrl("https://pay.weixin.qq.com。");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith("https://pay.weixin.qq.com/");
  });

  it("多层混合全角标点 `）」`:逐层剥到 host 干净", async () => {
    const ok = await openExternalUrl("https://pay.weixin.qq.com）」");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith("https://pay.weixin.qq.com/");
  });

  it("GFM markdown-link 实际输出含全角 ):真实场景", async () => {
    // 用户报告的截图实际就是这一形态:remark 把 markdown 文本里的全角 ) 吞进 url
    const ok = await openExternalUrl("https://pay.weixin.qq.com）");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith("https://pay.weixin.qq.com/");
  });

  it("合法 wiki URL (https://en.wikipedia.org/wiki/Foo_(bar)) path 末 ) 不在 noise 集 → 不剥", async () => {
    const ok = await openExternalUrl("https://en.wikipedia.org/wiki/Foo_(bar)");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith("https://en.wikipedia.org/wiki/Foo_(bar)");
  });

  it("合法 URL 中部含 (bar):不动", async () => {
    const ok = await openExternalUrl("https://pay.weixin.qq.com/foo(bar)");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith("https://pay.weixin.qq.com/foo(bar)");
  });

  it("合法 ?q=) querystring:半角 ) 不在 noise 集(GFM 自身就 trim)→ 不剥", async () => {
    const ok = await openExternalUrl("https://api.example.com/search?q=)");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith("https://api.example.com/search?q=)");
  });

  it("malformed URL(只有左括号)剥 16 轮仍不收敛:返 false", async () => {
    const ok = await openExternalUrl("(https://pay.weixin.qq.com");
    expect(ok).toBe(false);
    expect(openUrlMock).not.toHaveBeenCalled();
  });

  it("trailing-punct 不能绕过 javascript: scheme allowlist", async () => {
    const ok = await openExternalUrl("javascript:alert(1)）");
    expect(ok).toBe(false);
    expect(openUrlMock).not.toHaveBeenCalled();
  });

  it("clean mailto: canonicalize 后原样放行", async () => {
    const ok = await openExternalUrl("mailto:a@b.com");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith("mailto:a@b.com");
  });

  // ===== v1.1.7 review fix follow-ups =====
  // review 发现 regex char class 漏掉部分全角 close 标点。
  it("trailing 全角 】/〉/》在 host 上同样剥干净", async () => {
    for (const suffix of ["】", "〉", "》"]) {
      const ok = await openExternalUrl(`https://pay.weixin.qq.com${suffix}`);
      expect(ok).toBe(true);
      expect(openUrlMock).toHaveBeenLastCalledWith("https://pay.weixin.qq.com/");
    }
  });

  it("保留 pathname 尾部合法的括号/方括号", async () => {
    for (const suffix of ["(", "[", "{"]) {
      const ok = await openExternalUrl(`https://example.com/path${suffix}`);
      expect(ok).toBe(true);
      expect(openUrlMock).toHaveBeenLastCalledWith(
        `https://example.com/path${suffix === "{" ? "%7B" : suffix}`,
      );
    }
  });

  // LLM 输出的 `[mail](mailto:a@b）)` 会把全角 ）原样传给 macOS Mail。
  it("trailing 全角 ）在 mailto: 上:canonicalize 同样剥", async () => {
    const ok = await openExternalUrl("mailto:a@b.com）");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith("mailto:a@b.com");
  });

  it("trailing 全角 」在 tel: 上:同样剥", async () => {
    const ok = await openExternalUrl("tel:+1-555-1234」");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith("tel:+1-555-1234");
  });

  it("trailing 半角空格 + 全角 」组合:初次 parse 失败 → catch path strip 后重试 (line 800-801)", async () => {
    // 构造一个让 new URL() 初次 throw 的 URL:`https://x.com 」` (空格 + 全角 」)
    // jsdom URL parser 在 `https://x.com 」` 上抛 TypeError("Invalid URL")。
    // canonicalizeHttpHref 的 catch path:shouldStripTrailingUrlNoise 返回 true
    // (尾部 」 在 noise 集),strip 后 `https://x.com ` 长度 > 0 且 ≠ cur,
    // 走 line 800-801 `cur = stripped; continue;` 分支。
    //
    // 第二轮:`https://x.com ` jsdom 接受 → 转 `https://x.com/` →
    // 末尾没 noise,空格命中 line 816 的 `/\s/.test(cur)` → http(s) percent-encode
    // 为 `https://x.com%20` → 第三轮再 parse 失败 → catch 但
    // shouldStripTrailingUrlNoise 返回 false (没尾部 noise) → return null → 整体
    // canonicalizeHttpHref 返 null → openExternalUrl 返 false → 不调 openUrl。
    //
    // 这条覆盖了 line 800-801 (parse 失败 → strip 成功 → continue) 的真实路径。
    const ok = await openExternalUrl("https://x.com 」");
    expect(ok).toBe(false);
    expect(openUrlMock).not.toHaveBeenCalled();
  });

  // review angle B:LLM 输出 `mailto: a@b.com` (parens 内空格) 是 v1.1.7 review
  // 抓到的 case。早期 round 我无条件 strip `\s+` 会破坏 search query
  // `?q=hello world` 这种合法 user 数据。改:http(s) percent-encode raw space,
  // mailto/tel 含 raw space 直接 reject (macOS Mail 不接受 percent-encoded
  // mailto;reject 比无声发坏地址安全)。
  it("mailto: 后带空格(`mailto: a@b.com`):reject(macOS Mail 拒 percent-encoded mailto)", async () => {
    const ok = await openExternalUrl("mailto: a@b.com");
    expect(ok).toBe(false);
    expect(openUrlMock).not.toHaveBeenCalled();
  });

  // http(s) search query 含 raw space —— percent-encode 为 %20 而不是 strip
  it("http URL 含 raw space (`?q=hello world`):percent-encode 为 %20,不 strip user 数据", async () => {
    const ok = await openExternalUrl("https://example.com/search?q=hello world");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith("https://example.com/search?q=hello%20world");
  });

  it("http URL path 含 raw space (`/path with space/file`):percent-encode 为 %20", async () => {
    const ok = await openExternalUrl("https://gitlab.com/group/project/-/blob/main/path with space/README.md");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith(
      "https://gitlab.com/group/project/-/blob/main/path%20with%20space/README.md",
    );
  });

  // review angle C:canonicalize 之前无条件剥 legal URL 末尾 `>` (path 数据)。
  // 跟之前 Alt #4 的 "we always strip GFM noise" 契约冲突 —— GFM autolink 偶发
  // 吞 `>`,但 `>` 是合法 URL path char,user 真要写 `[a](https://x.com/foo>)`
  // 时 `>` 是合法 path 数据。决定:不剥 `>`。
  // NOTE:Node URL parser 把 path 里 `>` percent-encode 为 `%3E`(spec-compliant
  // canonical form),所以 toString() 输出 `https://example.com/foo%3E` 是正确的
  // canonical 形式,等价资源。
  it("trailing 半角 > 是合法 URL path 数据:不剥,canonicalize percent-encode 为 %3E", async () => {
    const ok = await openExternalUrl("https://example.com/foo>");
    expect(ok).toBe(true);
    expect(openUrlMock).toHaveBeenCalledWith("https://example.com/foo%3E");
  });
});

describe("onShellDebug", () => {
  it("subscribes to 'shell:debug' and unwraps payload to the handler", async () => {
    let received: string | undefined;
    const { onShellDebug } = await import("../tauri");
    const unlisten = await onShellDebug((msg) => {
      received = msg;
    });
    // The mock captured the handler; invoke it directly with a
    // fake event payload to verify the wrapper extracts .payload.
    const calls = (await import("../../test/setup")).listenMock.mock.calls;
    expect(calls.some((c) => c[0] === "shell:debug")).toBe(true);
    const call = calls.find((c) => c[0] === "shell:debug")!;
    const handler = call[1] as (e: { payload: unknown }) => void;
    handler({ payload: "PTY started: cols=120 rows=40" });
    expect(received).toBe("PTY started: cols=120 rows=40");
    unlisten();
  });
});

describe("onShellOutput — idempotency guard cache", () => {
  // The onShellOutput wrapper has the same idempotency pattern as
  // registerLlmEventListener: cache the unlisten fn module-globally so
  // re-mounts (or StrictMode double-mount) don't double-register. The
  // branches at if (shellOutputUnlisten) return cached / if
  // (shellOutputPromise) return in-flight are not exercised by the
  // Terminal.test.tsx flow because that test always resets the cache
  // between mounts via __resetShellOutputListenerForTests. Direct
  // coverage here locks the cache-hit path so a future refactor can't
  // silently break it.
  it("returns the same unlisten on second call without re-invoking listen()", async () => {
    const { onShellOutput, __resetShellOutputListenerForTests } = await import("../tauri");
    const { listenMock } = await import("../../test/setup");
    // Make sure the cache is clean before this test runs.
    __resetShellOutputListenerForTests();
    listenMock.mockClear();

    const handler1 = () => {};
    const handler2 = () => {};
    const unlisten1 = await onShellOutput(handler1);
    // Second call with a different handler should hit the cache and
    // NOT invoke listen() a second time.
    const unlisten2 = await onShellOutput(handler2);

    // listen() was called exactly once for 'shell:output'.
    const shellOutputCalls = listenMock.mock.calls.filter(
      (c) => c[0] === "shell:output",
    );
    expect(shellOutputCalls.length).toBe(1);
    // Both unlisten fns are the same wrapper (cache hit).
    expect(unlisten1).toBe(unlisten2);

    unlisten1();
  });

  it("shellOutputHandler getter is updated on each call (closure-snapshots latest handler)", async () => {
    const { onShellOutput, __resetShellOutputListenerForTests } = await import("../tauri");
    __resetShellOutputListenerForTests();

    let received: string | null = null;
    const handlerA = (p: { data: string }) => {
      received = `A:${p.data}`;
    };
    const unlistenA = await onShellOutput(handlerA);
    // After a re-register (in production: re-mount of <Terminal>),
    // the wrapper points at the NEW handler. The underlying Tauri
    // listen() is not re-invoked (cache), so the latest handler is
    // what fires when Rust emits shell:output.
    const handlerB = (p: { data: string }) => {
      received = `B:${p.data}`;
    };
    const unlistenB = await onShellOutput(handlerB);

    // Manually fire the registered listen() handler with a fake event.
    const { listenMock } = await import("../../test/setup");
    const calls = listenMock.mock.calls.filter(
      (c) => c[0] === "shell:output",
    );
    expect(calls.length).toBe(1);
    const handler = calls[0][1] as (e: { payload: unknown }) => void;
    handler({ payload: { session_id: "s1", kind: "stdout", data: "hello" } });
    expect(received).toBe("B:hello");

    unlistenA(); // no-op: this is the cached wrapper, only one unlisten matters
    unlistenB();
  });

  it("concurrent onShellOutput calls return the same in-flight promise", async () => {
    // Branch coverage: `if (shellOutputPromise) return shellOutputPromise;`
    // fires when a second call lands while the first listen() is still
    // in flight. Promise.all schedules both into the same microtask,
    // so the second call sees the in-flight shellOutputPromise and
    // the cache returns it. Both callers then continue past the await
    // together — the only listen() call is the first one.
    const { onShellOutput, __resetShellOutputListenerForTests } = await import("../tauri");
    __resetShellOutputListenerForTests();

    const { listenMock } = await import("../../test/setup");
    listenMock.mockClear();

    const [u1, u2] = await Promise.all([
      onShellOutput(() => {}),
      onShellOutput(() => {}),
    ]);
    // Only one listen() call — the in-flight promise is reused.
    const calls = listenMock.mock.calls.filter((c) => c[0] === "shell:output");
    expect(calls.length).toBe(1);
    // 2026-08-18 review 缺陷 #9 修复后契约:并发调用者拿到【同一个
    // wrapped】,而不是各自 wrap 裸 raw —— 旧实现并发第二次调用返回
    // 裸 raw unlisten,调用它会拆掉 listener 但模块缓存里仍留着第一个
    // 调用者的 wrapped,之后重注册直接返回死缓存(listener 静默失活)。
    expect(u1).toBe(u2);

    u1();
  });

  it("并发第二次调用者的 unlisten 同样清理缓存,重注册重新 listen(review 缺陷 #9)", async () => {
    const { onShellOutput, __resetShellOutputListenerForTests } = await import("../tauri");
    __resetShellOutputListenerForTests();
    const { listenMock } = await import("../../test/setup");
    listenMock.mockClear();

    const [u1, u2] = await Promise.all([
      onShellOutput(() => {}),
      onShellOutput(() => {}),
    ]);
    // 用并发第二次调用拿到的 unlisten 拆监听。
    u2();

    // 重注册必须重新走 listen()(缓存已被 u2 清空),而不是返回死缓存。
    listenMock.mockClear();
    const u3 = await onShellOutput(() => {});
    const callsAfter = listenMock.mock.calls.filter(
      (c) => c[0] === "shell:output",
    );
    expect(callsAfter.length).toBe(1);
    // 新 wrapped 是全新对象(旧缓存已被 u2 清空)且可正常使用。
    expect(u3).not.toBe(u1);
    u3();
  });
});

// =====================================================================
// Round-137 auth wrappers wire shape
// =====================================================================
// 注意:测试用例内通过 `await import("../tauri")` 动态加载,以使每条用例的
// vi.stubEnv / vi.resetModules 生效(STAGING 在模块加载时锁定,必须 reset
// 后才能拿到新值)。顶部不再做静态 import。

describe("round-137 auth wrappers wire shape", () => {
  // 2026-07-31 P2-2 修复:STAGING 不再 || DEV fallback,必须在测试里
  // 显式 stub VITE_YUNHOU_ENV=staging 才能让 staging=true(vitest 默认
  // DEV=true 不再触发)。authCompleteCallback 不读 STAGING,无需 stub。
  beforeEach(() => {
    vi.stubEnv("VITE_YUNHOU_ENV", "staging");
    vi.resetModules();
  });

  afterEach(() => {
    vi.unstubAllEnvs();
    vi.resetModules();
  });

  it("authCompleteCallback sends snake_case args (latent round-130 bug fix)", async () => {
    const { authCompleteCallback: reloaded } = await import("../tauri");
    await reloaded("at123", "rt456");
    expect(invokeMock).toHaveBeenCalledWith("auth_complete_callback", {
      args: { access_token: "at123", refresh_token: "rt456" },
    });

    invokeMock.mockClear();
    await reloaded("at123", "rt456", "google");
    expect(invokeMock).toHaveBeenCalledWith("auth_complete_callback", {
      args: { access_token: "at123", refresh_token: "rt456", provider: "google" },
    });

    invokeMock.mockClear();
    await reloaded("at123", "rt456", "auto");
    expect(invokeMock).toHaveBeenCalledWith("auth_complete_callback", {
      args: { access_token: "at123", refresh_token: "rt456", provider: "auto" },
    });
  });

  it("authStartWechat sends { args: { staging: true } } (vitest is dev mode)", async () => {
    const { authStartWechat: reloaded } = await import("../tauri");
    await reloaded();
    expect(invokeMock).toHaveBeenCalledWith("auth_start_wechat", {
      args: { staging: true },
    });
  });

  it("authOpenPricing sends { args: { plan, staging: true } }", async () => {
    const { authOpenPricing: reloaded } = await import("../tauri");
    await reloaded("monthly");
    expect(invokeMock).toHaveBeenCalledWith("auth_open_pricing", {
      args: { plan: "monthly", staging: true },
    });
  });

  it("authOpenConsole sends { args: { staging: true } }", async () => {
    const { authOpenConsole: reloaded } = await import("../tauri");
    await reloaded();
    expect(invokeMock).toHaveBeenCalledWith("auth_open_console", {
      args: { staging: true },
    });
  });
});

// Round-137 review-6: release dev-build (tauri build -c tauri.dev.conf.json)
// 时 import.meta.env.DEV=false,前端必须仍发 staging=true。锁住
// VITE_YUNHOU_ENV 注入路径。`vi.stubEnv` 在 vitest 1.x 改名为
// `vi.stubEnv`/`vi.unstubAllEnvs`,需要 import { vi } from 'vitest'。
describe("round-137 review-6 VITE_YUNHOU_ENV override", () => {
  afterEach(() => {
    vi.unstubAllEnvs();
    vi.resetModules();
  });

  it("authStartWechat sends staging=true when VITE_YUNHOU_ENV=staging (release dev-build)", async () => {
    vi.stubEnv("VITE_YUNHOU_ENV", "staging");
    vi.stubEnv("DEV", false);
    vi.resetModules();
    const { authStartWechat: reloaded } = await import("../tauri");
    await reloaded();
    expect(invokeMock).toHaveBeenCalledWith("auth_start_wechat", {
      args: { staging: true },
    });
  });

  it("authOpenPricing sends staging=true when VITE_YUNHOU_ENV=staging", async () => {
    vi.stubEnv("VITE_YUNHOU_ENV", "staging");
    vi.stubEnv("DEV", false);
    vi.resetModules();
    const { authOpenPricing: reloaded } = await import("../tauri");
    await reloaded("yearly");
    expect(invokeMock).toHaveBeenCalledWith("auth_open_pricing", {
      args: { plan: "yearly", staging: true },
    });
  });
});

// 2026-07-31 P2-2 修复:去掉 `|| import.meta.env.DEV` fallback。
// 之前 DEV=true(vite dev server)就让 STAGING=true,跟 Rust identifier
// 判定漂移 —— `npm run tauri dev`(prod identifier=Rust staging=false)
// 下前端 STAGING=true,token 落错 keychain,重启丢登录。
// 现在单一信号源 = VITE_YUNHOU_ENV,DEV=true 单独不触发 staging。
describe("2026-07-31 P2-2 STAGING drops DEV fallback", () => {
  afterEach(() => {
    vi.unstubAllEnvs();
    vi.resetModules();
  });

  it("authStartWechat sends staging=false when DEV=true but VITE_YUNHOU_ENV unset", async () => {
    vi.stubEnv("VITE_YUNHOU_ENV", undefined);
    vi.stubEnv("DEV", true);
    vi.resetModules();
    const { authStartWechat: reloaded } = await import("../tauri");
    await reloaded();
    expect(invokeMock).toHaveBeenCalledWith("auth_start_wechat", {
      args: { staging: false },
    });
  });

  it("authStartWechat sends staging=true when DEV=true AND VITE_YUNHOU_ENV=staging (tauri:dev 流)", async () => {
    // `npm run tauri:dev` → vite mode=development → .env.development 注入
    // VITE_YUNHOU_ENV=staging,同时 DEV=true。两个信号同向,STAGING=true。
    vi.stubEnv("VITE_YUNHOU_ENV", "staging");
    vi.stubEnv("DEV", true);
    vi.resetModules();
    const { authStartWechat: reloaded } = await import("../tauri");
    await reloaded();
    expect(invokeMock).toHaveBeenCalledWith("auth_start_wechat", {
      args: { staging: true },
    });
  });
});

// =====================================================================
// P1 task5 fix1 (2026-08-16): control_grant wrappers wire shape
// =====================================================================
// 三个 command 的 Rust 签名是顶层参数(src-tauri/src/pty_tauri.rs)。
// 仓库约定(CLAUDE.md "Tauri command call shape" + closeShellSession
// 先例):Tauri 2 不做 case 转换,wire 必须显式 snake_case —— camelCase
// 会静默反序列化失败。这里锁 invoke 的 cmd 名 + snake_case 键名 + 参数值。

import {
  controlGrantList,
  controlGrantRequest,
  controlGrantRespond,
  controlGrantRevoke,
} from "../tauri";

describe("control_grant wrappers — wire shape (P1 task5)", () => {
  it("controlGrantRespond sends snake_case top-level keys", async () => {
    await controlGrantRespond("tab-1", "claude-code", 8152, true);
    expect(invokeMock).toHaveBeenCalledWith("control_grant_respond", {
      tab_id: "tab-1",
      agent_id: "claude-code",
      pid: 8152,
      allow: true,
    });
  });

  it("controlGrantRespond allow=false 路径键名一致", async () => {
    await controlGrantRespond("tab-2", "kimi-code", 9200, false);
    expect(invokeMock).toHaveBeenCalledWith("control_grant_respond", {
      tab_id: "tab-2",
      agent_id: "kimi-code",
      pid: 9200,
      allow: false,
    });
  });

  it("controlGrantRevoke sends snake_case tab_id", async () => {
    await controlGrantRevoke("tab-3");
    expect(invokeMock).toHaveBeenCalledWith("control_grant_revoke", {
      tab_id: "tab-3",
    });
  });

  // 2026-09-22(Task 4,spec §6.1):队列派发顺带授权 —— 前端主动请求授权,
  // 与 respond/revoke 同 snake_case 顶层键 wire 约定。
  it("controlGrantRequest: snake_case wire", async () => {
    await controlGrantRequest("pane_1");
    expect(invokeMock).toHaveBeenCalledWith("control_grant_request", { tab_id: "pane_1" });
  });

  it("controlGrantList is a no-arg invoke", async () => {
    await controlGrantList();
    // setup 的 invoke mock 把缺失的第二参透传为 undefined(见 probe_env
    // 先例):锁 cmd 名 + 无 args 负载。
    const calls = invokeMock.mock.calls.filter(
      (c) => c[0] === "control_grant_list",
    );
    expect(calls).toHaveLength(1);
    expect(calls[0][1]).toBeUndefined();
  });
});

// =====================================================================
// P2-F1 (2026-08-17):agent_config_edit_respond —— wire shape 锁。
// =====================================================================

import { agentConfigEditRespond } from "../tauri";

describe("agent_config_edit_respond wrapper — wire shape (P2-F1)", () => {
  it("agentConfigEditRespond sends snake_case top-level keys", async () => {
    await agentConfigEditRespond("conv-1", "claude-code", true, ["model"]);
    expect(invokeMock).toHaveBeenCalledWith("agent_config_edit_respond", {
      conversation_id: "conv-1",
      agent_id: "claude-code",
      allow: true,
      keys: ["model"],
    });
  });

  it("agentConfigEditRespond allow=false 路径键名一致", async () => {
    await agentConfigEditRespond("conv-2", "kimi-code", false, ["base_url"]);
    expect(invokeMock).toHaveBeenCalledWith("agent_config_edit_respond", {
      conversation_id: "conv-2",
      agent_id: "kimi-code",
      allow: false,
      keys: ["base_url"],
    });
  });
});

// =====================================================================
// coding 模式(2026-08-17):interaction_waiting_now —— 主动查询当前等待
// 决策的 tab 清单。无参 invoke,锁 cmd 名。
// =====================================================================

import { interactionWaitingNow } from "../tauri";

describe("interaction_waiting_now wrapper — wire shape (coding 模式)", () => {
  it("interactionWaitingNow is a no-arg invoke", async () => {
    await interactionWaitingNow();
    const calls = invokeMock.mock.calls.filter(
      (c) => c[0] === "interaction_waiting_now",
    );
    expect(calls).toHaveLength(1);
    expect(calls[0][1]).toBeUndefined();
  });
});

// =====================================================================
// idle 回填通道(2026-08-21,子任务 2):interaction_idle_now —— 主动查询
// 当前空闲(对方跑完了)的 tab 清单。无参 invoke,锁 cmd 名。
// =====================================================================

describe("interaction_idle_now wrapper — wire shape (idle 回填)", () => {
  it("interactionIdleNow is a no-arg invoke", async () => {
    await interactionIdleNow();
    const calls = invokeMock.mock.calls.filter(
      (c) => c[0] === "interaction_idle_now",
    );
    expect(calls).toHaveLength(1);
    expect(calls[0][1]).toBeUndefined();
  });
});
describe("intl REGION + authStartGithub", () => {
  afterEach(() => {
    vi.unstubAllEnvs();
    vi.resetModules();
  });

  it("REGION defaults to cn when VITE_YUNHOU_REGION unset", async () => {
    vi.stubEnv("VITE_YUNHOU_REGION", undefined);
    vi.resetModules();
    const { REGION } = await import("../tauri");
    expect(REGION).toBe("cn");
  });

  it("REGION is intl when VITE_YUNHOU_REGION=intl", async () => {
    vi.stubEnv("VITE_YUNHOU_REGION", "intl");
    vi.resetModules();
    const { REGION } = await import("../tauri");
    expect(REGION).toBe("intl");
  });

  it("authStartGithub sends { args: { staging } }", async () => {
    vi.stubEnv("VITE_YUNHOU_ENV", "staging");
    vi.resetModules();
    const { authStartGithub: reloaded } = await import("../tauri");
    await reloaded();
    expect(invokeMock).toHaveBeenCalledWith("auth_start_github", {
      args: { staging: true },
    });
  });

  it("authStartGoogle sends { args: { staging } }", async () => {
    vi.stubEnv("VITE_YUNHOU_ENV", "staging");
    vi.resetModules();
    const { authStartGoogle: reloaded } = await import("../tauri");
    await reloaded();
    expect(invokeMock).toHaveBeenCalledWith("auth_start_google", {
      args: { staging: true },
    });
  });
});

// ─── 2026-08-21 IM channel(Task 8): channelClient invoke wrappers ──────
//
// Rust 契约(src-tauri/src/channel_tauri.rs):
//   - channel_start 签名是 `args: ChannelStartArgs` → 包 `{ args }`,字段
//     snake_case(Rust 侧 `channel_args_deserializes_js_payload` tripwire
//     锁死;camelCase 会反序列化失败 → 启动拿到 undefined 字段)。
//   - channel_stop / channel_status 只有 managed State 参数 → 不传 args。
describe("IM channel invoke wrappers (channelClient)", () => {
  it("channelStart wraps snake_case params under args", async () => {
    const { channelStart } = await import("../channelClient");
    await channelStart({
      kind: "feishu",
      app_id: "cli_a1",
      allowlist: ["ou_x"],
      model: "deepseek-v4-flash",
      reasoning_model: null,
      thinking_enabled: false,
      api_key: "",
      base_url: "https://api.deepseek.com/v1",
      locale: "zh-CN",
      // coding 模式总闸快照(2026-08-22 镜像对齐):随 start 下发
      coding_mode: false,
      // v38(2026-08-22 镜像开关): start args 携带 mirror_enabled
      mirror_enabled: false,
    });
    expect(invokeMock).toHaveBeenCalledWith("channel_start", {
      args: {
        kind: "feishu",
        app_id: "cli_a1",
        allowlist: ["ou_x"],
        model: "deepseek-v4-flash",
        reasoning_model: null,
        thinking_enabled: false,
        api_key: "",
        base_url: "https://api.deepseek.com/v1",
        locale: "zh-CN",
        coding_mode: false,
        mirror_enabled: false,
      },
    });
  });

  // 2026-09-20 Slack 渠道(Task 6):kind union 含 "slack";slack 无 app_id
  // 概念(凭据全走 keychain),wire 上 app_id 传空串(Rust 侧忽略)。
  it("channelStart accepts slack kind with snake_case payload", async () => {
    const { channelStart } = await import("../channelClient");
    await channelStart({
      kind: "slack",
      app_id: "",
      allowlist: ["U123"],
      model: "deepseek-v4-flash",
      reasoning_model: null,
      thinking_enabled: false,
      api_key: "k",
      base_url: "https://example.com",
      locale: "zh-CN",
      coding_mode: false,
      mirror_enabled: false,
    });
    expect(invokeMock).toHaveBeenCalledWith("channel_start", {
      args: expect.objectContaining({
        kind: "slack",
        app_id: "",
        allowlist: ["U123"],
      }),
    });
  });

  it("channelStop is a no-arg invoke", async () => {
    const { channelStop } = await import("../channelClient");
    await channelStop();
    const calls = invokeMock.mock.calls.filter((c) => c[0] === "channel_stop");
    expect(calls).toHaveLength(1);
    expect(calls[0]![1]).toBeUndefined();
  });

  it("channelStatus is a no-arg invoke and returns the payload", async () => {
    const { channelStatus } = await import("../channelClient");
    invokeMock.mockResolvedValueOnce({
      running: true,
      kind: "feishu",
      last_error: null,
      // B1(2026-08-26):镜像绑定状态(与 Rust ChannelStatusPayload 对齐)
      mirror_target: false,
      // 2026-09-06(任务 8):WS 活性快照 + 非准入丢弃计数(Rust 恒序列化)
      last_frame_at: 1757000000,
      last_inbound_at: 1757000100,
      dropped_not_allowlisted: 3,
    });
    const out = await channelStatus();
    const calls = invokeMock.mock.calls.filter(
      (c) => c[0] === "channel_status",
    );
    expect(calls).toHaveLength(1);
    expect(calls[0]![1]).toBeUndefined();
    expect(out).toEqual({
      running: true,
      kind: "feishu",
      last_error: null,
      mirror_target: false,
      last_frame_at: 1757000000,
      last_inbound_at: 1757000100,
      dropped_not_allowlisted: 3,
    });
  });

  // ── 2026-08-22 Task 3:任务清单快照同步 ─────────────────────────────────

  it("channelSyncTasks wraps tasks under args", async () => {
    const { channelSyncTasks } = await import("../channelClient");
    // 2026-09-21 全局 Todo(v49):folder 随文件夹砍除从投影移除。
    await channelSyncTasks([{ title: "t1", completed: false, in_progress: false }]);
    expect(invokeMock).toHaveBeenCalledWith("channel_sync_tasks", {
      args: { tasks: [{ title: "t1", completed: false, in_progress: false }] },
    });
  });

  // ── 2026-08-22 飞书镜像对齐 P1(Task 8):运行中扳动镜像开关 ─────────────

  it("channelSetMirror wraps enabled under args", async () => {
    const { channelSetMirror } = await import("../channelClient");
    await channelSetMirror(true);
    expect(invokeMock).toHaveBeenCalledWith("channel_set_mirror", { args: { enabled: true } });
  });

  // ── 2026-08-22 一致性修复:coding 总闸实时同步 ──────────────────────────

  it("channelSetCodingMode wraps boolean under args", async () => {
    const { channelSetCodingMode } = await import("../channelClient");
    await channelSetCodingMode(true);
    expect(invokeMock).toHaveBeenCalledWith("channel_set_coding_mode", {
      args: { enabled: true },
    });
  });

  // ── 2026-09-06 任务 6:tab 标题快照推送 ─────────────────────────────────

  it("channelSetTabTitles wraps [paneId, title] tuples under args", async () => {
    // wire 形状 `{ args: { titles: [["<pane_id>","<title>"], ...] } }`
    // (serde 元组形态;key 与 watcher view.tab_id 同命名空间 = paneId),
    // 与 Rust SetTabTitlesArgs 对齐。
    const { channelSetTabTitles } = await import("../tauri");
    await channelSetTabTitles([
      ["pane-1", "kimi-code"],
      ["pane-2", "shell"],
    ]);
    expect(invokeMock).toHaveBeenCalledWith("channel_set_tab_titles", {
      args: {
        titles: [
          ["pane-1", "kimi-code"],
          ["pane-2", "shell"],
        ],
      },
    });
  });

  // ── 2026-08-22 Task 11:飞书扫码即连 ──────────────────────────────────

  it("channelProvisionFeishuStart is a no-arg invoke returning verification_url", async () => {
    const { channelProvisionFeishuStart } = await import("../channelClient");
    invokeMock.mockResolvedValueOnce({
      verification_url: "https://open.feishu.cn/page/cli?user_code=X",
    });
    const out = await channelProvisionFeishuStart();
    const calls = invokeMock.mock.calls.filter(
      (c) => c[0] === "channel_provision_feishu_start",
    );
    expect(calls).toHaveLength(1);
    expect(calls[0]![1]).toBeUndefined();
    expect(out).toEqual({
      verification_url: "https://open.feishu.cn/page/cli?user_code=X",
    });
  });

  it("channelProvisionFeishuStatus is a no-arg invoke and returns the payload", async () => {
    const { channelProvisionFeishuStatus } = await import("../channelClient");
    invokeMock.mockResolvedValueOnce({
      state: "done",
      app_id: "cli_new",
      open_id: "ou_creator",
    });
    const out = await channelProvisionFeishuStatus();
    const calls = invokeMock.mock.calls.filter(
      (c) => c[0] === "channel_provision_feishu_status",
    );
    expect(calls).toHaveLength(1);
    expect(calls[0]![1]).toBeUndefined();
    // secret 不在返回值形状里(Rust 写 Keychain,前端拿不到)
    expect(out).toEqual({ state: "done", app_id: "cli_new", open_id: "ou_creator" });
    expect(Object.keys(out)).not.toContain("app_secret");
  });

  // ── 2026-08-22 Task 5:startChannelFromStore 装配(Settings 按钮 / ──────
  //    boot 自动拉起共用)。配置不齐返回 false 不 invoke;齐全则按
  //    runAgent 同款映射装配 args(yunhou 内置 → api_key 空串)。
  it("startChannelFromStore 配置齐全 → 装配 args 并启动;不齐 → 不 invoke", async () => {
    const { startChannelFromStore } = await import("../channelClient");
    const { useStore } = await import("../store");
    const base = useStore.getState();
    useStore.setState({
      channelEnabled: true,
      channelKind: "feishu",
      channelAppId: "cli_a1",
      channelBotId: "",
      channelAllowlist: ["ou_x"],
      codingMode: true,
      channelMirrorEnabled: false,
      locale: "zh-CN",
      llm: {
        ...base.llm,
        provider: "yunhou",
        apiKey: "",
        model: "deepseek-v4-flash",
        reasoningModel: "",
        thinking: true,
        baseUrl: "",
      },
    });
    await expect(startChannelFromStore()).resolves.toBe(true);
    expect(invokeMock).toHaveBeenCalledWith("channel_start", {
      args: {
        kind: "feishu",
        app_id: "cli_a1",
        allowlist: ["ou_x"],
        model: "deepseek-v4-flash",
        reasoning_model: null,
        thinking_enabled: true,
        api_key: "", // 内置 yunhou 不携带个人 key(Rust 走 JWT refresher)
        base_url: "",
        locale: "zh-CN",
        coding_mode: true,
        mirror_enabled: false,
      },
    });

    useStore.setState({ channelAllowlist: [] });
    await expect(startChannelFromStore()).resolves.toBe(false);
  });

  // 2026-09-20 Slack 渠道(Task 6):slack 无身份 ID 概念(App ID/BotID
  // 均空),装配只要求 allowlist 非空,app_id 恒传空串(Rust 侧忽略,
  // 凭据走 keychain 的 channel_slack_bot_token / channel_slack_app_token)。
  it("startChannelFromStore slack 装配:app_id 传空串,仅要求 allowlist 非空", async () => {
    const { startChannelFromStore } = await import("../channelClient");
    const { useStore } = await import("../store");
    const base = useStore.getState();
    useStore.setState({
      channelEnabled: true,
      channelKind: "slack",
      channelAppId: "",
      channelBotId: "",
      channelAllowlist: ["U123"],
      codingMode: false,
      channelMirrorEnabled: false,
      locale: "zh-CN",
      llm: {
        ...base.llm,
        provider: "yunhou",
        apiKey: "",
        model: "deepseek-v4-flash",
        reasoningModel: "",
        thinking: false,
        baseUrl: "",
      },
    });
    await expect(startChannelFromStore()).resolves.toBe(true);
    expect(invokeMock).toHaveBeenCalledWith("channel_start", {
      args: expect.objectContaining({
        kind: "slack",
        app_id: "",
        allowlist: ["U123"],
      }),
    });

    // allowlist 为空时同样不 invoke(与 feishu/wecom 同一不变量)
    useStore.setState({ channelAllowlist: [] });
    await expect(startChannelFromStore()).resolves.toBe(false);
  });
});

// =====================================================================
// 使用情况统计(2026-09-04):usage_report_beats —— wire shape 锁。
// Rust 侧 `UsageReportArgs { beats }`(args envelope + snake_case),
// Task 10 心跳引擎消费这两个导出,字段名必须逐字一致。
// =====================================================================

import { usageReportBeats } from "../tauri";

describe("usageReportBeats wire format", () => {
  it("usageReportBeats wraps beats in args envelope (snake_case)", async () => {
    invokeMock.mockResolvedValueOnce(undefined);
    const beats = [
      {
        client_event_id: "22222222-2222-2222-2222-222222222222",
        occurred_at: "2026-09-04T10:00:00.000+08:00",
        local_date: "2026-09-04",
        active_seconds: 300,
        platform: "macos",
        app_version: "2.1.14",
      },
    ];
    await usageReportBeats(beats);
    expect(invokeMock).toHaveBeenCalledWith("usage_report_beats", {
      args: { beats },
    });
  });
});

// =====================================================================
// 改名 agent 命令名覆盖层(2026-09-13):agent_overrides_get /
// agent_overrides_set —— wire shape 锁。
// 顶层参数走 tauri-macros 默认 camelCase 映射(与 agents_model_bind
// 同款):JS 必须传 `{ agentId, commands }`,不是 `{ args: ... }` 双层
// 包装,也不是 snake_case `agent_id`(Rust 侧
// overrides_ipc_tests::overrides_set_rejects_snake_case_body_over_ipc
// 从另一端锁死)。
// =====================================================================

import { agentOverridesGet, agentOverridesSet } from "../agents";

describe("agent overrides wire format (2026-09-13 renamed-agent commands)", () => {
  it("agentOverridesGet invokes agent_overrides_get with no payload", async () => {
    invokeMock.mockResolvedValueOnce([{ agent_id: "claude-code", commands: ["myclaude"] }]);
    const out = await agentOverridesGet();
    expect(invokeMock).toHaveBeenCalledWith("agent_overrides_get", undefined);
    expect(out).toEqual([{ agent_id: "claude-code", commands: ["myclaude"] }]);
  });

  it("agentOverridesSet passes camelCase top-level keys (NOT args-wrapped)", async () => {
    invokeMock.mockResolvedValueOnce(undefined);
    await agentOverridesSet("claude-code", ["myclaude", "cl"]);
    expect(invokeMock).toHaveBeenCalledWith("agent_overrides_set", {
      agentId: "claude-code",
      commands: ["myclaude", "cl"],
    });
  });

  it("agentOverridesSet with empty list clears the override", async () => {
    invokeMock.mockResolvedValueOnce(undefined);
    await agentOverridesSet("codex", []);
    expect(invokeMock).toHaveBeenCalledWith("agent_overrides_set", {
      agentId: "codex",
      commands: [],
    });
  });
});

// =====================================================================
// 运行中 agent 状态栏(2026-09-14):agent_status_snapshot —— wire shape 锁。
// 无参命令,JS 侧不挂任何 payload。
// =====================================================================

import { agentStatusSnapshot } from "../tauri";

describe("agentStatusSnapshot wire format (2026-09-14)", () => {
  it("agentStatusSnapshot 调 agent_status_snapshot,无参", async () => {
    invokeMock.mockResolvedValue([]);
    const r = await agentStatusSnapshot();
    expect(r).toEqual([]);
    expect(invokeMock).toHaveBeenCalledWith("agent_status_snapshot", undefined);
  });
});

// =====================================================================
// 远程访问(云中继)Phase 1 任务 1-E(2026-09-15):remote_enable /
// remote_disable / remote_status / remote_set_device_name —— wire
// shape 锁。前三条是无参命令(只有 managed State),JS 侧不挂 payload;
// set_device_name 顶层参数 camelCase(Rust 无 rename_all,默认映射)。
// =====================================================================

import {
  remoteEnable,
  remoteDisable,
  remoteStatus,
  remoteSetDeviceName,
  type RemoteStatus,
} from "../remote";

describe("remote wrappers (2026-09-15, Phase 1 任务 1-E)", () => {
  it("remoteEnable invokes remote_enable with no payload", async () => {
    invokeMock.mockResolvedValueOnce(undefined);
    await remoteEnable();
    expect(invokeMock).toHaveBeenCalledWith("remote_enable", undefined);
  });

  it("remoteDisable invokes remote_disable with no payload", async () => {
    invokeMock.mockResolvedValueOnce(undefined);
    await remoteDisable();
    expect(invokeMock).toHaveBeenCalledWith("remote_disable", undefined);
  });

  it("remoteStatus invokes remote_status with no payload and returns snake_case payload", async () => {
    const payload: RemoteStatus = {
      running: true,
      connected: true,
      status: "online",
      spa_enabled: true,
      peer_enabled: true,
      enabled: true,
      device_id: "01JTESTDEVICE0000000000000",
      device_name: "我的 Mac",
      transport: "online",
      incompatible_peers: [],
      last_error: null,
      last_frame_at: 1758000000,
      last_inbound_at: null,
    };
    invokeMock.mockResolvedValueOnce(payload);
    const out = await remoteStatus();
    expect(invokeMock).toHaveBeenCalledWith("remote_status", undefined);
    expect(out).toEqual(payload);
  });

  it("remoteSetDeviceName passes camelCase top-level key (NOT args-wrapped, NOT snake_case)", async () => {
    invokeMock.mockResolvedValueOnce(undefined);
    await remoteSetDeviceName("工作室 Mac");
    expect(invokeMock).toHaveBeenCalledWith("remote_set_device_name", {
      deviceName: "工作室 Mac",
    });
  });
});

// 2026-09-24(分层上下文 v2,spec §3.3):pane_labels_sync 真 invoke 管线
// 形状断言(wrapper 层)—— { args: { labels } } 双包装,内层 snake_case。
describe("pane_labels_sync wrapper (2026-09-24, 分层上下文 v2)", () => {
  it("pane_labels_sync 走 { args: { labels } } 双包装,内层 snake_case", async () => {
    const { paneLabelsSync } = await import("../agents");
    await paneLabelsSync([{ tab_id: "p1", project: "文档站" }]);
    expect(invokeMock).toHaveBeenCalledWith("pane_labels_sync", {
      args: { labels: [{ tab_id: "p1", project: "文档站" }] },
    });
  });

  // 2026-11-16(远端实例序号):本条目的序号字段同样是内层 snake_case,
  // 且与 project 一样可缺省(只同步项目标签的条目不得带空序号)。
  it("pane_labels_sync 携带 instance_number 时保持内层 snake_case", async () => {
    const { paneLabelsSync } = await import("../agents");
    await paneLabelsSync([{ tab_id: "p1", instance_number: 4 }]);
    expect(invokeMock).toHaveBeenCalledWith("pane_labels_sync", {
      args: { labels: [{ tab_id: "p1", instance_number: 4 }] },
    });
  });
});

// 2026-10-01(一键更新) + 2026-11-26(预发布更新通道):updater 命令的 wire 防漂移
// (install_app_update 顶层 camelCase `{ channel, expectedVersion }`,restart_app 零参数)。
describe("updater wrappers (2026-10-01, 一键更新)", () => {
  it("installAppUpdate invokes install_app_update with explicit channel and expectedVersion", async () => {
    const { installAppUpdate } = await import("../updaterInstall");
    invokeMock.mockResolvedValueOnce({ status: "no_update" });
    const out = await installAppUpdate("beta", "3.4.0-rc.1");
    expect(invokeMock).toHaveBeenCalledWith("install_app_update", {
      channel: "beta",
      expectedVersion: "3.4.0-rc.1",
    });
    expect(out).toEqual({ status: "no_update" });
  });

  it("installAppUpdate passes through update_changed wire payload", async () => {
    const { installAppUpdate } = await import("../updaterInstall");
    invokeMock.mockResolvedValueOnce({
      status: "update_changed",
      latest_version: "3.4.0-rc.2",
    });
    const out = await installAppUpdate("beta", "3.4.0-rc.1");
    expect(out).toEqual({
      status: "update_changed",
      latest_version: "3.4.0-rc.2",
    });
  });

  it("restartApp invokes restart_app fire-and-forget with no args", async () => {
    const { restartApp } = await import("../updaterInstall");
    restartApp();
    expect(invokeMock).toHaveBeenCalledWith("restart_app", undefined);
  });
});

// 2026-10-10(任务队列感知底座,final review Finding 4):task_repo_digest
// 顶层参数 camelCase(Rust 无 rename_all,默认映射 pane_id → paneId),
// 非 args 双包装、非 snake_case —— wire shape 防漂移回归。
describe("task_repo_digest wrapper (2026-10-10, 感知底座)", () => {
  it("taskRepoDigest 顶层参数 camelCase { paneId }", async () => {
    const { taskRepoDigest } = await import("../tauri");
    invokeMock.mockResolvedValueOnce({ kind: "not_a_repo" });
    const out = await taskRepoDigest("pane_1");
    expect(invokeMock).toHaveBeenCalledWith("task_repo_digest", { paneId: "pane_1" });
    expect(out).toEqual({ kind: "not_a_repo" });
  });
});

// 2026-10-12(设置页重设计 Task 4):model_library_overview —— 无参命令,
// 锁 cmd 名 + 返回形状(bindings / key_present 两张表,snake_case;
// 返回里绝不含 key 本体,只有布尔)。
describe("model_library_overview wrapper (2026-10-12, 设置页重设计 Task 4)", () => {
  it("modelLibraryOverview invokes model_library_overview with no payload and returns snake_case maps", async () => {
    const { modelLibraryOverview } = await import("../modelLibrary");
    // 2026-10-16(供应商分层 Task 6/7):bindings 值是
    // { provider_id, model_id, via_gateway } 对象形状;key_present 按
    // provider id(p_…)键控。
    invokeMock.mockResolvedValueOnce({
      bindings: {
        "claude-code": { provider_id: "p_00000001", model_id: "deepseek-chat", via_gateway: false },
      },
      key_present: { p_00000001: true, p_00000002: false },
    });
    const out = await modelLibraryOverview();
    expect(invokeMock).toHaveBeenCalledWith("model_library_overview", undefined);
    expect(out).toEqual({
      bindings: {
        "claude-code": { provider_id: "p_00000001", model_id: "deepseek-chat", via_gateway: false },
      },
      key_present: { p_00000001: true, p_00000002: false },
    });
  });
});

// 2026-10-14(网关 Phase 1.5 T3,spec §17.3):agents_model_set_via_gateway ——
// 顶层参数 camelCase { agentId, viaGateway }(tauri-macros 默认映射,与
// agents_model_bind 同惯例,非 args 双包装);返回 { status, warnings }
// snake_case。owner 被异 variant 持有时 reject 带 gateway_owner_blocked:
// sentinel(前端 localizeAgentError 映射)。
describe("agents_model_set_via_gateway wrapper (2026-10-14, 网关 Phase 1.5 T3)", () => {
  it("agentsModelSetViaGateway invokes agents_model_set_via_gateway with camelCase top-level args", async () => {
    const { agentsModelSetViaGateway } = await import("../agents");
    invokeMock.mockResolvedValueOnce({
      // 2026-10-16(Task 8/11):entry_id 键名保留,值是 provider id;绑定
      // 模型 id 经 Task 11 新增的 model_id 字段回传。
      status: { supported: true, entry_id: "p_1", model_id: "k2", via_gateway: true, drift_conflict: false },
      warnings: [],
    });
    const out = await agentsModelSetViaGateway("kimi-code", true);
    expect(invokeMock).toHaveBeenCalledWith("agents_model_set_via_gateway", {
      agentId: "kimi-code",
      viaGateway: true,
    });
    expect(out.status.via_gateway).toBe(true);
  });
});

// 2026-10-19(全量模型目录 Task 2):agents_model_set_scope —— 顶层参数
// camelCase { agentId, onlyBoundModel }(tauri-macros 默认映射,与
// agents_model_bind 同惯例,非 args 双包装);返回收敛后的库 provider 列表。
describe("agents_model_set_scope wrapper (2026-10-19, 全量模型目录 Task 2)", () => {
  it("agentsModelSetScope invokes agents_model_set_scope with camelCase top-level args", async () => {
    const { agentsModelSetScope } = await import("../agents");
    invokeMock.mockResolvedValueOnce([
      { id: "p_00000001", name: "Kimi", models: [] },
    ]);
    const out = await agentsModelSetScope("claude-code", true);
    expect(invokeMock).toHaveBeenCalledWith("agents_model_set_scope", {
      agentId: "claude-code",
      onlyBoundModel: true,
    });
    expect(out[0].id).toBe("p_00000001");
  });
});

// 2026-10-19(全量模型目录 Task 13):agents_model_set_global_takeover —— 顶层
// 参数 camelCase { agentId, enabled }(tauri-macros 默认映射,与
// agents_model_set_scope 同惯例);只对 codex 生效,返回收敛后的 status +
// 警告(与 agents_model_set_via_gateway 同形状,结构上无 key)。
describe("agents_model_set_global_takeover wrapper (2026-10-19, 全量模型目录 Task 13)", () => {
  it("agentsModelSetGlobalTakeover invokes agents_model_set_global_takeover with camelCase top-level args", async () => {
    const { agentsModelSetGlobalTakeover } = await import("../agents");
    invokeMock.mockResolvedValueOnce({
      status: { supported: true, via_gateway: true },
      warnings: [],
    });
    const out = await agentsModelSetGlobalTakeover("codex", true);
    expect(invokeMock).toHaveBeenCalledWith(
      "agents_model_set_global_takeover",
      {
        agentId: "codex",
        enabled: true,
      },
    );
    expect(out.status.via_gateway).toBe(true);
  });
});

// 2026-10-12(设置页重设计 Task 7):model_usage_probe —— 顶层参数 camelCase
// { providerId }(tauri-macros 默认映射,与 agents_model_bind / task_repo_digest
// 同惯例,非 args 双包装、非 snake_case;2026-10-16 Task 10 起入参从
// entryId 换 providerId);探测失败编码在返回体 status/error_kind 里,
// 命令不 reject。
describe("model_usage_probe wrapper (2026-10-12, 设置页重设计 Task 7;Task 10 provider 级)", () => {
  it("modelUsageProbe invokes model_usage_probe with camelCase { providerId }", async () => {
    const { modelUsageProbe } = await import("../modelLibrary");
    invokeMock.mockResolvedValueOnce({
      status: "ok",
      kind: "balance",
      balance: 18.3,
      currency: "CNY",
    });
    const out = await modelUsageProbe("p_00000001");
    expect(invokeMock).toHaveBeenCalledWith("model_usage_probe", {
      providerId: "p_00000001",
    });
    expect(out).toEqual({
      status: "ok",
      kind: "balance",
      balance: 18.3,
      currency: "CNY",
    });
  });

  it("error 形态(error_kind + message)原样透传,不 reject", async () => {
    const { modelUsageProbe } = await import("../modelLibrary");
    invokeMock.mockResolvedValueOnce({
      status: "error",
      error_kind: "auth",
      message: "no_key",
    });
    const out = await modelUsageProbe("p_00000002");
    expect(out).toEqual({ status: "error", error_kind: "auth", message: "no_key" });
  });
});

// 2026-10-17(供应商在线发现 Phase 2 Task 2):model_library_fetch_models ——
// 顶层参数 camelCase { providerId }(tauri-macros 默认映射,与
// model_usage_probe 同惯例,非 args 双包装);返回 { status, providers,
// error } snake_case,error 是固定错误码 sentinel;命令失败(busy / stale /
// not-found)走 reject。
describe("model_library_fetch_models wrapper (2026-10-17, Phase 2 Task 2)", () => {
  it("modelLibraryFetchModels invokes model_library_fetch_models with camelCase { providerId } and passes through snake_case outcome", async () => {
    const { modelLibraryFetchModels } = await import("../modelLibrary");
    const result = { status: "online", provider_id: "p_00000001", revision: "legacy-v2", model_ids: ["new"],
      fetched_at: "2026-11-22T00:00:00Z", error: null, skipped_secret_ids: 0 };
    invokeMock.mockResolvedValueOnce(result);
    expect(await modelLibraryFetchModels("p_00000001")).toEqual(result);
    expect(invokeMock).toHaveBeenCalledWith("model_library_fetch_models", { providerId: "p_00000001" });
  });

  it("在线失败返回固定错误码，不包含全库列表", async () => {
    const { modelLibraryFetchModels } = await import("../modelLibrary");
    const result = { status: "failed", provider_id: "p_00000001", revision: "legacy-v2", model_ids: [],
      fetched_at: null, error: "model_fetch_network", skipped_secret_ids: 0 };
    invokeMock.mockResolvedValueOnce(result);
    expect(await modelLibraryFetchModels("p_00000001")).toEqual(result);
  });

  it("命令失败原样 reject(busy / stale 走 Err)", async () => {
    const { modelLibraryFetchModels } = await import("../modelLibrary");
    invokeMock.mockRejectedValueOnce("model_fetch_busy");
    await expect(modelLibraryFetchModels("p_00000001")).rejects.toBe("model_fetch_busy");
  });
});

// 2026-10-20(批次一 Task 7):model_provider_test_connection —— 顶层参数
// camelCase { providerId }(tauri-macros 默认映射,与 model_usage_probe /
// model_library_fetch_models 同惯例,非 args 双包装、非 snake_case);
// 返回 { status, latency_ms, error } 全 snake_case。命令**恒 resolve**
// (失败语义编码在 status / error 里,与 model_usage_probe 同契约)——
// 包装层不得吞掉任何一态。
describe("model_provider_test_connection wrapper (2026-10-20, 批次一 Task 7)", () => {
  it("modelProviderTestConnection invokes model_provider_test_connection with camelCase { providerId }", async () => {
    const { modelProviderTestConnection } = await import("../modelLibrary");
    invokeMock.mockResolvedValueOnce({
      status: "ok",
      latency_ms: 123,
      error: null,
    });
    const out = await modelProviderTestConnection("p_00000001");
    expect(invokeMock).toHaveBeenCalledWith("model_provider_test_connection", {
      providerId: "p_00000001",
    });
    expect(out).toEqual({ status: "ok", latency_ms: 123, error: null });
  });

  it("auth / http_status / timeout / network / skipped_oauth 五态原样透传", async () => {
    const { modelProviderTestConnection } = await import("../modelLibrary");
    for (const outcome of [
      { status: "auth", latency_ms: 42, error: "model_fetch_auth" },
      { status: "http_status", latency_ms: 42, error: "http_status:500" },
      { status: "timeout", latency_ms: null, error: "model_fetch_timeout" },
      { status: "network", latency_ms: null, error: "model_fetch_network" },
      { status: "skipped_oauth", latency_ms: null, error: null },
    ]) {
      invokeMock.mockResolvedValueOnce(outcome);
      const out = await modelProviderTestConnection("p_00000001");
      expect(out).toEqual(outcome);
    }
  });

  it("预检失败(零网络)的哨兵原样透传:error 复用 model_fetch_* 族", async () => {
    const { modelProviderTestConnection } = await import("../modelLibrary");
    invokeMock.mockResolvedValueOnce({
      status: "network",
      latency_ms: null,
      error: "model_fetch_missing_key",
    });
    const out = await modelProviderTestConnection("p_00000001");
    expect(out.error).toBe("model_fetch_missing_key");
    expect(out.latency_ms).toBeNull();
  });
});

// 2026-10-13(模型网关 Phase 1 T9):gateway_* 六命令 —— 全部 `{ args: {...} }`
// 双包装 + 内层 snake_case;flags 的 undefined 字段不进 payload(Rust 侧
// Option 缺省 = 不变更,序列化出 null 会被 serde 当「显式置 None」仍是
// 不变更,但键不存在更干净且锁死双端 wire 形状)。
describe("gateway wrappers (2026-10-13, 模型网关 Phase 1 T9)", () => {
  it("gatewayGetStatus invokes gateway_get_status with no payload", async () => {
    const { gatewayGetStatus } = await import("../gateway");
    // 2026-10-19(全量目录 Task 15,decision 2):catalog 行 16 字段全量锁定
    // (GatewayCatalogRowWire 的 TS 镜像,snake_case 保留)。
    const catalogRow = {
      provider_id: "p_00000001",
      model_id: "deepseek-v4",
      provider_name: "DeepSeek",
      display_name: "DeepSeek (deepseek-v4)",
      alias: "kaya/deepseek",
      anthropic: true,
      openai: true,
      openai_chat: true,
      openai_responses: true,
      enabled: true,
      credential_ready: true,
      context_window: 128000,
      max_output_tokens: 8192,
      vision: true,
      thinking: false,
      source: "auto",
      adapter: "responses_to_chat",
    };
    invokeMock.mockResolvedValueOnce({
      enabled: true,
      running: true,
      port: 19737,
      blocked_by: null,
      claude_direct: false,
      scrub_level: "balanced",
      strict_unknown: false,
      tokenized_requests: 3,
      warned_events: 1,
      unknown_paths: 0,
      catalog: [catalogRow],
      // 2026-10-20(批次一 §6.1/§6.2):上游中止计数(纯计数,零内容)。
      upstream_timeouts: 2,
      upstream_stream_errors: 1,
      // 2026-10-20(批次一 Task 5):投影诊断字段必填,wire 镜像锁定 snake_case
      // + reason 字符串字面集合(锁服务端契约)。
      projection_diag: [
        {
          agent_id: "claude-code",
          included: 1,
          excluded: [
            {
              provider_id: "p_a",
              provider_name: "A",
              model_id: "m1",
              reason: "credential_not_ready",
            },
          ],
          // 2026-10-21(review I1):权威性标志必填(wire 镜像锁定)。
          authoritative: true,
        },
      ],
    });
    const out = await gatewayGetStatus();
    expect(invokeMock).toHaveBeenCalledWith("gateway_get_status", undefined);
    // snake_case 键原样透出(与 Rust GatewayStatusWire 一一对应)
    expect(out).toEqual({
      enabled: true,
      running: true,
      port: 19737,
      blocked_by: null,
      claude_direct: false,
      scrub_level: "balanced",
      strict_unknown: false,
      tokenized_requests: 3,
      warned_events: 1,
      unknown_paths: 0,
      catalog: [catalogRow],
      upstream_timeouts: 2,
      upstream_stream_errors: 1,
      projection_diag: [
        {
          agent_id: "claude-code",
          included: 1,
          excluded: [
            {
              provider_id: "p_a",
              provider_name: "A",
              model_id: "m1",
              reason: "credential_not_ready",
            },
          ],
          // 2026-10-21(review I1):权威性标志必填(wire 镜像锁定)。
          authoritative: true,
        },
      ],
    });
    expect(Object.keys(out.catalog[0]!).sort()).toEqual(
      [
        "adapter",
        "alias",
        "anthropic",
        "context_window",
        "credential_ready",
        "display_name",
        "enabled",
        "max_output_tokens",
        "model_id",
        "openai",
        "openai_chat",
        "openai_responses",
        "provider_id",
        "provider_name",
        "source",
        "thinking",
        "vision",
      ].sort(),
    );
  });

  it("gatewaySetEnabled wraps { enabled } under args", async () => {
    const { gatewaySetEnabled } = await import("../gateway");
    invokeMock.mockResolvedValueOnce({});
    await gatewaySetEnabled(true);
    expect(invokeMock).toHaveBeenCalledWith("gateway_set_enabled", {
      args: { enabled: true },
    });
  });

  it("gatewaySetFlags wraps snake_case flags;undefined fields omitted", async () => {
    const { gatewaySetFlags } = await import("../gateway");
    invokeMock.mockResolvedValueOnce({});
    await gatewaySetFlags({ strict_unknown: true });
    expect(invokeMock).toHaveBeenCalledWith("gateway_set_flags", {
      args: { strict_unknown: true },
    });
    invokeMock.mockResolvedValueOnce({});
    await gatewaySetFlags({ claude_direct: true, strict_unknown: false });
    expect(invokeMock).toHaveBeenCalledWith("gateway_set_flags", {
      args: { claude_direct: true, strict_unknown: false },
    });
    // 2026-10-20(批次一 §6.1):看门狗秒数同 snake_case 包装;不传则不进 payload。
    invokeMock.mockResolvedValueOnce({});
    await gatewaySetFlags({ stream_idle_timeout_secs: 300 });
    expect(invokeMock).toHaveBeenCalledWith("gateway_set_flags", {
      args: { stream_idle_timeout_secs: 300 },
    });
  });

  it("gatewayTokenMapGet invokes gateway_token_map_get with no payload", async () => {
    const { gatewayTokenMapGet } = await import("../gateway");
    invokeMock.mockResolvedValueOnce([{ truth: "张伟", token: "person-a" }]);
    const out = await gatewayTokenMapGet();
    expect(invokeMock).toHaveBeenCalledWith("gateway_token_map_get", undefined);
    expect(out).toEqual([{ truth: "张伟", token: "person-a" }]);
  });

  it("gatewayTokenMapSet wraps entries under args", async () => {
    const { gatewayTokenMapSet } = await import("../gateway");
    await gatewayTokenMapSet([{ truth: "张伟", token: "person-a" }]);
    expect(invokeMock).toHaveBeenCalledWith("gateway_token_map_set", {
      args: { entries: [{ truth: "张伟", token: "person-a" }] },
    });
  });

  it("gatewaySetScrubLevel wraps level under args", async () => {
    const { gatewaySetScrubLevel } = await import("../gateway");
    await gatewaySetScrubLevel("aggressive");
    expect(invokeMock).toHaveBeenCalledWith("gateway_set_scrub_level", {
      args: { level: "aggressive" },
    });
  });
});

// 2026-10-14(Agent Tune):agents_tune_get / agents_tune_apply /
// agents_tune_unapply —— 顶层参数 camelCase { agentId }(tauri-macros 默认
// 映射,与 agents_model_bind 同惯例,非 args 双包装);返回 TuneStatus
// snake_case 透传。Rust 侧 tripwire:
// agent_tune_tauri::tests::tune_commands_over_real_ipc_camel_case 从另一端
// 锁死(snake_case body 必须拒绝)。
describe("agents_tune wrappers (2026-10-14, Agent Tune)", () => {
  const tuneStatus = {
    agent_id: "claude-code",
    overall: "partial",
    items: [
      { key: "statusline", status: "applied", detail: null },
      { key: "hooks", status: "missing", detail: null },
      { key: "autocompact", status: "conflict", detail: "user_value" },
    ],
  };

  it("agentsTuneGet invokes agents_tune_get with camelCase { agentId }", async () => {
    const { agentsTuneGet } = await import("../agents");
    invokeMock.mockResolvedValueOnce(tuneStatus);
    const out = await agentsTuneGet("claude-code");
    expect(invokeMock).toHaveBeenCalledWith("agents_tune_get", { agentId: "claude-code" });
    expect(out).toEqual(tuneStatus);
  });

  it("agentsTuneApply invokes agents_tune_apply with camelCase { agentId }", async () => {
    const { agentsTuneApply } = await import("../agents");
    invokeMock.mockResolvedValueOnce({ ...tuneStatus, overall: "applied" });
    const out = await agentsTuneApply("kimi-code");
    expect(invokeMock).toHaveBeenCalledWith("agents_tune_apply", { agentId: "kimi-code" });
    expect(out.overall).toBe("applied");
  });

  it("agentsTuneUnapply invokes agents_tune_unapply with camelCase { agentId }", async () => {
    const { agentsTuneUnapply } = await import("../agents");
    invokeMock.mockResolvedValueOnce({ ...tuneStatus, overall: "none" });
    const out = await agentsTuneUnapply("codex");
    expect(invokeMock).toHaveBeenCalledWith("agents_tune_unapply", { agentId: "codex" });
    expect(out.agent_id).toBe("claude-code");
    expect(out.items[2].detail).toBe("user_value");
  });
});

// 2026-10-22 台账 #122:配置优化三条命令刻意采用**两种** wire 形态,别混:
// - `agent_config_optimize_grant` 带结构体参数(GrantArgs)→ body 是
//   `{ args: { proposal_id, keys } }` 双层包裹,内层字段按 serde 原样
//   (snake_case,Rust 侧无 rename_all);
// - `agent_config_apply_proposal` / `agent_config_optimize_rollback` 是标量
//   参数 + Rust 侧 `rename_all = "snake_case"` → body 是扁平 snake_case。
// 回归锁:camelCase 会让 Rust 侧反序列化失败(空 keys 授权 / proposal 找不到)。
describe("agent config optimize wrappers (2026-10-22 #122)", () => {
  it("agentConfigOptimizeGrant:结构体参数 → { args: { proposal_id, keys } }", async () => {
    const { agentConfigOptimizeGrant } = await import("../agents");
    invokeMock.mockResolvedValueOnce(undefined);
    await agentConfigOptimizeGrant("p_ab12cd34", [
      "loop_control.reserved_context_size",
      "thinking.effort",
    ]);
    expect(invokeMock).toHaveBeenCalledWith("agent_config_optimize_grant", {
      args: {
        proposal_id: "p_ab12cd34",
        keys: ["loop_control.reserved_context_size", "thinking.effort"],
      },
    });
  });

  it("agentConfigApplyProposal:扁平 snake_case 顶层键(不套 args),报告原样透传", async () => {
    const { agentConfigApplyProposal } = await import("../agents");
    const report = {
      proposal_id: "p_ab12cd34",
      agent_id: "kimi-code",
      path: "/home/u/.kimi-code/config.toml",
      outcomes: [
        {
          key_path: "thinking.effort",
          expected: "high",
          actual: "high",
          verdict: "verified",
        },
      ],
      verified: true,
      rolled_back: false,
      backup_path: "/home/u/.kimi-code/config.toml.bak",
      backup_hash: "abc123",
      awaiting_confirmation: ["thinking.effort"],
      confirm_deadline: 1_767_225_600_000,
      undo_available: true,
    };
    invokeMock.mockResolvedValueOnce(report);
    const out = await agentConfigApplyProposal("p_ab12cd34");
    expect(invokeMock).toHaveBeenCalledWith("agent_config_apply_proposal", {
      proposal_id: "p_ab12cd34",
    });
    expect(out).toEqual(report);
    expect(out.confirm_deadline).toBe(1_767_225_600_000);
  });

  it("agentConfigOptimizeRollback:扁平 snake_case(proposal_id + backup_hash)", async () => {
    const { agentConfigOptimizeRollback } = await import("../agents");
    invokeMock.mockResolvedValueOnce(true);
    const out = await agentConfigOptimizeRollback("p_ab12cd34", "abc123");
    expect(invokeMock).toHaveBeenCalledWith("agent_config_optimize_rollback", {
      proposal_id: "p_ab12cd34",
      backup_hash: "abc123",
    });
    expect(out).toBe(true);
  });
});

// 2026-10-16(模型供应商分层重构 Task 3):provider_catalog_list —— 无参
// 命令(singleton 例外,不挂 payload),返回目录条目 snake_case 逐字段
// 透传;目录是纯静态数据,绝不含 key / 凭证。Rust 侧 tripwire:
// provider_catalog::tests::wire_serializes_snake_case_and_skips_none
// 从另一端锁死。
describe("provider_catalog_list wrapper (2026-10-16, 供应商分层 Task 3)", () => {
  it("providerCatalogList invokes provider_catalog_list with no payload", async () => {
    const { providerCatalogList } = await import("../providerCatalog");
    invokeMock.mockResolvedValueOnce([
      {
        id: "deepseek",
        name: "DeepSeek",
        family: "openai",
        api: "https://api.deepseek.com/v1",
        endpoints: {
          chat: { base_url: "https://api.deepseek.com/v1" },
          anthropic: { base_url: "https://api.deepseek.com/anthropic" },
          openai: { base_url: "https://api.deepseek.com/v1", wire: "both" },
        },
        models: [{ id: "deepseek-flash", vision: true }],
        featured: 10,
        auth_kinds: ["api_key"],
        website: "https://platform.deepseek.com",
        hidden: false,
      },
    ]);
    const out = await providerCatalogList();
    const calls = invokeMock.mock.calls.filter(
      (c) => c[0] === "provider_catalog_list",
    );
    expect(calls).toHaveLength(1);
    expect(calls[0]![1]).toBeUndefined();
    // snake_case 键原样透出(与 Rust CatalogProviderWire 一一对应)
    expect(out).toHaveLength(1);
    const p = out[0]!;
    expect(p.id).toBe("deepseek");
    expect(p.family).toBe("openai");
    expect(p.api).toBe("https://api.deepseek.com/v1");
    expect(p.endpoints.openai).toEqual({
      base_url: "https://api.deepseek.com/v1",
      wire: "both",
    });
    expect(p.models[0]).toEqual({ id: "deepseek-flash", vision: true });
    expect(p.featured).toBe(10);
    expect(p.auth_kinds).toEqual(["api_key"]);
    expect(p.website).toBe("https://platform.deepseek.com");
    expect(p.hidden).toBe(false);
  });

  it("custom 空白模板:api 为 null、缺省协议端点键不出现", async () => {
    const { providerCatalogList } = await import("../providerCatalog");
    invokeMock.mockResolvedValueOnce([
      {
        id: "custom",
        name: "自定义",
        family: "openai",
        api: null,
        endpoints: {},
        models: [],
        auth_kinds: ["api_key"],
        hidden: false,
      },
    ]);
    const out = await providerCatalogList();
    const p = out[0]!;
    expect(p.api).toBeNull();
    expect(p.featured).toBeUndefined();
    expect(p.website).toBeUndefined();
    expect(Object.keys(p.endpoints)).toHaveLength(0);
  });

  // 2026-10-17(Phase 3 Task 1):oauth 声明只透传 flow / coming ——
  // client_id / 端点配置绝不出 IPC(Rust tripwire:
  // provider_catalog::tests::oauth_wire_exposes_flow_and_coming_but_never_client_id_or_endpoints)。
  it("oauth 声明透传 flow / coming,缺省条目键不出现", async () => {
    const { providerCatalogList } = await import("../providerCatalog");
    invokeMock.mockResolvedValueOnce([
      {
        id: "kimi-code-plan-cn",
        name: "Kimi Coding Plan",
        family: "openai",
        api: "https://api.kimi.com/coding/v1",
        endpoints: { chat: { base_url: "https://api.kimi.com/coding/v1" } },
        models: [],
        featured: 30,
        auth_kinds: ["api_key", "oauth"],
        oauth: { flow: "device_code", coming: false },
        hidden: false,
      },
      {
        id: "openai",
        name: "OpenAI",
        family: "openai",
        api: "https://api.openai.com/v1",
        endpoints: {},
        models: [],
        auth_kinds: ["api_key"],
        oauth: { flow: "browser_loopback", coming: true },
        hidden: false,
      },
    ]);
    const out = await providerCatalogList();
    const kimi = out[0]!.oauth!;
    expect(kimi.flow).toBe("device_code");
    expect(kimi.coming).toBe(false);
    const openai = out[1]!.oauth!;
    expect(openai.flow).toBe("browser_loopback");
    expect(openai.coming).toBe(true);
    // 无 oauth 声明的条目:键不出现(undefined)。
    invokeMock.mockResolvedValueOnce([
      {
        id: "deepseek",
        name: "DeepSeek",
        family: "openai",
        api: "https://api.deepseek.com/v1",
        endpoints: {},
        models: [],
        auth_kinds: ["api_key"],
        hidden: false,
      },
    ]);
    const out2 = await providerCatalogList();
    expect(out2[0]!.oauth).toBeUndefined();
  });
});
// ─── 2026-10-15 跨机协同 Task 6:peer 命令包装 ────────────────────────────
//
// 顶层参数 camelCase(tauri-macros 默认映射,与 agents_model_bind 同款);
// Rust 侧契约见 src-tauri/src/peer_tauri/mod.rs。
describe("peer wrappers v2", () => {
  it("peerList: 无参", async () => {
    const { peerList } = await import("../peer");
    invokeMock.mockResolvedValueOnce([]);
    const out = await peerList();
    expect(invokeMock).toHaveBeenCalledWith("peer_list", undefined);
    expect(out).toEqual([]);
  });

  it("peerAgentSnapshot: 无参", async () => {
    const { peerAgentSnapshot } = await import("../peer");
    invokeMock.mockResolvedValueOnce([]);
    const out = await peerAgentSnapshot();
    expect(invokeMock).toHaveBeenCalledWith("peer_agent_snapshot", undefined);
    expect(out).toEqual([]);
  });

  it("peerAgentRead: 顶层 camelCase 直传", async () => {
    const { peerAgentRead } = await import("../peer");
    invokeMock.mockResolvedValueOnce({ text: "ok", truncated: false });
    const out = await peerAgentRead({
      deviceId: "dev-b",
      paneId: "tab-9",
      agentId: "kimi-code",
      generation: "g1",
      mode: "screen",
      tailKb: 8,
    });
    expect(invokeMock).toHaveBeenCalledWith("peer_agent_read", {
      deviceId: "dev-b",
      paneId: "tab-9",
      agentId: "kimi-code",
      generation: "g1",
      mode: "screen",
      tailKb: 8,
    });
    expect(out).toEqual({ text: "ok", truncated: false });
  });

  it("peerAgentWrite: 顶层 camelCase 直传(不包 args)", async () => {
    const { peerAgentWrite } = await import("../peer");
    invokeMock.mockResolvedValueOnce({ status: "ok" });
    const out = await peerAgentWrite({
      deviceId: "dev-b",
      paneId: "tab-9",
      agentId: "kimi-code",
      generation: "g1",
      text: "修一下登录页",
      submit: true,
      queueOnGrant: true,
      origin: { kind: "todo_dock", todo_id: "todo-1" },
    });
    expect(invokeMock).toHaveBeenCalledWith("peer_agent_write", {
      deviceId: "dev-b",
      paneId: "tab-9",
      agentId: "kimi-code",
      generation: "g1",
      text: "修一下登录页",
      submit: true,
      queueOnGrant: true,
      origin: { kind: "todo_dock", todo_id: "todo-1" },
    });
    expect(out).toEqual({ status: "ok" });
  });

  it("peerInteractionAnswer: 顶层 camelCase", async () => {
    const { peerInteractionAnswer } = await import("../peer");
    await peerInteractionAnswer({
      deviceId: "dev-b",
      paneId: "tab-9",
      agentId: "kimi-code",
      generation: "g1",
      waitingToken: "wt-1",
      key: "1",
    });
    expect(invokeMock).toHaveBeenCalledWith("peer_interaction_answer", {
      deviceId: "dev-b",
      paneId: "tab-9",
      agentId: "kimi-code",
      generation: "g1",
      waitingToken: "wt-1",
      key: "1",
    });
  });

  it("peerAccessGet / peerAccessSet: v2 { config }", async () => {
    const { peerAccessGet, peerAccessSet } = await import("../peer");
    const emptyCfg = { version: 2 as const, enabled: false, devices: {} };
    invokeMock.mockResolvedValueOnce(emptyCfg);
    const out = await peerAccessGet();
    expect(invokeMock).toHaveBeenCalledWith("peer_access_get", undefined);
    expect(out).toEqual(emptyCfg);
    const cfg = {
      version: 2 as const,
      enabled: true,
      devices: {
        "dev-b": {
          device_name: "公司 PC",
          mode: "control" as const,
          agents: ["kimi-code"],
        },
      },
    };
    await peerAccessSet(cfg);
    expect(invokeMock).toHaveBeenCalledWith("peer_access_set", { config: cfg });
  });

  it("peerGrantRespond: 顶层 camelCase(无 rememberScope)", async () => {
    const { peerGrantRespond } = await import("../peer");
    await peerGrantRespond({
      deviceId: "dev-b",
      grantId: "g-1",
      paneId: "tab-9",
      agentId: "kimi-code",
      generation: "gen-1",
      approved: true,
    });
    expect(invokeMock).toHaveBeenCalledWith("peer_grant_respond", {
      deviceId: "dev-b",
      grantId: "g-1",
      paneId: "tab-9",
      agentId: "kimi-code",
      generation: "gen-1",
      approved: true,
    });
  });
});

// 2026-10-17(供应商 OAuth Phase 3 Task 3):provider_oauth_* 四命令 ——
// 顶层参数 camelCase { providerId }(tauri-macros 默认映射,非 args 双
// 包装);返回 DTO snake_case 且**脱敏**(flow DTO 只有上屏内容,绝无
// device_code / token);命令失败原样 reject(固定哨兵)。
describe("provider_oauth wrappers (2026-10-17, Phase 3 Task 3)", () => {
  it("providerOauthStart invokes provider_oauth_start with camelCase { providerId } and passes through the sanitized DTO", async () => {
    const { providerOauthStart } = await import("../providerOauth");
    invokeMock.mockResolvedValueOnce({
      provider_id: "p_00000001",
      state: "pending",
      user_code: "ABCD-1234",
      verification_url:
        "https://www.kimi.com/code/authorize_device?user_code=ABCD-1234",
      expires_in_secs: 600,
      interval_secs: 5,
    });
    const out = await providerOauthStart("p_00000001");
    expect(invokeMock).toHaveBeenCalledWith("provider_oauth_start", {
      providerId: "p_00000001",
    });
    expect(out.state).toBe("pending");
    expect(out.user_code).toBe("ABCD-1234");
    // 脱敏锁:透传键集恰好是六个 wire 字段 —— 将来若 Rust DTO 混入
    // device_code / token 键,这里先炸(而非静默上屏)。
    expect(Object.keys(out).sort()).toEqual([
      "expires_in_secs",
      "interval_secs",
      "provider_id",
      "state",
      "user_code",
      "verification_url",
    ]);
    const text = JSON.stringify(out);
    expect(text).not.toContain("device_code");
    expect(text).not.toContain("access_token");
    expect(text).not.toContain("refresh_token");
  });

  it("providerOauthStatus passes through the five-state DTO (error 为固定哨兵)", async () => {
    const { providerOauthStatus } = await import("../providerOauth");
    invokeMock.mockResolvedValueOnce({
      provider_id: "p_00000001",
      state: "error",
      user_code: null,
      verification_url: null,
      error: "oauth_poll_failed",
    });
    const out = await providerOauthStatus("p_00000001");
    expect(invokeMock).toHaveBeenCalledWith("provider_oauth_status", {
      providerId: "p_00000001",
    });
    expect(out).toEqual({
      provider_id: "p_00000001",
      state: "error",
      user_code: null,
      verification_url: null,
      error: "oauth_poll_failed",
    });

    invokeMock.mockResolvedValueOnce({
      provider_id: "p_00000001",
      state: "authorized",
      user_code: null,
      verification_url: null,
      error: null,
    });
    const authorized = await providerOauthStatus("p_00000001");
    expect(authorized.state).toBe("authorized");
  });

  it("providerOauthCancel / providerOauthLogout: camelCase { providerId };logout 返回库结果形状", async () => {
    const { providerOauthCancel, providerOauthLogout } = await import(
      "../providerOauth"
    );
    invokeMock.mockResolvedValueOnce(undefined);
    await providerOauthCancel("p_00000001");
    expect(invokeMock).toHaveBeenCalledWith("provider_oauth_cancel", {
      providerId: "p_00000001",
    });

    invokeMock.mockResolvedValueOnce({ providers: [], warnings: [] });
    const out = await providerOauthLogout("p_00000001");
    expect(invokeMock).toHaveBeenCalledWith("provider_oauth_logout", {
      providerId: "p_00000001",
    });
    expect(out).toEqual({ providers: [], warnings: [] });
  });

  it("命令失败原样 reject(固定哨兵)", async () => {
    const { providerOauthStart, providerOauthLogout } = await import(
      "../providerOauth"
    );
    invokeMock.mockRejectedValueOnce("oauth_provider_not_oauth");
    await expect(providerOauthStart("p_00000001")).rejects.toBe(
      "oauth_provider_not_oauth",
    );
    invokeMock.mockRejectedValueOnce("oauth_logout_failed");
    await expect(providerOauthLogout("p_00000001")).rejects.toBe(
      "oauth_logout_failed",
    );
  });
});

// ─── 2026-10-26(Task 4)云端 Token 用量上传:三条命令的 wire 形状 ─────────
//
// 口径:
// - 顶层参数 camelCase(`consentVersion`)—— Tauri 2 默认映射;
// - **绝不**带任何用量数据(桶 / 事件 / 账号 / JWT):IPC 上只有开关与
//   同意版本;
// - 无参命令(get_status / sync_now)不带任何参数。
describe("usage upload wrappers (2026-10-26 Task 4)", () => {
  it("usage_upload_get_status / usage_upload_sync_now:无参数", async () => {
    const { usageUploadGetStatus, usageUploadSyncNow } = await import(
      "../usageUpload"
    );
    invokeMock.mockResolvedValueOnce({
      enabled: false,
      consent_required: true,
      consent_version: "",
      backfill_pending: false,
      revoked: false,
      syncing: false,
    });
    const status = await usageUploadGetStatus();
    expect(invokeMock).toHaveBeenCalledWith("usage_upload_get_status", undefined);
    expect(status.consent_required).toBe(true);

    invokeMock.mockResolvedValueOnce({ enabled: false });
    await usageUploadSyncNow();
    expect(invokeMock).toHaveBeenCalledWith("usage_upload_sync_now", undefined);
  });

  it("usage_upload_set_enabled: camelCase { enabled, consentVersion }", async () => {
    const { usageUploadSetEnabled } = await import("../usageUpload");
    invokeMock.mockResolvedValueOnce({ enabled: true });
    await usageUploadSetEnabled(true, "kaya-usage-upload-v2");
    expect(invokeMock).toHaveBeenCalledWith("usage_upload_set_enabled", {
      enabled: true,
      consentVersion: "kaya-usage-upload-v2",
      expectedScope: null,
    });
  });

  it("usage_upload_set_enabled: 关开关时 consentVersion 显式为 null", async () => {
    const { usageUploadSetEnabled } = await import("../usageUpload");
    invokeMock.mockResolvedValueOnce({ enabled: false });
    await usageUploadSetEnabled(false);
    expect(invokeMock).toHaveBeenCalledWith("usage_upload_set_enabled", {
      enabled: false,
      consentVersion: null,
      expectedScope: null,
    });
  });

  it("IPC 上永远不出现用量 / 账号 / 凭据字段", async () => {
    const { usageUploadSetEnabled } = await import("../usageUpload");
    invokeMock.mockResolvedValueOnce({ enabled: true });
    await usageUploadSetEnabled(true, "kaya-usage-upload-v2");
    const [, args] = invokeMock.mock.calls[0]!;
    const keys = Object.keys((args ?? {}) as Record<string, unknown>);
    expect(keys.sort()).toEqual(["consentVersion", "enabled", "expectedScope"]);
    for (const forbidden of [
      "buckets",
      "bucket",
      "events",
      "accountId",
      "account_id",
      "jwt",
      "token",
    ]) {
      expect(keys).not.toContain(forbidden);
    }
  });
});

describe("gateway privacy log wrapper", () => {
  it("gatewayLogPath 只传固定 kind 并返回 Rust 的绝对路径", async () => {
    const { gatewayLogPath } = await import("../gatewayPrivacy");
    invokeMock.mockResolvedValueOnce("/tmp/kaya-fixture/.kaya/gateway/privacy-events.jsonl");
    expect(await gatewayLogPath("privacy")).toBe("/tmp/kaya-fixture/.kaya/gateway/privacy-events.jsonl");
    expect(invokeMock).toHaveBeenCalledWith("gateway_log_path", { kind: "privacy" });
    invokeMock.mockResolvedValueOnce("/tmp/kaya-fixture/.kaya/gateway/compatibility-events.jsonl");
    expect(await gatewayLogPath("compatibility")).toBe("/tmp/kaya-fixture/.kaya/gateway/compatibility-events.jsonl");
    expect(invokeMock).toHaveBeenCalledWith("gateway_log_path", { kind: "compatibility" });
  });
  it("openGatewayLog 调 Rust 固定路径命令,不在 WebView 构造 file URL", async () => {
    const { openGatewayLog } = await import("../gatewayPrivacy");
    await openGatewayLog("privacy");
    expect(invokeMock).toHaveBeenCalledWith("gateway_open_log", { kind: "privacy" });
    await openGatewayLog("request");
    expect(invokeMock).toHaveBeenCalledWith("gateway_open_log", { kind: "request" });
    await openGatewayLog("compatibility");
    expect(invokeMock).toHaveBeenCalledWith("gateway_open_log", { kind: "compatibility" });
  });
});

// ─── 2026-10-29 运行中 Agent 实例级运行时配置(Task 4)────────────────
//
// 顶层参数 camelCase(tauri-macros 默认映射);内层 changes 是 struct
// 字段,保持 snake_case(Rust RuntimeConfigPatch 无 serde rename)。
describe("agentRuntimeConfigApply wrapper (2026-10-29 Task 4)", () => {
  it("agentRuntimeConfigApply 使用 camelCase 顶层参数和 snake_case changes", async () => {
    const { agentRuntimeConfigApply } = await import("../tauri");
    await agentRuntimeConfigApply("p1", "kimi-code", {
      model: "kaya/a",
      thinking: "high",
    });
    expect(invokeMock).toHaveBeenCalledWith("agent_runtime_config_apply", {
      tabId: "p1",
      agentId: "kimi-code",
      changes: { model: "kaya/a", thinking: "high" },
    });
  });

  it("agentRuntimeConfigApply 原样透传逐字段结果(applied / failed / status)", async () => {
    const { agentRuntimeConfigApply } = await import("../tauri");
    invokeMock.mockResolvedValueOnce({
      applied: ["model"],
      failed: [{
        field: "thinking",
        code: "agent_runtime_unsupported",
        evidence: {
          model_alias: "kaya/deepseek-v4-1-flash",
          available_values: ["low", "medium", "high", "xhigh"],
        },
      }],
      status: { model: "kaya/a" },
    });
    const out = await agentRuntimeConfigApply("p1", "codex", {
      model: "kaya/a",
      thinking: "high",
    });
    expect(out.applied).toEqual(["model"]);
    expect(out.failed).toEqual([
      {
        field: "thinking",
        code: "agent_runtime_unsupported",
        evidence: {
          model_alias: "kaya/deepseek-v4-1-flash",
          available_values: ["low", "medium", "high", "xhigh"],
        },
      },
    ]);
    expect(out.status?.model).toBe("kaya/a");
  });

  it("agentRuntimeConfigApply 的 IPC 上不出现按键 / 任意文本通道", async () => {
    const { agentRuntimeConfigApply } = await import("../tauri");
    await agentRuntimeConfigApply("p1", "kimi-code", { permission: "plan" });
    const [, args] = invokeMock.mock.calls[0]!;
    const keys = Object.keys((args ?? {}) as Record<string, unknown>);
    expect(keys.sort()).toEqual(["agentId", "changes", "tabId"]);
    const changes = (args as { changes: Record<string, unknown> }).changes;
    expect(Object.keys(changes).sort()).toEqual(["permission"]);
  });

  // ── 2026-10-30 Task 5 fix round 1:实例代号 ──
  //
  // 「同一种 agent 的两个实例」在 agent_id 上分辨不出来 —— 前端必须能拿到
  // **真实**实例代号(进程 id + 启动时间合成),并在保存时把它交给后端
  // 复核(后端执行前发现代号变了 → 零写入)。

  it("agentRuntimeInstanceGet 用 camelCase 顶层参数读实例代号(只读)", async () => {
    const { agentRuntimeInstanceGet } = await import("../tauri");
    invokeMock.mockResolvedValueOnce({
      tab_id: "p1",
      agent_id: "kimi-code",
      generation: "4242:1787000000",
    });
    const info = await agentRuntimeInstanceGet("p1");
    expect(invokeMock).toHaveBeenCalledWith("agent_runtime_instance_get", {
      tabId: "p1",
    });
    expect(info.generation).toBe("4242:1787000000");
    expect(info.agent_id).toBe("kimi-code");
  });

  // ── Task 6I:只读原生探测(codex thinking / permission 当轮真实值)──
  //
  // 窄边界锁死:IPC 上只有 tabId / agentId / field / expectedGeneration
  // 四个键(全 camelCase 顶层),没有命令文本、没有自由参数、没有值回显。
  // fix round 4:返回值是结构化 DTO `{ value, error }`(恰一非空)——
  // 预期的探测失败不走异常,不跨 IPC/WebDriver 边界丢码。
  it("agentRuntimeNativeFieldProbe 只带闭集字段与实例代号(零正文)", async () => {
    const { agentRuntimeNativeFieldProbe } = await import("../tauri");
    invokeMock.mockResolvedValueOnce({ value: "xhigh", error: null });
    const outcome = await agentRuntimeNativeFieldProbe("p1", "codex", "thinking", "4242:0");
    expect(invokeMock).toHaveBeenCalledWith("agent_runtime_native_field_probe", {
      tabId: "p1",
      agentId: "codex",
      field: "thinking",
      expectedGeneration: "4242:0",
    });
    expect(outcome).toEqual({ value: "xhigh", error: null });
  });

  it("agentRuntimeNativeFieldProbe 不带代号时不出现该键", async () => {
    const { agentRuntimeNativeFieldProbe } = await import("../tauri");
    invokeMock.mockResolvedValueOnce({ value: null, error: "agent_runtime_verify_failed" });
    const outcome = await agentRuntimeNativeFieldProbe("p1", "codex", "permission");
    const [, args] = invokeMock.mock.calls[0]! as [string, Record<string, unknown>];
    expect(args).toEqual({ tabId: "p1", agentId: "codex", field: "permission" });
    // 预期失败臂原样透传(结构化 DTO,不抛异常)。
    expect(outcome).toEqual({ value: null, error: "agent_runtime_verify_failed" });
  });

  // Task 6N fix round 4:只读 runtime idle proof 重签状态 —— IPC 上只有
  // tabId / agentId 两键;返回值是结构元数据三键(present / sample_seq /
  // sampled_at_elapsed_ms),零帧正文、零实例代号。
  it("agentRuntimeIdleProofNow 只带 tabId / agentId(零正文)", async () => {
    const { agentRuntimeIdleProofNow } = await import("../tauri");
    invokeMock.mockResolvedValueOnce({
      present: true,
      sample_seq: 42,
      sampled_at_elapsed_ms: 1200,
    });
    const status = await agentRuntimeIdleProofNow("p1", "codex");
    expect(invokeMock).toHaveBeenCalledWith("agent_runtime_idle_proof_now", {
      tabId: "p1",
      agentId: "codex",
    });
    expect(status).toEqual({
      present: true,
      sample_seq: 42,
      sampled_at_elapsed_ms: 1200,
    });
  });

  it("agentRuntimeConfigApply 带上期望实例代号(顶层 camelCase,不在 changes 里)", async () => {
    const { agentRuntimeConfigApply } = await import("../tauri");
    await agentRuntimeConfigApply("p1", "kimi-code", { permission: "plan" }, "4242:0");
    const [, args] = invokeMock.mock.calls[0]! as [
      string,
      { tabId: string; agentId: string; changes: Record<string, unknown>; expectedGeneration: string },
    ];
    expect(args.tabId).toBe("p1");
    expect(args.agentId).toBe("kimi-code");
    expect(args.expectedGeneration).toBe("4242:0");
    // 代号是**闸**,不是配置值 —— 不许混进 changes。
    expect(Object.keys(args.changes)).toEqual(["permission"]);
  });

  it("不带期望代号时 IPC 上不出现该键(老调用方不受影响)", async () => {
    const { agentRuntimeConfigApply } = await import("../tauri");
    await agentRuntimeConfigApply("p1", "kimi-code", { permission: "plan" });
    const [, args] = invokeMock.mock.calls[0]!;
    const keys = Object.keys((args ?? {}) as Record<string, unknown>);
    expect(keys.sort()).toEqual(["agentId", "changes", "tabId"]);
  });
});

// ─── 2026-10-29 应用级代理 Task 5:ipc wrapper ─────────────────────────
//
// wire 契约对齐 src-tauri/src/proxy_tauri.rs::ProxySetArgs:
// `proxy_config_set` 收 `{ args: { config, password, clear_password, expected_revision } }`
// (snake_case,无 rename_all);`proxy_config_get` 是无参 bare invoke。
// 公开配置绝不含 password —— 密码只作为 set 的一次性入参。
import {
  getProxyConfig,
  saveProxyConfig,
  parseBypassInput,
  proxyEndpointLabel,
  proxyConfigLabel,
  emptyProxyEndpoint,
  isProxyConfigSnapshot,
  type AppProxyConfig,
} from "../proxy";

 describe("proxy wrappers (2026-10-29 Task 5)", () => {
  const baseConfig: AppProxyConfig = {
    enabled: true,
    protocol: "http",
    host: "proxy.example",
    port: 7890,
    auth_enabled: false,
    username: "",
    bypass: ["localhost"],
    direct_scopes: [],
    per_protocol: false,
    http: emptyProxyEndpoint(),
    https: emptyProxyEndpoint(),
    socks5: emptyProxyEndpoint(),
  };

  const snapshot = { config: baseConfig, has_password: null, advanced_has_password: { http: null, https: null, socks5: null }, unavailable: null, revision: "rev-A", needs_apply: false };

  it("snapshot requires source revision and needs_apply metadata", () => {
    expect(isProxyConfigSnapshot(snapshot)).toBe(true);
    expect(isProxyConfigSnapshot({ ...snapshot, revision: undefined })).toBe(false);
    expect(isProxyConfigSnapshot({ ...snapshot, needs_apply: undefined })).toBe(false);
    expect(isProxyConfigSnapshot({ ...snapshot, advanced_has_password: undefined })).toBe(false);
    expect(
      isProxyConfigSnapshot({
        ...snapshot,
        config: { ...baseConfig, http: undefined },
      }),
    ).toBe(false);
    expect(isProxyConfigSnapshot({ ...snapshot, has_password: null, needs_apply: true })).toBe(true);
  });

  it("saveProxyConfig wraps exact snake_case args and keeps password one-shot", async () => {
    invokeMock.mockResolvedValueOnce(snapshot);
    const saved = await saveProxyConfig(baseConfig, null, false, "rev-A");
    expect(saved).toEqual(snapshot);
    expect(invokeMock).toHaveBeenCalledWith("proxy_config_set", {
      args: { config: baseConfig, password: null, clear_password: false, expected_revision: "rev-A" },
    });
  });

  it("saveProxyConfig forwards a new password and clear_password", async () => {
    invokeMock.mockResolvedValueOnce(snapshot);
    await saveProxyConfig(baseConfig, "s3cret", false, "rev-A");
    expect(invokeMock).toHaveBeenCalledWith("proxy_config_set", {
      args: { config: baseConfig, password: "s3cret", clear_password: false, expected_revision: "rev-A" },
    });

    invokeMock.mockResolvedValueOnce(snapshot);
    await saveProxyConfig(baseConfig, null, true, "rev-A");
    expect(invokeMock).toHaveBeenLastCalledWith("proxy_config_set", {
      args: { config: baseConfig, password: null, clear_password: true, expected_revision: "rev-A" },
    });
  });

  it("saveProxyConfig forwards independent advanced credentials without putting them in config", async () => {
    const advancedConfig: AppProxyConfig = {
      ...baseConfig,
      per_protocol: true,
      http: { enabled: true, host: "http.example", port: 8080, auth_enabled: true, username: "alice" },
      https: { enabled: true, host: "https.example", port: 8443, auth_enabled: true, username: "bob" },
    };
    invokeMock.mockResolvedValueOnce(snapshot);
    await saveProxyConfig(advancedConfig, null, false, "rev-A", {
      passwords: { http: "http-secret", https: "https-secret", socks5: null },
      clearPasswords: ["socks5"],
    });
    expect(invokeMock).toHaveBeenCalledWith("proxy_config_set", {
      args: {
        config: advancedConfig,
        password: null,
        clear_password: false,
        expected_revision: "rev-A",
        advanced_passwords: { http: "http-secret", https: "https-secret", socks5: null },
        clear_advanced_passwords: ["socks5"],
      },
    });
    expect(JSON.stringify(advancedConfig)).not.toContain("http-secret");
    expect(JSON.stringify(advancedConfig)).not.toContain("https-secret");
  });

  it("getProxyConfig is a bare invoke and only exposes config + password presence", async () => {
    invokeMock.mockResolvedValueOnce({
      config: baseConfig,
      has_password: true,
      advanced_has_password: { http: null, https: null, socks5: null },
      unavailable: null,
      revision: "rev-A",
      needs_apply: true,
    });
    const value = await getProxyConfig();
    // invoke(cmd) 在 mock 里记为第二个参数 undefined,与 probe_env /
    // image_attachments_sweep 等 bare invoke 断言同口径。
    expect(invokeMock).toHaveBeenCalledWith("proxy_config_get", undefined);
    // 这里断言的是 mock 返回值(即 wrapper 原样透传的入参)的键集合:
    // mock 不会凭空造字段,所以本断言只能防止 wrapper 自己往返回值里拼接
    // 字段(例如把密码塞回 config)。真实序列化(后端 struct 是否夹带密码
    // 字段)由 Rust tripwire
    // proxy_tauri.rs::config_snapshot_exposes_only_password_presence 锁定。
    expect(Object.keys(value).sort()).toEqual([
      "advanced_has_password",
      "config",
      "has_password",
      "needs_apply",
      "revision",
      "unavailable",
    ]);
    expect(Object.keys(value.config).sort()).toEqual([
      "auth_enabled",
      "bypass",
      "direct_scopes",
      "enabled",
      "host",
      "http",
      "https",
      "per_protocol",
      "port",
      "protocol",
      "socks5",
      "username",
    ]);
    expect(value.config).not.toHaveProperty("password");
  });

  it("proxy wrappers never call secret_get", async () => {
    invokeMock.mockResolvedValueOnce(snapshot);
    await getProxyConfig();
    invokeMock.mockResolvedValueOnce(snapshot);
    await saveProxyConfig(baseConfig, "s3cret", false, "rev-A");
    const commands = invokeMock.mock.calls.map(([cmd]) => cmd);
    expect(commands).toEqual(["proxy_config_get", "proxy_config_set"]);
    expect(commands).not.toContain("secret_get");
    expect(commands).not.toContain("secret_set");
  });

  it("parseBypassInput trims entries and rejects blank / wildcard entries", () => {
    expect(parseBypassInput(" a.com , 10.0.0.0/8 ,b.com ")).toEqual({
      ok: true,
      entries: ["a.com", "10.0.0.0/8", "b.com"],
    });
    expect(parseBypassInput("   ")).toEqual({ ok: true, entries: [] });
    expect(parseBypassInput("a,,b")).toEqual({ ok: false, error: "blank" });
    expect(parseBypassInput("a,")).toEqual({ ok: false, error: "blank" });
    expect(parseBypassInput("*.example.com")).toEqual({
      ok: false,
      error: "wildcard",
    });
  });

  it("proxyEndpointLabel formats protocol uppercase + host:port", () => {
    expect(proxyEndpointLabel(baseConfig)).toBe("HTTP · proxy.example:7890");
    expect(
      proxyEndpointLabel({ protocol: "socks5", host: "127.0.0.1", port: 1080 }),
    ).toBe("SOCKS5 · 127.0.0.1:1080");
  });

  it("proxyConfigLabel lists enabled per-protocol endpoints in fixed order", () => {
    expect(proxyConfigLabel(baseConfig)).toBe("HTTP · proxy.example:7890");
    expect(
      proxyConfigLabel({
        ...baseConfig,
        per_protocol: true,
        http: { enabled: true, host: "http.example", port: 8080, auth_enabled: false, username: "" },
        https: { enabled: true, host: "https.example", port: 8443, auth_enabled: false, username: "" },
        socks5: { enabled: true, host: "socks.example", port: 1080, auth_enabled: false, username: "" },
      }),
    ).toBe("HTTP · http.example:8080 + HTTPS · https.example:8443 + SOCKS5 · socks.example:1080");
  });
});

 it("providerCatalogContracts invokes lightweight contract handler without payload", async () => {
   const { providerCatalogContracts } = await import("../providerCatalog");
   const rows = [{ id: "subscription", upstream_flavor: "chatgpt_responses" }];
   invokeMock.mockResolvedValueOnce(rows);
   expect(await providerCatalogContracts()).toEqual(rows);
   expect(invokeMock).toHaveBeenCalledWith("provider_catalog_contracts", undefined);
 });

it("work reference lookup carries only the exact work selector", async () => {
  const { coordinationWorkReferences } = await import("../coordination");
  const refs = { artifacts: [], evidence_refs: ["ev_saved"] };
  invokeMock.mockResolvedValueOnce(refs);
  expect(await coordinationWorkReferences("wi_saved")).toEqual(refs);
  expect(invokeMock).toHaveBeenCalledWith("coordination_work_refs_get", { args: { work_item_id: "wi_saved" } });
});

describe("Task 6 — parser credit wrappers (shell_output_ack / shell_output_reset)", () => {
  it("shellOutputAck: snake_case inner args,数值一律十进制字符串原样透传", async () => {
    invokeMock.mockResolvedValueOnce(undefined);
    await shellOutputAck("s1", "consumer-9", [
      { start_seq: "1", end_seq: "3", raw_bytes: "42" },
      { start_seq: "4", end_seq: "4", raw_bytes: "7" },
    ]);
    expect(invokeMock).toHaveBeenCalledWith("shell_output_ack", {
      args: {
        session_id: "s1",
        consumer_id: "consumer-9",
        ranges: [
          { start_seq: "1", end_seq: "3", raw_bytes: "42" },
          { start_seq: "4", end_seq: "4", raw_bytes: "7" },
        ],
      },
    });
  });

  it("shellOutputAck: 空 ranges 也原样发送(由 Rust 校验,前端不发明信用)", async () => {
    invokeMock.mockResolvedValueOnce(undefined);
    await shellOutputAck("s1", "c1", []);
    expect(invokeMock).toHaveBeenCalledWith("shell_output_ack", {
      args: { session_id: "s1", consumer_id: "c1", ranges: [] },
    });
  });

  it("shellOutputReset: snake_case inner args,返回十进制字符串清账水位", async () => {
    invokeMock.mockResolvedValueOnce({ reset_watermark: "41" });
    await expect(shellOutputReset("s1", "consumer-9")).resolves.toEqual({
      reset_watermark: "41",
    });
    expect(invokeMock).toHaveBeenCalledWith("shell_output_reset", {
      args: { session_id: "s1", consumer_id: "consumer-9" },
    });
  });
});

describe("gitProject wrappers (2026-11-30 项目维度 Agent 列表)", () => {
  beforeEach(() => {
    invokeMock.mockReset();
  });

  it("gitProjectResolve 透传 paths 与可选 force 参数", async () => {
    const { gitProjectResolve } = await import("../tauri");
    invokeMock.mockResolvedValueOnce({
      "/work/kaya": {
        kind: "git_repo",
        repo_key: "github.com/yunhou/kaya",
        repo_name: "kaya",
        display_url: "https://github.com/yunhou/kaya",
        top_level: "/work/kaya",
        branch: "main",
      },
    });
    const res = await gitProjectResolve(["/work/kaya"]);
    expect(invokeMock).toHaveBeenLastCalledWith("git_project_resolve", {
      paths: ["/work/kaya"],
    });
    expect(res["/work/kaya"]?.kind).toBe("git_repo");

    invokeMock.mockResolvedValueOnce({});
    await gitProjectResolve(["/work/kaya"], { force: true });
    expect(invokeMock).toHaveBeenLastCalledWith("git_project_resolve", {
      paths: ["/work/kaya"],
      force: true,
    });
  });

  it("gitProjectWorktrees 与 gitProjectNormalizeUrl 透传单字段并做空值兜底", async () => {
    const { gitProjectWorktrees, gitProjectNormalizeUrl } = await import("../tauri");
    invokeMock.mockResolvedValueOnce([
      { path: "/work/kaya", branch: "main", is_main: true },
    ]);
    await expect(gitProjectWorktrees("/work/kaya")).resolves.toEqual([
      { path: "/work/kaya", branch: "main", is_main: true },
    ]);
    expect(invokeMock).toHaveBeenLastCalledWith("git_project_worktrees", {
      path: "/work/kaya",
    });

    invokeMock.mockResolvedValueOnce({
      repo_key: "github.com/yunhou/kaya",
      repo_name: "kaya",
      display_url: "https://github.com/yunhou/kaya",
    });
    await expect(gitProjectNormalizeUrl("git@github.com:Yunhou/Kaya.git")).resolves.toEqual({
      repo_key: "github.com/yunhou/kaya",
      repo_name: "kaya",
      display_url: "https://github.com/yunhou/kaya",
    });
    expect(invokeMock).toHaveBeenLastCalledWith("git_project_normalize_url", {
      raw: "git@github.com:Yunhou/Kaya.git",
    });
  });
});

describe("hosted PTY IPC wrappers (L6a wire contracts)", () => {
  beforeEach(() => {
    invokeMock.mockReset();
  });

  it("detachShellUi sends top-level snake_case session_id", async () => {
    const { detachShellUi } = await import("../tauri");
    await detachShellUi("gui-sid-1");
    expect(invokeMock).toHaveBeenCalledWith("detach_shell_ui", {
      session_id: "gui-sid-1",
    });
  });

  it("readLiveAttachSnapshot and discardLiveAttachSnapshot wrap snake_case args", async () => {
    const { readLiveAttachSnapshot, discardLiveAttachSnapshot } = await import(
      "../tauri"
    );
    invokeMock.mockResolvedValueOnce({
      data: "aGVsbG8=",
      next_offset: 5,
      done: true,
    });
    const chunk = await readLiveAttachSnapshot("snap-1", 0);
    expect(invokeMock).toHaveBeenCalledWith("read_live_attach_snapshot", {
      args: { snapshot_id: "snap-1", offset: 0 },
    });
    expect(chunk).toEqual({ data: "aGVsbG8=", next_offset: 5, done: true });

    await discardLiveAttachSnapshot("snap-1");
    expect(invokeMock).toHaveBeenCalledWith("discard_live_attach_snapshot", {
      args: { snapshot_id: "snap-1" },
    });
  });

  it("ptyHostStatus, ptyHostShutdownAll, ptyHostRetryConnect use no-arg singleton shape", async () => {
    const { ptyHostStatus, ptyHostShutdownAll, ptyHostRetryConnect } =
      await import("../tauri");
    invokeMock.mockResolvedValueOnce({
      mode: "hosted",
      host_count: 1,
      live_sessions: 2,
      live_pane_ids: ["p1", "p2"],
      live_pane_agents: { p1: "claude-code" },
    });
    const status = await ptyHostStatus();
    expect(invokeMock).toHaveBeenCalledWith("pty_host_status", undefined);
    expect(status.mode).toBe("hosted");

    invokeMock.mockResolvedValueOnce(2);
    expect(await ptyHostShutdownAll()).toBe(2);
    expect(invokeMock).toHaveBeenCalledWith("pty_host_shutdown_all", undefined);

    invokeMock.mockResolvedValueOnce({
      mode: "hosted",
      host_count: 1,
      live_sessions: 1,
      live_pane_ids: ["p1"],
      live_pane_agents: {},
    });
    const retried = await ptyHostRetryConnect();
    expect(invokeMock).toHaveBeenCalledWith("pty_host_retry_connect", undefined);
    expect(retried.live_pane_ids).toEqual(["p1"]);
  });
});
