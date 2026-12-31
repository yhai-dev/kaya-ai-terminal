import { describe, test, it, expect } from "vitest";
import { sanitizeForPersist, sanitizeForPersistCached, OUTPUT_TRUNCATE_BYTES, expirePendingGrantRequests } from "../messagesPersist";
import { resolvePendingInteractionNotices } from "../messagesPersist";
import type { Message } from "../store";

const baseMsg: Message = {
  id: "m1",
  role: "user",
  content: "hello",
  createdAt: 0,
};

describe("sanitizeForPersist", () => {
  test("strips reasoning from all messages", () => {
    const input: Message[] = [
      { ...baseMsg, reasoning: "thinking..." },
      { ...baseMsg, id: "m2", reasoning: "more thinking" },
    ];
    const out = sanitizeForPersist(input);
    expect(out[0].reasoning).toBeUndefined();
    expect(out[1].reasoning).toBeUndefined();
  });

  test("strips outputFull from toolCalls", () => {
    const input: Message[] = [
      {
        ...baseMsg,
        toolCalls: [
          {
            id: "tc1",
            name: "run_shell",
            args: { command: "ls" },
            status: "done",
            output: "file1\nfile2",
            outputFull: "file1\nfile2\nfile3\nfile4",
            outputTruncated: true,
            startedAt: 0,
            finishedAt: 0,
          },
        ],
      },
    ];
    const out = sanitizeForPersist(input);
    expect(out[0].toolCalls![0].output).toBe("file1\nfile2");
    expect(out[0].toolCalls![0].outputFull).toBeUndefined();
    expect(out[0].toolCalls![0].outputTruncated).toBe(true);
  });

  // v2.3.3 review R2(隐私口径):retryText 是未 scrub 的用户原文快照,
  // reload 后 retry 按钮本就不渲染(lastSentText 是运行时字段)——
  // 持久化纯属把明文原文写进 localStorage。strip 只发生在持久化边界,
  // 若未来把它加回,本条第一时间红。
  test("strips retryText (unscrubbed user text) from all messages", () => {
    const input: Message[] = [
      { ...baseMsg, action: "retry", retryText: "我的身份证是 110101199001011234" },
      { ...baseMsg, id: "m2", retryText: "另一条原文" },
    ];
    const out = sanitizeForPersist(input);
    expect(out[0].retryText).toBeUndefined();
    expect(out[1].retryText).toBeUndefined();
    expect(out[0].action).toBeUndefined();
  });

  // 2026-12-16:retryImages 是本条 banner 的图片快照(base64 大图),同为
  // 内存 only —— persist 剥离;retryHadImages(无内容)保留,reload 后据此
  // 拒绝重试。若未来把图片加回,本条第一时间红。
  test("strips retryImages (base64 snapshot) but keeps retryHadImages", () => {
    const input: Message[] = [
      {
        ...baseMsg,
        action: "retry",
        retryImages: [{ mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 }],
        retryHadImages: true,
      },
    ];
    const out = sanitizeForPersist(input);
    expect(out[0].retryImages).toBeUndefined();
    expect(out[0].retryHadImages).toBe(true);
  });

  // 2026-09-07(review round-1 F5):displayContent 是 host banner 的 UI-only
  // 展示文本,刻意随 messages 持久化(reload 后 banner 仍是友好文案)。
  // 当前靠 sanitizeForPersist 的 spread 天然存活 —— 若未来改成显式拣字段,
  // reload 后 banner 静默退回 wire 全文(LLM 指令上屏),本条第一时间红。
  // 2026-10-02 粘贴图片(Task 4):images 是内存 only(base64 dataUrl 每张
  // 可达数 MB,落 localStorage 会瞬间打爆 5MB 配额;R6 语义 = 会话结束
  // 图片不保留)—— persist 剥离,只留 imageCount 数字供 rehydrate 占位
  // 渲染(与 retryText 同一剥离先例)。若未来把它加回,本条第一时间红。
  test("strips images (base64 dataUrl) from persist, keeps only imageCount", () => {
    const input: Message[] = [
      {
        ...baseMsg,
        images: [
          { id: "img_1_0", mime: "image/png", dataUrl: "data:image/png;base64,QUJD", bytes: 3 },
          { id: "img_1_1", mime: "image/jpeg", dataUrl: "data:image/jpeg;base64,REVG", bytes: 3 },
        ],
      },
    ];
    const out = sanitizeForPersist(input);
    expect(out[0].images).toBeUndefined();
    expect("images" in out[0]).toBe(false);
    expect(out[0].imageCount).toBe(2);
    // 内容永不落盘(N1 同向):序列化结果里不得出现任何 data: URL。
    expect(JSON.stringify(out)).not.toContain("data:image");
  });

  test("无图消息不加 imageCount 键(旧消息天然缺省,persist 不 bump)", () => {
    const out = sanitizeForPersist([baseMsg]);
    expect("imageCount" in out[0]).toBe(false);
    expect(out[0].imageCount).toBeUndefined();
  });

  test("rehydrate 后的消息(images 已剥离、只剩 imageCount)imageCount 原样保留", () => {
    const out = sanitizeForPersist([{ ...baseMsg, imageCount: 3 }]);
    expect(out[0].imageCount).toBe(3);
    expect(out[0].images).toBeUndefined();
  });

  test("keeps displayContent through persist sanitize(host banner reload 后仍友好)", () => {
    const input: Message[] = [
      {
        ...baseMsg,
        kind: "host",
        content: "[host] coding 模式:…请用 terminal_read 查看…",
        displayContent: "coding 模式:tab「2」的 kimi-code 正在等待你的确认",
      },
    ];
    const out = sanitizeForPersist(input);
    expect(out[0].displayContent).toBe(
      "coding 模式:tab「2」的 kimi-code 正在等待你的确认",
    );
    expect(out[0].content).toContain("terminal_read"); // wire 层原样保留
  });

  test(`truncates output at OUTPUT_TRUNCATE_BYTES (${OUTPUT_TRUNCATE_BYTES})`, () => {
    const bigOutput = "x".repeat(OUTPUT_TRUNCATE_BYTES + 1000);
    const input: Message[] = [
      {
        ...baseMsg,
        toolCalls: [
          {
            id: "tc1",
            name: "run_shell",
            args: {},
            status: "done",
            output: bigOutput,
            startedAt: 0,
            finishedAt: 0,
          },
        ],
      },
    ];
    const out = sanitizeForPersist(input);
    expect(out[0].toolCalls![0].output).toHaveLength(OUTPUT_TRUNCATE_BYTES);
    expect(out[0].toolCalls![0].outputTruncated).toBe(true);
  });

  test("truncates CJK output by UTF-8 BYTES, not UTF-16 code units (review regression)", () => {
    // 修复前 `slice(0, OUTPUT_TRUNCATE_BYTES)` 是 UTF-16 code-unit
    // 语义:每个中文字符 1 code unit 但 3 UTF-8 字节,实际落盘可达
    // 预算 3 倍,「30KB ≈ 170 tool call/session」的容量数学失效。
    // 修复后按 UTF-8 字节截断,落盘字节数必须 ≤ 预算。
    const cjkChar = "中"; // 3 UTF-8 bytes, 1 UTF-16 unit
    const bigOutput = cjkChar.repeat(OUTPUT_TRUNCATE_BYTES + 1000); // 30KB+ code units → 90KB+ bytes
    const input: Message[] = [
      {
        ...baseMsg,
        toolCalls: [
          {
            id: "tc1",
            name: "run_shell",
            args: {},
            status: "done",
            output: bigOutput,
            startedAt: 0,
            finishedAt: 0,
          },
        ],
      },
    ];
    const out = sanitizeForPersist(input);
    const truncated = out[0].toolCalls![0].output!;
    const bytes = new TextEncoder().encode(truncated).length;
    expect(out[0].toolCalls![0].outputTruncated).toBe(true);
    // 落盘字节数 ≤ 预算(修复前 ≈90KB,远超预算)
    expect(bytes).toBeLessThanOrEqual(OUTPUT_TRUNCATE_BYTES);
    // 不劈开多字节字符:截断后的字符串以完整 code point 结尾
    // (UTF-8 边界:最后一个字符是完整的 3 字节「中」)
    expect(truncated).toMatch(/^(?:中)*$/);
    // 边界对齐:30KB = 10240 个「中」,不多不少
    expect(truncated).toHaveLength(OUTPUT_TRUNCATE_BYTES / 3);
  });

  test("truncates when BYTES exceed budget even if code units do not (byte-accurate guard)", () => {
    // 复审回归(2026-08-16):旧守卫 `output.length > OUTPUT_TRUNCATE_BYTES`
    // 是 UTF-16 code-unit 判定 —— 25,000 个中文字符(code units 25,000
    // < 30,720,UTF-8 字节 ≈75KB > 30,720)不触发截断,原样落盘超预算
    // 2.5 倍,「30KB ≈ 170 tool call/session」的容量数学被绕过。修复后
    // 守卫按 UTF-8 字节判定,必须截断到 ≤ 预算。
    const cjkChar = "中"; // 3 UTF-8 bytes, 1 UTF-16 unit
    const bigOutput = cjkChar.repeat(25_000); // 25K code units < 30,720;75KB bytes > 30,720
    const input: Message[] = [
      {
        ...baseMsg,
        toolCalls: [
          {
            id: "tc1",
            name: "run_shell",
            args: {},
            status: "done",
            output: bigOutput,
            startedAt: 0,
            finishedAt: 0,
          },
        ],
      },
    ];
    const out = sanitizeForPersist(input);
    const truncated = out[0].toolCalls![0].output!;
    expect(out[0].toolCalls![0].outputTruncated).toBe(true);
    expect(new TextEncoder().encode(truncated).length).toBeLessThanOrEqual(
      OUTPUT_TRUNCATE_BYTES,
    );
    // 不劈开多字节字符
    expect(truncated).toMatch(/^(?:中)*$/);
  });

  test("does not split a surrogate pair (emoji) at the truncation boundary", () => {
    // emoji 是 surrogate pair(2 UTF-16 units, 4 UTF-8 bytes)。
    // 截断点落在 pair 中间时,旧实现会切出 lone surrogate;新实现
    // 必须保留完整 emoji 或在其之前切断。
    const emoji = "😀"; // 2 UTF-16 units, 4 UTF-8 bytes
    const output = emoji.repeat(OUTPUT_TRUNCATE_BYTES + 10);
    const input: Message[] = [
      {
        ...baseMsg,
        toolCalls: [
          {
            id: "tc1",
            name: "run_shell",
            args: {},
            status: "done",
            output,
            startedAt: 0,
            finishedAt: 0,
          },
        ],
      },
    ];
    const out = sanitizeForPersist(input);
    const truncated = out[0].toolCalls![0].output!;
    // 无 lone surrogate(输出可以被无损 UTF-8 编码 + 解码回来)
    expect(() => new TextEncoder().encode(truncated)).not.toThrow();
    const bytes = new TextEncoder().encode(truncated).length;
    expect(bytes).toBeLessThanOrEqual(OUTPUT_TRUNCATE_BYTES);
    expect(truncated).toMatch(/^(?:😀)*$/);
  });

  test("keeps small output unchanged", () => {
    const smallOutput = "x".repeat(100);
    const input: Message[] = [
      {
        ...baseMsg,
        toolCalls: [
          {
            id: "tc1",
            name: "run_shell",
            args: {},
            status: "done",
            output: smallOutput,
            startedAt: 0,
            finishedAt: 0,
          },
        ],
      },
    ];
    const out = sanitizeForPersist(input);
    expect(out[0].toolCalls![0].output).toBe(smallOutput);
    expect(out[0].toolCalls![0].outputTruncated).toBeUndefined();
  });

  test("preserves all other fields", () => {
    const input: Message[] = [
      {
        id: "m_x",
        role: "assistant",
        content: "hi",
        createdAt: 12345,
        toolCalls: [
          {
            id: "tc_x",
            name: "run_shell",
            args: { command: "echo hi" },
            status: "done",
            output: "hi\n",
            redactions: [{ category: "secret", count: 2 }],
            exitCode: 0,
            startedAt: 100,
            finishedAt: 200,
          },
        ],
      },
    ];
    const out = sanitizeForPersist(input);
    expect(out[0].id).toBe("m_x");
    expect(out[0].role).toBe("assistant");
    expect(out[0].content).toBe("hi");
    expect(out[0].createdAt).toBe(12345);
    expect(out[0].toolCalls![0].args).toEqual({ command: "echo hi" });
    expect(out[0].toolCalls![0].status).toBe("done");
    expect(out[0].toolCalls![0].redactions).toEqual([{ category: "secret", count: 2 }]);
    expect(out[0].toolCalls![0].exitCode).toBe(0);
  });

  test("handles messages with no toolCalls", () => {
    const input: Message[] = [baseMsg];
    const out = sanitizeForPersist(input);
    expect(out[0].toolCalls).toBeUndefined();
    expect(out[0].id).toBe("m1");
  });

  test("handles empty messages array", () => {
    const out = sanitizeForPersist([]);
    expect(out).toEqual([]);
  });
});

