// Phase 3 Task 4(2026-10-17)—— OAuth 设置 UI 与凭据状态闸的组件级覆盖:
//   ① 认证方式选择器:目录支持 oauth 才可两态切换(coming → 禁用 + 提示);
//   ② 切换 OAuth → 保存(upsert payload 含 auth_kind)→ 登录 → pending
//      (user_code + 验证链接)→ 轮询转 authorized;
//   ③ 状态卡六态:idle / pending / authorized / denied / expired / error,
//      取消 / 重新登录 / 退出登录 动作;
//   ④ 脏草稿 / 未保存条目 → 登录禁用(「请先保存」);
//   ⑤ auth_kind 回传纪律:未脏不回传(防洗掉既存 oauth),脏才回传;
//   ⑥ 左栏状态点:authorized → 绿,expired → oauth_expired;
//   ⑦ upsert 拒(model_provider_oauth_unsupported)→ 错误本地化上屏。
// token 绝不进前端:mock 的 provider_oauth_* 返回形状与 Rust wire 一致
// (无 token 字段),本套件断言 UI 只渲染 user_code / 验证链接 / 哨兵文案。

import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { SettingsModels } from "../SettingsModels";
import { useStore, builtinModelProfile } from "../../lib/store";
import { useAuth } from "../../lib/auth";
import { __resetAgentsCacheForTests } from "../../lib/agentsCache";
import { __resetModelUsageForTests } from "../../lib/modelUsage";
import { __resetOAuthStatesForTests, setOAuthStatus } from "../../lib/oauthStates";
import { __resetProviderCatalogCacheForTests } from "../../lib/providerCatalog";
import { getCurrentConfirm, resolveConfirm } from "../../lib/confirmDialog";
import { invokeMock, toastWarningMock } from "../../test/setup";
import type { ModelProvider } from "../../lib/modelLibrary";
import type { CatalogProvider } from "../../lib/providerCatalog";

const PRESET = "kimi-code-plan-cn";

/** 已落库的 oauth 条目(登录态由 mock 的 provider_oauth_status 决定)。 */
const PROVIDER_KIMI: ModelProvider = {
  id: "p_1a010001",
  name: "Kimi 套餐",
  preset_id: PRESET,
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
};

/** 同一条目的 api_key 形态(① 的起点:用户主动切到 OAuth)。 */
const PROVIDER_KIMI_APIKEY: ModelProvider = {
  ...PROVIDER_KIMI,
  auth_kind: "api_key",
};

/** 目录:PRESET 支持可启动 oauth;openai 是 coming 占位;custom 无 oauth。 */
const CATALOG: CatalogProvider[] = [
  {
    id: PRESET,
    name: "Kimi 套餐(CN)",
    family: "openai",
    api: "https://api.kimi.com/coding",
    endpoints: { chat: { base_url: "https://api.kimi.com/coding/v1" } },
    models: [{ id: "kimi-k2.5" }],
    auth_kinds: ["api_key", "oauth"],
    oauth: { flow: "device_code", coming: false },
    hidden: false,
  },
  {
    id: "openai",
    name: "OpenAI",
    family: "openai",
    api: "https://api.openai.com/v1",
    endpoints: { chat: { base_url: "https://api.openai.com/v1" } },
    models: [{ id: "gpt-5" }],
    auth_kinds: ["api_key", "oauth"],
    oauth: { flow: "browser_loopback", coming: true },
    hidden: false,
  },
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
];

type FlowState = "idle" | "pending" | "authorized" | "denied" | "expired" | "error";

/** Rust flow / keychain 的替身:start / cancel / logout 改它,status 读它。
 *  `userCode` 显式给 null 时覆盖派生值(pending 但无对照码的防御分支)。 */
let flow: {
  state: FlowState;
  error?: string | null;
  userCode?: string | null;
} = { state: "idle" };
let startError: string | null = null;

interface UpsertCall {
  provider: ModelProvider;
  apiKey: string | null;
  clearApiKey: boolean;
}

