import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { render, screen, waitFor, fireEvent, act } from "@testing-library/react";
import { Profiler } from "react";
import { SettingsAgents, __resetAgentsCacheForTests } from "../SettingsAgents";
import { useStore } from "../../lib/store";
import {
  applyAgentStatusSnapshot,
  __resetRunningAgentsForTests,
} from "../../lib/runningAgents";
import { __resetAgentTaskStateForTests, agentTasksSnapshot } from "../../lib/agentTaskState";
import { invokeMock, listenMock } from "../../test/setup";
import { toast } from "../../lib/toast";
import {
  getCurrentConfirm,
  resolveConfirm,
  __resetConfirmDialogForTests,
} from "../../lib/confirmDialog";
import type {
  AgentsListResult,
  InstallEvent,
  ModelConfigStatus,
} from "../../lib/agents";
import type { ModelProvider } from "../../lib/modelLibrary";
import { SettingsNavigationHarness } from "../../test/SettingsNavigationHarness";
import { getDraftLeave, resolveDraftLeave } from "../../lib/navigationDrafts";

const FIXTURE: AgentsListResult = {
  agents: [
    {
      id: "claude-code",
      display_name: "Claude Code",
      homepage: null,
      installed: true,
      version: "1.0.83",
      install_methods: [],
      can_uninstall: true,
      can_update: true,
      detect_command: "claude",
      extra_commands: [],
      aliases: [],
      launch_command: "claude",
      resume_command: "claude --settings \"$HOME/.kaya/agents/claude/settings.json\" --continue",
      bin_path: "/home/u/.nvm/versions/node/v22.16.0/bin/claude",
      runtime_visible: true,
      launch_readiness: "ready",
      repair_available: false,
    },
    {
      id: "opencode",
      display_name: "OpenCode",
      homepage: null,
      installed: false,
      version: null,
      install_methods: [
        { kind: "script", command: "curl -fsSL https://opencode.ai/install | bash", available: true, recommended: false },
        { kind: "npm", command: "npm install -g opencode-ai", available: true, recommended: true },
      ],
      can_uninstall: false,
      can_update: false,
      detect_command: "opencode",
      extra_commands: [],
      aliases: [],
      launch_command: "opencode",
      resume_command: "opencode --continue",
      bin_path: null,
      runtime_visible: null,
      repair_available: false,
    },
    {
      id: "codex",
      display_name: "Codex",
      homepage: null,
      installed: true,
      version: "0.31.0",
      install_methods: [],
      can_uninstall: false,
      can_update: false,
      detect_command: "codex",
      extra_commands: [],
      aliases: [],
      // 与 catalog_builtin.toml 一致:codex 的 kaya 配置只在 `--profile kaya`
      // 下加载,launch command 自带该 flag(裸 `codex` 看不到)。
      launch_command: "codex --profile kaya",
      resume_command: "codex --profile kaya resume --last",
      bin_path: null,
      runtime_visible: true,
      launch_readiness: "ready",
      repair_available: false,
    },
  ],
  warnings: [],
};

// v43(2026-09-10 统一模型库):库条目形状无 api_key(key 在 keychain,
// key 名 `llm_api_key_<id>`;下面 mockDefaults 的 secret_get 按同一命名
// 给回 key,与旧用例的断言值保持一致)。2026-10-16(供应商分层 Task 11)
// 换 v2:ModelProvider(端点**不带 model**)+ models 清单;select 选项
// 值为 `<provider_id>:<model_id>` compound。id 形状由 Rust 侧校验
// (`p_` + 8hex),前端不校验,这里沿用短 id 减少 data-testid 噪音。
const PROVIDERS: ModelProvider[] = [
  {
    id: "p1",
    name: "DeepSeek",
    chat: null,
    anthropic: { base_url: "https://api.deepseek.com/anthropic" },
    openai: { base_url: "https://api.deepseek.com/v1", wire: "both" },
    models: [{ id: "deepseek-chat" }],
  },
  {
    id: "p2",
    name: "Kimi",
    chat: null,
    anthropic: { base_url: "https://api.moonshot.cn/anthropic" },
    openai: { base_url: "https://api.moonshot.cn/v1", wire: "both" },
    models: [{ id: "kimi-k2-0905-preview" }],
  },
  // 仅 openai 端点:claude-code(anthropic 协议)卡片上「使用」必须禁用 + noEndpoint 提示
  {
    id: "p3",
    name: "OpenRouter",
    chat: null,
    anthropic: null,
    openai: { base_url: "https://openrouter.ai/api/v1" },
    models: [{ id: "openai/gpt-4o-mini" }],
  },
  // 仅 chat 端点(两个协议端点都缺,但 chat 回退可用):codex 卡片上必须
  // 提示「缺 OpenAI 端点」而不是「未声明 Responses」—— 该 provider 根本没有
  // OpenAI 切片可改协议能力(2026-09-13 review P2)。
  {
    id: "p4",
    name: "ChatOnly",
    chat: {
      base_url: "https://chat-only.example.com/v1",
      reasoning_model: null,
      thinking: "auto",
      max_context_messages: null,
    },
    anthropic: null,
    openai: null,
    models: [{ id: "deepseek-chat" }],
  },
];

/** keychain 里各条目的 key(secret_get 的 mock 数据源)。 */
const ENTRY_KEYS: Record<string, string> = {
  llm_api_key_p1: "sk-1",
  llm_api_key_p2: "sk-2",
  llm_api_key_p3: "sk-3",
};

/** 当前生效配置 = p1 的 anthropic 侧 + 绑定条目 p1 → p1 在 claude-code 卡片
 *  应高亮「使用中」。2026-09-10 绑定语义:判定完全由 entry_id 驱动,下面的
 *  base_url/model 只用来测 drift。 */
const MODEL_CONFIG: ModelConfigStatus = {
  supported: true,
  base_url: "https://api.deepseek.com/anthropic",
  model: "deepseek-chat",
  has_api_key: true,
  config_path: "/home/u/.claude/settings.json",
  entry_id: "p1",
  // 2026-10-16(Task 11):绑定模型 id 随 status 回传(entry_id 现为
  // provider id;两者合成 select 的 compound 当前值)。
  model_id: "deepseek-chat",
  // 绑定条目 p1 在 keychain 里确有 key(与 has_api_key 一致 → 无 key drift)
  entry_key_present: true,
  // 存量直连形态(非 loopback + 非 kaya/ 别名;严格边界下仅存量可读,
  // 不再是写入目标 —— 新收敛只会写网关形态或 Revoke)
  form: "direct",
  // §17.3/§17.5:已绑定 → via=false(存量回填口径「未接入」;新绑定默认
  // via=true,见 bind 用例);无冲突。
  via_gateway: false,
  drift_conflict: false,
};

/** 网关状态 fixture(2026-10-14 严格边界):运行中 / 未启用两态,
 *  与 GatewayStatus wire 形状对齐(catalog 是必填字段,空目录 = [];
 *  2026-10-20 批次一 Task 5 起 projection_diag 也是必填)。 */
const GATEWAY_RUNNING = {
  enabled: true,
  running: true,
  port: 19737,
  blocked_by: null,
  claude_direct: false,
  strict_unknown: false,
  scrub_level: "balanced",
  tokenized_requests: 0,
  warned_events: 0,
  unknown_paths: 0,
  catalog: [],
  projection_diag: [],
};
const GATEWAY_STOPPED = {
  ...GATEWAY_RUNNING,
  enabled: false,
  running: false,
  port: null,
};

type Handler = (e: { payload: unknown }) => void;

/** 优化配置(2026-10-14 Agent Tune)的默认状态:未配置(条目可渲染,
 *  不影响既有用例的断言面)。 */
const TUNE_STATUS_NONE = {
  agent_id: "claude-code",
  overall: "none",
  items: [
    { key: "statusline", status: "missing", detail: null },
    { key: "hooks", status: "missing", detail: null },
    { key: "autocompact", status: "missing", detail: null },
  ],
};

function mockDefaults() {
  invokeMock.mockImplementation((cmd: string, args?: unknown) => {
    if (cmd === "agents_list") return Promise.resolve(FIXTURE);
    if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
    if (cmd === "agents_tune_get") return Promise.resolve(TUNE_STATUS_NONE);
    if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
    // 绑定是面板唯一会写的命令,成功即回传收敛后的 status(免去再发一次 get)。
    // 2026-10-07 review P2:返回形状是 `{ status, warnings }`(警告上屏)。
    if (cmd === "agents_model_bind")
      return Promise.resolve({ status: MODEL_CONFIG, warnings: [] });
    if (cmd === "secret_get") {
      const key = (args as { key?: string } | undefined)?.key ?? "";
      return Promise.resolve(ENTRY_KEYS[key] ?? null);
    }
    return Promise.resolve(undefined);
  });
}

beforeEach(() => {
  useStore.setState(useStore.getInitialState());
  invokeMock.mockReset();
  mockDefaults();
  listenMock.mockReset();
  __resetConfirmDialogForTests();
  // 模块级缓存跨用例残留会让初始渲染带上一例的数据(review:顺序耦合)
  __resetAgentsCacheForTests();
  // 2026-10-12 设置页重设计 Task 2:任务状态与运行中注册表都是模块级
  // 常驻 store(不随组件 unmount 销毁),用例间必须显式重置。
  __resetAgentTaskStateForTests();
  __resetRunningAgentsForTests();
});

afterEach(() => { resolveDraftLeave("continue"); });

