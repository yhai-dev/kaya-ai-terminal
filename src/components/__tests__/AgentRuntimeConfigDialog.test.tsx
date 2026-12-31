// 运行中 Agent 实例级运行时配置 —— 卡片入口 + 配置弹窗(2026-10-29
// Task 5,spec docs/superpowers/specs/2026-10-29-agent-runtime-config-design.md
// §3 / §4)。
//
// 覆盖口径:
// - 本地卡片有配置入口;远程卡片没有(远程只读);
// - 未接入网关 / 生产上不支持的字段禁用并说明,其他字段仍可编辑;
// - 模型只列 credential_ready 且能服务本 agent 的网关行(真实目录);
// - 切模型重算思考档位,非法旧档位不再提交;
// - 忙碌保存 → 卡片「待生效」;空闲后自动执行一次;
// - 失败可见 + 可重试;可取消待生效;
// - 弹窗打开后实例退出 / 换身份 → 禁止提交;
// - 卡片原 activate 行为不回归(点配置按钮不触发 activate)。

import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, screen, waitFor, act } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useStore } from "../../lib/store";
import { invokeMock, setTestLocale } from "../../test/setup";
import {
  applyInteractionEvent,
  __resetRunningAgentsForTests,
} from "../../lib/runningAgents";
import {
  __resetAgentRuntimeConfigForTests,
  getAgentRuntimeConfigState,
  installAgentRuntimeConfigExecutor,
  productionVerifiedFields,
  runtimeFieldOptions,
  type RuntimeConfigApplyResult,
} from "../../lib/agentRuntimeConfig";

// 点卡片会真的发 host 回合 —— mock 掉,顺便断言「点配置按钮不触发 activate」。
vi.mock("../../lib/agentActivation", () => ({
  activateAgentFromSidebar: vi.fn(),
}));

import { activateAgentFromSidebar } from "../../lib/agentActivation";
import { AgentsSidebar } from "../AgentsSidebar";

const LOCAL_PANES = ["p1", "p2", "p3"];

/** 把本地 pane 种进 store(runningAgents 的 upsert 有 pane 存在性守卫)。 */
const seedPanes = (...ids: string[]) =>
  useStore.getState().setTerminalTabs(
    ids.map((id) => ({
      id: `tab_${id}`,
      layout: { kind: "leaf" as const, paneId: id },
      panes: {
        [id]: {
          id,
          sessionId: "",
          title: id,
          cwd: "~",
          hasForeground: false,
          status: "alive" as const,
          createdAt: 1,
        },
      },
      activePaneId: id,
      createdAt: 1,
    })),
  );

type SeedAgent = {
  paneId: string;
  agentId?: string;
  state?: "waiting" | "idle" | "running";
  origin?: { deviceId: string; deviceName: string };
};

/** 播报一次运行中 agent 的状态变化(watcher 事件通道)。 */
const seedAgent = ({
  paneId,
  agentId = "kimi-code",
  state = "running",
  origin,
}: SeedAgent) => {
  if (!origin) seedPanes(...LOCAL_PANES);
  applyInteractionEvent(
    {
      kind: state === "waiting" ? "waiting" : state === "idle" ? "idle" : "busy",
      tab_id: paneId,
      agent_id: agentId,
      excerpt: "",
      options: [],
    },
    origin,
  );
};

/** 网关目录里的一个模型行(credential_ready + Chat 切片 → kimi 可服务)。 */
const catalogRow = (over: Record<string, unknown> = {}) => ({
  provider_id: "p_1",
  model_id: "m-1",
  provider_name: "Test",
  display_name: "Test (m-1)",
  alias: "kaya/m-1",
  anthropic: false,
  openai: true,
  openai_chat: true,
  openai_responses: false,
  enabled: true,
  credential_ready: true,
  context_window: 200000,
  max_output_tokens: 8192,
  vision: false,
  thinking: true,
  source: "manual",
  adapter: null,
  ...over,
});

/** 库里的一条 provider(mergeGatewayCatalog 的行全集来源)。 */
const libraryProvider = (models: unknown[] = []) => ({
  id: "p_1",
  name: "Test",
  chat: {
    base_url: "https://api.example.com/v1",
    reasoning_model: null,
    thinking: "auto" as const,
    max_context_messages: null,
    enabled: true,
  },
  anthropic: null,
  openai: {
    base_url: "https://api.example.com/v1",
    wire: "chat",
    enabled: true,
  },
  models,
});

/** 让 IPC 吐出「已接入网关 + 真实目录」。返回的快照可中途改 ——
 *  模拟凭据撤销 / 绑定变化 / 协议切片丢失(fix round 1:保存前必须按
 *  **新鲜**目录复核,不能拿挂载时的快照当准)。 */
interface CatalogState {
  viaGateway: boolean;
  rows: Record<string, unknown>[];
  providers: unknown[];
  /** Rust 侧的真实实例代号(进程 id + 启动时间合成)。 */
  generation: number;
  keyPresent: Record<string, boolean>;
}

const setupGateway = (
  opts: {
    viaGateway?: boolean;
    rows?: unknown[];
    models?: unknown[];
    generation?: number;
    agentId?: string;
  } = {},
): CatalogState => {
  const {
    viaGateway = true,
    rows = [catalogRow()],
    models,
    generation = 4242,
    agentId = "kimi-code",
  } = opts;
  // 库镜像与网关快照一致(真实形态:库里确有这些模型)。没显式给 models
  // 时按 rows 推导 —— 目录行来自库,不是网关凭空多出来的条目。
  const libraryModels =
    models ??
    (rows as { model_id: string; enabled?: boolean; thinking?: boolean }[]).map((r) => ({
      id: r.model_id,
      enabled: r.enabled !== false,
      effective_thinking: r.thinking !== false,
      effective_thinking_efforts: r.thinking === false
        ? []
        : ["minimal", "low", "medium", "high", "xhigh", "max"],
    }));
  const state: CatalogState = {
    viaGateway,
    rows: rows as Record<string, unknown>[],
    providers: [libraryProvider(libraryModels)],
    generation,
    keyPresent: { p_1: true },
  };
  useStore.setState({ modelLibraryProviders: state.providers as never });
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === "model_library_overview") {
      return {
        bindings: {
          [agentId]: {
            provider_id: "p_1",
            model_id: "m-1",
            via_gateway: state.viaGateway,
          },
        },
        key_present: state.keyPresent,
      };
    }
    if (cmd === "gateway_get_status") {
      return { enabled: true, running: true, catalog: state.rows };
    }
    if (cmd === "model_library_list") return state.providers;
    if (cmd === "agent_runtime_instance_get") {
      return { tab_id: "p1", agent_id: agentId, generation: state.generation };
    }
    return undefined;
  });
  return state;
};

