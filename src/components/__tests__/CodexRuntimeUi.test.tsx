import { selectThreadWorkContext } from "../../lib/coordinationThreadContext";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, screen, fireEvent, waitFor, act } from "@testing-library/react";
import { Composer } from "../Composer";
import { ChatWorkspacePicker } from "../ChatWorkspacePicker";
import { SettingsExecution } from "../SettingsExecution";
import { ModelSwitcher } from "../ModelSwitcher";
import {
  AppNavigationContext,
  type AppNavigationController,
} from "../AppNavigation";
import {
  useStore,
  builtinModelProfile,
  type ModelProfile,
} from "../../lib/store";
import { useChatModels } from "../../lib/chatModels";
import { useAuth, type EntitlementSnapshot } from "../../lib/auth";
import { runAgent, type RunAgentOutcome } from "../../lib/llm";
import { resumeChat } from "../../lib/resumeChat";
import type { ModelProvider } from "../../lib/modelLibrary";
import {
  formatCodexRuntimeError,
  type CodexModelCompatEntry,
  type CodexRuntimeStatus,
} from "../../lib/codexRuntime";
import { clearAllToasts } from "../../lib/toast";
import {
  invokeMock,
  listenMock,
  setTestLocale,
  toastErrorMock,
  toastWarningMock,
} from "../../test/setup";
import i18n from "i18next";
import {
  __resetAgentTaskStateForTests,
  ensureAgentTaskListener,
  setAgentTaskCommand,
  startAgentTask,
} from "../../lib/agentTaskState";

const CATALOG_DIR = resolve(__dirname, "../../../public/locales");

const account: EntitlementSnapshot = {
  user_id: "account-a", provider: "wechat", nickname: null, email: null,
  plan: "monthly", status: "active", has_access: true, trial_started_at: null,
  // 有效订阅:到期时间在未来(发送前会复核付费身份,缺到期时间视为未付费)。
  trial_expires_at: null,
  subscription_expires_at: new Date(Date.now() + 30 * 86_400_000).toISOString(),
  verified_at: "2026-12-01T00:00:00Z",
};

function loadJson(locale: "zh-CN" | "en", ns: "common" | "chat" | "settings"): Record<string, unknown> {
  return JSON.parse(
    readFileSync(resolve(CATALOG_DIR, locale, `${ns}.json`), "utf8"),
  ) as Record<string, unknown>;
}

function walk(obj: Record<string, unknown>, path: string): unknown {
  return path.split(".").reduce<unknown>((acc, seg) => {
    if (acc && typeof acc === "object" && seg in (acc as Record<string, unknown>)) {
      return (acc as Record<string, unknown>)[seg];
    }
    return undefined;
  }, obj);
}

function placeholders(text: string): string[] {
  return [...text.matchAll(/\{\{(\w+)\}\}/g)].map((m) => m[1]!).sort();
}

function byokProfile(
  providerId: string,
  providerName: string,
  model: string,
): ModelProfile {
  return {
    id: `${providerId}:${model}`,
    kind: "byok",
    name: providerName,
    baseUrl: "https://example.test/v1",
    model,
    reasoningModel: "",
    thinking: false,
    maxContextMessages: 50,
  };
}

function makeNavigation(
  navigate = vi.fn(async () => true),
): AppNavigationController {
  return {
    location: { kind: "settings", page: "execution" },
    lastSettings: { kind: "settings", page: "execution" },
    returnOrigin: undefined,
    backLocation: undefined,
    notice: undefined,
    navigate,
    back: vi.fn(async () => true),
    registerDraft: vi.fn(() => () => {}),
    confirmLeave: vi.fn(async () => true),
  };
}

const SAMPLE_STATUS_BASE: CodexRuntimeStatus = {
  available: false,
  reason_code: "platform_unsupported",
  platform_supported: false,
  sidecar_verified: false,
  gateway_running: false,
  active_domains: 0,
  max_domains: 3,
  pinned_version: "codex-cli 0.169.0+kaya.p0.1",
};

const SAMPLE_COMPAT: CodexModelCompatEntry[] = [
  {
    provider_id: "builtin",
    model_id: "builtin",
    is_builtin: true,
    status: "limited",
    reason_code: "adapter_responses_to_chat",
    usable_in_codex: true,
  },
  {
    provider_id: "p_ds",
    model_id: "deepseek-v4.1-flash",
    is_builtin: false,
    status: "verified",
    reason_code: "verified_native_responses",
    usable_in_codex: true,
  },
  {
    provider_id: "p_qwen",
    model_id: "qwen-max",
    is_builtin: false,
    status: "limited",
    reason_code: "adapter_responses_to_chat",
    usable_in_codex: true,
  },
  {
    provider_id: "p_openai",
    model_id: "gpt-5.4-mini",
    is_builtin: false,
    status: "unverified",
    reason_code: "unverified_responses_model",
    usable_in_codex: true,
  },
  {
    provider_id: "p_anth",
    model_id: "claude-sonnet-4-5",
    is_builtin: false,
    status: "unsupported",
    reason_code: "anthropic_only_unsupported",
    usable_in_codex: false,
  },
];

const ALL_PROFILES: ModelProfile[] = [
  builtinModelProfile(),
  byokProfile("p_ds", "DeepSeek", "deepseek-v4.1-flash"),
  byokProfile("p_qwen", "Qwen", "qwen-max"),
  byokProfile("p_openai", "OpenAI", "gpt-5.4-mini"),
  byokProfile("p_anth", "Anthropic", "claude-sonnet-4-5"),
];

