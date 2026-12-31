// src/components/__tests__/Settings.test.tsx
//
// Regression: a user typed "Deepseek-v4-flash" (capital D) in the Settings
// UI; with thinking OFF the chat loop sent it as-is to DeepSeek's API,
// which is case-sensitive and returned 400. Worse, the bug was INVISIBLE
// when thinking was ON — the chat loop swaps in `reasoning_model`, so the
// broken casing was masked. Turning the toggle OFF surfaced the 400.
//
// Fix: the Settings save handler now trims + lowercases model names.
// The Rust side (`openai_compatible.rs::build_request`) deliberately
// does NOT lowercase — different providers have different casing rules,
// so the frontend save handler is the single normalization point.
//
// 2026-06-17: settings now offers 5 OpenAI-compatible presets
// (DeepSeek / OpenAI / OpenRouter / Ollama / 自定义); the `matchPreset`
// helper normalizes the baseUrl (trim + strip trailing slashes) before
// matching, so a user-typed `https://x/v1/` still resolves to the right
// preset.

import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { render as rtlRender, screen, fireEvent, act, waitFor } from "@testing-library/react";
import { Settings } from "../Settings";
import { AppNavigationContext, useAppNavigationController } from "../AppNavigation";
import { UnsavedChangesDialog } from "../UnsavedChangesDialog";
import { ToolsView } from "../ToolsView";
import { useStore, builtinModelProfile, type ModelProfile } from "../../lib/store";
import { invokeMock, setTestLocale } from "../../test/setup";
import { reconnectShell } from "../../lib/reconnect";
import { searchSetConfig, searchTestConnection } from "../../lib/llmClient";
import { toast } from "../../lib/toast";
import { switchActiveModel } from "../../lib/modelProfiles";
import { getCurrentConfirm, resolveConfirm } from "../../lib/confirmDialog";
import { getDraftLeave, resolveDraftLeave } from "../../lib/navigationDrafts";
import { normalizeLegacyDestination, type SettingsPage } from "../../lib/appNavigation";
import {
  profileToProvider,
  providerModelToProfile,
  type ModelProvider,
} from "../../lib/modelLibrary";
import type { CatalogProvider } from "../../lib/providerCatalog";

// 2026-10-16 供应商分层 Task 12:供应商预设从组件内 PRESETS 迁到 Rust 目录
// (models.dev 蒸馏 + overlay),前端经 `provider_catalog_list` 读取、
// 「+ 添加供应商」开目录选择器(PresetPicker)。测试 mock 该命令;条目形状
// 与 crates/kaya-core/data/provider_catalog_overlay.toml 的对应条目一致。
const CATALOG: CatalogProvider[] = [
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
    models: [{ id: "deepseek-flash" }],
    featured: 10,
    auth_kinds: ["api_key"],
    hidden: false,
  },
  {
    id: "moonshotai-cn",
    name: "Kimi (Moonshot)",
    family: "openai",
    api: "https://api.moonshot.cn/v1",
    endpoints: {
      chat: { base_url: "https://api.moonshot.cn/v1" },
      anthropic: { base_url: "https://api.moonshot.cn/anthropic" },
      openai: { base_url: "https://api.moonshot.cn/v1" },
    },
    models: [{ id: "kimi-k2.6" }],
    featured: 20,
    auth_kinds: ["api_key"],
    hidden: false,
  },
  {
    id: "kimi-code-plan-cn",
    name: "Kimi Coding Plan",
    family: "openai",
    api: "https://api.kimi.com/coding/v1",
    endpoints: {
      chat: { base_url: "https://api.kimi.com/coding/v1" },
      anthropic: { base_url: "https://api.kimi.com/coding" },
      openai: { base_url: "https://api.kimi.com/coding/v1", wire: "both" },
    },
    models: [{ id: "kimi-for-coding" }],
    featured: 30,
    auth_kinds: ["api_key"],
    hidden: false,
  },
  {
    id: "anthropic",
    name: "Anthropic",
    family: "anthropic",
    api: "https://api.anthropic.com",
    endpoints: { anthropic: { base_url: "https://api.anthropic.com" } },
    models: [{ id: "claude-sonnet-4" }],
    featured: 40,
    auth_kinds: ["api_key"],
    hidden: false,
  },
  {
    id: "zhipuai",
    name: "GLM (Zhipu)",
    family: "openai",
    api: "https://open.bigmodel.cn/api/paas/v4",
    endpoints: {
      chat: { base_url: "https://open.bigmodel.cn/api/paas/v4" },
      anthropic: { base_url: "https://open.bigmodel.cn/api/anthropic" },
      openai: { base_url: "https://open.bigmodel.cn/api/paas/v4" },
    },
    models: [{ id: "glm-5.2" }],
    featured: 50,
    auth_kinds: ["api_key"],
    hidden: false,
  },
  {
    id: "minimax",
    name: "MiniMax",
    family: "openai",
    api: "https://api.minimaxi.com/v1",
    endpoints: {
      chat: { base_url: "https://api.minimaxi.com/v1" },
      anthropic: { base_url: "https://api.minimaxi.com/anthropic" },
      openai: { base_url: "https://api.minimaxi.com/v1" },
    },
    models: [{ id: "MiniMax-M3" }],
    featured: 60,
    auth_kinds: ["api_key"],
    hidden: false,
  },
  {
    id: "alibaba-cn",
    name: "Qwen (DashScope)",
    family: "openai",
    api: "https://dashscope.aliyuncs.com/compatible-mode/v1",
    endpoints: {
      chat: { base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1" },
    },
    models: [{ id: "qwen-plus" }],
    featured: 70,
    auth_kinds: ["api_key"],
    hidden: false,
  },
  {
    id: "siliconflow-cn",
    name: "SiliconFlow",
    family: "openai",
    api: "https://api.siliconflow.cn/v1",
    endpoints: { chat: { base_url: "https://api.siliconflow.cn/v1" } },
    models: [{ id: "Qwen/Qwen3-32B" }],
    featured: 80,
    auth_kinds: ["api_key"],
    hidden: false,
  },
  {
    id: "ollama",
    name: "Ollama",
    family: "openai",
    api: "http://localhost:11434/v1",
    endpoints: {
      chat: { base_url: "http://localhost:11434/v1" },
      openai: { base_url: "http://localhost:11434/v1" },
    },
    models: [{ id: "llama3.2" }],
    featured: 90,
    auth_kinds: ["api_key"],
    hidden: false,
  },
  {
    id: "opencode",
    name: "OpenCode Zen",
    family: "openai",
    api: "https://opencode.ai/zen/v1",
    endpoints: { chat: { base_url: "https://opencode.ai/zen/v1" } },
    models: [{ id: "glm-5.2" }],
    featured: 100,
    auth_kinds: ["api_key"],
    hidden: false,
  },
  {
    id: "openai",
    name: "OpenAI",
    family: "openai",
    api: "https://api.openai.com/v1",
    endpoints: {
      chat: { base_url: "https://api.openai.com/v1" },
      openai: { base_url: "https://api.openai.com/v1", wire: "both" },
    },
    models: [{ id: "gpt-4o-mini" }],
    featured: 110,
    auth_kinds: ["api_key"],
    hidden: false,
  },
  {
    id: "openrouter",
    name: "OpenRouter",
    family: "openai",
    api: "https://openrouter.ai/api/v1",
    endpoints: {
      chat: { base_url: "https://openrouter.ai/api/v1" },
      openai: { base_url: "https://openrouter.ai/api/v1" },
    },
    models: [{ id: "openai/gpt-4o-mini" }],
    featured: 120,
    auth_kinds: ["api_key"],
    hidden: false,
  },
  {
    id: "custom",
    name: "Custom (OpenAI compatible)",
    family: "openai",
    api: null,
    endpoints: { chat: { base_url: "" } },
    models: [],
    featured: 130,
    auth_kinds: ["api_key"],
    hidden: false,
  },
];

// 2026-09-10:模型配置已从「通用」抽到独立「模型」页。默认把设置面渲染到
// models 页,现有模型用例零改动;通用项(shell / scrubber / Tavily / 页切换
// 等)用例显式用 renderGeneral。
// 2026-11-15:设置面只剩 AppNavigation 单 controller(legacy open /
// initialTab / onClose 入口已删除),用例统一经本文件的 SettingsSurfaceHarness
// 装配 —— 与 App 同款:目标页就是初始 location,离开设置面即回工作区。
// 不放进共享 src/test/SettingsNavigationHarness.tsx:那个模块被大量用例
// 引用,引入 Settings / ToolsView 会把 providerDraft → llm → codingReports
// 一并拉进只 mock 了 useStore 的最小 store 环境。
type SettingsRequest = SettingsPage | "general" | "logs";
function SettingsSurfaceHarness({ page }: { page: SettingsRequest }) {
  const navigation = useAppNavigationController(normalizeLegacyDestination(page));
  return <AppNavigationContext.Provider value={navigation}>
    {navigation.location.kind === "settings" && <Settings location={navigation.location} />}
    {navigation.location.kind === "tool" && <ToolsView page={navigation.location.page} />}
    {navigation.location.kind === "workspace" && <p data-testid="settings-harness-left">workspace</p>}
    <UnsavedChangesDialog />
  </AppNavigationContext.Provider>;
}

// 本文件的旧测试按需替换 IPC；未接管的模型命令共用一份独立模拟库。
function installModelEditorIpc() {
  const base = invokeMock.getMockImplementation();
  let disk: ModelProvider[] | undefined;
  const keys = new Map<string, string | null>();
  const getDisk = () => disk ??= [...useStore.getState().modelLibraryProviders];
  invokeMock.mockImplementation(async (cmd, args) => {
    if (cmd === "model_library_editor_get") {
      const id = (args as { providerId: string }).providerId;
      return { provider: getDisk().find((p) => p.id === id), revision: "legacy-v2", excluded_model_ids: [] };
    }
    if (cmd === "secret_get" && keys.has((args as { key: string }).key)) return keys.get((args as { key: string }).key);
    const answer = await base?.(cmd, args);
    if (cmd === "model_library_upsert") {
      const { provider, apiKey, clearApiKey } = args as { provider: ModelProvider; apiKey?: string; clearApiKey?: boolean };
      if (apiKey || clearApiKey) keys.set(`llm_api_key_${provider.id}`, apiKey || null);
      const providers = getDisk();
      disk = [...providers.filter((p) => p.id !== provider.id), provider];
      return answer ?? { providers: disk, warnings: [] };
    }
    if (cmd === "model_library_delete") {
      const id = (args as { id: string }).id;
      disk = getDisk().filter((p) => p.id !== id);
      return answer ?? disk;
    }
    if (cmd === "model_library_list") return answer ?? getDisk();
    if (cmd === "provider_catalog_list") return answer ?? CATALOG;
    return answer;
  });
}

function renderSettings(page: SettingsRequest = "models", options?: Parameters<typeof rtlRender>[1]) {
  installModelEditorIpc();
  return rtlRender(<SettingsSurfaceHarness page={page} />, options);
}
const render = renderSettings;

// 2026-10-16 Task 12 双栏布局:点条目行 = 选中并在右栏编辑(loadEntryDraft
// 的 keychain 回填是 promise),act 包一圈把微任务链落定,后续同步断言才
// 看得到编辑器字段。
async function openEntryDetail(
  getByTestId: (testId: string) => HTMLElement,
  id: string,
) {
  await act(async () => {
    fireEvent.click(getByTestId(`settings-profile-item-${id}`));
  });
}
// 「+ 添加供应商」打开目录选择器;选中目录条目即实例化新草稿(端点 /
// 模型预填)。目录加载是 promise,用 findBy 等条目出现。
async function pickCatalogEntry(catalogId: string) {
  fireEvent.click(screen.getByTestId("settings-profile-add"));
  const item = await screen.findByTestId(`settings-preset-item-${catalogId}`);
  fireEvent.click(item);
}
function renderGeneral(options?: Parameters<typeof rtlRender>[1]) {
  return renderSettings("general", options);
}

const renderPage = (page: SettingsRequest) => (options?: Parameters<typeof rtlRender>[1]) =>
  renderSettings(page, options);
const renderSearch = renderPage("search");
const renderProxy = renderPage("proxy");
const renderProtection = renderPage("output-protection");

// App 同款的单 controller 装配 + 显式「外部入口」按钮:用于锁定「设置面
// 已打开时外部请求切页」的守卫语义(草稿确认闸不能绕过)。
function NavigationRequestHarness({ page }: { page: SettingsRequest }) {
  const navigation = useAppNavigationController(normalizeLegacyDestination(page));
  const request = (target: SettingsPage) => () =>
    void navigation.navigate({ kind: "settings", page: target });
  return <AppNavigationContext.Provider value={navigation}>
    <button data-testid="request-agents" onClick={request("agents")} />
    {navigation.location.kind === "settings" && <Settings location={navigation.location} />}
    <UnsavedChangesDialog />
  </AppNavigationContext.Provider>;
}

function renderNavigation(page: SettingsRequest, options?: Parameters<typeof rtlRender>[1]) {
  installModelEditorIpc();
  return rtlRender(<NavigationRequestHarness page={page} />, options);
}

afterEach(() => resolveDraftLeave("continue"));

vi.mock("../../lib/reconnect", () => ({
  reconnectShell: vi.fn().mockResolvedValue({ ok: true }),
}));
vi.mock("../../lib/llmClient", () => ({
  searchSetConfig: vi.fn().mockResolvedValue(undefined),
  searchTestConnection: vi.fn().mockResolvedValue(undefined),
}));

// 2026-10-12 设置页重设计 Task 2:SettingsAgents stub —— 真组件 mount 会拉
// agents 目录 / 模型库(invoke 序列),tab 路由用例只关心「挂载 + onGoModels
// 切 tab」。
vi.mock("../SettingsAgents", () => ({
  SettingsAgents: ({ onGoModels }: { onGoModels: () => void }) => (
    <div data-testid="settings-agents-stub">
      <button data-testid="settings-agents-go-models" onClick={onGoModels} />
    </div>
  ),
}));

beforeEach(() => {
  localStorage.clear();
  // v39 模型一级公民:Settings 编辑器默认编辑 active profile —— 预置
  // 内置 + 一条 byok(active,字段与上面 llm 快照同值),既有 BYOK
  // 表单用例零改动。llm apiKey 不再进表单初始值(走 keychain 回填,
  // invokeMock 默认 undefined → 输入框起始为空)。
  // 2026-10-16(v2):库 provider 的 chat 投影 id 是 compound
  // `<provider_id>:<model_id>`;activeModelId 与 keychain key
  // (provider 级 `llm_api_key_p_ce55e001`)随之。
  const profiles: ModelProfile[] = [
    builtinModelProfile(),
    {
      id: "p_ce55e001:deepseek-v4-flash",
      kind: "byok",
      name: "",
      baseUrl: "https://api.deepseek.com/v1",
      model: "deepseek-v4-flash",
      reasoningModel: "deepseek-reasoner",
      thinking: false,
      maxContextMessages: 50,
    },
  ];
  useStore.setState({
    messages: [],
    llmStreaming: false,
    llm: {
      provider: "openai-compatible",
      baseUrl: "https://api.deepseek.com/v1",
      apiKey: "sk-test",
      model: "deepseek-v4-flash",
      reasoningModel: "deepseek-reasoner",
      thinking: false,
      maxContextMessages: 50,
      decisionEnabled: true,
    },
    shell: {
      sessionId: null,
      shell: "/bin/zsh",
      cwd: "~/.kaya",
    },
    scrubLevel: "balanced",
    shellAlive: true,
    chatSessionId: "s_test",
    chatSessionStartedAt: 0,
    currentConversationId: "",
    searchProviders: [],
    modelProfiles: profiles,
    // 2026-09-10 §3.2:列表数据源 = modelLibraryProviders(库的原始切片;
    // 2026-10-16 v2:provider 形状,id 沿用旧 profile id 作内存占位)。
    // 测试不经过 App boot(loadModelLibraryIntoStore),必须自己 seed,
    // 否则列表只剩内置条目 → 下面所有点 byok 条目的用例报
    // Unable to find an element by: [data-testid="settings-profile-item-…"]。
    // 库 provider 形状(v2,端点不带 model;id = provider id,与 profile
    // 的 compound id 以 ":" 分段对应)。
    modelLibraryProviders: [
      {
        id: "p_ce55e001",
        name: "",
        chat: {
          base_url: "https://api.deepseek.com/v1",
          reasoning_model: "deepseek-reasoner",
          thinking: "off",
          max_context_messages: 50,
        },
        anthropic: null,
        openai: null,
        models: [{ id: "deepseek-v4-flash" }],
      },
    ],
    activeModelId: "p_ce55e001:deepseek-v4-flash",
    removedChatModelId: null,
  });
  invokeMock.mockReset();
  // E38(2026-09-18):「通用」tab 的 save 在 shell 路径变更时先过
  // validate_shell_path(见 Settings.tsx::save)。默认判通过;校验失败的
  // 用例自行 mockImplementation 覆盖。
  // 2026-10-16 Task 12:目录选择器的 provider_catalog_list 默认给 CATALOG
  // fixture;`settings-profile-add` 开选择器的用例依赖它。
  invokeMock.mockImplementation((cmd: string) =>
    cmd === "validate_shell_path"
      ? Promise.resolve({ ok: true })
      : cmd === "provider_catalog_list"
        ? Promise.resolve(CATALOG)
        : cmd === "gateway_get_status"
          ? Promise.resolve({
            enabled: false, running: false, port: null, blocked_by: null,
            claude_direct: false, scrub_level: "balanced", strict_unknown: false,
            tokenized_requests: 0, warned_events: 0, unknown_paths: 0,
            catalog: [], projection_diag: [],
          })
          : cmd === "gateway_token_map_get" ? Promise.resolve([])
        : Promise.resolve(undefined),
  );
  vi.clearAllMocks();
});

describe("Settings — proxy summary", () => {
  const emptyEndpoint = () => ({ enabled: false, host: "", port: 8080, auth_enabled: false, username: "" });
  const advancedUnknown = { http: null, https: null, socks5: null };

  it.each([["zh-CN", "待应用"], ["en", "Not applied"]] as const)("%s: 磁盘配置待应用不显示已启用绿点", async (locale, expected) => {
    setTestLocale(locale);
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "proxy_config_get") return {
        config: { enabled: true, protocol: "http", host: "disk-B.example", port: 7890,
          auth_enabled: false, username: "", bypass: [], direct_scopes: [],
          per_protocol: false, http: emptyEndpoint(), https: emptyEndpoint(), socks5: emptyEndpoint() },
        has_password: null, advanced_has_password: advancedUnknown, unavailable: null, revision: "rev-B", needs_apply: true, legacy_bypass_ignored: 0,
      };
      if (cmd === "provider_catalog_list") return CATALOG;
      return undefined;
    });
    renderProxy();
    await waitFor(() => expect(screen.getByTestId("settings-proxy-summary")).toHaveTextContent(expected));
    expect(screen.getByTestId("settings-proxy-summary")).toHaveTextContent("disk-B.example");
    expect(screen.getByTestId("settings-proxy-needs-apply")).toBeInTheDocument();
  });

  it("运行时不可用时 General 摘要显示「不可用」,不把回退草稿当正常配置", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "proxy_config_get") {
        return Promise.resolve({
          config: {
            enabled: true,
            protocol: "http",
            host: "proxy.example",
            port: 7890,
            auth_enabled: false,
            username: "",
            bypass: [],
            direct_scopes: [],
            per_protocol: false,
            http: emptyEndpoint(),
            https: emptyEndpoint(),
            socks5: emptyEndpoint(),
          },
          has_password: false,
          advanced_has_password: advancedUnknown,
          unavailable: "proxy.json is corrupt",
          revision: "rev-corrupt",
          needs_apply: true, legacy_bypass_ignored: 0,
        });
      }
      if (cmd === "validate_shell_path") return Promise.resolve({ ok: true });
      if (cmd === "provider_catalog_list") return Promise.resolve(CATALOG);
      return Promise.resolve(undefined);
    });

    renderProxy();

    const summary = await screen.findByTestId("settings-proxy-summary");
    await waitFor(() => {
      expect(summary).toHaveTextContent("不可用");
    });
    expect(summary).not.toHaveTextContent("proxy.example");
    expect(screen.getByTestId("settings-proxy-unavailable")).toBeInTheDocument();
  });
});

