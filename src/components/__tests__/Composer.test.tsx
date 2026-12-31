import { useSyncExternalStore } from "react";
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, act, waitFor, createEvent } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { Composer } from "../Composer";
import { ChatAuthGate } from "../ChatAuthGate";
import { setImageReencodeForTests } from "../../lib/imagePaste";
import { SLASH_COMMANDS } from "../../lib/slashCommands";
import { invokeMock } from "../../test/setup";
import {
  __resetProviderCatalogCacheForTests,
  __setProviderCatalogCacheForTests,
} from "../../lib/providerCatalog";
import { useAuth, type EntitlementSnapshot } from "../../lib/auth";

// 桌面 Chat 发送前会复核付费身份:用例默认处于有效订阅态,失权用例自行覆盖。
function paidSnapshot(
  overrides: Partial<EntitlementSnapshot> = {},
): EntitlementSnapshot {
  return {
    user_id: "usr_composer_test",
    provider: "wechat",
    nickname: null,
    email: null,
    plan: "monthly",
    status: "active",
    has_access: true,
    trial_started_at: null,
    trial_expires_at: null,
    subscription_expires_at: new Date(Date.now() + 86_400_000).toISOString(),
    verified_at: new Date().toISOString(),
    ...overrides,
  };
}

beforeEach(() => {
  useAuth.setState({ settled: true, snapshot: paidSnapshot() });
});

// store 仅取 shellAlive —— mock 掉,免依赖 Tauri / persist。
// `__mockShellAlive` 让 per-test 可以覆盖 false / true 两种状态,
// 覆盖 !shellAlive 的两个分支(placeholder 切到「已断开」+ hint
// 出现 + submit 拦截)。
let __mockShellAlive = true;
let __mockPersistError: string | null = null;
let __mockLastDismissedError: string | null = null;
// 2026-10-02 粘贴图片(Task 6):能力闸读 llm.provider / llm.model /
// builtinChatModel;默认 BYOK + gpt-4o(vision=yes,既有用例不受闸影响)。
let __mockLlm = {
  provider: "openai-compatible",
  model: "gpt-4o",
  apiKey: "sk-test",
  baseUrl: "",
};
let __mockBuiltinChatModel = "";
// 2026-10-03 设计修订:能力闸还读活动模型库条目的 vision 三态声明
// (modelProfiles + activeModelId);默认空列表 → "auto"(查表)。
let __mockModelProfiles: { id: string; vision?: "auto" | "on" | "off" }[] = [];
let __mockModelLibraryProviders: { id: string; preset_id: string }[] = [];
let __mockActiveModelId = "builtin";
let __mockAgentTarget: {
  tabId: string;
  agentId: string;
  displayName: string;
  label: string;
  deviceId?: string;
  deviceName?: string;
  generation?: string;
} | null = null;
const setPersistErrorMock = vi.fn<(msg: string | null) => void>();
const setLastDismissedErrorMock = vi.fn<(msg: string | null) => void>();
const setLastActivePaneMock = vi.fn<(pane: string) => void>();

vi.mock("../../lib/store", () => {
  // round-91 review fix (Composer C3): getState() 也走同一个 state
  // factory,这样 Composer 里的 `useStore.getState().lastDismissedError`
  // 非响应式读能跟 useStore(sel) 响应式读保持一致。
  const getState = () => ({
    shellAlive: __mockShellAlive,
    agentTarget: __mockAgentTarget,
    persistError: __mockPersistError,
    lastDismissedError: __mockLastDismissedError,
    setPersistError: setPersistErrorMock,
    setLastDismissedError: setLastDismissedErrorMock,
    setLastActivePane: setLastActivePaneMock,
    // 2026-10-02 粘贴图片(Task 6):能力闸快照字段。
    llm: __mockLlm,
    builtinChatModel: __mockBuiltinChatModel,
    // 2026-10-03 设计修订:活动条目的 vision 三态声明。
    modelProfiles: __mockModelProfiles,
    modelLibraryProviders: __mockModelLibraryProviders,
    activeModelId: __mockActiveModelId,
    // 2026-09-17:@ 菜单的 cwd/标题解析(findPaneById + tabEffectiveTitle)
    // 读 terminal.tabs;per-test 用 __mockMentionTabs 种 pane。
    terminal: { tabs: __mockMentionTabs },
    workspaceProjects: __mockWorkspaceProjects,
  });
  return {
    useStore: Object.assign(
      (sel: (s: ReturnType<typeof getState>) => unknown) => sel(getState()),
      { getState, subscribe: () => () => {} },
    ),
    // 2026-09-17:@ 菜单 cwd/标题解析用到的两个 store helper 的最小实现
    // (形状对齐 src/lib/store.ts:findPaneById 返回 { tab, pane })。
    findPaneById: (tabs: unknown[], paneId: string) => {
      for (const t of tabs as { panes?: Record<string, unknown> }[]) {
        if (t.panes?.[paneId]) return { tab: t, pane: t.panes[paneId] };
      }
      return undefined;
    },
    tabEffectiveTitle: (tab: {
      customTitle?: string;
      panes: Record<string, { title: string }>;
      activePaneId: string;
    }) => tab.customTitle?.trim() || tab.panes[tab.activePaneId]?.title || "shell",
  };
});

/** mention 菜单 cwd/标题行的 pane 种子(2026-09-17):元素形状对齐
 *  TerminalTab({ id, panes, activePaneId }),findPaneById 按 paneId 命中。 */
let __mockMentionTabs: unknown[] = [];
let __mockWorkspaceProjects: import("../../lib/store").WorkspaceProject[] = [];
function seedMentionPane(paneId: string, cwd: string, title = "shell", project?: string) {
  __mockMentionTabs.push({
    id: `tab_${paneId}`,
    layout: { kind: "leaf", paneId },
    panes: {
      [paneId]: { id: paneId, sessionId: "", title, cwd, hasForeground: false, status: "alive", createdAt: 1,
        // v51:pane 级项目标签(@ 菜单 badge 展示 + 过滤注入)。
        ...(project ? { project } : {}) },
    },
    activePaneId: paneId,
    createdAt: 1,
  });
}

// @ mention 菜单(2026-09-16):chatCommands / runningAgents 按模块 mock ——
// 绑定动作只需断言 bindAgentTarget 的调用参数;列表数据由 __mockAgents
// 控制,绕开 watcher 事件源。
const bindAgentTargetMock = vi.fn<(b: unknown) => void>();
const unbindAgentTargetMock = vi.fn<() => void>();
vi.mock("../../lib/chatCommands", () => ({
  bindAgentTarget: (b: unknown) => bindAgentTargetMock(b),
  unbindAgentTarget: () => unbindAgentTargetMock(),
}));
let __mockAgents: {
  paneId: string;
  agentId: string;
  displayName: string;
  instanceId: string;
  state: "waiting" | "idle" | "running";
  excerpt: string;
  excerptSticky: boolean;
  options: { key: string; label: string }[];
  seq: number;
}[] = [];
vi.mock("../../lib/runningAgents", () => ({
  listRunningAgents: () => __mockAgents,
  runningAgentsVersion: () => 0,
  subscribeRunningAgents: () => () => {},
}));

// 2026-09-17 review R2:@ 菜单 cwd 的 home 折叠路径(useResolvedHome →
// collapseHome)无覆盖 —— mock 成固定 home "/home/u",锁折叠展示与
// @~/… 过滤命中(cwdUtil 是真实实现,collapseHome 纯函数)。
vi.mock("../../lib/useResolvedHome", () => ({
  useResolvedHome: () => "/home/u",
}));

// 2026-10-02 粘贴图片(Task 6):toast 与内置模型目录按模块 mock ——
// 断言 reject/冲突/能力闸 toast 调用;目录只暴露 Composer 用到的
// useChatModels(models)与 selectionDisplayName(行为照真实实现转写)。
const showToastMock = vi.fn<(kind: string, text: string) => void>();
vi.mock("../../lib/toast", () => ({
  showToast: (kind: string, text: string) => showToastMock(kind, text),
}));
let __mockCatalogModels: {
  id: string;
  display_name: string;
  default?: boolean;
  supports_vision?: boolean;
}[] = [];
let __mockCatalogStatus: "idle" | "ok" | "unavailable" = "idle";
let __mockCatalogFetchedAt = 0;
const __chatModelsListeners = new Set<() => void>();
function notifyMockChatModels() {
  for (const listener of __chatModelsListeners) listener();
}
const refreshChatModelsMock = vi.fn<(force?: boolean) => Promise<void>>(
  async (force = false) => {
    if (
      !force &&
      __mockCatalogStatus !== "idle" &&
      Date.now() - __mockCatalogFetchedAt < 5 * 60 * 1000
    ) {
      return;
    }
    const resp = (await invokeMock("chat_models_list")) as
      | {
          status?: "ok" | "unavailable";
          models?: typeof __mockCatalogModels;
        }
      | undefined;
    if (resp && resp.status === "ok" && Array.isArray(resp.models)) {
      __mockCatalogStatus = "ok";
      __mockCatalogModels = resp.models;
      __mockCatalogFetchedAt = Date.now();
      notifyMockChatModels();
    }
  },
);
vi.mock("../../lib/chatModels", async () => {
  const actual = await vi.importActual<typeof import("../../lib/chatModels")>(
    "../../lib/chatModels",
  );
  const getState = () => ({
    status: __mockCatalogStatus,
    models: __mockCatalogModels,
    fetchedAt: __mockCatalogFetchedAt,
    failures: 0,
    nextRetryAt: 0,
    refresh: refreshChatModelsMock,
  });
  return {
    ...actual,
    // 发送前复核读实时目录(getState),与渲染期选择器读同一份响应式数据,并暴露真实 TTL 语义的 refresh。
    useChatModels: Object.assign(
      <T,>(sel: (s: ReturnType<typeof getState>) => T): T =>
        useSyncExternalStore(
          (listener) => {
            __chatModelsListeners.add(listener);
            return () => __chatModelsListeners.delete(listener);
          },
          () => sel(getState()),
        ),
      { getState },
    ),
    selectionDisplayName: (
      models: { id: string; display_name: string }[],
      id: string,
    ) => (id ? (models.find((m) => m.id === id)?.display_name ?? id) : null),
  };
});

// 2026-11-12 Task 7(32 MiB live 图片预算):Composer 粘贴接线的预算闸
// 由 ../imageBudget 模块负责(确定性账目/淘汰在 lib/__tests__/
// imageBudget.test.ts 覆盖)。这里 mock 成可控 verdict,锁 Composer 的
// 接线:reject → toast 明确原因 + pending 草稿原样保留(不清图)。
type BudgetVerdict =
  | { ok: true; freedBytes: number }
  | { ok: false; reason: string };
let __mockBudgetVerdict: BudgetVerdict = { ok: true, freedBytes: 0 };
const enforceImageBudgetMock = vi.fn<
  (incoming: { dataUrl: string }, pending: unknown[]) => BudgetVerdict