beforeEach(() => {
  localStorage.clear();
  clearAllToasts();
  toastWarningMock.mockClear();
  toastErrorMock.mockClear();
  setTestLocale("zh-CN");
  useAuth.setState({ snapshot: account });
  useStore.setState({
    agentTarget: null,
    pendingHandoffSummary: null,
    pendingChatThread: null,

    llmStreaming: false,
    shellAlive: true,
    chatSessionId: "sess_ui_test",
    currentConversationId: "conv_initial",
    modelProfiles: ALL_PROFILES,
    modelLibraryProviders: [],
    activeModelId: "builtin",
    builtinChatModel: "",
  });
  useChatModels.setState({
    status: "idle",
    models: [],
    fetchedAt: 0,
    failures: 0,
    nextRetryAt: 0,
  });
});

it("项目读取失败时可以在顶栏直接重试，不会改变工作目录", async () => {
  useStore.setState({ chatWorkspace: null });
  const project = { project_id: "repo", revision: "1", grant_revision: "2", directory_id: "10:123", canonical_root: "/tmp/repo" };
  invokeMock.mockRejectedValueOnce(new Error("offline")).mockResolvedValue([project]);
  render(<ChatWorkspacePicker disabled={false} />);
  fireEvent.click(await screen.findByRole("button", { name: "无法读取项目，请重试" }));
  expect(await screen.findByRole("option", { name: project.canonical_root })).toBeInTheDocument();
  expect(screen.getByTestId("chat-workspace")).toHaveValue("");
  expect(useStore.getState().chatWorkspace).toBeNull();
});

