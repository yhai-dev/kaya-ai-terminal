import { describe, it, expect, vi, beforeEach } from "vitest";
import {
  computeSystemPromptFingerprint,
  recordEvent,
  setAuditAppendFn,
  getAuditDropStats,
  __resetAuditDropStatsForTests,
  SYSTEM_PROMPT_VERSION,
} from "../audit";
import type { AuditEvent, UserInputEvent } from "../auditTypes";

// Mock the store
vi.mock("../store", () => ({
  useStore: { getState: () => ({ chatSessionId: "s_test1234" }) },
}));

describe("audit: computeSystemPromptFingerprint", () => {
  it("returns correct version", () => {
    const fp = computeSystemPromptFingerprint("hello");
    expect(fp.version).toBe(SYSTEM_PROMPT_VERSION);
  });

  it("computes correct lengthBytes", () => {
    const text = "hello world";
    const fp = computeSystemPromptFingerprint(text);
    expect(fp.lengthBytes).toBe(new TextEncoder().encode(text).length);
  });

  it("returns 8-char hex hashShort", () => {
    const fp = computeSystemPromptFingerprint("test");
    expect(fp.hashShort).toMatch(/^[0-9a-f]{8}$/);
  });

  it("detects hasTerminalBlock true", () => {
    const fp = computeSystemPromptFingerprint("prefix <terminal_recent> suffix");
    expect(fp.hasTerminalBlock).toBe(true);
  });

  it("detects hasTerminalBlock false", () => {
    const fp = computeSystemPromptFingerprint("no terminal block here");
    expect(fp.hasTerminalBlock).toBe(false);
  });

  it("produces stable hash for same input", () => {
    const fp1 = computeSystemPromptFingerprint("stable");
    const fp2 = computeSystemPromptFingerprint("stable");
    expect(fp1.hashShort).toBe(fp2.hashShort);
  });

  it("produces different hash for different input", () => {
    const fp1 = computeSystemPromptFingerprint("aaa");
    const fp2 = computeSystemPromptFingerprint("bbb");
    expect(fp1.hashShort).not.toBe(fp2.hashShort);
  });
});

describe("audit: recordEvent", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    setAuditAppendFn(null as any); // reset
  });

  it("calls appendFn with correct sessionId and event", async () => {
    const mockFn = vi.fn().mockResolvedValue(undefined);
    setAuditAppendFn(mockFn);
    const event = { kind: "user-input" as const, ts: 123, sessionId: "s_test1234", text: "hi" };
    recordEvent(event);
    await vi.advanceTimersByTimeAsync(0);
    expect(mockFn).toHaveBeenCalledWith("s_test1234", event);
  });

  it("routes by event.sessionId, not live getState().chatSessionId", async () => {
    // round-3 防回归：recordEvent 改成「读 event.sessionId 而非 getState().chatSessionId」
    // —— 后者会被 onFinish 这种 fire-and-forget 路径里的「新会话」点击污染。
    // 测这里把 store 假装「已切到 B」但 event 自己说 A,确认 A 是写入目标。
    const { useStore } = await import("../store");
    const orig = useStore.getState;
    (useStore as any).getState = () => ({ chatSessionId: "s_live_B" });
    const mockFn = vi.fn().mockResolvedValue(undefined);
    setAuditAppendFn(mockFn);
    const event = { kind: "user-input" as const, ts: 123, sessionId: "s_event_A", text: "hi" };
    recordEvent(event);
    await vi.advanceTimersByTimeAsync(0);
    expect(mockFn).toHaveBeenCalledWith("s_event_A", event);
    (useStore as any).getState = orig;
  });

  it("does not throw when appendFn rejects", async () => {
    const mockFn = vi.fn().mockRejectedValue(new Error("write failed"));
    setAuditAppendFn(mockFn);
    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    recordEvent({ kind: "user-input" as const, ts: 123, sessionId: "s_test1234", text: "hi" });
    await vi.advanceTimersByTimeAsync(0);
    expect(warnSpy).toHaveBeenCalled();
    warnSpy.mockRestore();
  });

  it("is no-op when sessionId is empty", async () => {
    // Temporarily mock store to return empty sessionId
    const { useStore } = await import("../store");
    const orig = useStore.getState;
    (useStore as any).getState = () => ({ chatSessionId: "" });
    const mockFn = vi.fn();
    setAuditAppendFn(mockFn);
    recordEvent({ kind: "user-input" as const, ts: 123, sessionId: "", text: "hi" });
    await vi.advanceTimersByTimeAsync(0);
    expect(mockFn).not.toHaveBeenCalled();
    (useStore as any).getState = orig;
  });
});