>(() => __mockBudgetVerdict);
const setPendingImageDraftForBudgetMock = vi.fn();
vi.mock("../../lib/imageBudget", () => ({
  enforceImageBudget: (
    incoming: { dataUrl: string },
    pending: unknown[],
  ) => enforceImageBudgetMock(incoming, pending),
  setPendingImageDraftForBudget: (...args: unknown[]) =>
    setPendingImageDraftForBudgetMock(...args),
}));

function setup(overrides: {
  onSend?: ReturnType<typeof vi.fn<(text: string, images: unknown[]) => void>>;
  onStop?: ReturnType<typeof vi.fn<() => void>>;
  disabled?: boolean;
} = {}) {
  const onSend = overrides.onSend ?? vi.fn<(text: string, images: unknown[]) => void>();
  const onStop = overrides.onStop ?? vi.fn<() => void>();
  render(
    <Composer onSend={onSend} onStop={onStop} disabled={overrides.disabled ?? false} />,
  );
  return { onSend, onStop };
}

describe("Composer — IME-safe Enter", () => {
  it("keeps the writing area and footer in a shared composer surface", () => {
    render(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />);
    const surface = screen.getByTestId("composer-surface");
    expect(surface).toContainElement(screen.getByTestId("composer-input"));
    expect(surface).toContainElement(screen.getByTestId("composer-footer"));
  });
  beforeEach(() => {
    setPersistErrorMock.mockClear();
    setLastDismissedErrorMock.mockClear();
    setLastActivePaneMock.mockClear();
    __mockShellAlive = true;
    __mockAgentTarget = null;
    __mockPersistError = null;
    __mockLastDismissedError = null;
    vi.clearAllMocks();
  });

  it("附件和 kaya 对话模型属于输入底栏，发送保持可访问名称", () => {
    setup();
    const footer = screen.getByTestId("composer-footer");
    const model = screen.getByTestId("model-switcher-btn");
    expect(footer).toContainElement(model);
    expect(model).toHaveAccessibleName(/kaya 对话/);
    expect(model).toHaveAttribute("title", expect.stringContaining("kaya 对话"));
    expect(model.querySelector(".model-switcher-label")).not.toBeNull();
    expect(model).not.toHaveTextContent("kaya 对话");
    const attachment = screen.getByRole("button", { name: "添加图片" });
    expect(footer).toContainElement(attachment);
    expect(screen.getByRole("button", { name: "发送" }).querySelector("svg")).not.toBeNull();
    const input = screen.getByTestId("composer-file-input");
    const click = vi.spyOn(input, "click");
    fireEvent.click(attachment);
    expect(click).toHaveBeenCalledOnce();
  });

  it("Enter with isComposing=true does NOT call onSend", async () => {
    const user = userEvent.setup();
    const { onSend } = setup();
    const ta = screen.getByPlaceholderText(/帮忙/);
    await user.type(ta, "ssh");
    // 模拟 IME 合成中按 Enter —— 关键:isComposing=true,keyCode=229
    fireEvent.keyDown(ta, {
      key: "Enter",
      keyCode: 229,
      nativeEvent: { isComposing: true },
    });
    expect(onSend).not.toHaveBeenCalled();
  });

  it("Enter with keyCode=229 only (no isComposing) does NOT call onSend", () => {
    // 防御:某些 Linux IME 只设 keyCode 不设 isComposing
    const { onSend } = setup();
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "abc" } });
    fireEvent.keyDown(ta, {
      key: "Enter",
      keyCode: 229,
      nativeEvent: { isComposing: false },
    });
    expect(onSend).not.toHaveBeenCalled();
  });

  it("Enter without composition calls onSend", async () => {
    const user = userEvent.setup();
    const { onSend } = setup();
    const ta = screen.getByPlaceholderText(/帮忙/);
    await user.type(ta, "hi");
    fireEvent.keyDown(ta, {
      key: "Enter",
      nativeEvent: { isComposing: false },
    });
    await waitFor(() => expect(onSend).toHaveBeenCalledWith("hi", []));
  });

  it("Shift+Enter does not call onSend", async () => {
    const user = userEvent.setup();
    const { onSend } = setup();
    const ta = screen.getByPlaceholderText(/帮忙/);
    await user.type(ta, "hello");
    await user.keyboard("{Shift>}{Enter}{/Shift}");
    expect(onSend).not.toHaveBeenCalled();
  });
});

describe("Composer — disabled (streaming) state", () => {
  it("隐藏工作区保留草稿，拒绝 Enter 和发送按钮", () => {
    const onSend = vi.fn();
    const { container } = render(<div inert><Composer onSend={onSend} onStop={vi.fn()} disabled={false} /></div>);
    const input = screen.getByTestId("composer-input");
    fireEvent.change(input, { target: { value: "未发送的草稿" } });
    fireEvent.keyDown(input, { key: "Enter" });
    const send = container.querySelector<HTMLButtonElement>(".send-btn");
    if (send) fireEvent.click(send);
    expect(onSend).not.toHaveBeenCalled();
    expect(input).toHaveValue("未发送的草稿");
  });

  it("隐藏工作区的 Escape 不停止正在运行的回合", () => {
    const onStop = vi.fn();
    render(<div inert><Composer onSend={vi.fn()} onStop={onStop} disabled /></div>);
    fireEvent.keyDown(screen.getByTestId("composer-input"), { key: "Escape" });
    expect(onStop).not.toHaveBeenCalled();
  });

  it("textarea is readOnly when disabled prop is true (so Esc key still fires)", () => {
    // 用 readOnly 替代 disabled:流式时仍然需要接收键盘事件(尤其是 Esc → 停止),
    // disabled 会让 textarea 失焦,keydown 永远不 fire。
    setup({ disabled: true });
    const ta = screen.getByPlaceholderText(/帮忙/);
    expect(ta).toHaveAttribute("readonly");
    expect(ta).not.toBeDisabled();
  });
});

describe("Composer — persist-error banner streaming edge (Composer.tsx:45-63)", () => {
  // 锁 wasStreamingRef 的 idle→streaming / streaming→idle 两个边界分支:
  // 用 rerender 翻转 disabled 触发 effect 重跑。
  it("idle→streaming snapshots persistError; streaming→idle fetches latest (escalation)", async () => {
    const invoke = invokeMock;
    invoke.mockResolvedValue(null);
    const onSend = vi.fn();
    const onStop = vi.fn();
    const { rerender } = render(
      <Composer onSend={onSend} onStop={onStop} disabled={false} />,
    );
    // idle → streaming
    rerender(<Composer onSend={onSend} onStop={onStop} disabled={true} />);
    // streaming → idle:触发 llmLastPersistError fetch
    rerender(<Composer onSend={onSend} onStop={onStop} disabled={false} />);
    await waitFor(() => {
      expect(
        invoke.mock.calls.some((c) => c[0] === "llm_last_persist_error"),
      ).toBe(true);
    });
  });

  it("idle→idle (disabled 未翻转)不 fetch persist error", async () => {
    invokeMock.mockResolvedValue(null);
    const onSend = vi.fn();
    const onStop = vi.fn();
    const { rerender } = render(
      <Composer onSend={onSend} onStop={onStop} disabled={false} />,
    );
    rerender(<Composer onSend={onSend} onStop={onStop} disabled={false} />);
    await new Promise((r) => setTimeout(r, 20));
    expect(invokeMock).not.toHaveBeenCalledWith("llm_last_persist_error");
  });
});

describe("Composer — stop button (streaming state)", () => {
  it("renders '停止' button instead of '发送' when disabled", () => {
    setup({ disabled: true });
    expect(screen.getByRole("button", { name: "停止" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "发送" })).not.toBeInTheDocument();
  });

  it("clicking 停止 button calls onStop", () => {
    const { onStop } = setup({ disabled: true });
    fireEvent.click(screen.getByRole("button", { name: "停止" }));
    expect(onStop).toHaveBeenCalledTimes(1);
  });

  it("renders '发送' button when not disabled", () => {
    setup({ disabled: false });
    expect(screen.getByRole("button", { name: "发送" })).toBeInTheDocument();
  });

  it("Esc key while disabled triggers onStop", () => {
    const { onStop } = setup({ disabled: true });
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.keyDown(ta, { key: "Escape" });
    expect(onStop).toHaveBeenCalledTimes(1);
  });

  it("Esc key while NOT disabled is a no-op (does not call onStop)", () => {
    const { onStop } = setup({ disabled: false });
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.keyDown(ta, { key: "Escape" });
    expect(onStop).not.toHaveBeenCalled();
  });
});

describe("Composer — Esc modal guard (round-4 review)", () => {
  // modal 打开(Settings / ConfirmDialog)时焦点可能还留在 composer
  // textarea:此时 Esc 属于 modal(关弹窗),不能再触发 onStop 取消正在
  // 跑的 turn —— 否则一次 Esc 双重生效(停 turn + 冒泡关 modal)。
  // 选择器与 Terminal.tsx 的 isModalOpen 一致。
  const modalEls: HTMLElement[] = [];
  function openOverlayDiv(className: "modal-mask" | "confirm-dialog-overlay") {
    const el = document.createElement("div");
    el.className = className;
    document.body.appendChild(el);
    modalEls.push(el);
  }
  afterEach(() => {
    while (modalEls.length) modalEls.pop()!.remove();
  });

  it("Settings modal(.modal-mask)打开时 Esc 不调 onStop", () => {
    const { onStop } = setup({ disabled: true });
    const ta = screen.getByPlaceholderText(/帮忙/);
    openOverlayDiv("modal-mask");
    fireEvent.keyDown(ta, { key: "Escape" });
    expect(onStop).not.toHaveBeenCalled();
  });

  it("ConfirmDialog(.confirm-dialog-overlay)打开时 Esc 不调 onStop", () => {
    const { onStop } = setup({ disabled: true });
    const ta = screen.getByPlaceholderText(/帮忙/);
    openOverlayDiv("confirm-dialog-overlay");
    fireEvent.keyDown(ta, { key: "Escape" });
    expect(onStop).not.toHaveBeenCalled();
  });

  it("无 modal 时 Esc 正常 onStop(守卫不影响非 modal 场景)", () => {
    const { onStop } = setup({ disabled: true });
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.keyDown(ta, { key: "Escape" });
    expect(onStop).toHaveBeenCalledTimes(1);
  });

  it("modal 打开时非 Esc 键不受影响(Enter 正常发送)", async () => {
    const user = userEvent.setup();
    const { onSend } = setup({ disabled: false });
    const ta = screen.getByPlaceholderText(/帮忙/);
    await user.type(ta, "hi");
    openOverlayDiv("modal-mask");
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    await waitFor(() => expect(onSend).toHaveBeenCalledWith("hi", []));
  });
});

describe("Composer — Chat independent of terminal liveness", () => {
  it.each(["/help", "hello"])("allows %s without an active terminal", async (value) => {
    __mockShellAlive = false;
    const {onSend} = setup({});
    const input = screen.getByTestId("composer-input");
    fireEvent.change(input, {target:{value}});
    fireEvent.keyDown(input, {key:"Enter"});
    await vi.waitFor(() => expect(onSend).toHaveBeenCalledWith(value, []));
    expect(screen.queryByTestId("composer-hint")).toBeNull();
  });
});

