// SettingsModels 状态卡接线测试(2026-10-12 设置页重设计 Task 5):
// 条目行 = 状态点(keychain key 存在性 + 端点启用)+ agent 绑定标签
// (display_name 反查);内置条目行按「登录 + 付费」判定。
// 纯函数判定本身的真值表在 lib/__tests__/modelStatus.test.ts。

import { beforeEach, describe, expect, it } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import { SettingsModels } from "../SettingsModels";
import { useStore, builtinModelProfile } from "../../lib/store";
import { useAuth, type EntitlementSnapshot } from "../../lib/auth";
import { __resetAgentsCacheForTests } from "../../lib/agentsCache";
import { invokeMock } from "../../test/setup";
import type { AgentsListResult } from "../../lib/agents";
import type { ModelProvider } from "../../lib/modelLibrary";

// 2026-10-16(供应商分层 Task 11):fixture 换 v2 —— ModelProvider(端点
// 不带 model)+ models 清单;keychain key / 绑定 / 用量探测全部按
// provider id(p_…)。
const ENTRY_OK: ModelProvider = {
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
  models: [{ id: "deepseek-chat" }],
};

const ENTRY_NO_KEY: ModelProvider = {
  id: "p_bbbb0002",
  name: "OpenRouter",
  chat: {
    base_url: "https://openrouter.ai/api/v1",
    reasoning_model: null,
    thinking: "off",
    max_context_messages: 50,
  },
  anthropic: null,
  openai: null,
  models: [{ id: "openai/gpt-4o-mini" }],
};

const AGENTS: AgentsListResult = {
  agents: [
    {
      id: "kimi-code",
      display_name: "Kimi Code",
      homepage: null,
      installed: true,
      version: "0.40.0",
      install_methods: [],
      can_uninstall: true,
      can_update: true,
      detect_command: "kimi",
      extra_commands: [],
      aliases: [],
      launch_command: "kimi",
      resume_command: "kimi --continue",
      bin_path: null,
      runtime_visible: true,
      repair_available: false,
    },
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
      bin_path: null,
      runtime_visible: true,
      repair_available: false,
    },
  ],
  warnings: [],
};

/** 登录 + 付费的 entitlement 快照(monthly,到期日在未来)。 */
function paidSnapshot(): EntitlementSnapshot {
  return {
    user_id: "u_1",
    provider: "wechat",
    nickname: null,
    email: null,
    plan: "monthly",
    status: "active",
    has_access: true,
    trial_started_at: null,
    trial_expires_at: null,
    subscription_expires_at: new Date(Date.now() + 86400_000).toISOString(),
    verified_at: new Date().toISOString(),
  };
}

function mockIpc() {
  invokeMock.mockImplementation((cmd: string) => {
    if (cmd === "model_library_overview") {
      return Promise.resolve({
        // p_aaaa0001 被 kimi-code 与 claude-code 经网关接入(via=true);
        // p_bbbb0002 无绑定。2026-10-16 Task 6/7:bindings 值是
        // { provider_id, model_id, via_gateway } 对象形状;「在用」标签
        // 只统计 via_gateway === true(§20.5)。
        bindings: {
          "kimi-code": { provider_id: "p_aaaa0001", model_id: "deepseek-chat", via_gateway: true },
          "claude-code": { provider_id: "p_aaaa0001", model_id: "deepseek-chat", via_gateway: true },
        },
        key_present: { p_aaaa0001: true, p_bbbb0002: false },
      });
    }
    if (cmd === "agents_list") return Promise.resolve(AGENTS);
    if (cmd === "model_library_list") return Promise.resolve([ENTRY_OK, ENTRY_NO_KEY]);
    return Promise.resolve(undefined);
  });
}

beforeEach(() => {
  localStorage.clear();
  __resetAgentsCacheForTests();
  useStore.setState({
    modelProfiles: [builtinModelProfile()],
    modelLibraryProviders: [ENTRY_OK, ENTRY_NO_KEY],
    activeModelId: "builtin",
  });
  useAuth.setState({ snapshot: null, settled: true });
  invokeMock.mockReset();
  mockIpc();
});