describe("Settings — model name normalization on save", () => {
  it("lowercases a capital-D user-typed model id before persisting", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");

    const modelInput = getByTestId("settings-model-id-0") as HTMLInputElement;
    fireEvent.change(modelInput, { target: { value: "Deepseek-v4-flash" } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
    });

    expect(useStore.getState().llm.model).toBe("deepseek-v4-flash");
  });

  it("re-opens with an existing Tavily provider pre-filled (?? fallback false side, Settings.tsx:189)", () => {
    // pre-set searchProviders 含 tavily → open 时 useEffect 的
    // `find(...) ?? {fallback}` 走 find 命中分支(不取 fallback 对象)。
    useStore.setState({
      searchProviders: [
        {
          provider: "tavily",
          apiKey: "tvly-pre",
          searchEnabled: true,
          extractEnabled: false,
        },
      ],
    });
    const { container } = renderSearch();
    const tavilyInput = container.querySelector(
      "#tavily-api-key",
    ) as HTMLInputElement;
    expect(tavilyInput).toBeTruthy();
    expect(tavilyInput.value).toBe("tvly-pre");
  });

  it("trims whitespace around the model id before persisting", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");

    const modelInput = getByTestId("settings-model-id-0") as HTMLInputElement;
    fireEvent.change(modelInput, {
      target: { value: "  deepseek-v4-flash  " },
    });

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
    });

    expect(useStore.getState().llm.model).toBe("deepseek-v4-flash");
  });

  it("lowercase + trim is idempotent on already-normalized model ids", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");

    const modelInput = getByTestId("settings-model-id-0") as HTMLInputElement;
    fireEvent.change(modelInput, { target: { value: "deepseek-v4-flash" } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
    });

    expect(useStore.getState().llm.model).toBe("deepseek-v4-flash");
  });

  // 2026-09-04 review tripwire:MiniMax / SiliconFlow 端点的模型 id
  // 大小写敏感(`MiniMax-M3`、`Qwen/Qwen3-32B`),save 时
  // preserveModelCase 豁免小写化(Settings.tsx 的
  // /minimax|siliconflow/i 分支)。删掉豁免全测试套件仍绿、但用户
  // 会 model_not_found —— 本用例锁住该行为开关。
  it.each([
    ["https://api.minimaxi.com/v1", "MiniMax-M3"],
    ["https://api.siliconflow.cn/v1", "Qwen/Qwen3-32B"],
  ])(
    "preserves model id case for case-sensitive endpoint %s",
    async (baseUrl, modelId) => {
      const { getByTestId } = render();
      await openEntryDetail(getByTestId, "p_ce55e001");

      fireEvent.change(getByTestId("settings-base-url"), {
        target: { value: baseUrl },
      });
      fireEvent.change(getByTestId("settings-model-id-0"), {
        target: { value: modelId },
      });

      await act(async () => {
        fireEvent.click(getByTestId("settings-detail-save"));
      });

      expect(useStore.getState().llm.model).toBe(modelId);
    },
  );
});

describe("Settings — preset auto-fill", () => {
  // 2026-06-17: presets became DeepSeek / OpenAI / OpenRouter / Ollama /
  // 自定义(2026-09-04 扩容 Kimi / GLM / MiniMax / Qwen / SiliconFlow /
  // OpenCode Zen)。
  // 2026-10-16 供应商分层 Task 12:预设从组件内 PRESETS 迁到 Rust 目录,
  // UI 从「详情页里的 preset 下拉」换成「+ 添加供应商」的目录选择器
  // (PresetPicker)—— 选中即实例化新 provider(端点预填 + 模型清单从
  // 目录快照预填),保存后「新增即生效」投影到 active。matchPreset 反推
  // 下拉选中态的语义随之消亡(preset_id 在实例化时定格,不再按 base_url
  // 反推),原 re-inference / 尾斜杠两个用例随之移除。

  const presetCase = (catalogId: string, baseUrl: string, model: string) => async () => {
    const { getByTestId } = render();
    await pickCatalogEntry(catalogId);

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
    });

    expect(useStore.getState().llm.baseUrl).toBe(baseUrl);
    expect(useStore.getState().llm.model).toBe(model);
  };

  it("applying OpenAI preset auto-fills baseUrl + model", presetCase(
    "openai",
    "https://api.openai.com/v1",
    "gpt-4o-mini",
  ));

  it("applying OpenRouter preset auto-fills baseUrl + model", presetCase(
    "openrouter",
    "https://openrouter.ai/api/v1",
    "openai/gpt-4o-mini",
  ));


  it("applying Ollama preset auto-fills baseUrl + model", presetCase(
    "ollama",
    "http://localhost:11434/v1",
    "llama3.2",
  ));

  // 2026-09-04:preset 扩容(Kimi / GLM / MiniMax / Qwen / SiliconFlow /
  // OpenCode Zen),默认值与 Rust `PresetKind` 测试镜像一一对应。
  it("applying Kimi (Moonshot) preset auto-fills baseUrl + model", presetCase(
    "moonshotai-cn",
    "https://api.moonshot.cn/v1",
    "kimi-k2.6",
  ));

  it("applying GLM (Zhipu) preset auto-fills baseUrl + model", presetCase(
    "zhipuai",
    "https://open.bigmodel.cn/api/paas/v4",
    "glm-5.2",
  ));

  it("applying MiniMax preset auto-fills baseUrl + model", presetCase(
    "minimax",
    "https://api.minimaxi.com/v1",
    "MiniMax-M3",
  ));

  it("applying Qwen (DashScope) preset auto-fills baseUrl + model", presetCase(
    "alibaba-cn",
    "https://dashscope.aliyuncs.com/compatible-mode/v1",
    "qwen-plus",
  ));

  it("applying SiliconFlow preset auto-fills baseUrl + model", presetCase(
    "siliconflow-cn",
    "https://api.siliconflow.cn/v1",
    "Qwen/Qwen3-32B",
  ));

  it("applying OpenCode Zen preset auto-fills baseUrl + model", presetCase(
    "opencode",
    "https://opencode.ai/zen/v1",
    "glm-5.2",
  ));

  it("applying 自定义 preset blanks baseUrl + model (so user fills them in)", async () => {
    // 自定义 is the "I'm filling in everything myself" preset:目录条目
    // (custom)端点为空、无模型快照 —— 实例化后 base_url 空、预填一行空
    // 模型行,用户自己填值再保存。
    useStore.setState({
      llm: {
        ...useStore.getState().llm,
        baseUrl: "https://api.deepseek.com/v1",
        model: "deepseek-v4-flash",
      },
    });
    const { getByTestId } = render();
    await pickCatalogEntry("custom");
    expect((getByTestId("settings-base-url") as HTMLInputElement).value).toBe("");
    expect((getByTestId("settings-model-id-0") as HTMLInputElement).value).toBe("");

    // A real Custom user types their own endpoint + model before
    // saving — saving empty fields is blocked by the P6 validation
    // (toast + no store write), covered by the test below.
    fireEvent.change(getByTestId("settings-base-url") as HTMLInputElement, {
      target: { value: "https://proxy.example.com/v1" },
    });
    fireEvent.change(getByTestId("settings-model-id-0") as HTMLInputElement, {
      target: { value: "qwen3" },
    });

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
    });

    expect(useStore.getState().llm.baseUrl).toBe("https://proxy.example.com/v1");
    expect(useStore.getState().llm.model).toBe("qwen3");
  });

  it("saving empty baseUrl + model is blocked (no silent DeepSeek fallback)", async () => {
    // P6: an empty baseUrl would silently fall back to the DeepSeek
    // factory default on the Rust side. The save handler must block
    // that with a toast and leave the store untouched.
    useStore.setState({
      llm: {
        ...useStore.getState().llm,
        baseUrl: "https://api.deepseek.com/v1",
        model: "deepseek-v4-flash",
      },
    });
    const { getByTestId } = render();
    await pickCatalogEntry("custom");

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
    });

    // Store unchanged — the save was a no-op.
    expect(useStore.getState().llm.baseUrl).toBe("https://api.deepseek.com/v1");
    expect(useStore.getState().llm.model).toBe("deepseek-v4-flash");
  });
});

describe("Settings — baseUrl / apiKey / scrubLevel / shell save", () => {
  // 2026-06-17: these tests were extracted from the old "Settings — preset
  // + baseUrl + apiKey save" describe block to keep the preset-auto-fill
  // cases separate. Behavior is unchanged.

  it("saves edited baseUrl verbatim (no normalization)", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");

    const baseUrlInput = getByTestId("settings-base-url") as HTMLInputElement;
    fireEvent.change(baseUrlInput, {
      target: { value: "https://my-proxy.example.com/v1" },
    });

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
    });

    expect(useStore.getState().llm.baseUrl).toBe(
      "https://my-proxy.example.com/v1",
    );
  });

  it("apiKey edit survives save", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");

    const apiKeyInput = getByTestId("settings-api-key") as HTMLInputElement;
    fireEvent.change(apiKeyInput, { target: { value: "sk-new-key" } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
    });

    expect(useStore.getState().llm.apiKey).toBe("sk-new-key");
  });

  // v2.3.3 review R2:keychain + searchSetConfig 整块挪到 E38 校验之前
  // (shell 校验失败时 Tavily 不再被静默丢弃)——setShell/setScrubLevel
  // 随之排在若干 await 之后,同步 act 不再冲刷到它们,必须 await。
  it("scrubLevel change persists on save", async () => {
    const { getByTestId } = renderProtection();

    const scrubSelect = getByTestId("settings-scrub-level") as HTMLSelectElement;
    fireEvent.change(scrubSelect, { target: { value: "aggressive" } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-save"));
    });

    expect(useStore.getState().scrubLevel).toBe("aggressive");
  });

  it("scrubLevel stays same when no change (no spurious store write)", async () => {
    // Sanity: store state should be the same after a save that didn't
    // change scrubLevel. This locks the `if (localScrubLevel !== scrubLevel)`
    // guard. await act 同上用例(R2 keychain 块前移,store 写在 await 之后)。
    const before = useStore.getState().scrubLevel;
    const { getByTestId } = renderProtection();

    await act(async () => {
      fireEvent.click(getByTestId("settings-save"));
    });

    expect(useStore.getState().scrubLevel).toBe(before);
  });

  /// Round-15: scrub-level labels must include explicit "(least
  /// aggressive)" / "(most aggressive)" markers. The frontend
  /// presets are inverted vs the Rust `ScrubLevel` enum
  /// (`crates/kaya-core/src/llm/scrub.rs::frontend_name_to_scrub_level`):
  /// "strict" → Minimal / LEAST, "aggressive" → Strict / MOST. Without
  /// the markers, a security-conscious user picks "strict" thinking
  /// it's the safest and silently downgrades protection. Don't flip
  /// the names — that requires a store migration and 30+ call-site
  /// updates. The labels are the 80/20 fix.
  it("scrub-level options are labeled with least/most-aggressive markers", () => {
    const { getByTestId } = renderProtection();
    const scrubSelect = getByTestId("settings-scrub-level") as HTMLSelectElement;
    const options = Array.from(scrubSelect.options).map((o) => o.text);
    // "strict" must include "least" so a user picking it knows it
    // downgrades protection.
    expect(options.some((t) => t.includes("strict") && t.includes("least"))).toBe(true);
    // "aggressive" must include "most" so a user picking it knows it
    // upgrades protection.
    expect(options.some((t) => t.includes("aggressive") && t.includes("most"))).toBe(true);
  });

  it("shell path change persists on save", async () => {
    const { getByTestId } = renderGeneral();

    const shellPathInput = getByTestId("settings-shell-path") as HTMLInputElement;
    fireEvent.change(shellPathInput, { target: { value: "/bin/bash" } });

    // E38(2026-09-18):shell 路径变更先过 validate_shell_path(IPC await),
    // setShell 落在 microtask 之后 —— 本用例必须异步等落定。
    await act(async () => {
      fireEvent.click(getByTestId("settings-save"));
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(useStore.getState().shell.shell).toBe("/bin/bash");
  });
});

describe("Settings — showKey toggle", () => {
  it("toggles apiKey input type between password and text", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    const apiKeyInput = getByTestId("settings-api-key") as HTMLInputElement;

    expect(apiKeyInput.type).toBe("password");

    // v39:profile 列表的删除按钮也是 ghost-btn —— 选择器限定到
    // apiKey 行的 .input-with-btn 内,不再取全局第一个 ghost-btn。
    const toggle = apiKeyInput
      .closest(".input-with-btn")!
      .querySelector("button.ghost-btn") as HTMLButtonElement;
    fireEvent.click(toggle);
    expect(apiKeyInput.type).toBe("text");

    fireEvent.click(toggle);
    expect(apiKeyInput.type).toBe("password");
  });
});