function upsertCalls(): UpsertCall[] {
  return invokeMock.mock.calls
    .filter(([cmd]) => cmd === "model_library_upsert")
    .map(([, args]) => args as UpsertCall);
}

function oauthCalls(cmd: string): unknown[][] {
  return invokeMock.mock.calls.filter(([c]) => c === cmd);
}

/** 默认 IPC:库列表 / 总览 / 目录 / upsert / provider_oauth_* 全量 mock。 */
function mockIpc(providers: ModelProvider[] = [PROVIDER_KIMI]) {
  let current = [...providers];
  invokeMock.mockImplementation((cmd: string, args?: unknown) => {
    if (cmd === "model_library_list") return Promise.resolve(current);
    if (cmd === "model_library_editor_get") {
      const provider = current.find((p) => p.id === (args as { providerId: string }).providerId);
      return Promise.resolve({ provider, revision: "legacy-v2", excluded_model_ids: [] });
    }
    if (cmd === "model_library_overview") {
      return Promise.resolve({ bindings: {}, key_present: {} });
    }
    if (cmd === "agents_list") return Promise.resolve({ agents: [], warnings: [] });
    if (cmd === "provider_catalog_list") return Promise.resolve(CATALOG);
    if (cmd === "model_library_upsert") {
      const p = (args as UpsertCall).provider;
      const stored = { ...p, auth_kind: p.auth_kind ?? current.find((row) => row.id === p.id)?.auth_kind, id: p.id || "p_new00001" };
      current = [...current.filter((x) => x.id !== stored.id), stored];
      return Promise.resolve({ providers: current, warnings: [] });
    }
    if (cmd === "provider_oauth_start") {
      if (startError) return Promise.reject(startError);
      flow = { state: "pending" };
      return Promise.resolve({
        provider_id: (args as { providerId: string }).providerId,
        state: "pending",
        user_code: "KIMI-1234",
        verification_url: "https://auth.kimi.com/verify",
        expires_in_secs: 600,
        interval_secs: 2,
      });
    }
    if (cmd === "provider_oauth_status") {
      const userCode =
        flow.userCode !== undefined
          ? flow.userCode
          : flow.state === "pending"
            ? "KIMI-1234"
            : null;
      return Promise.resolve({
        provider_id: (args as { providerId: string }).providerId,
        state: flow.state,
        user_code: userCode,
        verification_url: flow.state === "pending" ? "https://auth.kimi.com/verify" : null,
        error: flow.error ?? null,
      });
    }
    if (cmd === "provider_oauth_cancel") {
      flow = { state: "idle" };
      return Promise.resolve(undefined);
    }
    if (cmd === "provider_oauth_logout") {
      flow = { state: "idle" };
      return Promise.resolve({ providers: current, warnings: [] });
    }
    return Promise.resolve(undefined);
  });
}

beforeEach(() => {
  localStorage.clear();
  flow = { state: "idle" };
  startError = null;
  __resetAgentsCacheForTests();
  __resetModelUsageForTests();
  __resetOAuthStatesForTests();
  __resetProviderCatalogCacheForTests();
  toastWarningMock.mockClear();
  useStore.setState({
    modelProfiles: [builtinModelProfile()],
    modelLibraryProviders: [PROVIDER_KIMI],
    activeModelId: "builtin",
  });
  useAuth.setState({ snapshot: null, settled: true });
  invokeMock.mockReset();
  mockIpc();
});

afterEach(() => {
  if (getCurrentConfirm()) resolveConfirm(false);
});

/** 打开某条目的详情(双栏:点击左栏行)。 */
async function openDetail(id: string) {
  render(<SettingsModels />);
  await act(async () => {
    fireEvent.click(await screen.findByTestId(`settings-profile-item-${id}`));
  });
}

/** 切换认证方式 + 保存(两步都 await 落定)。 */
async function switchAuthKind(kind: "api_key" | "oauth") {
  fireEvent.change(screen.getByTestId("settings-auth-kind"), {
    target: { value: kind },
  });
  await act(async () => {
    fireEvent.click(screen.getByTestId("settings-detail-save"));
  });
}

