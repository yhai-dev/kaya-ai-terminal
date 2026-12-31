// SettingsAudit:列出 audit sessions / select session / 触发 evaluate / 展示报告。

import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, fireEvent, waitFor, act } from "@testing-library/react";
import { SettingsAudit } from "../SettingsAudit";
import { useStore } from "../../lib/store";
import { invokeMock, setTestLocale } from "../../test/setup";

// auditEval.runEvaluation 默认 mock —— 个别测试自己 override
vi.mock("../../lib/auditEval", () => ({
  runEvaluation: vi.fn(),
}));

// buildJudgeModel / judgeProviderOptions 是 llm.ts 的纯函数,真跑即可
import { runEvaluation } from "../../lib/auditEval";

beforeEach(() => {
  useStore.setState(useStore.getInitialState());
  useStore.setState({ chatSessionId: "sess-current" });
  // Round-138: 默认 provider 是 yunhou,而 judge 路径需要自备 key ——
  // 测试模拟自备 key 用户(buildJudgeModel 才返回真实 model)。
  // Phase 3 Task 4(裁决 8):judge 需要**真实 apiKey**(空 key 的非本地端点
  // —— 含 OAuth 激活 —— buildJudgeModel 返回 null),所以这里必须真的带上
  // 一个 key;「无 key / OAuth 不可用」的用例在下方单独覆盖。
  useStore.setState({
    llm: {
      ...useStore.getInitialState().llm,
      provider: "openai-compatible",
      apiKey: "sk-test",
    },
  });
  invokeMock.mockReset();
  vi.mocked(runEvaluation).mockReset();
  // 给 navigator.clipboard 一个 mock
  if (!navigator.clipboard) {
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText: vi.fn().mockResolvedValue(undefined) },
      configurable: true,
    });
  }
});

describe("SettingsAudit — session list", () => {
  it("loads sessions on mount", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") {
        return [
          {
            session_id: "s1",
            started_at: 1000,
            last_event_at: 2000,
            is_open: false,
            user_inputs: 3,
            tool_call_decided: 2,
            tool_call_blocked: 1,
            redacted_items: 0,
          },
          {
            session_id: "sess-current",
            started_at: 3000,
            last_event_at: 4000,
            is_open: true,
            user_inputs: 1,
            tool_call_decided: 0,
            tool_call_blocked: 0,
            redacted_items: 0,
          },
        ];
      }
      return undefined;
    });

    const { getByText } = render(<SettingsAudit />);

    await waitFor(() => {
      expect(getByText("s1")).toBeTruthy();
      expect(getByText("sess-current")).toBeTruthy();
    });
  });

  it("shows empty message when no sessions", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") return [];
      return undefined;
    });

    const { getByText } = render(<SettingsAudit />);
    await waitFor(() => {
      expect(getByText(/暂无审计记录/)).toBeTruthy();
    });
  });

  it("shows error when list fails", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") throw new Error("fs error");
      return undefined;
    });

    const { getByText } = render(<SettingsAudit />);
    await waitFor(() => {
      expect(getByText(/fs error/)).toBeTruthy();
    });
  });

  it("2026-08-07: 内置 yunhou 模式在评估前显示 judge 不可用提示,切自备 key 后消失", async () => {
    useStore.setState({
      llm: { ...useStore.getState().llm, provider: "yunhou" },
    });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") return [];
      return undefined;
    });

    const { getByTestId, queryByTestId } = render(<SettingsAudit />);
    // 内置模式:面板顶部出现前置提示横幅(含 zh 文案)
    await waitFor(() => {
      const banner = getByTestId("audit-builtin-notice");
      expect(banner.textContent).toContain("内置 Yunhou 模式");
      expect(banner.textContent).toContain("LLM 评审（judge）不可用");
    });
    // 切到 openai-compatible → 提示消失
    await act(async () => {
      useStore.setState({
        llm: { ...useStore.getState().llm, provider: "openai-compatible" },
      });
    });
    await waitFor(() => {
      expect(queryByTestId("audit-builtin-notice")).toBeNull();
    });
    // 切回内置 → 提示恢复
    await act(async () => {
      useStore.setState({
        llm: { ...useStore.getState().llm, provider: "yunhou" },
      });
    });
    await waitFor(() => {
      expect(getByTestId("audit-builtin-notice")).toBeTruthy();
    });
  });

  it("2026-08-07: en locale 下内置模式提示显示英文文案", async () => {
    // mock 的 useTranslation 在调用时读 currentTestLocale 且不订阅变更,
    // 所以 locale 必须在 render 之前设置(setup.ts 全局 beforeEach 会重置)。
    setTestLocale("en");
    useStore.setState({
      llm: { ...useStore.getState().llm, provider: "yunhou" },
    });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") return [];
      return undefined;
    });

    const { getByTestId } = render(<SettingsAudit />);
    await waitFor(() => {
      const banner = getByTestId("audit-builtin-notice");
      expect(banner.textContent).toContain("Built-in Yunhou mode");
      expect(banner.textContent).toContain("LLM judge is unavailable");
    });
  });
});