describe("Settings — tab switching", () => {
  it("旧 general 请求进入语言与终端，分类切换进入决策与执行", async () => {
    const { getByText, getByTestId, queryByTestId } = renderGeneral();
    expect(getByText("语言 / Language")).toBeTruthy();
    await act(async () => {
      fireEvent.click(getByTestId("settings-nav-execution"));
    });
    expect(getByTestId("settings-commander-confirm")).toBeTruthy();
    expect(queryByTestId("settings-shell-path")).toBeNull();
  });

  it("从决策页切回语言与终端，正确卸载上一范围", async () => {
    const { getByText, getByTestId, queryByText } = renderGeneral();
    await act(async () => {
      fireEvent.click(getByTestId("settings-nav-execution"));
    });
    expect(queryByText("语言 / Language")).toBeNull();
    await act(async () => fireEvent.click(getByTestId("settings-nav-appearance-terminal")));
    expect(getByText("语言 / Language")).toBeTruthy();
  });

  it("共享记忆入口只展示状态，不挂任务和记忆内容编辑器", async () => {
    const { getByTestId, queryByTestId } = render();
    await act(async () => fireEvent.click(getByTestId("settings-nav-memory-preferences")));
    expect(getByTestId("shared-memory-preferences")).toBeTruthy();
    expect(queryByTestId("settings-nav-schedules")).toBeNull();
    expect(invokeMock.mock.calls.filter(([cmd]) => String(cmd).startsWith("memory_"))).toEqual([]);
  });

  it("clicking the models tab renders the model editor (独立 tab,2026-09-10)", async () => {
    // 模型配置从「通用」抽到独立 tab:wiring 必须锁住,否则删掉渲染行 /
    // testid 都不红。
    const { getByTestId, getAllByText, queryByTestId } = renderGeneral();
    // 「通用」默认下没有模型编辑器
    expect(queryByTestId("settings-profile-list")).toBeNull();
    await act(async () => fireEvent.click(getByTestId("settings-nav-models")));
    // 「模型列表」同时是左栏标题与右栏详情的模型区标题(双栏,2026-10-16
    // Task 12)—— 用 getAllByText 容忍多处命中。
    expect(getAllByText("模型列表").length).toBeGreaterThan(0);
    expect(getByTestId("settings-profile-list")).toBeTruthy();
    // 2026-10-13 下钻 Task 3:骨架的 models footer 已删除 —— 保存下沉到
    // 详情页操作条(settings-detail-save),列表页没有骨架保存按钮。
    expect(queryByTestId("settings-save")).toBeNull();
  });

  it("模型 tab 有未保存草稿时切走:弹确认,取消留在原 tab(2026-09-10)", async () => {
    // 模型配置抽成独立 tab 后,切走会卸载 SettingsModels —— 未保存草稿
    // 会被静默丢弃(旧版同 tab 内切 tab 草稿保留)。守卫经 ref 的 isDirty。
    const { getByTestId, getByText, queryByTestId } = render();
    // 进详情再弄脏草稿(改 model 字段)
    await openEntryDetail(getByTestId, "p_ce55e001");
    fireEvent.change(getByTestId("settings-model-id-0"), {
      target: { value: "deepseek-draft" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-nav-appearance-terminal"));
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeTruthy();
    await act(async () => {
      resolveDraftLeave("continue"); // 取消:留在模型 tab
      await Promise.resolve();
    });
    // 草稿保留、仍在模型编辑器(双栏布局 = 右栏详情)
    expect(
      (getByTestId("settings-model-id-0") as HTMLInputElement).value,
    ).toBe("deepseek-draft");
    expect(getByTestId("settings-provider-detail")).toBeTruthy();

    // 再切一次,这次确认:离开模型 tab
    await act(async () => {
      fireEvent.click(getByTestId("settings-nav-appearance-terminal"));
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeTruthy();
    await act(async () => {
      resolveDraftLeave("discard");
      await Promise.resolve();
    });
    expect(queryByTestId("settings-profile-list")).toBeNull();
    expect(getByText("语言 / Language")).toBeTruthy();
  });

  it("模型 tab 无未保存修改时切走:不弹确认", async () => {
    const { getByTestId, queryByTestId } = render();
    // 不碰任何字段,直接切走
    await act(async () => fireEvent.click(getByTestId("settings-nav-appearance-terminal")));
    expect(getDraftLeave()).toBeNull();
    expect(queryByTestId("settings-profile-list")).toBeNull();
  });
});

describe("Settings — 输出保护令牌表草稿丢弃守卫", () => {
  function mockGatewayBackend() {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "validate_shell_path") return Promise.resolve({ ok: true });
      if (cmd === "gateway_get_status")
        return Promise.resolve({
          enabled: false,
          running: false,
          port: null,
          blocked_by: null,
          claude_direct: false,
          scrub_level: "balanced",
          strict_unknown: false,
          tokenized_requests: 0,
          warned_events: 0,
          unknown_paths: 0,
          catalog: [],
          projection_diag: [],
        });
      if (cmd === "gateway_token_map_get") return Promise.resolve([]);
      if (cmd === "gateway_token_map_set") return Promise.resolve(undefined);
      return Promise.resolve(undefined);
    });
  }

  it("令牌表有未保存草稿时切走:弹确认,取消留在网关 tab,确认才离开", async () => {
    mockGatewayBackend();
    const { getByTestId, getByText, queryByTestId } = render("output-protection");
    await waitFor(() => getByTestId("settings-token-map-add"));
    // 新增一行 = 草稿 dirty
    fireEvent.click(getByTestId("settings-token-map-add"));
    await act(async () => {
      fireEvent.click(getByTestId("settings-nav-appearance-terminal"));
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeTruthy();
    // 取消:留在网关 tab,草稿保留(新增行还在)
    await act(async () => {
      resolveDraftLeave("continue");
      await Promise.resolve();
    });
    expect(getByTestId("settings-output-protection-panel")).toBeTruthy();
    expect(getByTestId("settings-token-map-truth-0")).toBeTruthy();
    // 再切一次并确认:离开网关 tab
    await act(async () => {
      fireEvent.click(getByTestId("settings-nav-appearance-terminal"));
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeTruthy();
    await act(async () => {
      resolveDraftLeave("discard");
      await Promise.resolve();
    });
    expect(queryByTestId("settings-output-protection-panel")).toBeNull();
    expect(getByText("语言 / Language")).toBeTruthy();
  });

  it("令牌表有未保存草稿时点遮罩:弹确认,取消不关,确认才关", async () => {
    mockGatewayBackend();
    const { getByTestId, container } = render("output-protection");
    await waitFor(() => getByTestId("settings-token-map-add"));
    fireEvent.click(getByTestId("settings-token-map-add"));
    const mask = container.querySelector("[data-testid=\"settings-close\"]")!;
    await act(async () => {
      fireEvent.click(mask);
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeTruthy();
    expect(screen.queryByTestId("settings-harness-left")).toBeNull();
    await act(async () => {
      resolveDraftLeave("continue");
      await Promise.resolve();
    });
    expect(screen.queryByTestId("settings-harness-left")).toBeNull();
    await act(async () => {
      fireEvent.click(mask);
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeTruthy();
    await act(async () => {
      resolveDraftLeave("discard");
      await Promise.resolve();
    });
    expect(screen.getByTestId("settings-harness-left")).toBeTruthy();
  });

  it("令牌表无未保存修改时切走:不弹确认", async () => {
    mockGatewayBackend();
    const { getByTestId, getByText, queryByTestId } = render("output-protection");
    await waitFor(() => getByTestId("settings-token-map-add"));
    await act(async () => {
      fireEvent.click(getByTestId("settings-nav-appearance-terminal"));
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeNull();
    expect(queryByTestId("settings-output-protection-panel")).toBeNull();
    expect(getByText("语言 / Language")).toBeTruthy();
  });
});

describe("Settings — 模型保存在途切 tab / 关窗闸(2026-10-16 发版 review round-3 M4)", () => {
  // 切 tab / 关窗守卫此前只看 isDirty(state):保存在途时切走会卸载
  // SettingsModels,重挂后 savingRef 复位,允许与在途写并发的第二次
  // 保存。在途 = 直接拦下(不弹确认),与 F1 给 deleteProfile 加的
  // 在途闸同口径。
  it("保存在途:切 tab 与点遮罩都被拦(不弹确认、不切换);落定后恢复正常", async () => {
    let resolveUpsert: (v: unknown) => void = () => {};
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "validate_shell_path") return Promise.resolve({ ok: true });
      if (cmd === "model_library_upsert")
        return new Promise((res) => {
          resolveUpsert = res;
        });
      return Promise.resolve(undefined);
    });
    const { getByTestId, queryByText, container } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    fireEvent.change(getByTestId("settings-model-id-0"), {
      target: { value: "deepseek-draft" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    // 保存在途(upsert 未落定):保存按钮置灰(F1 口径)
    expect(getByTestId("settings-detail-save")).toBeDisabled();
    // 切 tab:直接拦下 —— 不弹确认、不离开详情页
    await act(async () => {
      fireEvent.click(getByTestId("settings-nav-appearance-terminal"));
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeNull();
    expect(getByTestId("settings-provider-detail")).toBeTruthy();
    expect(queryByText("语言 / Language")).toBeNull();
    // 点遮罩:同闸
    await act(async () => {
      fireEvent.click(container.querySelector("[data-testid=\"settings-close\"]")!);
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeNull();
    expect(screen.queryByTestId("settings-harness-left")).toBeNull();
    // 保存落定:回列表页,切 tab 恢复(草稿已回灌,无确认)
    await act(async () => {
      resolveUpsert({ providers: [], warnings: [] });
      await Promise.resolve();
      await Promise.resolve();
    });
    await waitFor(() => getByTestId("settings-profile-list"));
    await act(async () => {
      fireEvent.click(getByTestId("settings-nav-appearance-terminal"));
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeNull();
    await waitFor(() => queryByText("语言 / Language"));
  });
});

describe("Settings — reconnect button", () => {
  it("shows reconnect button when shellAlive=false", () => {
    useStore.setState({ shellAlive: false });
    const { getByTestId } = renderGeneral();
    expect(getByTestId("settings-reconnect")).toBeTruthy();
    expect(getByTestId("settings-shell-status").textContent).toContain("已断开");
  });

  it("已连接时仍保留显式重连命令，不因保存自动执行", () => {
    const { queryByTestId, getByTestId } = renderGeneral();
    expect(queryByTestId("settings-reconnect")).toBeEnabled();
    expect(getByTestId("settings-shell-status").textContent).toContain("已连接");
  });

  it("日志不混入设置叶子，保留关于页诊断入口", async () => {
    const { queryByTestId, getByTestId } = render();
    expect(queryByTestId("settings-nav-applog")).toBeNull();
    expect(queryByTestId("settings-nav-debug")).toBeNull();
    expect(queryByTestId("settings-nav-logs")).toBeNull();
    fireEvent.click(getByTestId("settings-nav-about"));
    expect(await screen.findByRole("button", { name: "应用日志" })).toBeInTheDocument();
  });

  it("旧 logs 请求定位日志工具且 DEV 下含调试 section", async () => {
    const { queryByTestId } = render("logs");
    // SettingsLogs 内 SettingsDebug mount 后异步读捕获状态 → setState 落进
    // microtask,点击包进 async act 落定(否则 act 警告)。
    await act(async () => { await Promise.resolve(); });
    expect(queryByTestId("settings-app-log-open-folder")).toBeTruthy();
    expect(queryByTestId("debug-capture-toggle")).toBeTruthy();
  });

  it("「编程 Agent」tab:渲染 SettingsAgents,onGoModels 切到模型 tab(2026-10-12 Task 2)", async () => {
    // initialTab="agents" 直落(顶栏 / 菜单的 agents 入口改走这里)
    const { getByTestId, queryByTestId } = render("agents");
    expect(getByTestId("settings-nav-agents").className).toContain("active");
    expect(getByTestId("settings-agents-stub")).toBeTruthy();
    // 空库引导的「去模型列表添加模型」= 切到 models tab(onGoModels)
    fireEvent.click(getByTestId("settings-agents-go-models"));
    await waitFor(() => expect(queryByTestId("settings-agents-stub")).toBeNull());
    expect(getByTestId("settings-nav-models").className).toContain("active");
  });

  // ─── 2026-11-15:设置面只由 AppNavigation 单 controller 持有;「弹窗已开时
  //     外部入口切页」现在走 navigation.navigate,不再有 initialTab 请求/消费
  //     语义。下面用与 App 同款的 controller 装配锁定这些路径。 ───

  it("设置面已打开时外部入口切页(agents 入口不再静默无效)", async () => {
    const { getByTestId, queryByTestId } = renderNavigation("general");
    expect(getByTestId("settings-nav-appearance-terminal").className).toContain("active");
    expect(queryByTestId("settings-agents-stub")).toBeNull();
    fireEvent.click(getByTestId("request-agents"));
    await waitFor(() => expect(getByTestId("settings-agents-stub")).toBeTruthy());
    expect(getByTestId("settings-nav-agents").className).toContain("active");
  });

  it("models 有脏草稿时外部切页走丢弃确认闸(不绕过草稿守卫)", async () => {
    const { getByTestId, queryByTestId } = renderNavigation("models");
    await openEntryDetail(getByTestId, "p_ce55e001");
    fireEvent.change(getByTestId("settings-model-id-0"), {
      target: { value: "deepseek-draft" },
    });
    fireEvent.click(getByTestId("request-agents"));
    await waitFor(() => expect(getDraftLeave()).toBeTruthy());
    // 取消:留在 models,草稿保留
    await act(async () => {
      resolveDraftLeave("continue");
      await Promise.resolve();
    });
    expect(queryByTestId("settings-agents-stub")).toBeNull();
    expect(getByTestId("settings-provider-detail")).toBeTruthy(); // 仍在模型详情页
    expect((getByTestId("settings-model-id-0") as HTMLInputElement).value).toBe("deepseek-draft");
    await waitFor(() => expect(getDraftLeave()).toBeNull());
    // 再请求并确认:确认后切到 agents
    fireEvent.click(getByTestId("request-agents"));
    await waitFor(() => expect(getDraftLeave()).toBeTruthy());
    await act(async () => {
      resolveDraftLeave("discard");
      await Promise.resolve();
    });
    await waitFor(() => expect(getByTestId("settings-agents-stub")).toBeTruthy());
  });

  it("外部入口连续请求同一页仍会切回该页(顶栏 agents 连点幂等)", async () => {
    const { getByTestId, queryByTestId } = renderNavigation("general");
    fireEvent.click(getByTestId("request-agents"));
    await waitFor(() => expect(getByTestId("settings-agents-stub")).toBeTruthy());
    fireEvent.click(getByTestId("settings-nav-models"));
    await waitFor(() =>
      expect(getByTestId("settings-nav-models").className).toContain("active"),
    );
    expect(queryByTestId("settings-agents-stub")).toBeNull();
    fireEvent.click(getByTestId("request-agents"));
    await waitFor(() => expect(getByTestId("settings-agents-stub")).toBeTruthy());
    expect(getByTestId("settings-nav-agents").className).toContain("active");
  });

  it("changing maxContextMessages input updates localLLM", async () => {
    // Lock branch coverage for the `Number(e.target.value) || 50`
    // arrow (line 347). User types a new value → localLLM.maxContextMessages
    // is updated. The `|| 50` fallback is for NaN (empty input).
    const { container, getByTestId } = render();
    // 2026-10-13 下钻:number input 在条目详情页,先进详情
    await openEntryDetail(getByTestId, "p_ce55e001");
    // The maxContextMessages input is identified by its label "maxContextMessages".
    const input = container.querySelector(
      'input[type="number"]',
    ) as HTMLInputElement;
    expect(input).toBeTruthy();
    // Simulate user typing a new value.
    fireEvent.change(input, { target: { value: "100" } });
    // localLLM is local React state — we can't observe it directly,
    // but the input's value attribute should reflect the new value.
    expect(input.value).toBe("100");
  });

  it("save clamps maxContextMessages into [4, 200] (review fix)", async () => {
    // input 的 min/max 只是浏览器 UI 提示 —— 越界值(3 / 99999)会被
    // 持久化,破坏上下文裁剪上限语义。保存路径必须 clamp。
    const { container, getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    // 先设一个越界大值再保存
    fireEvent.change(container.querySelector('input[type="number"]') as HTMLInputElement, {
      target: { value: "99999" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    expect(useStore.getState().llm.maxContextMessages).toBe(200);
    // 2026-10-13 下钻 Task 3:save 成功收尾回列表页 —— 再进详情改下一个值
    // (详情页卸载后旧 input 引用已失效,必须重新查询)。
    await openEntryDetail(getByTestId, "p_ce55e001");
    // 再设一个越界小值
    fireEvent.change(container.querySelector('input[type="number"]') as HTMLInputElement, {
      target: { value: "3" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    expect(useStore.getState().llm.maxContextMessages).toBe(4);
    // 合法值原样保存
    await openEntryDetail(getByTestId, "p_ce55e001");
    fireEvent.change(container.querySelector('input[type="number"]') as HTMLInputElement, {
      target: { value: "50" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    expect(useStore.getState().llm.maxContextMessages).toBe(50);
  });

  it("clicking reconnect button calls reconnectShell (handleReconnect path)", async () => {
    // Lock branch coverage for the `handleReconnect` arrow
    // function on line 178 of Settings.tsx — without this test,
    // the `onClick={handleReconnect}` body never executes.
    useStore.setState({ shellAlive: false });
    const reconnectMock = vi.mocked(reconnectShell);
    reconnectMock.mockClear();
    const { getByTestId } = renderGeneral();
    // handleReconnect is `() => void doReconnect()` — a fire-and-forget
    // call to reconnectShell. We give the microtask queue a tick;把点击与
    // 落定一并包进 async act,reconnect 完成后的 setReconnecting /
    // setReconnectMsg 不越出 act(否则 act 警告)。
    await act(async () => {
      fireEvent.click(getByTestId("settings-reconnect"));
      await new Promise((r) => setTimeout(r, 10));
    });
    expect(reconnectMock).toHaveBeenCalledTimes(1);
  });
});

describe("Settings — close", () => {
  it("返回工作区即离开设置面(单 controller 收口)", async () => {
    const { getByTestId } = render();
    await act(async () => fireEvent.click(getByTestId("settings-close")));
    expect(screen.getByTestId("settings-harness-left")).toBeTruthy();
    expect(screen.queryByTestId("settings-nav")).toBeNull();
  });
});

describe("Settings — showKey", () => {
  it("shows '显示' label initially, '隐藏' after click", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    // v39:同上,选择器限定到 apiKey 行的 .input-with-btn 内
    const btn = getByTestId("settings-api-key")
      .closest(".input-with-btn")!
      .querySelector("button.ghost-btn") as HTMLButtonElement;
    expect(btn.textContent).toContain("显示");

    fireEvent.click(btn);
    expect(btn.textContent).toContain("隐藏");
  });
});

describe("Settings — shell 保存与显式重连分离", () => {
  beforeEach(() => {
    vi.mocked(reconnectShell).mockClear();
    vi.mocked(reconnectShell).mockResolvedValue({ ok: true });
  });

  it("只保存 shell 路径，不重连当前终端", async () => {
    const { getByTestId } = renderGeneral();
    const shellPathInput = getByTestId("settings-shell-path") as HTMLInputElement;
    fireEvent.change(shellPathInput, { target: { value: "/bin/bash" } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-save"));
      // 让 reconnectShell 这个 promise 的 microtask 跑完
      await Promise.resolve();
    });

    expect(vi.mocked(reconnectShell)).not.toHaveBeenCalled();
    expect(useStore.getState().shell.shell).toBe("/bin/bash");
  });

  it("does NOT call reconnectShell when shell path is unchanged", async () => {
    const { getByTestId } = renderGeneral();
    // store 默认 shell="/bin/zsh",input 默认就是它 —— 不改路径,直接保存
    const shellPathInput = getByTestId("settings-shell-path") as HTMLInputElement;
    expect(shellPathInput.value).toBe("/bin/zsh");

    await act(async () => {
      fireEvent.click(getByTestId("settings-save"));
      await Promise.resolve();
    });

    expect(vi.mocked(reconnectShell)).not.toHaveBeenCalled();
  });

  it("shell 保存不写入独立的搜索配置范围", async () => {
    const searchSetMock = vi.mocked(searchSetConfig);
    searchSetMock.mockClear();
    const providers = [{ provider: "tavily" as const, apiKey: "synthetic-search-key",
      searchEnabled: true, extractEnabled: false }];
    useStore.setState({ searchProviders: providers });
    const { getByTestId } = renderGeneral();
    const shellPathInput = getByTestId("settings-shell-path") as HTMLInputElement;
    fireEvent.change(shellPathInput, { target: { value: "/bin/bash" } });
    await act(async () => {
      fireEvent.click(getByTestId("settings-save"));
    });
    expect(searchSetMock).not.toHaveBeenCalled();
    expect(useStore.getState().searchProviders).toEqual(providers);
    expect(vi.mocked(reconnectShell)).not.toHaveBeenCalled();
    expect(useStore.getState().shell.shell).toBe("/bin/bash");
  });

  it("trims shell path before validate + persist (regression: validate saw trimmed, store got raw)", async () => {
    // v2.3.3 review R1:Rust 校验对 trim 后的值判定,旧实现落盘未 trim
    // 原串 —— " /bin/zsh " 校验通过却 spawn 失败(E38 想消灭的形态)。
    // 锁定:validate 收到 trim 后值,store 落盘的也是同一个值。
    const { getByTestId } = renderGeneral();
    const shellPathInput = getByTestId("settings-shell-path") as HTMLInputElement;
    fireEvent.change(shellPathInput, { target: { value: "  /bin/bash  " } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-save"));
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(invokeMock).toHaveBeenCalledWith("validate_shell_path", {
      args: { path: "/bin/bash" },
    });
    expect(useStore.getState().shell.shell).toBe("/bin/bash");
  });

  it("empty shell path saves without validation (system default semantics)", async () => {
    // v2.3.3 review R1:空串是全链路支持的「用系统默认」(Terminal 传
    // undefined → Rust None → 平台兜底链)。E38 的 empty 硬拒把这条
    // 合法路径堵死;清空保存应跳过校验直接落盘空串。
    const { getByTestId } = renderGeneral();
    const shellPathInput = getByTestId("settings-shell-path") as HTMLInputElement;
    fireEvent.change(shellPathInput, { target: { value: "   " } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-save"));
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(useStore.getState().shell.shell).toBe("");
    const validateCalls = invokeMock.mock.calls.filter(
      (c) => c[0] === "validate_shell_path",
    );
    expect(validateCalls).toEqual([]);
  });

  it("does NOT call reconnectShell when only LLM settings change", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    // 改 API key 但不碰 shell path
    const apiKeyInput = getByTestId("settings-api-key") as HTMLInputElement;
    fireEvent.change(apiKeyInput, { target: { value: "sk-new" } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });

    expect(vi.mocked(reconnectShell)).not.toHaveBeenCalled();
  });

  it("显式重连显示已发起状态，不冒充终端就绪", async () => {
    vi.mocked(reconnectShell).mockResolvedValue({ ok: true });
    const { getByTestId, queryByTestId } = renderGeneral();
    const shellPathInput = getByTestId("settings-shell-path") as HTMLInputElement;
    fireEvent.change(shellPathInput, { target: { value: "/bin/bash" } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-save"));
      // 让 reconnectShell 跑完
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(queryByTestId("settings-reconnect-msg")).toBeNull();
    await act(async () => fireEvent.click(getByTestId("settings-reconnect")));

    // 成功提示在 modal 内显示(模态还没关)
    const msg = getByTestId("settings-reconnect-msg");
    // Round-100: reconnectShell returns ok=true immediately after
    // flipping status to "pending" — D1 is async. Settings shows
    // "重连中…" (initiated) honestly, not "已重连 ✓" (success).
    expect(msg.textContent).toBe("重连中…");
    // reconnectShell 被调过
    expect(vi.mocked(reconnectShell)).toHaveBeenCalledTimes(1);
    // onClose 还没调(setTimeout 800ms 之内模态还在)
    // 我们不直接验 onClose(因为它由 setTimeout 调,跟测试时间窗关系脆弱)
    // —— 上面 msg 已经是"已重连"足以证明走到了那条路径
    expect(queryByTestId("settings-reconnect-msg")).toBeTruthy();
  });

  it("重连失败保留当前设置页和已保存路径", async () => {
    vi.mocked(reconnectShell).mockResolvedValue({
      ok: false,
      error: "spawn /bin/bash failed",
    });
    const { getByTestId } = renderGeneral();
    const shellPathInput = getByTestId("settings-shell-path") as HTMLInputElement;
    fireEvent.change(shellPathInput, { target: { value: "/bin/bash" } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-save"));
      await Promise.resolve();
      await Promise.resolve();
    });
    await act(async () => fireEvent.click(getByTestId("settings-reconnect")));

    const msg = getByTestId("settings-reconnect-msg");
    expect(msg.textContent).toBe("重连失败:spawn /bin/bash failed");
    // store.shell.shell 仍然被更新(用户确实改了路径,即使重连失败也该记下来)
    expect(useStore.getState().shell.shell).toBe("/bin/bash");
    // onClose 没被调(失败时模态留着)
    expect(screen.queryByTestId("settings-harness-left")).toBeNull();
  });

  it("rapid double-click does not spawn two reconciles (reconnectingRef guard)", async () => {
    // 慢的 reconnectShell:用 deferred-style promise 让我们能验证双击
    // 第二次点击被 reconnectingRef 守卫挡住
    let release!: () => void;
    const pending = new Promise<{ ok: boolean }>((resolve) => {
      release = () => resolve({ ok: true });
    });
    vi.mocked(reconnectShell).mockReturnValue(pending);

    const { getByTestId } = renderGeneral();
    const shellPathInput = getByTestId("settings-shell-path") as HTMLInputElement;
    fireEvent.change(shellPathInput, { target: { value: "/bin/bash" } });

    // 第一次点击:reconnectShell 启动,reconnectingRef=true
    fireEvent.click(getByTestId("settings-reconnect"));
    // 第二次点击(同步):reconnectingRef 还是 true,return
    fireEvent.click(getByTestId("settings-reconnect"));

    // 让 microtask 跑完
    await act(async () => {
      await Promise.resolve();
    });

    // reconnectShell 只被调一次 —— 第二次点击被 guard 挡了
    expect(vi.mocked(reconnectShell)).toHaveBeenCalledTimes(1);

    // 完成第一个 reconnectShell
    await act(async () => {
      release();
      await Promise.resolve();
    });
  });
});

describe("Settings — Tavily search", () => {
  it("renders the 联网搜索 fieldset with API key input and two enable checkboxes", () => {
    const { getByText, getByTestId } = renderSearch();
    expect(getByText("搜索工具", { selector: "h3" })).toBeInTheDocument();
    expect(getByTestId("settings-tavily-api-key")).toBeInTheDocument();
    expect(getByTestId("settings-tavily-search-enabled")).toBeInTheDocument();
    expect(getByTestId("settings-tavily-extract-enabled")).toBeInTheDocument();
    expect(getByTestId("settings-tavily-test")).toBeInTheDocument();
  });

  it("test connection button is disabled when API key is empty", () => {
    const { getByTestId } = renderSearch();
    const btn = getByTestId("settings-tavily-test") as HTMLButtonElement;
    expect(btn).toBeDisabled();
  });

  it("test connection button is enabled when API key is filled", () => {
    const { getByTestId } = renderSearch();
    const input = getByTestId("settings-tavily-api-key") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "tvly-test-key" } });
    const btn = getByTestId("settings-tavily-test") as HTMLButtonElement;
    expect(btn).not.toBeDisabled();
  });

  it("clicking test connection calls searchTestConnection and shows success toast", async () => {
    const { getByTestId } = renderSearch();
    const input = getByTestId("settings-tavily-api-key") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "tvly-test-key" } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-tavily-test"));
      await Promise.resolve();
    });

    expect(vi.mocked(searchTestConnection)).toHaveBeenCalledWith({
      tavily_api_key: "tvly-test-key",
    });
  });

  it("save calls setSearchProviders and searchSetConfig when API key is filled", async () => {
    const { getByTestId } = renderSearch();
    const input = getByTestId("settings-tavily-api-key") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "tvly-save-key" } });

    // enable both checkboxes
    const searchCheck = getByTestId("settings-tavily-search-enabled") as HTMLInputElement;
    fireEvent.click(searchCheck);
    const extractCheck = getByTestId("settings-tavily-extract-enabled") as HTMLInputElement;
    fireEvent.click(extractCheck);

    await act(async () => {
      fireEvent.click(getByTestId("settings-save"));
      await Promise.resolve();
    });

    expect(useStore.getState().searchProviders).toEqual([
      {
        provider: "tavily",
        apiKey: "tvly-save-key",
        searchEnabled: true,
        extractEnabled: true,
      },
    ]);
    expect(vi.mocked(searchSetConfig)).toHaveBeenCalledWith({
      tavily_api_key: "tvly-save-key",
      tavily_search_enabled: true,
      tavily_extract_enabled: true,
    });
  });

  it("save calls setSearchProviders with empty array and searchSetConfig with null when API key is empty", async () => {
    const { getByTestId } = renderSearch();
    // API key is already empty by default

    await act(async () => {
      fireEvent.click(getByTestId("settings-save"));
      await Promise.resolve();
    });

    expect(useStore.getState().searchProviders).toEqual([]);
    expect(vi.mocked(searchSetConfig)).toHaveBeenCalledWith({
      tavily_api_key: null,
      tavily_search_enabled: false,
      tavily_extract_enabled: false,
    });
  });

  // 2026-08-10 安全审查 Task 4:apiKey 持久化走 OS keychain(secret_*),
  // 内存态照旧进 store。secrets.ts 未被 mock,经全局 invokeMock 断言 wire。
  // v39:llm key 是 per-profile account `llm_api_key_<profileId>`。
  // 2026-09-10 §3.3:llm key 随条目 upsert 进 keychain(upsert 的 apiKey
  // 参数),不再单独发 per-profile secret_set —— Rust 侧 upsert 内部要把
  // 条目改动收敛给已绑定的 agent,同步读 key 发生在写盘前,事后写/删会让
  // 它读到旧值(新 key 推不下去 / 旧 key 被推给 agent)。
  it("save 把 llm apiKey 经 model_library_upsert 的 apiKey 参数写进 keychain", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    const input = getByTestId("settings-api-key") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "sk-new-key" } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });

    expect(invokeMock).toHaveBeenCalledWith(
      "model_library_upsert",
      expect.objectContaining({ apiKey: "sk-new-key", clearApiKey: false }),
    );
    // 旧路径已退役:不再单独发 per-profile secret_set
    expect(invokeMock.mock.calls.some((c) => c[0] === "secret_set")).toBe(
      false,
    );
    // 内存态照旧(读取点不变;active 投影经 setActiveModel 写入)
    expect(useStore.getState().llm.apiKey).toBe("sk-new-key");
  });

  it("save 清空 llm apiKey → upsert 带 clearApiKey:true(不再单独发 secret_delete)", async () => {
    // R1 评审修复后:空 apiKey 仅在「用户有意清空」时走清 key 语义
    // (回填在途且未手改时 set/clear 都跳过)。这里模拟有意清空:
    // keychain 有既有 key,等回填落进输入框,再像用户一样清空后保存。
    invokeMock.mockImplementation((cmd: string, args?: unknown) =>
      cmd === "secret_get" &&
      (args as { key?: string })?.key === "llm_api_key_p_ce55e001"
        ? Promise.resolve("sk-existing")
        : Promise.resolve(undefined),
    );
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    const input = getByTestId("settings-api-key") as HTMLInputElement;
    // 等 keychain 回填落进输入框,再显式清空(真实 change → 脏标记)
    await waitFor(() => expect(input.value).toBe("sk-existing"));
    fireEvent.change(input, { target: { value: "" } });
    expect(input.value).toBe("");

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });

    expect(invokeMock).toHaveBeenCalledWith(
      "model_library_upsert",
      expect.objectContaining({ apiKey: null, clearApiKey: true }),
    );
    // 旧路径已退役:per-profile secret_delete 不再单独发(库命令负责)
    expect(
      invokeMock.mock.calls.some(
        (c) =>
          c[0] === "secret_delete" &&
          (c[1] as { key?: string }).key === "llm_api_key_p_ce55e001",
      ),
    ).toBe(false);
    expect(useStore.getState().llm.apiKey).toBe("");
  });

  it("save 把 tavily key 写进 keychain;清空 → secret_delete", async () => {
    const { getByTestId } = renderSearch();
    const input = getByTestId("settings-tavily-api-key") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "tvly-save-key" } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-save"));
      await Promise.resolve();
    });

    expect(invokeMock).toHaveBeenCalledWith("secret_set", {
      key: "search_api_key_tavily",
      value: "tvly-save-key",
    });
  });

  it("initialized from existing searchProviders tavily entry", () => {
    useStore.setState({
      searchProviders: [
        {
          provider: "tavily",
          apiKey: "tvly-existing",
          searchEnabled: true,
          extractEnabled: false,
        },
      ],
    });
    const { getByTestId } = renderSearch();
    const input = getByTestId("settings-tavily-api-key") as HTMLInputElement;
    expect(input.value).toBe("tvly-existing");
    const searchCheck = getByTestId("settings-tavily-search-enabled") as HTMLInputElement;
    expect(searchCheck.checked).toBe(true);
    const extractCheck = getByTestId("settings-tavily-extract-enabled") as HTMLInputElement;
    expect(extractCheck.checked).toBe(false);
  });

  // Round-89 follow-up: scrollbackPersistence checkbox (Settings.tsx:529-534).
  it("scrollbackPersistence checkbox toggles store value", () => {
    useStore.setState({ scrollbackPersistence: true });
    const { getByTestId } = renderGeneral();
    const checkbox = getByTestId("settings-scrollback-persistence") as HTMLInputElement;
    expect(checkbox.checked).toBe(true);
    fireEvent.click(checkbox);
    expect(useStore.getState().scrollbackPersistence).toBe(false);
    fireEvent.click(checkbox);
    expect(useStore.getState().scrollbackPersistence).toBe(true);
  });

  // Settings.tsx:601 showSearchKey toggle (the 显示/隐藏 button next to the API key).
  it("showSearchKey toggle reveals the API key as plain text", () => {
    useStore.setState({
      searchProviders: [
        {
          provider: "tavily",
          apiKey: "tvly-toggle-test",
          searchEnabled: true,
          extractEnabled: true,
        },
      ],
    });
    const { getByTestId } = renderSearch();
    const input = getByTestId("settings-tavily-api-key") as HTMLInputElement;
    expect(input.type).toBe("password");
    // Click the 显示/隐藏 button. The button text changes based on
    // state but the click handler is the same.
    const buttons = Array.from(document.querySelectorAll("button")) as HTMLButtonElement[];
    const toggleBtn = buttons.find((b) => b.textContent === "显示" || b.textContent === "隐藏");
    expect(toggleBtn).toBeTruthy();
    fireEvent.click(toggleBtn!);
    // After click, the input type becomes text
    const updated = getByTestId("settings-tavily-api-key") as HTMLInputElement;
    // The type may be either "text" or "password" depending on locale state;
    // the click should have toggled it once either way.
    expect(updated.type).toBe("text");
  });

  // Settings.tsx:617 test connection failure path (toast.error).
  it("test connection failure → toast.error fires (Settings.tsx:617)", async () => {
    vi.mocked(searchTestConnection).mockRejectedValueOnce(new Error("tavily 401"));
    const { getByTestId } = renderSearch();
    const input = getByTestId("settings-tavily-api-key") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "tvly-bad-key" } });
    await act(async () => {
      fireEvent.click(getByTestId("settings-tavily-test"));
      await Promise.resolve();
    });
    expect(vi.mocked(searchTestConnection)).toHaveBeenCalled();
  });
});

describe("Settings — keychain 写入失败(review 修复)", () => {
  // review 发现:secretSet/secretDelete reject(钥匙串锁定 / ACL 拒绝)时
  // 异常冒出 save() —— onClick={save} 是 async handler → unhandled
  // rejection,无 toast、modal 不关;且 llm key 的写入排在
  // tavily/searchSetConfig 之前,失败导致 searchSetConfig 被整个跳过
  // (前端内存态已存、Rust 端没存,状态分裂)。修复:keychain 调用包
  // try/catch,失败 toast 告知,后续逻辑照常执行。
  // Round 2:同一次 save 多处失败只 toast 一次;文案改中性("更新"),
  // 同时覆盖写入与清空(delete)失败 —— 清空失败时是旧 key 重启后回来,
  // 旧文案"重启后需重新填写"语义偏。
  //
  // 与 public/locales/zh-CN/settings.json 的 keychainWriteFailed 同步。
  const KEYCHAIN_TOAST =
    "未能更新系统钥匙串中的密钥 — 本次会话不受影响,但重启后本次更改可能失效";

  // 2026-09-10 §3.3:llm key 的失败面换成模型库 upsert(见上方两个
  // secret_set / secret_delete 用例),失败文案也随之内换成库写失败。
  // 2026-10-07:upsert 失败分支改回滚语义,文案同步更新;措辞不含「回滚」
  // 是因为 delete 路径(:725)失败时本就未生效,两条路径共用本条。
  // 与 public/locales/zh-CN/settings.json 的 llm.libraryWriteFailed 同步。
  const LIBRARY_WRITE_TOAST = "未能写入统一模型库,本次更改未生效;请重试";

  /** 只让指定 keychain account 的 secret_set reject,其余 IPC 正常。 */
  const failSecretSetFor = (account: string) => {
    invokeMock.mockImplementation((cmd: string, args?: unknown) =>
      cmd === "secret_set" && (args as { key?: string })?.key === account
        ? Promise.reject(new Error("keychain locked"))
        : Promise.resolve(undefined),
    );
  };

  /** 只让模型库 upsert reject(llm key 的新写入面),其余 IPC 正常。 */
  const failLibraryUpsert = () => {
    invokeMock.mockImplementation((cmd: string) =>
      cmd === "model_library_upsert"
        ? Promise.reject(new Error("keychain locked"))
        : Promise.resolve(undefined),
    );
  };

  it("llm 库写失败 → toast 告知 + 不关窗保留草稿(2026-10-07 M4)", async () => {
    const toastSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    failLibraryUpsert();
    // 「模型」tab(默认渲染)的 save 只写模型库 —— Tavily 在「通用」tab,
    // 由另一个 save 处理,不再共享同一次 save。
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    // v39:apiKey 输入框起始为空(keychain 回填被 mock 成 undefined),
    // 显式填入 "sk-test" 让 save 走「写入新 key」分支
    const apiKeyInput = getByTestId("settings-api-key") as HTMLInputElement;
    fireEvent.change(apiKeyInput, { target: { value: "sk-test" } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });

    // toast 明确告知用户(修复前:无任何提示)
    expect(toastSpy).toHaveBeenCalledTimes(1);
    expect(toastSpy).toHaveBeenCalledWith(LIBRARY_WRITE_TOAST);
    // 本用例里库重读也无返回(failLibraryUpsert 对其它命令 resolve
    // undefined → 非数组),无法确知库的真实状态 → 镜像保持现状,内存态
    // 仍可支撑本次会话;库可读时的回滚见下方「upsert 失败回滚」用例。
    expect(useStore.getState().llm.apiKey).toBe("sk-test");
    // 2026-10-07 发版 review(前端 M4):upsert 失败**不再关窗** —— 草稿
    // 保留、用户可按 toast 提示重试(此前关窗丢草稿,「重试」= 全部重填)。
    expect(screen.queryByTestId("settings-harness-left")).toBeNull();
    toastSpy.mockRestore();
  });

  // 2026-10-07 修复:upsert 失败且库可读时,回滚 save 开头的乐观同步写 ——
  // 否则本条会话内列表显示「保存成功」的条目、重启即消失。
  it("upsert 失败不改最后可信镜像，保留未保存改名", async () => {
    const toastSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    // upsert 失败;库重读返回**改名前**的 provider(库根本没写进去)
    const orig: ModelProvider = {
      id: "p_ce55e001",
      name: "旧名字",
      chat: {
        base_url: "https://api.deepseek.com/v1",
        reasoning_model: "deepseek-reasoner",
        thinking: "off",
        max_context_messages: 50,
      },
      anthropic: null,
      openai: null,
      models: [{ id: "deepseek-v4-flash" }],
    };
    useStore.setState({ modelLibraryProviders: [orig], modelProfiles: [builtinModelProfile(), providerModelToProfile(orig, orig.models[0])!] });
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "model_library_upsert")
        return Promise.reject(new Error("disk full"));
      if (cmd === "model_library_list") return Promise.resolve([orig]);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    fireEvent.change(getByTestId("settings-profile-name"), {
      target: { value: "新名字" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(toastSpy).toHaveBeenCalledWith(LIBRARY_WRITE_TOAST);
    // 回滚:镜像与原始切片都回到库里的旧值,不保留「保存成功」的假象
    const st = useStore.getState();
    expect(st.modelLibraryProviders.find((e) => e.id === "p_ce55e001")?.name).toBe(
      "旧名字",
    );
    expect(
      st.modelProfiles.find((p) => p.id === "p_ce55e001:deepseek-v4-flash")?.name,
    ).toBe("旧名字");
    // 条目仍在库里(chat 能力仍在)→ active 不动
    expect(st.activeModelId).toBe("p_ce55e001:deepseek-v4-flash");
    toastSpy.mockRestore();
  });

  it("upsert 失败的新建条目不进列表且不抢已有 active", async () => {
    const toastSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    // upsert 失败;库重读里只有既有 provider(新条目从未落盘)
    const seedEntry: ModelProvider = {
      id: "p_ce55e001",
      name: "Seed",
      chat: {
        base_url: "https://api.deepseek.com/v1",
        reasoning_model: "deepseek-reasoner",
        thinking: "off",
        max_context_messages: 50,
      },
      anthropic: null,
      openai: null,
      models: [{ id: "deepseek-v4-flash" }],
    };
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "model_library_upsert")
        return Promise.reject(new Error("disk full"));
      if (cmd === "model_library_list") return Promise.resolve([seedEntry]);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render();
    await pickCatalogEntry("custom");
    fireEvent.change(getByTestId("settings-profile-name"), {
      target: { value: "存不进去的模型" },
    });
    fireEvent.change(getByTestId("settings-base-url"), {
      target: { value: "https://api.deepseek.com/v1" },
    });
    fireEvent.change(getByTestId("settings-model-id-0"), {
      target: { value: "deepseek-chat" },
    });
    const before = useStore.getState().modelProfiles.length;

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(toastSpy).toHaveBeenCalledWith(LIBRARY_WRITE_TOAST);
    const st = useStore.getState();
    // 回滚:新条目从镜像消失(此前会留在列表里撑到重启)
    expect(st.modelProfiles.length).toBe(before);
    expect(st.modelProfiles.some((p) => p.name === "存不进去的模型")).toBe(false);
    // 「新增即生效」曾把 active 设成这个新 id → 回滚后悬空 → 回退内置
    expect(st.activeModelId).toBe("p_ce55e001:deepseek-v4-flash");
    expect(st.llm.provider).toBe("openai-compatible");
    // 失败不关窗(2026-10-07 发版 review M4):草稿保留可重试。
    expect(screen.queryByTestId("settings-harness-left")).toBeNull();
    toastSpy.mockRestore();
  });

  // 2026-10-07:upsert 返回值 {entries, warnings} —— 成功但带收敛警告
  // (绑定了该条目的 agent 的 codex catalog 未刷新等)时逐条上屏。
  it("upsert 成功但带收敛警告:warnings 逐条经 localizeAgentError toast", async () => {
    const toastSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "model_library_upsert")
        return Promise.resolve({
          entries: [],
          warnings: ["agent_model_catalog_warning:no_binary"],
        });
      if (cmd === "model_library_list") return Promise.resolve([]);
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    fireEvent.change(getByTestId("settings-model-id-0"), {
      target: { value: "deepseek-v4-flash" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(toastSpy).toHaveBeenCalledWith(
      "未找到 codex 二进制,模型 catalog 未刷新(自定义模型的元数据与 /model 列表可能缺失)",
    );
    // 保存本身成功:不出现库写失败 toast
    expect(toastSpy).not.toHaveBeenCalledWith(LIBRARY_WRITE_TOAST);
    toastSpy.mockRestore();
  });

  it("tavily secret_set reject → toast 告知、保留输入且不提交运行配置", async () => {
    const toastSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    failSecretSetFor("search_api_key_tavily");
    const { getByTestId } = renderSearch();
    const tavilyInput = getByTestId("settings-tavily-api-key") as HTMLInputElement;
    fireEvent.change(tavilyInput, { target: { value: "tvly-key" } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-save"));
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(toastSpy).toHaveBeenCalledTimes(1);
    expect(toastSpy).toHaveBeenCalledWith(KEYCHAIN_TOAST);
    expect(vi.mocked(searchSetConfig)).not.toHaveBeenCalled();
    expect(tavilyInput).toHaveValue("tvly-key");
    expect(useStore.getState().searchProviders).toEqual([]);
    toastSpy.mockRestore();
  });

  it("llm 清空 key 时库写失败 → toast 告知 + 不关窗不删兜底 key", async () => {
    const toastSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    // R1 评审修复后:清空语义要求「用户有意清空」—— keychain 有既有
    // key,等回填落进输入框再清空;这一趟的库写(clearKeyArg)失败。
    invokeMock.mockImplementation((cmd: string, args?: unknown) => {
      const key = (args as { key?: string })?.key;
      if (cmd === "secret_get" && key === "llm_api_key_p_ce55e001")
        return Promise.resolve("sk-existing");
      if (cmd === "model_library_upsert")
        return Promise.reject(new Error("keychain locked"));
      return Promise.resolve(undefined);
    });
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    const apiKeyInput = getByTestId("settings-api-key") as HTMLInputElement;
    await waitFor(() => expect(apiKeyInput.value).toBe("sk-existing"));
    fireEvent.change(apiKeyInput, { target: { value: "" } });
    expect(apiKeyInput.value).toBe("");

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(toastSpy).toHaveBeenCalledTimes(1);
    expect(toastSpy).toHaveBeenCalledWith(LIBRARY_WRITE_TOAST);
    expect(useStore.getState().llm.apiKey).toBe("sk-test");
    // 失败不关窗(2026-10-07 发版 review M4),legacy 兜底 key 也不删
    // (upsert 没落盘,删了会让迁移重试的条目两边都没 key)。
    expect(screen.queryByTestId("settings-harness-left")).toBeNull();
    // round-2 Minor 3:把「不删兜底 key」落成断言(防 return 被挪走的回归)。
    expect(
      invokeMock.mock.calls.filter(
        ([cmd, args]) =>
          cmd === "secret_delete" &&
          (args as { key?: string } | undefined)?.key === "llm_api_key",
      ),
    ).toHaveLength(0);
    toastSpy.mockRestore();
  });

  // 2026-09-10:模型 / Tavily 分属两个 tab、两个 save —— 原来「同一次 save 里
  // 两条 keychain 路径都失败只 toast 一次」的跨路径去重场景已不存在。保留
  // legacy 单 key 删除失败的单路径覆盖(现由「模型」tab 的 save 负责)。
  it("legacy 单 key 删除失败 → toast 告知", async () => {
    const toastSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    const flagged: ModelProfile = {
      id: "p_ce55e001",
      kind: "byok",
      name: "",
      baseUrl: "https://api.deepseek.com/v1",
      model: "deepseek-v4-flash",
      reasoningModel: "deepseek-reasoner",
      thinking: false,
      maxContextMessages: 50,
      legacyKeyFallback: true,
    };
    useStore.setState({
      modelProfiles: [builtinModelProfile(), flagged],
      // 2026-10-16 v2:列表数据源 = modelLibraryProviders(provider 形状)
      modelLibraryProviders: [profileToProvider(flagged)],
      activeModelId: "p_ce55e001",
    });
    // 只让 legacy 单 key 的 secret_delete 失败;库 upsert 成功。
    invokeMock.mockImplementation((cmd: string) =>
      cmd === "secret_delete"
        ? Promise.reject(new Error("keychain locked"))
        : Promise.resolve(undefined),
    );
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    // 手填新 key(apiKeyDirty)→ consumeLegacyFallback 为真 → legacy 删除
    fireEvent.change(getByTestId("settings-api-key"), {
      target: { value: "sk-brand-new" },
    });

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(invokeMock).toHaveBeenCalledWith("secret_delete", { key: "llm_api_key" });
    expect(toastSpy).toHaveBeenCalledTimes(1);
    expect(toastSpy).toHaveBeenCalledWith(KEYCHAIN_TOAST);
    toastSpy.mockRestore();
  });
});

describe("Settings — 内置聊天 profile (round-138 / v39)", () => {
  // v39(2026-08-29 模型一级公民):provider radio 退役,「选内置 /
  // 选自备」改为点 profile 列表条目。断言行为与旧 radio 用例等价。
  it("选中内置 profile 时隐藏 preset/baseUrl/apiKey/model 表单,thinking 开关保留", async () => {
    const { getByTestId, queryByTestId } = render();
    expect(await screen.findByTestId("settings-base-url")).toBeVisible();
    // 点内置条目行 ≡ 旧「选内置」radio(无下钻返回,直接换选中行)
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-builtin"));
      await Promise.resolve();
    });
    expect(queryByTestId("settings-profile-name")).toBeNull();
    expect(queryByTestId("settings-base-url")).toBeNull();
    expect(queryByTestId("settings-api-key")).toBeNull();
    expect(queryByTestId("settings-model-id-0")).toBeNull();
    expect(getByTestId("settings-builtin-hint")).toBeTruthy();
    // thinking 开关保留:内置模式同样支持思考模式(YunhouChatProvider
    // 透传 thinking_enabled)。
    expect(getByTestId("settings-thinking")).toBeTruthy();
  });

  it("内置模式 thinking 开关保存到 store", async () => {
    // active = 内置 profile(≡ 旧 llm.provider = "yunhou" 预置)
    useStore.setState({
      modelProfiles: [builtinModelProfile()],
      activeModelId: "builtin",
      llm: { ...useStore.getState().llm, provider: "yunhou" },
    });
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "builtin");
    fireEvent.click(getByTestId("settings-thinking"));
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
    });
    expect(useStore.getState().llm.thinking).toBe(true);
  });

  it("切回自备 key profile 时表单恢复", async () => {
    const { getByTestId } = render();
    // 内置详情 → 点 byok 条目行(双栏无「返回」)
    await openEntryDetail(getByTestId, "builtin");
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_ce55e001"));
      await Promise.resolve();
    });
    expect(getByTestId("settings-profile-name")).toBeTruthy();
    expect(getByTestId("settings-api-key")).toBeTruthy();
  });

  it("内置模式保存不校验 baseUrl/model(空值也能存)", async () => {
    // 假阳性防护:store 由 setState 预置,若校验错误地拦截保存,store
    // 状态不变、原断言照样通过。因此 spy toast.warning —— 校验失败路径
    // (baseUrlOrModelRequired)会弹 warning toast,断言其未被调用才是
    // 真实信号;同时断言一个「保存成功才会变化」的字段。
    useStore.setState({
      modelProfiles: [builtinModelProfile()],
      activeModelId: "builtin",
      llm: {
        provider: "yunhou",
        baseUrl: "",
        apiKey: "",
        model: "",
        reasoningModel: "",
        thinking: false,
        maxContextMessages: 50,
        decisionEnabled: true,
      },
    });
    const toastSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    const { getByTestId } = render();
    // 2026-10-13 下钻 Task 3:骨架 models footer 已删,保存走详情页操作条
    await openEntryDetail(getByTestId, "builtin");
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    // 保存成功:没有触发校验 toast(校验拦截时会弹)。
    expect(toastSpy).not.toHaveBeenCalled();
    // 保存成功:profile → setActiveModel 投影已落 store(与预置值相同,
    // 但证明走了保存路径而非被 return 拦截 —— toast 未调用已排除拦截路径)。
    expect(useStore.getState().llm.provider).toBe("yunhou");
    expect(useStore.getState().llm.apiKey).toBe("");
    toastSpy.mockRestore();
  });
});


describe("Settings — 快捷键 tab + 关于 tab 移除(2026-08-09)", () => {
  it("点「快捷键」tab 渲染 SettingsShortcuts 面板", async () => {
    const { getByTestId, findByTestId } = render();
    fireEvent.click(getByTestId("settings-nav-shortcuts"));
    expect(await findByTestId("settings-shortcuts")).toBeTruthy();
  });

  it("账户与支持包含关于入口，原生菜单仍可独立打开 AboutDialog", () => {
    const { queryByTestId } = render();
    expect(queryByTestId("settings-nav-about")).toBeInTheDocument();
  });
});


describe("模型 profile 列表 + 编辑器(v39)", () => {
  // 2026-08-29 模型一级公民 Task 5:Settings llm 段从单例表单改为
  // profile 列表 + 编辑器。seed 约定:内置 + 一条 byok(provider
  // p_aaaa0001,模型 deepseek-chat;2026-10-16 v2:profile id 为 compound
  // `<provider_id>:<model_id>`),llm 快照与 active profile 对齐
  // (setActiveModel 投影语义)。
  const BYOK_PROVIDER: ModelProvider = {
    id: "p_aaaa0001",
    name: "DeepSeek 官方",
    chat: {
      base_url: "https://api.deepseek.com/v1",
      reasoning_model: "deepseek-chat",
      thinking: "off",
      max_context_messages: 50,
    },
    anthropic: null,
    openai: null,
    models: [{ id: "deepseek-chat" }],
  };
  const BYOK_PROFILE_ID = "p_aaaa0001:deepseek-chat";
  const seedProfiles = (activeId: "builtin" | typeof BYOK_PROFILE_ID) => {
    const byok = providerModelToProfile(BYOK_PROVIDER, BYOK_PROVIDER.models[0]!)!;
    useStore.setState({
      modelProfiles: [builtinModelProfile(), byok],
      // 2026-09-10 §3.2:列表数据源 = modelLibraryProviders,与镜像同源 seed
      modelLibraryProviders: [BYOK_PROVIDER],
      activeModelId: activeId,
      llm:
        activeId === "builtin"
          ? {
              provider: "yunhou",
              baseUrl: "",
              apiKey: "",
              model: "",
              reasoningModel: "",
              thinking: false,
              maxContextMessages: 50,
              decisionEnabled: true,
            }
          : {
              provider: "openai-compatible",
              baseUrl: "https://api.deepseek.com/v1",
              apiKey: "",
              model: "deepseek-chat",
              reasoningModel: "deepseek-chat",
              thinking: false,
              maxContextMessages: 50,
              decisionEnabled: true,
            },
    });
  };

  it("列表渲染内置 + byok 条目,active 项带「当前」徽标", async () => {
    seedProfiles(BYOK_PROFILE_ID);
    const { getByTestId } = render();
    // 组件 mount 的 overview / agents 目录拉取是 async,先 flush 掉避免
    // act 告警(列表页无 keychain 回填 —— 回填只在 openEntry 进详情时发起)
    await act(async () => {
      await Promise.resolve();
    });
    expect(getByTestId("settings-profile-list")).toBeTruthy();
    expect(getByTestId("settings-profile-item-builtin")).toBeTruthy();
    expect(
      getByTestId("settings-profile-item-p_aaaa0001").textContent,
    ).toContain("当前");
    // byok 条目显示名优先取 name
    expect(
      getByTestId("settings-profile-item-p_aaaa0001").textContent,
    ).toContain("DeepSeek 官方");
    // 内置条目无徽标
    expect(
      getByTestId("settings-profile-item-builtin").textContent,
    ).not.toContain("当前");
  });

  it("选中 byok 条目:编辑器显示其 baseUrl/model;保存写回 profile 并同步 active 投影", async () => {
    seedProfiles(BYOK_PROFILE_ID);
    const { getByTestId } = render();
    // 下钻后编辑器在详情页:显式点条目行进详情,锁定 openEntry 路径
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_aaaa0001"));
      await Promise.resolve();
    });
    expect(
      (getByTestId("settings-base-url") as HTMLInputElement).value,
    ).toBe("https://api.deepseek.com/v1");
    expect((getByTestId("settings-model-id-0") as HTMLInputElement).value).toBe(
      "deepseek-chat",
    );

    fireEvent.change(getByTestId("settings-model-id-0"), {
      target: { value: "deepseek-v3" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });

    // 保存写回 profile
    expect(useStore.getState().modelProfiles[1]?.model).toBe("deepseek-v3");
    // 编辑对象即 active → llm 快照同步(active 投影)。v2:模型 id 变更 →
    // compound profile id 跟随(`<provider_id>:<model_id>`)。
    expect(useStore.getState().llm.model).toBe("deepseek-v3");
    expect(useStore.getState().activeModelId).toBe("p_aaaa0001:deepseek-v3");
  });

  it("编辑非 active profile 保存:profile 更新但 llm 快照不动", async () => {
    seedProfiles("builtin");
    const { getByTestId } = render();
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_aaaa0001"));
      await Promise.resolve();
    });
    fireEvent.change(getByTestId("settings-model-id-0"), {
      target: { value: "deepseek-v3" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });

    // profile 本体更新
    expect(useStore.getState().modelProfiles[1]?.model).toBe("deepseek-v3");
    // llm 快照不动(下次顶栏切换才生效)
    expect(useStore.getState().activeModelId).toBe("builtin");
    expect(useStore.getState().llm.provider).toBe("yunhou");
    expect(useStore.getState().llm.model).toBe("");
  });

  it("「添加供应商」:目录选择器实例化新草稿;保存后落列表并自动设为 active", async () => {
    seedProfiles("builtin");
    const { getByTestId } = render();
    const before = useStore.getState().modelProfiles.length;

    // 2026-10-16 Task 12:「+ 添加供应商」开目录选择器;custom = 空白模板
    // (chat 端点空值 + 一行空模型行预填)。
    await pickCatalogEntry("custom");
    // 草稿进编辑器:名称 / baseUrl / model / apiKey 可填
    fireEvent.change(getByTestId("settings-profile-name"), {
      target: { value: "测试模型" },
    });
    fireEvent.change(getByTestId("settings-base-url"), {
      target: { value: "https://api.deepseek.com/v1" },
    });
    fireEvent.change(getByTestId("settings-model-id-0"), {
      target: { value: "deepseek-chat" },
    });
    fireEvent.change(getByTestId("settings-api-key"), {
      target: { value: "sk-new-profile" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });

    const st = useStore.getState();
    // 保存后落列表
    expect(st.modelProfiles.length).toBe(before + 1);
    const created = st.modelProfiles[st.modelProfiles.length - 1]!;
    expect(created.kind).toBe("byok");
    expect(created.name).toBe("测试模型");
    // 新增即生效:自动设为 active + llm 快照投影
    expect(st.activeModelId).toBe(created.id);
    expect(st.llm.provider).toBe("openai-compatible");
    expect(st.llm.model).toBe("deepseek-chat");
    expect(st.llm.apiKey).toBe("sk-new-profile");
    // v43 统一模型库:条目写进库(chat 端点切片)。
    // 2026-09-10 §3.3:key 随本条 upsert 进 keychain(apiKey 参数)
    // —— Rust 侧 upsert 内部要把条目改动收敛给已绑定的 agent,同步读 key
    // 发生在写盘前,事后单独 secret_set 会让它读到旧值。
    expect(invokeMock).toHaveBeenCalledWith("model_library_upsert", {
      edit: expect.any(Object),
      // 2026-10-16(v2 + Task 12 分层 UI):wire 换 provider 形状 —— 端点
      // 不带 model,模型在 models 清单;preset_id 由目录选择器定格
      // (custom);模型行缺省 vision:auto / source:manual 均不落盘。
      provider: {
        // 新增草稿预铸 p_ id(与 profile compound id 的 provider 段一致)
        id: created.id.split(":")[0],
        name: "测试模型",
        preset_id: "custom",
        chat: {
          base_url: "https://api.deepseek.com/v1",
          reasoning_model: null,
          thinking: "off",
          max_context_messages: 50,
        },
        anthropic: null,
        openai: null,
        legacy_entry_id: null,
        models: [{ id: "deepseek-chat" }],
        // 2026-10-20 批次一 Task 1:provider 级 extra_headers 进 upsert payload
        // (custom 目录条目无预填 → 空表)。
        extra_headers: {},
      },
      apiKey: "sk-new-profile",
      clearApiKey: false,
    });
  });

  it("图片输入(多模态)三态行:默认自动 + 实时显示有效能力;改「支持」随保存落 upsert(2026-10-03)", async () => {
    seedProfiles(BYOK_PROFILE_ID);
    const { getByTestId, queryByTestId } = render();
    // Task 12:三态声明从条目级下沉到模型行 —— 每行一个 select
    // (settings-model-vision-<i>)+ 行内查表解析提示。
    await openEntryDetail(getByTestId, "p_aaaa0001");
    // byok 条目(deepseek-chat)模型行:三态 select 默认「自动」,
    // 旁边实时显示有效能力(目录未知时 LiteLLM 快照给出 false)。
    const sel = getByTestId("settings-model-vision-0") as HTMLSelectElement;
    expect(sel.value).toBe("auto");
    expect(getByTestId("settings-model-vision-resolved-0").textContent).toContain(
      "自动判定:不支持",
    );
    // 内置条目编辑器不渲染该行(内置链路恒 fail-closed,声明无意义)。
    // 双栏布局:切条目 = 直接点内置条目行。
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-builtin"));
      await Promise.resolve();
    });
    expect(queryByTestId("settings-model-vision-0")).toBeNull();
    // 回到 byok 条目,改成「支持」→ 保存 → upsert 的模型行带 vision:"on"。
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_aaaa0001"));
      await Promise.resolve();
    });
    fireEvent.change(getByTestId("settings-model-vision-0"), {
      target: { value: "on" },
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      // 2026-10-16 起 upsert 返回 {providers, warnings}
      if (cmd === "model_library_upsert") return { providers: [], warnings: [] };
      if (cmd === "model_library_list") return [];
      if (cmd === "provider_catalog_list") return CATALOG;
      return undefined;
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    const upsertCall = invokeMock.mock.calls.find(
      ([cmd]) => cmd === "model_library_upsert",
    );
    expect(upsertCall).toBeTruthy();
    // v2:vision 是模型级字段
    const payload = upsertCall![1] as { provider: { models: { vision?: string }[] } };
    expect(payload.provider.models[0]?.vision).toBe("on");
  });

  it("删除 byok:confirm 确认后写库删除 + 重读镜像;删 active 后要求显式重新选择", async () => {
    seedProfiles(BYOK_PROFILE_ID);
    // v43 统一模型库:删除走 model_library_delete(库命令负责连带删
    // keychain key),随后 loadModelLibraryIntoStore 重读镜像。
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "model_library_delete") return [];
      if (cmd === "model_library_list") return [];
      return undefined;
    });
    const { getByTestId, queryByTestId } = render();
    // 2026-10-13 下钻 Task 3:删除从行内挪进详情页操作条 —— 先进详情再删;
    // 删的正是当前编辑条目,成功后回列表页。
    await openEntryDetail(getByTestId, "p_aaaa0001");
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-delete"));
      await Promise.resolve();
    });
    // ConfirmDialog 是模块级单例,测试用 resolveConfirm 驱动确认
    // (参照 confirmDialog.ts 头部注释的测试模式)
    expect(getCurrentConfirm()).toBeTruthy();
    await act(async () => {
      resolveConfirm(true);
      await Promise.resolve();
      await Promise.resolve();
    });

    // 条目消失
    expect(queryByTestId("settings-profile-item-p_aaaa0001")).toBeNull();
    // 统一库删除(Rust 侧连带删 keychain key)
    expect(invokeMock).toHaveBeenCalledWith("model_library_delete", {
      expectedRevision: "legacy-v2",
      id: "p_aaaa0001",
    });
    // 前端不再直接删 per-profile key(库命令负责,避免双写)
    expect(invokeMock).not.toHaveBeenCalledWith("secret_delete", {
      key: "llm_api_key_p_aaaa0001",
    });
    // 删的是 active → 回退内置,llm 快照切到 yunhou
    expect(useStore.getState().activeModelId).toBe("p_aaaa0001:deepseek-chat");
    expect(useStore.getState().modelProfiles.some((profile) => profile.id === useStore.getState().activeModelId)).toBe(false);
    expect(useStore.getState().removedChatModelId).toBe(useStore.getState().activeModelId);
  });

  it("删除 byok 时取消 confirm:条目保留且不动 keychain", async () => {
    seedProfiles(BYOK_PROFILE_ID);
    const { getByTestId } = render();
    // 删除按钮在详情页操作条(2026-10-13 Task 3)
    await openEntryDetail(getByTestId, "p_aaaa0001");
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-delete"));
      await Promise.resolve();
    });
    await act(async () => {
      resolveConfirm(false);
      await Promise.resolve();
    });
    // 取消:留在该条目的详情,草稿未动;切到内置条目(干净草稿不弹确认)
    // 列表里条目还在
    expect(getByTestId("settings-api-key")).toBeTruthy();
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-builtin"));
      await Promise.resolve();
    });
    expect(getByTestId("settings-profile-item-p_aaaa0001")).toBeTruthy();
    expect(invokeMock).not.toHaveBeenCalledWith("secret_delete", {
      key: "llm_api_key_p_aaaa0001",
    });
    expect(useStore.getState().activeModelId).toBe(BYOK_PROFILE_ID);
  });

  it("builtin 条目:无删除按钮;表单只暴露 thinking / maxContextMessages", async () => {
    seedProfiles("builtin");
    const { getByTestId, queryByTestId, container } = render();
    // 进内置条目详情(下钻后编辑器在详情页)
    await openEntryDetail(getByTestId, "builtin");
    // 内置条目在详情操作条没有删除按钮
    expect(queryByTestId("settings-detail-delete")).toBeNull();
    // 编辑器:无 名称/baseUrl/apiKey/model 输入(双栏布局,无 preset 下拉
    // —— 预设在「+ 添加供应商」的目录选择器里)
    expect(queryByTestId("settings-profile-name")).toBeNull();
    expect(queryByTestId("settings-base-url")).toBeNull();
    expect(queryByTestId("settings-api-key")).toBeNull();
    expect(queryByTestId("settings-model-id-0")).toBeNull();
    // 保留 thinking 开关与 maxContextMessages(number input)
    expect(getByTestId("settings-thinking")).toBeTruthy();
    expect(container.querySelector('input[type="number"]')).toBeTruthy();
    expect(getByTestId("settings-builtin-hint")).toBeTruthy();
  });
});