describe("Composer — system Codex", () => {
  it.each(["zh-CN", "en"] as const)("恢复首发被拒时显示本地化原因，撤回气泡并保留草稿 (%s)", async (locale) => {
    setTestLocale(locale);
    useStore.getState().setActiveModel(ALL_PROFILES[1]!.id, "");
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_runtime_status") return { ...SAMPLE_STATUS_BASE, available: true, reason_code: "ready" };
      if (cmd === "codex_open_session") return { conversation_id: "original", resume_fingerprint: "ab".repeat(32), messages: [] };
      if (cmd === "llm_chat") throw "codex_runtime:session_unavailable";
    });
    await resumeChat("s_original", 123);
    render(<Composer onSend={(userText) => runAgent({ userText })} onStop={vi.fn()} disabled={false} />);
    const input = screen.getByTestId("composer-input");
    fireEvent.change(input, { target: { value: "continue this task" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(useStore.getState().messages).toMatchObject([
      { role: "system", kind: "warning", content: i18n.t("chat:commands.resumeUnavailable") },
    ]));
    expect(input).toHaveValue("continue this task");
    expect(useStore.getState().currentConversationId).toBe("original");
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "llm_chat")).toHaveLength(1);
  });

  it("keeps the model switcher and omits the workspace from the composer", () => {
    invokeMock.mockResolvedValue([]);
    render(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />);
    expect(screen.queryByTestId("composer-runtime-switcher")).toBeNull();
    expect(screen.queryByTestId("composer-runtime-kaya")).toBeNull();
    expect(screen.getByTestId("model-switcher-btn")).toBeInTheDocument();
    expect(screen.queryByTestId("chat-workspace")).toBeNull();
  });

  it("recovers a stopped gateway on send and delivers the draft cleanly", async () => {
    let gatewayRunning = false;
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "codex_runtime_status") {
        return gatewayRunning
          ? {
              ...SAMPLE_STATUS_BASE,
              available: true,
              reason_code: "ready",
              platform_supported: true,
              sidecar_verified: true,
              gateway_running: true,
            }
          : {
              ...SAMPLE_STATUS_BASE,
              available: false,
              reason_code: "gateway_unavailable",
              platform_supported: true,
              sidecar_verified: true,
              gateway_running: false,
            };
      }
      if (cmd === "gateway_set_enabled") {
        expect(args).toEqual({ args: { enabled: true } });
        gatewayRunning = true;
        return { running: true, app_enabled: true };
      }
      return [];
    });
    const onSend = vi.fn().mockResolvedValue("started");
    render(<Composer onSend={onSend} onStop={vi.fn()} disabled={false} />);
    const input = screen.getByTestId("composer-input");
    fireEvent.change(input, { target: { value: "draft" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(onSend).toHaveBeenCalledExactlyOnceWith("draft", []));
    await waitFor(() => expect(input).toHaveValue(""));
    expect(toastWarningMock).not.toHaveBeenCalled();
    expect(invokeMock).toHaveBeenCalledWith("gateway_set_enabled", { args: { enabled: true } });
    expect(
      invokeMock.mock.calls.filter(([cmd]) => cmd === "codex_runtime_status"),
    ).toHaveLength(2);
    expect(invokeMock.mock.calls.map(([cmd]) => cmd)).not.toContain("codex_runtime_prepare_switch");

    // 恢复发送后 checkingCodex 状态必须复位，可继续正常发送下一条消息。
    fireEvent.change(input, { target: { value: "follow-up" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(onSend).toHaveBeenCalledTimes(2));
    expect(onSend).toHaveBeenLastCalledWith("follow-up", []);
  });

  it.each([
    "still_unavailable",
    "owner_blocked",
    "generic_error",
  ] as const)("keeps the draft when gateway recovery fails (%s) and never starts a different runtime", async (scenario) => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_runtime_status") {
        return { ...SAMPLE_STATUS_BASE, available: false, reason_code: "gateway_unavailable" };
      }
      if (cmd === "gateway_set_enabled") {
        if (scenario === "owner_blocked") {
          throw "gateway_owner_blocked:com.kaya.dev";
        }
        if (scenario === "generic_error") {
          throw new Error("gateway_token_map_load_failed");
        }
        return { running: false, app_enabled: true };
      }
      return [];
    });
    const onSend = vi.fn();
    render(<Composer onSend={onSend} onStop={vi.fn()} disabled={false} />);
    const input = screen.getByTestId("composer-input");
    fireEvent.change(input, { target: { value: "draft" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(toastWarningMock).toHaveBeenCalled());
    const toastMessage = String(toastWarningMock.mock.calls[0]?.[0] ?? "");
    if (scenario === "owner_blocked") {
      expect(toastMessage).toContain("com.kaya.dev");
      expect(toastMessage).toContain("退出该实例");
      expect(toastMessage).not.toContain("gateway_owner_blocked");
      expect(
        invokeMock.mock.calls.filter(([cmd]) => cmd === "codex_runtime_status"),
      ).toHaveLength(1);
    } else {
      expect(toastMessage).toContain("模型网关未运行");
      expect(
        invokeMock.mock.calls.filter(([cmd]) => cmd === "codex_runtime_status"),
      ).toHaveLength(scenario === "still_unavailable" ? 2 : 1);
    }
    expect(input).toHaveValue("draft");
    expect(onSend).not.toHaveBeenCalled();
    expect(invokeMock.mock.calls.map(([cmd]) => cmd)).not.toContain("codex_runtime_prepare_switch");
  });

  it.each(["unchanged", "edited", "workspace", "changed model", "changed route", "changed vision",
    "changed headers", "catalog refresh", "cancelled", "early done", "account switch", "relogin", "auth refresh", "work item",
  ])("resumes only matching Codex installation and draft (%s)", async (scenario) => {
    __resetAgentTaskStateForTests();
    listenMock.mockClear();
    const provider: ModelProvider = {
      id: "p_ds", name: "DeepSeek", chat: null, anthropic: null,
      openai: { base_url: "https://before.example.test/v1", wire: "both" },
      models: [{ id: "deepseek-v4.1-flash" }],
      extra_headers: { "X-Project": "original", "X-Workspace": "test" },
    };
    useStore.setState({


      activeModelId: "p_ds:deepseek-v4.1-flash",
      modelLibraryProviders: [provider],
    });
    let installed = false;
    let finishInvoke: (() => void) | undefined;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_runtime_status") return {
        ...SAMPLE_STATUS_BASE,
        available: installed,
        reason_code: installed ? "ready" : "sidecar_missing",
      };
      if (cmd === "agents_install") {
        if (scenario === "early done") await new Promise<void>((resolve) => { finishInvoke = resolve; });
        return {
          operation_id: "codex-install-test",
          agent_id: "codex",
          method: "npm",
          command: "npm install -g @openai/codex",
        };
      }
      return undefined;
    });

    const onSend = vi.fn();
    render(<Composer onSend={onSend} onStop={vi.fn()} disabled={false} />);
    const input = screen.getByTestId("composer-input") as HTMLTextAreaElement;
    fireEvent.change(input, { target: { value: "draft before installation" } });
    fireEvent.keyDown(input, { key: "Enter", shiftKey: false });
    fireEvent.click(await screen.findByTestId("composer-install-codex"));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("agents_install", { agentId: "codex" }));
    expect(onSend).not.toHaveBeenCalled();
    if (scenario === "edited") fireEvent.change(input, { target: { value: "updated draft" } });
    if (scenario === "cancelled") fireEvent.click(screen.getByRole("button", { name: "取消等待" }));
    if (scenario === "work item") act(() => {
      const session = useStore.getState().chatSessionId;
      selectThreadWorkContext(session, { work_item_id: "another", expected_work_revision: 1, project_scope: [], action_scope: ["edit"] });
      selectThreadWorkContext(session, null);
    });
    if (scenario === "account switch") act(() => {
      useAuth.setState({ snapshot: { ...account, user_id: "account-b" } });
    });
    if (scenario === "relogin") act(() => {
      useAuth.setState({ snapshot: null });
      useAuth.setState({ snapshot: account });
    });
    if (scenario === "auth refresh") act(() => {
      useAuth.setState({ snapshot: { ...account, verified_at: "2026-12-01T01:00:00Z" } });
    });
    if (scenario === "workspace") act(() => {
      useStore.getState().setChatWorkspace({ project_id:"new",revision:"1",grant_revision:"1",canonical_root:"/project/new" });
      useStore.getState().setChatWorkspace(null);
    });
    if (scenario === "changed model") act(() => {
      useStore.setState({ activeModelId: "p_qwen:qwen-max" });
      useStore.setState({ activeModelId: "p_ds:deepseek-v4.1-flash" });
    });
    if (scenario === "changed route") act(() => {
      useStore.setState({ modelLibraryProviders: [{ ...provider, openai: { base_url: "https://after.example.test/v1", wire: "responses" } }] });
      useStore.setState({ modelLibraryProviders: [provider] });
    });
    if (scenario === "changed vision") act(() => {
      useStore.setState((state) => ({ modelProfiles: state.modelProfiles.map((profile) =>
        profile.id === state.activeModelId ? { ...profile, vision: "off" } : profile) }));
    });
    if (scenario === "changed headers") act(() => {
      useStore.setState({ modelLibraryProviders: [{ ...provider, extra_headers: { ...provider.extra_headers, "X-Project": "updated" } }] });
    });
    if (scenario === "catalog refresh") act(() => {
      useStore.setState((state) => ({
        modelProfiles: state.modelProfiles.map((profile) => ({ ...profile })),
        modelLibraryProviders: [{ ...provider, name: "Renamed", models: [...provider.models, { id: "unrelated" }],
          extra_headers: { "X-Workspace": "test", "X-Project": "original" } }],
      }));
    });
    const done = listenMock.mock.calls.find(([event]) => event === "agents-install")?.[1];
    expect(done).toBeDefined();
    if (scenario === "unchanged" || scenario === "early done") {
      await act(async () => {
        installed = true;
        done?.({ payload: { kind: "done", agent_id: "codex", operation_id: "different-install", success: true } });
      });
      expect(onSend).not.toHaveBeenCalled();
    }
    await act(async () => {
      installed = true;
      done?.({ payload: {
        kind: "done",
        agent_id: "codex",
        operation_id: "codex-install-test",
        success: true,
      } });
    });
    if (scenario === "early done") {
      expect(onSend).not.toHaveBeenCalled();
      await act(async () => { finishInvoke?.(); });
    }
    if (["edited", "workspace", "changed model", "changed route", "changed vision", "changed headers",
      "cancelled", "account switch", "relogin", "work item"].includes(scenario)) {
      expect(input.value).toBe(scenario === "edited" ? "updated draft" : "draft before installation");
      expect(onSend).not.toHaveBeenCalled();
    } else {
      expect(onSend).toHaveBeenCalledExactlyOnceWith("draft before installation", []);
    }
  });

  it("退出后登录原账号也不会接续退出前的 Codex 预检", async () => {
    let ready!: () => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd !== "codex_runtime_status") return [];
      await new Promise<void>((resolve) => { ready = resolve; });
      return { ...SAMPLE_STATUS_BASE, available: true, reason_code: "ready" };
    });
    const onSend = vi.fn();
    render(<Composer onSend={onSend} onStop={vi.fn()} disabled={false} />);
    const input = screen.getByTestId("composer-input");
    fireEvent.change(input, { target: { value: "预检中的草稿" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await act(async () => {
      useAuth.setState({ snapshot: null });
      useAuth.setState({ snapshot: account });
      ready();
    });
    expect(onSend).not.toHaveBeenCalled();
    expect(input).toHaveValue("预检中的草稿");
  });

  it.each(["success", "failed", "edited", "new session", "remote failed"])("clears a Codex draft only after its own start is accepted (%s)", async (scenario) => {
    if (scenario === "remote failed") useStore.setState({
      agentTarget: { tabId: "remote:dev-b:t1", agentId: "kimi-code", displayName: "Kimi Code",
        label: "Kimi Code #1", deviceId: "dev-b", deviceName: "PC", generation: "g1" },
    });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_runtime_status") return { ...SAMPLE_STATUS_BASE, available: true, reason_code: "ready" };
      return undefined;
    });
    let completeStart: (outcome: RunAgentOutcome) => void = () => {};
    const onSend = vi.fn(() => new Promise<RunAgentOutcome>((resolve) => { completeStart = resolve; }));
    render(<Composer onSend={onSend} onStop={vi.fn()} disabled={false} />);
    const input = screen.getByTestId("composer-input") as HTMLTextAreaElement;
    fireEvent.change(input, { target: { value: "draft awaiting Codex handshake" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(onSend).toHaveBeenCalledExactlyOnceWith("draft awaiting Codex handshake", []));
    expect(invokeMock).toHaveBeenCalledWith("codex_runtime_status", undefined);
    expect(input.value).toBe("draft awaiting Codex handshake");
    if (scenario === "edited") fireEvent.change(input, { target: { value: "new text" } });
    if (scenario === "new session") act(() => { useStore.setState({ chatSessionId: "other-session" }); });
    await act(async () => { completeStart(scenario.endsWith("failed") ? "failed" : "started"); });
    expect(input.value).toBe(scenario === "success" ? "" : scenario === "edited" ? "new text" : "draft awaiting Codex handshake");
  });

  it.each(["already running", "preparing", "already completed"])("joins the Settings Codex installation while Chat preflights (%s)", async (phase) => {
    __resetAgentTaskStateForTests();
    listenMock.mockClear();
    let installed = false;
    let finishAgentList: (() => void) | undefined;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "agents_list") {
        await new Promise<void>((resolve) => { finishAgentList = resolve; });
        return { agents: [] };
      }
      if (cmd === "codex_runtime_status") return {
        ...SAMPLE_STATUS_BASE,
        available: installed,
        reason_code: installed ? "ready" : "sidecar_missing",
      };
      return undefined;
    });
    const onSend = vi.fn();
    render(<Composer onSend={onSend} onStop={vi.fn()} disabled={false} />);
    let ticket: symbol | null = null;
    if (phase === "already running") act(() => { ticket = startAgentTask("codex", "install"); });
    const input = screen.getByTestId("composer-input");
    fireEvent.change(input, { target: { value: "resume shared install" } });
    fireEvent.keyDown(input, { key: "Enter" });
    const button = await screen.findByTestId("composer-install-codex");
    if (phase === "already running") {
      expect(button).toBeDisabled();
      await act(async () => {
        // 模拟 App 启动时已为设置页建立事件监听。
        await ensureAgentTaskListener();
      });
    } else {
      fireEvent.click(button);
      await waitFor(() => expect(finishAgentList).toBeTypeOf("function"));
      act(() => { ticket = startAgentTask("codex", "install"); });
    }
    const done = listenMock.mock.calls.find(([event]) => event === "agents-install")?.[1];
    expect(ticket).not.toBeNull();
    const complete = () => {
      installed = true;
      done?.({ payload: { kind: "done", agent_id: "codex", operation_id: "settings-install", success: true } });
    };
    const confirm = () => setAgentTaskCommand("codex", ticket!, "npm install codex", "settings-install");
    if (phase === "already completed") {
      act(() => { confirm(); complete(); });
    }
    await act(async () => { finishAgentList?.(); });
    if (phase !== "already completed") {
      act(complete);
      expect(onSend).not.toHaveBeenCalled();
      act(confirm);
    }
    await waitFor(() => expect(onSend).toHaveBeenCalledExactlyOnceWith("resume shared install", []));
    expect(invokeMock).not.toHaveBeenCalledWith("agents_install", expect.anything());
  });

  it.each(["list", "update"])("Codex 安装冲突时保留草稿并说明如何处理（%s）", async (stage) => {
    __resetAgentTaskStateForTests();
    const conflict = "codex_install_conflict";
    const navigation = makeNavigation();
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_runtime_status") return { ...SAMPLE_STATUS_BASE, reason_code: "sidecar_hash_mismatch" };
      if (cmd === "agents_list") return { agents: [{
        id: "codex", installed: true, can_update: stage === "update",
        codex_update_error: stage === "list" ? conflict : undefined,
      }] };
      if (cmd === "agents_update") throw new Error(conflict);
    });
    const onSend = vi.fn();
    render(<AppNavigationContext.Provider value={navigation}>
      <Composer onSend={onSend} onStop={vi.fn()} disabled={false} />
    </AppNavigationContext.Provider>);
    const input = screen.getByTestId("composer-input");
    fireEvent.change(input, { target: { value: "保留草稿" } });
    fireEvent.keyDown(input, { key: "Enter" });
    fireEvent.click(await screen.findByTestId("composer-update-codex"));
    await waitFor(() => expect(toastErrorMock).toHaveBeenCalledWith(expect.stringContaining("安装来源")));
    expect(input).toHaveValue("保留草稿");
    expect(onSend).not.toHaveBeenCalled();
    if (stage === "list") {
      expect(navigation.navigate).toHaveBeenCalledWith({ kind: "settings", page: "agents", agentId: "codex" });
      expect(invokeMock.mock.calls.some(([cmd]) => cmd === "agents_update")).toBe(false);
    }
  });

  it("uses the Agent Management update action and rechecks the updated Codex", async () => {
    __resetAgentTaskStateForTests();
    listenMock.mockClear();
    let compatible = false;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "agents_list") return { agents: [{ id: "codex", installed: true, can_update: true }] };
      if (cmd === "agents_update") return {
        operation_id: "settings-update", agent_id: "codex", method: "brew", command: "brew upgrade codex",
      };
      if (cmd === "codex_runtime_prepare_switch") {
        if (!compatible) throw "codex_runtime:sidecar_hash_mismatch";
        return { conversation_id: "updated-codex", handoff_summary: null, summary_redactions: 0 };
      }
      if (cmd === "codex_runtime_status") return {
        ...SAMPLE_STATUS_BASE,
        available: compatible,
        reason_code: compatible ? "ready" : "sidecar_hash_mismatch",
      };
      return undefined;
    });
    const onSend = vi.fn();
    render(<Composer onSend={onSend} onStop={vi.fn()} disabled={false} />);
    const input = screen.getByTestId("composer-input");
      fireEvent.change(input, { target: { value: "resume after update" } });
      fireEvent.keyDown(input, { key: "Enter" });
    fireEvent.click(await screen.findByTestId("composer-update-codex"));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("agents_update", { agentId: "codex" }));
    expect(onSend).not.toHaveBeenCalled();
    const done = listenMock.mock.calls.find(([event]) => event === "agents-update")?.[1];
    await act(async () => {
      compatible = true;
      done?.({ payload: { kind: "done", agent_id: "codex", operation_id: "settings-update", success: true } });
    });
      expect(onSend).toHaveBeenCalledExactlyOnceWith("resume after update", []);
  });
});