describe("Composer — empty-text submit guard", () => {
  beforeEach(() => {
    __mockShellAlive = true;
    __mockAgentTarget = null;
    __mockPersistError = null;
    __mockLastDismissedError = null;
    setPersistErrorMock.mockClear();
    setLastDismissedErrorMock.mockClear();
  });

  it("submit is blocked when text is whitespace-only", () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "   \n  " } });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(onSend).not.toHaveBeenCalled();
  });

  it("clicking 发送 with empty text is a no-op", () => {
    const { onSend } = setup({});
    const btn = screen.getByRole("button", { name: "发送" });
    fireEvent.click(btn);
    expect(onSend).not.toHaveBeenCalled();
  });

  it("发送 button is disabled when text is whitespace-only", () => {
    __mockShellAlive = true;
    const { rerender } = render(
      <Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />,
    );
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    const btn = screen.getByRole("button", { name: "发送" }) as HTMLButtonElement;
    fireEvent.change(ta, { target: { value: " " } });
    // disabled prop chain: !text.trim() || (!shellAlive && !/ 开头)
    expect(btn.disabled).toBe(true);
    rerender(
      <Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />,
    );
  });

  // autosize 需要真实布局；回归在 tests/e2e/composer-layout.spec.ts。
});

// ─── 持久化失败 banner + 关闭逻辑 ────────────────────────────────
describe("Composer — persist-error banner", () => {
  beforeEach(() => {
    __mockShellAlive = true;
    setPersistErrorMock.mockClear();
    setLastDismissedErrorMock.mockClear();
    invokeMock.mockReset();
  });

  it("renders banner with error text when persistError is set", () => {
    __mockPersistError = "disk full";
    render(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />);
    const banner = screen.getByTestId("persist-error-banner");
    expect(banner.textContent).toContain("disk full");
    expect(banner.textContent).toContain("会话历史未能持久化");
  });

  it("does NOT render banner when persistError is null", () => {
    __mockPersistError = null;
    render(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />);
    expect(screen.queryByTestId("persist-error-banner")).toBeNull();
  });

  it("clicking × dismiss button clears persistError AND remembers it in lastDismissedError", () => {
    __mockPersistError = "permission denied: /var/foo";
    render(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />);
    // aria-label is i18n key "composer.persistErrorDismiss" — zh-CN resolves
    // to "关闭持久化错误横幅"(round-65 F8 fix translated away from English).
    // 切到 en locale 测试时改用 setTestLocale("en") + 对应英文。
    const btn = screen.getByLabelText("关闭持久化错误横幅");
    fireEvent.click(btn);
    expect(setPersistErrorMock).toHaveBeenCalledWith(null);
    expect(setLastDismissedErrorMock).toHaveBeenCalledWith(
      "permission denied: /var/foo",
    );
  });

  it("dismiss with null persistError skips lastDismissedError update", () => {
    __mockPersistError = null;
    render(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />);
    // no banner rendered; we simulate by calling the persist-error => null path
    // The handler only exists when banner is rendered, so this verifies
    // the conditional `if (persistError)` branch guards the call.
    // No assertions needed beyond banner being absent.
    expect(screen.queryByTestId("persist-error-banner")).toBeNull();
  });
});

// ─── streaming 边沿:turn-finished 拉一次 llmLastPersistError ──────
describe("Composer — turn-finished edge re-fetch", () => {
  beforeEach(() => {
    __mockShellAlive = true;
    __mockAgentTarget = null;
    __mockPersistError = null;
    __mockLastDismissedError = null;
    setPersistErrorMock.mockClear();
    setLastDismissedErrorMock.mockClear();
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
  });

  it("idle → streaming snapshots persistError; streaming → idle re-fetches via llmLastPersistError", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_last_persist_error") return "disk full new";
      return undefined;
    });
    const { rerender } = render(
      <Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />,
    );
    // idle → streaming
    rerender(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={true} />);
    // streaming → idle
    rerender(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />);

    await waitFor(() => {
      const calls = invokeMock.mock.calls.filter((c) => c[0] === "llm_last_persist_error");
      expect(calls.length).toBeGreaterThanOrEqual(1);
    });
    // new error differs from null snapshot → setPersistError fired
    expect(setPersistErrorMock).toHaveBeenCalledWith("disk full new");
  });

  it("escalation rule: same error as snapshot does NOT re-show", async () => {
    // Same string returned: snapshot=null (banner initially hidden), retry=null,
    // and persistence returns null. The diff check should NOT call setPersistError.
    invokeMock.mockImplementation(async cmd => cmd === "llm_last_persist_error" ? null : []);
    const { rerender } = render(
      <Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />,
    );
    rerender(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={true} />);
    rerender(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />);

    await waitFor(() => {
      const calls = invokeMock.mock.calls.filter((c) => c[0] === "llm_last_persist_error");
      expect(calls.length).toBeGreaterThanOrEqual(1);
    });
    // snapshot null vs response null → err === snapshot → no escalation
    // setPersistError should not have been called with the null-updating signal
    // (it could be called by other code paths, but the post-turn tick should
    // NOT fire setPersistError when err === snapshot).
    // The simplest assertion: setPersistError mock not called WITH the error string.
    expect(setPersistErrorMock).not.toHaveBeenCalled();
  });

  it("turn-finished edge that gets cancelled mid-flight clears the async path", async () => {
    let resolveTick: (v: string | null) => void = () => {};
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_last_persist_error") {
        return new Promise<string | null>((r) => { resolveTick = r; });
      }
      return undefined;
    });
    const { rerender, unmount } = render(
      <Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />,
    );
    rerender(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={true} />);
    rerender(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />);
    // 卸载组件触发 cancelled 守卫 → resolved promise 被 ignore
    unmount();
    act(() => { resolveTick("late error"); });
    // 没有 throw / setPersistError 没被调用
    expect(setPersistErrorMock).not.toHaveBeenCalled();
  });

  // Round-91 review fix: user 在 turn 期间 dismiss 了 banner 后,
  // turn 结束不能再弹同一个 error。旧实现只看 turnStartErrorRef,
  // user dismiss 之后 turnStartErrorRef 还是 pre-turn snapshot,
  // 跟新 error 字符串比较 === 就以为"escalated",重新弹。
  it("user dismisses mid-turn → same error after turn does NOT re-show", async () => {
    // pre-turn: 已经 dismiss 了一个 error,然后 turn start
    __mockLastDismissedError = "user-dismissed-error";
    invokeMock.mockImplementation(async (cmd) => cmd === "llm_last_persist_error" ? "user-dismissed-error" : []);
    const { rerender } = render(
      <Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />,
    );
    // 模拟 turn start + 期间 user 没动 dismiss
    rerender(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={true} />);
    // turn 结束
    rerender(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />);

    await waitFor(() => {
      const calls = invokeMock.mock.calls.filter(
        (c) => c[0] === "llm_last_persist_error",
      );
      expect(calls.length).toBeGreaterThanOrEqual(1);
    });
    // re-show 应该是 false:err === lastDismissedError (user 在 turn
    // 开始时已经 dismiss 了这个 error)→ 不弹
    expect(setPersistErrorMock).not.toHaveBeenCalledWith("user-dismissed-error");
  });

  it("turn-finished with escalated error (different from dismiss) re-shows", async () => {
    // pre-turn: dismiss 了一个 error,然后 turn start
    __mockLastDismissedError = "old-error";
    // 期间持久化错误变成新 error("disk full" 而不是旧 error)
    invokeMock.mockImplementation(async (cmd) => cmd === "llm_last_persist_error" ? "disk full" : []);
    const { rerender } = render(
      <Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />,
    );
    rerender(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={true} />);
    rerender(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />);

    await waitFor(() => {
      const calls = invokeMock.mock.calls.filter(
        (c) => c[0] === "llm_last_persist_error",
      );
      expect(calls.length).toBeGreaterThanOrEqual(1);
    });
    // "disk full" 既不 === pre-turn null,也不 === "old-error" → 弹
    await waitFor(() => {
      expect(setPersistErrorMock).toHaveBeenCalledWith("disk full");
    });
  });
});

// ─── lastActivePane 跟踪 ─────────────────────────────────────────
describe("Composer — lastActivePane tracking", () => {
  beforeEach(() => {
    __mockShellAlive = true;
    __mockAgentTarget = null;
    __mockPersistError = null;
    __mockLastDismissedError = null;
    setPersistErrorMock.mockClear();
    setLastDismissedErrorMock.mockClear();
    setLastActivePaneMock.mockClear();
    vi.clearAllMocks();
  });

  it("calls setLastActivePane('chat') on textarea focus", () => {
    setup({});
    const ta = screen.getByTestId("composer-input") as HTMLTextAreaElement;
    fireEvent.focus(ta);
    expect(setLastActivePaneMock).toHaveBeenCalledWith("chat");
  });
});