describe("SettingsModels OAuth 认证方式选择器", () => {
  it("目录支持 oauth:两态可选,切到 oauth 后隐藏 API Key 输入并出现状态卡", async () => {
    mockIpc([PROVIDER_KIMI_APIKEY]);
    useStore.setState({ modelLibraryProviders: [PROVIDER_KIMI_APIKEY] });
    await openDetail("p_1a010001");
    const select = screen.getByTestId("settings-auth-kind") as HTMLSelectElement;
    expect(select.value).toBe("api_key");
    const options = Array.from(select.querySelectorAll("option"));
    expect(options.map((o) => o.value)).toEqual(["api_key", "oauth"]);
    expect(options.find((o) => o.value === "oauth")?.disabled).toBe(false);
    // api_key 形态:输入框在,状态卡不在
    expect(screen.getByTestId("settings-api-key")).toBeTruthy();
    expect(screen.queryByTestId("settings-oauth-card")).toBeNull();

    fireEvent.change(select, { target: { value: "oauth" } });
    expect(screen.queryByTestId("settings-api-key")).toBeNull();
    expect(screen.getByTestId("settings-oauth-card")).toBeTruthy();
  });

  it("目录无 oauth(自定义 / 无 preset):维持单态 disabled 选择器", async () => {
    const custom: ModelProvider = {
      ...PROVIDER_KIMI_APIKEY,
      id: "p_c0570001",
      name: "自建端点",
      preset_id: null,
    };
    mockIpc([custom]);
    useStore.setState({ modelLibraryProviders: [custom] });
    await openDetail("p_c0570001");
    await act(async () => {});
    // 无 preset 也查目录供端点反查视觉能力;目录无 oauth 声明时选择器
    // 仍维持单态 disabled。
    expect(
      invokeMock.mock.calls.some(([c]) => c === "provider_catalog_list"),
    ).toBe(true);
    const select = screen.getByTestId("settings-auth-kind") as HTMLSelectElement;
    expect(Array.from(select.querySelectorAll("option")).map((o) => o.value)).toEqual([
      "api_key",
    ]);
    expect(select.disabled).toBe(true);
  });

  it("目录 oauth 是 coming 占位:oauth 选项 disabled + 「即将支持」提示", async () => {
    const provider: ModelProvider = {
      ...PROVIDER_KIMI_APIKEY,
      id: "p_0a110001",
      name: "OpenAI",
      preset_id: "openai",
    };
    mockIpc([provider]);
    useStore.setState({ modelLibraryProviders: [provider] });
    await openDetail("p_0a110001");
    await waitFor(() => {
      const select = screen.getByTestId("settings-auth-kind") as HTMLSelectElement;
      const oauthOption = Array.from(select.querySelectorAll("option")).find(
        (o) => o.value === "oauth",
      );
      expect(oauthOption).toBeTruthy();
      expect(oauthOption!.disabled).toBe(true);
    });
    expect(screen.getByTestId("settings-auth-kind-oauth-coming")).toBeTruthy();
  });
});