describe("SettingsExecution — Codex status and gateway recovery", () => {
  it("refreshes the displayed Codex version after an Agent Management update", async () => {
    __resetAgentTaskStateForTests();
    listenMock.mockClear();
    await ensureAgentTaskListener();
    let version = "0.177.0";
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_runtime_status") return {
        ...SAMPLE_STATUS_BASE,
        available: true,
        reason_code: "ready",
        sidecar_verified: true,
        gateway_running: true,
        pinned_version: version,
      };
      return undefined;
    });
    render(<SettingsExecution />);
    const status = screen.getByTestId("settings-codex-runtime-status");
    await waitFor(() => expect(status).toHaveTextContent("0.177.0"));
    expect(status).toHaveTextContent("启动时验证 App Server 配置");
    const notify = listenMock.mock.calls.find(([event]) => event === "agents-update")?.[1];
    expect(notify).toBeDefined();
    await act(async () => {
      version = "0.177.1";
      notify?.({ payload: { kind: "done", agent_id: "codex", operation_id: "codex-updated", success: true } });
    });
    expect(status).toHaveTextContent("0.177.1");
  });


  it("reports runtime health without a disable switch", async () => {
    invokeMock.mockResolvedValue({ ...SAMPLE_STATUS_BASE, available:true, reason_code:"ready" });
    render(<SettingsExecution />);
    expect(screen.queryByTestId("settings-codex-runtime")).toBeNull();
    await waitFor(() => expect(screen.getByTestId("settings-codex-runtime-status")).toHaveAttribute("data-status-code","ready"));
  });

  it("renders fail-closed platform_unsupported status without gateway CTA", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_runtime_status") {
        return { ...SAMPLE_STATUS_BASE, reason_code: "platform_unsupported" };
      }
      return undefined;
    });

    render(<SettingsExecution />);
    await waitFor(() => {
      const status = screen.getByTestId("settings-codex-runtime-status");
      expect(status).toHaveAttribute("data-status-code", "platform_unsupported");
      expect(status.textContent).toContain("macOS Apple Silicon");
    });
    expect(screen.queryByTestId("settings-codex-open-gateway")).toBeNull();
  });

  it("启动路径被拦截时提示调整 PATH，不给缺失安装建议", async () => {
    invokeMock.mockImplementation(async (cmd) => cmd === "codex_runtime_status" ? {
      ...SAMPLE_STATUS_BASE, platform_supported: true, reason_code: "codex_path_blocked",
    } : undefined);
    render(<SettingsExecution />);
    await waitFor(() => {
      const status = screen.getByTestId("settings-codex-runtime-status");
      expect(status).toHaveAttribute("data-status-code", "codex_path_blocked");
      expect(status.textContent).toContain("PATH");
      expect(status.textContent).not.toContain("未找到");
    });
  });

  it("renders fail-closed sidecar_missing status without exposing local paths", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_runtime_status") {
        return {
          ...SAMPLE_STATUS_BASE,
          platform_supported: true,
          reason_code: "sidecar_missing",
        };
      }
      return undefined;
    });

    render(<SettingsExecution />);
    await waitFor(() => {
      const status = screen.getByTestId("settings-codex-runtime-status");
      expect(status).toHaveAttribute("data-status-code", "sidecar_missing");
      expect(status.textContent).toContain("Codex");
      expect(status.textContent).not.toMatch(/\/Users\/|\/Applications\//);
    });
  });

  it("renders fail-closed sidecar_hash_mismatch status without exposing local paths", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_runtime_status") {
        return {
          ...SAMPLE_STATUS_BASE,
          platform_supported: true,
          reason_code: "sidecar_hash_mismatch",
        };
      }
      return undefined;
    });

    render(<SettingsExecution />);
    await waitFor(() => {
      const status = screen.getByTestId("settings-codex-runtime-status");
      expect(status).toHaveAttribute("data-status-code", "sidecar_hash_mismatch");
      expect(status.textContent).toContain("完整性");
      expect(status.textContent).not.toMatch(/\/Users\/|\/Applications\//);
    });
  });

  it("renders gateway_unavailable guidance with inline button navigating to settings gateway page", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_runtime_status") {
        return {
          ...SAMPLE_STATUS_BASE,
          platform_supported: true,
          sidecar_verified: true,
          gateway_running: false,
          reason_code: "gateway_unavailable",
        };
      }
      return undefined;
    });

    const navigate = vi.fn(async () => true);
    render(
      <AppNavigationContext.Provider value={makeNavigation(navigate)}>
        <SettingsExecution />
      </AppNavigationContext.Provider>,
    );

    const openGw = await screen.findByTestId("settings-codex-open-gateway");
    expect(screen.getByTestId("settings-codex-runtime-status")).toHaveAttribute(
      "data-status-code",
      "gateway_unavailable",
    );
    fireEvent.click(openGw);
    expect(navigate).toHaveBeenCalledWith(
      { kind: "settings", page: "gateway" },
      { location: { kind: "settings", page: "execution" } },
    );
  });

  it("handles codex_runtime_status IPC rejection gracefully", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_runtime_status") {
        throw new Error("ipc failed");
      }
      return undefined;
    });

    render(<SettingsExecution />);
    await waitFor(() => {
      expect(screen.getByTestId("settings-codex-runtime-status")).toHaveAttribute(
        "data-status-code",
        "unavailable",
      );
    });
  });

  it("refreshes codex runtime status on focus / visibilitychange / toggle and discards stale out-of-order replies", async () => {
    let resolveSecond!: (value: CodexRuntimeStatus) => void;
    let callCount = 0;
    invokeMock.mockImplementation((cmd) => {
      if (cmd !== "codex_runtime_status") return Promise.resolve(undefined);
      callCount += 1;
      if (callCount === 1) {
        return Promise.resolve({ ...SAMPLE_STATUS_BASE, reason_code: "gateway_stopped" });
      }
      if (callCount === 2) {
        return new Promise<CodexRuntimeStatus>((resolve) => {
          resolveSecond = resolve;
        });
      }
      return Promise.resolve({
        ...SAMPLE_STATUS_BASE,
        available: true,
        reason_code: "ready",
        platform_supported: true,
        sidecar_verified: true,
        gateway_running: true,
      });
    });

    render(<SettingsExecution />);
    await waitFor(() =>
      expect(screen.getByTestId("settings-codex-runtime-status")).toHaveAttribute(
        "data-status-code",
        "gateway_stopped",
      ),
    );

    act(() => {
      window.dispatchEvent(new Event("focus"));
    });
    await waitFor(() => expect(callCount).toBe(2));

    Object.defineProperty(document, "visibilityState", { value: "visible", configurable: true });
    act(() => {
      document.dispatchEvent(new Event("visibilitychange"));
    });
    await waitFor(() =>
      expect(screen.getByTestId("settings-codex-runtime-status")).toHaveAttribute(
        "data-status-code",
        "ready",
      ),
    );

    await act(async () => {
      resolveSecond({ ...SAMPLE_STATUS_BASE, reason_code: "sidecar_missing" });
    });
    expect(screen.getByTestId("settings-codex-runtime-status")).toHaveAttribute(
      "data-status-code",
      "ready",
    );
  });

});