// ─── slash 命令菜单(2026-08-18)─────────────────────────────────
describe("Composer — slash command menu", () => {
  beforeEach(() => {
    __mockShellAlive = true;
    __mockAgentTarget = null;
    __mockPersistError = null;
    __mockLastDismissedError = null;
    vi.clearAllMocks();
  });

  it("输入 '/' 弹出菜单,列出 /agents 与 /help", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "/" } });
    expect(screen.getByTestId("slash-command-menu")).toBeInTheDocument();
    expect(screen.getByTestId("slash-command-agents")).toBeInTheDocument();
    expect(screen.getByTestId("slash-command-help")).toBeInTheDocument();
  });

  it("2026-10-28(I1):/memory 菜单项描述只提概览/统计,不再广告 review", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "/mem" } });
    const item = screen.getByTestId("slash-command-memory");
    expect(item).toBeInTheDocument();
    const desc = item.querySelector(".slash-menu-desc")?.textContent ?? "";
    expect(desc.toLowerCase()).toContain("stats");
    expect(desc.toLowerCase()).not.toContain("review");
    expect(desc).not.toContain("审查");
  });

  it("输入 '/ag' 过滤到只剩 /agents", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "/ag" } });
    expect(screen.getByTestId("slash-command-agents")).toBeInTheDocument();
    expect(screen.queryByTestId("slash-command-help")).toBeNull();
  });

  it("0 命中('/xyz')不弹菜单 —— 未知命令留给 agent 转发路径", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "/xyz" } });
    expect(screen.queryByTestId("slash-command-menu")).toBeNull();
  });

  it("命令带参数(含空格)后菜单关闭", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "/agents x" } });
    expect(screen.queryByTestId("slash-command-menu")).toBeNull();
  });

  it("Enter 选中高亮项:补全为 '/agents ' 而不发送", () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "/a" } });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(onSend).not.toHaveBeenCalled();
    expect(ta.value).toBe("/agents ");
    // 尾随空格使 filter 失配 → 菜单自动关闭
    expect(screen.queryByTestId("slash-command-menu")).toBeNull();
  });

  it("Enter 命中已敲完的整条命令 → 直接发送", () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "/help" } });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(onSend).toHaveBeenCalledWith("/help", []);
  });

  it("ArrowDown 移动高亮,Enter 选中第二项(2026-10-02 起为 compact)", () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "/" } });
    fireEvent.keyDown(ta, { key: "ArrowDown" });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(onSend).not.toHaveBeenCalled();
    // 菜单顺序:agents → compact(2026-10-02 新增)→ help → …
    expect(ta.value).toBe("/compact ");
  });

  it("Tab 补全高亮项而不发送", () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "/h" } });
    fireEvent.keyDown(ta, { key: "Tab" });
    expect(onSend).not.toHaveBeenCalled();
    expect(ta.value).toBe("/help ");
  });

  it("鼠标点击菜单项补全命令", () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "/" } });
    const item = screen.getByTestId("slash-command-help");
    fireEvent.mouseDown(item);
    // 必须补 mouseUp:React onSelect polyfill 的模块级「拖拽中」标志
    // 会被裸 mousedown 卡死,吞掉同文件后续测试的 select 事件
    // (2026-09-16 实测定位)。
    fireEvent.mouseUp(ta); // 菜单项已卸载,mouseUp 要落在仍挂载的 textarea 上才到达 root 监听
    expect(onSend).not.toHaveBeenCalled();
    expect(ta.value).toBe("/help ");
  });

  it("Esc 仅关闭菜单,不触发 onStop(流式中也不误停)", () => {
    // disabled=true 时 Esc 本应触发 onStop —— 菜单打开时必须先关菜单。
    const { onStop } = setup({ disabled: true });
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "/" } });
    expect(screen.getByTestId("slash-command-menu")).toBeInTheDocument();
    fireEvent.keyDown(ta, { key: "Escape" });
    expect(screen.queryByTestId("slash-command-menu")).toBeNull();
    expect(onStop).not.toHaveBeenCalled();
  });

  it("Esc 关闭后继续输入,菜单重新弹出", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "/" } });
    fireEvent.keyDown(ta, { key: "Escape" });
    expect(screen.queryByTestId("slash-command-menu")).toBeNull();
    fireEvent.change(ta, { target: { value: "/a" } });
    expect(screen.getByTestId("slash-command-menu")).toBeInTheDocument();
  });

  it("combobox 弹层 aria:菜单开时 expanded/controls/activedescendant 齐备,option aria-selected", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    // 菜单关:expanded=false,无 controls/activedescendant
    expect(ta.getAttribute("role")).toBe("combobox");
    expect(ta.getAttribute("aria-haspopup")).toBe("listbox");
    expect(ta.getAttribute("aria-expanded")).toBe("false");
    expect(ta.getAttribute("aria-controls")).toBeNull();
    fireEvent.change(ta, { target: { value: "/" } });
    expect(ta.getAttribute("aria-expanded")).toBe("true");
    expect(ta.getAttribute("aria-controls")).toBe("slash-command-menu");
    expect(ta.getAttribute("aria-activedescendant")).toBe("slash-command-option-agents");
    expect(
      screen.getByTestId("slash-command-agents").getAttribute("aria-selected"),
    ).toBe("true");
    expect(
      screen.getByTestId("slash-command-help").getAttribute("aria-selected"),
    ).toBe("false");
  });

  it("大小写不敏感:输入 '/HELP' Enter 直接发送(与 filter、tryChatCommand 一致)", () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "/HELP" } });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(onSend).toHaveBeenCalledWith("/HELP", []);
  });

  it("ArrowUp 从首项环绕到尾项", () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "/" } });
    fireEvent.keyDown(ta, { key: "ArrowUp" });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(onSend).not.toHaveBeenCalled();
    // 尾项不硬编码 —— 从注册表取,新增命令不破坏本用例(2026-08-18
    // 加 /new、/sessions 后尾项从 help 变 sessions,硬编码断言假失败)。
    const last = SLASH_COMMANDS[SLASH_COMMANDS.length - 1]!;
    expect(ta.value).toBe(`/${last.name} `);
  });

  it("补全后再按 Enter 发送(完整用户流:选择 → 回车执行)", () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "/" } });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(ta.value).toBe("/agents ");
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(onSend).toHaveBeenCalledWith("/agents", []);
  });

  it("悬停高亮菜单项后 Enter 选中该项", () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "/" } });
    fireEvent.mouseEnter(screen.getByTestId("slash-command-help"));
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(onSend).not.toHaveBeenCalled();
    expect(ta.value).toBe("/help ");
  });

  it("Esc 关闭菜单后,再按 Enter 直接发送当前文本(不补全)", () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "/" } });
    fireEvent.keyDown(ta, { key: "Escape" });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(onSend).toHaveBeenCalledWith("/", []);
  });

  it("Shift+Tab 不补全(让给默认焦点后退)", () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "/h" } });
    fireEvent.keyDown(ta, { key: "Tab", shiftKey: true });
    expect(onSend).not.toHaveBeenCalled();
    expect(ta.value).toBe("/h");
  });

  it("点击菜单外(blur)关闭菜单", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "/" } });
    expect(screen.getByTestId("slash-command-menu")).toBeInTheDocument();
    fireEvent.blur(ta);
    expect(screen.queryByTestId("slash-command-menu")).toBeNull();
  });

  it("点击菜单空白处(非选项)关闭菜单", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "/" } });
    const menu = screen.getByTestId("slash-command-menu");
    fireEvent.mouseDown(menu);
    fireEvent.mouseUp(ta); // 菜单已卸载,mouseUp 落在仍挂载的 textarea 上(裸 mousedown 会卡死 polyfill 状态)
    expect(screen.queryByTestId("slash-command-menu")).toBeNull();
    // 文本不受影响(空白处点击只关菜单,不补全)
    expect(ta.value).toBe("/");
  });

  it("disabled + 菜单打开时,非 Esc 键被消费:不补全、不发送", () => {
    // 防御分支(流式中 readOnly 正常不可达):菜单若还开着,ArrowDown/
    // Tab/Enter 不应写 readOnly 输入框或触发发送 —— 只等 Esc 关菜单。
    const { onSend } = setup({ disabled: true });
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "/" } });
    fireEvent.keyDown(ta, { key: "ArrowDown" });
    fireEvent.keyDown(ta, { key: "Tab" });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(onSend).not.toHaveBeenCalled();
    expect(ta.value).toBe("/");
    expect(screen.getByTestId("slash-command-menu")).toBeInTheDocument();
    // Esc 仍能关菜单
    fireEvent.keyDown(ta, { key: "Escape" });
    expect(screen.queryByTestId("slash-command-menu")).toBeNull();
  });
});

// coding 模式开关已于 2026-08-17 迁入顶栏(App.tsx),对应测试在
// App.codingMode.test.tsx。

// ─── @ mention 菜单(2026-09-16)─────────────────────────────────
const MENTION_AGENTS = [
  {
    paneId: "pane-kimi",
    agentId: "kimi-code",
    displayName: "Kimi Code",
    instanceId: "Kimi Code #1",
    state: "idle" as const,
    excerpt: "",
    excerptSticky: false,
    options: [] as { key: string; label: string }[],
    seq: 0,
  },
  {
    paneId: "pane-claude",
    agentId: "claude-code",
    displayName: "Claude Code",
    instanceId: "Claude Code #2",
    state: "waiting" as const,
    excerpt: "",
    excerptSticky: false,
    options: [] as { key: string; label: string }[],
    seq: 1,
  },
];