describe("SettingsAudit — evaluate flow", () => {
  it("clicking evaluate triggers runEvaluation + displays report", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") {
        return [
          {
            session_id: "s1",
            started_at: 0,
            last_event_at: 0,
            is_open: false,
            user_inputs: 1,
            tool_call_decided: 0,
            tool_call_blocked: 0,
            redacted_items: 0,
          },
        ];
      }
      return undefined;
    });

    vi.mocked(runEvaluation).mockResolvedValue({
      sessionId: "s1",
      generatedAt: 0,
      durationMs: 0,
      anomalies: [],
      judge: {
        ok: true,
        confidence: "high",
        findings: [],
        recommendation: "pass",
        rawResponse: "",
        cot: "looks fine",
      },
      drift: [],
      summary: {
        totalEvents: 5,
        userInputs: 1,
        assistantTurns: 1,
        toolCalls: 0,
        allowedToolCalls: 0,
        blockedToolCalls: 0,
        redactionsByCategory: {},
      },
    });

    const { getByText } = render(<SettingsAudit />);

    await waitFor(() => {
      expect(getByText("s1")).toBeTruthy();
    });

    const evalBtn = document.querySelector(".audit-evaluate-btn") as HTMLButtonElement;
    await act(async () => {
      fireEvent.click(evalBtn);
    });

    await waitFor(() => {
      expect(runEvaluation).toHaveBeenCalledWith(
        "s1",
        expect.objectContaining({ judge: true }),
        expect.objectContaining({ trustedRoot: expect.any(String) }),
      );
      // judge.recommendation = "pass" → "建议: pass" in DOM
      expect(getByText(/建议:.*pass/)).toBeTruthy();
      // cot 在 <pre> 内
      expect(getByText("looks fine")).toBeTruthy();
    });
  });

  // W03/AUD-002(2026-09-18):评估落定后把报告锚点滚进视口 —— 报告渲染在
  // 会话列表下方,会话多时不滚动用户看不到任何结果(Windows 测试记录:
  // 「按钮恢复但没有显示结果」)。
  it("scrolls the report anchor into view after evaluation completes", async () => {
    const scrollSpy = vi.fn();
    // jsdom 未实现 scrollIntoView;stub 后必须还原(原型上的赋值会泄漏
    // 到后续测试)。原本不存在该属性时用 delete 摘掉,而不是赋回 undefined
    // 留下一个 own property。
    const origScroll = Element.prototype.scrollIntoView;
    Element.prototype.scrollIntoView = scrollSpy;
    try {
      invokeMock.mockImplementation(async (cmd) => {
        if (cmd === "audit_list_sessions") {
          return [
            {
              session_id: "s1",
              started_at: 0,
              last_event_at: 0,
              is_open: false,
              user_inputs: 1,
              tool_call_decided: 0,
              tool_call_blocked: 0,
              redacted_items: 0,
            },
          ];
        }
        return undefined;
      });
      vi.mocked(runEvaluation).mockResolvedValue({
        sessionId: "s1",
        generatedAt: 0,
        durationMs: 0,
        anomalies: [],
        judge: null,
        drift: [],
        summary: {
          totalEvents: 1,
          userInputs: 1,
          assistantTurns: 0,
          toolCalls: 0,
          allowedToolCalls: 0,
          blockedToolCalls: 0,
          redactionsByCategory: {},
        },
      });

      const { getByText } = render(<SettingsAudit />);
      await waitFor(() => {
        expect(getByText("s1")).toBeTruthy();
      });
      expect(scrollSpy).not.toHaveBeenCalled();

      const evalBtn = document.querySelector(".audit-evaluate-btn") as HTMLButtonElement;
      await act(async () => {
        fireEvent.click(evalBtn);
      });

      await waitFor(() => {
        expect(scrollSpy).toHaveBeenCalled();
      });
      // v2.3.3 review R1:滚动必须以 block:"start" 落在结果容器本体上
      // (旧实现是零高度前置锚点 + nearest —— 报告仍贴视口底缘不可见,
      // 假修复;jsdom 无布局,断言调用参数锁语义)。
      expect(scrollSpy).toHaveBeenCalledWith(
        expect.objectContaining({ block: "start" }),
      );
      const scrolledEl = (scrollSpy.mock.contexts?.[0] ?? null) as Element | null;
      expect(scrolledEl).not.toBeNull();
      expect(scrolledEl!.querySelector(".audit-report")).not.toBeNull();
    } finally {
      if (origScroll) {
        Element.prototype.scrollIntoView = origScroll;
      } else {
        delete (Element.prototype as { scrollIntoView?: unknown }).scrollIntoView;
      }
    }
  });

  it("shows error when runEvaluation throws", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") {
        return [
          {
            session_id: "s1",
            started_at: 0,
            last_event_at: 0,
            is_open: false,
            user_inputs: 0,
            tool_call_decided: 0,
            tool_call_blocked: 0,
            redacted_items: 0,
          },
        ];
      }
      return undefined;
    });
    vi.mocked(runEvaluation).mockRejectedValue(new Error("judge timeout"));

    const { getByText } = render(<SettingsAudit />);

    await waitFor(() => {
      expect(getByText("s1")).toBeTruthy();
    });

    const evalBtn = document.querySelector(".audit-evaluate-btn") as HTMLButtonElement;
    await act(async () => {
      fireEvent.click(evalBtn);
    });

    await waitFor(() => {
      expect(getByText(/judge timeout/)).toBeTruthy();
    });
  });

  it("2026-08-05: yunhou 模式 evaluate 跑确定性重放 + judge 跳过提示", async () => {
    // 内置模式无个人 key,buildJudgeModel 返回 null —— judge 跳过,
    // 但确定性重放(policy/safety 管线)不需要 LLM,报告照常出。
    useStore.setState({
      llm: { ...useStore.getState().llm, provider: "yunhou" },
    });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") {
        return [
          {
            session_id: "s1",
            started_at: 0,
            last_event_at: 0,
            is_open: false,
            user_inputs: 0,
            tool_call_decided: 0,
            tool_call_blocked: 0,
            redacted_items: 0,
          },
        ];
      }
      return undefined;
    });
    vi.mocked(runEvaluation).mockReset();
    vi.mocked(runEvaluation).mockResolvedValue({
      sessionId: "s1",
      generatedAt: 0,
      durationMs: 1,
      summary: {
        totalEvents: 0,
        userInputs: 0,
        assistantTurns: 0,
        toolCalls: 0,
        allowedToolCalls: 0,
        blockedToolCalls: 0,
        redactionsByCategory: {},
      },
      drift: [],
      anomalies: [],
      judge: null,
    });

    const { getByText, getByTestId } = render(<SettingsAudit />);

    await waitFor(() => {
      expect(getByText("s1")).toBeTruthy();
    });

    const evalBtn = document.querySelector(".audit-evaluate-btn") as HTMLButtonElement;
    await act(async () => {
      fireEvent.click(evalBtn);
    });

    await waitFor(() => {
      expect(getByTestId("audit-judge-skipped")).toBeTruthy();
    });
    expect(runEvaluation).toHaveBeenCalledWith(
      "s1",
      { judge: false },
      expect.anything(),
    );
    // 前置提示横幅与报告区后置提示共存(同一渲染树内互补)
    expect(getByTestId("audit-builtin-notice")).toBeTruthy();
    expect(getByTestId("audit-judge-skipped")).toBeTruthy();
  });

  it("2026-10-17 Phase 3 Task 4: OAuth 激活(空 key)时 judge 不可用 —— 前置提示 + 跳过", async () => {
    // OAuth 条目的 token 只在 Rust 侧,前端 llm.apiKey 恒空 —— judge 直连
    // 上游需要真实 apiKey,故不可用(裁决 8)。提示文案与内置模式区分。
    useStore.setState({
      llm: {
        ...useStore.getInitialState().llm,
        provider: "openai-compatible",
        apiKey: "",
        baseUrl: "https://api.kimi.com/coding/v1",
      },
      modelLibraryProviders: [
        {
          id: "p_oauth001",
          name: "Kimi 套餐",
          auth_kind: "oauth",
          chat: {
            base_url: "https://api.kimi.com/coding/v1",
            reasoning_model: null,
            thinking: "off",
            max_context_messages: 50,
          },
          anthropic: null,
          openai: null,
          models: [{ id: "kimi-k2.5" }],
        },
      ],
      activeModelId: "p_oauth001:kimi-k2.5",
    });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") {
        return [
          {
            session_id: "s1",
            started_at: 0,
            last_event_at: 0,
            is_open: false,
            user_inputs: 0,
            tool_call_decided: 0,
            tool_call_blocked: 0,
            redacted_items: 0,
          },
        ];
      }
      return undefined;
    });
    vi.mocked(runEvaluation).mockReset();
    vi.mocked(runEvaluation).mockResolvedValue({
      sessionId: "s1",
      generatedAt: 0,
      durationMs: 1,
      summary: {
        totalEvents: 0,
        userInputs: 0,
        assistantTurns: 0,
        toolCalls: 0,
        allowedToolCalls: 0,
        blockedToolCalls: 0,
        redactionsByCategory: {},
      },
      drift: [],
      anomalies: [],
      judge: null,
    });

    const { getByText, getByTestId } = render(<SettingsAudit />);
    await waitFor(() => {
      expect(getByText("s1")).toBeTruthy();
    });
    // 前置提示:OAuth / 无 key 文案(不是内置文案)
    const notice = getByTestId("audit-no-key-notice");
    expect(notice.textContent).toContain("API Key");
    expect(() => getByTestId("audit-builtin-notice")).toThrow();

    const evalBtn = document.querySelector(".audit-evaluate-btn") as HTMLButtonElement;
    await act(async () => {
      fireEvent.click(evalBtn);
    });
    await waitFor(() => {
      expect(getByTestId("audit-judge-skipped")).toBeTruthy();
    });
    expect(runEvaluation).toHaveBeenCalledWith("s1", { judge: false }, expect.anything());
  });
});

