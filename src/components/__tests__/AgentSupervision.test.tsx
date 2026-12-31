import { afterEach, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { invokeMock, setTestLocale } from "../../test/setup";
import type { ObservationFeedInstance } from "../../lib/agentObservation";
import { useAuth, type EntitlementSnapshot } from "../../lib/auth";
import { useStore } from "../../lib/store";
import { startSupervision } from "../../lib/supervision";
import { AgentSupervision, SupervisorReports } from "../AgentSupervision";

afterEach(() => {
  useStore.setState({ codingMode: false, chatSessionId: "" });
  useAuth.setState({ snapshot: null });
});

it("follows a selected instance and displays a read-only report in the owning Chat", async () => {
  const instance: ObservationFeedInstance = {
    pane_id: "pane-1",
    agent_id: "codex",
    session_id: "pty-original",
    generation: "42:17",
    projection: {} as NonNullable<ObservationFeedInstance["projection"]>,
  };
  let active = false;
  invokeMock.mockImplementation(async (command) => {
    if (command === "supervision_follow") active = true;
    if (command === "supervision_snapshot") {
      return active ? {
        instances: [{
          id: "relation-1", pane_id: "pane-1", generation: "42:17", status: "active", issue: null,
        }],
        reports: [{
          instance_ref: "relation-1", task_revision: "1", observation_revision: "7",
          expires_at_ms: Date.now() + 60_000, facts: ["Agent 正在等待输入"],
          inference: "输入可能需要人工确认", blocker: null, next_step: null,
          user_action: "<button>供应商原文</button>",
        }],
      } : { instances: [], reports: [] };
    }
  });
  const stop = startSupervision();
  useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
  useStore.setState({
    codingMode: true, chatSessionId: "session_a",
    activeModelId: "p_agent:fixture",
    modelProfiles: [{
      id: "p_agent:fixture", kind: "byok", name: "Fixture model", baseUrl: "https://fixture.invalid",
      model: "fixture", reasoningModel: "", thinking: false, maxContextMessages: 8,
    }],
  });
  await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("supervision_session_set", { sessionId: "session_a" }));
  render(<><AgentSupervision instance={instance} /><SupervisorReports /></>);
  fireEvent.click(screen.getByRole("button", { name: "跟进此实例" }));
  fireEvent.change(screen.getByLabelText("任务摘要（可选）"), { target: { value: "排查测试失败" } });
  fireEvent.change(screen.getByLabelText("总 token 上限"), { target: { value: "250000" } });
  fireEvent.change(screen.getByLabelText("总费用上限（美元）"), { target: { value: "2" } });
  fireEvent.change(screen.getByLabelText("输入费率上限（美元／百万 token）"), { target: { value: "0.2" } });
  fireEvent.change(screen.getByLabelText("输出费率上限（美元／百万 token）"), { target: { value: "0.4" } });
  fireEvent.click(screen.getByRole("button", { name: "授权只读跟进" }));
  expect(await screen.findByText("正在跟进此实例")).toBeTruthy();
  expect(invokeMock).toHaveBeenCalledWith("supervision_follow", { args: {
    session_id: "session_a", pane_id: "pane-1", agent_id: "codex", pty_session_id: "pty-original",
    generation: "42:17", provider_id: "p_agent", model_id: "fixture", task: "排查测试失败",
    max_tokens: 250_000, max_nanousd: 2_000_000_000,
    input_nanousd_per_token: 200, output_nanousd_per_token: 400, locale: "zh-CN",
  } });
  const report = await screen.findByText("Supervisor 汇报");
  fireEvent.click(report);
  expect(screen.getByText("Agent 正在等待输入")).toBeTruthy();
  expect(screen.getByText("输入可能需要人工确认")).toBeTruthy();
  expect(screen.getByText("<button>供应商原文</button>")).toBeTruthy();
  expect(screen.queryByRole("button", { name: "供应商原文" })).toBeNull();

  act(() => useStore.setState({ codingMode: false }));
  expect(screen.queryByText("Supervisor 汇报")).toBeNull();
  await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("supervision_session_set", { sessionId: null }));
  stop();
});

it("renders multiple reports sharing instance_ref and observation_revision without duplicate key warnings", async () => {
  const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
  try {
    invokeMock.mockImplementation(async (command) => {
      if (command === "supervision_snapshot") {
        return {
          instances: [],
          reports: [
            {
              instance_ref: "relation-1", task_revision: "1", observation_revision: "7",
              expires_at_ms: Date.now() + 60_000, facts: ["首次汇报"],
              inference: null, blocker: null, next_step: null, user_action: null,
            },
            {
              instance_ref: "relation-1", task_revision: "1", observation_revision: "7",
              expires_at_ms: Date.now() + 60_000, facts: ["手动复查汇报"],
              inference: null, blocker: null, next_step: null, user_action: null,
            },
          ],
        };
      }
    });
    const stop = startSupervision();
    useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
    useStore.setState({
      codingMode: true, chatSessionId: "session_a",
    });
    render(<SupervisorReports />);
    expect(await screen.findByText("首次汇报")).toBeTruthy();
    expect(await screen.findByText("手动复查汇报")).toBeTruthy();
    const dupKeyErrors = errSpy.mock.calls.filter((args) => args.some((a) => String(a).includes("same key")));
    expect(dupKeyErrors).toHaveLength(0);
    stop();
  } finally {
    errSpy.mockRestore();
  }
});