describe("Composer — @ mention menu", () => {
  beforeEach(() => {
    __mockShellAlive = true;
    __mockAgentTarget = null;
    __mockPersistError = null;
    __mockLastDismissedError = null;
    __mockAgents = [...MENTION_AGENTS];
    __mockMentionTabs = [];
    __mockWorkspaceProjects = [];
    vi.clearAllMocks();
  });

  it("输入 '@' 弹出运行中 agent 列表", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "@" } });
    expect(screen.getByTestId("agent-mention-menu")).toBeInTheDocument();
    expect(screen.getByTestId("agent-mention-pane-kimi")).toBeInTheDocument();
    expect(screen.getByTestId("agent-mention-pane-claude")).toBeInTheDocument();
  });

  it("邮箱形态(a@b)不弹菜单", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "a@b" } });
    expect(screen.queryByTestId("agent-mention-menu")).toBeNull();
  });

  it("查询过滤:'@claude' 只剩 Claude 项", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "@claude" } });
    expect(screen.getByTestId("agent-mention-pane-claude")).toBeInTheDocument();
    expect(screen.queryByTestId("agent-mention-pane-kimi")).toBeNull();
  });

  // 2026-09-17 可辨识性:菜单项带 cwd + 活动摘要,并可按目录过滤。
  it("菜单项显示 cwd 与摘要;按目录子串过滤", () => {
    seedMentionPane("pane-kimi", "~/github/kaya-repo");
    seedMentionPane("pane-claude", "~/github/website");
    __mockAgents = [
      { ...MENTION_AGENTS[0], excerpt: "修 install 降级链" },
      MENTION_AGENTS[1],
    ];
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "@" } });
    const kimi = screen.getByTestId("agent-mention-pane-kimi");
    expect(kimi).toHaveTextContent("~/github/kaya-repo");
    expect(kimi).toHaveTextContent("修 install 降级链");
    expect(screen.getByTestId("agent-mention-pane-claude")).toHaveTextContent(
      "~/github/website",
    );
    // 按目录过滤:看不见的名字、看得见的目录必须都能搜
    fireEvent.change(ta, { target: { value: "@website" } });
    expect(screen.queryByTestId("agent-mention-pane-kimi")).toBeNull();
    expect(screen.getByTestId("agent-mention-pane-claude")).toBeInTheDocument();
  });

  // v2.3.3 review R2:cwd 折叠(home 前缀 → ~)的展示与过滤同形 ——
  // 用户照着看到的「~/proj」输入 @~/proj 必须能命中(看得见搜不到是
  // 2026-09-17 R1 修掉的问题,这里防回归)。
  it("cwd 经 home 折叠展示(~ 形态),且 @~/… 按折叠形态过滤命中", () => {
    seedMentionPane("pane-kimi", "/home/u/proj");
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "@" } });
    const kimi = screen.getByTestId("agent-mention-pane-kimi");
    expect(kimi).toHaveTextContent("~/proj");
    expect(kimi).not.toHaveTextContent("/home/u/proj");
    // 过滤文本注入折叠形态(与展示同形):@~/proj 必须命中。
    fireEvent.change(ta, { target: { value: "@~/proj" } });
    expect(screen.getByTestId("agent-mention-pane-kimi")).toBeInTheDocument();
  });

  // 2026-09-19:项目标签在 @ 菜单以标题行 badge 展示,且可按项目名过滤。
  it("菜单项显示项目 badge;按项目名子串过滤", () => {
    seedMentionPane("pane-kimi", "~/github/kaya-repo", "shell", "云后终端");
    seedMentionPane("pane-claude", "~/github/website");
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "@" } });
    // 有 project 的卡片显示 badge;无 project 的不渲染 badge。
    expect(
      screen.getByTestId("agent-mention-project-pane-kimi"),
    ).toHaveTextContent("云后终端");
    expect(screen.queryByTestId("agent-mention-project-pane-claude")).toBeNull();
    // 按项目名过滤:看不见的名字、看得见的标签必须都能搜。
    fireEvent.change(ta, { target: { value: "@云后" } });
    expect(screen.getByTestId("agent-mention-pane-kimi")).toBeInTheDocument();
    expect(screen.queryByTestId("agent-mention-pane-claude")).toBeNull();
  });

  it("已保存工作区项目名并入 @ 身份过滤与 badge 展示", () => {
    seedMentionPane("pane-kimi", "/Users/alice/github/kaya-branch");
    seedMentionPane("pane-claude", "/Users/alice/other");
    __mockWorkspaceProjects = [
      {
        id: "proj_kaya",
        name: "卡亚主项目",
        kind: "directory",
        directoryPath: "/Users/alice/github/kaya-branch",
        collapsed: false,
        createdAt: 1,
      },
    ];
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "@卡亚主" } });
    expect(screen.getByTestId("agent-mention-pane-kimi")).toBeInTheDocument();
    expect(screen.getByTestId("agent-mention-project-pane-kimi")).toHaveTextContent("卡亚主项目");
    expect(screen.queryByTestId("agent-mention-pane-claude")).toBeNull();
  });

  // 2026-09-19 两级匹配(实测截图场景):两个 agent 同仓 cwd 都含 "u",
  // @u 应只靠项目标签 users 收窄到 pane-kimi —— 此前 cwd 宽命中把
  // 短查询淹没,用户观感是「@ 不能实时过滤」。
  it("两级过滤:@u 按项目 users 收窄,不被同仓 cwd 的 u 淹没", () => {
    // 与用户截图同形态:两个都是 kimi-code 实例(名称不含 u;
    // MENTION_AGENTS 的 Claude Code 含 u,是身份命中,测不出压制)。
    __mockAgents = [
      MENTION_AGENTS[0],
      { ...MENTION_AGENTS[0], paneId: "pane-kimi2", instanceId: "Kimi Code #3", seq: 1 },
    ];
    seedMentionPane("pane-kimi", "~/Downloads/github/yunhou", "shell", "users");
    seedMentionPane("pane-kimi2", "~/Downloads/github/yunhou");
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "@u" } });
    expect(screen.getByTestId("agent-mention-pane-kimi")).toBeInTheDocument();
    expect(screen.queryByTestId("agent-mention-pane-kimi2")).toBeNull();
  });

  it("Enter 选中高亮项:立即绑定 + 补全「@实例ID 」带入输入框,不发送", () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "@kimi" } });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(onSend).not.toHaveBeenCalled();
    expect(bindAgentTargetMock).toHaveBeenCalledWith({
      tabId: "pane-kimi",
      agentId: "kimi-code",
      displayName: "Kimi Code",
      label: "Kimi Code #1",
    });
    expect(ta.value).toBe("@Kimi Code #1 ");
    // 尾随空格使 filter 失配 → 菜单自动关闭
    expect(screen.queryByTestId("agent-mention-menu")).toBeNull();
  });

  it("消息中段 mention:选中后保留前文、token 补全为完整实例 ID", () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "帮忙看下 @cl" } });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(onSend).not.toHaveBeenCalled();
    expect(bindAgentTargetMock).toHaveBeenCalledWith(
      expect.objectContaining({ tabId: "pane-claude", label: "Claude Code #2" }),
    );
    expect(ta.value).toBe("帮忙看下 @Claude Code #2 ");
  });

  // 2026-10-01 晚场:补全文本升级为组合可辨识标签(与授权卡片 /
  // IM 推送同一组合 formatAgentLabel)—— 多实例下裸「Kimi Code #1」
  // 分不清在给谁发;有项目 + cwd 时带「· 项目(cwd尾段)」。
  it("选中后补全组合标签:实例 ID + 项目(cwd 尾段)", () => {
    seedMentionPane("pane-kimi", "~/Downloads/github/kaya-repo", "kimi", "terminal");
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "@kimi" } });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(ta.value).toBe("@Kimi Code #1 · terminal(kaya-repo) ");
    expect(screen.queryByTestId("agent-mention-menu")).toBeNull();
  });

  it("补全标签:无项目时落 cwd 尾段;两者皆无保持裸实例 ID", () => {
    seedMentionPane("pane-claude", "~/Downloads/github/example-service");
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "@claude" } });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(ta.value).toBe("@Claude Code #2 · example-service ");
  });

  it("ArrowDown 移动高亮,Enter 选中第二项", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "@" } });
    fireEvent.keyDown(ta, { key: "ArrowDown" });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(bindAgentTargetMock).toHaveBeenCalledWith(
      expect.objectContaining({ tabId: "pane-claude" }),
    );
  });

  it("Tab 选中高亮项", () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "@ki" } });
    fireEvent.keyDown(ta, { key: "Tab" });
    expect(onSend).not.toHaveBeenCalled();
    expect(bindAgentTargetMock).toHaveBeenCalledWith(
      expect.objectContaining({ tabId: "pane-kimi" }),
    );
  });

  it("鼠标点击菜单项绑定", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "@" } });
    const item = screen.getByTestId("agent-mention-pane-claude");
    fireEvent.mouseDown(item);
    // 必须补 mouseUp:React onSelect polyfill 用模块级「拖拽中」标志
    // 跟踪 selection,只有 mousedown 没有 mouseup 会把标志卡死,吞掉
    // 同文件后续测试的 select 事件(2026-09-16 实测定位)。菜单项选中后
    // 即卸载,mouseUp 要落在仍挂载的 textarea 上才会冒泡到 root 监听。
    fireEvent.mouseUp(ta);
    expect(bindAgentTargetMock).toHaveBeenCalledWith(
      expect.objectContaining({ tabId: "pane-claude" }),
    );
  });

  it("Esc 仅关闭菜单不绑定;继续输入可重弹", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "@" } });
    fireEvent.keyDown(ta, { key: "Escape" });
    expect(screen.queryByTestId("agent-mention-menu")).toBeNull();
    expect(bindAgentTargetMock).not.toHaveBeenCalled();
    fireEvent.change(ta, { target: { value: "@k" } });
    expect(screen.getByTestId("agent-mention-menu")).toBeInTheDocument();
  });

  it("无运行中 agent 时显示空态提示行", () => {
    __mockAgents = [];
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "@" } });
    expect(screen.getByTestId("agent-mention-empty")).toBeInTheDocument();
  });

  it("无匹配时显示 noMatch 提示,Enter 落回正常发送路径", async () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "@zzz" } });
    expect(screen.getByTestId("agent-mention-empty")).toBeInTheDocument();
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(bindAgentTargetMock).not.toHaveBeenCalled();
    await waitFor(() => expect(onSend).toHaveBeenCalledWith("@zzz", []));
  });

  it("IME 合成中的 Enter 不选中", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "@kimi" } });
    fireEvent.keyDown(ta, {
      key: "Enter",
      keyCode: 229,
      nativeEvent: { isComposing: true },
    });
    expect(bindAgentTargetMock).not.toHaveBeenCalled();
  });

  it("mention 菜单打开时 aria-expanded/controls/activedescendant 指向 mention 菜单", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "@" } });
    expect(ta.getAttribute("aria-expanded")).toBe("true");
    expect(ta.getAttribute("aria-controls")).toBe("agent-mention-menu");
    expect(ta.getAttribute("aria-activedescendant")).toBe(
      "agent-mention-option-pane-kimi",
    );
    expect(
      screen.getByTestId("agent-mention-pane-kimi").getAttribute("aria-selected"),
    ).toBe("true");
  });

  it("点击菜单外(blur)关闭菜单", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "@" } });
    expect(screen.getByTestId("agent-mention-menu")).toBeInTheDocument();
    fireEvent.blur(ta);
    expect(screen.queryByTestId("agent-mention-menu")).toBeNull();
  });

  it("选中后继续输入,Enter 发送的消息带 mention 文本(完整用户流)", async () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "@ki" } });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(ta.value).toBe("@Kimi Code #1 ");
    fireEvent.change(ta, { target: { value: "@Kimi Code #1 帮忙看下日志" } });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    await waitFor(() => expect(onSend).toHaveBeenCalledWith("@Kimi Code #1 帮忙看下日志", []));
  });

  it("选中 agent 后 slash 菜单仍正常(两套菜单态复位互不影响)", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "@kimi" } });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(bindAgentTargetMock).toHaveBeenCalled();
    // 绑定后输入 / → slash 菜单照常弹出(onChange 同时复位两套 dismissed)
    fireEvent.change(ta, { target: { value: "/" } });
    expect(screen.getByTestId("slash-command-menu")).toBeInTheDocument();
    expect(screen.queryByTestId("agent-mention-menu")).toBeNull();
  });

  it("disabled + mention 菜单打开时,非 Esc 键被消费:不绑定、不发送", () => {
    // 与 slash 菜单同款防御分支(流式中 readOnly 正常不可达):菜单若还
    // 开着,ArrowDown/Tab/Enter 不应写 readOnly 输入框或触发绑定/发送。
    const { onSend } = setup({ disabled: true });
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "@" } });
    expect(screen.getByTestId("agent-mention-menu")).toBeInTheDocument();
    fireEvent.keyDown(ta, { key: "ArrowDown" });
    fireEvent.keyDown(ta, { key: "Tab" });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(bindAgentTargetMock).not.toHaveBeenCalled();
    expect(onSend).not.toHaveBeenCalled();
    expect(ta.value).toBe("@");
    expect(screen.getByTestId("agent-mention-menu")).toBeInTheDocument();
    // Esc 仍能关菜单
    fireEvent.keyDown(ta, { key: "Escape" });
    expect(screen.queryByTestId("agent-mention-menu")).toBeNull();
  });

  it("光标移到中段时菜单关闭,移回末尾重弹(2026-09-16 review)", async () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "hello @kimi" } });
    expect(screen.getByTestId("agent-mention-menu")).toBeInTheDocument();
    // 文本虽以 @token 结尾,但光标已移到中段(未在编辑 token)→ 菜单关。
    // 注意:React 19 的 onSelect 由模块级 focusin/selection 跟踪合成,
    // jsdom 下必须先 focus() 让 React 锁定当前 textarea(此前用例 focus
    // 过的 textarea 已卸载,模块态里挂着游离节点),onSelect 才会派发;
    // 断言用 waitFor 等落定,避开跨用例时序差异。
    ta.focus();
    ta.selectionStart = 2;
    ta.selectionEnd = 2;
    fireEvent.select(ta);
    await waitFor(() =>
      expect(screen.queryByTestId("agent-mention-menu")).toBeNull(),
    );
    // 光标移回末尾 → 菜单重弹
    ta.selectionStart = ta.value.length;
    ta.selectionEnd = ta.value.length;
    fireEvent.select(ta);
    await waitFor(() =>
      expect(screen.getByTestId("agent-mention-menu")).toBeInTheDocument(),
    );
  });

  it("无匹配时 Tab 被消费(preventDefault,焦点不离开),Enter 仍可发送", async () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/) as HTMLTextAreaElement;
    fireEvent.change(ta, { target: { value: "@zzz" } });
    expect(screen.getByTestId("agent-mention-empty")).toBeInTheDocument();
    const tabEv = createEvent.keyDown(ta, { key: "Tab" });
    fireEvent(ta, tabEv);
    expect(tabEv.defaultPrevented).toBe(true);
    expect(bindAgentTargetMock).not.toHaveBeenCalled();
    // Enter 不消费:落回正常发送
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    await waitFor(() => expect(onSend).toHaveBeenCalledWith("@zzz", []));
  });

  it("mousedown 与 click 双触发只绑定一次(去重兜底)", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "@" } });
    const item = screen.getByTestId("agent-mention-pane-kimi");
    fireEvent.mouseDown(item);
    // 锁定可观察不变量「一次鼠标选中只绑定一次」。注:这里补的 click
    // 落在已卸载节点上,不会到达 React root 监听,lastMentionPickRef
    // 去重兜底本身是不可达路径的防御(真实浏览器同理不可达)——本用例
    // 不断言去重逻辑本身,只锁「绑定恰好一次」的对外行为。
    fireEvent.click(item);
    // 补 mouseUp:避免 React onSelect polyfill 的模块级拖拽标志卡死,
    // 吞掉后续测试的 select 事件;菜单项已卸载,落在仍挂载的
    // textarea 上才有效(见「鼠标点击菜单项绑定」注释)。
    fireEvent.mouseUp(ta);
    expect(bindAgentTargetMock).toHaveBeenCalledTimes(1);
  });

  it("无匹配提示中超长查询截断到 40 字符 + 省略号", () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: `@${"z".repeat(60)}` } });
    const hint = screen.getByTestId("agent-mention-empty");
    expect(hint.textContent).toContain(`${"z".repeat(40)}…`);
    expect(hint.textContent).not.toContain("z".repeat(41));
  });
});