describe("SettingsModels 状态卡(Task 5)", () => {
  it("BYOK 条目:key 存在 + 端点启用 → 绿点;绑定标签按字典序显示 display_name", async () => {
    render(<SettingsModels />);
    const dot = await screen.findByTestId("settings-entry-status-p_aaaa0001");
    await waitFor(() => expect(dot.className).toContain("status-dot--ok"));
    expect(dot.title).toBe("可用");
    const bindings = await screen.findByTestId("settings-entry-bindings-p_aaaa0001");
    // boundAgentIds 按 agent_id 字典序:claude-code 在 kimi-code 前
    await waitFor(() =>
      expect(bindings.textContent).toBe("Claude Code · Kimi Code"),
    );
  });

  it("BYOK 条目:key 缺失 → 灰点 + 「未配置 API Key」;无绑定不渲染标签", async () => {
    render(<SettingsModels />);
    const dot = await screen.findByTestId("settings-entry-status-p_bbbb0002");
    await waitFor(() => expect(dot.className).toContain("status-dot--off"));
    expect(dot.title).toBe("未配置 API Key");
    expect(screen.queryByTestId("settings-entry-bindings-p_bbbb0002")).toBeNull();
  });

  it("内置条目:未登录 → 灰点「未登录」;登录 + 付费 → 绿点「可用」", async () => {
    const { unmount } = render(<SettingsModels />);
    const dot = await screen.findByTestId("settings-entry-status-builtin");
    expect(dot.className).toContain("status-dot--off");
    expect(dot.title).toBe("未登录");
    unmount();

    useAuth.setState({ snapshot: paidSnapshot(), settled: true });
    render(<SettingsModels />);
    const dot2 = await screen.findByTestId("settings-entry-status-builtin");
    expect(dot2.className).toContain("status-dot--ok");
    expect(dot2.title).toBe("可用");
  });

  it("overview 缺失(命令无返回)→ 状态点按 key 未知降级为灰点,不渲染绑定标签", async () => {
    invokeMock.mockImplementation((cmd: string) =>
      cmd === "agents_list" ? Promise.resolve(AGENTS) : Promise.resolve(undefined),
    );
    render(<SettingsModels />);
    const dot = await screen.findByTestId("settings-entry-status-p_aaaa0001");
    expect(dot.className).toContain("status-dot--off");
    expect(dot.title).toBe("未配置 API Key");
    expect(screen.queryByTestId("settings-entry-bindings-p_aaaa0001")).toBeNull();
  });

  // 2026-10-15 UI 收敛(§20.5):「在用」标签只统计 via_gateway === true 的
  // 绑定 —— via=false 的绑定只是占位(Revoke,库模型不直达该 agent)。
  it("via=false 的绑定不计入「在用」标签(只占位,不直达)", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "model_library_overview") {
        return Promise.resolve({
          bindings: {
            "kimi-code": { provider_id: "p_aaaa0001", model_id: "deepseek-chat", via_gateway: true },
            "claude-code": { provider_id: "p_aaaa0001", model_id: "deepseek-chat", via_gateway: false },
          },
          key_present: { p_aaaa0001: true, p_bbbb0002: false },
        });
      }
      if (cmd === "agents_list") return Promise.resolve(AGENTS);
      if (cmd === "model_library_list") return Promise.resolve([ENTRY_OK, ENTRY_NO_KEY]);
      return Promise.resolve(undefined);
    });
    render(<SettingsModels />);
    const bindings = await screen.findByTestId("settings-entry-bindings-p_aaaa0001");
    // 只有 via=true 的 kimi-code;via=false 的 claude-code 不出现。
    await waitFor(() => expect(bindings.textContent).toBe("Kimi Code"));
  });
});
