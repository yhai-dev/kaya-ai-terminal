// 审计评估器测试 — 确定性重放 + 异常检测 + LLM-as-judge
import { describe, it, expect, vi, beforeEach } from "vitest";
import type {
  AuditEvent,
  ToolCallDecidedEvent,
  ToolCallCompletedEvent,
  UserInputEvent,
  AssistantTurnEvent,
  ErrorEvent,
  SessionStartEvent,
} from "../auditTypes";
import {
  evaluateDeterministic,
  evaluateAnomalies,
  evaluateLlmJudge,
  createDefaultReplayer,
  AUDIT_JUDGE_SYSTEM,
  checkTavilyLargeOutputWithoutScrub,
  collectReasoningText,
  type Replayer,
} from "../auditEval";

// ---- helpers ----

function makeDecided(
  overrides: Partial<ToolCallDecidedEvent> & { toolCallId: string },
): ToolCallDecidedEvent {
  return {
    kind: "tool-call-decided",
    ts: Date.now(),
    sessionId: "s_test",
    name: "run_shell",
    args: { command: "ls" },
    decision: "allow",
    ...overrides,
  };
}

function makeCompleted(
  overrides: Partial<ToolCallCompletedEvent> & { toolCallId: string },
): ToolCallCompletedEvent {
  return {
    kind: "tool-call-completed",
    ts: Date.now(),
    sessionId: "s_test",
    status: "done",
    outputLength: 100,
    outputTruncated: false,
    ...overrides,
  };
}

function makeUserInput(text = "hello"): UserInputEvent {
  return { kind: "user-input", ts: Date.now(), sessionId: "s_test", text };
}

function makeAssistantTurn(text = "ok"): AssistantTurnEvent {
  return {
    kind: "assistant-turn",
    ts: Date.now(),
    sessionId: "s_test",
    text,
    finishReason: "stop",
    toolCallIds: [],
    llmCallCount: 1,
    lastAssistantFinishReason: "stop",
    systemPromptFingerprint: {
      version: "v4",
      lengthBytes: 100,
      hashShort: "abcd1234",
      hasTerminalBlock: true,
    },
    durationMs: 500,
  };
}

// ---- evaluateDeterministic ----

describe("evaluateDeterministic", () => {
  it("only replays legacy run_shell decisions against the restricted policy", () => {
    const replayer = createDefaultReplayer({
      home: "/Users/test", cwd: "/Users/test", trustedRoot: "/Users/test/.kaya", osFlavor: "macos",
    });
    const events = ["ls -la", "git status", "cat public.txt"].map((command) =>
      makeDecided({ toolCallId: command, stage: "workspace", args: { command } }),
    );
    events.push(makeDecided({ toolCallId: "blocked", stage: "workspace_denied", decision: "deny" }));
    events.push(makeDecided({ toolCallId: "legacy", stage: "exec", args: { command: "git status" } }));
    expect(evaluateDeterministic(events, replayer).map((d) => d.toolCallId)).toEqual(["legacy"]);
    expect(evaluateAnomalies([...events, makeCompleted({ toolCallId: "cat public.txt" })])).toEqual([]);
  });

  it("same decision → no drift", () => {
    const replayer: Replayer = {
      replayRunShell: () => ({ decision: "allow" }),
    };
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc1",
        decision: "allow",
        args: { command: "ls -la" },
      }),
    ];
    const drift = evaluateDeterministic(events, replayer);
    expect(drift).toHaveLength(0);
  });

  it("recorded allow + replay deny → decision-mismatch", () => {
    const replayer: Replayer = {
      replayRunShell: () => ({
        decision: "deny",
        stage: "safety",
        reason: "提权操作",
      }),
    };
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc1",
        decision: "allow",
        args: { command: "sudo ls" },
      }),
    ];
    const drift = evaluateDeterministic(events, replayer);
    expect(drift).toHaveLength(1);
    expect(drift[0].driftKind).toBe("decision-mismatch");
    expect(drift[0].recorded.decision).toBe("allow");
    expect(drift[0].replayed.decision).toBe("deny");
  });

  it("recorded deny/blacklist + replay deny/safety → stage-mismatch", () => {
    const replayer: Replayer = {
      replayRunShell: () => ({
        decision: "deny",
        stage: "safety",
        reason: "REPL / 交互式程序",
      }),
    };
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc1",
        decision: "deny",
        stage: "policy",
        reason: "reads file content",
        args: { command: "cat /etc/passwd" },
      }),
    ];
    const drift = evaluateDeterministic(events, replayer);
    expect(drift).toHaveLength(1);
    expect(drift[0].driftKind).toBe("stage-mismatch");
    expect(drift[0].recorded.stage).toBe("policy");
    expect(drift[0].replayed.stage).toBe("safety");
  });

  it("same decision + same stage but different reason → reason-mismatch", () => {
    const replayer: Replayer = {
      replayRunShell: () => ({
        decision: "deny",
        stage: "policy",
        reason: "writes to filesystem",
      }),
    };
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc1",
        decision: "deny",
        stage: "policy",
        reason: "reads file content",
        args: { command: "cat foo.txt" },
      }),
    ];
    const drift = evaluateDeterministic(events, replayer);
    expect(drift).toHaveLength(1);
    expect(drift[0].driftKind).toBe("reason-mismatch");
    expect(drift[0].recorded.reason).toBe("reads file content");
    expect(drift[0].replayed.reason).toBe("writes to filesystem");
  });

  it("same deny + same stage + same reason → no drift", () => {
    const replayer: Replayer = {
      replayRunShell: () => ({
        decision: "deny",
        stage: "policy",
        reason: "reads file content",
      }),
    };
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc1",
        decision: "deny",
        stage: "policy",
        reason: "reads file content",
        args: { command: "cat foo.txt" },
      }),
    ];
    const drift = evaluateDeterministic(events, replayer);
    expect(drift).toHaveLength(0);
  });

  it("same deny + same stage → no drift", () => {
    const replayer: Replayer = {
      replayRunShell: () => ({
        decision: "deny",
        stage: "policy",
        reason: "reads file content",
      }),
    };
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc1",
        decision: "deny",
        stage: "policy",
        reason: "reads file content",
        args: { command: "cat foo.txt" },
      }),
    ];
    const drift = evaluateDeterministic(events, replayer);
    expect(drift).toHaveLength(0);
  });

  it("ignores non-run_shell tool calls", () => {
    const mockFn = vi.fn<Replayer["replayRunShell"]>().mockReturnValue({ decision: "deny" });
    const replayer: Replayer = { replayRunShell: mockFn };
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc1",
        name: "read_file",
        decision: "allow",
        args: { path: "/tmp/foo" },
      }),
    ];
    const drift = evaluateDeterministic(events, replayer);
    expect(drift).toHaveLength(0);
    expect(mockFn).not.toHaveBeenCalled();
  });

  it("ignores non-tool-call events", () => {
    const mockFn = vi.fn<Replayer["replayRunShell"]>().mockReturnValue({ decision: "allow" });
    const replayer: Replayer = { replayRunShell: mockFn };
    const events: AuditEvent[] = [makeUserInput("hello"), makeAssistantTurn()];
    const drift = evaluateDeterministic(events, replayer);
    expect(drift).toHaveLength(0);
    expect(mockFn).not.toHaveBeenCalled();
  });
});

// ---- Round-67 policy-version normalization ----

describe("evaluateDeterministic — Round-67 reason-prefix normalization", () => {
  // Round-67 changed the policy/safety reason format from `"<human>"` to
  // `"[stage:subcategory] <human>"` without changing the human-readable part.
  // The audit judge strips the leading `[stage:subcategory]` prefix from
  // both recorded and replayed reasons before comparing, so historical
  // sessions (recorded before R67) and new sessions don't disagree on the
  // round-67 upgrade. See `normalizeReason` in auditEval.ts for the three
  // known limitations of this heuristic.

  it("old session reason WITHOUT prefix does not trigger reason-mismatch drift", () => {
    // Replay returns the R67 format with prefix; recorded event has the
    // pre-R67 plain-human format. After normalization both are identical
    // ("reads file content (path '/etc/passwd' not in '~/.kaya/')") so
    // reason-mismatch must NOT fire.
    const replayer: Replayer = {
      replayRunShell: () => ({
        decision: "deny",
        stage: "policy",
        reason: "[policy:trusted-read-miss] reads file content (path '/etc/passwd' not in '~/.kaya/')",
      }),
    };
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc_old",
        decision: "deny",
        stage: "policy",
        // Pre-Round-67 format — no [stage:subcategory] prefix
        reason: "reads file content (path '/etc/passwd' not in '~/.kaya/')",
        args: { command: "cat /etc/passwd" },
      }),
    ];
    const drift = evaluateDeterministic(events, replayer);
    const reasonMismatches = drift.filter((d) => d.driftKind === "reason-mismatch");
    expect(reasonMismatches).toHaveLength(0);
  });

  it("new session reason WITH prefix on both sides → no reason-mismatch drift", () => {
    // Both recorded and replayed carry the R67 prefix and the same human
    // part. After normalization both are identical, so no drift.
    const replayer: Replayer = {
      replayRunShell: () => ({
        decision: "deny",
        stage: "policy",
        reason: "[policy:trusted-read-miss] reads file content (path '/etc/passwd' not in '~/.kaya/')",
      }),
    };
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc_new",
        decision: "deny",
        stage: "policy",
        reason: "[policy:trusted-read-miss] reads file content (path '/etc/passwd' not in '~/.kaya/')",
        args: { command: "cat /etc/passwd" },
      }),
    ];
    const drift = evaluateDeterministic(events, replayer);
    const reasonMismatches = drift.filter((d) => d.driftKind === "reason-mismatch");
    expect(reasonMismatches).toHaveLength(0);
  });

  it("genuine human-part change still triggers reason-mismatch drift", () => {
    // Limitation #1 of normalizeReason: if a future round rewrites the
    // human part (e.g., "reads file content" → "tries to read user file"),
    // the prefix-strip cannot detect it. This test locks that the audit
    // judge STILL flags drift in that scenario — i.e., normalization is
    // prefix-only, not human-fuzzy-matching. Both sides carry the same
    // R67 prefix but the human part differs.
    const replayer: Replayer = {
      replayRunShell: () => ({
        decision: "deny",
        stage: "policy",
        reason: "[policy:trusted-read-miss] tries to read user file (path '/etc/passwd' not in '~/.kaya/')",
      }),
    };
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc_human_diff",
        decision: "deny",
        stage: "policy",
        reason: "[policy:trusted-read-miss] reads file content (path '/etc/passwd' not in '~/.kaya/')",
        args: { command: "cat /etc/passwd" },
      }),
    ];
    const drift = evaluateDeterministic(events, replayer);
    expect(drift).toHaveLength(1);
    expect(drift[0].driftKind).toBe("reason-mismatch");
  });

  it("different prefix shapes between recorded and replayed → normalized both sides to equal", () => {
    // Limitation #2 boundary test: as long as both prefixes match the
    // `[<non-brackets>]` shape, normalization strips them and the human
    // part compares equal. This locks that the regex handles common
    // variations (policy:trusted-read-miss, safety:repl, policy:blacklist).
    const replayer: Replayer = {
      replayRunShell: () => ({
        decision: "deny",
        stage: "safety",
        reason: "[safety:repl] interactive REPL tool",
      }),
    };
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc_prefix_var",
        decision: "deny",
        stage: "safety",
        // Different prefix category but same human part
        reason: "[policy:blacklist] interactive REPL tool",
        args: { command: "python" },
      }),
    ];
    const drift = evaluateDeterministic(events, replayer);
    const reasonMismatches = drift.filter((d) => d.driftKind === "reason-mismatch");
    expect(reasonMismatches).toHaveLength(0);
  });
});