it("Agent 详情按启动、接入、感知、高级排列，PATH 拦截不暴露路径", async () => {
  const fixture = { ...FIXTURE, agents: FIXTURE.agents.map((agent) => agent.id === "codex" ? {
    ...agent, launch_readiness: "not_on_runtime_path", bin_path: "/fixture/private/bin/codex",
  } : agent) };
  const base = invokeMock.getMockImplementation()!;
  invokeMock.mockImplementation((cmd, args) => cmd === "agents_list" ? Promise.resolve(fixture) : base(cmd, args));
  const view = render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
  fireEvent.click(await view.findByTestId("agent-card-codex"));
  const ids = ["agent-detail-summary", "agent-detail-model-access", "agent-observation-codex", "agent-detail-advanced"];
  const elements = await Promise.all(ids.map((id) => view.findByTestId(id)));
  expect(elements[0]).toHaveTextContent("v0.31.0");
  expect(elements[0]).toHaveTextContent(/PATH/);
  expect(view.queryByText("/fixture/private/bin/codex")).toBeNull();
  for (const [i, el] of elements.slice(1).entries()) {
    expect(elements[i].compareDocumentPosition(el) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  }
  expect((elements[3] as HTMLDetailsElement).open).toBe(false);
});

/** 捕获 agents-install 事件的 handler(act 必须 await,否则 state 更新滞留)。
 *  2026-10-12:listen 调用方从组件搬到 agentTaskState 常驻 store(组件随 tab
 *  切换 unmount,监听不随之销毁),捕获方式不变。 */
function captureInstallHandler(): (payload: InstallEvent) => Promise<void> {
  return captureHandler("agents-install");
}

function captureHandler(eventName: string): (payload: InstallEvent) => Promise<void> {
  let handler: Handler | null = null;
  listenMock.mockImplementation(async (event, h) => {
    if (event === eventName) handler = h;
    return () => {};
  });
  return async (payload) => {
    if (!handler) throw new Error(`${eventName} handler not registered yet`);
    await act(async () => {
      handler!({ payload });
    });
  };
}

describe("SettingsAgents", () => {
  it("AGY 没有可执行安装方式时提供官方指南，详情只提供原生终端操作", async () => {
    const fallback = invokeMock.getMockImplementation()!;
    const agy = { ...FIXTURE.agents[1], id: "antigravity-cli", display_name: "Antigravity CLI",
      homepage: "https://antigravity.google/docs/getting-started?tab=cli", install_methods: [] };
    invokeMock.mockImplementation((cmd, args) => cmd === "agents_list"
      ? Promise.resolve({ agents: [agy], warnings: [] }) : fallback(cmd, args));
    render(<SettingsAgents initialAgentId={agy.id} onGoModels={() => {}} onCloseModal={() => {}} />);
    expect(await screen.findByRole("button", { name: "打开官方安装指南" })).toBeInTheDocument();
    expect(screen.queryByTestId("agent-detail-model-access")).toBeNull();
    expect(screen.queryByTestId("agent-config-optimize-antigravity-cli")).toBeNull();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "agents_tune_get" || cmd === "agents_model_config_get")).toBe(false);
  });

  it("接入列表不加载协同规则、迁移和项目准入", async () => {
    render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    await screen.findByTestId("agent-card-claude-code");
    expect(invokeMock.mock.calls.filter(([cmd]) =>
      /coordination_proactivity|coordination_legacy|peer_projects|peer_project_access/.test(cmd),
    )).toEqual([]);
  });

  it("未安装 Agent 深链直接打开对应详情，不安装或启动", async () => {
    render(<SettingsAgents initialAgentId="opencode" onGoModels={() => {}} onCloseModal={() => {}} />);
    expect(await screen.findByTestId("agent-install-opencode")).toBeInTheDocument();
    expect(screen.queryByTestId("agent-card-claude-code")).toBeNull();
    expect(invokeMock.mock.calls.filter(([cmd]) =>
      cmd === "agents_install" || cmd === "create_shell",
    )).toEqual([]);
  });

  it("waits for the Codex update listener before invoking an update that finishes early", async () => {
    let enableListener!: () => void;
    let updateHandler: Handler | undefined;
    listenMock.mockImplementation((event, handler) => {
      if (event !== "agents-update") return Promise.resolve(() => {});
      return new Promise((resolve) => {
        enableListener = () => {
          updateHandler = handler;
          resolve(() => {});
        };
      });
    });
    const baseline = invokeMock.getMockImplementation()!;
    const codex = { ...FIXTURE.agents.find((entry) => entry.id === "codex")!, can_update: true };
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "agents_list") return { agents: [codex], warnings: [] };
      if (cmd === "agents_update") {
        updateHandler?.({ payload: {kind: "done", agent_id: "codex", operation_id: "early-update", success: true} });
        return { agent_id: "codex", operation_id: "early-update", method: "brew", command: "brew upgrade codex" };
      }
      return baseline(cmd, args);
    });
    render(<SettingsAgents initialAgentId="codex" onGoModels={() => {}} onCloseModal={() => {}} />);
    fireEvent.click(await screen.findByTestId("agent-update-codex"));
    expect(invokeMock).not.toHaveBeenCalledWith("agents_update", expect.anything());
    expect(agentTasksSnapshot().codex?.running).toBe(true);
    await act(async () => enableListener());
    expect(invokeMock).toHaveBeenCalledWith("agents_update", { agentId: "codex" });
    expect(agentTasksSnapshot().codex).toMatchObject({ operationId: "early-update", running: false, success: true });
  });

  it("命令名保存失败时返回停在原 Agent，放弃才回列表，零其他授权副作用", async () => {
    const fallback = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((cmd, args) => cmd === "agent_overrides_set"
      ? Promise.reject(new Error("invalid_command"))
      : fallback(cmd, args));
    render(<SettingsNavigationHarness>
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />
    </SettingsNavigationHarness>);
    fireEvent.click(await screen.findByTestId("agent-card-claude-code"));
    fireEvent.click(screen.getByTestId("agent-commands-edit-claude-code"));
    fireEvent.change(screen.getByTestId("agent-commands-input-claude-code"), { target: { value: "myclaude" } });
    invokeMock.mockClear();
    fireEvent.click(screen.getByTestId("settings-detail-back"));
    await waitFor(() => expect(getDraftLeave()?.canSave).toBe(true));
    await act(async () => resolveDraftLeave("save"));
    expect(screen.getByTestId("agent-commands-input-claude-code")).toHaveValue("myclaude");
    expect(invokeMock.mock.calls.filter(([cmd]) =>
      cmd !== "model_library_overview" && cmd !== "gateway_get_status"))
      .toEqual([["agent_overrides_set", { agentId: "claude-code", commands: ["myclaude"] }]]);
    fireEvent.click(screen.getByTestId("settings-detail-back"));
    await waitFor(() => expect(getDraftLeave()).not.toBeNull());
    await act(async () => resolveDraftLeave("discard"));
    expect(await screen.findByTestId("agent-card-claude-code")).toBeInTheDocument();
  });

  it("取消从脏命令名草稿启动时不创建或写入 PTY", async () => {
    render(<SettingsNavigationHarness><SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} /></SettingsNavigationHarness>);
    fireEvent.click(await screen.findByTestId("agent-card-codex"));
    fireEvent.click(screen.getByTestId("agent-commands-edit-codex"));
    fireEvent.change(screen.getByTestId("agent-commands-input-codex"), { target: { value: "mycodex" } });
    fireEvent.click(screen.getByTestId("agent-launch-codex"));
    await waitFor(() => expect(getDraftLeave()).not.toBeNull());
    await act(async () => resolveDraftLeave("continue"));
    expect(screen.getByTestId("agent-commands-input-codex")).toHaveValue("mycodex");
    expect(useStore.getState().terminal.tabs).toHaveLength(0);
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "create_shell_session" || cmd === "write_to_shell")).toEqual([]);
  });

  it("命令名草稿在跨页时保存成功后才离开", async () => {
    let finish!: () => void;
    const fallback = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((cmd, args) => cmd === "agent_overrides_set"
      ? new Promise<void>((resolve) => { finish = resolve; })
      : fallback(cmd, args));
    render(<SettingsNavigationHarness>
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />
    </SettingsNavigationHarness>);
    fireEvent.click(await screen.findByTestId("agent-card-claude-code"));
    fireEvent.click(screen.getByTestId("agent-commands-edit-claude-code"));
    fireEvent.change(screen.getByTestId("agent-commands-input-claude-code"), { target: { value: "myclaude" } });
    fireEvent.click(screen.getByText("Leave editor"));
    await waitFor(() => expect(getDraftLeave()?.canSave).toBe(true));
    await act(async () => resolveDraftLeave("save"));
    expect(screen.getByTestId("agent-commands-input-claude-code")).toBeDisabled();
    expect(screen.queryByText("Destination reached")).toBeNull();
    await act(async () => finish());
    expect(await screen.findByText("Destination reached")).toBeInTheDocument();
  });

  // ─── 2026-08-21:首开白屏 5s+(串行 --version 探测)的体验兜底 ───

  it("first open shows a loading hint until agents_list resolves", async () => {
    let resolveList: (v: AgentsListResult) => void = () => {};
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") {
        return new Promise<AgentsListResult>((r) => {
          resolveList = r;
        });
      }
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    // 列表未到达前不再空白,有加载提示
    expect(getByTestId("agents-loading")).toBeTruthy();
    await act(async () => resolveList(FIXTURE));
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    expect(queryByTestId("agents-loading")).toBeNull();
  });

  it("reopen renders cards immediately from the module-level cache", async () => {
    // 先成功加载一次(写入缓存),再挂一个永不 resolve 的 agents_list:
    // 重开面板时卡片必须立即可见,不等刷新。
    const { getByTestId, unmount } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    unmount();
    invokeMock.mockImplementation(() => new Promise(() => {}));
    const second = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    expect(second.getByTestId("agent-card-claude-code")).toBeTruthy();
    second.unmount();
  });

  it("renders cards: version chip for installed, install buttons for uninstalled, NO launch button", async () => {
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    expect(getByTestId("agent-version-claude-code").textContent).toContain("1.0.83");
    // 能力边界:面板不再有「启动」
    expect(queryByTestId("agent-launch-claude-code")).toBeNull();
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    expect(getByTestId("agent-install-opencode")).toBeTruthy();
    expect(getByTestId("agent-install-terminal-opencode")).toBeTruthy();
  });

  it("agent 卡片显示运行态徽标(数据源 runningAgents 注册表)", async () => {
    // 2026-10-12 设置页重设计 Task 2 新增:卡片头部版本徽标旁的运行态徽标。
    // snapshot/事件 upsert 带 pane 存在性守卫(findPaneById)—— 先种 pane。
    useStore.getState().setTerminalTabs([
      {
        id: "tab_p1",
        layout: { kind: "leaf" as const, paneId: "p1" },
        panes: {
          p1: {
            id: "p1",
            sessionId: "",
            title: "p1",
            cwd: "~",
            hasForeground: false,
            status: "alive" as const,
            createdAt: 1,
          },
        },
        activePaneId: "p1",
        createdAt: 1,
      },
    ]);
    applyAgentStatusSnapshot([
      {
        tab_id: "p1",
        agent_id: "claude-code",
        display_name: "Claude Code",
        state: "running",
        excerpt: "",
        options: [],
      },
    ]);
    render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    // 注册表里有 agentId 匹配的实例 → 徽标出现,title 带实例 ID
    const badge = await screen.findByTestId("agent-running-badge-claude-code");
    expect(badge.getAttribute("title")).toContain("Claude Code #1");
    // 无关 agent 卡片无徽标
    expect(screen.queryByTestId("agent-running-badge-opencode")).toBeNull();
    // 注册表清空(全量 reconcile 为空)→ 徽标消失
    act(() => applyAgentStatusSnapshot([]));
    await waitFor(() =>
      expect(screen.queryByTestId("agent-running-badge-claude-code")).toBeNull(),
    );
  });

  // 2026-08-17 修复:listener effect 的 deps 不再含 t(测试环境 mock 的 t
  // 每次 render 都是新引用)——重渲染不应重挂 agents-install / agents-update
  // / agents-uninstall(2026-08-27 起 3 个)。
  // 2026-10-12:listen 调用方从组件搬到 agentTaskState 常驻 store
  // (ensureAgentTaskListener 幂等),重 render / 重 mount 都不重复注册。
  it("re-render 不重复注册 Tauri listener(常驻 store 幂等)", async () => {
    const { rerender, getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    await waitFor(() => expect(listenMock).toHaveBeenCalledTimes(3));
    rerender(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    rerender(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    expect(listenMock).toHaveBeenCalledTimes(3);
  });

  it("install click invokes background agents_install and creates NO terminal tab", async () => {
    const dispatch = captureInstallHandler();
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    await waitFor(() => expect(getByTestId("agent-install-opencode")).toBeTruthy());
    const before = useStore.getState().terminal.tabs.length;
    fireEvent.click(getByTestId("agent-install-opencode"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_install", { agentId: "opencode" }),
    );
    expect(useStore.getState().terminal.tabs.length).toBe(before);
    await dispatch({ kind: "log", agent_id: "opencode", line: "added 1 package in 3s" });
    await waitFor(() =>
      expect(getByTestId("agent-install-status-opencode").textContent).toContain(
        "added 1 package in 3s",
      ),
    );
  });

  it("done(success) event refreshes agents_list and shows finished status", async () => {
    const dispatch = captureInstallHandler();
    const listCalls = vi.fn(() => Promise.resolve(FIXTURE));
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return listCalls();
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    await waitFor(() => expect(getByTestId("agent-install-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-install-opencode"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_install", { agentId: "opencode" }),
    );
    await dispatch({ kind: "done", agent_id: "opencode", success: true, code: 0, error: null, output_tail: [], warning: null, attempts: [] });
    await waitFor(() => expect(getByTestId("agent-install-status-opencode").textContent).toContain("安装完成"));
    await waitFor(() => expect(listCalls.mock.calls.length).toBeGreaterThanOrEqual(2));
  });

  it("done toast uses display_name from the event payload, not the raw agent_id (P1-3)", async () => {
    const dispatch = captureInstallHandler();
    const infoSpy = vi.spyOn(toast, "info");
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    await waitFor(() => expect(getByTestId("agent-install-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-install-opencode"));
    await dispatch({
      kind: "done",
      agent_id: "opencode",
      display_name: "OpenCode",
      success: true,
      code: 0,
      error: null,
      output_tail: [],
      warning: null,
      attempts: [],
    });
    await waitFor(() => expect(infoSpy).toHaveBeenCalled());
    const text = String(infoSpy.mock.calls.at(-1)![0]);
    expect(text).toContain("OpenCode");
    expect(text).not.toContain("opencode ");
    infoSpy.mockRestore();
  });

  it("done(success) with warning toasts a PATH warning, not silent success (W3.4)", async () => {
    // 2026-08-28:装完 detect 不到(npm prefix 不在 PATH)时 Done 带
    // warning —— 必须 toast 警告(非错误),不能只有「安装完成」。
    const dispatch = captureInstallHandler();
    const warnSpy = vi.spyOn(toast, "warning");
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    await waitFor(() => expect(getByTestId("agent-install-opencode")).toBeTruthy());
    await dispatch({
      kind: "done",
      agent_id: "opencode",
      success: true,
      code: 0,
      error: null,
      output_tail: [],
      warning: "C:\\Tools\\npm-global",
      attempts: [],
    });
    await waitFor(() => expect(warnSpy).toHaveBeenCalledTimes(1));
    expect(warnSpy.mock.calls[0]![0]).toContain("C:\\Tools\\npm-global");
    // prefix 也没查到(空串)→ 通用「不在 PATH」文案,不带路径插值
    await dispatch({
      kind: "done",
      agent_id: "opencode",
      success: true,
      code: 0,
      error: null,
      output_tail: [],
      warning: "",
      attempts: [],
    });
    await waitFor(() => expect(warnSpy).toHaveBeenCalledTimes(2));
    // 无警告的成功 done 不 toast 警告(上面成功用例已覆盖基线)
    warnSpy.mockRestore();
  });

  it("done(failure) event shows error status", async () => {
    const dispatch = captureInstallHandler();
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    await waitFor(() => expect(getByTestId("agent-install-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-install-opencode"));
    await dispatch({ kind: "done", agent_id: "opencode", success: false, code: 1, error: "exit code: 1", output_tail: [], warning: null, attempts: [] });
    await waitFor(() =>
      expect(getByTestId("agent-install-status-opencode").textContent).toContain("exit code: 1"),
    );
  });

  // 2026-10-06 回归:此前 listener 只在 open 期间注册,任务中关掉面板
  // 会错过 Done → 重开后 installState 恒 running,卡片永远「安装中…」、
  // 更新/卸载按钮被 !st?.running 锁死,app 内无恢复路径只能重启。
  // 2026-10-12 设置页重设计 Task 2:组件并入设置页 tab 后随 tab 切换真正
  // unmount —— 等价保障由 agentTaskState 常驻 store 承担(监听不随组件
  // 销毁),unmount 期间 Done 照常落定;toast 仍只在 tab 可见时发
  // (不可见时全局 agentInstallNotices 兜底)。
  it("done arriving while tab unmounted still settles state; remount is not stuck on running", async () => {
    const dispatch = captureInstallHandler();
    const errorSpy = vi.spyOn(toast, "error");
    const view = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(view.getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(view.getByTestId("agent-card-opencode"));
    await waitFor(() => expect(view.getByTestId("agent-install-opencode")).toBeTruthy());
    fireEvent.click(view.getByTestId("agent-install-opencode"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_install", { agentId: "opencode" }),
    );
    // tab 切走 = 组件 unmount(任务状态在模块级 store,不随组件销毁)
    view.unmount();
    // 不可见期间 Done 到达:状态落定 + 不 toast
    await dispatch({ kind: "done", agent_id: "opencode", success: false, code: 1, error: "exit code: 1", output_tail: [], warning: null, attempts: [] });
    expect(errorSpy).not.toHaveBeenCalled();
    // 重挂:显示失败终态而非永远「安装中」,操作按钮恢复可用
    // (2026-10-13 下钻化:状态行/按钮在详情页,重挂后从列表点行进入)
    const view2 = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(view2.getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(view2.getByTestId("agent-card-opencode"));
    await waitFor(() =>
      expect(view2.getByTestId("agent-install-status-opencode").textContent).toContain("exit code: 1"),
    );
    expect(view2.getByTestId("agent-install-opencode")).toBeTruthy();
    errorSpy.mockRestore();
  });

  // ─── 2026-09-17:方式降级链 —— 多方式全失败的综合原因展示 ───────────

  it("multi-attempt failure lists every tried method with its reason", async () => {
    const dispatch = captureInstallHandler();
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    await waitFor(() => expect(getByTestId("agent-install-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-install-opencode"));
    await dispatch({
      kind: "done",
      agent_id: "opencode",
      success: false,
      code: 1,
      error:
        "agents_attempts_failed:install:3:npm: exit code: 1; brew: exit code: 1; script: exit code: 2",
      output_tail: ["bash: line 1: syntax error near unexpected token `<'"],
      warning: null,
      attempts: [
        {
          method: "npm",
          command: "npm install -g opencode-ai",
          success: false,
          code: 1,
          error: "exit code: 1",
          output_tail: ["npm ERR! code ECONNREFUSED"],
        },
        {
          method: "brew",
          command: "brew install opencode",
          success: false,
          code: 1,
          error: "exit code: 1",
          output_tail: [],
        },
        {
          method: "script",
          command: "curl -fsSL https://opencode.ai/install | bash",
          success: false,
          code: 2,
          error: "exit code: 2",
          output_tail: ["bash: line 1: syntax error near unexpected token `<'"],
        },
      ],
    });
    // 状态行显示综合错误(2026-10-06 起 Rust 是 sentinel,面板经
    // localizeAgentError 映射;details 原文保留)
    await waitFor(() =>
      expect(getByTestId("agent-install-status-opencode").textContent).toContain(
        "已尝试全部 3 种方式",
      ),
    );
    expect(getByTestId("agent-install-status-opencode").textContent).toContain(
      "npm: exit code: 1",
    );
    // 尝试清单块:每种方式 + 命令 + 各自原因
    const attemptsEl = getByTestId("agent-install-attempts-opencode");
    expect(attemptsEl.textContent).toContain("已尝试全部可用方式");
    expect(attemptsEl.textContent).toContain("npm(npm install -g opencode-ai)");
    expect(attemptsEl.textContent).toContain("brew(brew install opencode)");
    expect(attemptsEl.textContent).toContain("script(curl -fsSL https://opencode.ai/install | bash)");
    expect(attemptsEl.textContent).toContain("exit code: 2");
    // 2026-10-07 review P2:每次尝试附带自己的输出尾部(此前只渲染综合
    // error,npm 的 ECONNREFUSED 这类关键线索看不到);无尾部的尝试只留头行
    expect(attemptsEl.textContent).toContain("npm ERR! code ECONNREFUSED");
    expect(attemptsEl.textContent).toContain("syntax error near unexpected token");
    // 最后一次尝试的输出尾部照常展示
    expect(getByTestId("agent-install-log-opencode").textContent).toContain("syntax error");
  });

  // 2026-10-07 review P2:失败块可 dismiss(清 installState 条目;此前只能
  // 等下次操作覆盖,面板越用越脏)。
  it("failure block can be dismissed, clearing status + attempts + log", async () => {
    const dispatch = captureInstallHandler();
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    await waitFor(() => expect(getByTestId("agent-install-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-install-opencode"));
    await dispatch({
      kind: "done",
      agent_id: "opencode",
      success: false,
      code: 1,
      error: "exit code: 1",
      output_tail: ["npm ERR! code ECONNREFUSED"],
      warning: null,
      attempts: [],
    });
    await waitFor(() => getByTestId("agent-install-dismiss-opencode"));
    fireEvent.click(getByTestId("agent-install-dismiss-opencode"));
    await waitFor(() => expect(queryByTestId("agent-install-status-opencode")).toBeNull());
    expect(queryByTestId("agent-install-log-details-opencode")).toBeNull();
    expect(queryByTestId("agent-install-dismiss-opencode")).toBeNull();
  });

  // 2026-10-07 round-1 复审:✕ 不能放在 nowrap/ellipsis 的文本流里(长错误
  // 文本会把按钮裁掉)—— 文本独占 span 裁剪,按钮是 flex 兄弟节点恒可见。
  it("dismiss button is a flex sibling of the ellipsized status text", async () => {
    const dispatch = captureInstallHandler();
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    await waitFor(() => expect(getByTestId("agent-install-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-install-opencode"));
    await dispatch({
      kind: "done",
      agent_id: "opencode",
      success: false,
      code: 1,
      error: "exit code: 1",
      output_tail: [],
      warning: null,
      attempts: [],
    });
    await waitFor(() => getByTestId("agent-install-dismiss-opencode"));
    const statusEl = getByTestId("agent-install-status-opencode");
    const textSpan = statusEl.querySelector(".agent-install-status-text");
    expect(textSpan).toBeTruthy();
    const btn = getByTestId("agent-install-dismiss-opencode");
    expect(btn.parentElement).toBe(statusEl);
    expect(textSpan!.contains(btn)).toBe(false);
  });

  // 2026-10-07 round-1 复审:组件从不 unmount,成功块不会随重开自动消失 ——
  // 打开面板时清掉已完成的成功条目(失败块保留,可 dismiss)。
  // 2026-10-12:组件改为随 tab 切换 unmount,语义不变 —— 成功块在重挂时
  // 隐藏(任务状态在 agentTaskState 常驻 store,重挂的 mount effect 置
  // hidden),失败块跨 unmount 存活。
  it("success block is cleared on remount, failure block survives", async () => {
    const dispatch = captureInstallHandler();
    const view = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(view.getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(view.getByTestId("agent-card-opencode"));
    await waitFor(() => expect(view.getByTestId("agent-install-opencode")).toBeTruthy());
    fireEvent.click(view.getByTestId("agent-install-opencode"));
    await dispatch({
      kind: "done",
      agent_id: "opencode",
      success: true,
      code: 0,
      error: null,
      output_tail: [],
      warning: null,
      attempts: [],
    });
    await waitFor(() =>
      expect(view.getByTestId("agent-install-status-opencode").textContent).toContain("安装完成"),
    );
    // 关 → 开(unmount + 重挂):成功块被清
    view.unmount();
    const view2 = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    // 2026-10-13 下钻化:状态行/按钮在详情页,重挂后从列表点行进入
    await waitFor(() => expect(view2.getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(view2.getByTestId("agent-card-opencode"));
    await waitFor(() => expect(view2.getByTestId("agent-install-opencode")).toBeTruthy());
    expect(view2.queryByTestId("agent-install-status-opencode")).toBeNull();
    // 失败块:关 → 开后仍在
    fireEvent.click(view2.getByTestId("agent-install-opencode"));
    await dispatch({
      kind: "done",
      agent_id: "opencode",
      success: false,
      code: 1,
      error: "exit code: 1",
      output_tail: [],
      warning: null,
      attempts: [],
    });
    await waitFor(() => view2.getByTestId("agent-install-dismiss-opencode"));
    view2.unmount();
    const view3 = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(view3.getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(view3.getByTestId("agent-card-opencode"));
    await waitFor(() =>
      expect(view3.getByTestId("agent-install-status-opencode").textContent).toContain("exit code: 1"),
    );
  });

  // 2026-10-07 round-2 复审回归:重开清理成功条目若「删条目」,Done 后迟到
  // 的 Log(孙进程占管道排空窗口)会因 prev undefined 绕过终态守卫,重建
  // 幻影 running 条目永久卡死 —— 清理必须留 tombstone(hidden),迟到 Log
  // 仍被守卫拦下。2026-10-12:tombstone 随 agentTaskState 常驻 store 存活,
  // 组件 unmount/remount 不影响守卫。
  it("late log after success survives reopen cleanup (tombstone keeps guard)", async () => {
    const dispatch = captureInstallHandler();
    const view = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(view.getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(view.getByTestId("agent-card-opencode"));
    await waitFor(() => expect(view.getByTestId("agent-install-opencode")).toBeTruthy());
    fireEvent.click(view.getByTestId("agent-install-opencode"));
    await dispatch({
      kind: "done",
      agent_id: "opencode",
      success: true,
      code: 0,
      error: null,
      output_tail: [],
      warning: null,
      attempts: [],
    });
    await waitFor(() =>
      expect(view.getByTestId("agent-install-status-opencode").textContent).toContain("安装完成"),
    );
    // 关 → 开:成功块隐藏(tombstone 保留)
    view.unmount();
    const view2 = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    // 2026-10-13 下钻化:状态行/按钮在详情页,重挂后从列表点行进入
    await waitFor(() => expect(view2.getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(view2.getByTestId("agent-card-opencode"));
    await waitFor(() => expect(view2.getByTestId("agent-install-opencode")).toBeTruthy());
    expect(view2.queryByTestId("agent-install-status-opencode")).toBeNull();
    // 迟到 Log 到达:不得重建 running 幻影
    await dispatch({ kind: "log", agent_id: "opencode", line: "npm postinstall flush" });
    // 等一拍确认没有异步落定出状态行
    await waitFor(() => expect(view2.getByTestId("agent-install-opencode")).toBeTruthy());
    expect(view2.queryByTestId("agent-install-status-opencode")).toBeNull();
  });

  it("single-attempt failure does not render the attempts block", async () => {
    // 只有一种可用方式时,状态行已带该次 error,不重复渲染尝试清单。
    const dispatch = captureInstallHandler();
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    await waitFor(() => expect(getByTestId("agent-install-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-install-opencode"));
    await dispatch({
      kind: "done",
      agent_id: "opencode",
      success: false,
      code: 1,
      error: "exit code: 1",
      output_tail: [],
      warning: null,
      attempts: [
        {
          method: "npm",
          command: "npm install -g opencode-ai",
          success: false,
          code: 1,
          error: "exit code: 1",
          output_tail: [],
        },
      ],
    });
    await waitFor(() =>
      expect(getByTestId("agent-install-status-opencode").textContent).toContain("exit code: 1"),
    );
    expect(queryByTestId("agent-install-attempts-opencode")).toBeNull();
  });

  // ─── 2026-08-27:卸载(确认对话框 + agents-uninstall 事件流)───

  it("uninstall click asks for confirmation first; cancel invokes nothing", async () => {
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-uninstall-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-uninstall-claude-code"));
    await waitFor(() => expect(getCurrentConfirm()).toBeTruthy());
    // 2026-10-06(P1-3):确认框用显示名,不是裸 agent_id
    expect(getCurrentConfirm()?.message).toContain("Claude Code");
    expect(getCurrentConfirm()?.message).not.toContain("claude-code");
    expect(
      invokeMock.mock.calls.some(([cmd]) => cmd === "agents_uninstall"),
    ).toBe(false);
    act(() => resolveConfirm(false));
    await waitFor(() => expect(getCurrentConfirm()).toBeNull());
    expect(
      invokeMock.mock.calls.some(([cmd]) => cmd === "agents_uninstall"),
    ).toBe(false);
  });

  it("uninstall confirm invokes agents_uninstall; done event shows finished status", async () => {
    const dispatch = captureHandler("agents-uninstall");
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_uninstall") {
        return Promise.resolve({
          agent_id: "claude-code",
          method: "npm",
          command: "npm uninstall -g @anthropic-ai/claude-code",
        });
      }
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-uninstall-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-uninstall-claude-code"));
    await waitFor(() => expect(getCurrentConfirm()).toBeTruthy());
    await act(async () => resolveConfirm(true));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_uninstall", { agentId: "claude-code" }),
    );
    await dispatch({
      kind: "done",
      agent_id: "claude-code",
      success: true,
      code: 0,
      error: null,
      output_tail: [],
      warning: null,
      attempts: [],
    });
    await waitFor(() =>
      expect(getByTestId("agent-install-status-claude-code").textContent).toContain("卸载完成"),
    );
  });

  // 2026-10-07 review P2:卸载失败此前没有终端兜底按钮(安装/更新都有)。
  it("uninstall failure shows a terminal fallback with the uninstall command", async () => {
    const dispatch = captureHandler("agents-uninstall");
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_uninstall") {
        return Promise.resolve({
          agent_id: "claude-code",
          method: "npm",
          command: "npm uninstall -g @anthropic-ai/claude-code",
        });
      }
      return Promise.resolve(undefined);
    });
    const onClose = vi.fn();
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={onClose} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-uninstall-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-uninstall-claude-code"));
    await waitFor(() => expect(getCurrentConfirm()).toBeTruthy());
    await act(async () => resolveConfirm(true));
    await dispatch({
      kind: "done",
      agent_id: "claude-code",
      success: false,
      code: 1,
      error: "exit code: 1",
      output_tail: [],
      warning: null,
      attempts: [],
    });
    await waitFor(() => getByTestId("agent-uninstall-terminal-claude-code"));
    fireEvent.click(getByTestId("agent-uninstall-terminal-claude-code"));
    await waitFor(() => {
      const tabs = useStore.getState().terminal.tabs;
      expect(
        tabs.some((t) => t.initialCommand === "npm uninstall -g @anthropic-ai/claude-code"),
      ).toBe(true);
    });
    expect(onClose).toHaveBeenCalled();
  });

  // 2026-10-06(P1-4):can_update=false(非 npm/brew 安装 / 工具不可用)
  // 的已装 agent,「更新」按钮禁用 + tooltip 说明,不再点了才报错。
  it("Codex 安装归属不明确时，保留手动卸载入口并解释原因", async () => {
    const baseline = invokeMock.getMockImplementation()!;
    const codex = { ...FIXTURE.agents[2], can_uninstall: true, codex_update_error: "codex_install_conflict" };
    invokeMock.mockImplementation((cmd, args) => cmd === "agents_list"
      ? Promise.resolve({ agents: [codex], warnings: [] }) : baseline(cmd, args));
    render(<SettingsAgents initialAgentId="codex" onGoModels={() => {}} onCloseModal={() => {}} />);
    const btn = await screen.findByTestId("agent-update-codex");
    expect(btn).toBeDisabled();
    expect(btn.title).toContain("安装来源");
    expect(screen.getByText(btn.title)).toBeVisible();
    expect(screen.getByTestId("agent-uninstall-codex")).toBeEnabled();
  });

  it("update button is disabled with a reason tooltip when can_update is false", async () => {
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-codex")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-codex"));
    await waitFor(() => expect(getByTestId("agent-update-codex")).toBeTruthy());
    const btn = getByTestId("agent-update-codex");
    expect(btn).toHaveProperty("disabled", true);
    expect(btn.getAttribute("title")).toContain("没有可用的更新方式");
    // 对照:can_update=true 的 claude-code 可点(2026-10-13 下钻化:先回列表再进详情)
    fireEvent.click(getByTestId("settings-detail-back"));
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() =>
      expect(getByTestId("agent-update-claude-code")).toHaveProperty("disabled", false),
    );
  });

  it("uninstall button hidden when can_uninstall is false (script-installed)", async () => {
    const fixture: AgentsListResult = {
      agents: [{ ...FIXTURE.agents[0]!, can_uninstall: false }],
      warnings: [],
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(fixture);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      return Promise.resolve(undefined);
    });
    const { queryByTestId, getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-update-claude-code")).toBeTruthy());
    expect(queryByTestId("agent-uninstall-claude-code")).toBeNull();
  });

  // ─── 2026-08-21:更新失败诊断(claude-code 更新 exit 1 无据可查事故)───

  it("update failure shows output tail and an update-in-terminal fallback", async () => {
    const dispatch = captureHandler("agents-update");
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_update") {
        return Promise.resolve({
          agent_id: "claude-code",
          method: "npm",
          command: "npm install -g @anthropic-ai/claude-code@latest",
        });
      }
      return Promise.resolve(undefined);
    });
    const onClose = vi.fn();
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={onClose} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-update-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-update-claude-code"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_update", { agentId: "claude-code" }),
    );
    await dispatch({
      kind: "done",
      agent_id: "claude-code",
      success: false,
      code: 1,
      error: "exit code: 1",
      output_tail: ["npm ERR! code ECONNREFUSED", "npm ERR! proxy 127.0.0.1:1080"],
      warning: null,
      attempts: [],
    });
    // 失败状态 + 尾部输出可见(不再只有 "exit code: 1")
    await waitFor(() =>
      expect(getByTestId("agent-install-status-claude-code").textContent).toContain(
        "exit code: 1",
      ),
    );
    expect(getByTestId("agent-install-log-claude-code").textContent).toContain(
      "npm ERR! code ECONNREFUSED",
    );
    // 终端兜底按钮 → 用 Rust 实际跑的那条更新命令开 tab
    const btn = getByTestId("agent-update-terminal-claude-code");
    fireEvent.click(btn);
    await waitFor(() => {
      const tabs = useStore.getState().terminal.tabs;
      expect(
        tabs.some((t) => t.initialCommand === "npm install -g @anthropic-ai/claude-code@latest"),
      ).toBe(true);
    });
    expect(onClose).toHaveBeenCalled();
  });

  // 2026-10-07 review P2:方式降级链下 command 只记首个尝试方式;终端兜底
  // 应重跑**最后一个**失败方式的命令,而不是已失败过的首个。
  it("update-in-terminal reruns the LAST failed attempt's command, not the first", async () => {
    const dispatch = captureHandler("agents-update");
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_update") {
        return Promise.resolve({
          agent_id: "claude-code",
          method: "npm",
          command: "npm install -g @anthropic-ai/claude-code@latest",
        });
      }
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-update-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-update-claude-code"));
    await dispatch({
      kind: "done",
      agent_id: "claude-code",
      success: false,
      code: 1,
      error: "agents_attempts_failed:update:2:npm: exit code: 1; brew: exit code: 1",
      output_tail: [],
      warning: null,
      attempts: [
        {
          method: "npm",
          command: "npm install -g @anthropic-ai/claude-code@latest",
          success: false,
          code: 1,
          error: "exit code: 1",
          output_tail: [],
        },
        {
          method: "brew",
          command: "brew upgrade claude-code",
          success: false,
          code: 1,
          error: "exit code: 1",
          output_tail: [],
        },
      ],
    });
    await waitFor(() => getByTestId("agent-update-terminal-claude-code"));
    fireEvent.click(getByTestId("agent-update-terminal-claude-code"));
    await waitFor(() => {
      const tabs = useStore.getState().terminal.tabs;
      expect(tabs.some((t) => t.initialCommand === "brew upgrade claude-code")).toBe(true);
    });
  });
  it("update success does not show the terminal fallback", async () => {
    const dispatch = captureHandler("agents-update");
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_update") {
        return Promise.resolve({ agent_id: "claude-code", method: "npm", command: "npm i -g x" });
      }
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-update-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-update-claude-code"));
    await dispatch({
      kind: "done",
      agent_id: "claude-code",
      success: true,
      code: 0,
      error: null,
      output_tail: [],
      warning: null,
      attempts: [],
    });
    await waitFor(() =>
      expect(getByTestId("agent-install-status-claude-code").textContent).toContain("更新完成"),
    );
    expect(queryByTestId("agent-update-terminal-claude-code")).toBeNull();
    expect(queryByTestId("agent-install-log-claude-code")).toBeNull();
  });

  it("late log after done must not flip the card back to installing", async () => {
    // 2026-08-21 review:孙进程占管道 → reader 超时排空,Done 之后仍有
    // 迟到 Log 事件 —— 不得把已定的终态打回 running(卡片永远卡"安装中")。
    const dispatch = captureHandler("agents-update");
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_update") {
        return Promise.resolve({ agent_id: "claude-code", method: "npm", command: "npm i -g x" });
      }
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-update-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-update-claude-code"));
    await dispatch({
      kind: "done",
      agent_id: "claude-code",
      success: false,
      code: 1,
      error: "exit code: 1",
      output_tail: ["npm ERR! code ECONNREFUSED"],
      warning: null,
      attempts: [],
    });
    await waitFor(() =>
      expect(getByTestId("agent-install-status-claude-code").textContent).toContain("exit code: 1"),
    );
    // 迟到的 Log 不能覆盖终态
    await dispatch({ kind: "log", agent_id: "claude-code", line: "stale line after done" });
    expect(getByTestId("agent-install-status-claude-code").textContent).toContain("exit code: 1");
    expect(getByTestId("agent-install-status-claude-code").textContent).not.toContain("安装中");
  });

  it("agents_install invoke rejection surfaces as failed status", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_install") return Promise.reject(new Error("install already running"));
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    await waitFor(() => expect(getByTestId("agent-install-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-install-opencode"));
    await waitFor(() =>
      expect(getByTestId("agent-install-status-opencode").textContent).toContain(
        "install already running",
      ),
    );
  });

  // 2026-10-06 单任务闸前端防点:Rust 是全局单任务闸(agents_task_busy),
  // 一个任务在跑时其它卡片的后台操作按钮必须禁用,否则点了必吃错误。
  it("while one task runs, other cards' background action buttons are disabled", async () => {
    const dispatch = captureInstallHandler();
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    await waitFor(() => expect(getByTestId("agent-install-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-install-opencode"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_install", { agentId: "opencode" }),
    );
    // 其它卡片(已装的 claude-code)详情页:更新/卸载按钮禁用 + tooltip
    // (2026-10-13 下钻化:一次只开一个详情页,逐张进入断言)
    fireEvent.click(getByTestId("settings-detail-back"));
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() =>
      expect(getByTestId("agent-update-claude-code")).toHaveProperty("disabled", true),
    );
    expect(getByTestId("agent-update-claude-code").getAttribute("title")).toContain("正在进行中");
    expect(getByTestId("agent-uninstall-claude-code")).toHaveProperty("disabled", true);
    // codex 详情页同样禁用
    fireEvent.click(getByTestId("settings-detail-back"));
    await waitFor(() => expect(getByTestId("agent-card-codex")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-codex"));
    await waitFor(() =>
      expect(getByTestId("agent-update-codex")).toHaveProperty("disabled", true),
    );
    // 任务结束(Done)后恢复
    await dispatch({ kind: "done", agent_id: "opencode", success: true, code: 0, error: null, output_tail: [], warning: null, attempts: [] });
    fireEvent.click(getByTestId("settings-detail-back"));
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() =>
      expect(getByTestId("agent-update-claude-code")).toHaveProperty("disabled", false),
    );
    expect(getByTestId("agent-uninstall-claude-code")).toHaveProperty("disabled", false);
  });

  it("terminal fallback install creates a tab with an available command", async () => {
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    await waitFor(() => expect(getByTestId("agent-install-terminal-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-install-terminal-opencode"));
    await waitFor(() => {
      const tabs = useStore.getState().terminal.tabs;
      expect(
        tabs.some((t) => t.initialCommand === "npm install -g opencode-ai"),
      ).toBe(true);
    });
    expect(invokeMock).toHaveBeenCalledWith(
      "app_log_append",
      expect.objectContaining({ args: expect.objectContaining({ tag: "agents" }) }),
    );
  });

  // ─── 2026-10-15 模型网关卡(UI 收敛,spec §20.5)────────────────────
  // 「模型供应商」条目卡片列表收敛为一张卡:「经网关接入」开关 + 「默认模型」
  // select。严格边界下绑定/接入二概念合一:开关 ON(未绑定)= 按 select 选中项
  // bind(后端默认 via=true);ON(已绑定)= set_via_gateway(true);OFF =
  // set_via_gateway(false)(Revoke,binding 保留)。

  /** 未绑定状态(Revoke:kaya 未写任何配置)。 */
  const UNBOUND_CONFIG: ModelConfigStatus = {
    ...MODEL_CONFIG,
    base_url: null,
    model: null,
    has_api_key: false,
    entry_id: null,
    entry_key_present: null,
    form: null,
    via_gateway: null,
  };

  it("gateway: 卡渲染 —— 开关 + 默认模型 select,select 选中当前绑定条目,不再有逐条目按钮", async () => {
    const { container, getByTestId, getByText } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    await waitFor(() => expect(getByTestId("agent-gateway-card-claude-code")).toBeTruthy());
    expect(getByText("模型接入")).toBeTruthy();
    expect(getByTestId("agent-gateway-toggle-claude-code")).toBeTruthy();
    const select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-claude-code"),
    )) as HTMLSelectElement;
    // 初始选中 = 当前绑定条目(status.entry_id = p1)
    await waitFor(() => expect(select.value).toBe("p1:deepseek-chat"));
    // 协议族过滤:claude-code 是 anthropic 族 —— openai-only 的 p3 与
    // chat-only 的 p4 不出现在选项里。
    expect(Array.from(select.options).map((o) => o.value)).toEqual(["p1:deepseek-chat", "p2:kimi-k2-0905-preview"]);
    // 旧 UI(逐条目卡片 / 使用 / 解除使用按钮)不再出现。
    expect(container.querySelector('[data-testid^="agent-provider-"]')).toBeNull();
  });

  // 2026-10-28:端点可用但模型协议不覆盖时,禁选原因必须**精确** ——
  // 「模型协议归属不包含 Anthropic」,而不是误导性的「没有 Anthropic 端点」
  // (端点明明在)。这是自动发现行的 protocols 白名单踩过的坑:旧在线发现
  // 把「本次抓取走 chat」写成「模型只支持 chat」。
  it("gateway: 端点可用但模型协议不覆盖时给出精确原因(不是「没有端点」)", async () => {
    const providers: ModelProvider[] = [
      {
        id: "p1",
        name: "ChatOnlyModel",
        chat: null,
        anthropic: { base_url: "https://api.example.com/anthropic" },
        openai: { base_url: "https://api.example.com/v1", wire: "both" },
        models: [{ id: "chat-only-model", protocols: ["chat"] }],
      },
    ];
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(UNBOUND_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(providers);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-claude-code"),
    )) as HTMLSelectElement;
    const option = Array.from(select.options).find(
      (o) => o.value === "p1:chat-only-model",
    );
    expect(option).toBeTruthy();
    expect(option!.disabled).toBe(true);
    expect(option!.textContent).toContain("模型协议归属不包含");
    expect(option!.textContent).toContain("Anthropic");
    expect(option!.textContent).not.toContain("没有 Anthropic 端点");
  });

  it("gateway: 库列表未返回时显示加载态,返回后消失", async () => {
    let resolveList: ((v: unknown) => void) | null = null;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") {
        return new Promise((r) => {
          resolveList = r;
        });
      }
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());

    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => getByTestId("agent-gateway-loading-claude-code"));
    await act(async () => resolveList!(PROVIDERS));
    await waitFor(() => expect(queryByTestId("agent-gateway-loading-claude-code")).toBeNull());
    await waitFor(() => expect(getByTestId("agent-gateway-model-select-claude-code")).toBeTruthy());
  });

  // 2026-10-07 round-1 复审:库列表加载失败要有终态 + 重试入口 —— 此前
  // catch 只 toast,providers 恒 null,「加载模型列表…」永久停留。
  it("gateway: 加载失败显示终态与重试按钮,重试重新拉取", async () => {
    let fail = true;
    let calls = 0;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") {
        calls += 1;
        return fail ? Promise.reject(new Error("boom")) : Promise.resolve(PROVIDERS);
      }
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());

    fireEvent.click(getByTestId("agent-card-claude-code"));
    // 进入详情触发一次 load(打开是最新鲜的读点),失败后落定终态;
    // 重试再拉一次 → 恰好 2 次
    await waitFor(() => getByTestId("agent-gateway-loadfailed-claude-code"));
    expect(queryByTestId("agent-gateway-loading-claude-code")).toBeNull();
    fail = false;
    fireEvent.click(getByTestId("agent-gateway-retry-claude-code"));
    await waitFor(() => expect(getByTestId("agent-gateway-model-select-claude-code")).toBeTruthy());
    expect(calls).toBe(2);
    expect(queryByTestId("agent-gateway-loadfailed-claude-code")).toBeNull();
  });

  it("gateway: 开关 ON(已绑定)调 agents_model_set_via_gateway(true)", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_set_via_gateway")
        return Promise.resolve({
          status: { ...MODEL_CONFIG, via_gateway: true, form: "gateway" },
          warnings: [],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    // 存量绑定 via=false(回填口径「未接入」)→ 开关默认关。
    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-toggle-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.checked).toBe(false));
    fireEvent.click(toggle);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_model_set_via_gateway", {
        agentId: "claude-code",
        viaGateway: true,
      }),
    );
    // 已绑定路径只置位 via,不重新 bind。
    expect(invokeMock.mock.calls.some((c) => c[0] === "agents_model_bind")).toBe(false);
    await waitFor(() =>
      expect(infoSpy.mock.calls.some((c) => String(c[0]).includes("已接入网关"))).toBe(true),
    );
    infoSpy.mockRestore();
  });

  it("gateway: 开关 ON(未绑定)按 select 选中项调 agents_model_bind(初始 = 同族第一个未禁用条目)", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(UNBOUND_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_bind")
        return Promise.resolve({
          status: { ...UNBOUND_CONFIG, entry_id: "p1", model_id: "deepseek-chat", via_gateway: true, form: "gateway" },
          warnings: [],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-claude-code"),
    )) as HTMLSelectElement;
    // 未绑定:初始选中同族第一个未禁用条目(p1);此时开关才可点。
    await waitFor(() => expect(select.value).toBe("p1:deepseek-chat"));
    const toggle = getByTestId("agent-gateway-toggle-claude-code") as HTMLInputElement;
    await waitFor(() => expect(toggle.disabled).toBe(false));
    expect(toggle.checked).toBe(false);
    fireEvent.click(toggle);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_model_bind", {
        agentId: "claude-code",
        providerId: "p1",
        modelId: "deepseek-chat",
      }),
    );
    // 未绑定路径不走 set_via_gateway(bind 后端默认 via=true)。
    expect(
      invokeMock.mock.calls.some((c) => c[0] === "agents_model_set_via_gateway"),
    ).toBe(false);
    await waitFor(() =>
      expect(
        infoSpy.mock.calls.some((c) => String(c[0]).includes("运行中的 agent 即时生效")),
      ).toBe(true),
    );
    infoSpy.mockRestore();
  });

  it("gateway: 开关 OFF 调 agents_model_set_via_gateway(false)(Revoke,binding 保留)", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get")
        return Promise.resolve({ ...MODEL_CONFIG, via_gateway: true, form: "gateway" });
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_set_via_gateway")
        return Promise.resolve({
          status: { ...MODEL_CONFIG, via_gateway: false, form: null },
          warnings: [],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-toggle-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.checked).toBe(true));
    fireEvent.click(toggle);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_model_set_via_gateway", {
        agentId: "claude-code",
        viaGateway: false,
      }),
    );
    await waitFor(() =>
      expect(infoSpy.mock.calls.some((c) => String(c[0]).includes("已断开接入"))).toBe(true),
    );
    infoSpy.mockRestore();
  });

  it("gateway: 开关 ON 时改 select 立即 bind 新条目(即时切换默认模型)", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get")
        return Promise.resolve({ ...MODEL_CONFIG, via_gateway: true, form: "gateway" });
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_bind")
        return Promise.resolve({
          status: { ...MODEL_CONFIG, entry_id: "p2", model_id: "kimi-k2-0905-preview", via_gateway: true, form: "gateway" },
          warnings: [],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-claude-code"),
    )) as HTMLSelectElement;
    await waitFor(() => expect(select.value).toBe("p1:deepseek-chat"));
    fireEvent.change(select, { target: { value: "p2:kimi-k2-0905-preview" } });
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_model_bind", {
        agentId: "claude-code",
        providerId: "p2",
        modelId: "kimi-k2-0905-preview",
      }),
    );
    await waitFor(() => expect(select.value).toBe("p2:kimi-k2-0905-preview"));
  });

  it("gateway: 开关 OFF 时改 select 只更新本地选中,不发任何请求", async () => {
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-claude-code"),
    )) as HTMLSelectElement;
    await waitFor(() => expect(select.value).toBe("p1:deepseek-chat"));
    fireEvent.change(select, { target: { value: "p2:kimi-k2-0905-preview" } });
    await waitFor(() => expect(select.value).toBe("p2:kimi-k2-0905-preview"));
    // OFF(via=false)只落本地 state:bind / set_via_gateway 都不发。
    await act(async () => {});
    expect(invokeMock.mock.calls.some((c) => c[0] === "agents_model_bind")).toBe(false);
    expect(
      invokeMock.mock.calls.some((c) => c[0] === "agents_model_set_via_gateway"),
    ).toBe(false);
  });

  // review M1:已绑定(p1,via=false)+ OFF 态改选 p2 + 开 ON —— 必须按
  // 选中项 bind 换绑(bind 默认 via=true,一条命令换绑定 + 接入),而不是
  // setVia(true) 把旧绑定 p1 接回(那会让 select 显示 p2、实际生效 p1,
  // 永久分叉;「OFF 改选下次开 ON 生效」的承诺也落空)。
  it("gateway: 已绑定 OFF 态改选后开 ON → bind 新条目(不调 set_via_gateway)", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_bind")
        return Promise.resolve({
          status: { ...MODEL_CONFIG, entry_id: "p2", model_id: "kimi-k2-0905-preview", via_gateway: true, form: "gateway" },
          warnings: [],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-claude-code"),
    )) as HTMLSelectElement;
    await waitFor(() => expect(select.value).toBe("p1:deepseek-chat"));
    // OFF 态改选 p2:只落本地(上一用例锁),然后开 ON。
    fireEvent.change(select, { target: { value: "p2:kimi-k2-0905-preview" } });
    await waitFor(() => expect(select.value).toBe("p2:kimi-k2-0905-preview"));
    fireEvent.click(getByTestId("agent-gateway-toggle-claude-code"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_model_bind", {
        agentId: "claude-code",
        providerId: "p2",
        modelId: "kimi-k2-0905-preview",
      }),
    );
    expect(
      invokeMock.mock.calls.some((c) => c[0] === "agents_model_set_via_gateway"),
    ).toBe(false);
    // bind 回传 status(entry_id=p2)后 select 与生效一致。
    await waitFor(() => expect(select.value).toBe("p2:kimi-k2-0905-preview"));
  });

  // review m1:ON 态 select 变更触发的 bind 失败时,本地选中回滚到回读的
  // 真实绑定 —— 否则 select 停在用户刚选的条目上,与实际生效分叉。
  it("gateway: ON 态 select 变更 bind 失败 → 选中回滚到真实绑定", async () => {
    const errorSpy = vi.spyOn(toast, "error").mockImplementation(() => {});
    const attached: ModelConfigStatus = {
      ...MODEL_CONFIG,
      via_gateway: true,
      form: "gateway",
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      // 回读仍返回旧绑定 p1(收敛失败,绑定没换成 p2 的情形)。
      if (cmd === "agents_model_config_get") return Promise.resolve(attached);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_bind") return Promise.reject(new Error("sync boom"));
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-claude-code"),
    )) as HTMLSelectElement;
    await waitFor(() => expect(select.value).toBe("p1:deepseek-chat"));
    fireEvent.change(select, { target: { value: "p2:kimi-k2-0905-preview" } });
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_model_bind", {
        agentId: "claude-code",
        providerId: "p2",
        modelId: "kimi-k2-0905-preview",
      }),
    );
    await waitFor(() =>
      expect(errorSpy.mock.calls.some((c) => String(c[0]).includes("切换失败"))).toBe(true),
    );
    // 回滚:select 回到真实绑定 p1,不停在用户改选的 p2。
    await waitFor(() => expect(select.value).toBe("p1:deepseek-chat"));
    errorSpy.mockRestore();
  });

  // 网关未启用时开开关(未绑定 → bind 默认 via=true,落 Revoke 待接入):
  // 弹「现在启用网关?」——确认则顺手调 gateway_set_enabled 立即生效;
  // 取消则保留待启用意图(不调启用命令)。双开关陷阱回归测试。
  it("gateway: 网关未启用时开开关,确认后顺手启用网关", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(UNBOUND_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_STOPPED);
      if (cmd === "gateway_set_enabled") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_bind")
        return Promise.resolve({
          // 严格边界:网关未跑时新绑定(via=true)落 Revoke 待接入
          status: { ...UNBOUND_CONFIG, entry_id: "p1", model_id: "deepseek-chat", form: null, via_gateway: true },
          warnings: [],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-toggle-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.disabled).toBe(false));
    fireEvent.click(toggle);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_model_bind", {
        agentId: "claude-code",
        providerId: "p1",
        modelId: "deepseek-chat",
      }),
    );
    await waitFor(() => expect(getCurrentConfirm()).toBeTruthy());
    expect(getCurrentConfirm()?.message).toContain("允许编程 Agent 和其他客户端访问网关");
    act(() => resolveConfirm(true));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("gateway_set_enabled", {
        args: { enabled: true },
      }),
    );
    await waitFor(() =>
      expect(
        infoSpy.mock.calls.some((c) => String(c[0]).includes("运行中的 agent 即时生效")),
      ).toBe(true),
    );
    infoSpy.mockRestore();
  });

  it("gateway: 网关未启用时开开关,取消则 toast 待启用(不调启用命令)", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_STOPPED);
      if (cmd === "agents_model_set_via_gateway")
        return Promise.resolve({
          // 网关未跑时置 via=true 的收敛结果是 Revoke 待接入(form=null)。
          status: { ...MODEL_CONFIG, via_gateway: true, form: null },
          warnings: [],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-toggle-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.checked).toBe(false));
    fireEvent.click(toggle);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_model_set_via_gateway", {
        agentId: "claude-code",
        viaGateway: true,
      }),
    );
    await waitFor(() => expect(getCurrentConfirm()).toBeTruthy());
    act(() => resolveConfirm(false));
    await waitFor(() => expect(getCurrentConfirm()).toBeNull());
    expect(
      invokeMock.mock.calls.some((c) => c[0] === "gateway_set_enabled"),
    ).toBe(false);
    await waitFor(() =>
      expect(
        infoSpy.mock.calls.some((c) => String(c[0]).includes("将在网关启用后生效")),
      ).toBe(true),
    );
    infoSpy.mockRestore();
  });

  it("gateway: 内部监听运行中但未开放外部访问时开开关,确认后调 gateway_set_flags({external_access:true})", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(UNBOUND_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status")
        return Promise.resolve({ ...GATEWAY_RUNNING, enabled: false, running: true });
      if (cmd === "gateway_set_flags") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_bind")
        return Promise.resolve({
          status: { ...UNBOUND_CONFIG, entry_id: "p1", model_id: "deepseek-chat", form: null, via_gateway: true },
          warnings: [],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-toggle-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.disabled).toBe(false));
    fireEvent.click(toggle);
    await waitFor(() => expect(getCurrentConfirm()).toBeTruthy());
    expect(getCurrentConfirm()?.message).toContain("允许编程 Agent 和其他客户端访问网关");
    act(() => resolveConfirm(true));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("gateway_set_flags", {
        args: { external_access: true },
      }),
    );
    expect(invokeMock.mock.calls.some((c) => c[0] === "gateway_set_enabled")).toBe(false);
    await waitFor(() =>
      expect(
        infoSpy.mock.calls.some((c) => String(c[0]).includes("运行中的 agent 即时生效")),
      ).toBe(true),
    );
    infoSpy.mockRestore();
  });

  it("gateway: 内部监听已停止且未开放外部访问时开开关,确认后先恢复监听再开外部访问", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(UNBOUND_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_STOPPED);
      if (cmd === "gateway_set_enabled")
        return Promise.resolve({ ...GATEWAY_RUNNING, enabled: false, running: true });
      if (cmd === "gateway_set_flags") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_bind")
        return Promise.resolve({
          status: { ...UNBOUND_CONFIG, entry_id: "p1", model_id: "deepseek-chat", form: null, via_gateway: true },
          warnings: [],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-toggle-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.disabled).toBe(false));
    fireEvent.click(toggle);
    await waitFor(() => expect(getCurrentConfirm()).toBeTruthy());
    act(() => resolveConfirm(true));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("gateway_set_enabled", {
        args: { enabled: true },
      }),
    );
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("gateway_set_flags", {
        args: { external_access: true },
      }),
    );
    await waitFor(() =>
      expect(
        infoSpy.mock.calls.some((c) => String(c[0]).includes("运行中的 agent 即时生效")),
      ).toBe(true),
    );
    infoSpy.mockRestore();
  });

  it("gateway: 已授权外部访问但监听未运行时开开关,无需重复确认直接拉起 (G3)", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(UNBOUND_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status")
        return Promise.resolve({ ...GATEWAY_STOPPED, enabled: true, running: false });
      if (cmd === "gateway_set_enabled") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_bind")
        return Promise.resolve({
          status: { ...UNBOUND_CONFIG, entry_id: "p1", model_id: "deepseek-chat", form: null, via_gateway: true },
          warnings: [],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-toggle-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.disabled).toBe(false));
    fireEvent.click(toggle);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("gateway_set_enabled", {
        args: { enabled: true },
      }),
    );
    expect(getCurrentConfirm()).toBeNull();
    expect(invokeMock.mock.calls.some((c) => c[0] === "gateway_set_flags")).toBe(false);
    await waitFor(() =>
      expect(
        infoSpy.mock.calls.some((c) => String(c[0]).includes("运行中的 agent 即时生效")),
      ).toBe(true),
    );
    infoSpy.mockRestore();
  });

  it("gateway: 陈旧 enabled=true 快照与最新撤销状态竞态时不得无确认重开外部访问 (G6)", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(UNBOUND_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status")
        return Promise.resolve({ ...GATEWAY_STOPPED, enabled: true, running: false });
      if (cmd === "gateway_set_enabled")
        return Promise.resolve({ ...GATEWAY_RUNNING, enabled: false, running: true });
      if (cmd === "agents_model_bind")
        return Promise.resolve({
          status: { ...UNBOUND_CONFIG, entry_id: "p1", model_id: "deepseek-chat", form: null, via_gateway: true },
          warnings: [],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-toggle-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.disabled).toBe(false));
    fireEvent.click(toggle);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("gateway_set_enabled", {
        args: { enabled: true },
      }),
    );
    expect(getCurrentConfirm()).toBeNull();
    expect(invokeMock.mock.calls.some((c) => c[0] === "gateway_set_flags")).toBe(false);
    await waitFor(() =>
      expect(
        infoSpy.mock.calls.some((c) => String(c[0]).includes("将在网关启用后生效")),
      ).toBe(true),
    );
    infoSpy.mockRestore();
  });

  it("gateway: 模型库读取触发网关自愈后重读网关状态,目录不再显示网关未运行 (H2)", async () => {
    let gatewayState: typeof GATEWAY_RUNNING | typeof GATEWAY_STOPPED = {
      ...GATEWAY_STOPPED,
      enabled: true,
      running: false,
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") {
        gatewayState = { ...GATEWAY_RUNNING };
        return Promise.resolve(PROVIDERS);
      }
      if (cmd === "gateway_get_status") return Promise.resolve({ ...gatewayState });
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-gateway-toggle-claude-code")).toBeTruthy());
    await waitFor(() =>
      expect(queryByTestId("agent-gateway-catalog-off-claude-code")).toBeNull(),
    );
  });

  it("gateway: 绑定命令恢复网关后重读状态,切换成功不再显示网关未运行 (H2)", async () => {
    let gatewayState: typeof GATEWAY_RUNNING | typeof GATEWAY_STOPPED = {
      ...GATEWAY_STOPPED,
      enabled: true,
      running: false,
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(UNBOUND_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve({ ...gatewayState });
      if (cmd === "agents_model_bind") {
        gatewayState = { ...GATEWAY_RUNNING };
        return Promise.resolve({
          status: { ...UNBOUND_CONFIG, entry_id: "p1", model_id: "deepseek-chat", form: "gateway", via_gateway: true },
          warnings: [],
        });
      }
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-toggle-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.disabled).toBe(false));
    fireEvent.click(toggle);
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("agents_model_bind", expect.anything()));
    await waitFor(() =>
      expect(queryByTestId("agent-gateway-catalog-off-claude-code")).toBeNull(),
    );
  });

  it("gateway: 绑定失败但命令已恢复网关时仍重读状态 (H2)", async () => {
    let gatewayState: typeof GATEWAY_RUNNING | typeof GATEWAY_STOPPED = {
      ...GATEWAY_STOPPED,
      enabled: true,
      running: false,
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(UNBOUND_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve({ ...gatewayState });
      if (cmd === "agents_model_bind") {
        gatewayState = { ...GATEWAY_RUNNING };
        return Promise.reject(new Error("bind failed"));
      }
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-toggle-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.disabled).toBe(false));
    fireEvent.click(toggle);
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("agents_model_bind", expect.anything()));
    await waitFor(() =>
      expect(queryByTestId("agent-gateway-catalog-off-claude-code")).toBeNull(),
    );
  });

  it("gateway: 重新接入失败但命令已恢复网关时仍重读状态 (H2)", async () => {
    let gatewayState: typeof GATEWAY_RUNNING | typeof GATEWAY_STOPPED = {
      ...GATEWAY_STOPPED,
      enabled: true,
      running: false,
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve({ ...gatewayState });
      if (cmd === "agents_model_set_via_gateway") {
        gatewayState = { ...GATEWAY_RUNNING };
        return Promise.reject(new Error("set via failed"));
      }
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-toggle-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.disabled).toBe(false));
    fireEvent.click(toggle);
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("agents_model_set_via_gateway", expect.anything()));
    await waitFor(() =>
      expect(queryByTestId("agent-gateway-catalog-off-claude-code")).toBeNull(),
    );
  });

  it("gateway: owner 被异 variant 持有时开关置灰 + 提示", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status")
        return Promise.resolve({ ...GATEWAY_STOPPED, blocked_by: "intl" });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-toggle-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.disabled).toBe(true));
    expect(getByTestId("agent-gateway-card-claude-code").textContent).toContain(
      "网关正被 intl 实例持有",
    );
  });

  it("gateway: 操作进行中(viaBusy)开关与 select 都禁用,落定后恢复", async () => {
    let release: (() => void) | null = null;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_set_via_gateway")
        return new Promise((r) => {
          release = () =>
            r({ status: { ...MODEL_CONFIG, via_gateway: true, form: "gateway" }, warnings: [] });
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-toggle-claude-code"),
    )) as HTMLInputElement;
    const select = getByTestId("agent-gateway-model-select-claude-code") as HTMLSelectElement;
    await waitFor(() => expect(toggle.disabled).toBe(false));
    fireEvent.click(toggle);
    // 命令在途:两个控件都禁用
    await waitFor(() => {
      expect(toggle.disabled).toBe(true);
      expect(select.disabled).toBe(true);
    });
    await act(async () => release!());
    await waitFor(() => {
      expect(toggle.disabled).toBe(false);
      expect(select.disabled).toBe(false);
    });
  });

  it("gateway: 无同族条目时空态提示 + 「去模型页添加」CTA,开关置灰", async () => {
    const onGoModels = vi.fn();
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(UNBOUND_CONFIG);
      // p3(openai-only)/ p4(chat-only)都不属于 claude-code 的 anthropic 族。
      if (cmd === "model_library_list") return Promise.resolve([PROVIDERS[2], PROVIDERS[3]]);
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={onGoModels} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    await waitFor(() => expect(getByTestId("agent-gateway-empty-cta-claude-code")).toBeTruthy());
    // 空态不渲染 select;未绑定 + 无可选条目 → 开关置灰。
    expect(queryByTestId("agent-gateway-model-select-claude-code")).toBeNull();
    expect(
      (getByTestId("agent-gateway-toggle-claude-code") as HTMLInputElement).disabled,
    ).toBe(true);
    fireEvent.click(getByTestId("agent-gateway-empty-cta-claude-code"));
    expect(onGoModels).toHaveBeenCalledTimes(1);
  });

  // §17.5:冲突徽标 + 「重新接入」(= 同一命令置 true,Rust force 收敛)。
  // 徽标数据源是 Rust 回传的 drift_conflict,不是前端值比对。
  it("gateway: drift_conflict 亮徽标,「重新接入」调 set_via_gateway(true)", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get")
        return Promise.resolve({ ...MODEL_CONFIG, via_gateway: true, drift_conflict: true });
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      // review R1(Minor-8):网关启用且在跑 → 重新接入不弹「顺手启用」
      // 确认(confirm 无人应答会吊住命令,下面的「命令已调用」断言同时
      // 锁死「不弹确认」这条生产路径)。
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_set_via_gateway")
        return Promise.resolve({
          status: { ...MODEL_CONFIG, via_gateway: true, drift_conflict: false, form: "gateway" },
          warnings: [],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    await waitFor(() =>
      expect(getByTestId("agent-gateway-conflict-claude-code").textContent).toContain(
        "配置在 kaya 之外被修改",
      ),
    );
    fireEvent.click(getByTestId("agent-gateway-reattach-claude-code"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_model_set_via_gateway", {
        agentId: "claude-code",
        viaGateway: true,
      }),
    );
  });

  // 2026-10-20 批次一 Task 5(spec §5.2):投影诊断警示行 —— gateway
  // status 的 projection_diag 含该 agent 的 excluded 时,Agents 详情页
  // 渲染警示行 + 展开明细 + 「去设置」按钮。锁「全接入时无警示」与
  // 「有排除时必渲染」两条边界。
  it("gateway: projection_diag.excluded 非空时渲染警示行 + 展开 + 去设置", async () => {
    const goModels = vi.fn();
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "agents_tune_get") return Promise.resolve(TUNE_STATUS_NONE);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "model_library_overview") return Promise.resolve({
        bindings: {
          "claude-code": { provider_id: "p1", model_id: "deepseek-chat", via_gateway: false },
        },
        key_present: { p1: true, p2: true },
      });
      if (cmd === "gateway_get_status")
        return Promise.resolve({
          ...GATEWAY_RUNNING,
          projection_diag: [
            {
              agent_id: "claude-code",
              included: 1,
              excluded: [
                {
                  provider_id: "p_no_cred",
                  provider_name: "MiniMax",
                  model_id: "MiniMax-Text-01",
                  reason: "credential_not_ready",
                },
                {
                  provider_id: "p_disabled",
                  provider_name: "DeepSeek",
                  model_id: "deepseek-v4-flash",
                  reason: "model_disabled",
                },
              ],
              // 2026-10-21(review I1):权威性标志 —— 凭据判定权威时才渲染
              // 警示行。
              authoritative: true,
            },
            // 别的 agent 不影响 claude 详情页。
            { agent_id: "codex", included: 0, excluded: [], authoritative: true },
          ],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={goModels} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    // 警示行 + 文案(provider 数 + model 数 + 摘要)
    const warning = await waitFor(() =>
      getByTestId("agent-gateway-projection-warning-claude-code"),
    );
    await waitFor(() =>
      expect(warning.textContent).toContain("2 个"),
    );
    expect(warning.textContent).toContain("MiniMax");
    expect(warning.textContent).toContain("DeepSeek");
    // 投影 reason 本地化文案(2026-10-20 批次一 Task 5 review #1):
    // 锁定 snake_case wire reason 直达 i18n key,断言实际翻译字符串
    // `凭据未就绪` 出现在警示行(摘要里)与明细列表里(逐条 reason)。
    // 此前 camelCase 转换会让该字符串落到 unknown,此断言会失败。
    expect(warning.textContent).toContain("凭据未就绪");

    // 展开明细(默认收起)
    expect(
      getByTestId("agent-gateway-projection-details-claude-code"),
    ).toBeTruthy();
    fireEvent.click(getByTestId("agent-gateway-projection-details-claude-code"));
    const list = await waitFor(() =>
      getByTestId("agent-gateway-projection-details-list-claude-code"),
    );
    expect(list.children.length).toBe(2);
    // 明细列表逐条 reason 也走 i18n:`model_disabled` → 「模型已停用」。
    await waitFor(() =>
      expect(list.textContent).toContain("模型已停用"),
    );

    // 关闭接入时的临时选择不是绑定；跳转仍用权威绑定。
    fireEvent.change(getByTestId("agent-gateway-model-select-claude-code"), {
      target: { value: "p2:kimi-k2-0905-preview" },
    });
    fireEvent.click(getByTestId("agent-gateway-projection-go-settings-claude-code"));
    expect(goModels).toHaveBeenCalledExactlyOnceWith({ providerId: "p1", modelId: "deepseek-chat" }, "claude-code");
  });

  it("gateway: projection_diag.excluded 为空时不渲染警示行", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "agents_tune_get") return Promise.resolve(TUNE_STATUS_NONE);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status")
        return Promise.resolve({
          ...GATEWAY_RUNNING,
          // 全接入 → 无警示
          projection_diag: [
            {
              agent_id: "claude-code",
              included: 2,
              excluded: [],
              authoritative: true,
            },
          ],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() =>
      expect(getByTestId("agent-gateway-toggle-claude-code")).toBeTruthy(),
    );
    expect(
      queryByTestId("agent-gateway-projection-warning-claude-code"),
    ).toBeNull();
  });

  // 2026-10-21 final fix wave · review I1:凭据判定**不权威**(网关未运行
  // / 快照不可用)时,投影诊断不含凭据结论 —— 警示行整段不渲染(镜像同
  // 文件 `rowReason` 的 `!gatewayLive` 纪律),不得拿它当「未接入」提示。
  it("gateway: projection_diag.authoritative=false 时不渲染警示行", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "agents_tune_get") return Promise.resolve(TUNE_STATUS_NONE);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status")
        return Promise.resolve({
          ...GATEWAY_RUNNING,
          projection_diag: [
            {
              agent_id: "claude-code",
              included: 1,
              excluded: [
                {
                  provider_id: "p_no_cred",
                  provider_name: "MiniMax",
                  model_id: "MiniMax-Text-01",
                  reason: "credential_not_ready",
                },
              ],
              authoritative: false,
            },
          ],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() =>
      expect(getByTestId("agent-gateway-toggle-claude-code")).toBeTruthy(),
    );
    expect(
      queryByTestId("agent-gateway-projection-warning-claude-code"),
    ).toBeNull();
  });

  // 2026-10-07 review P2:绑定成功但收敛带非致命警告(codex catalog 生成失败
  // 等)时,除了成功 toast 还要补一条警告 toast;警告是 sentinel
  // (agent_model_catalog_warning:*),toast 前逐条过 localizeAgentError。
  it("gateway: 绑定返回 warnings 时追加本地化警告 toast", async () => {
    const warnSpy = vi.spyOn(toast, "warning");
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(UNBOUND_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_bind")
        return Promise.resolve({
          status: { ...UNBOUND_CONFIG, entry_id: "p1", model_id: "deepseek-chat", via_gateway: true, form: "gateway" },
          warnings: ["agent_model_catalog_warning:no_binary"],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-toggle-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.disabled).toBe(false));
    fireEvent.click(toggle);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_model_bind", expect.anything()),
    );
    await waitFor(() =>
      expect(
        warnSpy.mock.calls.some((c) => String(c[0]).includes("未找到 codex 二进制")),
      ).toBe(true),
    );
    // sentinel 不原样透出
    expect(
      warnSpy.mock.calls.some((c) => String(c[0]).includes("agent_model_catalog_warning")),
    ).toBe(false);
    warnSpy.mockRestore();
  });

  it("gateway: bind 失败 → 失败 toast + 状态回读 + busy 复位", async () => {
    const errorSpy = vi.spyOn(toast, "error").mockImplementation(() => {});
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(UNBOUND_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_bind")
        return Promise.reject(new Error("base_url must not be empty"));
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-toggle-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.disabled).toBe(false));
    const getsBefore = invokeMock.mock.calls.filter(
      (c) => c[0] === "agents_model_config_get",
    ).length;
    fireEvent.click(toggle);
    await waitFor(() =>
      expect(errorSpy.mock.calls.some((c) => String(c[0]).includes("切换失败"))).toBe(true),
    );
    // 失败时同步一次真实状态(绑定可能已落、只是配置没跟上;+1),
    // 随后 onLibraryChanged 的 revision 自增再触发详情页重读(+1)。
    await waitFor(() =>
      expect(
        invokeMock.mock.calls.filter((c) => c[0] === "agents_model_config_get").length,
      ).toBe(getsBefore + 2),
    );
    // busy 复位:开关恢复可点。
    await waitFor(() => expect(toggle.disabled).toBe(false));
    errorSpy.mockRestore();
  });

  it("gateway: 绑定只传选择(agents_model_bind),前端不读 keychain、不解析端点", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(UNBOUND_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_bind")
        return Promise.resolve({
          status: { ...UNBOUND_CONFIG, entry_id: "p1", model_id: "deepseek-chat", via_gateway: true, form: "gateway" },
          warnings: [],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-toggle-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.disabled).toBe(false));
    fireEvent.click(toggle);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_model_bind", expect.anything()),
    );
    // 唯一写入点不变量:前端不读 keychain(端点 / key 全由 Rust 从库解析)。
    expect(invokeMock.mock.calls.some((c) => c[0] === "secret_get")).toBe(false);
  });

  it("gateway: 绑定后重读受影响卡片的 status(绑定可能顺带改写别的 agent,D3)", async () => {
    // 决策 D3:绑定走的是整条 mutate_library 编排,而编排里的 sync_locked →
    // sync_agents 遍历全部受支持 agent —— 开一次开关可能顺带改写甚至
    // un-apply 另一个 agent 的配置。两条不变量:
    //   ① 目标 agent 的 status 来自 bind 的返回值(不额外发 get);
    //   ② 挂载中的卡片的 get 都被重发一次(revision → useEffect deps)。
    //      下钻形态:一次只挂一张详情页 —— 不变量② 改写为「打开的详情页
    //      立即重读(+1);返回列表时三行重挂各读一次(+3)」。
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(UNBOUND_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_bind")
        return Promise.resolve({
          status: { ...UNBOUND_CONFIG, entry_id: "p1", model_id: "deepseek-chat", via_gateway: true, form: "gateway" },
          warnings: [],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-toggle-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.disabled).toBe(false));
    const getsBefore = invokeMock.mock.calls.filter(
      (c) => c[0] === "agents_model_config_get",
    ).length;
    fireEvent.click(toggle);
    const countGets = () =>
      invokeMock.mock.calls.filter((c) => c[0] === "agents_model_config_get").length;
    // 打开的详情页立即重读(+1);绑定本身只调一次,不额外发 get。
    await waitFor(() => expect(countGets()).toBe(getsBefore + 1));
    expect(invokeMock.mock.calls.filter((c) => c[0] === "agents_model_bind")).toHaveLength(1);
    // 返回列表:三行重挂各重读一次(+3),列表行的绑定副行不停在过期状态。
    fireEvent.click(getByTestId("settings-detail-back"));
    await waitFor(() => expect(countGets()).toBe(getsBefore + 1 + 3));
  });

  it("unsupported agent 的详情页不渲染模型网关卡", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") {
        return Promise.resolve({ ...MODEL_CONFIG, supported: false });
      }
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    // supported=false 判定是异步的:等 agents_model_config_get 落定后再断言
    await waitFor(() =>
      expect(
        invokeMock.mock.calls.some(
          ([cmd, args]) =>
            cmd === "agents_model_config_get" &&
            (args as { agentId?: string })?.agentId === "claude-code",
        ),
      ).toBe(true),
    );
    await act(async () => {});
    expect(queryByTestId("agent-gateway-card-claude-code")).toBeNull();
  });

  // 2026-10-15 UI 收敛:列表行绑定名只在 via_gateway === true 时显示
  // (via=false 的绑定只是占位 Revoke,显示绑定名会误导为「在用」)。
  it("gateway: 列表行副行只在 via=true 时显示绑定条目名", async () => {
    useStore.setState({ modelLibraryProviders: PROVIDERS });
    let via = false;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get")
        return Promise.resolve({ ...MODEL_CONFIG, via_gateway: via });
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      return Promise.resolve(undefined);
    });
    const { getByTestId, unmount } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    // via=false:有绑定但不显示条目名(显示「未接入模型网关」)
    await waitFor(() => expect(getByTestId("agent-bound-claude-code")).toBeTruthy());
    await waitFor(() =>
      expect(getByTestId("agent-bound-claude-code").textContent).not.toContain("DeepSeek"),
    );
    // 2026-10-15 文案收尾:未接入不再显示裸「未绑定」
    expect(getByTestId("agent-bound-claude-code").textContent).toContain("未接入模型网关");
    unmount();
    // via=true:显示绑定条目名(带「模型:」前缀)
    via = true;
    const second = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() =>
      expect(second.getByTestId("agent-bound-claude-code").textContent).toContain(
        "模型:DeepSeek",
      ),
    );
    second.unmount();
  });

  // 2026-10-16 发版 review round-3 M3:列表行读配置状态失败要显示未知态
  // —— 此前 catch 只留 status=null,boundName 回落「未接入模型网关」,把
  // 读取错误伪装成确定的未接入状态。
  it("gateway: 列表行读状态失败显示「状态读取失败」,不伪装「未接入」", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get")
        return Promise.reject(new Error("settings.json: invalid json"));
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() =>
      expect(getByTestId("agent-bound-claude-code").textContent).toContain(
        "状态读取失败",
      ),
    );
    expect(getByTestId("agent-bound-claude-code").textContent).not.toContain(
      "未接入模型网关",
    );
  });

  // ─── 2026-09-12:nvm 多版本分叉(运行时可见性 + 一键修复)───

  it("runtime_visible=false 的已装 agent 显示分叉提示 + 修复按钮,点击调 agents_install_runtime", async () => {
    const diverged: AgentsListResult = {
      agents: [
        {
          ...FIXTURE.agents[0]!,
          runtime_visible: false,
          launch_readiness: "not_on_runtime_path",
          repair_available: true,
        },
      ],
      warnings: [],
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(diverged);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_install_runtime") {
        return Promise.resolve({
          agent_id: "claude-code",
          method: "npm",
          command: "/home/u/.nvm/versions/node/v24.20.0/bin/npm install -g @anthropic-ai/claude-code",
        });
      }
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() =>
      expect(getByTestId("agent-runtime-warning-claude-code")).toBeTruthy(),
    );
    // 提示里带探测到的绝对路径(用户能看出副本装在哪)
    expect(getByTestId("agent-runtime-warning-claude-code").textContent).toContain(
      "PATH",
    );
    fireEvent.click(getByTestId("agent-install-runtime-claude-code"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_install_runtime", {
        agentId: "claude-code",
      }),
    );
  });

  it("repair_available=false 时只提示、不给修复按钮", async () => {
    const diverged: AgentsListResult = {
      agents: [
        {
          ...FIXTURE.agents[0]!,
          runtime_visible: false,
          launch_readiness: "not_on_runtime_path",
          repair_available: false,
        },
      ],
      warnings: [],
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(diverged);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() =>
      expect(getByTestId("agent-runtime-warning-claude-code")).toBeTruthy(),
    );
    expect(queryByTestId("agent-install-runtime-claude-code")).toBeNull();
    expect(getByTestId("agent-install-runtime-unavailable-claude-code")).toBeTruthy();
  });

  it("runtime_visible=true / 未安装时不显示分叉提示", async () => {
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    // 2026-10-13 下钻化:分叉提示在详情页「安装管理」区,逐张进入断言
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-update-claude-code")).toBeTruthy());
    expect(queryByTestId("agent-runtime-warning-claude-code")).toBeNull();
    // 未安装的 opencode(runtime_visible=null)同样不提示
    fireEvent.click(getByTestId("settings-detail-back"));
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    await waitFor(() => expect(getByTestId("agent-install-opencode")).toBeTruthy());
    expect(queryByTestId("agent-runtime-warning-opencode")).toBeNull();
  });

  // ─── 2026-10-15 模型网关卡:select 禁选矩阵(codex wire / 停用切片)───
  // 禁选条目保留在 option 里并带原因后缀(不渲染即不可选,与旧「使用」按钮
  // 禁用同口径);判定纯函数与旧卡片同源(resolveEndpoint /
  // disabledEndpointFor;旧 codexWireOk 已随模型级切片判定移除)。

  // 2026-11-21(Responses→Chat):codex 的入站 Responses 无原生切片时可复用
  // Chat 切片经 ResponsesToChat 适配 —— 未声明 Responses wire 的 openai
  // 切片与仅 chat 端点的条目**均可选**(URL 取 Chat 切片实际地址);
  // 真正缺端点(anthropic-only)的 provider 仍不进 openai 族选项。
  it("gateway: codex 默认模型 select 的 wire 矩阵(未声明 Responses / chat 回退均可走 Chat 适配)", async () => {
    const anthropicOnly: ModelProvider = {
      id: "p5",
      name: "AnthropicOnly",
      chat: null,
      anthropic: { base_url: "https://api.deepseek.com/anthropic" },
      openai: null,
      models: [{ id: "deepseek-chat" }],
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve([...PROVIDERS, anthropicOnly]);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-codex")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-codex"));

    const select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-codex"),
    )) as HTMLSelectElement;
    // openai 族(openai 切片或 chat 回退):p1/p2/p3/p4 在列;
    // anthropic-only 的 p5 不属于该族,不出现。
    const options = Array.from(select.options);
    expect(options.map((o) => o.value)).toEqual(["p1:deepseek-chat", "p2:kimi-k2-0905-preview", "p3:openai/gpt-4o-mini", "p4:deepseek-chat"]);
    // p1/p2 声明 wire=both → 原生 Responses 候选;p3 有 openai 切片但
    // wire=chat(未声明 Responses)→ 可选(Chat 适配,URL = openai 切片);
    // p4 仅 chat → 可选(Chat 适配,URL = chat 切片)。
    expect(options[0]!.disabled).toBe(false);
    expect(options[1]!.disabled).toBe(false);
    expect(options[2]!.disabled).toBe(false);
    expect(options[2]!.textContent).not.toContain("未声明 Responses");
    expect(options[3]!.disabled).toBe(false);
    expect(options[3]!.textContent).not.toContain("没有可用的 OpenAI 端点");
  });

  // 2026-11-21(Responses→Chat 默认绑定策略):族内**没有原生 Responses 候选**
  // 时,初次预选落到第一个适配候选(chat-only 条目不再被排除)。
  it("gateway: codex 无原生候选时初次预选第一个 Chat 适配候选", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(UNBOUND_CONFIG);
      if (cmd === "model_library_list")
        return Promise.resolve(PROVIDERS.filter((p) => p.id === "p4"));
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-codex")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-codex"));
    const select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-codex"),
    )) as HTMLSelectElement;
    await waitFor(() => expect(select.value).toBe("p4:deepseek-chat"));
  });

  // 2026-11-21(Responses→Chat):codex 绑定校验与 Rust
  // `gateway_protocol_slice` 同口径 —— Chat 适配候选(bind 时 URL 解析到
  // Chat 切片)与原生候选都能点选保存,agents_model_bind 收到准确三元组。
  it("gateway: codex 点选 Chat 适配条目(未声明 Responses / 仅 chat)bind 收到准确三元组", async () => {
    const infoSpy = vi.spyOn(toast, "info").mockImplementation(() => {});
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(UNBOUND_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_bind")
        return Promise.resolve({
          status: { ...UNBOUND_CONFIG, entry_id: "p3", model_id: "openai/gpt-4o-mini", via_gateway: true, form: "gateway" },
          warnings: [],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-codex")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-codex"));

    const select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-codex"),
    )) as HTMLSelectElement;
    // 未绑定初次预选**原生优先**:p1/p2 声明 wire=both → 第一个原生候选
    // p1:deepseek-chat(2026-11-21 Responses→Chat 默认绑定策略)。
    await waitFor(() => expect(select.value).toBe("p1:deepseek-chat"));
    fireEvent.change(select, { target: { value: "p4:deepseek-chat" } });
    fireEvent.click(getByTestId("agent-gateway-toggle-codex") as HTMLInputElement);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_model_bind", {
        agentId: "codex",
        providerId: "p4",
        modelId: "deepseek-chat",
      }),
    );
    infoSpy.mockRestore();
  });

  it("gateway: 仅 chat 端点的条目在 opencode select 可选(chat 回退)", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));

    const select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-opencode"),
    )) as HTMLSelectElement;
    const options = Array.from(select.options);
    // opencode 是 openai 族(含 chat 回退):p1-p4 全在列;p4 chat-only 可选。
    expect(options.map((o) => o.value)).toEqual(["p1:deepseek-chat", "p2:kimi-k2-0905-preview", "p3:openai/gpt-4o-mini", "p4:deepseek-chat"]);
    expect(options.find((o) => o.value === "p4:deepseek-chat")!.disabled).toBe(false);
    expect(options.find((o) => o.value === "p4:deepseek-chat")!.textContent).not.toContain(
      "没有可用的 OpenAI 端点",
    );
  });

  // 2026-09-18(E52b):停用切片视同缺席,但要给精确的「端点已停用」原因
  // (可行动路径是重新启用),而不是泛泛的「没有端点」。
  it("gateway: openai 端点已停用的条目禁选并带「端点已停用」后缀(E52b)", async () => {
    const disabledOpenai: ModelProvider = {
      id: "p9",
      name: "DisabledOpenai",
      chat: null,
      anthropic: null,
      openai: {
        base_url: "https://api.deepseek.com/v1",
        wire: "both",
        enabled: false,
      },
      models: [{ id: "deepseek-chat" }],
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve([...PROVIDERS, disabledOpenai]);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    // opencode(openai 族):停用切片 → endpointDisabled 后缀
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    let select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-opencode"),
    )) as HTMLSelectElement;
    let opt = Array.from(select.options).find((o) => o.value === "p9:deepseek-chat")!;
    expect(opt.disabled).toBe(true);
    expect(opt.textContent).toContain("OpenAI 端点已停用");
    expect(opt.textContent).not.toContain("没有可用的 OpenAI 端点");
    // codex 同口径(2026-09-13 review round1:停用优先于 noOpenaiForCodex)
    fireEvent.click(getByTestId("settings-detail-back"));
    await waitFor(() => expect(getByTestId("agent-card-codex")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-codex"));
    select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-codex"),
    )) as HTMLSelectElement;
    opt = Array.from(select.options).find((o) => o.value === "p9:deepseek-chat")!;
    expect(opt.disabled).toBe(true);
    expect(opt.textContent).toContain("OpenAI 端点已停用");
    expect(opt.textContent).not.toContain("没有可用的 OpenAI 端点");
  });

  // 2026-10-28(review):混合情形 —— openai 切片停用、chat 回退可用,而模型
  // 显式 protocols 不覆盖 openai。端点其实可用(chat 回退),可行动路径是改
  // 模型的协议归属,不是去重新启用端点 ⇒ 优先报 protocolNotCovered(旧实现
  // 先判 disabledEndpointFor,误报「OpenAI 端点已停用」)。
  it("gateway: openai 停用但 chat 回退可用时报「模型协议归属」而非「端点已停用」", async () => {
    const mixed: ModelProvider = {
      id: "p7",
      name: "Mixed",
      chat: {
        base_url: "https://api.mixed.com/v1",
        reasoning_model: null,
        thinking: "auto",
        max_context_messages: null,
      },
      anthropic: null,
      openai: { base_url: "https://api.mixed.com/v1", wire: "both", enabled: false },
      models: [{ id: "m-anthropic-only", protocols: ["anthropic"] }],
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve([...PROVIDERS, mixed]);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    // opencode(openai 族):chat 回退可用 ⇒ 报模型协议归属。
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    let select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-opencode"),
    )) as HTMLSelectElement;
    let opt = Array.from(select.options).find((o) => o.value === "p7:m-anthropic-only")!;
    expect(opt.disabled).toBe(true);
    expect(opt.textContent).toContain("模型协议归属不包含 OpenAI");
    expect(opt.textContent).not.toContain("OpenAI 端点已停用");
    expect(opt.textContent).not.toContain("没有可用的 OpenAI 端点");
    // codex(2026-11-21 Responses→Chat):chat 回退同样服务 codex 的入站
    // Responses → provider 可服务,报模型协议归属(与 opencode 同口径;
    // 「必须声明原生 Responses」的禁选原因已随 Chat 适配绑定放开移除)。
    fireEvent.click(getByTestId("settings-detail-back"));
    await waitFor(() => expect(getByTestId("agent-card-codex")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-codex"));
    select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-codex"),
    )) as HTMLSelectElement;
    opt = Array.from(select.options).find((o) => o.value === "p7:m-anthropic-only")!;
    expect(opt.disabled).toBe(true);
    expect(opt.textContent).toContain("模型协议归属不包含 OpenAI");
    expect(opt.textContent).not.toContain("没有可用的 OpenAI 端点");
  });

  it("gateway: Codex 强制经 Chat 但无 Chat 切片时提示恢复切片或关闭转发", async () => {
    const forcedNoChat: ModelProvider = {
      id: "p-forced-no-chat",
      name: "ForcedNoChat",
      chat: null,
      anthropic: null,
      openai: { base_url: "https://api.responses.example/v1", wire: "responses" },
      models: [{ id: "m-responses", responses_via_chat: true }],
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve([forcedNoChat]);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-codex")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-codex"));
    const select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-codex"),
    )) as HTMLSelectElement;
    const option = Array.from(select.options).find((row) => row.value === "p-forced-no-chat:m-responses")!;
    expect(option.disabled).toBe(true);
    expect(option.textContent).toContain("Responses 经 Chat 转发");
    expect(option.textContent).toContain("模型协议归属包含 OpenAI");
    expect(option.textContent).not.toContain("没有 OpenAI 端点");
  });

  it("gateway: 绑定条目后来被禁选时 select 仍如实显示绑定值(option 禁选但选中)", async () => {
    // codex 存量绑定到**已停用模型**(p1 的 deepseek-chat enabled:false):
    // 不可再选,但 select 要显示实际绑定。
    const disabledModelProviders: ModelProvider[] = PROVIDERS.map((p) =>
      p.id === "p1"
        ? { ...p, models: [{ id: "deepseek-chat", enabled: false }] }
        : p,
    );
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get")
        return Promise.resolve({ ...MODEL_CONFIG, entry_id: "p1", model_id: "deepseek-chat" });
      if (cmd === "model_library_list") return Promise.resolve(disabledModelProviders);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-codex")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-codex"));

    const select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-codex"),
    )) as HTMLSelectElement;
    await waitFor(() => expect(select.value).toBe("p1:deepseek-chat"));
    const opt = Array.from(select.options).find((o) => o.value === "p1:deepseek-chat")!;
    expect(opt.disabled).toBe(true);
  });

  // ─── 2026-10-16(供应商分层 Task 13):默认模型 select 两级 provider→model ───

  it("gateway: 默认模型 select 按 provider 分组(optgroup 组标签 = 供应商名)", async () => {
    const multi: ModelProvider = {
      id: "p1",
      name: "DeepSeek",
      chat: null,
      anthropic: { base_url: "https://api.deepseek.com/anthropic" },
      openai: { base_url: "https://api.deepseek.com/v1", wire: "both" },
      models: [{ id: "deepseek-chat" }, { id: "deepseek-reasoner" }],
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list")
        return Promise.resolve([multi, PROVIDERS[1]!, PROVIDERS[2]!]);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-claude-code"),
    )) as HTMLSelectElement;
    await waitFor(() => expect(select.value).toBe("p1:deepseek-chat"));
    // claude-code 是 anthropic 族:p1(两模型)/ p2 在列,openai-only 的 p3 排除。
    const groups = Array.from(select.querySelectorAll("optgroup"));
    expect(groups.map((g) => g.label)).toEqual(["DeepSeek", "Kimi"]);
    expect(groups[0]!.getAttribute("data-testid")).toBe(
      "agent-gateway-model-group-claude-code-p1",
    );
    // 选项值仍是 <provider_id>:<model_id> compound,组内按 models 顺序。
    expect(Array.from(select.options).map((o) => o.value)).toEqual([
      "p1:deepseek-chat",
      "p1:deepseek-reasoner",
      "p2:kimi-k2-0905-preview",
    ]);
    // 两级选择:复合值可正常选中(bind 切分参数断言见「开关 ON 时改 select」
    // 等既有用例;本例 via=false,变更只落本地选中)。
    fireEvent.change(select, { target: { value: "p1:deepseek-reasoner" } });
    await waitFor(() => expect(select.value).toBe("p1:deepseek-reasoner"));
  });

  it("gateway: legacy 载体绑定(entry_id 为 m_ 老 id 且缺 model_id)回显降级到该协议第一个可用模型", async () => {
    const legacy: ModelProvider = {
      id: "p9",
      name: "Legacy",
      legacy_entry_id: "m_aaaa0001",
      chat: null,
      anthropic: { base_url: "https://legacy.example.com/anthropic" },
      openai: null,
      models: [{ id: "old-disabled", enabled: false }, { id: "claude-ready" }],
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get")
        // v1→v2 迁移没能改写的残留:entry_id 还是老 entry id,model_id 缺失。
        return Promise.resolve({
          ...MODEL_CONFIG,
          entry_id: "m_aaaa0001",
          model_id: null,
        });
      if (cmd === "model_library_list") return Promise.resolve([...PROVIDERS, legacy]);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const select = (await waitFor(() =>
      getByTestId("agent-gateway-model-select-claude-code"),
    )) as HTMLSelectElement;
    // 降级解析:legacy_entry_id 反查 provider,跳过停用模型,取该协议第一个
    // 启用覆盖模型(与 Rust resolve_binding_target 的 legacy 近似同义)。
    await waitFor(() => expect(select.value).toBe("p9:claude-ready"));
  });

  // ─── 2026-09-18(E14 前端):安装日志折叠 + 渲染上限 ───

  it("install log:默认折叠,summary 显示行数,渲染上限 200 行(E14)", async () => {
    const dispatch = captureInstallHandler();
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    await waitFor(() => expect(getByTestId("agent-install-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-install-opencode"));
    const tail = Array.from({ length: 250 }, (_, i) => `line-${i + 1}`);
    await dispatch({
      kind: "done",
      agent_id: "opencode",
      success: false,
      code: 1,
      error: "exit code: 1",
      output_tail: tail,
      warning: null,
      attempts: [],
    });
    // 折叠容器 + summary 行数;默认收起(无 open 属性)
    const details = (await waitFor(() =>
      getByTestId("agent-install-log-details-opencode"),
    )) as HTMLDetailsElement;
    expect(details.open).toBe(false);
    expect(getByTestId("agent-install-log-summary-opencode").textContent).toContain("250");
    // 渲染上限:只渲染最后 200 行 + 截断提示行
    const log = getByTestId("agent-install-log-opencode").textContent ?? "";
    expect(log).toContain("仅显示最后 200 行");
    expect(log).toContain("line-250");
    expect(log).toContain("line-51");
    expect(log).not.toContain("line-50");
  });

  it("install log:行数不超上限时无截断提示,完整渲染", async () => {
    const dispatch = captureInstallHandler();
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    await waitFor(() => expect(getByTestId("agent-install-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-install-opencode"));
    await dispatch({
      kind: "done",
      agent_id: "opencode",
      success: false,
      code: 1,
      error: "exit code: 1",
      output_tail: ["npm ERR! first", "npm ERR! last"],
      warning: null,
      attempts: [],
    });
    const log = (await waitFor(() => getByTestId("agent-install-log-opencode")))
      .textContent ?? "";
    expect(log).toContain("npm ERR! first");
    expect(log).toContain("npm ERR! last");
    expect(log).not.toContain("仅显示最后");
  });

  // ─── 2026-09-13 改名覆盖层:命令名编辑 UI ──────────────────────────

  it("命令名行:默认显示 builtin 识别名;有 extra_commands 时并列展示", async () => {
    const renamed: AgentsListResult = {
      ...FIXTURE,
      agents: FIXTURE.agents.map((a) =>
        a.id === "claude-code" ? { ...a, extra_commands: ["myclaude"] } : a,
      ),
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(renamed);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    expect(getByTestId("agent-commands-recognized-claude-code").textContent).toContain(
      "claude、myclaude",
    );
    // 无覆盖的卡片只显示 builtin 名(2026-10-13 下钻化:先回列表再进 codex 详情)
    fireEvent.click(getByTestId("settings-detail-back"));
    await waitFor(() => expect(getByTestId("agent-card-codex")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-codex"));
    expect(getByTestId("agent-commands-recognized-codex").textContent).toContain(
      "识别名:codex",
    );
  });

  it("命令名行:catalog 进程别名(aliases)并列展示且与 extra_commands 去重 (v2.4.4)", async () => {
    // 2026-09-27:识别名全集 = detect_command ∪ aliases ∪ extra_commands
    // (与 Rust effective_commands 同口径,保序去重)。场景复刻 kimi-code
    // 的 proctitle 改写:builtin `kimi` + 别名 `kimi-code`;用户若已把
    // `kimi-code` 手动加进 overrides(本 bug 的常见 workaround),只显示一次。
    const aliased: AgentsListResult = {
      ...FIXTURE,
      agents: FIXTURE.agents.map((a) =>
        a.id === "claude-code"
          ? { ...a, aliases: ["claude-proctitle"], extra_commands: ["claude-proctitle", "myclaude"] }
          : a,
      ),
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(aliased);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    const row = getByTestId("agent-commands-recognized-claude-code").textContent ?? "";
    expect(row).toContain("claude、claude-proctitle、myclaude");
    // 别名与 override 同名时只出现一次(保序去重)
    expect(row.split("claude-proctitle")).toHaveLength(2);
  });

  it("编辑命令名 → 保存调 agent_overrides_set(camelCase 顶层键)并 refresh", async () => {
    const infoSpy = vi.spyOn(toast, "info");
    const listCalls = vi.fn(() => Promise.resolve(FIXTURE));
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return listCalls();
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agent_overrides_set") return Promise.resolve(undefined);
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-commands-edit-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-commands-edit-claude-code"));
    const input = getByTestId("agent-commands-input-claude-code") as HTMLInputElement;
    // 打开时预填当前 extra_commands(本 fixture 为空)
    expect(input.value).toBe("");
    fireEvent.change(input, { target: { value: "myclaude, cl" } });
    fireEvent.click(getByTestId("agent-commands-save-claude-code"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agent_overrides_set", {
        agentId: "claude-code",
        commands: ["myclaude", "cl"],
      }),
    );
    // 保存成功后编辑器关闭 + 面板 refresh(agents_list 再拉一次)
    await waitFor(() => expect(queryByTestId("agent-commands-input-claude-code")).toBeNull());
    await waitFor(() => expect(listCalls.mock.calls.length).toBeGreaterThanOrEqual(2));
    expect(infoSpy).toHaveBeenCalled();
  });

  it("命令名保存:全角逗号(，)同样拆分(2026-09-14 复审 round-2)", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agent_overrides_set") return Promise.resolve(undefined);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-commands-edit-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-commands-edit-claude-code"));
    fireEvent.change(getByTestId("agent-commands-input-claude-code"), {
      target: { value: "myclaude\uFF0Ccl" },
    });
    fireEvent.click(getByTestId("agent-commands-save-claude-code"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agent_overrides_set", {
        agentId: "claude-code",
        commands: ["myclaude", "cl"],
      }),
    );
  });

  // 2026-10-07 review P2:行内编辑同惯例 —— Enter 保存 / Esc 取消(此前只能
  // 点按钮)。
  it("命令名编辑:Enter 保存、Esc 取消不保存", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agent_overrides_set") return Promise.resolve(undefined);
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-commands-edit-claude-code")).toBeTruthy());
    // Enter 保存
    fireEvent.click(getByTestId("agent-commands-edit-claude-code"));
    fireEvent.change(getByTestId("agent-commands-input-claude-code"), {
      target: { value: "myclaude" },
    });
    fireEvent.keyDown(getByTestId("agent-commands-input-claude-code"), { key: "Enter" });
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agent_overrides_set", {
        agentId: "claude-code",
        commands: ["myclaude"],
      }),
    );
    // Esc 取消:不重开编辑器时不发任何保存
    // 2026-10-16:Enter 保存是异步的(await invoke → setCommandsOpen(false)),
    // 等编辑按钮重新出现再点 —— 直接 getByTestId 在慢 runner 上会抢到
    // 编辑器还没关的瞬间(CI ubuntu leg 实测红过一次)。
    await waitFor(() =>
      expect(getByTestId("agent-commands-edit-claude-code")).toBeTruthy(),
    );
    fireEvent.click(getByTestId("agent-commands-edit-claude-code"));
    fireEvent.change(getByTestId("agent-commands-input-claude-code"), {
      target: { value: "discarded" },
    });
    fireEvent.keyDown(getByTestId("agent-commands-input-claude-code"), { key: "Escape" });
    await waitFor(() => expect(queryByTestId("agent-commands-input-claude-code")).toBeNull());
    expect(
      invokeMock.mock.calls.filter(
        (c) => c[0] === "agent_overrides_set" && (c[1] as { commands?: string[] }).commands?.includes("discarded"),
      ),
    ).toHaveLength(0);
  });

  it("保存校验失败(Rust Err)toast 错误且不关编辑器", async () => {
    const errSpy = vi.spyOn(toast, "error");
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agent_overrides_set") {
        // 2026-10-06 起 Rust 侧是 sentinel(overrides.rs 错误码化),
        // 面板经 localizeAgentError 映射回当前 locale 文案。
        return Promise.reject("agent_override_name_separator:a/b");
      }
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-commands-edit-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-commands-edit-claude-code"));
    fireEvent.change(getByTestId("agent-commands-input-claude-code"), {
      target: { value: "a/b" },
    });
    fireEvent.click(getByTestId("agent-commands-save-claude-code"));
    await waitFor(() => expect(errSpy).toHaveBeenCalled());
    expect(String(errSpy.mock.calls.at(-1)![0])).toContain("路径分隔符");
    // 失败时编辑器保持打开,用户可改正后重试
    expect(getByTestId("agent-commands-input-claude-code")).toBeTruthy();
  });

  it("保存后 installed 由 true 翻成 false → toast 警告(detect 不到不阻止保存)", async () => {
    const warnSpy = vi.spyOn(toast, "warning");
    let listCount = 0;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") {
        listCount += 1;
        // 第二次(refresh)起:改名后 builtin + override 都没探测到
        if (listCount >= 2) {
          return Promise.resolve({
            ...FIXTURE,
            agents: FIXTURE.agents.map((a) =>
              a.id === "claude-code"
                ? { ...a, installed: false, version: null, extra_commands: ["ghost"] }
                : a,
            ),
          });
        }
        return Promise.resolve(FIXTURE);
      }
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agent_overrides_set") return Promise.resolve(undefined);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-commands-edit-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-commands-edit-claude-code"));
    fireEvent.change(getByTestId("agent-commands-input-claude-code"), {
      target: { value: "ghost" },
    });
    fireEvent.click(getByTestId("agent-commands-save-claude-code"));
    await waitFor(() => expect(warnSpy).toHaveBeenCalledTimes(1));
    expect(String(warnSpy.mock.calls[0]![0])).toContain("未检测到");
  });

  it("清空输入保存 = 删除覆盖(传空数组)", async () => {
    const renamed: AgentsListResult = {
      ...FIXTURE,
      agents: FIXTURE.agents.map((a) =>
        a.id === "claude-code" ? { ...a, extra_commands: ["myclaude"] } : a,
      ),
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(renamed);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agent_overrides_set") return Promise.resolve(undefined);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-commands-edit-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-commands-edit-claude-code"));
    const input = getByTestId("agent-commands-input-claude-code") as HTMLInputElement;
    // 打开时预填现有自定义名
    expect(input.value).toBe("myclaude");
    fireEvent.change(input, { target: { value: "  " } });
    fireEvent.click(getByTestId("agent-commands-save-claude-code"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agent_overrides_set", {
        agentId: "claude-code",
        commands: [],
      }),
    );
  });

  it("命令名编辑的取消按钮关闭编辑态(Esc 之外的第二条退出路径)", async () => {
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-commands-edit-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-commands-edit-claude-code"));
    expect(getByTestId("agent-commands-input-claude-code")).toBeTruthy();
    fireEvent.click(getByTestId("agent-commands-cancel-claude-code"));
    expect(queryByTestId("agent-commands-input-claude-code")).toBeNull();
    // 取消不写覆盖表
    expect(
      invokeMock.mock.calls.some(([cmd]) => cmd === "agent_overrides_set"),
    ).toBe(false);
  });

  // ─── 2026-10-07 覆盖率补盲:invoke 本身 reject 的 catch 路径(此前只测
  // 了 Done(success:false) 事件路径,catch 块零覆盖)—— P1 改的 toast
  // 显示名 + localizeAgentError 正住在这些 catch 里。 ───

  it("install invoke rejects → failed status block + installFailed toast with display name", async () => {
    const errorSpy = vi.spyOn(toast, "error");
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_install") return Promise.reject(new Error("npm boom"));
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    await waitFor(() => expect(getByTestId("agent-install-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-install-opencode"));
    await waitFor(() =>
      expect(getByTestId("agent-install-status-opencode").textContent).toContain("npm boom"),
    );
    await waitFor(() =>
      expect(errorSpy.mock.calls.some(([m]) => String(m).includes("OpenCode"))).toBe(true),
    );
    errorSpy.mockRestore();
  });

  it("update invoke rejects → failed status block + updateFailed toast with display name", async () => {
    const errorSpy = vi.spyOn(toast, "error");
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_update") return Promise.reject(new Error("network down"));
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-update-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-update-claude-code"));
    await waitFor(() =>
      expect(getByTestId("agent-install-status-claude-code").textContent).toContain(
        "network down",
      ),
    );
    await waitFor(() =>
      expect(errorSpy.mock.calls.some(([m]) => String(m).includes("Claude Code"))).toBe(true),
    );
    errorSpy.mockRestore();
  });

  it("uninstall invoke rejects after confirm → failed status block + uninstallFailed toast", async () => {
    const errorSpy = vi.spyOn(toast, "error");
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_uninstall") return Promise.reject(new Error("permission denied"));
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-uninstall-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-uninstall-claude-code"));
    await waitFor(() => expect(getCurrentConfirm()).toBeTruthy());
    await act(async () => resolveConfirm(true));
    await waitFor(() =>
      expect(getByTestId("agent-install-status-claude-code").textContent).toContain(
        "permission denied",
      ),
    );
    await waitFor(() =>
      expect(errorSpy.mock.calls.some(([m]) => String(m).includes("Claude Code"))).toBe(true),
    );
    errorSpy.mockRestore();
  });

  it("agents_list rejects on open → loadFailed hint with the error text", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.reject(new Error("list boom"));
      return Promise.resolve(undefined);
    });
    const { container, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(container.textContent).toContain("list boom"));
    // 加载提示让位给错误提示
    expect(queryByTestId("agents-loading")).toBeNull();
  });

  it("refresh button re-invokes agents_list and uses ghost-btn inline styling", async () => {
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    const refreshBtn = getByTestId("agents-refresh");
    expect(refreshBtn).toHaveAttribute("type", "button");
    expect(refreshBtn).toHaveClass("ghost-btn");
    expect(refreshBtn.closest(".settings-inline-actions")).not.toBeNull();
    const before = invokeMock.mock.calls.filter(([cmd]) => cmd === "agents_list").length;
    fireEvent.click(refreshBtn);
    await waitFor(() =>
      expect(
        invokeMock.mock.calls.filter(([cmd]) => cmd === "agents_list").length,
      ).toBeGreaterThan(before),
    );
  });

  it("agents_list warnings are forwarded to app_log as warn entries", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list")
        return Promise.resolve({ ...FIXTURE, warnings: ["detect slow"] });
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    await waitFor(() =>
      expect(
        invokeMock.mock.calls.some(
          ([cmd, args]) =>
            cmd === "app_log_append" && JSON.stringify(args).includes("detect slow"),
        ),
      ).toBe(true),
    );
  });

  it("install_runtime invoke rejects → failed status block + installFailed toast", async () => {
    const errorSpy = vi.spyOn(toast, "error");
    const diverged: AgentsListResult = {
      agents: [
        {
          ...FIXTURE.agents[0]!,
          runtime_visible: false,
          launch_readiness: "not_on_runtime_path",
          repair_available: true,
        },
      ],
      warnings: [],
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(diverged);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_install_runtime") return Promise.reject(new Error("repair boom"));
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("agent-install-runtime-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-install-runtime-claude-code"));
    await waitFor(() =>
      expect(getByTestId("agent-install-status-claude-code").textContent).toContain(
        "repair boom",
      ),
    );
    await waitFor(() =>
      expect(errorSpy.mock.calls.some(([m]) => String(m).includes("Claude Code"))).toBe(true),
    );
    errorSpy.mockRestore();
  });

  // ─── 2026-10-13 下钻重构(阶段 2):列表 ↔ 详情导航边界(spec §4 钉死)───

  it("安装中返回列表:任务不中断,行内显示进行中;完成后状态翻转", async () => {
    const dispatch = captureInstallHandler();
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-opencode"));
    await waitFor(() => expect(getByTestId("agent-install-opencode")).toBeTruthy());
    fireEvent.click(getByTestId("agent-install-opencode"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_install", { agentId: "opencode" }),
    );
    // 任务状态在模块级 agentTaskState:返回列表不中断,行内显示进行中
    fireEvent.click(getByTestId("settings-detail-back"));
    await waitFor(() => expect(getByTestId("agent-installing-opencode")).toBeTruthy());
    expect(getByTestId("agent-row-status-opencode").className).toContain("status-dot--warn");
    // 完成:行内 installing 消失,状态点从 warn 翻回
    await dispatch({ kind: "done", agent_id: "opencode", success: true, code: 0, error: null, output_tail: [], warning: null, attempts: [] });
    await waitFor(() => expect(queryByTestId("agent-installing-opencode")).toBeNull());
    expect(getByTestId("agent-row-status-opencode").className).not.toContain("status-dot--warn");
  });

  it("详情页返回无确认闸(立即生效语义)", async () => {
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => expect(getByTestId("settings-detail-back")).toBeTruthy());
    fireEvent.click(getByTestId("settings-detail-back"));
    // 直接回列表,全程无确认对话框
    await waitFor(() => expect(getByTestId("agents-refresh")).toBeTruthy());
    expect(queryByTestId("settings-detail-back")).toBeNull();
    expect(getCurrentConfirm()).toBeNull();
  });

  // ─── 2026-10-14 Agent Tune(优化配置)行为覆盖(2026-10-15 review F3)───
  // mock 模式与 providers 用例一致:agents_tune_* 三命令按命令名分发;
  // apply / unapply 回传新 TuneStatus 原地刷新(前端不再发 get)。
  const TUNE_STATUS_APPLIED = {
    ...TUNE_STATUS_NONE,
    overall: "applied",
    items: TUNE_STATUS_NONE.items.map((it) => ({ ...it, status: "applied" })),
  };

  it("tune: apply 后条目状态翻转(overall 徽标 + 清单图标),不再补发 get", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_tune_get") return Promise.resolve(TUNE_STATUS_NONE);
      if (cmd === "agents_tune_apply") return Promise.resolve(TUNE_STATUS_APPLIED);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    // 初始:未配置 + 条目 missing(○)
    await waitFor(() =>
      expect(getByTestId("agent-tune-overall-claude-code").textContent).toContain("未配置"),
    );
    expect(
      getByTestId("agent-tune-item-claude-code-statusline").textContent,
    ).toContain("○");

    fireEvent.click(getByTestId("config-optimize-panel-apply-claude-code"));
    await waitFor(() =>
      expect(getByTestId("agent-tune-overall-claude-code").textContent).toContain("已配置"),
    );
    expect(
      getByTestId("agent-tune-item-claude-code-statusline").textContent,
    ).toContain("✓");
    expect(getByTestId("agent-tune-item-claude-code-hooks").textContent).toContain("✓");
    expect(getByTestId("agent-tune-item-claude-code-autocompact").textContent).toContain("✓");
    expect(invokeMock).toHaveBeenCalledWith("agents_tune_apply", {
      agentId: "claude-code",
    });
    // apply 回传新状态原地刷新,全程只有 mount 的一次 get。
    expect(
      invokeMock.mock.calls.filter(([c]) => c === "agents_tune_get"),
    ).toHaveLength(1);
  });

  it("tune: revert 走确认流 —— 取消不调 unapply,确认后调并翻转状态", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_tune_get") return Promise.resolve(TUNE_STATUS_APPLIED);
      if (cmd === "agents_tune_unapply") return Promise.resolve(TUNE_STATUS_NONE);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() =>
      expect(getByTestId("agent-tune-overall-claude-code").textContent).toContain("已配置"),
    );

    // 取消:确认框出现,但 agents_tune_unapply 不得调用,状态保持 applied。
    fireEvent.click(getByTestId("agent-tune-revert-claude-code"));
    await waitFor(() => expect(getCurrentConfirm()).toBeTruthy());
    act(() => resolveConfirm(false));
    await waitFor(() => expect(getCurrentConfirm()).toBeNull());
    expect(invokeMock.mock.calls.some(([c]) => c === "agents_tune_unapply")).toBe(false);
    expect(getByTestId("agent-tune-overall-claude-code").textContent).toContain("已配置");

    // 确认:调 agents_tune_unapply,回传状态原地翻转为「未配置」。
    fireEvent.click(getByTestId("agent-tune-revert-claude-code"));
    await waitFor(() => expect(getCurrentConfirm()).toBeTruthy());
    await act(async () => resolveConfirm(true));
    await waitFor(() =>
      expect(getByTestId("agent-tune-overall-claude-code").textContent).toContain("未配置"),
    );
    expect(invokeMock).toHaveBeenCalledWith("agents_tune_unapply", {
      agentId: "claude-code",
    });
    expect(
      invokeMock.mock.calls.filter(([c]) => c === "agents_tune_unapply"),
    ).toHaveLength(1);
  });

  // ─── 2026-10-19 全量模型目录 Task 15:网关卡目录区 + only-bound 开关 +
  //     Codex 全局接管开关 ─────────────────────────────────────────────
  // 数据源:model_library_list(库全量)+ gateway_get_status.catalog(路由
  // 真相/凭据/适配)+ model_library_overview.bindings(绑定 provider 排序、
  // only_bound_model / global_takeover 开关态)。

  /** 17 字段目录行(GatewayCatalogRowWire 形状)。 */
  const catalogRow = (over: Record<string, unknown> = {}) => ({
    provider_id: "p1",
    model_id: "m1",
    provider_name: "DeepSeek",
    display_name: "DeepSeek (m1)",
    alias: "kaya/deepseek",
    anthropic: true,
    openai: true,
    openai_chat: true,
    openai_responses: true,
    enabled: true,
    credential_ready: true,
    context_window: null,
    max_output_tokens: null,
    vision: false,
    thinking: false,
    source: "auto",
    adapter: null,
    ...over,
  });

  /** overview fixture:claude-code 绑定 p1(可覆盖 only_bound_model 等)。 */
  const overviewOf = (
    bindings: Record<string, Record<string, unknown>>,
  ) => ({
    bindings,
    key_present: { p1: true },
  });
  const CLAUDE_BINDING = {
    provider_id: "p1",
    model_id: "m1",
    via_gateway: true,
    only_bound_model: false,
    global_takeover: false,
  };

  const CATALOG_PROVIDERS: ModelProvider[] = [
    {
      id: "p1",
      name: "DeepSeek",
      chat: null,
      anthropic: { base_url: "https://api.deepseek.com/anthropic" },
      openai: { base_url: "https://api.deepseek.com/v1", wire: "both" },
      models: [{ id: "m1" }],
    },
  ];

  it("网关目录按 provider 分组并显示别名与适配徽标", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get")
        return Promise.resolve({ ...MODEL_CONFIG, via_gateway: true, form: "gateway" });
      if (cmd === "model_library_list") return Promise.resolve(CATALOG_PROVIDERS);
      if (cmd === "model_library_overview")
        return Promise.resolve(overviewOf({ "claude-code": CLAUDE_BINDING }));
      if (cmd === "gateway_get_status")
        return Promise.resolve({
          ...GATEWAY_RUNNING,
          catalog: [
            catalogRow(),
            catalogRow({
              provider_id: "p2",
              model_id: "m2",
              provider_name: "Kimi",
              display_name: "Kimi (m2)",
              alias: "kaya/kimi",
              adapter: "responses_to_chat",
            }),
          ],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId, getByText } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const section = await waitFor(() =>
      getByTestId("agent-gateway-catalog-claude-code"),
    );
    // 按 provider 分组:DeepSeek (m1) 行与别名
    expect(getByText("DeepSeek (m1)")).toBeTruthy();
    expect(getByText("kaya/deepseek")).toBeTruthy();
    // Claude 的入站切片是原生 Anthropic，不显示同一行的 Codex 适配徽标。
    expect(section.textContent).toContain("原生协议");
    expect(section.textContent).not.toContain("Responses→Chat");
    // 头部统计:1 个供应商(库侧)· 2 行可用
    expect(section.textContent).toContain("1 个供应商");
    expect(section.textContent).toContain("2 个可用模型");
  });

  it("网关目录显示当前 Agent 的实际适配及原生子路径限制", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get")
        return Promise.resolve({ ...MODEL_CONFIG, via_gateway: true, form: "gateway" });
      if (cmd === "model_library_list") return Promise.resolve(CATALOG_PROVIDERS);
      if (cmd === "model_library_overview")
        return Promise.resolve(overviewOf({ "claude-code": CLAUDE_BINDING }));
      if (cmd === "gateway_get_status")
        return Promise.resolve({
          ...GATEWAY_RUNNING,
          catalog: [catalogRow({
            adapter: "anthropic_to_responses",
            anthropic_count_tokens_passthrough: false,
          })],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    const section = await waitFor(() =>
      getByTestId("agent-gateway-catalog-claude-code"),
    );
    expect(section.textContent).toContain("Anthropic→Responses");
    expect(section.textContent).toContain("网关不支持 count_tokens");
    expect(section.textContent).not.toContain("网关不支持 /compact");
  });

  it("网关目录:thinking=true 的行渲染「思考」徽标(2026-10-22)", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get")
        return Promise.resolve({ ...MODEL_CONFIG, via_gateway: true, form: "gateway" });
      if (cmd === "model_library_list") return Promise.resolve(CATALOG_PROVIDERS);
      if (cmd === "model_library_overview")
        return Promise.resolve(overviewOf({ "claude-code": CLAUDE_BINDING }));
      if (cmd === "gateway_get_status")
        return Promise.resolve({
          ...GATEWAY_RUNNING,
          catalog: [catalogRow({ thinking: true })],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    const section = await waitFor(() =>
      getByTestId("agent-gateway-catalog-claude-code"),
    );
    expect(section.textContent).toContain("思考");
  });

  it("网关目录:thinking=false 的行不渲染「思考」徽标", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get")
        return Promise.resolve({ ...MODEL_CONFIG, via_gateway: true, form: "gateway" });
      if (cmd === "model_library_list") return Promise.resolve(CATALOG_PROVIDERS);
      if (cmd === "model_library_overview")
        return Promise.resolve(overviewOf({ "claude-code": CLAUDE_BINDING }));
      if (cmd === "gateway_get_status")
        return Promise.resolve({
          ...GATEWAY_RUNNING,
          catalog: [catalogRow()],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    const section = await waitFor(() =>
      getByTestId("agent-gateway-catalog-claude-code"),
    );
    expect(section.textContent).not.toContain("思考");
  });

  it("网关目录:缺少凭据的行灰显并标注原因;非 kaya 行提示不会经网关", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get")
        return Promise.resolve({ ...MODEL_CONFIG, via_gateway: true, form: "gateway" });
      if (cmd === "model_library_list") return Promise.resolve(CATALOG_PROVIDERS);
      if (cmd === "model_library_overview")
        return Promise.resolve(overviewOf({ "claude-code": CLAUDE_BINDING }));
      if (cmd === "gateway_get_status")
        return Promise.resolve({
          ...GATEWAY_RUNNING,
          catalog: [
            catalogRow({ credential_ready: false }),
            catalogRow({
              provider_id: "p_ghost",
              model_id: "g1",
              provider_name: "Ghost",
              display_name: "Ghost (g1)",
              alias: "kaya/ghost",
            }),
          ],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const offRow = await waitFor(() =>
      getByTestId("agent-gateway-catalog-row-claude-code-p1:m1"),
    );
    expect(offRow.className).toContain("agent-catalog-row--off");
    expect(offRow.textContent).toContain("缺少凭据");
    const ghostRow = getByTestId("agent-gateway-catalog-row-claude-code-p_ghost:g1");
    expect(ghostRow.textContent).toContain("不会经网关");
    // 统计:1 可用(p_ghost 在库外,凭据状态由状态行背书计可用)/ 1 不可用。
    expect(getByTestId("agent-gateway-catalog-claude-code").textContent).toContain(
      "1 个可用模型",
    );
    expect(getByTestId("agent-gateway-catalog-claude-code").textContent).toContain(
      "1 个不可用",
    );
  });

  it("网关未启用时目录区仍展示并标注「网关未启用」", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(CATALOG_PROVIDERS);
      if (cmd === "model_library_overview")
        return Promise.resolve(overviewOf({ "claude-code": CLAUDE_BINDING }));
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_STOPPED);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    const section = await waitFor(() =>
      getByTestId("agent-gateway-catalog-claude-code"),
    );
    expect(section.textContent).toContain("网关未启用");
    // 库行照常列出(凭据就绪状态未知,不按「缺少凭据」灰显)。
    expect(getByTestId("agent-gateway-catalog-row-claude-code-p1:m1").className).not.toContain(
      "agent-catalog-row--off",
    );
  });

  it("only-bound 开关:点击调 agents_model_set_scope(camelCase 顶层参数),刷新后勾选", async () => {
    let scope = false;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get")
        return Promise.resolve({ ...MODEL_CONFIG, via_gateway: true, form: "gateway" });
      if (cmd === "model_library_list") return Promise.resolve(CATALOG_PROVIDERS);
      if (cmd === "model_library_overview")
        return Promise.resolve(
          overviewOf({ "claude-code": { ...CLAUDE_BINDING, only_bound_model: scope } }),
        );
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_set_scope") {
        scope = true;
        return Promise.resolve(CATALOG_PROVIDERS);
      }
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));

    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-scope-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.checked).toBe(false));
    fireEvent.click(toggle);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_model_set_scope", {
        agentId: "claude-code",
        onlyBoundModel: true,
      }),
    );
    // 命令成功后重读 overview → 开勾选上。
    await waitFor(() => expect(toggle.checked).toBe(true));
  });

  it("only-bound 开关:overview 未载入 / 无绑定时不渲染或置灰", async () => {
    // overview 命令失败(返回 undefined):开关不渲染,目录区不受影响。
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(CATALOG_PROVIDERS);
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => getByTestId("agent-gateway-catalog-claude-code"));
    expect(queryByTestId("agent-gateway-scope-claude-code")).toBeNull();
  });

  it("only-bound 初始态来自 overview.only_bound_model(= true 时勾选中)", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get")
        return Promise.resolve({ ...MODEL_CONFIG, via_gateway: true, form: "gateway" });
      if (cmd === "model_library_list") return Promise.resolve(CATALOG_PROVIDERS);
      if (cmd === "model_library_overview")
        return Promise.resolve(
          overviewOf({ "claude-code": { ...CLAUDE_BINDING, only_bound_model: true } }),
        );
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-scope-claude-code"),
    )) as HTMLInputElement;
    await waitFor(() => expect(toggle.checked).toBe(true));
  });

  it("Codex 详情页渲染全局接管开关,文案包含「影响所有 codex 会话，含 ChatGPT 桌面版」", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get")
        return Promise.resolve({ ...MODEL_CONFIG, via_gateway: true, form: "gateway" });
      if (cmd === "model_library_list") return Promise.resolve(CATALOG_PROVIDERS);
      if (cmd === "model_library_overview")
        return Promise.resolve(
          overviewOf({
            "claude-code": CLAUDE_BINDING,
            codex: { ...CLAUDE_BINDING, provider_id: "p1", model_id: "m1" },
          }),
        );
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-codex")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-codex"));
    const toggle = (await waitFor(() =>
      getByTestId("agent-gateway-takeover-codex"),
    )) as HTMLInputElement;
    expect(toggle.checked).toBe(false);
    expect(
      getByTestId("agent-gateway-card-codex").textContent,
    ).toContain("影响所有 codex 会话，含 ChatGPT 桌面版");
    // 非 codex agent 不渲染全局接管开关。
    fireEvent.click(getByTestId("settings-detail-back"));
    await waitFor(() => expect(getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-claude-code"));
    await waitFor(() => getByTestId("agent-gateway-card-claude-code"));
    expect(queryByTestId("agent-gateway-takeover-claude-code")).toBeNull();
  });

  it("Codex 全局接管:开启前二次确认(确认文案含 mandated copy),确认后调命令;取消不调", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get")
        return Promise.resolve({ ...MODEL_CONFIG, via_gateway: true, form: "gateway" });
      if (cmd === "model_library_list") return Promise.resolve(CATALOG_PROVIDERS);
      if (cmd === "model_library_overview")
        return Promise.resolve(
          overviewOf({
            codex: { ...CLAUDE_BINDING, provider_id: "p1", model_id: "m1" },
          }),
        );
      if (cmd === "gateway_get_status") return Promise.resolve(GATEWAY_RUNNING);
      if (cmd === "agents_model_set_global_takeover")
        return Promise.resolve({
          status: { ...MODEL_CONFIG, via_gateway: true, form: "gateway" },
          warnings: [],
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render(
      <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />,
    );
    await waitFor(() => expect(getByTestId("agent-card-codex")).toBeTruthy());
    fireEvent.click(getByTestId("agent-card-codex"));
    const toggle = await waitFor(() => getByTestId("agent-gateway-takeover-codex"));

    // 取消:不调用命令。
    fireEvent.click(toggle);
    await waitFor(() => expect(getCurrentConfirm()).toBeTruthy());
    expect(getCurrentConfirm()?.message).toContain(
      "影响所有 codex 会话，含 ChatGPT 桌面版",
    );
    act(() => resolveConfirm(false));
    await waitFor(() => expect(getCurrentConfirm()).toBeNull());
    expect(
      invokeMock.mock.calls.some(([c]) => c === "agents_model_set_global_takeover"),
    ).toBe(false);

    // 确认:调用 agents_model_set_global_takeover(camelCase 顶层参数)。
    fireEvent.click(toggle);
    await waitFor(() => expect(getCurrentConfirm()).toBeTruthy());
    await act(async () => resolveConfirm(true));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_model_set_global_takeover", {
        agentId: "codex",
        enabled: true,
      }),
    );
  });
});