// 2026-09-19 内存/性能修复:逐条 WeakMap 缓存。锁三件事:
//   1. 数组引用未变 → 整体复用(旧快速路径语义);
//   2. 流式 delta(数组新引用、只有末尾消息新对象)→ 未变消息按引用复用
//      上次产出,不重算;
//   3. 任何情况下输出与无缓存的 sanitizeForPersist 逐条相等(语义零漂移)。
describe("sanitizeForPersistCached", () => {
  const mkMsg = (id: string, over: Partial<Message> = {}): Message => ({
    id,
    role: "assistant",
    content: `content-${id}`,
    createdAt: 1,
    ...over,
  });

  test("数组引用未变 → 返回同一个输出数组引用(整体快速路径)", () => {
    const input = [mkMsg("a"), mkMsg("b")];
    const out1 = sanitizeForPersistCached(input);
    const out2 = sanitizeForPersistCached(input);
    expect(out2).toBe(out1);
  });

  test("流式 delta:只有引用变化的消息重新 sanitize,未变消息复用上次产出对象", () => {
    const streaming = mkMsg("s", { reasoning: "thinking…" });
    const input1 = [mkMsg("u1"), mkMsg("u2"), streaming];
    const out1 = sanitizeForPersistCached(input1);

    // 模拟流式 append:数组与最后一条消息是新对象,前两条引用不变。
    const streaming2 = { ...streaming, content: streaming.content + "▌delta" };
    const input2 = [input1[0], input1[1], streaming2];
    const out2 = sanitizeForPersistCached(input2);

    // 未变消息:复用同一个产出对象引用(这是「没重算」的直接证据)。
    expect(out2[0]).toBe(out1[0]);
    expect(out2[1]).toBe(out1[1]);
    // 变化的那条:重新 sanitize(reasoning 被 strip、内容是新 delta)。
    expect(out2[2]).not.toBe(out1[2]);
    expect(out2[2].reasoning).toBeUndefined();
    expect(out2[2].content).toBe("content-s▌delta");
    // 语义与无缓存实现逐条相等。
    expect(out2).toEqual(sanitizeForPersist(input2));
  });

  test("多次 partialize 调用交替输入数组:各数组未变的消息仍各自复用", () => {
    const shared = mkMsg("shared", { retryText: "原文" });
    const arrA = [mkMsg("a1"), shared];
    const arrB = [mkMsg("b1"), shared, mkMsg("b2")];
    const outA1 = sanitizeForPersistCached(arrA);
    sanitizeForPersistCached(arrB);
    // 整体缓存只有一代,arrA 已不是 lastSanitizeInput;但逐条缓存仍在 ——
    // 重算 arrA 时 shared 的产出必须与第一轮是同一个对象。
    const outA2 = sanitizeForPersistCached(arrA);
    expect(outA2).not.toBe(outA1); // 输出数组是新拼的
    expect(outA2[1]).toBe(outA1[1]); // shared 的 sanitize 产出被复用
    expect(outA2[1].retryText).toBeUndefined();
  });

  test("1000 条消息 + 1 条变化:输出与旧实现(无缓存全量)逐条相等,且只有变化条不重算", () => {
    const messages: Message[] = [];
    for (let i = 0; i < 1000; i++) {
      messages.push(
        mkMsg(`m${i}`, {
          toolCalls: [
            {
              id: `tc${i}`,
              name: "run_shell",
              args: { command: `cmd ${i}` },
              status: "done",
              output: `output ${i}`,
              outputFull: `output ${i} full`,
              startedAt: 0,
              finishedAt: 1,
            },
          ],
        }),
      );
    }
    const out1 = sanitizeForPersistCached(messages);

    // 只改中间一条(模拟某 toolCall 状态翻转),其余 999 条引用不变。
    const idx = 517;
    const changed: Message = {
      ...messages[idx],
      toolCalls: [{ ...messages[idx].toolCalls![0], status: "error" }],
    };
    const messages2 = [...messages];
    messages2[idx] = changed;
    const out2 = sanitizeForPersistCached(messages2);

    // 语义等价:与无缓存实现逐条相等(含 JSON 序列化结果)。
    const expected = sanitizeForPersist(messages2);
    expect(out2).toEqual(expected);
    expect(JSON.stringify(out2)).toBe(JSON.stringify(expected));

    // 复用证据:999 条未变消息的产出对象引用与第一轮完全相同。
    let reused = 0;
    for (let i = 0; i < 1000; i++) {
      if (i === idx) continue;
      if (out2[i] === out1[i]) reused++;
    }
    expect(reused).toBe(999);
    expect(out2[idx]).not.toBe(out1[idx]);
    expect(out2[idx].toolCalls![0].status).toBe("error");
  });

  test("变化的消息带超限 output:截断逻辑照常生效", () => {
    const bigOutput = "x".repeat(OUTPUT_TRUNCATE_BYTES + 100);
    const m1 = mkMsg("t1", {
      toolCalls: [
        { id: "tc", name: "run_shell", args: {}, status: "running", output: bigOutput, startedAt: 0 },
      ],
    });
    const out1 = sanitizeForPersistCached([m1]);
    expect(out1[0].toolCalls![0].outputTruncated).toBe(true);
    expect(out1[0].toolCalls![0].output).toHaveLength(OUTPUT_TRUNCATE_BYTES);
    // 同一条消息第二次过缓存:复用截断结果(引用相同)。
    const out2 = sanitizeForPersistCached([m1, mkMsg("t2")]);
    expect(out2[0]).toBe(out1[0]);
  });
});