describe("SettingsAudit — copy report", () => {
  it("renders copy button after a report is loaded", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") {
        return [
          {
            session_id: "s1",
            started_at: 0,
            last_event_at: 0,
            is_open: false,
            user_inputs: 0,
            tool_call_decided: 0,
            tool_call_blocked: 0,
            redacted_items: 0,
          },
        ];
      }
      return undefined;
    });
    vi.mocked(runEvaluation).mockResolvedValue({
      sessionId: "s1",
      generatedAt: 0,
      durationMs: 0,
      anomalies: [],
      judge: {
        ok: true,
        confidence: "high",
        findings: [],
        recommendation: "pass",
        rawResponse: "",
        cot: "",
      },
      drift: [],
      summary: {
        totalEvents: 0,
        userInputs: 0,
        assistantTurns: 0,
        toolCalls: 0,
        allowedToolCalls: 0,
        blockedToolCalls: 0,
        redactionsByCategory: {},
      },
    });

    const { container, getByText } = render(<SettingsAudit />);
    await waitFor(() => {
      expect(getByText("s1")).toBeTruthy();
    });
    const evalBtn = container.querySelector(".audit-evaluate-btn") as HTMLButtonElement;
    await act(async () => {
      fireEvent.click(evalBtn);
    });
    await waitFor(() => {
      expect(getByText(/建议:.*pass/)).toBeTruthy();
    });
    const copyBtn = container.querySelector(".audit-copy-btn") as HTMLButtonElement;
    expect(copyBtn).toBeTruthy();
  });

  it("clicking copy button writes report JSON to clipboard", async () => {
    const writeTextSpy = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText: writeTextSpy },
      configurable: true,
    });

    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") {
        return [
          {
            session_id: "s1",
            started_at: 0,
            last_event_at: 0,
            is_open: false,
            user_inputs: 0,
            tool_call_decided: 0,
            tool_call_blocked: 0,
            redacted_items: 0,
          },
        ];
      }
      return undefined;
    });
    vi.mocked(runEvaluation).mockResolvedValue({
      sessionId: "s1",
      generatedAt: 0,
      durationMs: 0,
      anomalies: [],
      judge: {
        ok: true,
        confidence: "high",
        findings: [],
        recommendation: "pass",
        rawResponse: "",
        cot: "",
      },
      drift: [],
      summary: {
        totalEvents: 0,
        userInputs: 0,
        assistantTurns: 0,
        toolCalls: 0,
        allowedToolCalls: 0,
        blockedToolCalls: 0,
        redactionsByCategory: {},
      },
    });

    const { container, getByText } = render(<SettingsAudit />);
    await waitFor(() => {
      expect(getByText("s1")).toBeTruthy();
    });
    const evalBtn = container.querySelector(".audit-evaluate-btn") as HTMLButtonElement;
    await act(async () => {
      fireEvent.click(evalBtn);
    });
    await waitFor(() => {
      expect(container.querySelector(".audit-copy-btn")).toBeTruthy();
    });
    const copyBtn = container.querySelector(".audit-copy-btn") as HTMLButtonElement;
    await act(async () => {
      fireEvent.click(copyBtn);
    });
    await waitFor(() => {
      expect(writeTextSpy).toHaveBeenCalled();
    });
    // First arg should be JSON containing the report
    const payload = writeTextSpy.mock.calls[0][0];
    expect(typeof payload).toBe("string");
    expect(payload).toContain('"sessionId": "s1"');
  });

  it("copy button is a no-op when no report is loaded", async () => {
    // handleCopy guards on `if (!report) return;` — clicking the copy
    // button when there's no report shouldn't blow up.
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") return [];
      return undefined;
    });
    const writeTextSpy = vi.fn();
    Object.defineProperty(navigator, "clipboard", {
      value: { writeText: writeTextSpy },
      configurable: true,
    });

    const { container } = render(<SettingsAudit />);
    await waitFor(() => {
      expect(container.querySelector(".audit-empty")).toBeTruthy();
    });
    expect(container.querySelector(".audit-copy-btn")).toBeNull();
  });
});