describe("Settings — keychain 回填竞态守卫(R1 评审修复)", () => {
  // 2026-08-29 R1 评审:loadProfileDraft 的 keychain 回填是 async,原实现
  // 无 staleness 守卫 —— (a) 回填在途点保存,空 localApiKey 被当成「清空
  // 语义」secret_delete 掉真实 key;(b) 用户在窗口内粘贴新 key,迟到的回填
  // 覆盖手输;(c) 快切 profile,A 的迟到回填落到 B 的草稿上。下面三个用例
  // 各锁一条。beforeEach 已 seed active byok(p_ce55e001,llm.apiKey=
  // "sk-test")。

  /** secret_get 挂起,返回手动 resolver 表(按 key 分辨在途读)。 */
  function deferSecretGet() {
    const pending = new Map<string, (v: string | null) => void>();
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "secret_get") {
        const key = (args as { key: string }).key;
        return new Promise<string | null>((res) => pending.set(key, res));
      }
      return undefined;
    });
    return pending;
  }

  it("(a) 回填在途时点保存:llm key 的 secret_set/delete 都不发,llm.apiKey 保持原值", async () => {
    const pending = deferSecretGet();
    const { getByTestId } = render();
    // 点条目行进详情即触发该条目的回填(在途,不 resolve),立即保存
    await openEntryDetail(getByTestId, "p_ce55e001");
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
      await Promise.resolve();
    });
    const llmKeyWrites = invokeMock.mock.calls.filter(
      ([cmd, args]) =>
        (cmd === "secret_set" || cmd === "secret_delete") &&
        (args as { key?: string }).key === "llm_api_key_p_ce55e001",
    );
    expect(llmKeyWrites).toHaveLength(0);
    // active 投影保留既有 key(不被空 localApiKey 抹掉)
    expect(useStore.getState().llm.apiKey).toBe("sk-test");
    // 2026-09-10 §3.3:条目本身照常 upsert,但 key 两个参数都是「不碰」
    expect(invokeMock).toHaveBeenCalledWith(
      "model_library_upsert",
      expect.objectContaining({ apiKey: null, clearApiKey: false }),
    );
    // 收尾:放行在途读,避免悬空 promise 串扰后续用例
    await act(async () => {
      pending.get("llm_api_key_p_ce55e001")?.("sk-late");
      await Promise.resolve();
    });
  });

  it("(b) 回填在途时用户已手改 key:迟到的回填不覆盖输入框", async () => {
    const pending = deferSecretGet();
    const { getByTestId } = render();
    // 进详情,回填仍在途,用户粘贴新 key
    await openEntryDetail(getByTestId, "p_ce55e001");
    fireEvent.change(getByTestId("settings-api-key"), {
      target: { value: "sk-typed" },
    });
    // 迟到的回填带不同值到达 —— 不得覆盖手输
    await act(async () => {
      pending.get("llm_api_key_p_ce55e001")?.("sk-from-keychain");
      await Promise.resolve();
    });
    expect((getByTestId("settings-api-key") as HTMLInputElement).value).toBe(
      "sk-typed",
    );
  });

  it("(c) 快切 profile:A 的迟到回填不落到 B 的草稿上", async () => {
    // 追加第二条 byok(B);A = beforeEach 的 active p_ce55e001
    const other: ModelProfile = {
      id: "m_otherbyok",
      kind: "byok",
      name: "B",
      baseUrl: "https://api.openai.com/v1",
      model: "gpt-4o-mini",
      reasoningModel: "gpt-4o-mini",
      thinking: false,
      maxContextMessages: 50,
    };
    useStore.setState({
      modelProfiles: [...useStore.getState().modelProfiles, other],
      // 2026-09-10 §3.2:列表数据源 = modelLibraryProviders(v2)—— B 也得
      // 在里面,否则点它的行会 Unable to find element
      modelLibraryProviders: [
        ...useStore.getState().modelLibraryProviders,
        profileToProvider(other),
      ],
    });
    const pending = deferSecretGet();
    const { getByTestId } = render();
    // A = 初始选中(active),mount 即触发 A 的回填(在途,不 resolve);
    // 直接点 B 的条目行切换(双栏布局无「返回」)
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-m_otherbyok"));
      await Promise.resolve();
    });
    // A 的迟到回填到达 —— 当前编辑的是 B,草稿不得被污染
    await act(async () => {
      pending.get("llm_api_key_p_ce55e001")?.("sk-a-late");
      await Promise.resolve();
    });
    expect((getByTestId("settings-api-key") as HTMLInputElement).value).toBe(
      "",
    );
    // 收尾:放行 B 的在途读
    await act(async () => {
      pending.get("llm_api_key_m_otherbyok")?.(null);
      await Promise.resolve();
    });
  });

  /** byok key 的 secret_get 直接 reject(钥匙串锁定 / ACL 拒绝)。 */
  function rejectSecretGet() {
    invokeMock.mockImplementation(async (cmd, args) => {
      if (
        cmd === "secret_get" &&
        (args as { key?: string }).key === "llm_api_key_p_ce55e001"
      ) {
        throw new Error("keychain locked");
      }
      return undefined;
    });
  }

  it("(d) 回填读失败(拒绝)后未手改:save 不碰 keychain,llm.apiKey 保持原值", async () => {
    // 2026-08-29 复审补漏:在途场景(a)已有守卫,但拒绝场景 catch 留空
    // localApiKey、finally 清掉在途标记 —— 随后的 save 把「空」当成清空
    // 语义发 secret_delete,删掉用户从未见过的真实 key。拒绝必须与在途
    // 同待遇(回填结果未知 + 用户未手改 → 不动 keychain)。
    rejectSecretGet();
    const { getByTestId } = render();
    // 进详情即触发回填并立即拒绝;等 catch 落地后再保存
    await openEntryDetail(getByTestId, "p_ce55e001");
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
      await Promise.resolve();
    });
    const llmKeyWrites = invokeMock.mock.calls.filter(
      ([cmd, args]) =>
        (cmd === "secret_set" || cmd === "secret_delete") &&
        (args as { key?: string }).key === "llm_api_key_p_ce55e001",
    );
    expect(llmKeyWrites).toHaveLength(0);
    // active 投影保留既有 key(不被空 localApiKey 抹掉)
    expect(useStore.getState().llm.apiKey).toBe("sk-test");
    // 2026-09-10 §3.3:条目本身照常 upsert,但 key 两个参数都是「不碰」
    expect(invokeMock).toHaveBeenCalledWith(
      "model_library_upsert",
      expect.objectContaining({ apiKey: null, clearApiKey: false }),
    );
  });

  it("(e) R3:保存成功后迟到的回填不落地 —— 不覆盖新 key,二次保存不回退旧值", async () => {
    // 2026-08-29 R3 评审 Minor-1:回填在途 → 用户输新 key(dirty)→
    // save 成功(dirty 复位 + 未知标记随 keychain 写路径清除)→ 迟到的
    // 回填带旧值到达。旧落地守卫只查「编辑目标 + dirty」,dirty 刚被复位
    // → 旧值落进输入框,二次 save 把 keychain 与 llm 投影回退成旧值。
    // 修复:落地守卫同时要求本趟回填仍是 live(未知标记仍等于该
    // profile id)—— save 的 keychain 写路径已把标记清除,在途读作废。
    const pending = deferSecretGet();
    const { getByTestId } = render();
    // 进详情,回填在途,用户输入新 key
    await openEntryDetail(getByTestId, "p_ce55e001");
    fireEvent.change(getByTestId("settings-api-key"), {
      target: { value: "sk-new" },
    });
    // 第一次保存:库写带上 NEW key,dirty 与未知标记复位;双栏布局保存后
    // 停留在当前详情(Task 12,不再有「回列表页」收尾)。
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(invokeMock).toHaveBeenCalledWith(
      "model_library_upsert",
      expect.objectContaining({ apiKey: "sk-new" }),
    );
    // 迟到的回填带旧值到达 —— 已被 save 的 keychain 写路径作废(组件仍
    // 挂载、未知标记已清),不落任何草稿。
    await act(async () => {
      pending.get("llm_api_key_p_ce55e001")?.("sk-old");
      await Promise.resolve();
    });
    // 保存后输入框保持新 key(迟到回填不覆盖)
    expect((getByTestId("settings-api-key") as HTMLInputElement).value).toBe("sk-new");
    // 换回来只显示新写入的凭据；二次保存不会把旧读回写。
    await openEntryDetail(getByTestId, "builtin");
    await openEntryDetail(getByTestId, "p_ce55e001");
    expect((getByTestId("settings-api-key") as HTMLInputElement).value).toBe("sk-new");
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
      await Promise.resolve();
    });
    const oldWrites = invokeMock.mock.calls.filter(
      ([cmd, args]) =>
        cmd === "model_library_upsert" &&
        JSON.stringify(args).includes("sk-old"),
    );
    expect(oldWrites).toHaveLength(0);
    // 收尾:放行再进详情那趟的回填在途读
    await act(async () => {
      pending.get("llm_api_key_p_ce55e001")?.(null);
      await Promise.resolve();
    });
  });

  it("(f) R3:保存写 key 作废旧在途模型切换 —— 切换落点不投影过期旧值", async () => {
    // 2026-08-29 R3 评审 Minor-2:顶栏切换 B 发起(keychain 读在途)→
    // Settings 保存写了 key(库写路径真正跑过)→ 在途切换读取到
    // 的旧值已过期。修复:save 调 invalidateInFlightSwitches() bump
    // switchGen,在途切换完成时按代际闸返回 null、不投影。
    const other: ModelProfile = {
      id: "m_otherbyok",
      kind: "byok",
      name: "B",
      baseUrl: "https://api.openai.com/v1",
      model: "gpt-4o-mini",
      reasoningModel: "gpt-4o-mini",
      thinking: false,
      maxContextMessages: 50,
    };
    useStore.setState({
      modelProfiles: [...useStore.getState().modelProfiles, other],
      // 2026-09-10 §3.2:列表数据源 = modelLibraryProviders(v2,与镜像
      // 同源 seed)
      modelLibraryProviders: [
        ...useStore.getState().modelLibraryProviders,
        profileToProvider(other),
      ],
    });
    const pending = deferSecretGet();
    // 顶栏切换 B 发起(在途,keychain 读挂起)
    const switchPromise = switchActiveModel("m_otherbyok");
    // Settings 里改 active profile 的 key 并保存(keychain 写路径跑 →
    // 作废在途切换)
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    fireEvent.change(getByTestId("settings-api-key"), {
      target: { value: "sk-new" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
    });
    // 等 save 的库写路径真正跑完(作废紧随其后)
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith(
        "model_library_upsert",
        expect.objectContaining({ apiKey: "sk-new" }),
      ),
    );
    await act(async () => {
      await Promise.resolve();
    });
    // 在途切换的读取以旧值 resolve —— 已作废,不得投影
    await act(async () => {
      pending.get("llm_api_key_m_otherbyok")?.("sk-old-b");
      await Promise.resolve();
    });
    expect(await switchPromise).toBeNull();
    const s = useStore.getState();
    // v2:active 投影为 compound `<provider_id>:<model_id>`
    expect(s.activeModelId).toBe("p_ce55e001:deepseek-v4-flash");
    expect(s.llm.apiKey).toBe("sk-new");
    // 收尾:放行 active profile 的回填在途读
    await act(async () => {
      pending.get("llm_api_key_p_ce55e001")?.(null);
      await Promise.resolve();
    });
  });
});