describe("ModelSwitcher — Codex model compatibility badges", () => {
  it("fetches compatibility in Codex mode, renders all 4 status badges, and blocks unsupported selection without changing active model", async () => {
    useStore.setState({


      activeModelId: "p_ds:deepseek-v4.1-flash",
    });
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "codex_runtime_model_compatibility") return SAMPLE_COMPAT;
      if (cmd === "codex_runtime_prepare_switch") return { conversation_id: "conv_qwen", handoff_summary: null };
      if (cmd === "secret_get") {
        const key = (args as { key?: string } | undefined)?.key;
        return key ? "sk-test" : null;
      }
      return undefined;
    });

    render(<ModelSwitcher onOpen={() => {}} onOpenSettings={() => {}} />);
    fireEvent.click(screen.getByTestId("model-switcher-btn"));

    await waitFor(() => {
      expect(
        screen.getAllByTestId("model-compat-badge").length,
      ).toBeGreaterThanOrEqual(4);
    });

    const builtinBtn = screen.getByTestId("model-item-builtin");
    expect(builtinBtn.querySelector('[data-compat-status="limited"]')?.textContent).toBe("能力受限");
    expect(builtinBtn).not.toHaveAttribute("aria-disabled", "true");
    const dsBtn = screen.getByTestId("model-item-p_ds:deepseek-v4.1-flash");
    const qwenBtn = screen.getByTestId("model-item-p_qwen:qwen-max");
    const openaiBtn = screen.getByTestId("model-item-p_openai:gpt-5.4-mini");
    const anthBtn = screen.getByTestId("model-item-p_anth:claude-sonnet-4-5");

    expect(dsBtn.querySelector('[data-compat-status="verified"]')?.textContent).toBe("已验证");
    expect(qwenBtn.querySelector('[data-compat-status="limited"]')?.textContent).toBe("能力受限");
    expect(openaiBtn.querySelector('[data-compat-status="unverified"]')?.textContent).toBe("未验证");
    expect(anthBtn.querySelector('[data-compat-status="unsupported"]')?.textContent).toBe("不支持");

    expect(anthBtn).toHaveAttribute("aria-disabled", "true");
    expect(dsBtn).not.toHaveAttribute("aria-disabled", "true");

    // Clicking unsupported items explains via warning toast and keeps active model untouched
    fireEvent.click(anthBtn);
    expect(useStore.getState().activeModelId).toBe("p_ds:deepseek-v4.1-flash");
    expect(toastWarningMock).toHaveBeenCalledTimes(1);

    // Clicking a limited (still usable_in_codex) model switches normally
    fireEvent.click(qwenBtn);
    await waitFor(() => {
      expect(useStore.getState().activeModelId).toBe("p_qwen:qwen-max");
      expect(useStore.getState().currentConversationId).toBe("conv_qwen");
    });
  });

  it("rechecks a Codex model selection when the compatibility matrix cannot load", async () => {
    useStore.setState({ activeModelId: "p_ds:deepseek-v4.1-flash" });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_runtime_model_compatibility") throw "codex_runtime:gateway_unavailable";
      if (cmd === "codex_runtime_prepare_switch") throw "codex_runtime:protocol_unsupported";
      return undefined;
    });
    render(<ModelSwitcher onOpen={() => {}} onOpenSettings={() => {}} />);
    fireEvent.click(screen.getByTestId("model-switcher-btn"));
    fireEvent.click(screen.getByTestId("model-item-p_anth:claude-sonnet-4-5"));
    await waitFor(() => expect(toastWarningMock).toHaveBeenCalled());
    expect(invokeMock).toHaveBeenCalledWith("codex_runtime_prepare_switch", {
      args: expect.objectContaining({
        target_runtime: "codex",
        target_model: { builtin: false, provider_id: "p_anth", model_id: "claude-sonnet-4-5" },
      }),
    });
    expect(useStore.getState().activeModelId).toBe("p_ds:deepseek-v4.1-flash");
    expect(useStore.getState().currentConversationId).toBe("conv_initial");
  });

  it("classifies legacy non-compound BYOK profiles (including colon-containing model names) as unsupported with provider_required", async () => {
    const legacyColonProfile: ModelProfile = {
      id: "legacy_ollama_1",
      kind: "byok",
      name: "Legacy Ollama",
      baseUrl: "http://127.0.0.1:11434/v1",
      model: "qwen2.5:7b",
      reasoningModel: "",
      thinking: false,
      maxContextMessages: 50,
    };
    const legacyBareProfile: ModelProfile = {
      id: "legacy_ds_1",
      kind: "byok",
      name: "Legacy DeepSeek",
      baseUrl: "https://api.deepseek.com/v1",
      model: "deepseek-v4.1-flash",
      reasoningModel: "",
      thinking: false,
      maxContextMessages: 50,
    };
    useStore.setState({


      activeModelId: "p_ds:deepseek-v4.1-flash",
      modelProfiles: [...ALL_PROFILES, legacyColonProfile, legacyBareProfile],
    });
    const compatWithColon: CodexModelCompatEntry[] = [
      ...SAMPLE_COMPAT,
      {
        provider_id: "qwen2.5",
        model_id: "7b",
        is_builtin: false,
        status: "verified",
        reason_code: "verified_native_responses",
        usable_in_codex: true,
      },
    ];
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_runtime_model_compatibility") return compatWithColon;
      return undefined;
    });

    render(<ModelSwitcher onOpen={() => {}} onOpenSettings={() => {}} />);
    fireEvent.click(screen.getByTestId("model-switcher-btn"));

    await waitFor(() => {
      expect(
        screen
          .getByTestId("model-item-legacy_ollama_1")
          .querySelector('[data-compat-status="unsupported"]'),
      ).not.toBeNull();
    });

    const legacyColonBtn = screen.getByTestId("model-item-legacy_ollama_1");
    const legacyBareBtn = screen.getByTestId("model-item-legacy_ds_1");
    const colonBadge = legacyColonBtn.querySelector('[data-compat-status="unsupported"]');
    const bareBadge = legacyBareBtn.querySelector('[data-compat-status="unsupported"]');
    expect(colonBadge?.getAttribute("title")).toContain("模型库");
    expect(bareBadge?.getAttribute("title")).toContain("模型库");
    expect(legacyColonBtn).toHaveAttribute("aria-disabled", "true");
    expect(legacyBareBtn).toHaveAttribute("aria-disabled", "true");

    fireEvent.click(legacyColonBtn);
    expect(useStore.getState().activeModelId).toBe("p_ds:deepseek-v4.1-flash");
    expect(toastWarningMock).toHaveBeenCalledWith(expect.stringContaining("模型库"));
  });
});