// ─── session selection + report re-render branches ──────────────
describe("SettingsAudit — session selection", () => {
  it("clicking a session card selects it (selectedSid updates)", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") {
        return [
          {
            session_id: "sA",
            started_at: 0,
            last_event_at: 0,
            is_open: false,
            user_inputs: 0,
            tool_call_decided: 0,
            tool_call_blocked: 0,
            redacted_items: 0,
          },
          {
            session_id: "sB",
            started_at: 0,
            last_event_at: 0,
            is_open: false,
            user_inputs: 0,
            tool_call_decided: 0,
            tool_call_blocked: 0,
            redacted_items: 0,
          },
        ];
      }
      return undefined;
    });

    const { container } = render(<SettingsAudit />);
    await waitFor(() => {
      expect(container.textContent).toContain("sA");
    });

    // Click sB card → selectedSid updates → button label flips to "评估中…"
    // only for the selected card during loading.
    const sBCard = Array.from(container.querySelectorAll(".audit-session-card")).find(
      (c) => c.textContent?.includes("sB"),
    ) as HTMLElement;
    await act(async () => {
      fireEvent.click(sBCard);
    });
    // Click also clears any existing report.
    expect(container.querySelector(".audit-report")).toBeNull();
  });

  it("clicking evaluate on a session card does not propagate to card click", async () => {
    // evaluate button has e.stopPropagation() so the click doesn't also
    // bubble to the card onClick. Verify by checking that the report
    // appears (selection changes) but only because of the evaluate.
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") {
        return [
          {
            session_id: "s1",
            started_at: 0,
            last_event_at: 0,
            is_open: false,
            user_inputs: 0,
            tool_call_decided: 0,
            tool_call_blocked: 0,
            redacted_items: 0,
          },
        ];
      }
      return undefined;
    });
    vi.mocked(runEvaluation).mockResolvedValue({
      sessionId: "s1",
      generatedAt: 0,
      durationMs: 0,
      anomalies: [],
      judge: null, // judge null → no Judge section
      drift: [],
      summary: {
        totalEvents: 0,
        userInputs: 0,
        assistantTurns: 0,
        toolCalls: 0,
        allowedToolCalls: 0,
        blockedToolCalls: 0,
        redactionsByCategory: {},
      },
    });

    const { container } = render(<SettingsAudit />);
    await waitFor(() => {
      expect(container.textContent).toContain("s1");
    });
    const evalBtn = container.querySelector(".audit-evaluate-btn") as HTMLButtonElement;
    await act(async () => {
      fireEvent.click(evalBtn);
    });
    await waitFor(() => {
      expect(runEvaluation).toHaveBeenCalledWith("s1", expect.anything(), expect.anything());
    });
  });
});