describe("UserInputEvent serialization", () => {
  it("includes redactions field when present", () => {
    const e: UserInputEvent = {
      kind: "user-input",
      ts: 1000,
      sessionId: "s1",
      text: "hello",
      redactions: [{ category: "github-pat-classic", count: 1 }],
    };
    const round = JSON.parse(JSON.stringify(e));
    expect(round.redactions).toEqual([{ category: "github-pat-classic", count: 1 }]);
    expect(round.text).toBe("hello");
  });

  it("omits redactions field when absent (round-trip stable)", () => {
    const e: UserInputEvent = {
      kind: "user-input",
      ts: 1000,
      sessionId: "s1",
      text: "hello",
    };
    const round = JSON.parse(JSON.stringify(e));
    expect(round.redactions).toBeUndefined();
    expect(round.text).toBe("hello");
  });
});

describe("audit: getAuditDropStats + __resetAuditDropStatsForTests (round-91 M3)", () => {
  // Privacy M3: audit write failure counters are exposed via
  // getAuditDropStats() so Settings → Audit can show "X events dropped"
  // when disk is full / permission denied. The counters must be
  // resettable between tests via the test-only helper.

  beforeEach(() => {
    __resetAuditDropStatsForTests();
  });

  it("initial state after reset: 0 drops / 0 skipped / null lastError", () => {
    const stats = getAuditDropStats();
    expect(stats.drops).toBe(0);
    expect(stats.skippedNoSession).toBe(0);
    expect(stats.lastError).toBeNull();
  });

  it("recordEvent without sessionId increments skippedNoSession", async () => {
    recordEvent({ kind: "user-input" as const, ts: 1, sessionId: "", text: "x" });
    recordEvent({ kind: "user-input" as const, ts: 2, sessionId: "", text: "y" });
    recordEvent({ kind: "user-input" as const, ts: 3, sessionId: "", text: "z" });
    const stats = getAuditDropStats();
    expect(stats.skippedNoSession).toBe(3);
    expect(stats.drops).toBe(0);
  });

  it("failing appendFn increments drops + records lastError", async () => {
    setAuditAppendFn(async () => {
      throw new Error("ENOSPC: disk full");
    });
    recordEvent({ kind: "user-input" as const, ts: 1, sessionId: "s1", text: "x" });
    await vi.advanceTimersByTimeAsync(0);
    const stats = getAuditDropStats();
    expect(stats.drops).toBe(1);
    expect(stats.lastError).toBe("ENOSPC: disk full");
    setAuditAppendFn(null);
  });

  it("multiple failures accumulate drops", async () => {
    setAuditAppendFn(async () => {
      throw new Error("write failed");
    });
    recordEvent({ kind: "user-input" as const, ts: 1, sessionId: "s1", text: "a" });
    recordEvent({ kind: "user-input" as const, ts: 2, sessionId: "s1", text: "b" });
    recordEvent({ kind: "user-input" as const, ts: 3, sessionId: "s1", text: "c" });
    await vi.advanceTimersByTimeAsync(0);
    expect(getAuditDropStats().drops).toBe(3);
    setAuditAppendFn(null);
  });

  it("non-Error thrown values are coerced to String", async () => {
    setAuditAppendFn(async () => {
      // eslint-disable-next-line @typescript-eslint/no-throw-literal
      throw "raw string error";
    });
    recordEvent({ kind: "user-input" as const, ts: 1, sessionId: "s1", text: "x" });
    await vi.advanceTimersByTimeAsync(0);
    expect(getAuditDropStats().lastError).toBe("raw string error");
    setAuditAppendFn(null);
  });

  it("__resetAuditDropStatsForTests zeroes all counters", async () => {
    setAuditAppendFn(async () => {
      throw new Error("boom");
    });
    recordEvent({ kind: "user-input" as const, ts: 1, sessionId: "", text: "no session" });
    recordEvent({ kind: "user-input" as const, ts: 2, sessionId: "s1", text: "fails" });
    await vi.advanceTimersByTimeAsync(0);
    expect(getAuditDropStats().skippedNoSession).toBe(1);
    expect(getAuditDropStats().drops).toBe(1);
    setAuditAppendFn(null);

    __resetAuditDropStatsForTests();
    const stats = getAuditDropStats();
    expect(stats.drops).toBe(0);
    expect(stats.skippedNoSession).toBe(0);
    expect(stats.lastError).toBeNull();
  });
});