describe("Codex Runtime i18n locale parity & error code coverage", () => {
  const EXPECTED_ERROR_CODES = [
    "turn_in_progress",
    "platform_unsupported",
    "sidecar_missing",
    "sidecar_hash_mismatch",
    "gateway_unavailable",
    "builtin_chat_unsupported",
    "builtin_chat_not_enabled",
    "provider_required",
    "chatgpt_subscription_unqualified",
    "chatgpt_subscription_unsupported",
    "model_disabled",
    "credential_missing",
    "protocol_unsupported",
    "model_unsupported",
    "route_revoked",
    "domain_pool_full",
    "domain_pool_exhausted",
    "launch_failed",
    "spawn_failed",
    "protocol_error",
    "transport_closed",
    "timed_out",
    "tool_not_allowlisted",
    "shell_denied",
    "reclaim_unconfirmed",
    "interrupted",
    "turn_failed",
    "internal_error",
    "invalid_runtime",
    "switch_in_progress",
    "switch_failed",
    "anthropic_only_unsupported",
    "no_responses_route",
    "unknown",
  ] as const;

  it("maintains strict zh-CN / en key and placeholder parity across common, chat, and settings", () => {
    const pairs: Array<["common" | "chat" | "settings", string]> = [
      ["common", "modelSwitcher.compat"],
      ["common", "modelSwitcher.compatReasons"],
      ["chat", "codexRuntime"],
      ["chat", "codexRuntime.errors"],
      ["settings", "llm.codexStatus"],
    ];

    for (const [ns, path] of pairs) {
      const zh = walk(loadJson("zh-CN", ns), path) as Record<string, unknown>;
      const en = walk(loadJson("en", ns), path) as Record<string, unknown>;
      expect(zh, `zh-CN ${ns}.${path} missing`).toBeTruthy();
      expect(en, `en ${ns}.${path} missing`).toBeTruthy();
      expect(Object.keys(zh).sort(), `${ns}.${path} key parity`).toEqual(
        Object.keys(en).sort(),
      );
      for (const k of Object.keys(zh)) {
        if (typeof zh[k] === "string" && typeof en[k] === "string") {
          expect(
            placeholders(zh[k] as string),
            `${ns}.${path}.${k} placeholder parity`,
          ).toEqual(placeholders(en[k] as string));
        }
      }
    }

    for (const key of ["llm.codexRuntime", "llm.codexRuntimeDesc"]) {
      expect(typeof walk(loadJson("zh-CN", "settings"), key)).toBe("string");
      expect(typeof walk(loadJson("en", "settings"), key)).toBe("string");
    }

    const zhErrors = walk(loadJson("zh-CN", "chat"), "codexRuntime.errors") as Record<string, string>;
    const enErrors = walk(loadJson("en", "chat"), "codexRuntime.errors") as Record<string, string>;
    expect(zhErrors).not.toHaveProperty("runtime_disabled");
    expect(enErrors).not.toHaveProperty("runtime_disabled");
    expect(formatCodexRuntimeError("runtime_disabled", i18n.t)).not.toMatch(/设置中启用|Enable it in Settings/);
    for (const code of EXPECTED_ERROR_CODES) {
      expect(typeof zhErrors[code], `zh-CN missing error ${code}`).toBe("string");
      expect(typeof enErrors[code], `en missing error ${code}`).toBe("string");
      setTestLocale("zh-CN");
      const zhFormatted = formatCodexRuntimeError(code, i18n.t);
      setTestLocale("en");
      const enFormatted = formatCodexRuntimeError(code, i18n.t);
      expect(zhFormatted).not.toContain("codexRuntime.errors");
      expect(enFormatted).not.toContain("codexRuntime.errors");
      expect(enFormatted).not.toBe(zhFormatted);
    }
  });
});