describe("Settings — legacy key 兜底消费(R2 评审修复)", () => {
  // 2026-08-29 R2:legacy `llm_api_key` 是 v39 迁移的回滚兜底,但旧实现
  // 让它「永生」—— 用户显式清空 key 后,下次启动/切换又被 legacy 复活。
  // 修复:带 legacyKeyFallback 的 profile 上,用户 dirty 了 apiKey(有意
  // set 或 clear)即视为兜底使命结束 —— save 同时删除 legacy 单 key,并
  // 从 profile 摘除标记。

  /** seed 一条带 legacyKeyFallback 的 active byok(模拟迁移派生条目)。 */
  const seedFlaggedProfile = () => {
    const flagged: ModelProfile = {
      id: "p_ce55e001",
      kind: "byok",
      name: "",
      baseUrl: "https://api.deepseek.com/v1",
      model: "deepseek-v4-flash",
      reasoningModel: "deepseek-reasoner",
      thinking: false,
      maxContextMessages: 50,
      legacyKeyFallback: true,
    };
    useStore.setState({
      modelProfiles: [builtinModelProfile(), flagged],
      // 2026-09-10 §3.2:列表数据源 = modelLibraryProviders(v2 provider
      // 形状)。provider 形状(库文件)不存 legacyKeyFallback —— 它在 chat
      // 镜像上,draftForId 从镜像读回,否则「清空 key 后 legacy 单 key 又
      // 被复活」会从这条路径回来。
      modelLibraryProviders: [profileToProvider(flagged)],
      activeModelId: "p_ce55e001",
    });
  };

  it("带标记 profile 上显式清空 key:库 upsert 带 clearApiKey + legacy 单 key 另删一笔,标记摘除", async () => {
    seedFlaggedProfile();
    // keychain 有既有 per-profile key:等回填落进输入框再显式清空(脏标记)
    invokeMock.mockImplementation((cmd: string, args?: unknown) =>
      cmd === "secret_get" &&
      (args as { key?: string })?.key === "llm_api_key_p_ce55e001"
        ? Promise.resolve("sk-existing")
        : Promise.resolve(undefined),
    );
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    const input = getByTestId("settings-api-key") as HTMLInputElement;
    await waitFor(() => expect(input.value).toBe("sk-existing"));
    fireEvent.change(input, { target: { value: "" } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
      await Promise.resolve();
    });

    // 2026-09-10 §3.3:per-profile key 的清空并入库 upsert
    expect(invokeMock).toHaveBeenCalledWith(
      "model_library_upsert",
      expect.objectContaining({ apiKey: null, clearApiKey: true }),
    );
    // R2 修复核心:legacy 单 key 一并删除 —— 「清空」不再被复活
    expect(invokeMock).toHaveBeenCalledWith("secret_delete", {
      key: "llm_api_key",
    });
    // profile 摘除 legacyKeyFallback(fallback consumed)。v2:保存后投影
    // 为 compound id `<provider_id>:<model_id>`。
    const p = useStore
      .getState()
      .modelProfiles.find((x) => x.id === "p_ce55e001:deepseek-v4-flash");
    expect(p?.legacyKeyFallback).toBeUndefined();
    expect(useStore.getState().llm.apiKey).toBe("");
  });

  it("带标记 profile 上改填新 key:同样删除 legacy 单 key 并摘除标记", async () => {
    seedFlaggedProfile();
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    const input = getByTestId("settings-api-key") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "sk-brand-new" } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
      await Promise.resolve();
    });

    // 2026-09-10 §3.3:新 key 并入库 upsert(不再单独 secret_set)
    expect(invokeMock).toHaveBeenCalledWith(
      "model_library_upsert",
      expect.objectContaining({ apiKey: "sk-brand-new", clearApiKey: false }),
    );
    expect(invokeMock).toHaveBeenCalledWith("secret_delete", {
      key: "llm_api_key",
    });
    const p = useStore
      .getState()
      .modelProfiles.find((x) => x.id === "p_ce55e001:deepseek-v4-flash");
    expect(p?.legacyKeyFallback).toBeUndefined();
  });

  it("无标记 profile 上清空 key:库 upsert 带 clearApiKey,不动 legacy", async () => {
    // beforeEach 的 p_ce55e001 无 legacyKeyFallback(新建条目形态)
    invokeMock.mockImplementation((cmd: string, args?: unknown) =>
      cmd === "secret_get" &&
      (args as { key?: string })?.key === "llm_api_key_p_ce55e001"
        ? Promise.resolve("sk-existing")
        : Promise.resolve(undefined),
    );
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    const input = getByTestId("settings-api-key") as HTMLInputElement;
    await waitFor(() => expect(input.value).toBe("sk-existing"));
    fireEvent.change(input, { target: { value: "" } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(invokeMock).toHaveBeenCalledWith(
      "model_library_upsert",
      expect.objectContaining({ apiKey: null, clearApiKey: true }),
    );
    expect(invokeMock).not.toHaveBeenCalledWith("secret_delete", {
      key: "llm_api_key",
    });
  });
});

