// Chat 空态的 OAuth 提示(2026-10-18 review):未登录 / 过期时给出可行动
// 文案,authorized 时不出现。此前整段无测试 —— 删掉条件里的任一态都不
// 会有用例变红。
import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import { Chat } from "../Chat";
import { useStore } from "../../lib/store";
import {
  __resetOAuthStatesForTests,
  setOAuthStatus,
} from "../../lib/oauthStates";
import { invokeMock } from "../../test/setup";
import type { ModelProvider } from "../../lib/modelLibrary";
import type { ProviderOAuthStatus } from "../../lib/providerOauth";

vi.mock("../MessageItem", () => ({
  MessageItem: () => null,
}));
vi.mock("../Composer", () => ({
  Composer: () => <div data-testid="composer" />,
}));
vi.mock("../ChatAuthGate", () => ({
  ChatAuthGate: ({ children }: { children: React.ReactNode }) => children,
  useChatAccessLocked: () => false,
}));
vi.mock("../TodoDock", () => ({ TodoDock: () => null }));

const PROVIDER: ModelProvider = {
  id: "p_kimi0001",
  name: "Kimi 套餐",
  preset_id: "kimi-code-plan-cn",
  auth_kind: "oauth",
  chat: null,
  anthropic: null,
  openai: {
    base_url: "https://api.kimi.com/coding/v1",
    wire: "chat",
    enabled: true,
  },
  models: [{ id: "kimi-for-coding", enabled: true, source: "manual" }],
};

/** 预置易失缓存(直接落缓存,不依赖 IPC;补拉路径由 SettingsModels 用例覆盖)。 */
function seedStatus(state: ProviderOAuthStatus["state"]) {
  setOAuthStatus({
    provider_id: PROVIDER.id,
    state,
    user_code: null,
    verification_url: null,
    error: null,
  });
}

beforeEach(() => {
  localStorage.clear();
  // jsdom 没有 scrollTo(Chat 的自动滚底 effect 会调用)
  Object.defineProperty(HTMLElement.prototype, "scrollTo", {
    value: () => {},
    writable: true,
  });
  __resetOAuthStatesForTests();
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
  useStore.setState({
    modelLibraryProviders: [PROVIDER],
    activeModelId: `${PROVIDER.id}:kimi-for-coding`,
    messages: [],
    // 非 yunhou:OAuth 条目只在 BYOK 形态下参与 Chat 的空态提示
    llm: { ...useStore.getState().llm, provider: "openai-compatible" },
  });
});

describe("Chat 空态 OAuth 提示", () => {
  it("expired → 提示重新登录", () => {
    seedStatus("expired");
    render(<Chat />);
    expect(screen.getByTestId("empty-oauth-hint").textContent).toContain("过期");
  });

  it("idle(未登录)→ 提示先去设置页登录", () => {
    seedStatus("idle");
    render(<Chat />);
    expect(screen.getByTestId("empty-oauth-hint").textContent).toContain("登录");
  });

  it("denied / error 也提示去登录", () => {
    for (const state of ["denied", "error"] as const) {
      __resetOAuthStatesForTests();
      seedStatus(state);
      const { unmount } = render(<Chat />);
      expect(screen.getByTestId("empty-oauth-hint").textContent).toContain(
        "登录",
      );
      unmount();
    }
  });

  it("authorized → 不出现 OAuth 提示", () => {
    seedStatus("authorized");
    render(<Chat />);
    expect(screen.queryByTestId("empty-oauth-hint")).toBeNull();
  });
});