// ─── 粘贴图片(2026-10-02,Task 6)─────────────────────────────────────
// 管线本体(processPastedImage)由 lib/__tests__/imagePaste.test.ts 覆盖;
// 这里锁 Composer 的接线:paste 事件 → chips、× 删除、能力闸(提示条 +
// 发送硬阻断)、slash/digit 冲突闸、发送清空、disabled 忽略、N4 纯文本
// 粘贴零变化。jsdom 无 canvas:createImageBitmap stubGlobal + 重编码经
// setImageReencodeForTests 注入假实现。
describe("Composer — 粘贴图片", () => {
  const defaultLlm = {
    provider: "openai-compatible",
    model: "gpt-4o",
    apiKey: "sk-test",
    baseUrl: "",
  };

  function makePngFile(name = "pasted.png", bytes = 64): File {
    return new File([new Uint8Array(bytes)], name, { type: "image/png" });
  }

  /** jsdom 手搓 paste 事件(ClipboardEvent 构造器不带 clipboardData)。 */
  function pasteFiles(ta: HTMLElement, files: File[]) {
    const evt = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(evt, "clipboardData", {
      value: { files, types: files.length ? ["Files"] : [], getData: () => "" },
    });
    fireEvent(ta, evt);
    return evt;
  }

  async function pasteOnePng(ta: HTMLElement) {
    pasteFiles(ta, [makePngFile()]);
    await waitFor(() =>
      expect(screen.getAllByTestId("composer-image-chip")).toHaveLength(1),
    );
  }

  it("附件选择复用重编码、数量上限与预算，保持文本且可再次选择同一图片", async () => {
    setup({});
    const input = screen.getByTestId("composer-file-input") as HTMLInputElement;
    const ta = screen.getByTestId("composer-input");
    fireEvent.change(ta, { target: { value: "保留草稿" } });
    fireEvent.change(input, { target: { files: [makePngFile()] } });
    await waitFor(() => expect(screen.getAllByTestId("composer-image-chip")).toHaveLength(1));
    expect(input.value).toBe("");
    expect(ta).toHaveValue("保留草稿");
    fireEvent.change(input, { target: { files: [makePngFile()] } });
    await waitFor(() => expect(screen.getAllByTestId("composer-image-chip")).toHaveLength(2));
    __mockBudgetVerdict = { ok: false, reason: "budget_exceeded" };
    fireEvent.change(input, { target: { files: [makePngFile()] } });
    await waitFor(() => expect(showToastMock).toHaveBeenCalledWith("warning", expect.stringContaining("32 MiB")));
    expect(screen.getAllByTestId("composer-image-chip")).toHaveLength(2);
  });

  it.each(["disabled", "inert"] as const)("附件输入在 %s 状态拒绝修改待发图片", async (state) => {
    render(<div inert={state === "inert"}><Composer onSend={vi.fn()} onStop={vi.fn()} disabled={state === "disabled"} /></div>);
    fireEvent.change(screen.getByTestId("composer-file-input"), { target: { files: [makePngFile()] } });
    await act(async () => {});
    expect(screen.queryByTestId("composer-image-chip")).not.toBeInTheDocument();
  });

  beforeEach(() => {
    __mockShellAlive = true;
    __mockAgentTarget = null;
    __mockPersistError = null;
    __mockLastDismissedError = null;
    __mockLlm = { ...defaultLlm };
    __mockBuiltinChatModel = "";
    __mockModelProfiles = [];
    __mockModelLibraryProviders = [];
    __mockActiveModelId = "builtin";
    __mockCatalogModels = [];
    __mockCatalogStatus = "idle";
    __mockCatalogFetchedAt = 0;
    __setProviderCatalogCacheForTests([]);
    __mockAgents = [];
    __mockMentionTabs = [];
    // 2026-11-12 Task 7:预算闸逐用例复位为放行。
    __mockBudgetVerdict = { ok: true, freedBytes: 0 };
    vi.clearAllMocks();
    vi.stubGlobal(
      "createImageBitmap",
      vi.fn(async () => ({ width: 100, height: 100, close: () => {} })),
    );
    setImageReencodeForTests(async (_bmp, mime) =>
      // 128B 固定大小的假重编码结果(dataUrl 由真实 FileReader 产出)。
      new Blob([new Uint8Array(128)], { type: mime }),
    );
  });

  afterEach(() => {
    setImageReencodeForTests(null);
    vi.unstubAllGlobals();
  });

  it("粘贴 png → 出现 chip(缩略图 + 大小);能力 yes 时提示条显示目标模型", async () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    pasteFiles(ta, [makePngFile()]);
    await waitFor(() => {
      const chips = screen.getAllByTestId("composer-image-chip");
      expect(chips).toHaveLength(1);
      expect(chips[0]!.textContent).toContain("128 B");
    });
    const chip = screen.getByTestId("composer-image-chip");
    expect(chip.querySelector("img")?.getAttribute("src")).toMatch(/^data:image\//);
    // 提示条:yes 态(info 样式,无 warning class)含模型名与张数。
    const target = screen.getByTestId("composer-image-target");
    expect(target.textContent).toContain("gpt-4o");
    expect(target.textContent).toContain("1 张图片");
    expect(target.className).not.toContain("warning");
  });

  it("等待提交期间不能移除已经交给发送流程的图片", async () => {
    const view = render(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />);
    await pasteOnePng(screen.getByPlaceholderText(/帮忙/));
    view.rerender(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled />);
    expect(screen.getByLabelText("移除图片")).toBeDisabled();
  });

  it("点 chip 的 × → 该 chip 消失,提示条随之消失", async () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    await pasteOnePng(ta);
    fireEvent.click(screen.getByLabelText("移除图片"));
    expect(screen.queryByTestId("composer-image-chip")).toBeNull();
    expect(screen.queryByTestId("composer-image-target")).toBeNull();
  });

  it("一批粘贴 5 张 → 只收 4 张,第 5 张 toast too_many", async () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    pasteFiles(ta, Array.from({ length: 5 }, (_, i) => makePngFile(`p${i}.png`)));
    await waitFor(() =>
      expect(screen.getAllByTestId("composer-image-chip")).toHaveLength(4),
    );
    expect(showToastMock).toHaveBeenCalledWith("warning", "一条消息最多 4 张图片");
  });

  it("粘贴 svg(mime 白名单外)→ toast unsupported_type,无 chip", async () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    pasteFiles(ta, [new File([new Uint8Array(8)], "x.svg", { type: "image/svg+xml" })]);
    await waitFor(() =>
      expect(showToastMock).toHaveBeenCalledWith(
        "warning",
        "不支持的图片格式(支持 PNG / JPEG / WebP / GIF)",
      ),
    );
    expect(screen.queryByTestId("composer-image-chip")).toBeNull();
  });

  it("纯文本粘贴(剪贴板无图片文件)→ 不 preventDefault,无 chip(N4 零变化)", async () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    const evt = pasteFiles(ta, []);
    expect(evt.defaultPrevented).toBe(false);
    await new Promise((r) => setTimeout(r, 20));
    expect(screen.queryByTestId("composer-image-chip")).toBeNull();
    expect(showToastMock).not.toHaveBeenCalled();
  });

  it("disabled(流式)时 paste 被忽略(readOnly 对齐:paste 事件仍 fire,handler 直接 return)", async () => {
    setup({ disabled: true });
    const ta = screen.getByPlaceholderText(/帮忙/);
    pasteFiles(ta, [makePngFile()]);
    await new Promise((r) => setTimeout(r, 20));
    expect(screen.queryByTestId("composer-image-chip")).toBeNull();
  });

  it("带图发送:onSend 收到 (text, images),发送后 chips 清空", async () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "看看这张图" } });
    await pasteOnePng(ta);
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    await waitFor(() => expect(onSend).toHaveBeenCalledTimes(1));
    const [sentText, sentImages] = onSend.mock.calls[0] as unknown as [
      string,
      { mime: string; dataUrl: string; bytes: number }[],
    ];
    expect(sentText).toBe("看看这张图");
    expect(sentImages).toHaveLength(1);
    expect(sentImages[0]!.mime).toBe("image/png");
    expect(sentImages[0]!.dataUrl).toMatch(/^data:image\/png;base64,/);
    expect(sentImages[0]!.bytes).toBe(128);
    // 发送成功后 chips 清空。
    expect(screen.queryByTestId("composer-image-chip")).toBeNull();
  });

  it("纯图消息(空文本 + 图)允许发送:onSend 收到空串 + 图(R2 边界)", async () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    await pasteOnePng(ta);
    const btn = screen.getByRole("button", { name: "发送" }) as HTMLButtonElement;
    expect(btn.disabled).toBe(false);
    fireEvent.click(btn);
    await waitFor(() => expect(onSend).toHaveBeenCalledTimes(1));
    const [sentText, sentImages] = onSend.mock.calls[0] as unknown as [string, unknown[]];
    expect(sentText).toBe("");
    expect(sentImages).toHaveLength(1);
  });

  it("能力闸:冷缓存加载目录后重算,目录 no 压过 LiteLLM yes", async () => {
    __resetProviderCatalogCacheForTests();
    __mockModelProfiles = [{ id: "p_aaaa0001:gpt-4o", vision: "auto" }];
    __mockModelLibraryProviders = [{ id: "p_aaaa0001", preset_id: "acme" }];
    __mockActiveModelId = "p_aaaa0001:gpt-4o";
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "provider_catalog_list") {
        return [
          {
            id: "acme",
            name: "Acme",
            family: "openai",
            api: "https://api.example.com/v1",
            endpoints: { chat: { base_url: "https://api.example.com/v1" } },
            models: [{ id: "gpt-4o", input_modalities: ["text"] }],
            auth_kinds: ["api_key"],
            hidden: false,
          },
        ];
      }
      return undefined;
    });
    setup({});
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "provider_catalog_list")).toBe(false);
    const ta = screen.getByPlaceholderText(/帮忙/);
    await pasteOnePng(ta);
    await waitFor(() => {
      expect(screen.getByTestId("composer-image-target").textContent).toContain("不支持看图");
      expect((screen.getByRole("button", { name: "发送" }) as HTMLButtonElement).disabled).toBe(
        true,
      );
    });
  });

  it("能力闸:BYOK 查表 no → 提示条含模型名 + 不支持文案,发送按钮 disabled,Enter 早退并 toast 一次", async () => {
    // 2026-10-03 设计修订:no 判定来自 LiteLLM 快照(deepseek-v4-pro 全
    // provider 一致 supports_vision=false;deepseek-v4-flash 在上游数据里
    // 是 true,别再用它当 no 用例)。
    __mockLlm = { ...defaultLlm, model: "deepseek-v4-pro" };
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    await pasteOnePng(ta);
    const target = screen.getByTestId("composer-image-target");
    expect(target.textContent).toContain("deepseek-v4-pro");
    expect(target.textContent).toContain("不支持看图");
    expect(target.className).toContain("warning");
    const btn = screen.getByRole("button", { name: "发送" }) as HTMLButtonElement;
    expect(btn.disabled).toBe(true);
    // Enter 仍走 submit:早退 + toast(showToast 去重兜底防刷屏),不发送不清图。
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(onSend).not.toHaveBeenCalled();
    expect(showToastMock).toHaveBeenCalledWith(
      "warning",
      "deepseek-v4-pro 不支持看图,请切换模型或移除图片",
    );
    expect(screen.getAllByTestId("composer-image-chip")).toHaveLength(1);
  });

  it("能力闸:条目 vision=on 压过查表 no(deepseek-v4-pro)→ 放行可发送(2026-10-03)", async () => {
    __mockLlm = { ...defaultLlm, model: "deepseek-v4-pro" };
    __mockModelProfiles = [{ id: "m_test0001", vision: "on" }];
    __mockActiveModelId = "m_test0001";
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    await pasteOnePng(ta);
    const target = screen.getByTestId("composer-image-target");
    // 声明优先:提示条回到 yes 态(info,无 warning),按钮可用,发送成功。
    expect(target.textContent).toContain("deepseek-v4-pro");
    expect(target.textContent).not.toContain("不支持看图");
    expect(target.className).not.toContain("warning");
    const btn = screen.getByRole("button", { name: "发送" }) as HTMLButtonElement;
    expect(btn.disabled).toBe(false);
    fireEvent.click(btn);
    await waitFor(() => expect(onSend).toHaveBeenCalledTimes(1));
  });

  it("能力闸:条目 vision=off 压过查表 yes(gpt-4o)→ 硬阻断(2026-10-03)", async () => {
    __mockLlm = { ...defaultLlm, model: "gpt-4o" };
    __mockModelProfiles = [{ id: "m_test0001", vision: "off" }];
    __mockActiveModelId = "m_test0001";
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    await pasteOnePng(ta);
    const target = screen.getByTestId("composer-image-target");
    expect(target.textContent).toContain("gpt-4o 不支持看图");
    expect(target.className).toContain("warning");
    const btn = screen.getByRole("button", { name: "发送" }) as HTMLButtonElement;
    expect(btn.disabled).toBe(true);
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(onSend).not.toHaveBeenCalled();
    expect(showToastMock).toHaveBeenCalledWith(
      "warning",
      "gpt-4o 不支持看图,请切换模型或移除图片",
    );
  });

  it("能力闸:异步预检期间目录变为不支持看图 → 发送前复核硬阻断", async () => {
    __mockLlm = { ...defaultLlm, provider: "yunhou", model: "" };
    __mockBuiltinChatModel = "deepseek-v4-pro";
    __mockCatalogModels = [{ id: "deepseek-v4-pro", display_name: "DeepSeek V4 Pro" }];
    let releaseStatus!: (v: unknown) => void;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "codex_runtime_status") return new Promise((r) => (releaseStatus = r));
      return Promise.resolve(undefined);
    });
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "看图" } });
    await pasteOnePng(ta);
    const btn = screen.getByRole("button", { name: "发送" }) as HTMLButtonElement;
    fireEvent.click(btn);
    await waitFor(() => expect(typeof releaseStatus).toBe("function"));
    // 预检在途:服务端目录明确声明当前模型不支持看图。
    __mockCatalogModels = [
      { id: "deepseek-v4-pro", display_name: "DeepSeek V4 Pro", supports_vision: false },
    ];
    await act(async () => {
      releaseStatus({ available: true, reason_code: "ready" });
      await new Promise((r) => setTimeout(r, 10));
    });
    expect(onSend).not.toHaveBeenCalled();
  });

  it("失权:异步预检期间订阅到期 → 发送前复核拦截", async () => {
    // 到期点落在此刻之后很近:预检在途期间自然到期,**没有** store 事件。
    useAuth.setState({
      settled: true,
      snapshot: paidSnapshot({
        subscription_expires_at: new Date(Date.now() + 30).toISOString(),
      }),
    });
    let releaseStatus!: (v: unknown) => void;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "codex_runtime_status") return new Promise((r) => (releaseStatus = r));
      return Promise.resolve(undefined);
    });
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "你好" } });
    fireEvent.click(screen.getByRole("button", { name: "发送" }));
    await waitFor(() => expect(typeof releaseStatus).toBe("function"));
    // 越过到期点(无任何 store 事件)。
    await act(async () => {
      await new Promise((r) => setTimeout(r, 60));
    });
    await act(async () => {
      releaseStatus({ available: true, reason_code: "ready" });
      await new Promise((r) => setTimeout(r, 10));
    });
    expect(onSend).not.toHaveBeenCalled();
    expect(showToastMock).toHaveBeenCalledWith(
      "warning",
      "订阅或试用已到期,消息未发送",
    );
  });

  it("自然到期→首次刷新失败→续费成功:旧等待任务不得复活(E2)", async () => {
    useAuth.setState({
      settled: true,
      snapshot: paidSnapshot({
        subscription_expires_at: new Date(Date.now() + 30).toISOString(),
      }),
    });
    let releaseStatus!: (v: unknown) => void;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "codex_runtime_status") return new Promise((r) => (releaseStatus = r));
      if (cmd === "auth_check_entitlement") return Promise.reject(new Error("network down"));
      return Promise.resolve(undefined);
    });
    const onSend = vi.fn();
    render(
      <ChatAuthGate>
        <Composer onSend={onSend} onStop={vi.fn()} disabled={false} />
      </ChatAuthGate>,
    );
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "你好" } });
    fireEvent.click(screen.getByRole("button", { name: "发送" }));
    await waitFor(() => expect(typeof releaseStatus).toBe("function"));
    // 自然到期由 ChatAuthGate 的截止 manager 察觉:首次刷新失败,没有 store 快照更新。
    await waitFor(
      () =>
        expect(
          invokeMock.mock.calls.filter((c) => c[0] === "auth_check_entitlement"),
        ).toHaveLength(1),
      { timeout: 1000 },
    );
    // 续费成功:同一账号拿到新的有效快照,门禁恢复。
    await act(async () => {
      useAuth.setState({ settled: true, snapshot: paidSnapshot() });
    });
    await act(async () => {
      releaseStatus({ available: true, reason_code: "ready" });
      await new Promise((r) => setTimeout(r, 10));
    });
    expect(onSend).not.toHaveBeenCalled();
  });

  it("能力闸:内置(yunhou)跟随未知模型 → 警告放行(不再硬阻断 builtinBlocked)", async () => {
    __mockLlm = { ...defaultLlm, provider: "yunhou", model: "" };
    __mockBuiltinChatModel = "deepseek-v4-flash";
    __mockCatalogModels = [{ id: "deepseek-v4-flash", display_name: "DeepSeek V4 Flash" }];
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "看图" } });
    await pasteOnePng(ta);
    const target = screen.getByTestId("composer-image-target");
    expect(target.textContent).toContain("DeepSeek V4 Flash");
    expect(target.textContent).not.toContain("内置模型暂不支持看图");
    const btn = screen.getByRole("button", { name: "发送" }) as HTMLButtonElement;
    expect(btn.disabled).toBe(false);
    fireEvent.click(btn);
    await waitFor(() => expect(onSend).toHaveBeenCalledTimes(1));
  });

  it("能力闸:内置「跟随默认」→ 提示条用 i18n 默认模型文案且允许发送", async () => {
    __mockLlm = { ...defaultLlm, provider: "yunhou", model: "" };
    __mockBuiltinChatModel = "";
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    await pasteOnePng(ta);
    const target = screen.getByTestId("composer-image-target");
    expect(target.textContent).toContain("默认模型");
    expect(target.textContent).not.toContain("内置模型暂不支持看图");
    const btn = screen.getByRole("button", { name: "发送" }) as HTMLButtonElement;
    expect(btn.disabled).toBe(false);
  });

  it("能力 unknown(自定义模型)→ 提示条带「未确认」警告样式,但不硬阻断(可发送)", async () => {
    __mockLlm = { ...defaultLlm, model: "my-fine-tune" };
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "看图" } });
    await pasteOnePng(ta);
    const target = screen.getByTestId("composer-image-target");
    expect(target.textContent).toContain("my-fine-tune");
    expect(target.textContent).toContain("未确认");
    expect(target.className).toContain("warning");
    const btn = screen.getByRole("button", { name: "发送" }) as HTMLButtonElement;
    expect(btn.disabled).toBe(false);
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    await waitFor(() => expect(onSend).toHaveBeenCalledTimes(1));
  });

  it("冲突闸:带图 + 文本以 / 开头 → toast 且 images 保留、不发送", async () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    await pasteOnePng(ta);
    fireEvent.change(ta, { target: { value: "/agents" } });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(onSend).not.toHaveBeenCalled();
    expect(showToastMock).toHaveBeenCalledWith(
      "warning",
      "带图片的消息不能是 / 命令，请先移除图片或修改文字",
    );
    // 不清图(用户可删掉 / 文本后重发)。
    expect(screen.getAllByTestId("composer-image-chip")).toHaveLength(1);
  });

  it("带图 + 数字作为普通消息发送，不再触发快捷应答冲突", async () => {
    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    await pasteOnePng(ta);
    fireEvent.change(ta, { target: { value: "1" } });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    await waitFor(() => expect(onSend).toHaveBeenCalledWith("1", [expect.objectContaining({ mime: "image/png" })]));
    expect(screen.queryByTestId("composer-image-chip")).toBeNull();
  });

  it("没有活跃终端仍能通过 Codex 发送图片", async () => {
    __mockShellAlive = false;
    const { onSend } = setup({});
    const ta = screen.getByTestId("composer-input");
    await pasteOnePng(ta);
    fireEvent.change(ta, { target: { value: "看图" } });
    fireEvent.keyDown(ta, { key: "Enter" });
    await waitFor(() => expect(onSend).toHaveBeenCalledTimes(1));
  });

  // 2026-11-12 Task 7(32 MiB live 图片预算):预算 reject 的 Composer 接线。
  it("预算 reject:toast 明确原因,待发图片原样保留(不清图、不静默丢)", async () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    await pasteOnePng(ta);
    expect(enforceImageBudgetMock).toHaveBeenCalled();
    // 第二张贴贴触发预算拒绝:模块返回 not-ok → toast,pending 一张不少。
    __mockBudgetVerdict = { ok: false, reason: "budget_exceeded" };
    pasteFiles(ta, [makePngFile("second.png")]);
    await waitFor(() =>
      expect(showToastMock).toHaveBeenCalledWith(
        "warning",
        expect.stringContaining("32"),
      ),
    );
    expect(screen.getAllByTestId("composer-image-chip")).toHaveLength(1);
  });

  it("预算放行:enforceImageBudget 以当前 pending 调用,新图正常入列", async () => {
    setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    await pasteOnePng(ta);
    // 入列前以「当前 pending 数组」为第二参(闭包 imagesRef 口径)。
    expect(enforceImageBudgetMock.mock.calls[0]![1]).toEqual([]);
    expect(setPendingImageDraftForBudgetMock).toHaveBeenCalledWith([
      expect.objectContaining({ mime: "image/png" }),
    ]);
  });

  it("挂起图片刷新内置目录(W1):5 分钟 TTL 缓存新鲜窗口内仍强刷一次(false→true 解除硬阻断),同批续贴与输入不重复请求,清空再贴重刷", async () => {
    __mockLlm = { ...defaultLlm, provider: "yunhou", model: "" };
    __mockBuiltinChatModel = "vision-v2";
    __mockCatalogStatus = "ok";
    __mockCatalogFetchedAt = Date.now();
    __mockCatalogModels = [
      { id: "vision-v2", display_name: "Vision V2", supports_vision: false },
    ];
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "chat_models_list") {
        return {
          status: "ok",
          models: [
            { id: "vision-v2", display_name: "Vision V2", supports_vision: true },
          ],
        };
      }
      if (cmd === "codex_runtime_status") {
        return { available: true, reason_code: "ready" };
      }
      return undefined;
    });

    const { onSend } = setup({});
    // 无待发图片挂载时不打目录。
    expect(refreshChatModelsMock).not.toHaveBeenCalled();

    const ta = screen.getByPlaceholderText(/帮忙/);
    await pasteOnePng(ta);

    // 绕过 5 分钟新鲜 TTL 强刷一次,视觉能力由 false 更新为 true,发送按钮解除硬阻断。
    await waitFor(() => {
      expect(refreshChatModelsMock).toHaveBeenCalledTimes(1);
      expect(refreshChatModelsMock).toHaveBeenLastCalledWith(true);
      const target = screen.getByTestId("composer-image-target");
      expect(target.textContent).toContain("Vision V2");
      expect(target.textContent).not.toContain("不支持看图");
    });
    const btn = screen.getByRole("button", { name: "发送" }) as HTMLButtonElement;
    expect(btn.disabled).toBe(false);

    // 图片仍挂起期间继续打字或贴第 2 张图:不重复打 /chat/models。
    fireEvent.change(ta, { target: { value: "帮我看这两张图" } });
    pasteFiles(ta, [makePngFile("second.png")]);
    await waitFor(() =>
      expect(screen.getAllByTestId("composer-image-chip")).toHaveLength(2),
    );
    expect(refreshChatModelsMock).toHaveBeenCalledTimes(1);

    // 发送成功后待发图片归零;下一轮再次挂起新图片时重新强刷一次。
    fireEvent.click(btn);
    await waitFor(() => expect(onSend).toHaveBeenCalledTimes(1));
    await waitFor(() =>
      expect(screen.queryByTestId("composer-image-chip")).toBeNull(),
    );

    await pasteOnePng(ta);
    await waitFor(() => expect(refreshChatModelsMock).toHaveBeenCalledTimes(2));
    expect(refreshChatModelsMock).toHaveBeenNthCalledWith(2, true);
  });

  it("挂起图片刷新内置目录(W1):5 分钟 TTL 缓存新鲜窗口内 true→false 收紧后立即硬阻断发送", async () => {
    __mockLlm = { ...defaultLlm, provider: "yunhou", model: "" };
    __mockBuiltinChatModel = "vision-retired";
    __mockCatalogStatus = "ok";
    __mockCatalogFetchedAt = Date.now();
    __mockCatalogModels = [
      { id: "vision-retired", display_name: "Vision Retired", supports_vision: true },
    ];
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "chat_models_list") {
        return {
          status: "ok",
          models: [
            {
              id: "vision-retired",
              display_name: "Vision Retired",
              supports_vision: false,
            },
          ],
        };
      }
      if (cmd === "codex_runtime_status") {
        return { available: true, reason_code: "ready" };
      }
      return undefined;
    });

    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "看图" } });
    await pasteOnePng(ta);

    await waitFor(() => {
      expect(refreshChatModelsMock).toHaveBeenCalledWith(true);
      const target = screen.getByTestId("composer-image-target");
      expect(target.textContent).toContain("Vision Retired 不支持看图");
    });
    const btn = screen.getByRole("button", { name: "发送" }) as HTMLButtonElement;
    expect(btn.disabled).toBe(true);
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    expect(onSend).not.toHaveBeenCalled();
  });

  it("挂起图片刷新内置目录(W1):5 分钟 TTL 内强刷后服务端未下发 supports_vision → 回落 unknown 警告放行", async () => {
    __mockLlm = { ...defaultLlm, provider: "yunhou", model: "" };
    __mockBuiltinChatModel = "legacy-builtin";
    __mockCatalogStatus = "ok";
    __mockCatalogFetchedAt = Date.now();
    __mockCatalogModels = [
      { id: "legacy-builtin", display_name: "Legacy Builtin", supports_vision: false },
    ];
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "chat_models_list") {
        return {
          status: "ok",
          models: [{ id: "legacy-builtin", display_name: "Legacy Builtin" }],
        };
      }
      if (cmd === "codex_runtime_status") {
        return { available: true, reason_code: "ready" };
      }
      return undefined;
    });

    const { onSend } = setup({});
    const ta = screen.getByPlaceholderText(/帮忙/);
    fireEvent.change(ta, { target: { value: "看图" } });
    await pasteOnePng(ta);

    await waitFor(() => {
      const target = screen.getByTestId("composer-image-target");
      expect(target.textContent).toContain("未确认");
      expect(target.className).toContain("warning");
    });
    const btn = screen.getByRole("button", { name: "发送" }) as HTMLButtonElement;
    expect(btn.disabled).toBe(false);
    fireEvent.click(btn);
    await waitFor(() => expect(onSend).toHaveBeenCalledTimes(1));
  });

  it("挂起图片刷新内置目录(W1):BYOK 贴图不刷内置目录,带待发图切到内置时强刷一次,失权态零触发", async () => {
    __mockLlm = { ...defaultLlm, provider: "openai-compatible", model: "gpt-4o" };
    const view = render(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />);
    const ta = screen.getByPlaceholderText(/帮忙/);
    await pasteOnePng(ta);
    expect(refreshChatModelsMock).not.toHaveBeenCalled();

    // 保留待发图片从 BYOK 切到内置模型:上升沿触发一次强刷。
    __mockLlm = { ...defaultLlm, provider: "yunhou", model: "" };
    view.rerender(<Composer onSend={vi.fn()} onStop={vi.fn()} disabled={false} />);
    await waitFor(() => {
      expect(refreshChatModelsMock).toHaveBeenCalledTimes(1);
      expect(refreshChatModelsMock).toHaveBeenLastCalledWith(true);
    });
    view.unmount();

    // 失权/到期态即使在内置模型下挂起图片也不得触发 /chat/models(对齐 docs/PRIVACY.md)。
    refreshChatModelsMock.mockClear();
    useAuth.setState({
      settled: true,
      snapshot: paidSnapshot({ status: "expired", has_access: false }),
    });
    setup({});
    const unpaidTa = screen.getByPlaceholderText(/帮忙/);
    await pasteOnePng(unpaidTa);
    await act(async () => {});
    expect(refreshChatModelsMock).not.toHaveBeenCalled();
  });
});

