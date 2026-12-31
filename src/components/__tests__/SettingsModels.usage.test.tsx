// SettingsModels 用量行接线测试(2026-10-12 设置页重设计 Task 8):
// mount(overview 就绪)后对 BYOK 条目批量探测;状态卡副行渲染
// 余额 / 不支持 / 失败+刷新;usage auth 失败驱动状态点变黄(warn)。
// store 本体(TTL/并发/在途去重)在 lib/__tests__/modelUsage.test.ts。

import { beforeEach, describe, expect, it } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { SettingsModels } from "../SettingsModels";
import { useStore, builtinModelProfile } from "../../lib/store";
import { useAuth } from "../../lib/auth";
import { __resetAgentsCacheForTests } from "../../lib/agentsCache";
import { __resetModelUsageForTests } from "../../lib/modelUsage";
import { invokeMock } from "../../test/setup";
import type { ModelProvider } from "../../lib/modelLibrary";

const ENTRY_DS: ModelProvider = {
  id: "p_aaaa0001",
  name: "DeepSeek 官方",
  chat: {
    base_url: "https://api.deepseek.com/v1",
    reasoning_model: null,
    thinking: "off",
    max_context_messages: 50,
  },
  anthropic: null,
  openai: null,
  models: [{ id: "deepseek-flash" }],
};

const ENTRY_OAUTH: ModelProvider = {
  id: "p_cccc0003",
  name: "Kimi OAuth",
  chat: null,
  anthropic: null,
  openai: { base_url: "https://api.kimi.com/coding/v1" },
  auth_kind: "oauth",
  models: [{ id: "kimi-for-coding" }],
};

const ENTRY_MOON: ModelProvider = {
  id: "p_bbbb0002",
  name: "Moonshot",
  chat: {
    base_url: "https://api.moonshot.cn/v1",
    reasoning_model: null,
    thinking: "off",
    max_context_messages: 50,
  },
  anthropic: null,
  openai: null,
  models: [{ id: "kimi-k2.6" }],
};

/** probeResults: id → model_usage_probe 返回体(缺省 unsupported)。
 *  keyPresent 缺省两条目都有 key;传值可构造「无 key 条目」场景。
 *  2026-10-16 Task 10:wire 入参 entryId → providerId;Task 11 起组件 /
 *  store 同步 provider 化(fixture 为 v2 ModelProvider 形状)。 */
function mockIpc(
  probeResults: Record<string, unknown>,
  keyPresent: Record<string, boolean> = { p_aaaa0001: true, p_bbbb0002: true },
  providers: ModelProvider[] = [ENTRY_DS, ENTRY_MOON],
) {
  invokeMock.mockImplementation((cmd: string, args?: unknown) => {
    if (cmd === "model_library_overview") {
      return Promise.resolve({
        bindings: {},
        key_present: keyPresent,
      });
    }
    if (cmd === "agents_list") return Promise.resolve({ agents: [], warnings: [] });
    if (cmd === "model_library_list") return Promise.resolve(providers);
    if (cmd === "model_usage_probe") {
      const id = (args as { providerId: string }).providerId;
      return Promise.resolve(probeResults[id] ?? { status: "unsupported" });
    }
    return Promise.resolve(undefined);
  });
}

function probeCalls(providerId: string): number {
  return invokeMock.mock.calls.filter(
    ([cmd, args]) =>
      cmd === "model_usage_probe" &&
      (args as { providerId: string }).providerId === providerId,
  ).length;
}

beforeEach(() => {
  localStorage.clear();
  __resetAgentsCacheForTests();
  __resetModelUsageForTests();
  useStore.setState({
    modelProfiles: [builtinModelProfile()],
    modelLibraryProviders: [ENTRY_DS, ENTRY_MOON],
    activeModelId: "builtin",
  });
  useAuth.setState({ snapshot: null, settled: true });
  invokeMock.mockReset();
});