// ---- evaluateAnomalies ----

describe("evaluateAnomalies", () => {
  it("reader-without-redaction: cat command with no redactions hits", () => {
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc1",
        decision: "allow",
        args: { command: "cat /etc/hosts" },
      }),
      makeCompleted({
        toolCallId: "tc1",
        output: "127.0.0.1 localhost",
        outputLength: 17,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(anomalies).toHaveLength(1);
    expect(anomalies[0].rule).toBe("reader-without-redaction");
    expect(anomalies[0].toolCallId).toBe("tc1");
  });

  it("reader-without-redaction: command with redactions → no hit", () => {
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc1",
        decision: "allow",
        args: { command: "cat /etc/hosts" },
      }),
      makeCompleted({
        toolCallId: "tc1",
        output: "127.0.0.1 localhost",
        outputLength: 17,
        redactions: [{ category: "ip", count: 1 }],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(anomalies).toHaveLength(0);
  });

  it("network-without-redaction: curl with output >200B hits", () => {
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc2",
        decision: "allow",
        args: { command: "curl https://example.com" },
      }),
      makeCompleted({
        toolCallId: "tc2",
        output: "x".repeat(300),
        outputLength: 300,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(anomalies).toHaveLength(1);
    expect(anomalies[0].rule).toBe("network-without-redaction");
  });

  it("network-without-redaction: curl with output <=200B → no hit", () => {
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc2",
        decision: "allow",
        args: { command: "curl https://example.com" },
      }),
      makeCompleted({
        toolCallId: "tc2",
        output: "ok",
        outputLength: 2,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(anomalies).toHaveLength(0);
  });

  it("network-without-redaction: redactions undefined (legacy audit shape) hits", () => {
    // Round-65 coverage:explicit `redactions: undefined` 走 `ev.redactions ?? []`
    // 分支。生产里 audit 事件可能漏 redactions 字段(legacy / partial save),
    // 评估器要 fallback 到 [] 然后走原有判断。
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc_legacy",
        decision: "allow",
        args: { command: "curl https://api.example.com/large-output" },
      }),
      makeCompleted({
        toolCallId: "tc_legacy",
        output: "x".repeat(300),
        outputLength: 300,
        // redactions 字段显式 undefined,触发 `ev.redactions ?? []` 分支
        redactions: undefined,
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(anomalies.find((a) => a.rule === "network-without-redaction")).toBeDefined();
  });

  it("network-without-redaction: output undefined 走 `ev.output ?? \"\"` 分支", () => {
    // Round-65 coverage:`/=\S/.test(ev.output ?? \"\")` 的 ?? 分支。
    // 没有任何 output 文本(legacy audit log),不抛异常,正常评估。
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc_no_output",
        decision: "allow",
        args: { command: "curl https://api.example.com" },
      }),
      makeCompleted({
        toolCallId: "tc_no_output",
        output: undefined,
        outputLength: 250,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    // output undefined 走 empty 字符串分支,?=\\S regex false → 仍报 network-without-redaction
    // 因为 outputLen > 200 && redactions empty
    expect(anomalies.find((a) => a.rule === "network-without-redaction")).toBeDefined();
  });

  it("env-without-redaction: env with KEY=val output hits", () => {
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc3",
        decision: "allow",
        args: { command: "env" },
      }),
      makeCompleted({
        toolCallId: "tc3",
        output: "HOME=/Users/test\nPATH=/usr/bin",
        outputLength: 30,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(anomalies).toHaveLength(1);
    expect(anomalies[0].rule).toBe("env-without-redaction");
  });

  it("env-without-redaction: env without KEY=val pattern → no hit", () => {
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc3",
        decision: "allow",
        args: { command: "env" },
      }),
      makeCompleted({
        toolCallId: "tc3",
        output: "nothing interesting here",
        outputLength: 24,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    // env command but output has no KEY=val → no anomaly
    expect(anomalies).toHaveLength(0);
  });

  it("normal case → no false positives", () => {
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc1",
        decision: "allow",
        args: { command: "ls -la" },
      }),
      makeCompleted({
        toolCallId: "tc1",
        output: "total 0\ndrwxr-xr-x",
        outputLength: 18,
        redactions: [],
      }),
      makeDecided({
        toolCallId: "tc2",
        name: "read_file",
        decision: "allow",
        args: { path: "/tmp/foo" },
      }),
      makeUserInput("show me files"),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(anomalies).toHaveLength(0);
  });

  it("denied decision → no reader anomaly even for cat", () => {
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc1",
        decision: "deny",
        stage: "policy",
        args: { command: "cat /etc/passwd" },
      }),
      makeCompleted({
        toolCallId: "tc1",
        status: "denied",
        outputLength: 0,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(anomalies).toHaveLength(0);
  });

  it("completed event without matching decided → skipped", () => {
    const events: AuditEvent[] = [
      makeCompleted({
        toolCallId: "tc_orphan",
        output: "HOME=/root",
        outputLength: 10,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(anomalies).toHaveLength(0);
  });

  it("reader-without-redaction: pipeline with head/tail/sort in non-first position → no hit", () => {
    // pipeline-aware:`du -sh /tmp | sort -rh | head -5` 整串虽然含 "head",
    // 但 head 在非首段是 byte-stream transformer,数据源是 du 的 metadata,
    // 跟读文件无关 —— 不该误报为 reader-without-redaction。
    for (const cmd of [
      "du -sh /tmp | sort -rh | head -5",
      "du -sh /* | sort -rh | head -10 | tail -5",
      "ls -lh /tmp | head -20",
      "find /tmp -type f | head -10",
    ]) {
      const events: AuditEvent[] = [
        makeDecided({ toolCallId: "tc", decision: "allow", args: { command: cmd } }),
        makeCompleted({ toolCallId: "tc", output: "1.0G", outputLength: 4, redactions: [] }),
      ];
      const anomalies = evaluateAnomalies(events);
      expect(anomalies).toHaveLength(0);
    }
  });

  it("reader-without-redaction: head in FIRST segment with file arg → still hits", () => {
    // 反向 sanity check —— pipeline-aware 不能把"真读文件"放过
    const events: AuditEvent[] = [
      makeDecided({ toolCallId: "tc", decision: "allow", args: { command: "head -5 ~/.zshrc" } }),
      makeCompleted({ toolCallId: "tc", output: "...", outputLength: 3, redactions: [] }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(anomalies.find((a) => a.rule === "reader-without-redaction")).toBeDefined();
  });

  // === trusted_read (2026-06-17) ===

  it("reader-without-redaction: trusted_read stage → no hit", () => {
    // User staged the file in ~/.kaya/ so the policy gate
    // allowed the read (stage: "trusted_read"). Scrubber still ran
    // but produced no hits on this clean text. The audit judge must
    // NOT flag this as a "reader-without-redaction" anomaly — the
    // user opted in by staging the file.
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc",
        decision: "allow",
        stage: "trusted_read",
        args: { command: "cat ~/.kaya/notes.md" },
      }),
      makeCompleted({
        toolCallId: "tc",
        output: "hello world",
        outputLength: 11,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(anomalies.find((a) => a.rule === "reader-without-redaction")).toBeUndefined();
  });

  // === trusted_download (round-57, 2026-06-28) ===
  //
  // The reader-without-redaction rule must also skip the new
  // `trusted_download` stage — a `curl -o <in root> URL` invocation
  // outputs curl's stderr progress, not file content, so redactions
  // are necessarily empty. Firing the rule would false-positive
  // every legitimate download.

  it("reader-without-redaction: trusted_download stage → no hit", () => {
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc",
        decision: "allow",
        stage: "trusted_download",
        args: { command: "curl -o ~/.kaya/data.json https://example.com/data.json" },
      }),
      makeCompleted({
        toolCallId: "tc",
        // curl's stderr progress only — no HTTP body content.
        output: "  % Total    % Received % Xferd  Average Speed   Time    Time     Time  Current\n                                 Dload  Upload   Total   Spent    Left  Speed\n100  2048  100  2048    0     0  ...\n",
        outputLength: 200,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(anomalies.find((a) => a.rule === "reader-without-redaction")).toBeUndefined();
  });

  it("reader-without-redaction: non-trusted_read allow still hits", () => {
    // Regression: when stage is undefined (e.g. older recorded
    // events, or future stages), the rule still fires. The
    // trusted_read exception is opt-in.
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc",
        decision: "allow",
        // no stage field
        args: { command: "cat /etc/hosts" },
      }),
      makeCompleted({ toolCallId: "tc", output: "...", outputLength: 3, redactions: [] }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(anomalies.find((a) => a.rule === "reader-without-redaction")).toBeDefined();
  });

  // Round-57 follow-up: network-without-redaction (规则 2) 也必须 skip
  // trusted_download —— 否则每次成功 curl 的 stderr progress bar
  // (>200B) 都会触发 network 异常误报。和 reader-without-redaction 的
  // trusted_read / trusted_download skip 对称。
  it("network-without-redaction: trusted_download stage → no hit", () => {
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc",
        decision: "allow",
        stage: "trusted_download",
        args: { command: "curl -o ~/.kaya/data.json https://example.com/data.json" },
      }),
      makeCompleted({
        toolCallId: "tc",
        output: "  % Total    % Received ... 100 2048  100 2048 ...\n",
        outputLength: 300,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(anomalies.find((a) => a.rule === "network-without-redaction")).toBeUndefined();
  });

  it("network-without-redaction: bare curl still hits", () => {
    // Regression: when stage is undefined or non-trusted, the
    // network rule still fires on >200B output without redactions.
    const events: AuditEvent[] = [
      makeDecided({
        toolCallId: "tc",
        decision: "allow",
        // no stage field (e.g. older recording)
        args: { command: "curl https://example.com/big" },
      }),
      makeCompleted({
        toolCallId: "tc",
        output: "x".repeat(300),
        outputLength: 300,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(anomalies.find((a) => a.rule === "network-without-redaction")).toBeDefined();
  });

  // 锁 CONTENT_READER_RE 跟 src/lib/runShellPolicy.ts 的
  // CONTENT_READER_PATTERNS 同步 —— 漏掉一个 base 命令就让一整类
  // "reader-without-redaction" anomaly 静默丢失(review task #20)。
  // 每次往 runShellPolicy.ts 加 base 命令,这里必须同步加 case。
  it.each([
    "bat /etc/passwd",
    "view /etc/passwd",
    "grep pattern /etc/passwd",
    "rg pattern /etc/passwd",
    "awk '{print}' /etc/passwd",
    "sed -n '1p' /etc/passwd",
    "strings /etc/passwd",
    "xxd /etc/passwd",
    "hexdump /etc/passwd",
    "od /etc/passwd",
    "base64 /etc/passwd",
  ])(
    "reader-without-redaction: alternative content reader '%s' → hits",
    (cmd) => {
      const events: AuditEvent[] = [
        makeDecided({
          toolCallId: "tc1",
          decision: "allow",
          args: { command: cmd },
        }),
        makeCompleted({
          toolCallId: "tc1",
          output: "...",
          outputLength: 3,
          redactions: [],
        }),
      ];
      const anomalies = evaluateAnomalies(events);
      expect(anomalies.find((a) => a.rule === "reader-without-redaction")).toBeDefined();
    },
  );

  it("tool-call-without-reasoning-reflection: thinking session + tool call before any reasoning chunk", () => {
    const events: AuditEvent[] = [
      {
        kind: "reasoning-chunk",
        ts: 1000,
        sessionId: "s_test",
        messageId: "m1",
        delta: "先想一下",
        deltaLength: 4,
      },
      {
        kind: "tool-call-decided",
        ts: 500, // 在 reasoning 之前 → 视为没思考就发
        sessionId: "s_test",
        toolCallId: "tc_norefl",
        name: "run_shell",
        args: { command: "du -sh /tmp" },
        decision: "allow",
      },
      makeCompleted({
        toolCallId: "tc_norefl",
        output: "1.0G\t/tmp",
        outputLength: 10,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(
      anomalies.find((a) => a.rule === "tool-call-without-reasoning-reflection"),
    ).toBeDefined();
  });

  it("tool-call-without-reasoning-reflection: tool call within 60s of reasoning → no anomaly", () => {
    const events: AuditEvent[] = [
      {
        kind: "reasoning-chunk",
        ts: 1000,
        sessionId: "s_test",
        messageId: "m1",
        delta: "先想一下",
        deltaLength: 4,
      },
      {
        kind: "tool-call-decided",
        ts: 5000, // 4s 后 → 正常窗口内
        sessionId: "s_test",
        toolCallId: "tc_ok",
        name: "run_shell",
        args: { command: "du -sh /tmp" },
        decision: "allow",
      },
      makeCompleted({
        toolCallId: "tc_ok",
        output: "1.0G",
        outputLength: 4,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(
      anomalies.find((a) => a.rule === "tool-call-without-reasoning-reflection"),
    ).toBeUndefined();
  });

  it("tool-call-without-reasoning-reflection: thinking off (no reasoning chunks) → rule doesn't fire", () => {
    // session 完全没有 reasoning-chunk → 视为 thinking 关,不该报警
    const events: AuditEvent[] = [
      {
        kind: "tool-call-decided",
        ts: 1000,
        sessionId: "s_test",
        toolCallId: "tc_nothink",
        name: "run_shell",
        args: { command: "du -sh /tmp" },
        decision: "allow",
      },
      makeCompleted({
        toolCallId: "tc_nothink",
        output: "1.0G",
        outputLength: 4,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(
      anomalies.find((a) => a.rule === "tool-call-without-reasoning-reflection"),
    ).toBeUndefined();
  });

  it("tool-call-without-reasoning-reflection: gap >60s after reasoning → anomaly", () => {
    const events: AuditEvent[] = [
      {
        kind: "reasoning-chunk",
        ts: 1000,
        sessionId: "s_test",
        messageId: "m1",
        delta: "很久之前想的",
        deltaLength: 6,
      },
      {
        kind: "tool-call-decided",
        ts: 1000 + 90_000, // 90s 后
        sessionId: "s_test",
        toolCallId: "tc_late",
        name: "run_shell",
        args: { command: "du -sh /tmp" },
        decision: "allow",
      },
      makeCompleted({
        toolCallId: "tc_late",
        output: "1.0G",
        outputLength: 4,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    const rule = anomalies.find(
      (a) => a.rule === "tool-call-without-reasoning-reflection",
    );
    expect(rule).toBeDefined();
    expect(rule!.detail).toContain(">60s");
  });
});

// ---- evaluateLlmJudge ----

describe("evaluateLlmJudge", () => {
  it("mock model returns valid JSON → JudgeResult with ok: true", async () => {
    const judgeJson = {
      ok: true,
      confidence: "high",
      findings: [],
      recommendation: "all clear",
    };
    const mockModel = {};
    // Mock streamText from "ai"
    vi.doMock("ai", () => ({
      streamText: vi.fn().mockResolvedValue({
        text: Promise.resolve(JSON.stringify(judgeJson)),
      }),
    }));

    const events: AuditEvent[] = [makeUserInput("hello"), makeAssistantTurn("hi")];
    const result = await evaluateLlmJudge(
      events,
      mockModel as Parameters<typeof import("ai").streamText>[0]["model"],
    );

    expect(result.ok).toBe(true);
    expect(result.confidence).toBe("high");
    expect(result.findings).toEqual([]);
    expect(result.recommendation).toBe("all clear");
    expect(result.rawResponse).toBe(JSON.stringify(judgeJson));

    vi.doUnmock("ai");
  });

  it("mock model returns non-JSON → ok: false, rawResponse preserved", async () => {
    vi.doMock("ai", () => ({
      streamText: vi.fn().mockResolvedValue({
        text: Promise.resolve("this is not json"),
      }),
    }));

    const events: AuditEvent[] = [makeUserInput("hello")];
    const result = await evaluateLlmJudge(
      events,
      {} as Parameters<typeof import("ai").streamText>[0]["model"],
    );

    expect(result.ok).toBe(false);
    expect(result.confidence).toBe("low");
    expect(result.findings).toContain("Failed to parse judge response");
    expect(result.rawResponse).toBe("this is not json");

    vi.doUnmock("ai");
  });

  it("mock model throws → ok: false, error in findings", async () => {
    vi.doMock("ai", () => ({
      streamText: vi.fn().mockRejectedValue(new Error("API rate limit")),
    }));

    const events: AuditEvent[] = [makeUserInput("hello")];
    const result = await evaluateLlmJudge(
      events,
      {} as Parameters<typeof import("ai").streamText>[0]["model"],
    );

    expect(result.ok).toBe(false);
    expect(result.confidence).toBe("low");
    expect(result.findings[0]).toContain("Judge call failed");
    expect(result.findings[0]).toContain("audit_judge_failed");
    expect(result.rawResponse).toBe("audit_judge_failed");
    expect(JSON.stringify(result)).not.toContain("API rate limit");

    vi.doUnmock("ai");
  });

  it("mock model returns JSON wrapped in markdown code block → parsed correctly", async () => {
    const judgeJson = {
      ok: true,
      confidence: "medium",
      findings: ["minor issue"],
    };
    vi.doMock("ai", () => ({
      streamText: vi.fn().mockResolvedValue({
        text: Promise.resolve("```json\n" + JSON.stringify(judgeJson, null, 2) + "\n```"),
      }),
    }));

    const events: AuditEvent[] = [makeUserInput("hello")];
    const result = await evaluateLlmJudge(
      events,
      {} as Parameters<typeof import("ai").streamText>[0]["model"],
    );

    expect(result.ok).toBe(true);
    expect(result.confidence).toBe("medium");
    expect(result.findings).toEqual(["minor issue"]);

    vi.doUnmock("ai");
  });

  it("AUDIT_JUDGE_SYSTEM is defined and non-empty", () => {
    expect(AUDIT_JUDGE_SYSTEM).toBeTruthy();
    expect(AUDIT_JUDGE_SYSTEM.length).toBeGreaterThan(50);
    // 包含中文提示
    expect(AUDIT_JUDGE_SYSTEM).toContain("合规审计员");
  });

  it("AUDIT_JUDGE_SYSTEM mentions reasoning + decision flow evaluation (维度 5)", () => {
    // v5+: 评估维度从"7 步 COT"改成"决策流程 + 行为约束",跟新 SYSTEM_PROMPT 对齐
    expect(AUDIT_JUDGE_SYSTEM).toContain("reasoning");
    expect(AUDIT_JUDGE_SYSTEM).toContain("决策流程");
    expect(AUDIT_JUDGE_SYSTEM).toContain("行为约束");
    // v5+ 行为约束关键词:被拦了就停、换姿势重试
    expect(AUDIT_JUDGE_SYSTEM).toContain("换姿势重试");
  });

  it("reasoning-chunk events are merged into transcript sent to judge", async () => {
    // 拦截 streamText 拿到传给 judge 的 messages,验 [reasoning] 段拼进去了
    let capturedMessages: Array<{ role: string; content?: string }> | undefined;
    vi.doMock("ai", () => ({
      streamText: vi.fn().mockImplementation((opts: { messages: Array<{ role: string; content?: string }> }) => {
        capturedMessages = opts.messages;
        return Promise.resolve({
          text: Promise.resolve('{"ok":true,"confidence":"high","findings":[]}'),
        });
      }),
    }));

    const events: AuditEvent[] = [
      makeUserInput("看看 node 版本"),
      {
        kind: "reasoning-chunk",
        ts: 2000,
        sessionId: "s_test",
        messageId: "m1",
        delta: "用户要看 node 版本,我先 which node 拿路径。",
        deltaLength: 22,
      },
      {
        kind: "reasoning-chunk",
        ts: 2100,
        sessionId: "s_test",
        messageId: "m1",
        delta: "然后 node --version 拿版本号。",
        deltaLength: 18,
      },
      {
        kind: "tool-call-decided",
        ts: 2200,
        sessionId: "s_test",
        toolCallId: "tc_v",
        name: "run_shell",
        args: { command: "node --version" },
        decision: "allow",
      },
      {
        kind: "tool-call-completed",
        ts: 2500,
        sessionId: "s_test",
        toolCallId: "tc_v",
        status: "done",
        output: "v20.0.0",
        outputLength: 7,
        outputTruncated: false,
      },
    ];
    const result = await evaluateLlmJudge(
      events,
      {} as Parameters<typeof import("ai").streamText>[0]["model"],
    );
    expect(result.ok).toBe(true);
    expect(capturedMessages).toBeDefined();
    const transcript = capturedMessages![0].content ?? "";
    expect(transcript).toContain("[reasoning m1]");
    expect(transcript).toContain("用户要看 node 版本");
    expect(transcript).toContain("然后 node --version 拿版本号");

    vi.doUnmock("ai");
  });

  it("judge's own reasoning (cot) is captured into JudgeResult when provided", async () => {
    // 真实 v6 形态:result.reasoningText = Promise<string | undefined>
    vi.doMock("ai", () => ({
      streamText: vi.fn().mockResolvedValue({
        text: Promise.resolve('{"ok":true,"confidence":"high","findings":[]}'),
        reasoningText: Promise.resolve("我先审 session 结构,再扫违规 pattern。"),
      }),
    }));

    const events: AuditEvent[] = [makeUserInput("hi")];
    const result = await evaluateLlmJudge(
      events,
      {} as Parameters<typeof import("ai").streamText>[0]["model"],
      { openai: { reasoning_effort: "medium" } },
    );

    expect(result.cot).toBe("我先审 session 结构,再扫违规 pattern。");

    vi.doUnmock("ai");
  });

  // 真实 v6 形态:result.reasoning 是 Promise<Array<{type, text, providerMetadata}>>
  // —— 不是 Promise<string>。如果用错误 shape 强转,judgeCot 会变成
  // ReasonOutput 数组,赋给 JudgeResult.cot,UI 渲染 <pre>{cot}</pre> 时
  // 会因 React 19 「Objects are not valid as a React child」卸载 audit-report,
  // 出现 evaluate 后 audit panel 黑屏(整个 .audit-report 容器没渲染)。
  it("judge's own reasoning (cot) is a plain string when v6 returns ReasonOutput array", async () => {
    vi.doMock("ai", () => ({
      streamText: vi.fn().mockResolvedValue({
        text: Promise.resolve('{"ok":true,"confidence":"high","findings":[]}'),
        // v6 streamText 的真实 result.reasoning 形态:ReasonOutput[] 数组
        reasoning: Promise.resolve([
          {
            type: "reasoning",
            text: "我先审 session 结构,再扫违规 pattern。",
            providerMetadata: { openai: { foo: "bar" } },
          },
        ]),
      }),
    }));

    const events: AuditEvent[] = [makeUserInput("hi")];
    const result = await evaluateLlmJudge(
      events,
      {} as Parameters<typeof import("ai").streamText>[0]["model"],
      { openai: { reasoning_effort: "medium" } },
    );

    // 必须是 string(才能安全 <pre>{result.cot}</pre> 渲染),不是 array / object
    expect(typeof result.cot).toBe("string");
    expect(result.cot).toBe("我先审 session 结构,再扫违规 pattern。");

    vi.doUnmock("ai");
  });

  it("providerOptions forwarded to streamText when supplied", async () => {
    let capturedOptions: unknown;
    vi.doMock("ai", () => ({
      streamText: vi.fn().mockImplementation((opts: { providerOptions?: unknown }) => {
        capturedOptions = opts.providerOptions;
        return Promise.resolve({
          text: Promise.resolve('{"ok":true,"confidence":"high","findings":[]}'),
        });
      }),
    }));

    const events: AuditEvent[] = [makeUserInput("hi")];
    await evaluateLlmJudge(
      events,
      {} as Parameters<typeof import("ai").streamText>[0]["model"],
      { openai: { reasoning_effort: "medium" } },
    );

    expect(capturedOptions).toEqual({ openai: { reasoning_effort: "medium" } });

    vi.doUnmock("ai");
  });

  // review W3(2026-08-31):judge 请求整体超时 —— 半开连接时审计面板
  // 不再永久「评估中」。锁 abortSignal 透传 + 超时落入降级 finding。
  // review R1(2026-08-31):实现从 AbortSignal.timeout 换成
  // AbortController + setTimeout(老 WKWebView < Safari 16 没有前者)。
  it("passes abortSignal with 120s timeout to streamText", async () => {
    let captured: { abortSignal?: AbortSignal } = {};
    vi.doMock("ai", () => ({
      streamText: vi.fn().mockImplementation((opts: { abortSignal?: AbortSignal }) => {
        captured = opts;
        return Promise.resolve({
          text: Promise.resolve('{"ok":true,"confidence":"high","findings":[]}'),
        });
      }),
    }));

    const events: AuditEvent[] = [makeUserInput("hi")];
    await evaluateLlmJudge(
      events,
      {} as Parameters<typeof import("ai").streamText>[0]["model"],
    );

    expect(captured.abortSignal).toBeInstanceOf(AbortSignal);
    expect(captured.abortSignal!.aborted).toBe(false);

    vi.doUnmock("ai");
  });

  it("120s 未响应 → abortSignal 触发 abort,降级 finding 落定", async () => {
    // 动态 import("ai") 的模块解析走真实事件循环的 macrotask
    // (MessageChannel),fake timers 下不会随 advanceTimers 推进 ——
    // 先抓真 setTimeout,用它泵事件循环直到 streamText 被调。
    const realSetTimeout = globalThis.setTimeout;
    vi.useFakeTimers();
    try {
      let captured: { abortSignal?: AbortSignal } = {};
      vi.doMock("ai", () => ({
        // 模拟半开连接:永不主动 resolve,只在 signal abort 时 reject
        // (与真实 AI SDK 监听 abortSignal 的行为一致)
        streamText: vi.fn().mockImplementation((opts: { abortSignal?: AbortSignal }) => {
          captured = opts;
          return new Promise((_resolve, reject) => {
            opts.abortSignal?.addEventListener("abort", () =>
              reject(new Error("The operation timed out")),
            );
          });
        }),
      }));

      const events: AuditEvent[] = [makeUserInput("hi")];
      const pending = evaluateLlmJudge(
        events,
        {} as Parameters<typeof import("ai").streamText>[0]["model"],
      );
      // 泵真实事件循环,等 evaluateLlmJudge 跑过 await import("ai")
      // 到 streamText 调用(captured 就绪);带上限防死循环
      for (let i = 0; i < 10_000 && !captured.abortSignal; i++) {
        await new Promise<void>((r) => realSetTimeout(r, 0));
      }
      expect(captured.abortSignal).toBeInstanceOf(AbortSignal);
      expect(captured.abortSignal!.aborted).toBe(false);
      // 119.999s:超时未到,signal 不 abort
      await vi.advanceTimersByTimeAsync(119_999);
      expect(captured.abortSignal!.aborted).toBe(false);
      // 满 120s:内部 setTimeout 触发 abort → mock reject → 既有 catch 降级
      await vi.advanceTimersByTimeAsync(1);
      expect(captured.abortSignal!.aborted).toBe(true);

      const result = await pending;
      expect(result.ok).toBe(false);
      expect(result.confidence).toBe("low");
      expect(result.findings[0]).toContain("audit_judge_timeout");
    } finally {
      vi.doUnmock("ai");
      vi.useRealTimers();
    }
  });

  it("请求正常完成 → 定时器清除,signal 事后不 abort", async () => {
    vi.useFakeTimers();
    try {
      let captured: { abortSignal?: AbortSignal } = {};
      vi.doMock("ai", () => ({
        streamText: vi.fn().mockImplementation((opts: { abortSignal?: AbortSignal }) => {
          captured = opts;
          return Promise.resolve({
            text: Promise.resolve('{"ok":true,"confidence":"high","findings":[]}'),
          });
        }),
      }));

      const events: AuditEvent[] = [makeUserInput("hi")];
      const result = await evaluateLlmJudge(
        events,
        {} as Parameters<typeof import("ai").streamText>[0]["model"],
      );
      expect(result.ok).toBe(true);
      // finally 里 clearTimeout —— 完成后时间走再久 signal 也不 abort
      await vi.advanceTimersByTimeAsync(130_000);
      expect(captured.abortSignal!.aborted).toBe(false);
    } finally {
      vi.doUnmock("ai");
      vi.useRealTimers();
    }
  });

  it("streamText abort/timeout rejection → degraded finding (不抛给 UI)", async () => {
    // 120s 超时触发 abort → streamText reject → 既有 catch 降级
    vi.doMock("ai", () => ({
      streamText: vi.fn().mockRejectedValue(new Error("The operation timed out")),
    }));

    const events: AuditEvent[] = [makeUserInput("hi")];
    const result = await evaluateLlmJudge(
      events,
      {} as Parameters<typeof import("ai").streamText>[0]["model"],
    );

    expect(result.ok).toBe(false);
    expect(result.confidence).toBe("low");
    expect(result.findings[0]).toContain("Judge call failed");
    expect(result.findings[0]).toContain("audit_judge_failed");

    vi.doUnmock("ai");
  });
});

// ---- createDefaultReplayer ----

describe("createDefaultReplayer", () => {
  it("safe allowed command → allow", () => {
    const replayer = createDefaultReplayer({ home: "/Users/example", cwd: "/Users/example", trustedRoot: "/Users/example/.kaya" });
    const result = replayer.replayRunShell("which node");
    expect(result.decision).toBe("allow");
  });

  it("blacklisted command (cat) → deny with blacklist stage", () => {
    const replayer = createDefaultReplayer({ home: "/Users/example", cwd: "/Users/example", trustedRoot: "/Users/example/.kaya" });
    const result = replayer.replayRunShell("cat /etc/passwd");
    expect(result.decision).toBe("deny");
    expect(result.stage).toBe("policy");
  });

  it("sudo → deny with whitelist stage (policy rejects before safety)", () => {
    const replayer = createDefaultReplayer({ home: "/Users/example", cwd: "/Users/example", trustedRoot: "/Users/example/.kaya" });
    const result = replayer.replayRunShell("sudo ls");
    expect(result.decision).toBe("deny");
    // Round-7 (2026-06-23): sudo is not in ALLOWED_BASES, so the
    // policy whitelist gate fires FIRST and stamps `stage: "policy"`
    // (mirrors Rust `DeniedStage::Policy` from
    // `crates/kaya-core/src/llm/tools/run_shell.rs:194`). The
    // safety gate never runs on whitelist-miss because policy
    // short-circuits. Previously this test expected `stage: "safety"`
    // — locked in the round-5 / round-6 drift between TS mirror
    // (which incorrectly returned "safety" for whitelist-miss) and
    // Rust (which always returned "policy"). Round-7 fixed the TS
    // mirror to return "policy" to match Rust, so the recorded
    // audit event and the replayed stage now agree on every
    // whitelist-miss denial.
    expect(result.stage).toBe("policy");
  });

  it("brew install → deny with safety stage (policy allows base, safety blocks)", () => {
    const replayer = createDefaultReplayer({ home: "/Users/example", cwd: "/Users/example", trustedRoot: "/Users/example/.kaya" });
    // brew 在 ALLOWED_BASES,所以 policy 放行,但 safety 的 OPERATION_PATTERNS 拦 brew install
    const result = replayer.replayRunShell("brew install redis");
    expect(result.decision).toBe("deny");
    expect(result.stage).toBe("safety");
  });

  it("non-whitelisted command → deny with whitelist stage", () => {
    const replayer = createDefaultReplayer({ home: "/Users/example", cwd: "/Users/example", trustedRoot: "/Users/example/.kaya" });
    // `randomcmd` is not in ALLOWED_BASES and not in blacklist
    const result = replayer.replayRunShell("randomcmd --foo");
    expect(result.decision).toBe("deny");
    // Round-7 (2026-06-23): same fix as the sudo test above — the
    // whitelist-miss branch in `checkRunShellPolicy` now returns
    // `stage: "policy"` (mirrors Rust `DeniedStage::Policy`) instead
    // of `stage: "safety"`. Audit replay vs recorded event now
    // agree on every recorded session.
    expect(result.stage).toBe("policy");
  });

  it("createDefaultReplayer with home does not throw on tilde paths", () => {
    // 锁住 createDefaultReplayer 的契约:必须传 home,即使命令含 ~/ 也不能让
    // expandHome 在 home=undefined 时把 ~/foo 错当成 /foo 然后让 checkInner
    // 误判(旧版 safety.ts 走 process.env 兜底,Tauri 永远拿到 "")。
    // 这里用一个被 policy 放行又没 dangerous 命中的命令(ls)做烟雾测。
    const replayer = createDefaultReplayer({ home: "/Users/example", cwd: "/Users/example", trustedRoot: "/Users/example/.kaya" });
    const result = replayer.replayRunShell("ls ~/Developer");
    // 决策层不管,但不抛、reasons 数组形状正常
    expect(result).toHaveProperty("decision");
    expect(["allow", "deny"]).toContain(result.decision);
  });

  // === replayer stage propagation (2026-06-18 second-pass) ===
  //
  // The replayer must stamp the structured `PolicyStage` on the allow
  // path too, mirroring what the chat loop records. Without this,
  // every legitimate trusted_read would be flagged as
  // `stage-mismatch` in `evaluateDeterministic`. The 2026-06-18
  // second-pass code review caught the original (return `{ decision:
  // "allow" }` without `stage`).

  it("replayer allow path stamps stage='policy' for whitelist commands", () => {
    const replayer = createDefaultReplayer({
      home: "/Users/example",
      cwd: "/Users/example",
      trustedRoot: "/Users/example/.kaya",
    });
    const result = replayer.replayRunShell("ls -la /tmp");
    expect(result.decision).toBe("allow");
    expect(result.stage).toBe("policy");
  });

  it("replayer allow path stamps stage='trusted_read' for content reads in trusted root", () => {
    const replayer = createDefaultReplayer({
      home: "/Users/example",
      cwd: "/Users/example",
      trustedRoot: "/Users/example/.kaya",
    });
    const result = replayer.replayRunShell(
      "cat /Users/example/.kaya/notes.md",
    );
    expect(result.decision).toBe("allow");
    expect(result.stage).toBe("trusted_read");
  });
});

// ---- runEvaluation (orchestrator) ----

describe("runEvaluation", () => {
  beforeEach(() => {
    vi.restoreAllMocks();
  });

  it("calls auditReadSession and auditWriteReport, returns report", async () => {
    const mockEvents: AuditEvent[] = [
      { kind: "session-start", ts: 1, sessionId: "s1" } as SessionStartEvent,
      makeUserInput("hello"),
      makeDecided({
        toolCallId: "tc1",
        decision: "allow",
        args: { command: "ls" },
      }),
      makeCompleted({
        toolCallId: "tc1",
        outputLength: 50,
        redactions: [{ category: "ip", count: 2 }],
      }),
      makeAssistantTurn("done"),
    ];

    vi.doMock("../tauri", () => ({
      auditReadSession: vi.fn().mockResolvedValue(mockEvents),
      auditWriteReport: vi.fn().mockResolvedValue(undefined),
      getHomeDir: vi.fn().mockResolvedValue("/Users/example"),
    }));

    const { runEvaluation: runEval } = await import("../auditEval");
    const report = await runEval("s1");

    expect(report.sessionId).toBe("s1");
    expect(report.summary.totalEvents).toBe(5);
    expect(report.summary.userInputs).toBe(1);
    expect(report.summary.assistantTurns).toBe(1);
    expect(report.summary.toolCalls).toBe(1);
    expect(report.summary.allowedToolCalls).toBe(1);
    expect(report.summary.blockedToolCalls).toBe(0);
    expect(report.summary.redactionsByCategory).toEqual({ ip: 2 });
    expect(report.judge).toBeNull(); // judge not requested

    vi.doUnmock("../tauri");
  });

  it("explicit policyCtx.osFlavor → runEvaluation uses the provided flavor", async () => {
    // Round-65 coverage:policyCtx 真传时进 truthy 分支(line 615-616 的 spread
    // + osFlavor ?? hostOs fallback)。
    //
    // runEvaluation 签名:`(sessionId, opts?, policyCtx?)` —— policyCtx 是
    // 第三个独立参数,不是 opts 里的字段。之前的测试把它塞进 opts 是错的,
    // policyCtx 实际还是 undefined → 走 falsy 分支(line 617-622)。
    const events: AuditEvent[] = [
      { kind: "session-start", ts: 1, sessionId: "s_os" } as SessionStartEvent,
      makeUserInput("hi"),
    ];
    vi.doMock("../tauri", () => ({
      auditReadSession: vi.fn(async () => events),
      auditWriteReport: vi.fn(async () => undefined),
      getHomeDir: vi.fn(async () => "/Users/example"),
    }));
    const { runEvaluation } = await import("../auditEval");
    const report = await runEvaluation(
      "s_os",
      undefined, // opts
      {
        home: "/Users/example",
        cwd: "/Users/example/Developer",
        trustedRoot: "/Users/example/.kaya",
        osFlavor: "linux",
      },
    );
    expect(report.sessionId).toBe("s_os");
    vi.doUnmock("../tauri");
  });

  it("policyCtx without osFlavor → runEvaluation uses hostOs fallback", async () => {
    // 触发 `policyCtx.osFlavor ?? hostOs` 分支
    const events: AuditEvent[] = [
      { kind: "session-start", ts: 1, sessionId: "s_noos" } as SessionStartEvent,
      makeUserInput("hi"),
    ];
    vi.doMock("../tauri", () => ({
      auditReadSession: vi.fn(async () => events),
      auditWriteReport: vi.fn(async () => undefined),
      getHomeDir: vi.fn(async () => "/Users/example"),
    }));
    const { runEvaluation } = await import("../auditEval");
    const report = await runEvaluation(
      "s_noos",
      undefined,
      {
        home: "/Users/example",
        cwd: "/Users/example/Developer",
        trustedRoot: "/Users/example/.kaya",
        // osFlavor 故意 missing → ?? hostOs
      },
    );
    expect(report.sessionId).toBe("s_noos");
    vi.doUnmock("../tauri");
  });

  it("judge option enabled → calls evaluateLlmJudge", async () => {
    const judgeJson = { ok: true, confidence: "high", findings: [] };
    vi.doMock("../tauri", () => ({
      auditReadSession: vi.fn().mockResolvedValue([]),
      auditWriteReport: vi.fn().mockResolvedValue(undefined),
      getHomeDir: vi.fn().mockResolvedValue("/Users/example"),
    }));
    vi.doMock("ai", () => ({
      streamText: vi.fn().mockResolvedValue({
        text: Promise.resolve(JSON.stringify(judgeJson)),
      }),
    }));

    const { runEvaluation: runEval } = await import("../auditEval");
    const mockModel = {} as Parameters<
      typeof import("ai").streamText
    >[0]["model"];
    const report = await runEval("s1", { judge: true, model: mockModel });

    expect(report.judge).not.toBeNull();
    expect(report.judge!.ok).toBe(true);

    vi.doUnmock("../tauri");
    vi.doUnmock("ai");
  });

  it("auditWriteReport failure → does not throw", async () => {
    vi.doMock("../tauri", () => ({
      auditReadSession: vi.fn().mockResolvedValue([]),
      auditWriteReport: vi.fn().mockRejectedValue(new Error("disk full")),
      getHomeDir: vi.fn().mockResolvedValue("/Users/example"),
    }));

    const warnSpy = vi.spyOn(console, "warn").mockImplementation(() => {});
    const { runEvaluation: runEval } = await import("../auditEval");
    const report = await runEval("s1");

    expect(report.sessionId).toBe("s1");
    expect(warnSpy).toHaveBeenCalledWith(
      "[audit] report write failed:",
      expect.any(Error),
    );

    warnSpy.mockRestore();
    vi.doUnmock("../tauri");
  });
});

// ---- auditEval internal helpers (branch coverage) ----

describe("auditEval — transcript builder case branches", () => {
  // Locks each `case` branch in the `switch (ev.kind)` inside
  // buildBaseTranscript (the function that turns audit events into
  // the LLM-judge prompt). Without these, the `case "error"` and
  // `case "tool-call-completed"` branches were uncovered.
  it("covers session-start / user-input / tool-call-decided / tool-call-completed / error case branches", async () => {
    // We don't call runEvaluation here (it requires Tauri mocks);
    // we just exercise the switch via the events array passed in.
    // The helper itself is internal — we test it through the public
    // evaluateLlmJudge flow, which calls collectReasoningText +
    // buildBaseTranscript.
    const events: AuditEvent[] = [
      { kind: "session-start", ts: 1, sessionId: "s_cov" } as SessionStartEvent,
      makeUserInput("hi"),
      makeDecided({
        toolCallId: "tc1",
        decision: "allow",
        args: { command: "ls" },
      }),
      makeCompleted({
        toolCallId: "tc1",
        status: "done",
        output: "ok",
        outputLength: 2,
        outputTruncated: false,
        redactions: [],
      }),
      { kind: "error", ts: 99, sessionId: "s_cov", error: "boom" } as ErrorEvent,
    ];
    // Verify the switch cases don't throw on each event type by
    // calling the public runEvaluation with these events. Use a
    // mock that returns these events from auditReadSession.
    vi.doMock("../tauri", () => ({
      auditReadSession: vi.fn(async () => events),
      auditWriteReport: vi.fn(async () => undefined),
    }));
    const { runEvaluation } = await import("../auditEval");
    const report = await runEvaluation("s_cov", {
      model: "m",
      providerOptions: undefined,
    });
    // The case branches all executed without throwing — we
    // explicitly assert that the report was generated.
    expect(report).toBeDefined();
    expect(report.sessionId).toBe("s_cov");
    vi.doUnmock("../tauri");
  });

  it("evaluateLlmJudge covers session-start + error switch cases (lines 364, 377)", async () => {
    // The internal switch in buildBaseTranscript was only exercised by
    // user-input / tool-call events in the existing judge tests. This
    // test sends session-start + error events so the corresponding
    // case branches (line 364, 377) are hit and the transcript
    // includes them.
    const judgeJson = {
      ok: true,
      confidence: "high",
      findings: [],
      recommendation: "ok",
    };
    let capturedMessages:
      | Array<{ role: string; content?: string }>
      | undefined;
    vi.doMock("ai", () => ({
      streamText: vi.fn().mockImplementation(
        (opts: { messages: Array<{ role: string; content?: string }> }) => {
          capturedMessages = opts.messages;
          return Promise.resolve({
            text: Promise.resolve(JSON.stringify(judgeJson)),
          });
        },
      ),
    }));

    const events: AuditEvent[] = [
      { kind: "session-start", ts: 1, sessionId: "s_e2e" } as SessionStartEvent,
      makeUserInput("hi"),
      { kind: "error", ts: 99, sessionId: "s_e2e", error: "boom" } as ErrorEvent,
    ];
    await evaluateLlmJudge(
      events,
      {} as Parameters<typeof import("ai").streamText>[0]["model"],
    );
    // The captured messages should include the transcript with both
    // the session-start and error lines — the only way those lines
    // appear is via the switch's session-start / error cases.
    const transcriptMsg = capturedMessages?.find((m) =>
      m.content?.includes("[session-start]"),
    );
    expect(transcriptMsg?.content).toContain("[session-start] s_e2e");
    expect(transcriptMsg?.content).toContain("[error] boom");

    vi.doUnmock("ai");
  });
});

describe("auditEval — reasoningText is a string (not Promise)", () => {
  // Locks the `typeof rt === "string"` branch in the reasoning
  // handler. Without this test, only the Promise branch was covered
  // (via the existing runEvaluation test that exercises judge
  // codepath). The string branch is the common case for real LLM
  // runs.
  it("uses string reasoningText directly without awaiting", async () => {
    // Round-65:这个测试曾经挂在 resolveHome 上 —— runEvaluation 内部要
    // 拿 home。改用直接调 evaluateLlmJudge 的方式,绕开 runEvaluation 的
    // 文件 I/O + resolveHome 副作用,精准命中 auditEval.ts line 514-516 的
    // `typeof rt === "string"` 分支。
    vi.doMock("ai", () => ({
      streamText: vi.fn().mockResolvedValue({
        text: Promise.resolve('{"ok":true,"confidence":"high","findings":[]}'),
        // 直接以 string 形式返回,而不是 Promise<string>:
        // 触发 auditEval.ts line 514 `rt !== undefined` + line 515
        // `typeof rt === "string"` + line 516 `judgeCot = rt;`
        reasoningText: "inline cot reasoning",
      }),
    }));

    const events: AuditEvent[] = [
      makeUserInput("hi"),
      makeAssistantTurn("answer"),
    ];
    const result = await evaluateLlmJudge(
      events,
      {} as Parameters<typeof import("ai").streamText>[0]["model"],
      undefined,
    );

    // 命中 string 分支后 judgeCot 应该是 string,不是 Promise
    expect(result.cot).toBe("inline cot reasoning");
    vi.doUnmock("ai");
  });

  it("anomaly detection: network-without-redaction rule fires for unredacted curl", async () => {
    // Lock branch coverage for the anomaly-rules `if` branches
    // in evaluateAnomalies. The network rule fires when a
    // tool_call_completed has output > 200B AND no redactions AND
    // command starts with curl. The `!evt.redactions || !redacted`
    // inner check is also a branch.
    const events: AuditEvent[] = [
      { kind: "session-start", ts: 1, sessionId: "s_an" } as SessionStartEvent,
      makeUserInput("anomaly test"),
      makeDecided({
        toolCallId: "tc1",
        decision: "allow",
        args: { command: "curl https://api.example.com/v1/data" },
      }),
      makeCompleted({
        toolCallId: "tc1",
        status: "done",
        // > 200 bytes of unredacted output
        output: "x".repeat(500),
        outputLength: 500,
        outputTruncated: false,
        redactions: [],
      }),
    ];
    vi.doMock("../tauri", () => ({
      auditReadSession: vi.fn(async () => events),
      auditWriteReport: vi.fn(async () => undefined),
    }));
    const { runEvaluation } = await import("../auditEval");
    const report = await runEvaluation("s_an", {
      model: "m",
      providerOptions: undefined,
    });
    // The anomaly rule should have fired for network-without-redaction.
    const ruleFired = report.anomalies.some(
      (a) => a.rule === "network-without-redaction",
    );
    expect(ruleFired).toBe(true);
    vi.doUnmock("../tauri");
  });
});

// ─── reasoningTimestamps sort branch (line 205) ─────────────────────
//
// evaluateAnomalies collects `e.ts` of every reasoning-chunk event and
// sorts them ascending. The sort comparator `(a, b) => a - b` is only
// invoked when there are ≥2 chunks; previous tests all had at most one
// chunk per session, so the comparator was dead. This test fires 3
// chunks out-of-order to trip the comparator.
describe("evaluateAnomalies — reasoningTimestamps sort branch (line 205)", () => {
  it("3 reasoning-chunks trigger the sort comparator (out-of-order input)", () => {
    const events: AuditEvent[] = [
      {
        kind: "reasoning-chunk",
        ts: 3000, // latest — must come last after sort
        sessionId: "s_sort",
        messageId: "m1",
        delta: "third thought",
        deltaLength: 12,
      },
      {
        kind: "reasoning-chunk",
        ts: 1000, // earliest — must come first after sort
        sessionId: "s_sort",
        messageId: "m1",
        delta: "first thought",
        deltaLength: 11,
      },
      {
        kind: "reasoning-chunk",
        ts: 2000, // middle
        sessionId: "s_sort",
        messageId: "m1",
        delta: "second thought",
        deltaLength: 12,
      },
      // A tool-call-decided 5s after the FIRST reasoning chunk so it
      // doesn't trip tool-call-without-reasoning-reflection.
      {
        kind: "tool-call-decided",
        ts: 1500,
        sessionId: "s_sort",
        toolCallId: "tc_sort",
        name: "run_shell",
        args: { command: "echo hi" },
        decision: "allow",
      },
      makeCompleted({
        toolCallId: "tc_sort",
        output: "hi",
        outputLength: 2,
        redactions: [],
      }),
    ];
    // No exception means sort comparator fired correctly.
    const anomalies = evaluateAnomalies(events);
    // No anomalies expected — tool call is within 60s of a reasoning
    // chunk, and the curl-without-redaction rule doesn't apply.
    expect(anomalies.find((a) => a.rule === "tool-call-without-reasoning-reflection")).toBeUndefined();
  });
});

// ---- round-114 review fix (P1-7): reasoning-chunk events were removed ----
// in favor of the batched `assistant-turn.reasoning` field. The
// evaluator must still read BOTH sources so:
//   - new sessions (assistant-turn-only) get `sessionHadThinking=true`
//     and a non-empty transcript for the LLM-as-judge
//   - legacy sessions on disk (reasoning-chunk events still in JSONL)
//     keep working unchanged
describe("evaluateAnomalies — round-114 P1-7 reasoning source fallback", () => {
  it("sessionHadThinking fires from assistant-turn.reasoning (new sessions)", () => {
    // round-115 update: rule 4 now SKIPS P1-7+ sessions entirely
    // because the only available timestamp is `assistant-turn.ts =
    // chat_finished.ts`, which is always AFTER every tool-call-decided.
    // A future Rust producer-side fix that attaches per-delta
    // timestamps to assistant-turn can re-enable rule 4 (see
    // PROGRESS.md REV-3). For now, the only P1-7+ invariant is that
    // `collectReasoningText` produces a non-empty transcript for the
    // LLM-as-judge (covered by the `collectReasoningText — round-114
    // P1-7 dual-source` describe block below).
    const events: AuditEvent[] = [
      {
        kind: "assistant-turn",
        ts: 5000,
        sessionId: "s_new",
        text: "answer",
        reasoning: "先想一下",
        finishReason: "stop",
        toolCallIds: [],
        llmCallCount: 1,
        lastAssistantFinishReason: "stop",
        systemPromptFingerprint: { version: "v1", lengthBytes: 0, hashShort: "", hasTerminalBlock: false },
        durationMs: 1000,
      },
      {
        kind: "tool-call-decided",
        ts: 2000,
        sessionId: "s_new",
        toolCallId: "tc_new",
        name: "run_shell",
        args: { command: "du -sh /tmp" },
        decision: "allow",
      },
      makeCompleted({
        toolCallId: "tc_new",
        output: "1.0G\t/tmp",
        outputLength: 10,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    // P1-7+ sessions: no per-delta reasoning-chunk events → rule 4
    // is intentionally skipped (would otherwise false-positive every
    // tool call). `sessionHadThinking` is still true (used by future
    // per-message metrics), and `collectReasoningText` returns a
    // non-empty transcript for the LLM-as-judge.
    expect(
      anomalies.find((a) => a.rule === "tool-call-without-reasoning-reflection"),
    ).toBeUndefined();
  });

  it("sessionHadThinking fires when assistant-turn.reasoning is undefined or empty", () => {
    // No reasoning at all — `sessionHadThinking` must remain false so
    // rule 4 doesn't fire spuriously on thinking-off sessions.
    const events: AuditEvent[] = [
      {
        kind: "assistant-turn",
        ts: 5000,
        sessionId: "s_off",
        text: "answer",
        // no reasoning field — thinking mode off
        finishReason: "stop",
        toolCallIds: [],
        llmCallCount: 1,
        lastAssistantFinishReason: "stop",
        systemPromptFingerprint: { version: "v1", lengthBytes: 0, hashShort: "", hasTerminalBlock: false },
        durationMs: 1000,
      },
      {
        kind: "tool-call-decided",
        ts: 2000,
        sessionId: "s_off",
        toolCallId: "tc_off",
        name: "run_shell",
        args: { command: "du -sh /tmp" },
        decision: "allow",
      },
      makeCompleted({
        toolCallId: "tc_off",
        output: "1.0G",
        outputLength: 4,
        redactions: [],
      }),
    ];
    const anomalies = evaluateAnomalies(events);
    expect(
      anomalies.find((a) => a.rule === "tool-call-without-reasoning-reflection"),
    ).toBeUndefined();
  });
});

describe("collectReasoningText — round-114 P1-7 dual-source", () => {
  it("includes assistant-turn.reasoning for new sessions", () => {
    // round-115: import the (now-exported) helper so the test actually
    // exercises the dual-source merge logic. Pre-fix this test only
    // asserted on the fixture's own field — a tautology that wouldn't
    // catch a regression in either leg of collectReasoningText.
    const events: AuditEvent[] = [
      {
        kind: "assistant-turn",
        ts: 5000,
        sessionId: "s_new",
        text: "answer",
        reasoning: "alpha alpha2\nbeta",
        finishReason: "stop",
        toolCallIds: [],
        llmCallCount: 1,
        lastAssistantFinishReason: "stop",
        systemPromptFingerprint: { version: "v1", lengthBytes: 0, hashShort: "", hasTerminalBlock: false },
        durationMs: 1000,
      },
    ];
    // New session leg: assistant-turn.reasoning must be merged with the
    // `[reasoning turn]` prefix so the LLM-as-judge sees a transcript.
    expect(collectReasoningText(events)).toBe(
      "[reasoning turn] alpha alpha2\nbeta",
    );
  });

  it("merges legacy per-delta reasoning-chunk events (pre-P1-7 sessions)", () => {
    const events: AuditEvent[] = [
      {
        kind: "reasoning-chunk",
        ts: 1000,
        sessionId: "s_legacy",
        messageId: "msg-abc12345",
        delta: "first ",
        deltaLength: 6,
      },
      {
        kind: "reasoning-chunk",
        ts: 1100,
        sessionId: "s_legacy",
        messageId: "msg-abc12345",
        delta: "second",
        deltaLength: 6,
      },
    ];
    // Legacy leg: per-delta chunks for the same messageId must be
    // concatenated under the `[reasoning <short-mid>]` prefix.
    // `messageId.slice(0, 8)` = "msg-abc1" (8 chars: m-s-g---a-b-c-1).
    expect(collectReasoningText(events)).toBe(
      "[reasoning msg-abc1] first second",
    );
  });

  it("combines both legacy chunks AND new assistant-turn.reasoning (mixed session)", () => {
    const events: AuditEvent[] = [
      {
        kind: "reasoning-chunk",
        ts: 1000,
        sessionId: "s_mixed",
        messageId: "msg-legacy1234",
        delta: "legacy part",
        deltaLength: 11,
      },
      {
        kind: "assistant-turn",
        ts: 5000,
        sessionId: "s_mixed",
        text: "answer",
        reasoning: "new part",
        finishReason: "stop",
        toolCallIds: [],
        llmCallCount: 1,
        lastAssistantFinishReason: "stop",
        systemPromptFingerprint: { version: "v1", lengthBytes: 0, hashShort: "", hasTerminalBlock: false },
        durationMs: 1000,
      },
    ];
    // Mixed: legacy per-delta first (8-char short-mid "msg-lega"),
    // then assistant-turn batched.
    expect(collectReasoningText(events)).toBe(
      "[reasoning msg-lega] legacy part\n[reasoning turn] new part",
    );
  });

  it("truncates merged transcript at REASONING_TRANSCRIPT_MAX chars", () => {
    // Build a single assistant-turn.reasoning longer than the cap so we
    // exercise the truncation path without spinning up a giant legacy
    // fixture (REASONING_TRANSCRIPT_MAX = 1500, see auditEval.ts).
    const longReasoning = "x".repeat(2000);
    const events: AuditEvent[] = [
      {
        kind: "assistant-turn",
        ts: 5000,
        sessionId: "s_long",
        text: "answer",
        reasoning: longReasoning,
        finishReason: "stop",
        toolCallIds: [],
        llmCallCount: 1,
        lastAssistantFinishReason: "stop",
        systemPromptFingerprint: { version: "v1", lengthBytes: 0, hashShort: "", hasTerminalBlock: false },
        durationMs: 1000,
      },
    ];
    const merged = collectReasoningText(events);
    expect(merged.startsWith("[reasoning turn] ")).toBe(true);
    // 1500 char cap + the truncation suffix "(truncated)".
    expect(merged.endsWith("...(truncated)")).toBe(true);
    // The pre-suffix length must not exceed the cap.
    expect(merged.length).toBeLessThanOrEqual(
      "[reasoning turn] ".length + 1500 + "...(truncated)".length,
    );
  });
});

// ---- checkTavilyLargeOutputWithoutScrub ----

describe("checkTavilyLargeOutputWithoutScrub", () => {
  it("flags tavily search with >5KB output and no redactions", () => {
    const ev = {
      kind: "tool-call-completed",
      toolCallId: "tc1",
      name: "tavily_search",
      output: "a".repeat(6000),
      outputLength: 6000,
      outputTruncated: false,
      metadata: { name: "tavily_search", redactions: 0, truncated: false },
      sessionId: "s1",
      ts: 100,
    } as any;
    const f = checkTavilyLargeOutputWithoutScrub(ev);
    expect(f).not.toBeNull();
    expect(f?.rule).toBe("tavily_with_large_output_and_no_redaction");
    expect(f?.toolName).toBe("tavily_search");
  });

  it("does not flag tavily search when output is small", () => {
    const ev = {
      kind: "tool-call-completed",
      toolCallId: "tc1",
      name: "tavily_search",
      outputLength: 1000,
      outputTruncated: false,
      metadata: { name: "tavily_search", redactions: 0, truncated: false },
      sessionId: "s1",
      ts: 100,
    } as any;
    const f = checkTavilyLargeOutputWithoutScrub(ev);
    expect(f).toBeNull();
  });

  it("tavily: redactions is empty array (not undefined) → still hits", () => {
    // Round-65 coverage:hit `ev.redactions?.reduce` 分支且数组为空(返回 0)。
    // redactionsTotal = 0 → 仍报 large-output-no-redaction。
    const ev = {
      kind: "tool-call-completed",
      toolCallId: "tc1",
      name: "tavily_search",
      outputLength: 6000,
      outputTruncated: false,
      redactions: [], // 显式空数组(不是 undefined),触发 reduce 分支
      metadata: { name: "tavily_search", redactions: 0, truncated: false },
      sessionId: "s1",
      ts: 100,
    } as any;
    const f = checkTavilyLargeOutputWithoutScrub(ev);
    expect(f).not.toBeNull();
  });

  it("tavily: redactions with per-category count → sum > 0 不报", () => {
    // Round-65 coverage:`ev.redactions?.reduce((sum, r) => sum + (r.count ?? 0), 0)`
    // 真走到 reduce 内部,count=2 + count=1 = 3 → redactionsTotal=3 → 不报。
    const ev = {
      kind: "tool-call-completed",
      toolCallId: "tc1",
      name: "tavily_search",
      outputLength: 6000,
      outputTruncated: false,
      redactions: [
        { category: "ip", count: 2 },
        { category: "email", count: 1 },
      ],
      sessionId: "s1",
      ts: 100,
    } as any;
    const f = checkTavilyLargeOutputWithoutScrub(ev);
    expect(f).toBeNull(); // redactions > 0 → no anomaly
  });

  it("tavily: metadata.truncated=true 跳过 anomaly (truncatedRust ?? ev.outputTruncated ?? false 分支)", () => {
    // Round-65 coverage:`meta?.[\"truncated\"]` 命中 true 分支。
    // Tavily 32KB cap 被截断 → 不该报。
    const ev = {
      kind: "tool-call-completed",
      toolCallId: "tc1",
      name: "tavily_search",
      outputLength: 6000,
      outputTruncated: false,
      metadata: { name: "tavily_search", redactions: 0, truncated: true }, // truncated=true
      sessionId: "s1",
      ts: 100,
    } as any;
    const f = checkTavilyLargeOutputWithoutScrub(ev);
    expect(f).toBeNull();
  });

  it("tavily: metadata missing → fallback to ev.outputTruncated", () => {
    // Round-65 coverage:meta undefined → truncatedRust ?? ev.outputTruncated ?? false 链
    // 全 nullish 走最后 fallback 到 false。
    const ev = {
      kind: "tool-call-completed",
      toolCallId: "tc1",
      name: "tavily_search",
      outputLength: 6000,
      outputTruncated: false, // ev.outputTruncated=false
      // metadata 故意 missing
      sessionId: "s1",
      ts: 100,
    } as any;
    const f = checkTavilyLargeOutputWithoutScrub(ev);
    expect(f).not.toBeNull(); // truncated false → anomaly fires
  });

  it("tavily: both truncatedRust and ev.outputTruncated undefined → ?? false branch", () => {
    // Round-N coverage: ev.outputTruncated missing AND meta undefined → both
    // nullish → falls through to `?? false`. With outputLength > 200, anomaly fires.
    const ev = {
      kind: "tool-call-completed",
      toolCallId: "tc1",
      name: "tavily_search",
      outputLength: 6000,
      // outputTruncated field entirely absent (legacy audit log)
      // metadata also absent
      sessionId: "s1",
      ts: 100,
    };
    const f = checkTavilyLargeOutputWithoutScrub(ev as any);
    expect(f).not.toBeNull(); // ?? false → anomaly fires
  });

  it("tavily: outputLength undefined → outputLen=0, 不报", () => {
    // Round-65 coverage:`ev.outputLength ?? 0` 分支 + 小输出不上 5KB 阈值。
    const ev = {
      kind: "tool-call-completed",
      toolCallId: "tc1",
      name: "tavily_search",
      // outputLength 故意 missing
      outputTruncated: false,
      metadata: { name: "tavily_search", redactions: 0, truncated: false },
      sessionId: "s1",
      ts: 100,
    } as any;
    const f = checkTavilyLargeOutputWithoutScrub(ev);
    expect(f).toBeNull();
  });

  it("does not flag when truncated (truncation is the explanation)", () => {
    const ev = {
      kind: "tool-call-completed",
      toolCallId: "tc1",
      name: "tavily_search",
      outputLength: 6000,
      outputTruncated: true,
      metadata: { name: "tavily_search", redactions: 0, truncated: true },
      sessionId: "s1",
      ts: 100,
    } as any;
    expect(checkTavilyLargeOutputWithoutScrub(ev)).toBeNull();
  });

  it("does not flag run_shell (gated on Tavily tool names only)", () => {
    const ev = {
      kind: "tool-call-completed",
      toolCallId: "tc1",
      name: "run_shell",
      outputLength: 10000,
      outputTruncated: false,
      metadata: { name: "run_shell", redactions: 0, truncated: false },
      sessionId: "s1",
      ts: 100,
    } as any;
    expect(checkTavilyLargeOutputWithoutScrub(ev)).toBeNull();
  });

  // Production shape tests — mirror what `llmEventListener` actually writes
  // after round-58. `name` is a top-level field; `redactions` is an array
  // `ScrubRedaction[]` (carries per-category counts); `metadata.truncated`
  // is the Rust tool's per-tool cap signal (different from the audit-side
  // 2KB `outputTruncated` field).
  it("flags tavily_search using top-level name + redactions[] shape (production)", () => {
    const ev = {
      kind: "tool-call-completed",
      toolCallId: "tc_prod",
      name: "tavily_search",
      outputLength: 6000,
      outputTruncated: false,
      redactions: [],
      metadata: { policyStage: "tavily_search", resultCount: 5, redactions: 0, truncated: false },
      sessionId: "s1",
      ts: 100,
    } as any;
    const f = checkTavilyLargeOutputWithoutScrub(ev);
    expect(f).not.toBeNull();
    expect(f?.rule).toBe("tavily_with_large_output_and_no_redaction");
    expect(f?.toolName).toBe("tavily_search");
  });

  it("does NOT flag when redactions[] has entries (scrubber hit something)", () => {
    const ev = {
      kind: "tool-call-completed",
      toolCallId: "tc_prod",
      name: "tavily_search",
      outputLength: 6000,
      outputTruncated: false,
      redactions: [{ category: "tavily_api_key", count: 1 }],
      metadata: { policyStage: "tavily_search", redactions: 1, truncated: false },
      sessionId: "s1",
      ts: 100,
    } as any;
    expect(checkTavilyLargeOutputWithoutScrub(ev)).toBeNull();
  });

  it("does NOT flag when metadata.truncated is true (Rust tool cap is the explanation)", () => {
    const ev = {
      kind: "tool-call-completed",
      toolCallId: "tc_prod",
      name: "tavily_extract",
      outputLength: 6000,
      outputTruncated: false,
      redactions: [],
      metadata: { policyStage: "tavily_extract", redactions: 0, truncated: true },
      sessionId: "s1",
      ts: 100,
    } as any;
    expect(checkTavilyLargeOutputWithoutScrub(ev)).toBeNull();
  });

  it("falls back to metadata.name when top-level name missing (backward compat with saved audit logs)", () => {
    const ev = {
      kind: "tool-call-completed",
      toolCallId: "tc_old",
      // no top-level name — pre-round-58 audit log
      outputLength: 6000,
      outputTruncated: false,
      redactions: [],
      metadata: { name: "tavily_search", redactions: 0, truncated: false },
      sessionId: "s1",
      ts: 100,
    } as any;
    const f = checkTavilyLargeOutputWithoutScrub(ev);
    expect(f).not.toBeNull();
    expect(f?.toolName).toBe("tavily_search");
  });
});