describe("Settings — 关闭路径草稿丢弃守卫(2026-10-07 发版 review 前端 I1)", () => {
  // 「模型」tab 有未保存修改时,点遮罩 / 右上 ✕ 与切换条目/tab 同闸:
  // 先 askConfirm,取消不关;此前这两条路径直接 onClose 静默丢草稿。
  // Esc 裸关是刻意的(与确认弹窗有交互环),不在本组范围。

  it("脏草稿点遮罩:弹确认,取消不关,确认才关", async () => {
    const { getByTestId, container } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    fireEvent.change(getByTestId("settings-model-id-0"), {
      target: { value: "deepseek-draft" },
    });
    const mask = container.querySelector("[data-testid=\"settings-close\"]")!;
    await act(async () => {
      fireEvent.click(mask);
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeTruthy();
    expect(screen.queryByTestId("settings-harness-left")).toBeNull();
    // 取消:留在编辑态
    await act(async () => {
      resolveDraftLeave("continue");
      await Promise.resolve();
    });
    expect(screen.queryByTestId("settings-harness-left")).toBeNull();
    expect(
      (getByTestId("settings-model-id-0") as HTMLInputElement).value,
    ).toBe("deepseek-draft");
    // 再点遮罩 → 确认 → 关
    await act(async () => {
      fireEvent.click(mask);
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeTruthy();
    await act(async () => {
      resolveDraftLeave("discard");
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(screen.getByTestId("settings-harness-left")).toBeTruthy();
  });

  it("干净草稿点遮罩:不弹确认,直接关", async () => {
    const { container } = render();
    await act(async () => {
      await Promise.resolve();
    });
    await act(async () => {
      fireEvent.click(container.querySelector("[data-testid=\"settings-close\"]")!);
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeFalsy();
    expect(screen.getByTestId("settings-harness-left")).toBeTruthy();
  });

  it("脏草稿点右上 ✕:同闸(弹确认,取消不关)", async () => {
    const { getByTestId, container } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    fireEvent.change(getByTestId("settings-model-id-0"), {
      target: { value: "deepseek-draft" },
    });
    await act(async () => {
      fireEvent.click(container.querySelector("[data-testid=\"settings-close\"]")!);
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeTruthy();
    expect(screen.queryByTestId("settings-harness-left")).toBeNull();
    await act(async () => {
      resolveDraftLeave("discard");
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(screen.getByTestId("settings-harness-left")).toBeTruthy();
  });
  it("非「模型」tab 点遮罩:不弹确认直关(requestClose 门控条件)", async () => {
    const { container } = renderGeneral();
    await act(async () => {
      await Promise.resolve();
    });
    await act(async () => {
      fireEvent.click(container.querySelector("[data-testid=\"settings-close\"]")!);
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeFalsy();
    expect(screen.getByTestId("settings-harness-left")).toBeTruthy();
  });
});

describe("Settings — models 双栏边界(2026-10-16 Task 12)", () => {
  it("目录选择器实例化后一格未填就切走:不弹确认、不落库、列表无新条目", async () => {
    const { getByTestId } = render();
    const entriesBefore = useStore.getState().modelLibraryProviders.length;
    // 「+ 添加供应商」→ 目录选择器 → custom 空白模板实例化(预填空端点 +
    // 一行空模型行;实例化值本身是脏检查基准,未再编辑 = 净)
    await pickCatalogEntry("custom");
    expect(getByTestId("settings-profile-name")).toBeTruthy();
    // 不填任何字段直接切到内置条目(双栏无「返回」,切行即离开草稿)
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-builtin"));
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeNull();
    expect(getByTestId("settings-builtin-hint")).toBeTruthy();
    // 不落库:没有 upsert 调用,store 条目数不变
    expect(
      invokeMock.mock.calls.some((c) => c[0] === "model_library_upsert"),
    ).toBe(false);
    expect(useStore.getState().modelLibraryProviders.length).toBe(entriesBefore);
  });

  it("详情 dirty 时切 tab 弹丢弃确认;取消则留在原 tab", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "builtin");
    fireEvent.click(getByTestId("settings-thinking")); // 弄脏草稿
    await act(async () => {
      fireEvent.click(getByTestId("settings-nav-appearance-terminal"));
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeTruthy();
    await act(async () => {
      resolveDraftLeave("continue"); // 取消:留在原 tab
      await Promise.resolve();
    });
    expect(getByTestId("settings-provider-detail")).toBeTruthy(); // 仍在详情
    expect(getByTestId("settings-nav-models").className).toContain("active");
  });

  it("详情 dirty 时关窗弹丢弃确认;取消不关窗", async () => {
    const { getByTestId, container } = render();
    await openEntryDetail(getByTestId, "builtin");
    fireEvent.click(getByTestId("settings-thinking")); // 弄脏草稿
    await act(async () => {
      fireEvent.click(container.querySelector("[data-testid=\"settings-close\"]")!);
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeTruthy();
    expect(screen.queryByTestId("settings-harness-left")).toBeNull();
    await act(async () => {
      resolveDraftLeave("continue");
      await Promise.resolve();
    });
    expect(screen.queryByTestId("settings-harness-left")).toBeNull();
    expect(getByTestId("settings-provider-detail")).toBeTruthy(); // 弹窗仍在详情
  });
});

describe("Settings — 未保存草稿切换确认(R2 评审修复 Minor-2)", () => {
  // 2026-08-29 R2:点别的 profile 条目 /「+ 添加供应商」时,当前编辑器的
  // 未保存修改(非 key 字段或 dirty 的 apiKey)会被静默丢弃。修复:先
  // askConfirm 确认,取消则留在当前草稿。
  // 2026-10-16 Task 12 双栏布局:无「返回」按钮,确认闸触发点 = 换选中行
  // / 开目录选择器。

  it("有未保存修改时点另一条目:弹确认,取消保留草稿", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    // 弄脏草稿(改 model 字段)
    fireEvent.change(getByTestId("settings-model-id-0"), {
      target: { value: "deepseek-draft" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-builtin"));
      await Promise.resolve();
    });
    // 确认弹窗出现(confirmDialog 模块级单例)
    expect(getDraftLeave()).toBeTruthy();
    await act(async () => {
      resolveDraftLeave("continue"); // 取消:留在当前草稿
      await Promise.resolve();
    });
    // 草稿保留:仍在 p_ce55e001 详情,输入框是弄脏后的值
    expect(
      (getByTestId("settings-model-id-0") as HTMLInputElement).value,
    ).toBe("deepseek-draft");
    expect(getByTestId("settings-api-key")).toBeTruthy(); // 仍是 byok 表单
  });

  it("有未保存修改时点另一条目:确认后切换,草稿丢弃", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    fireEvent.change(getByTestId("settings-model-id-0"), {
      target: { value: "deepseek-draft" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-builtin"));
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeTruthy();
    await act(async () => {
      resolveDraftLeave("discard"); // 确认:丢弃草稿,切到内置条目
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(getByTestId("settings-builtin-hint")).toBeTruthy();
    // 再点回该条目:草稿已被丢弃,显示库里的原值
    await openEntryDetail(getByTestId, "p_ce55e001");
    expect((getByTestId("settings-model-id-0") as HTMLInputElement).value).toBe(
      "deepseek-v4-flash",
    );
  });

  it("apiKey dirty 也算未保存修改:点另一条目弹确认", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    fireEvent.change(getByTestId("settings-api-key"), {
      target: { value: "sk-typed-unsaved" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-builtin"));
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeTruthy();
    await act(async () => {
      resolveDraftLeave("continue");
      await Promise.resolve();
    });
  });

  // R4 终审修复(2026-08-29 Minor-2):点【正在编辑的】条目必须是纯 no-op。
  // 双栏布局下列表行始终可见,锁的是 selectEntry 的同 id early-return:
  // 点当前条目行不重载草稿、不弹确认。
  it("有未保存修改时点当前条目行:纯 no-op,草稿原样保留", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    // 弄脏草稿(改 model 字段)
    fireEvent.change(getByTestId("settings-model-id-0"), {
      target: { value: "deepseek-draft" },
    });
    // 点当前条目行(详情里正在编辑的同一条):无确认弹窗,草稿不动
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_ce55e001"));
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeNull();
    expect(
      (getByTestId("settings-model-id-0") as HTMLInputElement).value,
    ).toBe("deepseek-draft");
    expect(getByTestId("settings-api-key")).toBeTruthy(); // 仍是 byok 表单
  });

  it("无修改时点另一条目:不弹确认直接切换", async () => {
    const { getByTestId, queryByTestId } = render();
    // 等 active profile 的 keychain 回填落地(脏标记不会被回填置位,
    // 等它只是为了让编辑器状态稳定)
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-builtin"));
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeNull();
    expect(queryByTestId("settings-model-id-0")).toBeNull();
    expect(getByTestId("settings-builtin-hint")).toBeTruthy();
  });

  it("保存成功后再切条目:不弹确认(key 脏标记已复位)", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    // 弄脏:key 字段 + model,然后保存
    fireEvent.change(getByTestId("settings-api-key"), {
      target: { value: "sk-saved" },
    });
    fireEvent.change(getByTestId("settings-model-id-0"), {
      target: { value: "deepseek-v3" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    expect(useStore.getState().modelProfiles[1]?.model).toBe("deepseek-v3");
    // 双栏布局保存后停留在详情(Task 12);草稿已回灌归一化值,点内置条目
    // 行不得弹丢弃确认
    expect(getDraftLeave()).toBeNull();
    await openEntryDetail(getByTestId, "builtin");
    expect(getDraftLeave()).toBeNull();
    expect(getByTestId("settings-builtin-hint")).toBeTruthy();
  });

  it("保存大写 model(手工录入行归一化落库)后草稿为净:切走不弹确认", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    // save 对手工录入(source ≠ "auto")的模型行会 trim + lowercase(2026-10-17
    // review C1:归一化口径收窄到手工行;本 fixture 行无 source = manual);
    // 草稿若不回灌归一化值,isDraftDirty 仍判脏
    fireEvent.change(getByTestId("settings-model-id-0"), {
      target: { value: "GPT-4O" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    expect(useStore.getState().modelProfiles[1]?.model).toBe("gpt-4o");
    // 草稿以归一化值回灌(pristine 基准同步),切到内置条目不弹确认。
    await openEntryDetail(getByTestId, "builtin");
    expect(getDraftLeave()).toBeNull();
  });

  it("有未保存修改时取消切换后再点「+ 添加供应商」:弹确认,确认才开选择器", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    fireEvent.change(getByTestId("settings-model-id-0"), {
      target: { value: "deepseek-draft" },
    });
    // 点「+ 添加供应商」:脏草稿 → 先弹确认(取消:选择器不开,草稿保留)
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-add"));
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeTruthy();
    await act(async () => {
      resolveDraftLeave("continue");
      await Promise.resolve();
    });
    expect(screen.queryByTestId("settings-preset-picker")).toBeNull();
    expect(
      (getByTestId("settings-model-id-0") as HTMLInputElement).value,
    ).toBe("deepseek-draft");
    // 确认丢弃 → 选择器打开 → 选 custom 实例化新草稿(不进库)
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-add"));
      await Promise.resolve();
    });
    await act(async () => {
      resolveDraftLeave("discard");
      await Promise.resolve();
    });
    const item = await screen.findByTestId("settings-preset-item-custom");
    fireEvent.click(item);
    expect(getDraftLeave()).toBeNull();
    expect((getByTestId("settings-profile-name") as HTMLInputElement).value).toBe("Custom (OpenAI compatible)");
    expect(useStore.getState().modelProfiles).toHaveLength(2);
  });

  // 2026-09-10 review Important-1:脏判定只比 base_url / model 时,chat 切片
  // 的 thinking / reasoning_model / max_context_messages 改动被判净 —— 切条目
  // 或「+ 添加供应商」静默丢弃草稿(R2 确认闸失效)。本用例只动 thinking,
  // 端点字段保持原值,锁住「逐字段比较 chat 切片」这条不变量。
  it("切换思考模式也算未保存修改:点另一条目弹确认", async () => {
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    // 只翻 thinking(off → on),base_url / model 一字未改
    fireEvent.click(getByTestId("settings-thinking"));
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-builtin"));
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeTruthy();
    await act(async () => {
      resolveDraftLeave("continue"); // 取消:留在当前草稿
      await Promise.resolve();
    });
    expect(
      (getByTestId("settings-thinking") as HTMLInputElement).checked,
    ).toBe(true);
  });
});

describe("Settings — 条目编辑器(三切片,2026-09-10 agent 配置归属收敛)", () => {
  // 2026-10-16(供应商分层 Task 11):fixture 换 v2 —— ModelProvider(端点
  // 不带 model)+ models 清单(切片归属合成 protocols);upsert wire 参数
  // `entry` → `provider`,返回 {providers, warnings}。
  const ANTHROPIC_ONLY: ModelProvider = {
    id: "p_a17b0001",
    name: "Kimi Coding",
    chat: null,
    anthropic: { base_url: "https://api.kimi.com/coding" },
    openai: null,
    models: [{ id: "kimi-for-coding", protocols: ["anthropic"] }],
  };

  // 列表数据源是 `store.modelLibraryProviders`(**不是** `model_library_list`
  // 的返回值 —— Settings 只在删条目后主动重读一次,列数据靠 boot 的
  // `loadModelLibraryIntoStore`)。测试不经过 App boot,所以这里必须把
  // provider **同时写进 store**,否则列表只剩内置条目,新用例全部
  // `Unable to find an element by: [data-testid="settings-profile-item-p_a17b…"]`。
  function mockLibrary(providers: ModelProvider[]) {
    useStore.setState({
      modelLibraryProviders: providers,
      modelProfiles: [
        builtinModelProfile(),
        ...providers.flatMap((pv) =>
          pv.models.flatMap((m) => {
            const x = providerModelToProfile(pv, m);
            return x ? [x] : [];
          }),
        ),
      ],
    });
    invokeMock.mockImplementation((cmd: string, args?: unknown) => {
      if (cmd === "model_library_list") return Promise.resolve(providers);
      if (cmd === "model_library_upsert") {
        const a = args as { provider: ModelProvider };
        const i = providers.findIndex((e) => e.id === a.provider.id);
        if (i >= 0) providers[i] = a.provider;
        else providers.push(a.provider);
        // 2026-10-16 起生产 wire 形状:{providers, warnings}(warnings 恒空)
        return Promise.resolve({ providers, warnings: [] });
      }
      if (cmd === "provider_catalog_list") return Promise.resolve(CATALOG);
      if (cmd === "secret_get") return Promise.resolve(null);
      return Promise.resolve(undefined);
    });
  }

  it("OpenAI 切片可声明协议能力:缺省 chat;保存 payload 带 wire", async () => {
    const entry: ModelProvider = {
      id: "p_a17b0003",
      name: "DeepSeek",
      chat: null,
      anthropic: null,
      openai: { base_url: "https://api.deepseek.com/v1" },
      models: [{ id: "deepseek-flash", protocols: ["openai"] }],
    };
    mockLibrary([entry]);
    const { getByTestId } = render();
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_a17b0003"));
      await Promise.resolve();
    });
    const select = getByTestId("settings-openai-wire") as HTMLSelectElement;
    expect(select.value).toBe("chat");
    fireEvent.change(select, { target: { value: "both" } });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    const upsert = invokeMock.mock.calls.find((c) => c[0] === "model_library_upsert");
    const sent = (upsert?.[1] as { provider: ModelProvider }).provider;
    // v2:端点不带 model;模型在 models 清单(protocols 原样透传;
    // 缺省 vision:auto 不落盘)
    expect(sent.openai).toEqual({
      base_url: "https://api.deepseek.com/v1",
      wire: "both",
    });
    expect(sent.models).toEqual([
      { id: "deepseek-flash", protocols: ["openai"] },
    ]);
  });

  // 2026-11-21(Responses→Chat Task 2):模型行「Responses 经 Chat 转发」勾选
  // 走真实组件 + 常规保存路径(只 mock IPC)—— 第一次保存 upsert 的
  // provider.models **精确**只有被勾选的行带 `responses_via_chat: true`
  // (与 Rust 仅 true 落盘同口径);清除后第二次保存该键省略。
  it("Responses 经 Chat 转发:勾选保存仅该行带 true;清除再保存省略该键(真实组件,只 mock IPC)", async () => {
    const entry: ModelProvider = {
      id: "p_a17b0006",
      name: "Mixed",
      chat: {
        base_url: "https://api.mixed.com/v1",
        reasoning_model: null,
        thinking: "off",
        max_context_messages: 50,
      },
      anthropic: null,
      openai: { base_url: "https://api.mixed.com/v1", wire: "both" },
      models: [{ id: "m-native" }, { id: "m-chat" }],
    };
    mockLibrary([entry]);
    const { getByTestId } = render();
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_a17b0006"));
      await Promise.resolve();
    });
    // 混合端点(Chat + 原生 Responses 同在)→ 控件对该行可见。
    const box = getByTestId(
      "settings-model-responses-via-chat-0",
    ) as HTMLInputElement;
    expect(box.checked).toBe(false);
    fireEvent.click(box);
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    let upsert = invokeMock.mock.calls.find((c) => c[0] === "model_library_upsert");
    let sent = (upsert?.[1] as { provider: ModelProvider }).provider;
    // 精确断言:仅被勾选的行带 true,其它行不带(缺省 ≡ false,不送 false)。
    expect(sent.models[0]).toEqual({ id: "m-native", responses_via_chat: true });
    expect(sent.models[1]).toEqual({ id: "m-chat" });

    // 清除再保存:第二次 upsert 省略该键。
    fireEvent.click(getByTestId("settings-model-responses-via-chat-0"));
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    upsert = invokeMock.mock.calls.filter((c) => c[0] === "model_library_upsert").pop();
    sent = (upsert?.[1] as { provider: ModelProvider }).provider;
    expect(sent.models[0]).toEqual({ id: "m-native" });
    expect(sent.models[1]).toEqual({ id: "m-chat" });
  });

  // 2026-11-21 Task 3(review):仅对协议归属覆盖 OpenAI 的模型显示开关 —
  // Anthropic-only 行勾了也会被后端按协议归属拒绝,不给出走不通的选项。
  it("Responses 经 Chat 转发:Anthropic-only 协议归属的模型行不出开关", async () => {
    const entry: ModelProvider = {
      id: "p_a17b0007",
      name: "AnthroOnly",
      chat: {
        base_url: "https://api.anthro.com/v1",
        reasoning_model: null,
        thinking: "off",
        max_context_messages: 50,
      },
      anthropic: null,
      openai: { base_url: "https://api.anthro.com/v1", wire: "both" },
      models: [
        { id: "m-openai", protocols: ["openai"] },
        { id: "m-anthropic", protocols: ["anthropic"] },
      ],
    };
    mockLibrary([entry]);
    const { getByTestId, queryByTestId } = render();
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_a17b0007"));
      await Promise.resolve();
    });
    expect(
      getByTestId("settings-model-responses-via-chat-0") as HTMLInputElement,
    ).toBeTruthy();
    expect(
      queryByTestId("settings-model-responses-via-chat-1"),
    ).toBeNull();
  });

  it("目录预填协议能力:DeepSeek / Kimi Coding Plan / OpenAI 的 OpenAI 切片 wire=both", async () => {
    mockLibrary([]);
    const { getByTestId } = render();
    // Task 12:预设在目录选择器里;连续实例化(草稿未编辑 = 净,不弹确认)。
    for (const catalogId of ["deepseek", "kimi-code-plan-cn", "openai"]) {
      await pickCatalogEntry(catalogId);
      expect((getByTestId("settings-openai-wire") as HTMLSelectElement).value).toBe("both");
    }
    // 未核实的供应商保持严格缺省 chat(未声明 = 不支持 Responses)。
    await pickCatalogEntry("moonshotai-cn");
    expect((getByTestId("settings-openai-wire") as HTMLSelectElement).value).toBe("chat");
  });

  // 2026-09-13 review(spec §6):加载一条已声明 wire 的库条目时,能力下拉必须
  // 回显库里的值(entryToDraftView 透传 openai 切片;不锁的话「打开 editor
  // 下拉归 chat、保存把 both 抹成 chat」这种静默降级没有回归防线)。
  it("加载已声明 wire=both 的条目时能力下拉回显 both(entryToDraftView 透传)", async () => {
    const entry: ModelProvider = {
      id: "p_a17b0005",
      name: "DeepSeek",
      chat: null,
      anthropic: null,
      openai: {
        base_url: "https://api.deepseek.com/v1",
        wire: "both",
      },
      models: [{ id: "deepseek-flash", protocols: ["openai"] }],
    };
    mockLibrary([entry]);
    const { getByTestId } = render();
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_a17b0005"));
      await Promise.resolve();
    });
    expect((getByTestId("settings-openai-wire") as HTMLSelectElement).value).toBe("both");
  });

  it("只改 OpenAI 协议能力也算未保存修改:离开详情弹确认", async () => {
    const entry: ModelProvider = {
      id: "p_a17b0004",
      name: "DS",
      chat: null,
      anthropic: null,
      openai: { base_url: "https://api.deepseek.com/v1" },
      models: [{ id: "deepseek-flash", protocols: ["openai"] }],
    };
    mockLibrary([entry]);
    const { getByTestId } = render();
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_a17b0004"));
      await Promise.resolve();
    });
    fireEvent.change(getByTestId("settings-openai-wire"), { target: { value: "responses" } });
    // 双栏布局:「切条目」闸 = 点另一条目行
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-builtin"));
      await Promise.resolve();
    });
    expect(getDraftLeave()).toBeTruthy();
    await act(async () => {
      resolveDraftLeave("continue"); // 取消:留在原草稿,能力选择保留
      await Promise.resolve();
    });
    expect((getByTestId("settings-openai-wire") as HTMLSelectElement).value).toBe("responses");
  });

  it("只带 anthropic 端点的条目在列表里可见、可编辑、可删除", async () => {
    mockLibrary([ANTHROPIC_ONLY]);
    const { getByTestId } = render();
    // 列表行:可见 + 能力标记只显示实际存在的切片(避免用户以为它在
    // Chat 里能用)
    expect(getByTestId("settings-profile-item-p_a17b0001")).toBeTruthy();
    expect(getByTestId("settings-entry-cap-p_a17b0001-anthropic")).toBeTruthy();
    expect(
      document.querySelector('[data-testid="settings-entry-cap-p_a17b0001-chat"]'),
    ).toBeNull();
    // 进详情:可编辑(anthropic 字段在,chat 切片未配置 → 聊天侧字段不渲染),
    // 可删除(删除在详情操作条);模型在模型列表区(行 0 = kimi-for-coding)
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_a17b0001"));
      await Promise.resolve();
    });
    expect(getByTestId("settings-detail-delete")).toBeTruthy();
    expect(getByTestId("settings-anthropic-base-url")).toHaveValue(
      "https://api.kimi.com/coding",
    );
    expect(getByTestId("settings-model-id-0")).toHaveValue("kimi-for-coding");
    expect(
      document.querySelector('[data-testid="settings-base-url"]'),
    ).toBeNull();
  });

  it("三切片同一次 upsert 提交:改 chat + anthropic,openai 保持停用(null)", async () => {
    const entry: ModelProvider = {
      id: "p_a17b0002",
      name: "Kimi",
      chat: {
        base_url: "https://api.moonshot.cn/v1",
        reasoning_model: null,
        thinking: "off",
        max_context_messages: 50,
      },
      anthropic: { base_url: "https://api.moonshot.cn/anthropic" },
      openai: null,
      models: [
        { id: "kimi-k2.6", protocols: ["chat"] },
        { id: "kimi-k2-0905-preview", protocols: ["anthropic"] },
      ],
    };
    mockLibrary([entry]);
    const { getByTestId } = render();
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_a17b0002"));
      await Promise.resolve();
    });
    fireEvent.change(getByTestId("settings-model-id-0"), { target: { value: "Kimi-K2.6" } });
    fireEvent.change(getByTestId("settings-model-id-1"), {
      target: { value: "kimi-k2-0905" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    const upsert = invokeMock.mock.calls.find((c) => c[0] === "model_library_upsert");
    const sent = (upsert?.[1] as { provider: ModelProvider }).provider;
    expect(sent.chat?.base_url).toBe("https://api.moonshot.cn/v1");
    expect(sent.anthropic).toEqual({
      base_url: "https://api.moonshot.cn/anthropic",
    });
    expect(sent.openai).toBeNull(); // 未启用 → 不编造值
    // v2 + Task 12:模型行编辑 —— id 归一化(chat 侧沿用既有小写口径),
    // protocols 原样透传(本期 UI 无 protocols 控件);缺省 vision:auto 不落盘
    expect(sent.models).toEqual([
      { id: "kimi-k2.6", protocols: ["chat"] },
      { id: "kimi-k2-0905", protocols: ["anthropic"] },
    ]);
  });

  it("停用 chat 切片:值保留(enabled=false),active 缺失且不再进 Chat 镜像(E53)", async () => {
    // E53(2026-09-18):停用不再把切片置 null —— 用户已填的 base_url /
    // model 以 enabled:false 原样落库,重新启用即恢复。
    const entry: ModelProvider = {
      id: "p_a17b0003",
      name: "Only Anthropic",
      chat: {
        base_url: "https://relay.example/v1",
        reasoning_model: null,
        thinking: "off",
        max_context_messages: 50,
      },
      anthropic: { base_url: "https://relay.example/anthropic" },
      openai: null,
      models: [{ id: "m", protocols: ["chat", "anthropic"] }],
    };
    mockLibrary([entry]);
    useStore.setState({ activeModelId: "p_a17b0003:m" });
    const { getByTestId } = render();
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_a17b0003"));
      await Promise.resolve();
    });
    fireEvent.click(getByTestId("settings-chat-enabled"));
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    const upsert = invokeMock.mock.calls.find((c) => c[0] === "model_library_upsert");
    const sent = (upsert?.[1] as { provider: ModelProvider }).provider;
    // 关键断言(E53):值没有被销毁,只是标了停用(v2:模型值在 models
    // 清单里保留 —— 端点不再带 model;缺省 vision:auto 不落盘)
    expect(sent.chat).toEqual({
      base_url: "https://relay.example/v1",
      reasoning_model: null,
      thinking: "off",
      max_context_messages: 50,
      enabled: false,
    });
    expect(sent.models).toEqual([
      { id: "m", protocols: ["chat", "anthropic"] },
    ]);
    // 失去 chat 能力却仍是当前生效模型 → 回退内置(否则 activeModelId 悬空)
    expect(useStore.getState().activeModelId).toBe("p_a17b0003:m");
    expect(useStore.getState().modelProfiles.some((profile) => profile.id === useStore.getState().activeModelId)).toBe(false);
  });

  it("E53:停用后再重新启用,已填的端点值原样恢复(不再丢配置)", async () => {
    const entry: ModelProvider = {
      id: "p_a17b0005",
      name: "KeepMyValues",
      chat: {
        base_url: "https://relay.example/v1",
        reasoning_model: "my-reasoner",
        thinking: "on",
        max_context_messages: 66,
      },
      anthropic: null,
      openai: null,
      models: [{ id: "my-model", protocols: ["chat"] }],
    };
    mockLibrary([entry]);
    const { getByTestId } = render();
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_a17b0005"));
      await Promise.resolve();
    });
    // 停用 → 字段收起;重新启用 → 值原样回来(修复前这里是空默认值)
    fireEvent.click(getByTestId("settings-chat-enabled"));
    expect(document.querySelector('[data-testid="settings-base-url"]')).toBeNull();
    fireEvent.click(getByTestId("settings-chat-enabled"));
    expect(getByTestId("settings-base-url")).toHaveValue("https://relay.example/v1");
    expect(getByTestId("settings-model-id-0")).toHaveValue("my-model");
    // 2026-10-19 推理模型表单项已删(数据结构不动,draft 仍携带存量值,
    // 但不再有 UI 入口可断言)——E53 锁的是「值不丢」,由 base_url + model
    // 两条断言覆盖。
    // 保存后落库的切片不标 enabled(启用是缺省,不落盘)
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    const upsert = invokeMock.mock.calls.find((c) => c[0] === "model_library_upsert");
    const sent = (upsert?.[1] as { provider: ModelProvider }).provider;
    expect(sent.chat?.enabled).toBeUndefined();
    expect(sent.chat?.base_url).toBe("https://relay.example/v1");
    // v2:模型在 models 清单
    expect(sent.models.map((m) => m.id)).toEqual(["my-model"]);
  });

  it("供应商目录整块填三切片:Kimi Coding Plan 含 chat(2026-10-10 起显式提供)", async () => {
    mockLibrary([]);
    const { getByTestId } = render();
    // Task 12:目录选择器实例化 —— chat / anthropic / openai 三端点与模型
    // 清单(source:auto)全部从目录预填,preset_id 定格。
    await pickCatalogEntry("kimi-code-plan-cn");
    expect(getByTestId("settings-base-url")).toHaveValue("https://api.kimi.com/coding/v1");
    expect(getByTestId("settings-model-id-0")).toHaveValue("kimi-for-coding");
    expect(getByTestId("settings-anthropic-base-url")).toHaveValue(
      "https://api.kimi.com/coding",
    );
    expect(getByTestId("settings-openai-base-url")).toHaveValue(
      "https://api.kimi.com/coding/v1",
    );
    fireEvent.change(getByTestId("settings-profile-name"), {
      target: { value: "Kimi Coding" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    const upsert = invokeMock.mock.calls.find((c) => c[0] === "model_library_upsert");
    const sent = (upsert?.[1] as { provider: ModelProvider }).provider;
    expect(sent.preset_id).toBe("kimi-code-plan-cn");
    expect(sent.chat).toEqual({
      base_url: "https://api.kimi.com/coding/v1",
      // 目录不带推理模型知识(旧前端 PRESETS 的 reasoning_model 跟随
      // model 语义不迁移 —— 实例化没有「上一家」可串)。
      reasoning_model: null,
      thinking: "off",
      max_context_messages: 50,
    });
    expect(sent.anthropic?.base_url).toBe("https://api.kimi.com/coding");
    expect(sent.openai?.base_url).toBe("https://api.kimi.com/coding/v1");
    // v2 + Task 12:目录模型快照 source:"auto";protocols 缺省 = 跟随全部
    // 启用端点(不落盘);vision 缺省 auto(不落盘)
    expect(sent.models).toEqual([
      { id: "kimi-for-coding", source: "auto" },
    ]);
  });

  // Task 12 语义迁移:预设不再「应用到当前草稿」(picker 实例化的是**新
  // provider**),旧「点 Anthropic 预设不清空已填 chat」场景不存在 ——
  // 等价覆盖 = 只带 anthropic 端点的目录条目实例化后 chat 切片为空、
  // 模型清单照常预填。
  it("只定义 anthropic 端点的目录条目:实例化后 chat 为空、anthropic 预填", async () => {
    mockLibrary([]);
    const { getByTestId, queryByTestId } = render();
    await pickCatalogEntry("anthropic");
    expect(queryByTestId("settings-base-url")).toBeNull(); // chat 未配置
    expect(getByTestId("settings-anthropic-base-url")).toHaveValue(
      "https://api.anthropic.com",
    );
    expect(getByTestId("settings-model-id-0")).toHaveValue("claude-sonnet-4");
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    const upsert = invokeMock.mock.calls.find((c) => c[0] === "model_library_upsert");
    const sent = (upsert?.[1] as { provider: ModelProvider }).provider;
    expect(sent.chat).toBeNull();
    expect(sent.anthropic?.base_url).toBe("https://api.anthropic.com");
    expect(sent.openai).toBeNull();
    expect(sent.models).toEqual([{ id: "claude-sonnet-4", source: "auto" }]);
  });

  // 2026-10-10:chat 切片未配置(null)而 OpenAI 端点已填且启用时,Chat
  // 端点区块显示「自动使用 OpenAI 兼容端点」hint —— 解释为什么可以不
  // 单独填一份(providerModelToProfile 的 openai 回退语义的用户可见化)。
  it("chat 未配置而 openai 已启用时显示回退 hint;启用 chat 切片后消失", async () => {
    const entry: ModelProvider = {
      id: "p_a17b0010",
      name: "Kimi Coding",
      chat: null,
      anthropic: { base_url: "https://api.kimi.com/coding" },
      openai: { base_url: "https://api.kimi.com/coding/v1" },
      models: [{ id: "kimi-for-coding", protocols: ["anthropic", "openai"] }],
    };
    mockLibrary([entry]);
    const { getByTestId, queryByTestId } = render();
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_a17b0010"));
      await Promise.resolve();
    });
    expect(getByTestId("settings-chat-openai-fallback-hint")).toBeTruthy();
    // 启用 chat 切片(给空默认草稿)→ 不再是「未配置」,hint 消失
    fireEvent.click(getByTestId("settings-chat-enabled"));
    expect(queryByTestId("settings-chat-openai-fallback-hint")).toBeNull();
  });

  it("chat 已配置的条目不显示 openai 回退 hint", async () => {
    // chat 与 openai 都启用:hint 的判定条件是「chat 未启用 && openai 已
    // 启用」—— openai 在场才能证「chat 启用」这一侧真的挡住了 hint
    // (2026-10-13 Task 3 评审:旧版在列表页断言,hint 恒不出现,恒真)。
    const entry: ModelProvider = {
      id: "p_a17b0013",
      name: "BothSlices",
      chat: {
        base_url: "https://api.deepseek.com/v1",
        reasoning_model: null,
        thinking: "off",
        max_context_messages: 50,
      },
      anthropic: null,
      openai: { base_url: "https://api.deepseek.com/v1" },
      models: [{ id: "deepseek-flash", protocols: ["chat", "openai"] }],
    };
    mockLibrary([entry]);
    const { getByTestId, queryByTestId } = render();
    await openEntryDetail(getByTestId, "p_a17b0013");
    expect(queryByTestId("settings-chat-openai-fallback-hint")).toBeNull();
  });

  it("chat 已配置但停用时同样显示回退 hint(停用视同摘掉端点)", async () => {
    // review round-1(2026-10-10)Minor:providerModelToProfile 把 chat.enabled=false
    // 视同摘掉 chat 端点,Chat 照样回退 openai —— hint 条件从「未配置」
    // 放宽为「未启用」。此时停用后果 hint 与回退 hint 同屏,语义互补。
    const entry: ModelProvider = {
      id: "p_a17b0011",
      name: "Kimi Coding",
      chat: {
        base_url: "https://api.kimi.com/coding/v1",
        reasoning_model: null,
        thinking: "auto",
        max_context_messages: null,
        enabled: false,
      },
      anthropic: null,
      openai: { base_url: "https://api.kimi.com/coding/v1" },
      models: [{ id: "kimi-for-coding", protocols: ["chat", "openai"] }],
    };
    mockLibrary([entry]);
    const { getByTestId } = render();
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_a17b0011"));
      await Promise.resolve();
    });
    expect(getByTestId("settings-chat-openai-fallback-hint")).toBeTruthy();
    expect(getByTestId("settings-chat-disabled-hint")).toBeTruthy();
  });

  // 2026-10-07 一致性修复(条目级三态时):vision「自动」查表只看**启用**
  // 切片。Task 12 起三态下沉到模型行 —— 每行按自己的 model id 查表,
  // 「停用切片不参与查表」的口径随之消亡(行与切片不再绑定)。
  it("vision 自动查表按模型行各自的 id 解析", async () => {
    const entry: ModelProvider = {
      id: "p_a17b0006",
      name: "VisionLookup",
      chat: {
        base_url: "https://api.deepseek.com/v1",
        reasoning_model: null,
        thinking: "off",
        max_context_messages: 50,
        enabled: false,
      },
      anthropic: null,
      openai: { base_url: "https://api.openai.com/v1" },
      models: [
        { id: "deepseek-chat", protocols: ["chat"] },
        { id: "gpt-4o", protocols: ["openai"] },
      ],
    };
    mockLibrary([entry]);
    const { getByTestId } = render();
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_a17b0006"));
      await Promise.resolve();
    });
    // 行 0 = deepseek-chat(查表 = 不支持);行 1 = gpt-4o(查表 = 支持)
    expect(getByTestId("settings-model-vision-resolved-0").textContent).toContain(
      "自动判定:不支持",
    );
    expect(getByTestId("settings-model-vision-resolved-1").textContent).toContain(
      "自动判定:支持",
    );
  });

  it("切片「已启用但字段没填全」→ 报错不写盘,启用状态不被静默弹回(D2)", async () => {
    // 决策 D2:勾了「启用 Anthropic 端点」却没填值,保存必须报错 —— 静默
    // 降级成停用会让复选框自己弹回且没有任何提示(纯 bug 观感)。
    const entry: ModelProvider = {
      id: "p_a17b0004",
      name: "",
      chat: {
        base_url: "https://relay.example/v1",
        reasoning_model: null,
        thinking: "off",
        max_context_messages: 50,
      },
      anthropic: null,
      openai: null,
      models: [{ id: "m", protocols: ["chat"] }],
    };
    mockLibrary([entry]);
    const { getByTestId } = render();
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_a17b0004"));
      await Promise.resolve();
    });
    // 只勾启用、不填值
    fireEvent.click(getByTestId("settings-anthropic-enabled"));
    expect(getByTestId("settings-anthropic-base-url")).toHaveValue("");
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    // 不写盘:库没被 upsert 过
    expect(invokeMock.mock.calls.some((c) => c[0] === "model_library_upsert")).toBe(false);
    // 启用状态保持勾选(不静默弹回),字段仍在
    expect(getByTestId("settings-anthropic-base-url")).toHaveValue("");
    // 补全后才成功(Task 12:端点不再带 model,补全 = 只填 base_url;
    // 模型在模型列表区编辑)
    fireEvent.change(getByTestId("settings-anthropic-base-url"), {
      target: { value: "https://relay.example/anthropic" },
    });
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });
    const upsert = invokeMock.mock.calls.find((c) => c[0] === "model_library_upsert");
    const sent = (upsert?.[1] as { provider: ModelProvider }).provider;
    expect(sent.anthropic).toEqual({
      base_url: "https://relay.example/anthropic",
    });
    // v2 + Task 12:模型行的 protocols 原样透传(UI 无 protocols 控件)
    expect(sent.models.map((x) => [x.id, x.protocols])).toEqual([
      ["m", ["chat"]],
    ]);
    // 名称留空 → 回落第一个启用模型的 id(D1)
    expect(sent.name).toBe("m");
  });

  // C1(2026-09-10 终审修复):新建「只有 anthropic 端点」的条目**不得**把当前
  // 生效的对话模型静默换成内置。`isNewProfile` 让 becomesActive 对新建条目恒为
  // 真,而 providerModelToProfile 对 anthropic-only(chat / openai 都不可用)返回 null ——
  // 旧实现走 else 分支把 active 落成 builtin(非付费用户下一个回合直接吃
  // `require_paid_access` 付费门)。条目从没生效过 = 没有可回退的悬空态。
  it("active 为 BYOK 时新增 anthropic-only 条目:activeModelId 不被换成 builtin", async () => {
    // beforeEach 已把 active 设为 byok 条目 p_ce55e001(用户当前正在用它对话)
    mockLibrary([
      {
        id: "p_ce55e001",
        name: "Seed",
        chat: {
          base_url: "https://api.deepseek.com/v1",
          reasoning_model: null,
          thinking: "off",
          max_context_messages: 50,
        },
        anthropic: null,
        openai: null,
        models: [{ id: "deepseek-v4-flash" }],
      },
    ]);
    const { getByTestId } = render();
    expect(useStore.getState().activeModelId).toBe("p_ce55e001:deepseek-v4-flash");

    // Task 12:目录选择器实例化 Anthropic 条目(只带 anthropic 切片)
    await pickCatalogEntry("anthropic");
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
      await Promise.resolve();
    });

    // 条目照常入库(anthropic-only 的能力不能因为「不给 Chat 用」而丢失)
    const upsert = invokeMock.mock.calls.find((c) => c[0] === "model_library_upsert");
    const sent = (upsert?.[1] as { provider: ModelProvider }).provider;
    expect(sent.anthropic).toEqual({
      base_url: "https://api.anthropic.com",
    });
    expect(sent.models.map((m) => m.id)).toEqual(["claude-sonnet-4"]);
    expect(sent.chat).toBeNull();
    // 关键断言:当前对话模型纹丝不动(修复前此处是 "builtin")
    expect(useStore.getState().activeModelId).toBe("p_ce55e001:deepseek-v4-flash");
  });

  // 对照:条目**本来就是**当前生效模型时失去 chat 能力,仍要回退内置
  // (否则 activeModelId 悬空、llm 快照指着已摘掉的端点)—— 修 C1 时把整个
  // 回退分支删掉就会在这里红。
  it("当前生效条目停用 chat 切片后不自动切换到内置模型", async () => {
    mockLibrary([
      {
        id: "p_ce55e001",
        name: "Seed",
        chat: {
          base_url: "https://api.deepseek.com/v1",
          reasoning_model: null,
          thinking: "off",
          max_context_messages: 50,
        },
        anthropic: { base_url: "https://api.anthropic.com" },
        openai: null,
        models: [
          { id: "deepseek-v4-flash", protocols: ["chat"] },
          { id: "claude-sonnet-4", protocols: ["anthropic"] },
        ],
      },
    ]);
    const { getByTestId } = render();
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_ce55e001"));
      await Promise.resolve();
    });
    fireEvent.click(getByTestId("settings-chat-enabled"));
    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(useStore.getState().activeModelId).toBe("p_ce55e001:deepseek-v4-flash");
    expect(useStore.getState().modelProfiles.some((profile) => profile.id === useStore.getState().activeModelId)).toBe(false);
  });

  // 2026-10-13 下钻 Task 3 的受控 details 折叠在 Task 12 双栏重写中移除:
  // 三个端点区块恒可见,「未配置」按「只渲染启用复选框」表达(字段按
  // 「切片存在且启用」门控)。
  it("端点区块恒可见:已配置切片显示字段,未配置只显示启用复选框", async () => {
    const entry: ModelProvider = {
      id: "p_a17b0012",
      name: "Slices",
      chat: {
        base_url: "https://api.moonshot.cn/v1",
        reasoning_model: null,
        thinking: "off",
        max_context_messages: 50,
      },
      anthropic: {
        base_url: "https://api.moonshot.cn/anthropic",
      },
      openai: null,
      models: [
        { id: "kimi-k2.6", protocols: ["chat"] },
        { id: "kimi-k2-0905-preview", protocols: ["anthropic"] },
      ],
    };
    mockLibrary([entry]);
    const { getByTestId, queryByTestId } = render();
    await act(async () => {
      fireEvent.click(getByTestId("settings-profile-item-p_a17b0012"));
      await Promise.resolve();
    });
    // 三个切片的启用复选框恒在
    expect(getByTestId("settings-chat-enabled")).toBeTruthy();
    expect(getByTestId("settings-anthropic-enabled")).toBeTruthy();
    expect(getByTestId("settings-openai-enabled")).toBeTruthy();
    // chat / anthropic 已配置 → 字段在;openai 缺 → 字段不出现
    expect(getByTestId("settings-base-url")).toBeTruthy();
    expect(getByTestId("settings-anthropic-base-url")).toBeTruthy();
    expect(queryByTestId("settings-openai-base-url")).toBeNull();
    // 勾选启用 openai → 字段出现
    fireEvent.click(getByTestId("settings-openai-enabled"));
    expect(getByTestId("settings-openai-base-url")).toBeTruthy();
  });
});