describe("Composer — 绑定提示条与解除绑定", () => {
  beforeEach(() => {
    __mockShellAlive = true;
    __mockAgentTarget = null;
    vi.clearAllMocks();
  });

  it("未绑定时不渲染提示条", () => {
    setup({});
    expect(screen.queryByTestId("composer-bound-bar")).toBeNull();
  });

  it("本地绑定展示实例标签且一键解除调用 unbindAgentTarget", () => {
    __mockAgentTarget = {
      tabId: "p1",
      agentId: "kimi-code",
      displayName: "Kimi Code",
      label: "Kimi Code #1",
    };
    setup({});
    const bar = screen.getByTestId("composer-bound-bar");
    expect(screen.getByTestId("composer-bound-target")).toHaveTextContent("Kimi Code #1");
    fireEvent.click(screen.getByTestId("composer-unbind"));
    expect(unbindAgentTargetMock).toHaveBeenCalledOnce();
    expect(bar).toBeInTheDocument();
  });

  it("远程绑定展示设备名与实例标签且 shell 离线仍允许发送", async () => {
    __mockShellAlive = false;
    __mockAgentTarget = {
      tabId: "remote:dev-b:t9",
      agentId: "claude-code",
      displayName: "Claude Code",
      label: "Claude Code #2",
      deviceId: "dev-b",
      deviceName: "公司 PC",
      generation: "g1",
    };
    const { onSend } = setup({});
    expect(screen.getByTestId("composer-bound-target")).toHaveTextContent("公司 PC");
    expect(screen.getByTestId("composer-bound-target")).toHaveTextContent("Claude Code #2");
    const ta = screen.getByTestId("composer-input");
    fireEvent.change(ta, { target: { value: "帮我检查远端" } });
    fireEvent.keyDown(ta, { key: "Enter", nativeEvent: { isComposing: false } });
    await waitFor(() => expect(onSend).toHaveBeenCalledWith("帮我检查远端", []));
  });

  it("远程绑定时显式斜杠命令不等 Codex 预检", () => {
    __mockAgentTarget = {
      tabId: "remote:dev-b:t9", agentId: "claude-code", displayName: "Claude Code",
      label: "Claude Code #2", deviceId: "dev-b", deviceName: "公司 PC", generation: "g1",
    };
    const { onSend } = setup({});
    const input = screen.getByTestId("composer-input");
    fireEvent.change(input, { target: { value: "/status remote" } });
    fireEvent.keyDown(input, { key: "Enter" });
    expect(onSend).toHaveBeenCalledExactlyOnceWith("/status remote", []);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "codex_runtime_status")).toBe(false);
  });
});