const base: Message = {
  id: "m1",
  role: "assistant",
  content: "",
  createdAt: 1,
};

describe("expirePendingGrantRequests", () => {
  it("flips pending grantRequest to expired", () => {
    const m: Message = {
      ...base,
      grantRequest: { tab_id: "t1", tab_label: "tab", agent_id: "kimi-code", pid: 1, status: "pending" },
    };
    const out = expirePendingGrantRequests([m]);
    expect(out[0].grantRequest?.status).toBe("expired");
  });

  it("keeps terminal statuses and unrelated messages by reference", () => {
    const granted: Message = {
      ...base,
      id: "m2",
      grantRequest: { tab_id: "t1", tab_label: "tab", agent_id: "kimi-code", pid: 1, status: "granted" },
    };
    const plain: Message = { ...base, id: "m3" };
    const out = expirePendingGrantRequests([granted, plain]);
    expect(out[0]).toBe(granted);
    expect(out[1]).toBe(plain);
  });

  // P2-F1 (2026-08-17):configEditRequest 与 grantRequest 同一规则 ——
  // rehydrate 时 pending 一律翻 expired(Rust 授权表内存 only,重启即失效)。
  it("flips pending configEditRequest to expired", () => {
    const m: Message = {
      ...base,
      configEditRequest: {
        conversation_id: "c1",
        agent_id: "claude-code",
        path: "/home/u/.claude/settings.json",
        keys: ["model"],
        status: "pending",
      },
    };
    const out = expirePendingGrantRequests([m]);
    expect(out[0].configEditRequest?.status).toBe("expired");
  });

  // v41(2026-09-02 schedule_manage):scheduleRequest 同一规则 —— pending
  // 是「等待用户此刻决策」的瞬时态,重启后照翻 expired。
  it("flips pending scheduleRequest to expired", () => {
    const m: Message = {
      ...base,
      scheduleRequest: {
        changeId: "sc_1",
        action: "add",
        status: "pending",
        prompt: "巡检",
        scheduleKind: "interval",
        intervalMinutes: 5,
      },
    };
    const out = expirePendingGrantRequests([m]);
    expect(out[0].scheduleRequest?.status).toBe("expired");
    // 终态卡片不动(引用保持)
    const granted: Message = {
      ...base,
      id: "m4",
      scheduleRequest: { changeId: "sc_2", action: "remove", status: "granted", scheduleId: "sch_1" },
    };
    const out2 = expirePendingGrantRequests([granted]);
    expect(out2[0]).toBe(granted);
  });

  it("configOptimizeProposal 的 applied 卡 rehydrate 后撤销置灰(落盘回执是进程内状态)", () => {
    const out = expirePendingGrantRequests([
      {
        id: "m1",
        role: "assistant",
        content: "",
        createdAt: 1,
        configOptimizeProposal: {
          proposalId: "p_x",
          conversationId: "c1",
          agentId: "kimi-code",
          path: "/tmp/config.toml",
          items: [],
          status: "applied",
          undoAvailable: true,
        },
      },
    ]);
    // 撤销要靠「落盘回执」(进程内)—— 重启后回执已清,按钮必须置灰。
    expect(out[0].configOptimizeProposal?.undoAvailable).toBe(false);
  });

  it("configOptimizeProposal 的 pending 卡 rehydrate 后翻 expired(授权是内存态的一次性授权)", () => {
    const out = expirePendingGrantRequests([
      {
        id: "m1",
        role: "assistant",
        content: "",
        createdAt: 1,
        configOptimizeProposal: {
          proposalId: "p_x",
          conversationId: "c1",
          agentId: "kimi-code",
          path: "/tmp/config.toml",
          items: [],
          status: "pending",
        },
      },
    ]);
    expect(out[0].configOptimizeProposal?.status).toBe("expired");
  });
});

describe("resolvePendingInteractionNotices", () => {
  it("flips pending/focused/dismissed interactionNotice to resolved", () => {
    const mk = (status: "pending" | "focused" | "dismissed"): Message => ({
      ...base,
      interactionNotice: { tab_id: "t1", tab_label: "tab", agent_id: "kimi-code", excerpt: "x", status },
    });
    const out = resolvePendingInteractionNotices([mk("pending"), mk("focused"), mk("dismissed")]);
    for (const m of out) expect(m.interactionNotice?.status).toBe("resolved");
  });

  it("keeps resolved and unrelated messages by reference", () => {
    const resolved: Message = {
      ...base,
      interactionNotice: { tab_id: "t1", tab_label: "tab", agent_id: "kimi-code", excerpt: "x", status: "resolved" },
    };
    const plain: Message = { ...base, id: "m9" };
    const out = resolvePendingInteractionNotices([resolved, plain]);
    expect(out[0]).toBe(resolved);
    expect(out[1]).toBe(plain);
  });
});