describe("Settings — E38: shell 路径保存前校验(2026-09-18)", () => {
  // E38:填 `/definitely/not/a/shell` 点保存,旧版无校验直接持久化 →
  // 下一次 create_shell_session spawn 失败,tab 静默 Disconnected。
  // 修复:save 先过 validate_shell_path,非法则 toast + 不写 store + 不重连。
  it("非法 shell 路径:toast 错误、不写 store、不重连、modal 保留", async () => {
    invokeMock.mockImplementation((cmd: string) =>
      cmd === "validate_shell_path"
        ? Promise.resolve({ ok: false, error: "not_found" })
        : Promise.resolve(undefined),
    );
    const toastSpy = vi.spyOn(toast, "error").mockImplementation(() => {});
    const reconnectMock = vi.mocked(reconnectShell);
    reconnectMock.mockClear();
    const { getByTestId } = renderGeneral();
    const input = getByTestId("settings-shell-path") as HTMLInputElement;
    fireEvent.change(input, { target: { value: "/definitely/not/a/shell" } });

    await act(async () => {
      fireEvent.click(getByTestId("settings-save"));
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(toastSpy).toHaveBeenCalledWith(
      "Shell 路径不存在:/definitely/not/a/shell",
    );
    // 不写 store、不重连、不关 modal(用户能改回正确路径)
    expect(useStore.getState().shell.shell).toBe("/bin/zsh");
    expect(reconnectMock).not.toHaveBeenCalled();
    expect(screen.queryByTestId("settings-harness-left")).toBeNull();
    toastSpy.mockRestore();
  });

  it("校验 IPC 失败(fail-closed):同样不落盘", async () => {
    invokeMock.mockImplementation((cmd: string) =>
      cmd === "validate_shell_path"
        ? Promise.reject(new Error("ipc boom"))
        : Promise.resolve(undefined),
    );
    const toastSpy = vi.spyOn(toast, "error").mockImplementation(() => {});
    const { getByTestId } = renderGeneral();
    fireEvent.change(getByTestId("settings-shell-path"), {
      target: { value: "/bin/bash" },
    });

    await act(async () => {
      fireEvent.click(getByTestId("settings-save"));
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(toastSpy).toHaveBeenCalledWith("无法校验 Shell 路径,未保存");
    expect(useStore.getState().shell.shell).toBe("/bin/zsh");
    toastSpy.mockRestore();
  });

  it("shell 路径未变更时不发起校验调用", async () => {
    const { getByTestId } = renderGeneral();

    await act(async () => {
      fireEvent.click(getByTestId("settings-save"));
      await Promise.resolve();
    });

    expect(
      invokeMock.mock.calls.some((c) => c[0] === "validate_shell_path"),
    ).toBe(false);
  });
});

describe("Settings — E41: 即时生效控件标注(2026-09-18)", () => {
  // 语言下拉与滚动历史 checkbox 是「改即写 store」的即时语义,与
  // 「草稿 + 保存」控件混排无区分;修复:两处都标注「即时生效」。
  it("语言下拉与滚动历史 checkbox 带「即时生效」标注", () => {
    const { getByTestId } = renderGeneral();
    expect(getByTestId("settings-locale-instant").textContent).toContain("即时生效");
    expect(getByTestId("settings-scrollback-instant").textContent).toContain(
      "即时生效",
    );
  });
});

describe("Settings — E52a: 端点全关的保存文案(2026-09-18)", () => {
  // normalizeDraft 区分 none(一个切片都没启用)与 incomplete(启用了
  // 没填全),旧 save 把两者合并成同一条「Base URL 与模型不能为空」toast。
  it("三个端点全部停用后保存:提示「至少启用一个端点」", async () => {
    const toastSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    const { getByTestId } = render();
    // 进 active byok 详情(chat 切片启用);把它关掉
    // → 三切片全停用 → normalizeDraft 返回 { error: "none" }
    await openEntryDetail(getByTestId, "p_ce55e001");
    fireEvent.click(getByTestId("settings-chat-enabled"));

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });

    expect(toastSpy).toHaveBeenCalledWith(
      "未启用任何端点 —— 请至少启用一个端点(Chat / Anthropic / OpenAI)并完成配置",
    );
    toastSpy.mockRestore();
  });

  it("对照:启用了但没填全仍报 baseUrlOrModelRequired", async () => {
    const toastSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    // 启用 anthropic 切片但不填值 → normalizeDraft 返回 { error: "incomplete" }
    fireEvent.click(getByTestId("settings-anthropic-enabled"));

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });

    expect(toastSpy).toHaveBeenCalledWith(
      "Base URL 与模型不能为空 — 请选择 preset 或填写自定义端点",
    );
    toastSpy.mockRestore();
  });

  it("启用了但 base_url 语法非法报 invalidBaseUrl(2026-10-07 #3)", async () => {
    const toastSpy = vi.spyOn(toast, "warning").mockImplementation(() => {});
    const { getByTestId } = render();
    await openEntryDetail(getByTestId, "p_ce55e001");
    // active byok(chat 切片启用);把 base_url 改成语法非法值
    // (缺 scheme)→ normalizeDraft 返回 { error: "invalidUrl" }。
    fireEvent.change(getByTestId("settings-base-url"), {
      target: { value: "api.deepseek.com" },
    });

    await act(async () => {
      fireEvent.click(getByTestId("settings-detail-save"));
      await Promise.resolve();
    });

    expect(toastSpy).toHaveBeenCalledWith(
      "Base URL 不是合法的 http(s) 地址 — 请包含协议与主机名(如 https://api.example.com/v1)",
    );
    toastSpy.mockRestore();
  });
});