describe("audit: setAuditAppendFn injection", () => {
  it("null restores the default tauriAuditAppendEvent", () => {
    // Initial state: should use the real Tauri wrapper
    expect(() => setAuditAppendFn(null)).not.toThrow();
  });

  it("setAuditAppendFn replaces the append function", async () => {
    const fn = vi.fn().mockResolvedValue(undefined);
    setAuditAppendFn(fn);
    recordEvent({ kind: "user-input" as const, ts: 1, sessionId: "s1", text: "x" });
    await vi.advanceTimersByTimeAsync(0);
    expect(fn).toHaveBeenCalledOnce();
    setAuditAppendFn(null);
  });
});

describe("auditTypes: gateway-scrub 判别联合(T12)", () => {
  it("narrows GatewayScrubEvent by kind(零内容:只有类别计数/路径/字节元数据)", () => {
    const ev: AuditEvent = {
      kind: "gateway-scrub",
      ts: 123,
      sessionId: "gateway",
      agent: "kimi-code",
      path: "/v1/chat/completions",
      categories: [{ category: "deepseek-key", count: 2 }],
      bytes: 128,
      action: "tokenized",
    };
    if (ev.kind !== "gateway-scrub") throw new Error("should narrow to GatewayScrubEvent");
    expect(ev.action).toBe("tokenized");
    expect(ev.categories[0]).toEqual({ category: "deepseek-key", count: 2 });
    expect(ev.bytes).toBe(128);
  });

  it("action 三态:tokenized / warned / unknown-path", () => {
    const mk = (action: "tokenized" | "warned" | "unknown-path"): AuditEvent => ({
      kind: "gateway-scrub",
      ts: 1,
      sessionId: "gateway",
      agent: "codex",
      path: "/v1/foo",
      categories: [],
      bytes: 0,
      action,
    });
    for (const action of ["tokenized", "warned", "unknown-path"] as const) {
      const ev = mk(action);
      if (ev.kind === "gateway-scrub") expect(ev.action).toBe(action);
    }
  });

  it("route_entry(§18.6):TS 镜像与 Rust 审计行同键名(snake_case tripwire),旧行缺省兼容", () => {
    // Rust 侧 server.rs 两种 action 的审计行都写 "route_entry" 键;TS 镜像
    // 字段若改名/漏改,本测试随序列化键名漂移而红。
    const ev: AuditEvent = {
      kind: "gateway-scrub",
      ts: 1,
      sessionId: "gateway",
      agent: "claude-code",
      path: "/v1/messages",
      categories: [{ category: "email", count: 1 }],
      bytes: 42,
      action: "tokenized",
      route_entry: "m_c0f222aa",
    };
    const wire = JSON.parse(JSON.stringify(ev)) as Record<string, unknown>;
    expect(wire.route_entry).toBe("m_c0f222aa");
    expect("routeEntry" in wire).toBe(false);
    // Phase 1.6 之前的旧审计行无此字段:可选,缺省读取不炸
    const legacy: AuditEvent = {
      kind: "gateway-scrub",
      ts: 1,
      sessionId: "gateway",
      agent: "codex",
      path: "/v1/foo",
      categories: [],
      bytes: 0,
      action: "warned",
    };
    if (legacy.kind === "gateway-scrub") expect(legacy.route_entry).toBeUndefined();
  });
});