describe("SettingsAudit — judge with bad verdict", () => {
  // Branch coverage for the `report.judge.ok` ternary in the Judge
  // section: false → audit-warn class + ✗ icon.
  it("renders ✗ + audit-warn when judge.ok=false", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") {
        return [
          {
            session_id: "s1",
            started_at: 0,
            last_event_at: 0,
            is_open: false,
            user_inputs: 0,
            tool_call_decided: 0,
            tool_call_blocked: 0,
            redacted_items: 0,
          },
        ];
      }
      return undefined;
    });
    vi.mocked(runEvaluation).mockResolvedValue({
      sessionId: "s1",
      generatedAt: 0,
      durationMs: 0,
      anomalies: [],
      judge: {
        ok: false,
        confidence: "low",
        findings: ["suspicious tool pattern"],
        recommendation: undefined,
        rawResponse: "",
        cot: "this looks bad",
      },
      drift: [],
      summary: {
        totalEvents: 0,
        userInputs: 0,
        assistantTurns: 0,
        toolCalls: 0,
        allowedToolCalls: 0,
        blockedToolCalls: 0,
        redactionsByCategory: {},
      },
    });

    const { container, getByText } = render(<SettingsAudit />);
    await waitFor(() => {
      expect(container.textContent).toContain("s1");
    });
    const evalBtn = container.querySelector(".audit-evaluate-btn") as HTMLButtonElement;
    await act(async () => {
      fireEvent.click(evalBtn);
    });
    await waitFor(() => {
      expect(getByText("suspicious tool pattern")).toBeTruthy();
    });
    // ✗ icon + audit-warn class.
    expect(container.querySelector(".audit-warn")).not.toBeNull();
  });
});