describe("SettingsModels 用量行(Task 8)", () => {
  it("mount 后对每个 BYOK 条目探测一次;内置条目不探测", async () => {
    mockIpc({ p_aaaa0001: { status: "ok", kind: "balance", balance: 18.3, currency: "CNY" } });
    render(<SettingsModels />);
    await waitFor(() => expect(probeCalls("p_aaaa0001")).toBe(1));
    await waitFor(() => expect(probeCalls("p_bbbb0002")).toBe(1));
    // 内置条目不经库条目列表,天然不被探测(无 settings-entry-usage-builtin)
    expect(screen.queryByTestId("settings-entry-usage-builtin")).toBeNull();
  });

  it("ok + balance:副行显示「余额 ¥18.30 · 刚刚」", async () => {
    mockIpc({ p_aaaa0001: { status: "ok", kind: "balance", balance: 18.3, currency: "CNY" } });
    render(<SettingsModels />);
    const line = await screen.findByTestId("settings-entry-usage-p_aaaa0001");
    await waitFor(() => {
      expect(line.textContent).toContain("余额");
      expect(line.textContent).toContain("18.30");
      expect(line.textContent).toContain("刚刚");
    });
  });

  it("ok + balance 无币种(moonshot):纯数字两位小数", async () => {
    mockIpc({ p_bbbb0002: { status: "ok", kind: "balance", balance: 9.5 } });
    render(<SettingsModels />);
    const line = await screen.findByTestId("settings-entry-usage-p_bbbb0002");
    await waitFor(() => expect(line.textContent).toContain("9.50"));
  });

  it("unsupported:dim 文案,无刷新按钮,状态点不受影响", async () => {
    mockIpc({});
    render(<SettingsModels />);
    const line = await screen.findByTestId("settings-entry-usage-p_aaaa0001");
    await waitFor(() => expect(line.textContent).toContain("该服务商不提供用量查询"));
    expect(screen.queryByTestId("settings-entry-usage-retry-p_aaaa0001")).toBeNull();
    const dot = await screen.findByTestId("settings-entry-status-p_aaaa0001");
    expect(dot.className).toContain("status-dot--ok");
  });

  it("error auth:状态点变黄(warn)+ 失败文案 + 刷新按钮强制重探", async () => {
    mockIpc({
      p_aaaa0001: { status: "error", error_kind: "auth", message: "http 401" },
    });
    render(<SettingsModels />);
    const dot = await screen.findByTestId("settings-entry-status-p_aaaa0001");
    await waitFor(() => expect(dot.className).toContain("status-dot--warn"));
    expect(dot.title).toBe("key 已失效(401/403)");
    const line = await screen.findByTestId("settings-entry-usage-p_aaaa0001");
    expect(line.textContent).toContain("key 已失效(401/403)");

    // 点击刷新:force 重探;第二次返回 ok → 副行切到余额,状态点回绿。
    let calls = 0;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "model_usage_probe") {
        calls++;
        return Promise.resolve({ status: "ok", kind: "balance", balance: 20, currency: "CNY" });
      }
      if (cmd === "model_library_overview") {
        return Promise.resolve({ bindings: {}, key_present: { p_aaaa0001: true, p_bbbb0002: true } });
      }
      if (cmd === "agents_list") return Promise.resolve({ agents: [], warnings: [] });
      return Promise.resolve(undefined);
    });
    fireEvent.click(await screen.findByTestId("settings-entry-usage-retry-p_aaaa0001"));
    await waitFor(() => expect(calls).toBe(1));
    // 重探经过 loading 态,旧 span 卸载 —— 必须重新查询,不能沿用旧节点引用。
    const line2 = await screen.findByTestId("settings-entry-usage-p_aaaa0001");
    await waitFor(() => expect(line2.textContent).toContain("20.00"));
    await waitFor(() => expect(dot.className).toContain("status-dot--ok"));
  });

  it("error network:失败文案 + 刷新按钮,但状态点保持原色(非 auth 不变黄)", async () => {
    mockIpc({
      p_aaaa0001: { status: "error", error_kind: "network", message: "timeout" },
    });
    render(<SettingsModels />);
    const line = await screen.findByTestId("settings-entry-usage-p_aaaa0001");
    await waitFor(() => expect(line.textContent).toContain("用量查询失败(网络)"));
    const dot = await screen.findByTestId("settings-entry-status-p_aaaa0001");
    expect(dot.className).toContain("status-dot--ok");
  });

  it("F4:error internal(本地凭据读取 / 刷新失败):用量行显示内部故障文案,状态点不染黄", async () => {
    // 2026-10-12 发版 review round-1 F4:keychain Err 单列
    // error/internal —— 本地故障不是「key 失效」,状态点保持原色。
    // Phase 3 Task 6(2026-10-18):internal 文案扩为「读取本地凭据或刷新
    // 登录状态失败」(OAuth 的 resolve_bearer 失败也归 internal),断言同步。
    mockIpc({
      p_aaaa0001: { status: "error", error_kind: "internal", message: "keychain_read_failed" },
    });
    render(<SettingsModels />);
    const line = await screen.findByTestId("settings-entry-usage-p_aaaa0001");
    await waitFor(() =>
      expect(line.textContent).toContain("读取本地凭据或刷新登录状态失败"),
    );
    const dot = await screen.findByTestId("settings-entry-status-p_aaaa0001");
    expect(dot.className).toContain("status-dot--ok");
    expect(dot.className).not.toContain("status-dot--warn");
  });

  it("review M-4:oauth provider 即使 key_present=false 也进入自动用量探测", async () => {
    // OAuth 凭据不在 keychain api_key 面(key_present 恒 false),但 Task 6
    // 的 ProbeOAuth 已在命令层接通;自动探测过滤必须放行 auth_kind=oauth。
    useStore.setState({
      modelProfiles: [builtinModelProfile()],
      modelLibraryProviders: [ENTRY_OAUTH],
      activeModelId: "builtin",
    });
    mockIpc({}, { p_cccc0003: false }, [ENTRY_OAUTH]);
    render(<SettingsModels />);
    await waitFor(() => expect(probeCalls("p_cccc0003")).toBe(1));
    // Kimi 无 adapter → unsupported 行照常渲染(不误报 auth)。
    const line = await screen.findByTestId("settings-entry-usage-p_cccc0003");
    await waitFor(() => expect(line.textContent).toContain("该服务商不提供用量查询"));
  });

  it("key 缺失条目:不发起探测、状态点灰、无黄点、无用量错误行(spec §4.2 回归)", async () => {
    // 终审 Important 回归:无 key 条目被探测只会得到 error/auth "no_key",
    // 渲染处再把灰点压成黄点并显示「key 已失效」—— 违背 spec(无 key = 灰点)。
    mockIpc(
      // 防御纵深验证:即使后端对无 key 条目回了 no_key,渲染也不得变黄。
      { p_aaaa0001: { status: "error", error_kind: "auth", message: "no_key" } },
      { p_aaaa0001: false, p_bbbb0002: true },
    );
    render(<SettingsModels />);
    // 等有 key 的条目探测完成,证明批量探测这一轮已经跑过。
    await waitFor(() => expect(probeCalls("p_bbbb0002")).toBe(1));
    // 无 key 条目必须零探测(省一次注定 no_key 的 keychain 往返)。
    expect(probeCalls("p_aaaa0001")).toBe(0);
    const dot = await screen.findByTestId("settings-entry-status-p_aaaa0001");
    expect(dot.className).toContain("status-dot--off");
    expect(dot.className).not.toContain("status-dot--warn");
    expect(dot.title).toBe("未配置 API Key");
    expect(screen.queryByTestId("settings-entry-usage-p_aaaa0001")).toBeNull();
  });
});
