// 2026-08-29 模型一级公民:顶栏模型切换器。
// 2026-09-28:内置 section 展开 /chat/models 目录(model picker 并入顶栏)。
import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, screen, fireEvent, waitFor, act, createEvent } from "@testing-library/react";
import { ModelSwitcher } from "../ModelSwitcher";
import { useStore, builtinModelProfile, type ModelProfile } from "../../lib/store";
import { useChatModels } from "../../lib/chatModels";
import { useAuth } from "../../lib/auth";
import { invokeMock } from "../../test/setup";

const byokA: ModelProfile = {
  id: "m_aaaa0001", kind: "byok", name: "DeepSeek 官方",
  baseUrl: "https://api.deepseek.com/v1", model: "deepseek-chat",
  reasoningModel: "deepseek-chat", thinking: false, maxContextMessages: 50,
};



beforeEach(() => {
  localStorage.clear();
  invokeMock.mockImplementation(async (cmd, args) => {
    if (cmd === "codex_runtime_prepare_switch") return {conversation_id:"selected",handoff_summary:null,summary_redactions:0};
    const a = (args ?? {}) as { key?: string };
    if (cmd === "secret_get") return a.key === "llm_api_key_m_aaaa0001" ? "sk-a" : null;
    return undefined;
  });
  useStore.setState({
    modelProfiles: [builtinModelProfile(), byokA],
    activeModelId: "builtin",
    removedChatModelId: null,
  });
  useStore.getState().setActiveModel("builtin", "");
  useStore.getState().setBuiltinChatModel("");
  useChatModels.setState({
    status: "idle",
    models: [],
    fetchedAt: 0,
    failures: 0,
    nextRetryAt: 0,
  });
});