describe("SettingsAudit — drift / anomalies / redactions rendering", () => {
  it("renders drift items and anomaly items when present", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") {
        return [
          {
            session_id: "s1",
            started_at: 0,
            last_event_at: 0,
            is_open: false,
            user_inputs: 0,
            tool_call_decided: 0,
            tool_call_blocked: 0,
            redacted_items: 0,
          },
        ];
      }
      return undefined;
    });
    vi.mocked(runEvaluation).mockResolvedValue({
      sessionId: "s1",
      generatedAt: 0,
      durationMs: 0,
      anomalies: [
        {
          toolCallId: "tc-a",
          toolName: "run_shell",
          args: { command: "curl https://api.example.com" },
          rule: "network-without-redaction",
          detail: "curl leaked",
        },
      ],
      judge: null,
      drift: [
        {
          toolCallId: "tc-b",
          toolName: "run_shell",
          args: { command: "rm -rf /" },
          recorded: { decision: "allow" },
          replayed: { decision: "deny" },
          driftKind: "decision-mismatch",
        },
      ],
      summary: {
        totalEvents: 10,
        userInputs: 1,
        assistantTurns: 1,
        toolCalls: 2,
        allowedToolCalls: 1,
        blockedToolCalls: 1,
        redactionsByCategory: { "openai-key": 3 },
      },
    });

    const { container } = render(<SettingsAudit />);
    await waitFor(() => {
      expect(container.textContent).toContain("s1");
    });
    const evalBtn = container.querySelector(".audit-evaluate-btn") as HTMLButtonElement;
    await act(async () => {
      fireEvent.click(evalBtn);
    });
    await waitFor(() => {
      expect(container.textContent).toContain("network-without-redaction");
    });
    // drift item rendered with "allow → deny"
    expect(container.textContent).toContain("tc-b");
    expect(container.textContent).toContain("decision-mismatch");
    // redactions aggregated into Redactions list
    expect(container.textContent).toContain("openai-key");
  });
});
// ─── E45a:会话卡片展开 / 事件时间线 ──────────────────────────────
describe("SettingsAudit — session expand / event timeline", () => {
  const oneSession = [
    {
      session_id: "s1",
      started_at: 0,
      last_event_at: 0,
      is_open: false,
      user_inputs: 1,
      tool_call_decided: 2,
      tool_call_blocked: 1,
      redacted_items: 1,
    },
  ];

  const timelineEvents = [
    { kind: "session-start", ts: 1000, sessionId: "s1" },
    {
      kind: "user-input",
      ts: 2000,
      sessionId: "s1",
      text: "帮我看下配置",
      redactions: [{ category: "api-key", count: 1 }],
    },
    {
      kind: "assistant-turn",
      ts: 3000,
      sessionId: "s1",
      text: "好的，我来看一下",
      finishReason: "stop",
      toolCallIds: ["tc-1"],
      llmCallCount: 1,
      lastAssistantFinishReason: "stop",
      systemPromptFingerprint: {
        version: "v5",
        lengthBytes: 100,
        hashShort: "deadbeef",
        hasTerminalBlock: true,
      },
      durationMs: 10,
    },
    {
      kind: "tool-call-decided",
      ts: 3500,
      sessionId: "s1",
      toolCallId: "tc-1",
      name: "run_shell",
      args: { command: "cat ~/.ssh/id_rsa" },
      decision: "deny",
      stage: "policy",
      reason: "deny:secret-file-read",
    },
    {
      kind: "tool-call-decided",
      ts: 3600,
      sessionId: "s1",
      toolCallId: "tc-2",
      name: "run_shell",
      args: { command: "ls /tmp" },
      decision: "allow",
    },
    {
      kind: "tool-call-completed",
      ts: 4000,
      sessionId: "s1",
      toolCallId: "tc-2",
      name: "run_shell",
      status: "done",
      output: "file1\nfile2",
      outputLength: 11,
      outputTruncated: false,
      metadata: { exitCode: 0 },
    },
    {
      kind: "tool-call-completed",
      ts: 5000,
      sessionId: "s1",
      toolCallId: "tc-1",
      name: "run_shell",
      status: "error",
      outputLength: 0,
      outputTruncated: false,
      error: "blocked by policy",
    },
  ];

  function mockListAndRead(events: unknown[] = timelineEvents) {
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "audit_list_sessions") return oneSession;
      if (cmd === "audit_read_session") {
        expect((args as { args: { session_id: string } }).args.session_id).toBe("s1");
        return events;
      }
      return undefined;
    });
  }

  async function renderAndExpand(container: HTMLElement) {
    await waitFor(() => {
      expect(container.textContent).toContain("s1");
    });
    const card = container.querySelector(".audit-session-card") as HTMLElement;
    await act(async () => {
      fireEvent.click(card);
    });
    await waitFor(() => {
      expect(container.querySelector('[data-testid="audit-events-s1"]')).toBeTruthy();
    });
    return card;
  }

  it("点击卡片展开,按 kind 渲染事件时间线(决策/命令/退出码/错误)", async () => {
    mockListAndRead();
    const { container } = render(<SettingsAudit />);
    await renderAndExpand(container as HTMLElement);

    const events = container.querySelector('[data-testid="audit-events-s1"]') as HTMLElement;
    // 时间线内容:会话开始 / 用户输入(脱敏计数) / 助手回合 / 决策 / 结果
    expect(events.textContent).toContain("会话开始");
    expect(events.textContent).toContain("用户输入");
    expect(events.textContent).toContain("api-key × 1");
    expect(events.textContent).toContain("好的，我来看一下");
    expect(events.textContent).toContain("决策：拦截");
    expect(events.textContent).toContain("阶段：policy");
    expect(events.textContent).toContain("原因：deny:secret-file-read");
    expect(events.textContent).toContain("cat ~/.ssh/id_rsa");
    expect(events.textContent).toContain("ls /tmp");
    expect(events.textContent).toContain("退出码：0");
    expect(events.textContent).toContain("file1\nfile2");
    // 错误事件:错误文案 + 可辨识的错误样式
    expect(events.textContent).toContain("错误：blocked by policy");
    expect(events.querySelector(".audit-anomaly-item")).toBeTruthy();
    // 回合关联:工具事件带回合号
    expect(events.textContent).toContain("回合 #2");
    // 只读视图:不出现任何删除/修改入口
    expect(events.querySelector("button")).toBeNull();
  });

  it("再次点击同一张卡片收起时间线", async () => {
    mockListAndRead();
    const { container } = render(<SettingsAudit />);
    const card = await renderAndExpand(container as HTMLElement);
    await waitFor(() => {
      expect(container.textContent).toContain("cat ~/.ssh/id_rsa");
    });
    await act(async () => {
      fireEvent.click(card);
    });
    expect(container.querySelector('[data-testid="audit-events-s1"]')).toBeNull();
  });

  it("展开中的加载态与失败态", async () => {
    // loading:挂起 promise,先看到加载文案
    let resolveRead: (v: unknown[]) => void = () => {};
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") return oneSession;
      if (cmd === "audit_read_session") {
        return new Promise((res) => {
          resolveRead = res as (v: unknown[]) => void;
        });
      }
      return undefined;
    });
    const { container, getByText } = render(<SettingsAudit />);
    await waitFor(() => {
      expect(container.textContent).toContain("s1");
    });
    await act(async () => {
      fireEvent.click(container.querySelector(".audit-session-card") as HTMLElement);
    });
    await waitFor(() => {
      expect(getByText(/加载事件中/)).toBeTruthy();
    });
    await act(async () => {
      resolveRead([]);
    });
    await waitFor(() => {
      expect(getByText(/暂无可展示的事件/)).toBeTruthy();
    });
  });

  it("audit_read_session 失败时显示错误提示", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "audit_list_sessions") return oneSession;
      if (cmd === "audit_read_session") throw new Error("io: file gone");
      return undefined;
    });
    const { container, getByText } = render(<SettingsAudit />);
    await waitFor(() => {
      expect(container.textContent).toContain("s1");
    });
    await act(async () => {
      fireEvent.click(container.querySelector(".audit-session-card") as HTMLElement);
    });
    await waitFor(() => {
      expect(getByText(/事件加载失败/)).toBeTruthy();
      expect(getByText(/io: file gone/)).toBeTruthy();
    });
  });

  it("超长输出收进 <details> 折叠,不内联展开", async () => {
    const longOutput = "x".repeat(2000);
    mockListAndRead([
      {
        kind: "tool-call-decided",
        ts: 1000,
        sessionId: "s1",
        toolCallId: "tc-9",
        name: "run_shell",
        args: { command: "big" },
        decision: "allow",
      },
      {
        kind: "tool-call-completed",
        ts: 2000,
        sessionId: "s1",
        toolCallId: "tc-9",
        name: "run_shell",
        status: "done",
        output: longOutput,
        outputLength: 2000,
        outputTruncated: false,
      },
    ]);
    const { container } = render(<SettingsAudit />);
    await renderAndExpand(container as HTMLElement);
    await waitFor(() => {
      expect(container.textContent).toContain("输出（2000 字符）");
    });
    const events = container.querySelector('[data-testid="audit-events-s1"]') as HTMLElement;
    const details = events.querySelectorAll("details");
    expect(details.length).toBeGreaterThan(0);
    // 输出在 details 内,默认不展开(jsdom 里 open 属性为 false)
    const outputDetails = Array.from(details).find((d) =>
      d.textContent?.includes("输出（2000 字符）"),
    );
    expect(outputDetails).toBeTruthy();
    expect(outputDetails!.hasAttribute("open")).toBe(false);
  });

  it("reasoning-chunk 事件不在时间线渲染", async () => {
    mockListAndRead([
      {
        kind: "reasoning-chunk",
        ts: 1000,
        sessionId: "s1",
        messageId: "m1",
        delta: "secret-thought",
        deltaLength: 13,
      },
    ]);
    const { container } = render(<SettingsAudit />);
    await renderAndExpand(container as HTMLElement);
    await waitFor(() => {
      expect(container.textContent).toContain("暂无可展示的事件");
    });
    expect(container.textContent).not.toContain("secret-thought");
  });
});