/** 打开某张卡片的配置弹窗。 */
const openDialog = async (paneId: string) => {
  await userEvent.click(screen.getByTestId(`agent-runtime-config-open-${paneId}`));
  await screen.findByTestId(`agent-runtime-config-${paneId}`);
};

describe("运行中 Agent 实例级运行时配置(卡片入口 + 弹窗)", () => {
  it("Kimi Permission 已取得 session-only 证据:可编辑，其余已证字段仍可编辑", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    setupGateway();
    render(<AgentsSidebar />);
    await openDialog("p1");
    expect(screen.getByTestId("agent-runtime-config-permission-p1")).not.toBeDisabled();
    expect(screen.getByTestId("agent-runtime-config-thinking-p1")).not.toBeDisabled();
    await waitFor(() => expect(screen.getByTestId("agent-runtime-config-model-p1")).not.toBeDisabled());
  });

  beforeEach(() => {
    __resetRunningAgentsForTests();
    __resetAgentRuntimeConfigForTests();
    vi.mocked(activateAgentFromSidebar).mockClear();
    useStore.setState({
      agentsSidebarOpen: true,
      codingMode: true,
      modelLibraryProviders: [],
    });
    seedPanes(...LOCAL_PANES);
    // 默认 IPC:只答「实例代号」—— 生产保存必须拿到它(fix round 1)。
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "agent_runtime_instance_get") {
        return { tab_id: "p1", agent_id: "kimi-code", generation: 4242 };
      }
      return undefined;
    });
  });

  it("目录读取中思考字段显示 loading，而不是误报无可选值", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "agent_runtime_instance_get") {
        return Promise.resolve({ tab_id: "p1", agent_id: "kimi-code", generation: "42:1" });
      }
      return new Promise(() => {});
    });
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    render(<AgentsSidebar />);
    await openDialog("p1");
    const thinking = screen.getByTestId("agent-runtime-config-thinking-p1");
    expect(thinking).toBeDisabled();
    expect(thinking.closest(".agents-runtime-field")).toHaveTextContent("正在读取网关目录");
  });

  it("模型库读取触发网关自愈后才读网关状态，模型可选 (H2)", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    const state = setupGateway();
    const base = invokeMock.getMockImplementation()!;
    let recovered = false;
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === "model_library_list") {
        await Promise.resolve();
        recovered = true;
        return state.providers;
      }
      if (cmd === "gateway_get_status") {
        return { enabled: true, running: recovered, catalog: recovered ? state.rows : [] };
      }
      return base(cmd, args);
    });
    render(<AgentsSidebar />);
    await openDialog("p1");
    const select = screen.getByTestId(
      "agent-runtime-config-model-p1",
    ) as HTMLSelectElement;
    await waitFor(() => expect(select.disabled).toBe(false));
  });

  it("忙碌时保存显示待生效,远程无入口,未托管模型禁用", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    seedAgent({
      paneId: "remote:d:p2",
      agentId: "kimi-code",
      state: "idle",
      origin: { deviceId: "d", deviceName: "远端机" },
    });
    setupGateway({ viaGateway: false });
    render(<AgentsSidebar />);

    // 远程实例只读:没有配置入口。
    expect(
      screen.queryByTestId("agent-runtime-config-open-remote:d:p2"),
    ).toBeNull();

    await openDialog("p1");
    // 未接入网关(没有 via_gateway 绑定)→ 模型字段禁用,思考仍可编辑，
    // Permission 已取得 session-only 证据 → 可编辑。
    expect(screen.getByTestId("agent-runtime-config-model-p1")).toBeDisabled();
    expect(
      screen.getByTestId("agent-runtime-config-thinking-p1"),
    ).not.toBeDisabled();
    expect(
      screen.getByTestId("agent-runtime-config-permission-p1"),
    ).not.toBeDisabled();

    await userEvent.selectOptions(
      screen.getByTestId("agent-runtime-config-thinking-p1"),
      "high",
    );
    await userEvent.click(screen.getByTestId("agent-runtime-config-save-p1"));

    // 忙碌中保存 = 待生效(不立即执行)。
    expect(screen.getByTestId("agents-sidebar-item-p1")).toHaveTextContent("待生效");
    expect(getAgentRuntimeConfigState("p1")?.phase).toBe("pending");
  });

  it("模型只列 credential_ready 且能服务本 agent 的网关行", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    setupGateway({
      rows: [
        catalogRow(),
        // 缺凭据 → 不列。
        catalogRow({
          model_id: "m-2",
          alias: "kaya/m-2",
          display_name: "Test (m-2)",
          credential_ready: false,
        }),
        // Anthropic 切片 → kimi-code(Chat 族)消费不了 → 不列。
        catalogRow({
          model_id: "m-3",
          alias: "kaya/m-3",
          display_name: "Test (m-3)",
          anthropic: true,
          openai: false,
          openai_chat: false,
        }),
        // 模型停用 → 不列。
        catalogRow({
          model_id: "m-4",
          alias: "kaya/m-4",
          display_name: "Test (m-4)",
          enabled: false,
        }),
      ],
    });
    render(<AgentsSidebar />);
    await openDialog("p1");

    const select = screen.getByTestId(
      "agent-runtime-config-model-p1",
    ) as HTMLSelectElement;
    await waitFor(() => expect(select.disabled).toBe(false));
    const values = Array.from(select.options).map((o) => o.value);
    expect(values).toContain("kaya/m-1");
    expect(values).not.toContain("kaya/m-2");
    expect(values).not.toContain("kaya/m-3");
    expect(values).not.toContain("kaya/m-4");
  });

  it("切模型重算思考档位:不支持思考的模型禁用该字段,旧档位不再提交", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    setupGateway({
      rows: [
        catalogRow({ model_id: "m-1", alias: "kaya/m-1", thinking: true }),
        catalogRow({ model_id: "m-2", alias: "kaya/m-2", thinking: false }),
      ],
      models: [
        {
          id: "m-1",
          enabled: true,
          effective_thinking: true,
          effective_thinking_efforts: ["low", "high"],
        },
        { id: "m-2", enabled: true, effective_thinking: false },
      ],
    });
    render(<AgentsSidebar />);
    await openDialog("p1");

    const model = screen.getByTestId(
      "agent-runtime-config-model-p1",
    ) as HTMLSelectElement;
    const thinking = screen.getByTestId(
      "agent-runtime-config-thinking-p1",
    ) as HTMLSelectElement;
    await waitFor(() => expect(model.disabled).toBe(false));

    // 未选新模型 → 当前绑定 m-1 的有效档位，不是 Agent 全闭集。
    expect(Array.from(thinking.options).map((o) => o.value)).toEqual([
      "",
      "low",
      "high",
    ]);

    // 选了 m-1(有效档位 low / high)→ 与当前绑定的投影一致。
    await userEvent.selectOptions(model, "kaya/m-1");
    await waitFor(() =>
      expect(Array.from(thinking.options).map((o) => o.value)).toEqual([
        "",
        "low",
        "high",
      ]),
    );

    // 选不支持思考的 m-2 → 该字段禁用并说明。
    await userEvent.selectOptions(model, "kaya/m-2");
    await waitFor(() => expect(thinking.disabled).toBe(true));
  });

  it("当前绑定与原生证据共同收窄 Codex 候选，未知身份不放开全词表", async () => {
    const { projectRuntimeOptions } = await import("../AgentRuntimeConfigDialog");
    const catalog = {
      providers: [libraryProvider([{
        id: "m-1",
        enabled: true,
        effective_thinking: true,
        effective_thinking_efforts: ["low", "high", "max"],
      }])],
      bindings: {
        codex: { provider_id: "p_1", model_id: "m-1", via_gateway: true },
      },
      keyPresent: { p_1: true },
      gateway: {
        catalog: [catalogRow({
          model_id: "m-1",
          alias: "kaya/deepseek-v4-1-flash",
          openai_responses: true,
        })],
      },
    };
    expect(projectRuntimeOptions(catalog as never, "codex", "").thinkingOptions)
      .toEqual(["low", "high", "max"]);
    expect(projectRuntimeOptions(catalog as never, "codex", "", {
      modelAlias: "kaya/deepseek-v4-1-flash",
      availableValues: ["low", "medium", "high", "xhigh"],
    }).thinkingOptions).toEqual(["low", "medium", "high", "xhigh"]);
    // 其他模型的证据不能套到当前绑定上。
    expect(projectRuntimeOptions(catalog as never, "codex", "", {
      modelAlias: "kaya/other",
      availableValues: ["minimal", "ultra"],
    }).thinkingOptions).toEqual(["low", "high", "max"]);
    // 网关没有运行不影响已知 binding 的模型身份与有效档位。
    const offline = { ...catalog, gateway: null };
    expect(projectRuntimeOptions(offline as never, "codex", "").thinkingOptions)
      .toEqual(["low", "high", "max"]);

    // 行存在但有效集合未知，不得放开 Agent 全词表。
    const unknownCapabilities = {
      ...catalog,
      providers: [libraryProvider([{
        id: "m-1",
        enabled: true,
        effective_thinking: true,
        effective_thinking_efforts: [],
      }])],
    };
    expect(projectRuntimeOptions(unknownCapabilities as never, "codex", "").thinkingOptions)
      .toEqual([]);

    // 用户显式关闭思考时，旧原生证据不得绕过该声明。
    const explicitlyOff = {
      ...catalog,
      providers: [libraryProvider([{
        id: "m-1",
        enabled: true,
        effective_thinking: false,
        effective_thinking_efforts: [],
      }])],
      gateway: { catalog: [catalogRow({ thinking: false })] },
    };
    const offOptions = projectRuntimeOptions(explicitlyOff as never, "codex", "", {
      modelAlias: "kaya/m-1",
      availableValues: ["low", "high"],
    });
    expect(offOptions.thinkingOptions).toEqual([]);
    expect(offOptions.nativeEvidenceApplied).toBe(false);

    const unknown = {
      ...catalog,
      bindings: { codex: { provider_id: "p_1", model_id: "missing", via_gateway: true } },
    };
    expect(projectRuntimeOptions(unknown as never, "codex", "").thinkingOptions).toEqual([]);
  });

  it("Codex 原生拒绝后重开隐藏 max，保存前复核使用同一份证据", async () => {
    const executor = vi.fn().mockResolvedValue({
      applied: [],
      failed: [{
        field: "thinking",
        code: "agent_runtime_unsupported",
        evidence: {
          model_alias: "kaya/deepseek-v4-1-flash",
          available_values: ["low", "medium", "high", "xhigh"],
        },
      }],
    });
    installAgentRuntimeConfigExecutor(executor);
    seedAgent({ paneId: "p1", agentId: "codex", state: "idle" });
    setupGateway({
      agentId: "codex",
      rows: [catalogRow({
        alias: "kaya/deepseek-v4-1-flash",
        openai_responses: true,
      })],
      models: [{
        id: "m-1",
        enabled: true,
        effective_thinking: true,
        effective_thinking_efforts: ["low", "high", "max"],
      }],
    });
    render(<AgentsSidebar />);
    await openDialog("p1");
    await userEvent.selectOptions(screen.getByTestId("agent-runtime-config-thinking-p1"), "max");
    await userEvent.click(screen.getByTestId("agent-runtime-config-save-p1"));
    await waitFor(() => expect(getAgentRuntimeConfigState("p1")?.evidence).toBeDefined());

    await openDialog("p1");
    const thinking = screen.getByTestId("agent-runtime-config-thinking-p1") as HTMLSelectElement;
    await waitFor(() => expect(Array.from(thinking.options).map((option) => option.value))
      .toEqual(["", "low", "medium", "high", "xhigh"]));
    expect(thinking.value).toBe("");
    expect(screen.getByTestId("agents-runtime-native-evidence-p1")).toHaveTextContent(
      "low, medium, high, xhigh",
    );

    await userEvent.selectOptions(thinking, "xhigh");
    await userEvent.click(screen.getByTestId("agent-runtime-config-save-p1"));
    await waitFor(() => expect(executor).toHaveBeenCalledTimes(2));
    expect(executor).toHaveBeenLastCalledWith(
      "p1",
      "codex",
      { thinking: "xhigh" },
      4242,
    );
  });

  it("空闲后自动执行一次;失败可见并可重试", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    const calls: unknown[][] = [];
    let fail = true;
    installAgentRuntimeConfigExecutor(async (paneId, agentId, changes) => {
      calls.push([paneId, agentId, changes]);
      if (fail) throw new Error("agent_runtime_verify_failed");
      return { applied: ["thinking"], failed: [] } as RuntimeConfigApplyResult;
    });
    setupGateway();
    render(<AgentsSidebar />);
    await openDialog("p1");
    await userEvent.selectOptions(
      screen.getByTestId("agent-runtime-config-thinking-p1"),
      "high",
    );
    await userEvent.click(screen.getByTestId("agent-runtime-config-save-p1"));

    // 忙碌 → 零执行,卡片显示待生效。
    expect(calls).toHaveLength(0);
    expect(screen.getByTestId("agents-sidebar-item-p1")).toHaveTextContent("待生效");

    // 空闲边沿 → 恰好执行一次。
    act(() => {
      applyInteractionEvent({
        kind: "idle",
        tab_id: "p1",
        agent_id: "kimi-code",
        excerpt: "",
        options: [],
      });
    });
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0]).toEqual(["p1", "kimi-code", { thinking: "high" }]);

    // 失败可见 + 可重试。
    await waitFor(() =>
      expect(screen.getByTestId("agents-sidebar-item-p1")).toHaveTextContent(
        "执行失败",
      ),
    );
    await userEvent.click(screen.getByTestId("agent-runtime-config-retry-p1"));
    await waitFor(() => expect(calls).toHaveLength(2));

    // 重试成功 → 待生效标记消失。
    fail = false;
    await userEvent.click(screen.getByTestId("agent-runtime-config-retry-p1"));
    await waitFor(() =>
      expect(
        screen.getByTestId("agents-sidebar-item-p1").textContent ?? "",
      ).not.toContain("待生效"),
    );
  });

  it("可取消待生效修改", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    setupGateway();
    render(<AgentsSidebar />);
    await openDialog("p1");
    await userEvent.selectOptions(
      screen.getByTestId("agent-runtime-config-thinking-p1"),
      "high",
    );
    await userEvent.click(screen.getByTestId("agent-runtime-config-save-p1"));
    expect(getAgentRuntimeConfigState("p1")?.phase).toBe("pending");

    // 重新打开 → 有待生效修改 → 提供「取消待生效修改」。
    await openDialog("p1");
    await userEvent.click(
      screen.getByTestId("agent-runtime-config-cancel-pending-p1"),
    );
    await waitFor(() =>
      expect(getAgentRuntimeConfigState("p1")).toBeUndefined(),
    );
    expect(
      screen.getByTestId("agents-sidebar-item-p1").textContent ?? "",
    ).not.toContain("待生效");
  });

  it("弹窗打开后实例退出 / 换身份 → 禁止提交", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    setupGateway();
    render(<AgentsSidebar />);
    await openDialog("p1");
    await userEvent.selectOptions(
      screen.getByTestId("agent-runtime-config-thinking-p1"),
      "high",
    );
    expect(screen.getByTestId("agent-runtime-config-save-p1")).not.toBeDisabled();

    // 实例退出。
    act(() => {
      applyInteractionEvent({
        kind: "agent_exited",
        tab_id: "p1",
        agent_id: "kimi-code",
        excerpt: "",
        options: [],
      });
    });
    await waitFor(() =>
      expect(screen.getByTestId("agent-runtime-config-save-p1")).toBeDisabled(),
    );
    expect(
      screen.getByTestId("agent-runtime-config-invalid-p1"),
    ).toBeInTheDocument();
  });

  it("生产限制可见:OpenCode 模型已开放(未网关接入时仍禁用)", async () => {
    // 2026-11-06:OpenCode 模型取得隔离环境 1.19.5 真机证据(样式焦点
    // 证据)→ 能力表开放。本用例里模型下拉仍禁用,原因是**未网关接入**
    // (与能力表无关,同 Codex 那一路)。
    seedAgent({ paneId: "p1", agentId: "opencode", state: "idle" });
    seedAgent({ paneId: "p2", agentId: "codex", state: "idle" });
    setupGateway({ agentId: "opencode", viaGateway: false });
    render(<AgentsSidebar />);

    await openDialog("p1");
    expect(screen.getByTestId("agent-runtime-config-model-p1")).toBeDisabled();
    expect(
      screen.getByTestId("agent-runtime-config-thinking-p1"),
    ).not.toBeDisabled();
    expect(
      screen.getByTestId("agent-runtime-config-permission-p1"),
    ).not.toBeDisabled();
    await userEvent.click(screen.getByTestId("agent-runtime-config-cancel-p1"));
    setupGateway({
      agentId: "codex",
      viaGateway: false,
      rows: [catalogRow({ openai_responses: true })],
    });
    await openDialog("p2");
    // Codex:思考强度与 Permission 都有隔离环境真机证据 → 可编辑。
    // 模型下拉在本用例里因「未网关接入」而禁用 —— 那与能力表无关。
    expect(
      screen.getByTestId("agent-runtime-config-thinking-p2"),
    ).not.toBeDisabled();
    expect(
      screen.getByTestId("agent-runtime-config-permission-p2"),
    ).not.toBeDisabled();
  });

  it("高风险 Permission 模式给出明确风险说明", async () => {
    seedAgent({ paneId: "p1", agentId: "claude-code", state: "idle" });
    render(<AgentsSidebar />);
    await openDialog("p1");
    expect(screen.queryByTestId("agents-runtime-risk-p1")).toBeNull();
    await userEvent.selectOptions(
      screen.getByTestId("agent-runtime-config-permission-p1"),
      "auto",
    );
    expect(screen.getByTestId("agents-runtime-risk-p1")).toBeInTheDocument();
  });

  it("Codex 的 auto 用专属文案(工作区内自动,外部仍询问)", async () => {
    // Codex 的内部 `auto` = codex approval preset `auto`(reviewer=user),
    // 真机行标签 `Ask for approval`:工作区内的编辑与命令自动执行,联网或
    // 访问工作区外仍需批准 —— 不能复用 Claude 的「自动 / 可能不经询问」。
    seedAgent({ paneId: "p1", agentId: "codex", state: "idle" });
    render(<AgentsSidebar />);
    await openDialog("p1");
    const select = screen.getByTestId("agent-runtime-config-permission-p1");
    // 下拉里的选项文案是 Codex 专属的。
    const auto = screen.getByRole("option", {
      name: "工作区内自动（外部仍询问）",
    }) as HTMLOptionElement;
    expect(auto.value).toBe("auto");
    expect(
      screen.queryByRole("option", { name: "自动" }),
    ).toBeNull();
    // 说明也是 Codex 专属的,不含「可能不经询问」。
    await userEvent.selectOptions(select, "auto");
    const note = screen.getByTestId("agents-runtime-risk-p1");
    expect(note).toHaveTextContent("联网或访问工作区外仍需你批准");
    expect(note.textContent ?? "").not.toContain("可能不经询问");
    // Codex 的当前权限模式不在状态栏里 → 给一句实话。
    expect(
      screen.getByTestId("agents-runtime-current-note-p1"),
    ).toHaveTextContent("Codex 的当前权限模式不在状态栏里显示");
  });

  it("其它 Agent 的 auto 文案不变(仍复用通用文案与风险说明)", async () => {
    seedAgent({ paneId: "p1", agentId: "claude-code", state: "idle" });
    seedAgent({ paneId: "p2", agentId: "kimi-code", state: "idle" });
    render(<AgentsSidebar />);
    await openDialog("p1");
    // Claude 的 `auto` 仍是通用文案。
    expect(
      screen.getByRole("option", { name: "自动" }),
    ).toBeInTheDocument();
    await userEvent.selectOptions(
      screen.getByTestId("agent-runtime-config-permission-p1"),
      "auto",
    );
    const note = screen.getByTestId("agents-runtime-risk-p1");
    expect(note).toHaveTextContent("可能不经询问直接执行改动");
    // Claude 没有「当前权限读不到」的额外说明。
    expect(
      screen.queryByTestId("agents-runtime-current-note-p1"),
    ).toBeNull();
    await userEvent.click(screen.getByTestId("agent-runtime-config-cancel-p1"));
    await openDialog("p2");
    // Kimi 的取值也仍是通用文案(它没有 `auto`,但通用口径不变)。
    expect(
      screen.getByRole("option", { name: "总是询问" }),
    ).toBeInTheDocument();
    expect(
      screen.getByRole("option", { name: "从不询问" }),
    ).toBeInTheDocument();
    await userEvent.selectOptions(
      screen.getByTestId("agent-runtime-config-permission-p2"),
      "never ask",
    );
    expect(
      screen.getByTestId("agents-runtime-risk-p2"),
    ).toHaveTextContent("可能不经询问直接执行改动");
  });

  it("Codex 的英文文案用专属说法", async () => {
    setTestLocale("en");
    try {
      seedAgent({ paneId: "p1", agentId: "codex", state: "idle" });
      render(<AgentsSidebar />);
      await openDialog("p1");
      expect(
        screen.getByRole("option", { name: "Workspace auto (asks outside)" }),
      ).toBeInTheDocument();
      await userEvent.selectOptions(
        screen.getByTestId("agent-runtime-config-permission-p1"),
        "auto",
      );
      expect(
        screen.getByTestId("agents-runtime-risk-p1"),
      ).toHaveTextContent("network access and anything outside the workspace");
    } finally {
      setTestLocale("zh-CN");
    }
  });

  it("Claude 的 accept edits 同样给出风险说明(自动接受编辑 = 不经确认改文件)", async () => {
    seedAgent({ paneId: "p1", agentId: "claude-code", state: "idle" });
    render(<AgentsSidebar />);
    await openDialog("p1");
    expect(screen.queryByTestId("agents-runtime-risk-p1")).toBeNull();
    await userEvent.selectOptions(
      screen.getByTestId("agent-runtime-config-permission-p1"),
      "accept edits",
    );
    expect(screen.getByTestId("agents-runtime-risk-p1")).toBeInTheDocument();
  });

  it("目录变化后失效的旧模型不再提交", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    const catalog = setupGateway();
    render(<AgentsSidebar />);
    await openDialog("p1");
    const model = screen.getByTestId(
      "agent-runtime-config-model-p1",
    ) as HTMLSelectElement;
    await waitFor(() => expect(model.disabled).toBe(false));
    await userEvent.selectOptions(model, "kaya/m-1");
    await userEvent.selectOptions(
      screen.getByTestId("agent-runtime-config-thinking-p1"),
      "high",
    );

    // 库里该模型被摘掉(目录重载)→ 旧别名不再有效,不得提交。
    catalog.providers = [libraryProvider([{ id: "m-9", enabled: true }])];
    await userEvent.click(screen.getByTestId("agent-runtime-config-save-p1"));
    await waitFor(() =>
      expect(
        screen.getByTestId("agent-runtime-config-stale-p1"),
      ).toBeInTheDocument(),
    );
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  it("per-agent 可选值闭集与后端声明一致(两张镜像表的漂移锁)", () => {
    // 镜像 crates/kaya-core/src/agents/runtime_config.rs::runtime_field_options
    expect(runtimeFieldOptions("claude-code")).toEqual({
      thinking: ["low", "medium", "high", "xhigh", "max", "auto"],
      permission: ["manual", "accept edits", "plan", "auto"],
    });
    // 2026-10-30 最终评审 IMPORTANT 7 真机验收:Kimi Code 2.4.0 的
    // `/permission` picker 只有三项(没有 Plan),`/plan on|off` 真机上不
    // 生效 ⇒ Kimi 闭集里没有 plan。
    expect(runtimeFieldOptions("kimi-code")).toEqual({
      thinking: ["minimal", "low", "medium", "high", "xhigh", "max"],
      permission: ["manual", "ask when needed", "never ask"],
    });
    expect(runtimeFieldOptions("opencode")?.permission).toEqual([
      "build",
      "plan",
    ]);
    expect(runtimeFieldOptions("codex")?.thinking).toEqual([
      "minimal",
      "low",
      "medium",
      "high",
      "xhigh",
      "max",
      "ultra",
    ]);
    expect(runtimeFieldOptions("codex")?.permission).toEqual([
      "auto",
      "read only",
    ]);
    // 未声明控制面的 agent → undefined(fail-closed,不是「放开」)。
    expect(runtimeFieldOptions("some-other-agent")).toBeUndefined();

    // 镜像 src-tauri/src/agent_runtime_config_tauri.rs::production_verified_fields
    expect(productionVerifiedFields("claude-code")).toEqual([
      "model",
      "thinking",
      "permission",
    ]);
    expect(productionVerifiedFields("kimi-code")).toEqual([
      "model",
      "thinking",
      "permission",
    ]);
    // OpenCode 三项都开放(1.19.5 真机证据:模型走样式焦点证据 —— 目标行
    // 由完整行锚点唯一定位,提交前确认唯一的 focused-row 背景落在目标行);
    // Codex 三项都开放(模型 / 思考强度有 0.166.0 证据；Permission 在
    // 0.167.0 走 thread-scoped 闭集直参)。
    expect(productionVerifiedFields("opencode")).toEqual([
      "model",
      "thinking",
      "permission",
    ]);
    expect(productionVerifiedFields("codex")).toEqual([
      "model",
      "thinking",
      "permission",
    ]);
    expect(productionVerifiedFields("some-other-agent")).toEqual([]);
  });

  // ── fix round 1:同类型换实例(CRITICAL 1)──────────────────────────
  //
  // agent_id 分不出「同一种 agent 的两个实例」—— Kimi A 退出、Kimi B 在
  // 同一个 pane 顶上时 agent_id 不变。弹窗必须按**实例**判失效:用户编
  // 辑的是 A,不能把配置落到 B 头上。

  it("A 退出 → 同类型 B 顶上:弹窗保持失效,禁止保存", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    setupGateway();
    render(<AgentsSidebar />);
    await openDialog("p1");
    await userEvent.selectOptions(
      screen.getByTestId("agent-runtime-config-thinking-p1"),
      "high",
    );
    expect(screen.getByTestId("agent-runtime-config-save-p1")).not.toBeDisabled();

    // A 退出,B(同类型)顶上 → 实例身份变了 → 表单必须**一直**失效。
    act(() => {
      applyInteractionEvent({
        kind: "agent_exited",
        tab_id: "p1",
        agent_id: "kimi-code",
        excerpt: "",
        options: [],
      });
      applyInteractionEvent({
        kind: "idle",
        tab_id: "p1",
        agent_id: "kimi-code",
        excerpt: "",
        options: [],
      });
    });
    await waitFor(() =>
      expect(screen.getByTestId("agent-runtime-config-save-p1")).toBeDisabled(),
    );
    expect(
      screen.getByTestId("agent-runtime-config-invalid-p1"),
    ).toBeInTheDocument();
    // 不得有任何待生效意图落到 B 头上。
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  it("A 退出 → 同类型 B 顶上:待生效意图作废,B 空闲也不执行", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "running" });
    const calls: unknown[][] = [];
    installAgentRuntimeConfigExecutor(async (paneId, agentId, changes) => {
      calls.push([paneId, agentId, changes]);
      return { applied: [], failed: [] } as RuntimeConfigApplyResult;
    });
    setupGateway();
    render(<AgentsSidebar />);
    await openDialog("p1");
    await userEvent.selectOptions(
      screen.getByTestId("agent-runtime-config-thinking-p1"),
      "high",
    );
    await userEvent.click(screen.getByTestId("agent-runtime-config-save-p1"));
    expect(getAgentRuntimeConfigState("p1")?.phase).toBe("pending");

    // A 退出,B(同类型)顶上 → 旧意图必须作废。
    act(() => {
      applyInteractionEvent({
        kind: "agent_exited",
        tab_id: "p1",
        agent_id: "kimi-code",
        excerpt: "",
        options: [],
      });
      applyInteractionEvent({
        kind: "idle",
        tab_id: "p1",
        agent_id: "kimi-code",
        excerpt: "",
        options: [],
      });
    });
    await waitFor(() =>
      expect(getAgentRuntimeConfigState("p1")).toBeUndefined(),
    );

    // B 之后空闲 → 绝不能把 A 的意图执行到 B 头上。
    act(() => {
      applyInteractionEvent({
        kind: "busy",
        tab_id: "p1",
        agent_id: "kimi-code",
        excerpt: "",
        options: [],
      });
      applyInteractionEvent({
        kind: "idle",
        tab_id: "p1",
        agent_id: "kimi-code",
        excerpt: "",
        options: [],
      });
    });
    expect(calls).toHaveLength(0);
  });

  // ── fix round 1:保存前按新鲜目录复核(IMPORTANT 2)──────────────────
  //
  // 弹窗挂载时的快照会过期:凭据被撤销、绑定变了、协议切片没了 —— 拿旧
  // 快照里的别名去提交 = 把配置写到一个已经不可用的目标上。保存前必须
  // **重新读一遍**目录再判。

  it("凭据被撤销:保存被拦,弹窗保持打开且不排队", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    const catalog = setupGateway();
    render(<AgentsSidebar />);
    await openDialog("p1");
    const model = screen.getByTestId(
      "agent-runtime-config-model-p1",
    ) as HTMLSelectElement;
    await waitFor(() => expect(model.disabled).toBe(false));
    await userEvent.selectOptions(model, "kaya/m-1");

    // 凭据在保存前被撤销(网关快照不再认为它就绪)。
    catalog.rows = [catalogRow({ credential_ready: false })];
    await userEvent.click(screen.getByTestId("agent-runtime-config-save-p1"));

    await waitFor(() =>
      expect(
        screen.getByTestId("agent-runtime-config-stale-p1"),
      ).toBeInTheDocument(),
    );
    // 弹窗不关、也不静默只存剩余字段。
    expect(screen.getByTestId("agent-runtime-config-p1")).toBeInTheDocument();
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  it("绑定变化(网关关 / 经网关接入被撤):保存被拦", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    const catalog = setupGateway();
    render(<AgentsSidebar />);
    await openDialog("p1");
    const model = screen.getByTestId(
      "agent-runtime-config-model-p1",
    ) as HTMLSelectElement;
    await waitFor(() => expect(model.disabled).toBe(false));
    await userEvent.selectOptions(model, "kaya/m-1");

    // 「经网关接入」被撤 → 该实例不再受网关托管 → 陈旧别名不得提交。
    catalog.viaGateway = false;
    await userEvent.click(screen.getByTestId("agent-runtime-config-save-p1"));

    await waitFor(() =>
      expect(
        screen.getByTestId("agent-runtime-config-stale-p1"),
      ).toBeInTheDocument(),
    );
    expect(screen.getByTestId("agent-runtime-config-p1")).toBeInTheDocument();
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  it("协议切片丢失:保存被拦(该模型已不服务本 agent)", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    const catalog = setupGateway();
    render(<AgentsSidebar />);
    await openDialog("p1");
    const model = screen.getByTestId(
      "agent-runtime-config-model-p1",
    ) as HTMLSelectElement;
    await waitFor(() => expect(model.disabled).toBe(false));
    await userEvent.selectOptions(model, "kaya/m-1");

    // Chat 切片没了(只剩 Anthropic)→ kimi-code 消费不了这个模型。
    catalog.rows = [
      catalogRow({
        anthropic: true,
        openai: false,
        openai_chat: false,
        openai_responses: false,
      }),
    ];
    await userEvent.click(screen.getByTestId("agent-runtime-config-save-p1"));

    await waitFor(() =>
      expect(
        screen.getByTestId("agent-runtime-config-stale-p1"),
      ).toBeInTheDocument(),
    );
    expect(screen.getByTestId("agent-runtime-config-p1")).toBeInTheDocument();
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  it("keychain 里的 key 被删(网关快照还没更新):保存被拦", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    const catalog = setupGateway();
    render(<AgentsSidebar />);
    await openDialog("p1");
    const model = screen.getByTestId(
      "agent-runtime-config-model-p1",
    ) as HTMLSelectElement;
    await waitFor(() => expect(model.disabled).toBe(false));
    await userEvent.selectOptions(model, "kaya/m-1");

    // 网关快照还说着「凭据就绪」(它只在库变更时推送),但 keychain 里的
    // key 已经没了 —— 保存前的**新鲜**读数必须认出这一点。
    catalog.keyPresent = { p_1: false };
    await userEvent.click(screen.getByTestId("agent-runtime-config-save-p1"));

    await waitFor(() =>
      expect(
        screen.getByTestId("agent-runtime-config-stale-p1"),
      ).toBeInTheDocument(),
    );
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  it("本地免 key 网关行在 keychain 没有 key 时仍可选并保存", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    const catalog = setupGateway();
    catalog.providers = [{
      ...libraryProvider([{ id: "m-1", enabled: true }]),
      openai: null,
      chat: { base_url: "http://127.0.0.1:11434/v1", enabled: true },
    }];
    catalog.keyPresent = {};
    render(<AgentsSidebar />);
    await openDialog("p1");
    const model = screen.getByTestId("agent-runtime-config-model-p1") as HTMLSelectElement;
    await waitFor(() => expect(model.disabled).toBe(false));
    await userEvent.selectOptions(model, "kaya/m-1");
    await userEvent.click(screen.getByTestId("agent-runtime-config-save-p1"));
    await waitFor(() => expect(getAgentRuntimeConfigState("p1")?.phase).toBe("pending"));
  });

  it("keychain 存在性未知(条目缺失):保存被拦", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    const catalog = setupGateway();
    render(<AgentsSidebar />);
    await openDialog("p1");
    const model = screen.getByTestId(
      "agent-runtime-config-model-p1",
    ) as HTMLSelectElement;
    await waitFor(() => expect(model.disabled).toBe(false));
    await userEvent.selectOptions(model, "kaya/m-1");

    // 概览里该 provider 的 key 存在性条目**缺失**(未知 ≠ 就绪):
    // 「没查到」不能当成「有」—— 否则凭据状态不明的目标会被提交。
    catalog.keyPresent = {};
    await userEvent.click(screen.getByTestId("agent-runtime-config-save-p1"));

    await waitFor(() =>
      expect(
        screen.getByTestId("agent-runtime-config-stale-p1"),
      ).toBeInTheDocument(),
    );
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  // 2026-11-21(Responses→Chat Task 2):codex 的免 key 复验必须采用**所选
  // 模型的实际 Responses 切片 URL**(`gatewayOpenAiSlices` 镜像,含
  // `responses_via_chat` 改向)—— 两种地址相反时不得从错误切片借免 key
  // (与 Rust `agent_runtime_config_tauri` 测试同口径)。
  it("codex:免 key 判定按所选模型的实际切片 URL(responses_via_chat 改向,地址相反不互借)", async () => {
    // ① 强制行走本地 chat 切片(openai 远端):免 key 成立 → 可保存。
    // 状态行声明 responses_to_chat(与库选择同代际;保存刚落库、快照
    // 仍旧的混合窗口由下一个用例锁拒绝)。
    seedAgent({ paneId: "p1", agentId: "codex", state: "idle" });
    const catalog = setupGateway({
      agentId: "codex",
      rows: [
        catalogRow({
          openai_responses: true,
          adapter: "responses_to_chat",
        }),
      ],
      models: [{ id: "m-1", enabled: true, responses_via_chat: true }],
    });
    catalog.providers = [{
      ...libraryProvider([{ id: "m-1", enabled: true, responses_via_chat: true }]),
      chat: { base_url: "http://127.0.0.1:11434/v1", enabled: true },
      openai: { base_url: "https://api.remote.example/v1", wire: "responses", enabled: true },
    }];
    catalog.keyPresent = {};
    render(<AgentsSidebar />);
    await openDialog("p1");
    const model = screen.getByTestId("agent-runtime-config-model-p1") as HTMLSelectElement;
    await waitFor(() => expect(model.disabled).toBe(false));
    await userEvent.selectOptions(model, "kaya/m-1");
    await userEvent.click(screen.getByTestId("agent-runtime-config-save-p1"));
    await waitFor(() => expect(getAgentRuntimeConfigState("p1")?.phase).toBe("pending"));
  });

  it("codex:免 key 判定不被原生切片地址借走(强制行走远端 chat,openai 本地也无 key → 拦)", async () => {
    // ② 强制行走远端 chat 切片(openai 本地):实际 URL 远端 → 无 key 必须拦
    // (不得因为 openai 切片本地而借免 key)。快照与库同代际
    // (adapter: responses_to_chat)。
    seedAgent({ paneId: "p1", agentId: "codex", state: "idle" });
    const catalog = setupGateway({
      agentId: "codex",
      rows: [
        catalogRow({
          openai_responses: true,
          adapter: "responses_to_chat",
        }),
      ],
      models: [{ id: "m-1", enabled: true, responses_via_chat: true }],
    });
    catalog.providers = [{
      ...libraryProvider([{ id: "m-1", enabled: true, responses_via_chat: true }]),
      chat: { base_url: "https://api.remote.example/v1", enabled: true },
      openai: { base_url: "http://127.0.0.1:11434/v1", wire: "responses", enabled: true },
    }];
    catalog.keyPresent = {};
    render(<AgentsSidebar />);
    await openDialog("p1");
    const model = screen.getByTestId("agent-runtime-config-model-p1") as HTMLSelectElement;
    // 实际 URL 远端 + 无 key → 行被凭据复验剔除:候选为空(noOptions,
    // select 禁用)= 选都选不中、保存被拦;不得因为 openai 切片本地而借
    // 免 key 出现在候选里(对照:同 fixture 地址相反时上一用例可保存)。
    await waitFor(() => expect(model.disabled).toBe(true));
    expect(
      Array.from(model.options).some((o) => o.value === "kaya/m-1"),
    ).toBe(false);
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  // 2026-11-21 Task 3(review):快照代际复验 —— 保存刚落库、网关快照仍旧
  // 的混合代际窗口(库已强制 responses_via_chat、快照仍声明原生)不得
  // 放行;快照刷新回一致后才可保存。与 Rust
  // `live_model_route_ready` 的 Codex 分支同口径。
  it("codex:快照 responses_to_chat 标记与库选择不符时拒绝(混合代际窗口)", async () => {
    seedAgent({ paneId: "p1", agentId: "codex", state: "idle" });
    const catalog = setupGateway({
      agentId: "codex",
      rows: [
        catalogRow({
          openai_responses: true,
          // 快照仍旧:仍按原生路由(库已强制走 Chat 适配)。
          adapter: null,
        }),
      ],
      models: [{ id: "m-1", enabled: true, responses_via_chat: true }],
    });
    catalog.providers = [{
      ...libraryProvider([{ id: "m-1", enabled: true, responses_via_chat: true }]),
      chat: { base_url: "http://127.0.0.1:11434/v1", enabled: true },
      openai: { base_url: "https://api.remote.example/v1", wire: "responses", enabled: true },
    }];
    catalog.keyPresent = {};
    render(<AgentsSidebar />);
    await openDialog("p1");
    const model = screen.getByTestId("agent-runtime-config-model-p1") as HTMLSelectElement;
    // 混合代际:实际路由仍以快照为准(远端原生),库的本地 chat 切片
    // 不得借免 key —— 行被剔除,候选为空。
    await waitFor(() => expect(model.disabled).toBe(true));
    expect(
      Array.from(model.options).some((o) => o.value === "kaya/m-1"),
    ).toBe(false);

    // 快照刷新回与库一致(声明 responses_to_chat)→ 重开弹窗后恢复
    // 可选并可保存。
    catalog.rows = [
      catalogRow({ openai_responses: true, adapter: "responses_to_chat" }),
    ];
    await userEvent.keyboard("{Escape}");
    await waitFor(() =>
      expect(screen.queryByTestId("agent-runtime-config-p1")).toBeNull(),
    );
    await openDialog("p1");
    const freshModel = screen.getByTestId(
      "agent-runtime-config-model-p1",
    ) as HTMLSelectElement;
    await waitFor(() => expect(freshModel.disabled).toBe(false));
    await userEvent.selectOptions(freshModel, "kaya/m-1");
    await userEvent.click(screen.getByTestId("agent-runtime-config-save-p1"));
    await waitFor(() => expect(getAgentRuntimeConfigState("p1")?.phase).toBe("pending"));
  });

  it("保存前实例已被顶替(代号变了):保存被拦", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    const catalog = setupGateway();
    render(<AgentsSidebar />);
    await openDialog("p1");
    await userEvent.selectOptions(
      screen.getByTestId("agent-runtime-config-thinking-p1"),
      "high",
    );

    // 保存前那个实例被顶替 → 实例代号变了 → 不提交。
    catalog.generation = 9999;
    await userEvent.click(screen.getByTestId("agent-runtime-config-save-p1"));

    await waitFor(() =>
      expect(
        screen.getByTestId("agent-runtime-config-stale-p1"),
      ).toBeInTheDocument(),
    );
    expect(getAgentRuntimeConfigState("p1")).toBeUndefined();
  });

  it("Escape 关闭弹窗,焦点回到配置按钮;点配置按钮不触发卡片 activate", async () => {
    seedAgent({ paneId: "p1", agentId: "kimi-code", state: "idle" });
    render(<AgentsSidebar />);
    const opener = screen.getByTestId("agent-runtime-config-open-p1");
    await userEvent.click(opener);
    await screen.findByTestId("agent-runtime-config-p1");

    // 点配置按钮不触发卡片 activate(卡片点击行为不回归)。
    expect(activateAgentFromSidebar).not.toHaveBeenCalled();

    await userEvent.keyboard("{Escape}");
    await waitFor(() =>
      expect(screen.queryByTestId("agent-runtime-config-p1")).toBeNull(),
    );
    expect(document.activeElement).toBe(opener);
  });
});