describe("SettingsModels OAuth 状态卡", () => {
  it("① 切 OAuth → 保存(回传 auth_kind)→ 登录 → pending → 轮询转 authorized", async () => {
    mockIpc([PROVIDER_KIMI_APIKEY]);
    useStore.setState({ modelLibraryProviders: [PROVIDER_KIMI_APIKEY] });
    await openDetail("p_1a010001");
    await switchAuthKind("oauth");
    // 保存回传 auth_kind=oauth(Rust 侧 validate_oauth_switch 据此放行)
    const calls = upsertCalls();
    expect(calls.length).toBe(1);
    expect(calls[0]!.provider.auth_kind).toBe("oauth");
    // 保存落定后不再是脏草稿 → 登录可用
    const login = (await screen.findByTestId("settings-oauth-login")) as HTMLButtonElement;
    await waitFor(() => expect(login.disabled).toBe(false));
    await act(async () => {
      fireEvent.click(login);
    });
    // pending:user_code 上屏 + 验证链接按钮 + 取消
    expect(oauthCalls("provider_oauth_start").length).toBe(1);
    const code = await screen.findByTestId("settings-oauth-user-code");
    expect(code.textContent).toContain("KIMI-1234");
    expect(screen.getByTestId("settings-oauth-open-url")).toBeTruthy();
    expect(screen.getByTestId("settings-oauth-pending-hint")).toBeTruthy();
    expect(screen.getByTestId("settings-oauth-cancel")).toBeTruthy();
    // 轮询(2s 一次,仅 pending 期间)读到 authorized → 卡片转「已登录」
    flow = { state: "authorized" };
    await waitFor(
      () => {
        expect(screen.getByTestId("settings-oauth-authorized")).toBeTruthy();
      },
      { timeout: 5000 },
    );
    expect(screen.getByTestId("settings-oauth-relogin")).toBeTruthy();
    expect(screen.getByTestId("settings-oauth-logout")).toBeTruthy();
  }, 15000);

  it("② authorized:重新登录重新发起 start;取消回 idle", async () => {
    flow = { state: "authorized" };
    await openDetail("p_1a010001");
    await screen.findByTestId("settings-oauth-authorized");
    // 重新登录 → start → pending
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-oauth-relogin"));
    });
    expect(oauthCalls("provider_oauth_start").length).toBe(1);
    expect(await screen.findByTestId("settings-oauth-user-code")).toBeTruthy();
    // 取消 → cancel → 状态回 idle(登录按钮回来)
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-oauth-cancel"));
    });
    expect(oauthCalls("provider_oauth_cancel").length).toBe(1);
    await screen.findByTestId("settings-oauth-login");
  });

  it("② authorized:退出登录调 logout,库镜像照常应用(不改写 auth_kind)", async () => {
    flow = { state: "authorized" };
    await openDetail("p_1a010001");
    await screen.findByTestId("settings-oauth-logout");
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-oauth-logout"));
    });
    expect(oauthCalls("provider_oauth_logout").length).toBe(1);
    // 退出后:易失状态清掉 → 登录按钮回来;auth_kind 仍 oauth(登出只清凭据)
    await screen.findByTestId("settings-oauth-login");
    expect(
      useStore.getState().modelLibraryProviders.find((p) => p.id === "p_1a010001")
        ?.auth_kind,
    ).toBe("oauth");
  });

  it("② denied / expired / error 三态:文案 + 重新登录入口", async () => {
    flow = { state: "denied" };
    const { unmount } = render(<SettingsModels />);
    await act(async () => {
      fireEvent.click(await screen.findByTestId("settings-profile-item-p_1a010001"));
    });
    expect(await screen.findByTestId("settings-oauth-denied")).toBeTruthy();
    expect(screen.getByTestId("settings-oauth-relogin")).toBeTruthy();
    unmount();

    __resetOAuthStatesForTests();
    flow = { state: "expired" };
    render(<SettingsModels />);
    await act(async () => {
      fireEvent.click(await screen.findByTestId("settings-profile-item-p_1a010001"));
    });
    const expired = await screen.findByTestId("settings-oauth-expired");
    expect(expired.textContent).toContain("过期");
    expect(screen.getByTestId("settings-oauth-relogin")).toBeTruthy();
  });

  it("② error 态:固定哨兵经 localizeAgentError 本地化(不露裸 sentinel)", async () => {
    flow = { state: "error", error: "oauth_poll_failed" };
    await openDetail("p_1a010001");
    const card = await screen.findByTestId("settings-oauth-error");
    expect(card.textContent).toContain("网络");
    expect(card.textContent).not.toContain("oauth_poll_failed");
    expect(screen.getByTestId("settings-oauth-relogin")).toBeTruthy();
  });

  it("② 并发 start 被取代:重拉真实状态,不写裸 error 哨兵", async () => {
    flow = { state: "authorized" };
    startError = "oauth_flow_superseded";
    await openDetail("p_1a010001");
    await screen.findByTestId("settings-oauth-authorized");
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-oauth-relogin"));
    });

    await screen.findByTestId("settings-oauth-authorized");
    expect(screen.queryByTestId("settings-oauth-error")).toBeNull();
    expect(document.body.textContent).not.toContain("oauth_flow_superseded");
    expect(oauthCalls("provider_oauth_status").length).toBeGreaterThan(0);
  });

  it("③ 脏草稿 / 未保存:登录禁用 + 「请先保存」提示", async () => {
    mockIpc([PROVIDER_KIMI_APIKEY]);
    useStore.setState({ modelLibraryProviders: [PROVIDER_KIMI_APIKEY] });
    await openDetail("p_1a010001");
    fireEvent.change(screen.getByTestId("settings-auth-kind"), {
      target: { value: "oauth" },
    });
    const login = screen.getByTestId("settings-oauth-login") as HTMLButtonElement;
    expect(login.disabled).toBe(true);
    expect(screen.getByTestId("settings-oauth-save-first")).toBeTruthy();
    // 脏草稿点登录不发 IPC
    fireEvent.click(login);
    expect(oauthCalls("provider_oauth_start").length).toBe(0);
  });

  // review M-3:pending 但 user_code 缺失(非状态形状防御)时,取消入口
  // 必须仍在 —— 否则用户卡在既无对照码又无取消的死角(旧实现会落到末
  // 分支渲染「重新登录」)。
  it("③b pending 但 user_code 缺失:取消入口仍在,不落「重新登录」死角(review M-3)", async () => {
    flow = { state: "pending", userCode: null };
    await openDetail("p_1a010001");
    expect(await screen.findByTestId("settings-oauth-cancel")).toBeTruthy();
    expect(screen.getByTestId("settings-oauth-pending-hint")).toBeTruthy();
    expect(screen.queryByTestId("settings-oauth-user-code")).toBeNull();
    // 不得出现「重新登录」/「登录」按钮(pending 分支独占)
    expect(screen.queryByTestId("settings-oauth-relogin")).toBeNull();
    expect(screen.queryByTestId("settings-oauth-login")).toBeNull();
    // 取消动作照常可用
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-oauth-cancel"));
    });
    expect(oauthCalls("provider_oauth_cancel").length).toBe(1);
  });

  // review M-4:authorized + 草稿脏 → 「重新登录」禁用,必须给原因提示
  // (旧实现只在末分支渲染提示,灰按钮无解释)。
  it("④b authorized + 脏草稿:重新登录禁用并给出原因提示(review M-4)", async () => {
    flow = { state: "authorized" };
    await openDetail("p_1a010001");
    await screen.findByTestId("settings-oauth-authorized");
    expect(screen.queryByTestId("settings-oauth-save-first")).toBeNull();
    fireEvent.change(screen.getByTestId("settings-profile-name"), {
      target: { value: "Kimi 套餐(改名)" },
    });
    const relogin = screen.getByTestId("settings-oauth-relogin") as HTMLButtonElement;
    expect(relogin.disabled).toBe(true);
    expect(screen.getByTestId("settings-oauth-save-first")).toBeTruthy();
    // 退出登录不受脏草稿影响(只清凭据,不读库状态)
    expect(
      (screen.getByTestId("settings-oauth-logout") as HTMLButtonElement).disabled,
    ).toBe(false);
  });

  it("⑤ auth_kind 未脏时 upsert 不回传该键(防洗掉既存 oauth);脏才回传", async () => {
    await openDetail("p_1a010001");
    expect((screen.getByTestId("settings-auth-kind") as HTMLSelectElement).value).toBe(
      "oauth",
    );
    // 只改名称(不碰认证方式)→ payload 不含 auth_kind
    fireEvent.change(screen.getByTestId("settings-profile-name"), {
      target: { value: "Kimi 套餐(改名)" },
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    let calls = upsertCalls();
    expect(calls.length).toBe(1);
    expect("auth_kind" in calls[0]!.provider).toBe(false);
    // review M-5①:保存后的草稿回灌不得把 auth_kind 洗成 api_key ——
    // OAuth 卡仍在、选择器仍为 oauth(providerLocal 带生效值)。
    expect((screen.getByTestId("settings-auth-kind") as HTMLSelectElement).value).toBe(
      "oauth",
    );
    expect(screen.getByTestId("settings-oauth-card")).toBeTruthy();
    // 显式切回 api_key(脏)→ 回传
    await switchAuthKind("api_key");
    calls = upsertCalls();
    expect(calls.length).toBe(2);
    expect(calls[1]!.provider.auth_kind).toBe("api_key");
  });

  it("⑦ upsert 拒 model_provider_oauth_unsupported:<id> → 本地化告警(不露裸 sentinel)", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "model_library_list") return Promise.resolve([PROVIDER_KIMI_APIKEY]);
      if (cmd === "model_library_editor_get") return Promise.resolve({ provider: PROVIDER_KIMI_APIKEY, revision: "legacy-v2", excluded_model_ids: [] });
      if (cmd === "model_library_overview") {
        return Promise.resolve({ bindings: {}, key_present: {} });
      }
      if (cmd === "agents_list") return Promise.resolve({ agents: [], warnings: [] });
      if (cmd === "provider_catalog_list") return Promise.resolve(CATALOG);
      if (cmd === "model_library_upsert") {
        // Tauri invoke 的 reject 是裸字符串(Rust Err(String));哨兵形态
        // 与生产一致,mock 不包 Error(否则 localizeAgentError 匹配不到)。
        return Promise.reject("model_provider_oauth_unsupported:p_1a010001");
      }
      return Promise.resolve(undefined);
    });
    useStore.setState({ modelLibraryProviders: [PROVIDER_KIMI_APIKEY] });
    await openDetail("p_1a010001");
    await switchAuthKind("oauth");
    const warned = toastWarningMock.mock.calls.map((c) => c[0]).join("\n");
    expect(warned).toContain("不支持 OAuth");
    expect(warned).not.toContain("model_provider_oauth_unsupported");
  });

  // 未保存的认证选择不会被已保存凭据的发现路径消费。
  it("未保存的认证切换阻止发现并保留草稿", async () => {
    await openDetail("p_1a010001");
    // 用户把认证方式切到 api_key(未保存、脏)
    fireEvent.change(screen.getByTestId("settings-auth-kind"), {
      target: { value: "api_key" },
    });
    // 未保存认证不能查询已保存账号。
    const base = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((cmd: string, args?: unknown) => {
      if (cmd === "model_library_fetch_models") {
        return Promise.resolve({ status: "online", providers: [PROVIDER_KIMI], error: null });
      }
      return base(cmd, args);
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-models-discover"));
    });
    expect(oauthCalls("model_library_fetch_models")).toEqual([]);
    // 草稿的认证选择不变。
    expect((screen.getByTestId("settings-auth-kind") as HTMLSelectElement).value).toBe(
      "api_key",
    );
    // 脏标记也仍在:保存回传 api_key(未被 rebase 重置)
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    const calls = upsertCalls();
    expect(calls.at(-1)!.provider.auth_kind).toBe("api_key");
  });
});