describe("SettingsAgents — 配置优化 inline 流程(2026-10-22 设置页入口)", () => {
  function seedInlineProposal(agentId: string, origin?: "settings") {
    useStore.getState().pushMessage({
      role: "assistant",
      content: "",
      ...(origin === "settings" ? { hiddenInChat: true } : {}),
      configOptimizeProposal: {
        proposalId: "p_inline_1",
        conversationId: "conv_inline",
        agentId,
        path: "/home/u/.claude/settings.json",
        status: "pending",
        ...(origin === "settings" ? { origin: "settings" as const } : {}),
        items: [
          {
            keyPath: "model",
            current: "sonnet",
            proposed: "opus",
            grade: "doc",
            reason: "官方推荐",
            sourceKind: "doc",
            sourceRef: "docs/agents/claude-code/config.md",
            group: "actionable",
            rejectReason: null,
          },
        ],
      },
    });
  }

  async function openClaudeDetail(view: ReturnType<typeof render>) {
    await waitFor(() => expect(view.getByTestId("agent-card-claude-code")).toBeTruthy());
    fireEvent.click(view.getByTestId("agent-card-claude-code"));
    await waitFor(() =>
      expect(view.getByTestId("agent-config-optimize-claude-code")).toBeTruthy(),
    );
  }

  it("analyzing 相位:卡内显示分析中提示,按钮禁用", async () => {
    useStore.setState({
      configOptimizeInline: { "claude-code": { phase: "analyzing", at: Date.now() } },
    });
    const view = render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    await openClaudeDetail(view);
    expect(view.getByTestId("agent-config-optimize-analyzing-claude-code")).toBeTruthy();
    const btn = view.getByTestId("agent-config-optimize-analyze-claude-code");
    expect((btn as HTMLButtonElement).disabled).toBe(true);
  });

  it("origin=settings 的提案消息在卡内渲染建议卡;聊天入口(origin 缺省)不渲染", async () => {
    useStore.setState({ messages: [], configOptimizeInline: {} });
    seedInlineProposal("claude-code", "settings");
    seedInlineProposal("kimi-code"); // 聊天入口的提案不属于任何卡
    const view = render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    await openClaudeDetail(view);
    const wrap = view.getByTestId("agent-config-optimize-card-claude-code");
    expect(
      wrap.querySelector("[data-testid='config-optimize-panel-card-claude-code']"),
    ).toBeTruthy();
    expect(wrap.textContent).toContain("model");
  });

  it("no_suggestions / failed 相位:卡内显示对应提示", async () => {
    useStore.setState({
      messages: [],
      configOptimizeInline: {
        "claude-code": { phase: "no_suggestions", at: Date.now() },
      },
    });
    const view = render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    await openClaudeDetail(view);
    expect(
      view.getByTestId("agent-config-optimize-no-suggestions-claude-code"),
    ).toBeTruthy();
    act(() =>
      useStore
        .getState()
        .setConfigOptimizeInline("claude-code", { phase: "failed", at: Date.now() }),
    );
    await waitFor(() =>
      expect(
        view.getByTestId("agent-config-optimize-failed-claude-code"),
      ).toBeTruthy(),
    );
  });

  it("新会话 no_suggestions 不展示上一会话的 inline 卡片", async () => {
    useStore.setState({ messages: [] });
    seedInlineProposal("claude-code", "settings");
    useStore.setState({
      configOptimizeInline: {
        "claude-code": {
          phase: "no_suggestions",
          at: Date.now(),
          conversationId: "conv_new",
          attemptId: "attempt_new",
        },
      },
    });
    const view = render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    await openClaudeDetail(view);

    expect(
      view.getByTestId("agent-config-optimize-no-suggestions-claude-code"),
    ).toBeTruthy();
    expect(
      view.queryByTestId("config-optimize-panel-card-claude-code"),
    ).toBeNull();
  });

  // 2026-10-24 review R6:提案到达后相位条目**保留**(只清 phase,不净条目)
  // —— 条目里的 conversationId 是会话过滤的依据;条目被整条删掉后过滤
  // 退化成「不过滤」,跨会话时会显示上一会话的卡。
  it("R6:提案到达后 → 跨会话的 inline 卡片不串台(只显示本会话那张)", async () => {
    useStore.setState({ messages: [] });
    seedInlineProposal("claude-code", "settings");
    // 另一会话的 inline 提案(更晚 → 倒扫先命中它)。
    useStore.getState().pushMessage({
      role: "assistant",
      content: "",
      hiddenInChat: true,
      configOptimizeProposal: {
        proposalId: "p_other_conv",
        conversationId: "conv_other",
        agentId: "claude-code",
        path: "/home/u/.claude/other.json",
        status: "pending",
        origin: "settings",
        items: [
          {
            keyPath: "model",
            current: "sonnet",
            proposed: "opus",
            grade: "doc",
            reason: "官方推荐",
            sourceKind: "doc",
            sourceRef: "docs/agents/claude-code/config.md",
            group: "actionable",
            rejectReason: null,
          },
        ],
      },
    });
    // 提案到达后的相位条目:phase 已清(null),会话 id 仍在。
    useStore.setState({
      configOptimizeInline: {
        "claude-code": {
          phase: null,
          at: Date.now(),
          conversationId: "conv_inline",
          attemptId: "attempt_inline",
        },
      },
    });
    const view = render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    await openClaudeDetail(view);

    const card = view.getByTestId("config-optimize-panel-card-claude-code");
    // 渲染的是**本会话**(conv_inline)那张卡,不是别的会话的。
    expect(card.textContent).toContain("/home/u/.claude/settings.json");
    expect(card.textContent).not.toContain("/home/u/.claude/other.json");
  });

  // 2026-10-22 统一清单:内置推荐(tune)与 AI 建议合并成一张卡,底部
  // 一个「应用所选」两路下发 —— AI 项走 grant → apply 授权链,内置项走
  // agents_tune_apply 整体应用;两路命令都必须到达,状态各自原地翻转。
  it("统一清单:AI 建议与内置推荐同卡渲染,「应用所选」两路下发", async () => {
    useStore.setState({ messages: [], configOptimizeInline: {} });
    const TUNE_APPLIED = {
      ...TUNE_STATUS_NONE,
      overall: "applied",
      items: TUNE_STATUS_NONE.items.map((it) => ({ ...it, status: "applied" })),
    };
    const REPORT = {
      proposal_id: "p_inline_1",
      agent_id: "claude-code",
      path: "/home/u/.claude/settings.json",
      outcomes: [
        { key_path: "model", expected: "opus", actual: "opus", verdict: "verified" },
      ],
      verified: true,
      rolled_back: false,
      backup_path: "/home/u/.claude/settings.json.bak",
      backup_hash: "h",
      awaiting_confirmation: [],
      undo_available: true,
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_tune_get") return Promise.resolve(TUNE_STATUS_NONE);
      if (cmd === "agents_tune_apply") return Promise.resolve(TUNE_APPLIED);
      if (cmd === "agent_config_optimize_grant") return Promise.resolve(undefined);
      if (cmd === "agent_config_apply_proposal") return Promise.resolve(REPORT);
      return Promise.resolve(undefined);
    });
    seedInlineProposal("claude-code", "settings");
    const view = render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    await openClaudeDetail(view);
    // 一张卡:内置推荐组(未配置 + 组级勾选默认勾上)+ AI 建议组(逐条勾选)。
    const panel = view.getByTestId("config-optimize-panel-claude-code");
    await waitFor(() =>
      expect(
        panel.querySelector("[data-testid='agent-tune-overall-claude-code']")
          ?.textContent,
      ).toContain("未配置"),
    );
    const builtinCheck = await view.findByTestId(
      "agent-tune-builtin-check-claude-code",
    ) as HTMLInputElement;
    expect(builtinCheck.checked).toBe(true);
    const aiCheck = panel.querySelector(
      "[data-testid='config-optimize-panel-check-model-claude-code']",
    ) as HTMLInputElement;
    expect(aiCheck).toBeTruthy();
    fireEvent.click(aiCheck);

    fireEvent.click(view.getByTestId("config-optimize-panel-apply-claude-code"));
    // AI 路:一次性授权(结构体双层包裹)→ apply(扁平 snake_case)。
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agent_config_apply_proposal", {
        proposal_id: "p_inline_1",
      }),
    );
    expect(invokeMock).toHaveBeenCalledWith("agent_config_optimize_grant", {
      args: { proposal_id: "p_inline_1", keys: ["model"] },
    });
    // 内置路:整体 apply,回传状态原地翻「已配置」。
    expect(invokeMock).toHaveBeenCalledWith("agents_tune_apply", {
      agentId: "claude-code",
    });
    await waitFor(() =>
      expect(
        view.getByTestId("agent-tune-overall-claude-code").textContent,
      ).toContain("已配置"),
    );
    // AI 提案翻 applied → 报告卡出现(撤销出口在报告卡上)。
    await waitFor(() =>
      expect(view.getByTestId("config-optimize-panel-report-claude-code")).toBeTruthy(),
    );
  });

  it("统一清单:内置推荐应用后经严格模型同步统一更新 Agent 配置", async () => {
    useStore.setState({ messages: [], configOptimizeInline: {} });
    let resolveTuneGet!: (value: typeof TUNE_STATUS_NONE) => void;
    const tuneGet = new Promise<typeof TUNE_STATUS_NONE>((resolve) => {
      resolveTuneGet = resolve;
    });
    const TUNE_APPLIED = {
      ...TUNE_STATUS_NONE,
      overall: "applied",
      items: TUNE_STATUS_NONE.items.map((it) => ({ ...it, status: "applied" })),
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "model_library_sync") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_tune_get") return tuneGet;
      if (cmd === "agents_tune_apply") return Promise.resolve(TUNE_APPLIED);
      return Promise.resolve(undefined);
    });
    const view = render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    await openClaudeDetail(view);
    invokeMock.mockClear();
    expect(view.queryByTestId("config-optimize-panel-apply-claude-code")).toBeNull();
    await act(async () => resolveTuneGet(TUNE_STATUS_NONE));
    fireEvent.click(await view.findByTestId("config-optimize-panel-apply-claude-code"));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("model_library_sync", {
        agent_id: "claude-code",
      }),
    );
    const tuneOrder = invokeMock.mock.calls.findIndex(
      ([cmd]) => cmd === "agents_tune_apply",
    );
    const syncOrder = invokeMock.mock.calls.findIndex(
      ([cmd]) => cmd === "model_library_sync",
    );
    expect(tuneOrder).toBeGreaterThanOrEqual(0);
    expect(syncOrder).toBeGreaterThan(tuneOrder);
  });

  it("统一清单:内置推荐已配置时,应用 AI 建议前仍统一同步模型配置", async () => {
    useStore.setState({ messages: [], configOptimizeInline: {} });
    const TUNE_APPLIED = {
      ...TUNE_STATUS_NONE,
      overall: "applied",
      items: TUNE_STATUS_NONE.items.map((it) => ({ ...it, status: "applied" })),
    };
    const REPORT = {
      proposal_id: "p_inline_1",
      agent_id: "claude-code",
      path: "/home/u/.claude/settings.json",
      outcomes: [],
      verified: true,
      rolled_back: false,
      backup_path: "/home/u/.claude/settings.json.bak",
      backup_hash: "h",
      awaiting_confirmation: [],
      undo_available: true,
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "model_library_sync") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_tune_get") return Promise.resolve(TUNE_APPLIED);
      if (cmd === "agent_config_optimize_grant") return Promise.resolve(undefined);
      if (cmd === "agent_config_apply_proposal") return Promise.resolve(REPORT);
      return Promise.resolve(undefined);
    });
    seedInlineProposal("claude-code", "settings");
    const view = render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    await openClaudeDetail(view);
    invokeMock.mockClear();

    fireEvent.click(await view.findByTestId("config-optimize-panel-check-model-claude-code"));
    fireEvent.click(await view.findByTestId("config-optimize-panel-apply-claude-code"));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("model_library_sync", {
        agent_id: "claude-code",
      }),
    );
    const syncOrder = invokeMock.mock.calls.findIndex(
      ([cmd]) => cmd === "model_library_sync",
    );
    const aiOrder = invokeMock.mock.calls.findIndex(
      ([cmd]) => cmd === "agent_config_optimize_grant",
    );
    expect(syncOrder).toBeGreaterThanOrEqual(0);
    expect(aiOrder).toBeGreaterThan(syncOrder);
    expect(invokeMock).not.toHaveBeenCalledWith("agents_tune_apply", {
      agentId: "claude-code",
    });
  });

  it("统一清单:模型同步失败不得误报内置优化成功", async () => {
    useStore.setState({ messages: [], configOptimizeInline: {} });
    const TUNE_APPLIED = {
      ...TUNE_STATUS_NONE,
      overall: "applied",
      items: TUNE_STATUS_NONE.items.map((it) => ({ ...it, status: "applied" })),
    };
    let syncCalls = 0;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "model_library_sync") {
        syncCalls += 1;
        return Promise.reject(new Error("model_sync_failed"));
      }
      if (cmd === "agents_tune_get") return Promise.resolve(TUNE_STATUS_NONE);
      if (cmd === "agents_tune_apply") return Promise.resolve(TUNE_APPLIED);
      return Promise.resolve(undefined);
    });
    const view = render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    await openClaudeDetail(view);

    fireEvent.click(await view.findByTestId("config-optimize-panel-apply-claude-code"));

    await waitFor(() =>
      expect(
        view.getByTestId("config-optimize-panel-sync-failed-claude-code"),
      ).toBeTruthy(),
    );
    expect(
      view.queryByTestId("config-optimize-panel-builtin-failed-claude-code"),
    ).toBeNull();
    expect(syncCalls).toBe(1);
  });

  it("统一清单:模型同步成功后刷新当前 Agent 配置状态", async () => {
    useStore.setState({ messages: [], configOptimizeInline: {} });
    const TUNE_APPLIED = {
      ...TUNE_STATUS_NONE,
      overall: "applied",
      items: TUNE_STATUS_NONE.items.map((it) => ({ ...it, status: "applied" })),
    };
    let configReads = 0;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") {
        configReads += 1;
        return Promise.resolve(MODEL_CONFIG);
      }
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "model_library_sync") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_tune_get") return Promise.resolve(TUNE_STATUS_NONE);
      if (cmd === "agents_tune_apply") return Promise.resolve(TUNE_APPLIED);
      return Promise.resolve(undefined);
    });
    const view = render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    await openClaudeDetail(view);
    const readsBeforeApply = configReads;

    fireEvent.click(await view.findByTestId("config-optimize-panel-apply-claude-code"));

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("model_library_sync", {
        agent_id: "claude-code",
      }),
    );
    await waitFor(() => expect(configReads).toBeGreaterThan(readsBeforeApply));
  });

  // 2026-10-22(review F1):「应用所选」两路下发必须互不吞错 —— AI 路
  // 失败也要继续应用内置路(此前 AI 路抛错直接跳到外层 catch,内置路
  // 根本没执行,用户勾选的内置项被静默丢弃),且失败的一路在卡上留痕。
  it("统一清单:AI 路失败 → 内置路照常应用,AI 组留「未应用」痕迹", async () => {
    useStore.setState({ messages: [], configOptimizeInline: {} });
    const TUNE_APPLIED = {
      ...TUNE_STATUS_NONE,
      overall: "applied",
      items: TUNE_STATUS_NONE.items.map((it) => ({ ...it, status: "applied" })),
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_tune_get") return Promise.resolve(TUNE_STATUS_NONE);
      if (cmd === "agents_tune_apply") return Promise.resolve(TUNE_APPLIED);
      if (cmd === "agent_config_optimize_grant") return Promise.resolve(undefined);
      // AI 路写盘失败(授权已过 → apply 被拒)。
      if (cmd === "agent_config_apply_proposal") {
        return Promise.reject(new Error("config_optimize_stale_proposal"));
      }
      return Promise.resolve(undefined);
    });
    seedInlineProposal("claude-code", "settings");
    const view = render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    await openClaudeDetail(view);
    fireEvent.click(
      view.getByTestId("config-optimize-panel-check-model-claude-code"),
    );
    fireEvent.click(view.getByTestId("config-optimize-panel-apply-claude-code"));

    // 内置路**没有被 AI 路的失败吞掉** —— agents_tune_apply 仍被调用,
    // 且状态原地翻「已配置」。
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_tune_apply", {
        agentId: "claude-code",
      }),
    );
    await waitFor(() =>
      expect(
        view.getByTestId("agent-tune-overall-claude-code").textContent,
      ).toContain("已配置"),
    );
    // AI 路在卡上留痕(不只靠一次会消失的 toast)。
    await waitFor(() =>
      expect(
        view.getByTestId("config-optimize-panel-ai-failed-claude-code"),
      ).toBeTruthy(),
    );
    // 内置路成功 → 不留「未应用」痕迹。
    expect(
      view.queryByTestId("config-optimize-panel-builtin-failed-claude-code"),
    ).toBeNull();
  });

  it("统一清单:内置路失败 → 内置组留「未应用」痕迹,AI 路照常应用", async () => {
    useStore.setState({ messages: [], configOptimizeInline: {} });
    const REPORT = {
      proposal_id: "p_inline_1",
      agent_id: "claude-code",
      path: "/home/u/.claude/settings.json",
      outcomes: [
        { key_path: "model", expected: "opus", actual: "opus", verdict: "verified" },
      ],
      verified: true,
      rolled_back: false,
      backup_path: "/home/u/.claude/settings.json.bak",
      backup_hash: "h",
      awaiting_confirmation: [],
      undo_available: true,
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_tune_get") return Promise.resolve(TUNE_STATUS_NONE);
      // 内置路失败。
      if (cmd === "agents_tune_apply") {
        return Promise.reject(new Error("tune_apply_failed"));
      }
      if (cmd === "agent_config_optimize_grant") return Promise.resolve(undefined);
      if (cmd === "agent_config_apply_proposal") return Promise.resolve(REPORT);
      return Promise.resolve(undefined);
    });
    seedInlineProposal("claude-code", "settings");
    const view = render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    await openClaudeDetail(view);
    fireEvent.click(
      view.getByTestId("config-optimize-panel-check-model-claude-code"),
    );
    fireEvent.click(view.getByTestId("config-optimize-panel-apply-claude-code"));

    // 内置组留痕。
    await waitFor(() =>
      expect(
        view.getByTestId("config-optimize-panel-builtin-failed-claude-code"),
      ).toBeTruthy(),
    );
    // AI 路照常应用 → 报告卡出现。
    await waitFor(() =>
      expect(view.getByTestId("config-optimize-panel-report-claude-code")).toBeTruthy(),
    );
    // AI 路没失败 → 不留「未应用」痕迹。
    expect(
      view.queryByTestId("config-optimize-panel-ai-failed-claude-code"),
    ).toBeNull();
  });

  // 2026-10-22 review F4-1:统一清单面板的组件态**不得跨 agent 泄漏** ——
  // 面板的宿主(AgentDetail)是「同实例换 prop」渲染(无 key),面板实例
  // 在同实例内跨 agent 复用。此前只重置 selected / aiApplyFailed,漏掉
  // builtinChecked / builtinApplyFailed / busy → A 上取消勾选「内置推荐」
  // + 内置路失败,切到 B 后 B 的复选框仍是未勾选(「应用所选(N)」的 N
  // 不含内置项,用户以为会应用却被静默跳过)、A 的失败痕迹挂在 B 上。
  //
  // 本用例锁**用户可见的结果**(切 agent 后 B 的面板是干净态)。当前
  // UI 路径(返回列表 → 点另一条目)会整棵卸载详情页,组件态自然复位;
  // 组件级契约(同实例换 agentId prop 时也必须复位)由
  // src/components/__tests__/ConfigOptimizePanel.test.tsx 直接驱动。
  it("切 agent:面板组件态复位(内置推荐回到默认勾选、无上一 agent 的失败痕迹)", async () => {
    useStore.setState({ messages: [], configOptimizeInline: {} });
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_tune_get") return Promise.resolve(TUNE_STATUS_NONE);
      // 内置路失败 → A 的面板留「内置推荐未应用」痕迹。
      if (cmd === "agents_tune_apply") {
        return Promise.reject(new Error("tune_apply_failed"));
      }
      return Promise.resolve(undefined);
    });
    seedInlineProposal("claude-code", "settings");
    // B 也备一份 inline 提案(B 的面板与 A 同形,便于对比组件态)。
    seedInlineProposal("opencode", "settings");
    const view = render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    await openClaudeDetail(view);

    // A:内置路失败 → 卡上留痕。
    fireEvent.click(view.getByTestId("config-optimize-panel-apply-claude-code"));
    await waitFor(() =>
      expect(
        view.getByTestId("config-optimize-panel-builtin-failed-claude-code"),
      ).toBeTruthy(),
    );
    // A:取消勾选「内置推荐」。
    const builtinCheckA = view.getByTestId(
      "agent-tune-builtin-check-claude-code",
    ) as HTMLInputElement;
    expect(builtinCheckA.checked).toBe(true);
    fireEvent.click(builtinCheckA);
    expect(builtinCheckA.checked).toBe(false);

    // 切到 B(详情页同实例换 prop)。
    fireEvent.click(view.getByTestId("settings-detail-back"));
    await waitFor(() =>
      expect(view.getByTestId("agent-card-opencode")).toBeTruthy(),
    );
    fireEvent.click(view.getByTestId("agent-card-opencode"));
    await waitFor(() =>
      expect(view.getByTestId("config-optimize-panel-opencode")).toBeTruthy(),
    );

    // B 的内置推荐复选框回到默认勾选(不受 A 的取消勾选影响)。
    const builtinCheckB = await view.findByTestId(
      "agent-tune-builtin-check-opencode",
    ) as HTMLInputElement;
    expect(builtinCheckB.checked).toBe(true);
    // B 上没有 A 的失败痕迹。
    expect(
      view.queryByTestId("config-optimize-panel-builtin-failed-opencode"),
    ).toBeNull();
    expect(
      view.queryByTestId("config-optimize-panel-builtin-failed-claude-code"),
    ).toBeNull();
  });

  // 2026-10-22(review F5):AgentDetail 不得订阅整份 messages ——
  // inline 分析回合恰好在详情页打开时流式跑,整份订阅 → 每条消息变化
  // 都换数组引用 → 详情页整棵子树(模型库卡 / 网关目录卡 / 配置优化
  // 清单)逐帧重渲染,且每个 delta 还要复制一次整份消息数组。
  // 窄 selector 只取匹配本 agent 的那一条提案消息(引用不变即不重渲)。
  it("渲染隔离:与本 agent 无关的消息变化不重渲染详情页", async () => {
    useStore.setState({ messages: [], configOptimizeInline: {} });
    seedInlineProposal("claude-code", "settings");
    let commitCount = 0;
    const view = render(
      <Profiler id="agents" onRender={() => { commitCount += 1; }}>
        <SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />
      </Profiler>,
    );
    await openClaudeDetail(view);
    await waitFor(() =>
      expect(view.getByTestId("config-optimize-panel-claude-code")).toBeTruthy(),
    );
    const initial = commitCount;
    act(() => {
      useStore.getState().pushMessage({ role: "assistant", content: "" });
    });
    // 与本 agent 无关的消息 → 窄 selector 结果引用不变 → 零重渲染。
    expect(commitCount - initial).toBe(0);
  });

  // ─── 2026-10-22 review S2-2:「还原」出口不可被藏掉 ───
  // agents_tune_unapply 的语义**不是**「只撤 Applied 项」:claude-code /
  // kimi-code 的 hooks 是无条件摘除含 kaya 标记的条目(部分应用态也留有
  // 痕迹),opencode 的插件删除只看「文件存在 + 含 kaya 标记」(user_modified
  // 的 Conflict 态也删)。挂在「有 Applied 项」上 → 这类用户手里还留着
  // kaya 的 hook 脚本,却没有任何 UI 能清掉(agents_tune_unapply 全仓库
  // 唯一调用点就是这个按钮)。
  it("「还原」常显:hooks 部分应用(missing+partial)时按钮可点,走 unapply", async () => {
    useStore.setState({ messages: [], configOptimizeInline: {} });
    const TUNE_HOOKS_PARTIAL = {
      agent_id: "claude-code",
      overall: "partial",
      items: [
        { key: "statusline", status: "missing", detail: null },
        { key: "hooks", status: "missing", detail: "partial" },
        { key: "autocompact", status: "missing", detail: null },
      ],
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_tune_get") return Promise.resolve(TUNE_HOOKS_PARTIAL);
      if (cmd === "agents_tune_unapply") return Promise.resolve(TUNE_STATUS_NONE);
      return Promise.resolve(undefined);
    });
    const view = render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    await openClaudeDetail(view);
    // openClaudeDetail 只等到「配置优化」外层卡片；tune 内容(「还原」按钮与
    // 条目)要等 agents_tune_get 返回后才渲染。读取按钮前必须等它真的出现,
    // 否则机器稍慢时会以「找不到元素」失败,而不是由语义决定成败。
    await waitFor(() =>
      expect(view.getByTestId("agent-tune-revert-claude-code")).toBeTruthy(),
    );
    const revert = view.getByTestId(
      "agent-tune-revert-claude-code",
    ) as HTMLButtonElement;
    expect(revert).toBeTruthy();
    expect(revert.disabled).toBe(false);
    fireEvent.click(revert);
    await waitFor(() => expect(getCurrentConfirm()).toBeTruthy());
    await act(async () => resolveConfirm(true));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("agents_tune_unapply", {
        agentId: "claude-code",
      }),
    );
  });

  it("「还原」常显:无可撤项时置灰但仍可见,并说明为什么不可撤", async () => {
    useStore.setState({ messages: [], configOptimizeInline: {} });
    const TUNE_CONFLICT = {
      agent_id: "claude-code",
      overall: "conflict",
      items: [
        { key: "statusline", status: "conflict", detail: "user_defined" },
        { key: "hooks", status: "missing", detail: null },
        { key: "autocompact", status: "missing", detail: null },
      ],
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      if (cmd === "agents_tune_get") return Promise.resolve(TUNE_CONFLICT);
      return Promise.resolve(undefined);
    });
    const view = render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    await openClaudeDetail(view);
    // 同上：tune 内容要等 agents_tune_get 返回后才渲染。按钮与「不可撤」
    // 说明都要等真的出现再读,否则失败原因会变成「找不到元素」。
    await waitFor(() =>
      expect(view.getByTestId("agent-tune-revert-claude-code")).toBeTruthy(),
    );
    await waitFor(() =>
      expect(view.getByTestId("agent-tune-revert-unavailable-claude-code")).toBeTruthy(),
    );
    // 按钮**可见**(不是「没 Applied 就不渲染」)。
    const revert = view.getByTestId(
      "agent-tune-revert-claude-code",
    ) as HTMLButtonElement;
    expect(revert).toBeTruthy();
    // 不可撤 → 置灰,并给出原因。
    expect(revert.disabled).toBe(true);
    expect(
      view.getByTestId("agent-tune-revert-unavailable-claude-code").textContent,
    ).toContain("没有可还原的内置条目");
  });

  // ─── 2026-10-22 review S2-3:「应用所选(N)」的 N 虚高 ───
  // AI 提案进终态(status → applied)后 AI 勾选框不再渲染,但旧 keyPath
  // 仍留在 selected 里 → N 虚高(再点一次实际只跑内置路)。
  it("「应用所选」计数:AI 路成功后只剩内置项", async () => {
    useStore.setState({ messages: [], configOptimizeInline: {} });
    const REPORT = {
      proposal_id: "p_inline_1",
      agent_id: "claude-code",
      path: "/home/u/.claude/settings.json",
      outcomes: [
        { key_path: "model", expected: "opus", actual: "opus", verdict: "verified" },
      ],
      verified: true,
      rolled_back: false,
      backup_path: "/home/u/.claude/settings.json.bak",
      backup_hash: "h",
      awaiting_confirmation: [],
      undo_available: true,
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agents_list") return Promise.resolve(FIXTURE);
      if (cmd === "agents_model_config_get") return Promise.resolve(MODEL_CONFIG);
      if (cmd === "model_library_list") return Promise.resolve(PROVIDERS);
      // 内置组保持「未配置」(3 项待配)—— 只让 AI 路进终态。
      if (cmd === "agents_tune_get") return Promise.resolve(TUNE_STATUS_NONE);
      if (cmd === "agents_tune_apply") return Promise.resolve(TUNE_STATUS_NONE);
      if (cmd === "agent_config_optimize_grant") return Promise.resolve(undefined);
      if (cmd === "agent_config_apply_proposal") return Promise.resolve(REPORT);
      return Promise.resolve(undefined);
    });
    seedInlineProposal("claude-code", "settings");
    const view = render(<SettingsAgents onGoModels={() => {}} onCloseModal={() => {}} />);
    await openClaudeDetail(view);
    // AI 勾 1 条 + 内置待配 3 条 → N = 4。
    fireEvent.click(
      view.getByTestId("config-optimize-panel-check-model-claude-code"),
    );
    expect(
      view.getByTestId("config-optimize-panel-apply-claude-code").textContent,
    ).toContain("(4)");

    fireEvent.click(view.getByTestId("config-optimize-panel-apply-claude-code"));
    await waitFor(() =>
      expect(view.getByTestId("config-optimize-panel-report-claude-code")).toBeTruthy(),
    );
    // AI 路进终态 → 计数只剩内置的 3 项(旧 keyPath 不再计入)。
    expect(
      view.getByTestId("config-optimize-panel-apply-claude-code").textContent,
    ).toContain("(3)");
  });
});