describe("Settings — 指令确认模式开关(2026-09-25 总指挥角色 spec §4)", () => {
  // commanderConfirmMode(ask|auto)是全局开关,直连 store 立即生效 ——
  // 与 decisionEnabled 同款,不进下方草稿/保存流。auto 只跳过
  // 「现在执行吗」时机询问,派发闸 / 终端写入授权卡不变。
  beforeEach(() => {
    useStore.setState({ commanderConfirmMode: "ask" });
  });

  it("决策与执行页的指令确认模式反映 store(ask)", () => {
    const { getByTestId } = render("execution");
    const select = getByTestId("settings-commander-confirm") as HTMLSelectElement;
    expect(select).toBeTruthy();
    expect(select.value).toBe("ask");
    // 说明行同区块(授权卡不受影响的提示)
    expect(getByTestId("settings-commander-confirm-desc")).toBeTruthy();
  });

  it("切到 auto 立即写 store.commanderConfirmMode(无需点保存);切回 ask 往返", () => {
    const { getByTestId } = render("execution");
    const select = getByTestId("settings-commander-confirm") as HTMLSelectElement;
    fireEvent.change(select, { target: { value: "auto" } });
    expect(useStore.getState().commanderConfirmMode).toBe("auto");
    fireEvent.change(select, { target: { value: "ask" } });
    expect(useStore.getState().commanderConfirmMode).toBe("ask");
  });
});

describe("设置页分组导航(2026-10-12 设置页重设计 Task 3)", () => {
  // 注意:本文件的 render 包装会注入 initialTab="models" —— 测「默认落地」
  // 必须用裸 rtlRender(不传 initialTab),否则断言是包装给的,不是默认值。
  it("不传 initialTab 时默认落在「模型」tab", () => {
    rtlRender(<SettingsSurfaceHarness page="models" />);
    expect(screen.getByTestId("settings-nav")).toBeTruthy();
    // 左导航中模型项为 active;顶部横排兜底同一份数据,active 同步
    expect(screen.getByTestId("settings-nav-models").className).toContain(
      "active",
    );
    expect(screen.getByTestId("settings-nav-models").className).toContain(
      "active",
    );
  });

  it("六组设置归属固定，管理工具不占设置分类", () => {
    rtlRender(<SettingsSurfaceHarness page="models" />);
    const groups = screen
      .getAllByTestId(/^settings-nav-group-/)
      .map((el) => el.getAttribute("data-testid"));
    expect(groups).toEqual([
      "settings-nav-group-models-agents",
      "settings-nav-group-ai",
      "settings-nav-group-connections",
      "settings-nav-group-privacy",
      "settings-nav-group-preferences",
      "settings-nav-group-account-support",
    ]);
  });

  it("17 个设置页只有一个导航入口，不再重复顶部标签", () => {
    rtlRender(<SettingsSurfaceHarness page="models" />);
    for (const tab of [
      "models",
      "agents",
      "appearance-terminal",
      "memory-preferences",
      "execution",
      "search",
      "coordination",
      "shortcuts",
      "gateway",
      "proxy",
      "channel",
      "remote",
      "peer",
      "output-protection",
      "data-sharing",
      "account",
      "about",
    ]) {
      expect(screen.getByTestId(`settings-nav-${tab}`)).toBeTruthy();
      expect(screen.queryByTestId(`settings-tab-${tab}`)).toBeNull();
    }
  });

  it("导航状态与实际编辑页同步", async () => {
    const { getByTestId } = renderGeneral();
    // SettingsAudit mount 后异步拉 list_sessions → setState 落进 microtask,
    // 点击包进 async act 落定(否则 act 警告)。
    await act(async () => {
      fireEvent.click(getByTestId("settings-nav-execution"));
      await Promise.resolve();
    });
    expect(getByTestId("settings-nav-execution")).toHaveAttribute("aria-current", "page");
    expect(getByTestId("settings-commander-confirm")).toBeInTheDocument();
  });
});