it("disables detached stop button while pending and clears failed alert on retry", async () => {
  let rejectFirst!: (reason: Error) => void;
  let resolveSecond!: () => void;
  let stopCalls = 0;
  let stopped = false;
  invokeMock.mockImplementation(async (command) => {
    if (command === "supervision_snapshot") {
      return {
        instances: stopped ? [] : [{
          id: "relation-detached", pane_id: null, generation: null, status: "needs_reconcile", issue: null,
        }],
        reports: [],
      };
    }
    if (command === "supervision_stop") {
      stopCalls += 1;
      if (stopCalls === 1) return new Promise<void>((_, reject) => { rejectFirst = reject; });
      return new Promise<void>((resolve) => { stopped = true; resolveSecond = resolve; });
    }
  });
  const stop = startSupervision();
  useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
  useStore.setState({
    codingMode: true, chatSessionId: "session_a",
  });
  const { unmount } = render(<SupervisorReports />);
  const stopBtn = await screen.findByRole("button", { name: "停止跟进" });

  fireEvent.click(stopBtn);
  expect(stopBtn).toBeDisabled();
  fireEvent.click(stopBtn);
  await waitFor(() => expect(stopCalls).toBe(1));

  await act(async () => rejectFirst(new Error("stop_failed")));
  expect(await screen.findByRole("alert")).toBeTruthy();
  expect(stopBtn).toBeEnabled();

  fireEvent.click(stopBtn);
  expect(screen.queryByRole("alert")).toBeNull();
  expect(stopBtn).toBeDisabled();
  await waitFor(() => expect(stopCalls).toBe(2));

  await act(async () => resolveSecond());
  await waitFor(() => expect(screen.queryByRole("button", { name: "停止跟进" })).toBeNull());
  unmount();
  stop();
});

it.each(["zh-CN", "en"] as const)("监督汇报在 %s 中显示类型化事实和来源", async (locale) => {
  setTestLocale(locale);
  invokeMock.mockImplementation(async (command) => {
    if (command === "supervision_snapshot") {
      return {
        instances: [],
        reports: [{
          instance_ref: "relation-typed", task_revision: "2", observation_revision: "5",
          expires_at_ms: Date.now() + 60_000,
          facts: ['{"activity":"running","source":"native_and_screen"}'],
          display_facts: {
            activity: "running", turn: "running",
            permission: ["unknown", 0], input: ["unknown", 0], background: ["unknown", 0],
            health: { screen: "fresh", native_hook: "fresh" }, conflict: false,
            source: "native_and_screen",
          },
          inference: null, blocker: null, next_step: null, user_action: null,
        }],
      };
    }
  });
  useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
  useStore.setState({
    codingMode: true, chatSessionId: "session_a",
  });
  const stop = startSupervision();
  try {
    const { container } = render(<SupervisorReports />);
    const expected = locale === "en" ? /Running.*Agent report.*Terminal screen/ : /执行中.*Agent 报告.*终端屏幕/;
    expect(await screen.findByText(expected)).toBeTruthy();
    expect(container).not.toHaveTextContent('{"activity":');
  } finally {
    stop();
    setTestLocale("zh-CN");
  }
});

it("displays full model identity and resets confirmation when switching activeModelId", async () => {
  useAuth.setState({ snapshot: { user_id: "viewer" } as EntitlementSnapshot });
  useStore.setState({
    codingMode: true,


    chatSessionId: "session_a",
    activeModelId: "p_a:model-one",
    modelProfiles: [
      {
        id: "p_a:model-one", kind: "byok", name: "Provider A", baseUrl: "https://a.invalid",
        model: "model-one", reasoningModel: "", thinking: false, maxContextMessages: 8,
      },
      {
        id: "p_b:model-two", kind: "byok", name: "Provider B", baseUrl: "https://b.invalid",
        model: "model-two", reasoningModel: "", thinking: false, maxContextMessages: 8,
      },
    ],
  });
  const instance: ObservationFeedInstance = {
    pane_id: "pane-switch",
    agent_id: "codex",
    session_id: "pty-switch",
    generation: "10:1",
    projection: {} as NonNullable<ObservationFeedInstance["projection"]>,
  };
  invokeMock.mockImplementation(async (command) => {
    if (command === "supervision_snapshot") return { instances: [], reports: [] };
    return undefined;
  });
  const stop = startSupervision();
  try {
    render(<AgentSupervision instance={instance} />);
    const followBtn = screen.getByRole("button", { name: "跟进此实例" });
    fireEvent.click(followBtn);
    expect(screen.getByText(/Provider A \(model-one\)/)).toBeInTheDocument();
    fireEvent.change(screen.getByLabelText("总 token 上限"), { target: { value: "1000" } });

    act(() => {
      useStore.setState({ activeModelId: "p_b:model-two" });
    });
    // 切换模型后表单收起，必须重新展开确认新模型及预算
    await waitFor(() => expect(screen.queryByRole("button", { name: "授权只读跟进" })).toBeNull());
    expect(followBtn).toHaveAttribute("aria-expanded", "false");

    fireEvent.click(followBtn);
    expect(screen.getByText(/Provider B \(model-two\)/)).toBeInTheDocument();
    expect((screen.getByLabelText("总 token 上限") as HTMLInputElement).value).toBe("");
  } finally {
    stop();
  }
});