describe("ModelSwitcher", () => {
  it("显示已移除选择，仅引导显式选择兼容模型", async () => {
    const replacement = { ...byokA, id: "p_aaaa0001:deepseek-chat" };
    const removed = "p_deleted0:gone";
    useStore.setState({
      removedChatModelId: removed,
      modelProfiles: [builtinModelProfile(), replacement],
      activeModelId: removed,


    });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_runtime_model_compatibility") return [{
        provider_id: "p_aaaa0001", model_id: "deepseek-chat", is_builtin: false,
        status: "verified", reason_code: "supported", usable_in_codex: true,
      }];
      if (cmd === "codex_runtime_prepare_switch") return { conversation_id: "new", summary_redactions: 0 };
      return undefined;
    });
    try {
      render(<ModelSwitcher placement="composer" onOpen={() => {}} onOpenSettings={() => {}} />);
      expect(screen.getByTestId("model-switcher-btn")).toHaveTextContent("所选模型已移除");
      fireEvent.click(screen.getByTestId("model-switcher-btn"));
      expect(screen.getByText(/选择兼容模型/)).toBeVisible();
      expect(screen.queryByRole("menuitem", { name: /Kaya 原生/ })).toBeNull();
      await screen.findByTestId("model-compat-badge");
      fireEvent.click(screen.getByTestId("model-item-p_aaaa0001:deepseek-chat"));
      await waitFor(() => expect(useStore.getState().activeModelId).toBe(replacement.id));
      expect(screen.getByTestId("model-switcher-btn")).not.toHaveTextContent("所选模型已移除");
    } finally {
    }
  });

  it("Composer 菜单锚定按钮上方，隐藏聊天时关闭且不抢焦点", async () => {
    useStore.setState({ viewMode: "split" });
    render(<ModelSwitcher placement="composer" onOpen={() => {}} onOpenSettings={() => {}} />);
    const button = screen.getByTestId("model-switcher-btn");
    vi.spyOn(button, "getBoundingClientRect").mockReturnValue({
      x: 240, y: 620, left: 240, top: 620, right: 410, bottom: 656, width: 170, height: 36,
      toJSON: () => ({}),
    });
    fireEvent.click(button);
    const menu = screen.getByRole("menu");
    expect(menu.style.left).toBe("240px");
    expect(menu.style.bottom).toBe(`${window.innerHeight - 620 + 8}px`);
    expect(screen.getByTestId("model-item-builtin")).toHaveFocus();
    await act(async () => useStore.setState({ viewMode: "terminal-focused" }));
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(button).not.toHaveFocus();
  });

  it("菜单键盘上下移动，Escape 返回触发按钮", () => {
    render(<ModelSwitcher placement="composer" onOpen={() => {}} onOpenSettings={() => {}} />);
    fireEvent.click(screen.getByTestId("model-switcher-btn"));
    fireEvent.keyDown(screen.getByRole("menu"), { key: "ArrowDown" });
    expect(screen.getByTestId("model-item-m_aaaa0001")).toHaveFocus();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(screen.getByTestId("model-switcher-btn")).toHaveFocus();
  });

  it("点击另一个入口关闭模型菜单且不抢回焦点", () => {
    render(<>
      <ModelSwitcher placement="composer" onOpen={() => {}} onOpenSettings={() => {}} />
      <button>Inbox</button>
    </>);
    fireEvent.click(screen.getByTestId("model-switcher-btn"));
    const inbox = screen.getByRole("button", { name: "Inbox" });
    fireEvent.pointerDown(inbox);
    expect(screen.queryByTestId("model-switcher-menu")).toBeNull();
    inbox.focus();
    expect(inbox).toHaveFocus();
  });

  it("程序化打开确认框后模型菜单不再抢占焦点或按键", () => {
    const { rerender } = render(<ModelSwitcher onOpen={() => {}} onOpenSettings={() => {}} />);
    fireEvent.click(screen.getByTestId("model-switcher-btn"));
    rerender(<>
      <ModelSwitcher onOpen={() => {}} onOpenSettings={() => {}} />
      <div className="confirm-dialog-overlay"><button>Cancel</button></div>
    </>);
    const cancel = screen.getByRole("button", { name: "Cancel" });
    act(() => cancel.focus());
    expect(screen.queryByTestId("model-switcher-menu")).toBeNull();
    expect(fireEvent.keyDown(cancel, { key: "Tab" })).toBe(true);
    expect(cancel).toHaveFocus();
  });

  it.each([".confirm-dialog-overlay", ".app-main-menu", "[data-navigation-overlay]", "dialog[open]", "[inert]"])(
    "模型菜单在 %s 之后让出 Tab/Escape，即使尚未转移焦点", (selector) => {
      const { container } = render(<ModelSwitcher onOpen={() => {}} onOpenSettings={() => {}} />);
      fireEvent.click(screen.getByTestId("model-switcher-btn"));
      const overlay = document.createElement(selector === "dialog[open]" ? "dialog" : "div");
      if (selector.startsWith(".")) overlay.className = selector.slice(1);
      else if (selector === "dialog[open]") overlay.setAttribute("open", "");
      else overlay.setAttribute(selector.slice(1, -1), "");
      if (selector === "[inert]") container.setAttribute("inert", "");
      else container.append(overlay);
      expect(fireEvent.keyDown(window, { key: "Tab" })).toBe(true);
      expect(fireEvent.keyDown(window, { key: "Escape" })).toBe(true);
      expect(screen.getByTestId("model-switcher-btn")).not.toHaveFocus();
    },
  );

  it("目录未就绪（pickerHidden）时渲染静态内置模型分组与条目，并保留模型管理入口", async () => {
    render(<ModelSwitcher placement="composer" onOpen={() => {}} onOpenSettings={() => {}} />);
    expect(screen.getByTestId("model-switcher-btn")).toHaveTextContent("内置模型");
    fireEvent.click(screen.getByTestId("model-switcher-btn"));
    expect(screen.getByTestId("model-switcher-menu")).toBeTruthy();
    expect(screen.getByTestId("model-item-builtin")).toBeVisible();
    expect(screen.getByTestId("model-item-builtin").textContent).toContain("✓");
    expect(screen.getByTestId("model-switcher-manage")).toBeVisible();
    expect(screen.getByTestId("model-item-m_aaaa0001").textContent).not.toContain("✓");
  });

  it("目录不可用且已持久化显式内置模型 → 仍可主动切回「跟随默认」", async () => {
    useStore.setState({ activeModelId: "builtin", builtinChatModel: "kimi-k2" });
    useChatModels.setState({
      status: "unavailable",
      models: [],
      fetchedAt: 0,
      failures: 1,
      nextRetryAt: Date.now() + 60000,
    });
    render(<ModelSwitcher placement="composer" onOpen={() => {}} onOpenSettings={() => {}} />);
    fireEvent.click(screen.getByTestId("model-switcher-btn"));
    expect(screen.getByTestId("model-item-builtin-follow-default")).toBeVisible();
    fireEvent.click(screen.getByTestId("model-item-builtin-follow-default"));
    await waitFor(() => expect(useStore.getState().builtinChatModel).toBe(""));
  });

  it("内置模型目录展开、Limited 徽标、打开时 TTL 刷新、BYOK→内置与内置子模型切换", async () => {
    const refreshSpy = vi.fn().mockResolvedValue(undefined);
    const origRefresh = useChatModels.getState().refresh;
    useChatModels.setState({
      status: "ok",
      models: [
        { id: "kimi-k2", display_name: "Kimi K2", provider: "moonshot", default: false },
        { id: "deepseek-v4-flash", display_name: "DeepSeek V4 Flash", provider: "deepseek", default: true },
      ],
      fetchedAt: Date.now(),
      refresh: refreshSpy,
    });
    useAuth.setState({
      settled: true,
      snapshot: {
        user_id: "u1", provider: "wechat", nickname: null, email: null,
        plan: "trial", status: "active", has_access: true,
        trial_started_at: null,
        trial_expires_at: new Date(Date.now() + 86400000 * 5).toISOString(),
        subscription_expires_at: null,
        verified_at: "2026-12-01T00:00:00Z",
      },
    });
    const byokCompound: ModelProfile = {
      ...byokA,
      id: "p_aaaa0001:deepseek-chat",
    };
    useStore.setState({
      modelProfiles: [builtinModelProfile(), byokCompound],
      activeModelId: byokCompound.id,
      currentConversationId: "conv_byok",
      builtinChatModel: "",
      llm: { ...useStore.getState().llm, provider: "openai-compatible", model: "deepseek-chat" },
    });
    invokeMock.mockImplementation(async (cmd, payload) => {
      if (cmd === "codex_runtime_model_compatibility") {
        return [{
          provider_id: "builtin", model_id: "builtin", is_builtin: true,
          status: "limited", reason_code: "adapter_responses_to_chat", usable_in_codex: true,
        }];
      }
      if (cmd === "codex_runtime_prepare_switch") {
        const { args } = payload as { args: { validate_only?: boolean; old_conversation_id: string | null } };
        return {
          conversation_id: args.validate_only ? (args.old_conversation_id ?? "") : "conv_builtin_new",
          handoff_summary: args.validate_only ? null : "summary",
          summary_redactions: 0,
        };
      }
      return undefined;
    });
    try {
      render(<ModelSwitcher placement="composer" onOpen={() => {}} onOpenSettings={() => {}} />);
      fireEvent.click(screen.getByTestId("model-switcher-btn"));
      expect(refreshSpy).toHaveBeenCalledTimes(1);

      const menu = screen.getByTestId("model-switcher-menu");
      const order = [
        "model-item-builtin-follow-default",
        "model-item-builtin-deepseek-v4-flash",
        "model-item-builtin-kimi-k2",
        "model-item-p_aaaa0001:deepseek-chat",
      ];
      const ids = Array.from(menu.querySelectorAll("[data-testid]")).map((el) =>
        el.getAttribute("data-testid"),
      );
      const idxs = order.map((id) => ids.indexOf(id));
      expect(idxs.every((i) => i >= 0)).toBe(true);
      expect(idxs).toEqual([...idxs].sort((a, b) => a - b));

      await waitFor(() => {
        expect(
          screen
            .getByTestId("model-item-builtin-kimi-k2")
            .querySelector('[data-compat-status="limited"]'),
        ).not.toBeNull();
      });

      // 1. BYOK → Builtin ("kimi-k2"): 跨供应商带 carry_summary=true
      fireEvent.click(screen.getByTestId("model-item-builtin-kimi-k2"));
      await waitFor(() => {
        expect(useStore.getState().activeModelId).toBe("builtin");
        expect(useStore.getState().builtinChatModel).toBe("kimi-k2");
      });
      expect(invokeMock).toHaveBeenCalledWith("codex_runtime_prepare_switch", {
        args: expect.objectContaining({
          old_conversation_id: "conv_byok",
          target_runtime: "codex",
          carry_summary: true,
          target_model: { builtin: true, provider_id: null, model_id: "kimi-k2" },
        }),
      });
      expect(useStore.getState().currentConversationId).toBe("conv_builtin_new");
      expect(screen.getByTestId("model-switcher-btn")).toHaveTextContent("Kimi K2");

      // 2. Builtin ("kimi-k2") → Builtin ("跟随默认"): 非 no-op，validate_only=true 且清 currentConversationId
      invokeMock.mockClear();
      fireEvent.click(screen.getByTestId("model-switcher-btn"));
      fireEvent.click(screen.getByTestId("model-item-builtin-follow-default"));
      await waitFor(() => {
        expect(useStore.getState().builtinChatModel).toBe("");
        expect(useStore.getState().currentConversationId).toBe("");
      });
      expect(invokeMock).toHaveBeenCalledWith("codex_runtime_prepare_switch", {
        args: expect.objectContaining({
          old_conversation_id: "conv_builtin_new",
          target_runtime: "codex",
          carry_summary: false,
          validate_only: true,
          target_model: { builtin: true, provider_id: null, model_id: "" },
        }),
      });
      expect(screen.getByTestId("model-switcher-btn")).toHaveTextContent("内置模型");
    } finally {
      useChatModels.setState({ refresh: origRefresh });
    }
  });

  it("点 byok 项:切换 + toast;再开菜单 ✓ 移到 byok", async () => {
    render(<ModelSwitcher onOpen={() => {}} onOpenSettings={() => {}} />);
    fireEvent.click(screen.getByTestId("model-switcher-btn"));
    fireEvent.click(screen.getByTestId("model-item-m_aaaa0001"));
    await waitFor(() => {
      expect(useStore.getState().activeModelId).toBe("m_aaaa0001");
    });
    expect(useStore.getState().llm.apiKey).toBe("sk-a");
    expect(useStore.getState().llm.provider).toBe("openai-compatible");
    // 菜单已关闭
    expect(screen.queryByTestId("model-switcher-menu")).toBeNull();
  });

  it("Escape / backdrop 关闭菜单", () => {
    render(<ModelSwitcher onOpen={() => {}} onOpenSettings={() => {}} />);
    fireEvent.click(screen.getByTestId("model-switcher-btn"));
    fireEvent.keyDown(window, { key: "Escape" });
    expect(screen.queryByTestId("model-switcher-menu")).toBeNull();
    fireEvent.click(screen.getByTestId("model-switcher-btn"));
    fireEvent.click(screen.getByTestId("model-switcher-backdrop"));
    expect(screen.queryByTestId("model-switcher-menu")).toBeNull();
  });

  it("「管理模型…」调用 onOpenSettings 并关菜单", () => {
    const onOpenSettings = vi.fn();
    render(<ModelSwitcher onOpen={() => {}} onOpenSettings={onOpenSettings} />);
    fireEvent.click(screen.getByTestId("model-switcher-btn"));
    fireEvent.click(screen.getByTestId("model-switcher-manage"));
    expect(onOpenSettings).toHaveBeenCalledOnce();
    expect(screen.queryByTestId("model-switcher-menu")).toBeNull();
  });

  it("BYOK 按 provider 分组:组头 = 供应商名,条目 = 模型 id;选中值保持 compound id", async () => {
    const byokOf = (
      providerId: string,
      name: string,
      baseUrl: string,
      model: string,
    ): ModelProfile => ({
      id: `${providerId}:${model}`,
      kind: "byok",
      name,
      baseUrl,
      model,
      reasoningModel: "",
      thinking: false,
      maxContextMessages: 50,
    });
    useStore.setState({
      modelProfiles: [
        builtinModelProfile(),
        byokOf("p_aaaa0001", "DeepSeek", "https://api.deepseek.com/v1", "deepseek-chat"),
        byokOf("p_aaaa0001", "DeepSeek", "https://api.deepseek.com/v1", "deepseek-reasoner"),
        byokOf("p_bbbb0002", "Kimi", "https://api.moonshot.cn/v1", "kimi-k2"),
      ],
      activeModelId: "builtin",
    });
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "codex_runtime_prepare_switch") return {conversation_id:"selected",handoff_summary:null,summary_redactions:0};
    const a = (args ?? {}) as { key?: string };
      if (cmd === "codex_runtime_prepare_switch") return {conversation_id:"selected",handoff_summary:null,summary_redactions:0};
      if (cmd === "secret_get")
        return a.key === "llm_api_key_p_aaaa0001" ? "sk-ds" : null;
      return undefined;
    });
    render(<ModelSwitcher onOpen={() => {}} onOpenSettings={() => {}} />);
    fireEvent.click(screen.getByTestId("model-switcher-btn"));

    // 组头各出现一次,顺序 = provider 首现顺序。
    expect(screen.getByTestId("model-group-p_aaaa0001").textContent).toBe("DeepSeek");
    expect(screen.getByTestId("model-group-p_bbbb0002").textContent).toBe("Kimi");
    const menu = screen.getByTestId("model-switcher-menu");
    const order = [
      "model-group-p_aaaa0001",
      "model-item-p_aaaa0001:deepseek-chat",
      "model-item-p_aaaa0001:deepseek-reasoner",
      "model-group-p_bbbb0002",
      "model-item-p_bbbb0002:kimi-k2",
    ];
    const kids = Array.from(menu.querySelectorAll("[data-testid]"));
    const idx = order.map((id) =>
      kids.findIndex((el) => el.getAttribute("data-testid") === id),
    );
    expect(idx.every((i) => i >= 0)).toBe(true);
    expect(idx).toEqual([...idx].sort((a, b) => a - b));
    // 条目主文本 = 模型 id(供应商名在组头,不再逐项重复)。
    const target = screen.getByTestId("model-item-p_aaaa0001:deepseek-reasoner");
    expect(target.textContent).toContain("deepseek-reasoner");

    // 点击切换:选中值保持 compound id;keychain key 取 provider 段
    // (llm_api_key_<p_id>,profileProviderId 按第一个冒号切)。
    fireEvent.click(target);
    await waitFor(() => {
      expect(useStore.getState().activeModelId).toBe("p_aaaa0001:deepseek-reasoner");
    });
    expect(useStore.getState().llm.apiKey).toBe("sk-ds");
    // 重开菜单:✓ 落在该条目。
    fireEvent.click(screen.getByTestId("model-switcher-btn"));
    expect(
      screen.getByTestId("model-item-p_aaaa0001:deepseek-reasoner").textContent,
    ).toContain("✓");
  });

  const wkPointerClick = (testId: string, outside: HTMLElement) => {
    const target = screen.getByTestId(testId);
    const down = createEvent.mouseDown(target);
    fireEvent(target, down);
    if (!down.defaultPrevented) fireEvent.focusIn(outside);
    const live = screen.queryByTestId(testId);
    expect(live, `菜单在 click 之前被卸载:${testId}`).not.toBeNull();
    fireEvent.click(live as HTMLElement);
  };

  it("WKWebView 指针点击:焦点外移前菜单不卸载 —— 内置 → 自有模型完成切换", async () => {
    render(
      <>
        <ModelSwitcher onOpen={() => {}} onOpenSettings={() => {}} />
        <div className="app-body" tabIndex={-1} data-testid="outside-focus-target" />
      </>,
    );
    fireEvent.click(screen.getByTestId("model-switcher-btn"));
    wkPointerClick("model-item-m_aaaa0001", screen.getByTestId("outside-focus-target"));
    await waitFor(() => {
      expect(useStore.getState().activeModelId).toBe("m_aaaa0001");
    });
    expect(useStore.getState().llm.apiKey).toBe("sk-a");
    expect(screen.queryByTestId("model-switcher-menu")).toBeNull();
  });

  it("Composer「管理模型…」入口:WKWebView 指针路径(mousedown→焦点外移前 click)完成导航回调并关菜单", () => {
    // 2026-11-18 v3.3.4 复审:管理模型入口与模型条目共用容器级
    // mousedown preventDefault 防抢焦修复,但 WKWebView 指针路径没有
    // 专项回归。这里按 wkPointerClick 同款事件模型锁行为:断言导航
    // 回调恰好一次 + 菜单关闭,不借模型切换状态证明。
    const onOpenSettings = vi.fn();
    render(
      <>
        <ModelSwitcher placement="composer" onOpen={() => {}} onOpenSettings={onOpenSettings} />
        <div className="app-body" tabIndex={-1} data-testid="outside-focus-target" />
      </>,
    );
    fireEvent.click(screen.getByTestId("model-switcher-btn"));
    wkPointerClick("model-switcher-manage", screen.getByTestId("outside-focus-target"));
    expect(onOpenSettings).toHaveBeenCalledTimes(1);
    expect(screen.queryByTestId("model-switcher-menu")).toBeNull();
  });

  it("菜单外 focusin 关闭模型菜单", () => {
    render(
      <>
        <ModelSwitcher onOpen={() => {}} onOpenSettings={() => {}} />
        <div className="app-body" tabIndex={-1} data-testid="outside-focus-target" />
      </>,
    );
    fireEvent.click(screen.getByTestId("model-switcher-btn"));
    expect(screen.getByTestId("model-switcher-menu")).toBeTruthy();
    fireEvent.focusIn(screen.getByTestId("outside-focus-target"));
    expect(screen.queryByTestId("model-switcher-menu")).toBeNull();
  });

  it.each([
    { lang: "zh-CN", expectText: "模型网关正被另一个 kaya 实例(com.kaya.dev)占用", forbidText: "The model gateway" },
    { lang: "en", expectText: "The model gateway is currently held by another kaya instance (com.kaya.dev)", forbidText: "模型网关正被另一个" },
  ])("gateway_owner_blocked:<variant> 在 $lang 下切换模型时展示含实例名的本地化提示且无原始哨兵", async ({ lang, expectText, forbidText }) => {
    const i18n = (await import("i18next")).default;
    const prevLang = i18n.language;
    const toastMod = await import("../../lib/toast");
    const toastSpy = vi.spyOn(toastMod, "showToast");
    try {
      await act(async () => {
        await i18n.changeLanguage(lang);
      });
      const candidate = { ...byokA, id: "p_aaaa0001:deepseek-chat" };
      const removed = "p_deleted0:gone";
      useStore.setState({
        removedChatModelId: removed,
        modelProfiles: [builtinModelProfile(), candidate],
        activeModelId: removed,


      });
      invokeMock.mockImplementation(async (cmd, args) => {
        const a = (args ?? {}) as { key?: string };
        if (cmd === "secret_get") return a.key === "llm_api_key_p_aaaa0001:deepseek-chat" ? "sk-a" : null;
        if (cmd === "codex_runtime_model_compatibility") return [{
          provider_id: "p_aaaa0001", model_id: "deepseek-chat", is_builtin: false,
          status: "verified", reason_code: "supported", usable_in_codex: true,
        }];
        if (cmd === "codex_runtime_prepare_switch") {
          throw new Error("gateway_owner_blocked:com.kaya.dev");
        }
        return undefined;
      });

      render(<ModelSwitcher placement="composer" onOpen={() => {}} onOpenSettings={() => {}} />);

      // 1. 通过模型切换器切模型（经 modelProfiles.ts -> showSwitchError）
      fireEvent.click(screen.getByTestId("model-switcher-btn"));
      await screen.findByTestId("model-compat-badge");
      fireEvent.click(screen.getByTestId("model-item-p_aaaa0001:deepseek-chat"));
      await waitFor(() => expect(toastSpy).toHaveBeenCalledTimes(1));
      const [level1, msg1] = toastSpy.mock.calls[0]!;
      expect(level1).toBe("warning");
      expect(msg1).toContain(expectText);
      expect(msg1).toContain("com.kaya.dev");
      expect(msg1).not.toContain("gateway_owner_blocked");
      expect(msg1).not.toContain("codex_runtime:");
      expect(msg1).not.toContain(forbidText);

      expect(screen.queryByRole("menuitem", {name:/Kaya 原生|native Kaya chat/i})).toBeNull();
    } finally {
      toastSpy.mockRestore();
      useStore.setState({ removedChatModelId: null });
      await act(async () => {
        await i18n.changeLanguage(prevLang);
      });
    }
  });
});