describe("SettingsModels OAuth 凭据与在线抓取的联动", () => {
  // review round-4 I-1:oauth → api_key 保存时 Rust 侧撤销 token,但易失缓存的
  // authorized 若不作废,同一挂载期内回切 oauth 仍会显示「已登录」,保存尾部
  // 的 oauthNotReady 也会误判 → 强制抓取打到无凭据端点上并持久化失败。
  it("⑩ oauth → api_key → oauth 往返:陈旧 authorized 必须作废", async () => {
    flow = { state: "authorized" };
    await openDetail("p_1a010001");
    await screen.findByTestId("settings-oauth-authorized");
    // 切到 api_key 保存 = Rust 撤销 token(替身同步把状态置回 idle)。
    flow = { state: "idle" };
    await switchAuthKind("api_key");
    // 回切 oauth 并保存:必须重新拉状态,显示「登录」而不是旧 authorized。
    await switchAuthKind("oauth");
    await waitFor(() =>
      expect(screen.queryByTestId("settings-oauth-authorized")).toBeNull(),
    );
    expect(screen.getByTestId("settings-oauth-login")).toBeTruthy();
  });

  // review round-4 M-2:未登录 OAuth 的保存不得触发在线抓取(否则
  // `model_fetch_oauth_not_logged_in` 会被持久化进库,详情页留误导性错误)。
  it("未登录和登录后保存都不自动发现", async () => {
    // id 用合法 p_<8hex>:非 hex 的草稿 id 会被当 legacy 置空、由 Rust 另铸
    // 新 id,保存前后就不是同一条目了(mock 也模拟不出)。
    const id = "p_0a1b2c3d";
    // fetched_at 非空:隔离触发点 3(打开详情页的自动抓),只看保存分支。
    const provider: ModelProvider = {
      ...PROVIDER_KIMI_APIKEY,
      id,
      models_fetched_at: "2026-10-01T00:00:00Z",
    };
    flow = { state: "idle" };
    mockIpc([provider]);
    useStore.setState({ modelLibraryProviders: [provider] });
    await openDetail(id);
    // api_key 形态下输入新 key,再切到 oauth 保存 → 走 keyWasWritten 分支。
    fireEvent.change(screen.getByTestId("settings-api-key"), {
      target: { value: "sk-not-logged-in" },
    });
    await switchAuthKind("oauth");
    await act(async () => {});
    expect(oauthCalls("model_library_fetch_models")).toHaveLength(0);

    // 登录完成(替身与缓存同时置 authorized —— 首次保存的强制刷新可能
    // 仍在途,只改缓存会被它用旧的 idle 覆盖;fetched_at 已非空,触发点 3
    // 不打扰)。
    flow = { state: "authorized" };
    setOAuthStatus({
      provider_id: id,
      state: "authorized",
      user_code: null,
      verification_url: null,
      error: null,
    });
    // 同一条目再写一次新 key 保存 → 恰好一次抓取。
    fireEvent.change(screen.getByTestId("settings-auth-kind"), {
      target: { value: "api_key" },
    });
    fireEvent.change(screen.getByTestId("settings-api-key"), {
      target: { value: "sk-authorized" },
    });
    fireEvent.change(screen.getByTestId("settings-auth-kind"), {
      target: { value: "oauth" },
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    await act(async () => {});
    expect(oauthCalls("model_library_fetch_models")).toHaveLength(0);
  });
});

describe("SettingsModels 左栏 OAuth 状态点", () => {
  /// review I:缓存是模块级易失的(只被 logout 清),不能「有缓存就跳过
  /// 自动刷新」—— Rust 侧的 expired 标记只有 `provider_oauth_status` 读得到,
  /// 跳过会让设置页在 token 被上游拒后永久显示「已登录」。
  it("⑨ 重开设置页必须重新拉状态:缓存 authorized 不得掩盖 Rust 侧 expired", async () => {
    setOAuthStatus({
      provider_id: PROVIDER_KIMI.id,
      state: "authorized",
      user_code: null,
      verification_url: null,
      error: null,
    });
    flow = { state: "expired" };
    render(<SettingsModels />);
    await waitFor(() =>
      expect(oauthCalls("provider_oauth_status").length).toBeGreaterThan(0),
    );
    const dot = await screen.findByTestId("settings-entry-status-p_1a010001");
    await waitFor(() => expect(dot.className).toContain("status-dot--off"));
    await act(async () => {
      fireEvent.click(dot);
    });
    expect(screen.getByTestId("settings-oauth-expired")).toBeTruthy();
  });

  it("⑥ authorized → 绿点「可用」;expired → 灰点「登录已过期」", async () => {
    flow = { state: "authorized" };
    const { unmount } = render(<SettingsModels />);
    const dot = await screen.findByTestId("settings-entry-status-p_1a010001");
    await waitFor(() => expect(dot.className).toContain("status-dot--ok"));
    expect(dot.title).toBe("可用");
    unmount();

    __resetOAuthStatesForTests();
    flow = { state: "expired" };
    render(<SettingsModels />);
    const dot2 = await screen.findByTestId("settings-entry-status-p_1a010001");
    await waitFor(() => expect(dot2.className).toContain("status-dot--off"));
    expect(dot2.title).toContain("过期");
  });
});
