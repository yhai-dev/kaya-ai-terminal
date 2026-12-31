// IM channel Settings 面板测试(2026-08-21 Task 8)。
// 覆盖:开关联动 setter、allowlist 解析(空白行过滤)、start 按钮 invoke
// 形状(snake_case + LLM 字段映射)、secret 不落 localStorage(也不进
// store —— 只经 secret_set 进 keychain)。
//
// 2026-08-22 Task 11 追加:飞书扫码即连弹窗流(start → QR → 轮询
// pending→done 自动回填 appId/allowlist;error 文案)。qrcode 在 jsdom
// 无 canvas,整体 mock 掉。
//
// 2026-10-13 下钻重构(阶段 2 Task 2):radio 消亡,改为「列表行 → 详情页」。
// 字段级 testid 不变但只在对应详情页可见,用例先点 settings-channel-item-*
// 进详情;wecom 行单向门 —— 仅 channelKind === "wecom" 的存量用户可进详情。
import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { render, screen, fireEvent, waitFor, act } from "@testing-library/react";
import { SettingsChannel } from "../SettingsChannel";
import { useStore } from "../../lib/store";
import { useAuth, type EntitlementSnapshot } from "../../lib/auth";
import { invokeMock, setTestLocale } from "../../test/setup";
import { SettingsNavigationHarness } from "../../test/SettingsNavigationHarness";
import { getDraftLeave, resolveDraftLeave } from "../../lib/navigationDrafts";

afterEach(() => resolveDraftLeave("continue"));

// 2026-08-25 门禁(2026-11-09 由付费门收敛为登录门):SettingsChannel 的
// 启动按钮只看登录态(snapshot 非 null),用例默认给已登录快照(仿
// ChatAuthGate.test.tsx 的 makeSnapshot),单个用例再按需覆写为过期/
// 未登录态。
function makeSnapshot(
  overrides: Partial<EntitlementSnapshot> = {},
): EntitlementSnapshot {
  return {
    user_id: "usr_test",
    provider: "wechat",
    nickname: "test",
    email: null,
    plan: "trial",
    status: "active",
    has_access: true,
    trial_started_at: "2026-07-29T00:00:00Z",
    // 默认已登录(trial active)。组件只按 snapshot 存在性判登录门,
    // 不看 hasPaidAccess;未登录 / 内置非付费场景由专门用例覆盖。
    trial_expires_at: new Date(Date.now() + 86400000 * 5).toISOString(),
    subscription_expires_at: null,
    verified_at: "2026-07-29T12:00:00Z",
    ...overrides,
  };
}

vi.mock("qrcode", () => ({
  default: {
    toDataURL: vi.fn(async () => "data:image/png;base64,FAKEQR"),
  },
}));

// I-2(fix round-2)恢复路径断言用:mock 掉真实 toast 实现
vi.mock("../../lib/toast", () => ({ showToast: vi.fn() }));
import { showToast } from "../../lib/toast";

// final-review fix:startChannelFromStore 返回 false(配置不齐)路径的
// 回归用例需要可控返回值。部分 mock channelClient —— 其余导出保持真实
// 实现(既有用例走 invokeMock),仅 startChannelFromStore 可被覆写;
// beforeEach 里恢复为委托真实实现,防用例间泄漏。真实实现经 vi.hoisted
// 容器带出(vi.mock 工厂被提升,直接赋值外层变量会撞 TDZ)。
const channelClientReal = vi.hoisted(() => ({
  startChannelFromStore: null as null | (() => Promise<boolean>),
}));
vi.mock("../../lib/channelClient", async (importOriginal) => {
  const actual =
    await importOriginal<typeof import("../../lib/channelClient")>();
  channelClientReal.startChannelFromStore = actual.startChannelFromStore;
  return { ...actual, startChannelFromStore: vi.fn() };
});
import { startChannelFromStore } from "../../lib/channelClient";
const startFromStoreMock = vi.mocked(startChannelFromStore);

type Queries = ReturnType<typeof render>;

/** 2026-10-13 下钻化:字段只在对应详情页可见 —— 先点列表行进详情。 */
function enterChannelDetail(
  getByTestId: Queries["getByTestId"],
  kind: "feishu" | "slack",
): void {
  fireEvent.click(getByTestId(`settings-channel-item-${kind}`));
}

beforeEach(() => {
  localStorage.clear();
  useStore.setState({
    channelEnabled: false,
    channelKind: "feishu",
    channelAppId: "",
    channelBotId: "",
    channelAllowlist: [],
    // coding 模式快照下发后进入 start args,用例间必须复位防泄漏
    codingMode: false,
    // B2(2026-08-26):镜像开关状态可见性 hint 用例会置 true,复位防泄漏
    channelMirrorEnabled: false,
    // 2026-09-01:状态行改读 store.channelStatus 全局缓存(面板 5s 轮询
    // 经 refreshChannelStatusOnce 写入),用例间必须复位防泄漏 ——
    // 「status null 不显示 hint」等用例依赖 null 初值。
    channelStatus: null,
  });
  // 2026-08-25 付费门:启动按钮在非付费态下 disabled,既有用例(直接点
  // start)默认需要付费有效快照,防假失败(同 AppMenu.test.tsx Task 6)。
  useAuth.setState({ snapshot: makeSnapshot() });
  vi.clearAllMocks();
  // 默认 resolve undefined(channel_status 挂载查询);invokeMock 对
  // channel_start / secret_set 的成功路径不需要返回值。
  invokeMock.mockResolvedValue(undefined);
  // startChannelFromStore 默认委托真实实现(既有 start 用例依赖真实装配)
  startFromStoreMock.mockImplementation(
    channelClientReal.startChannelFromStore!,
  );
});

describe("SettingsChannel", () => {
  // ── 2026-10-13 下钻导航 ──────────────────────────────────────────────

  it.each(["feishu", "slack"] as const)("%s 准入名单说明自动记忆与聊天镜像独立", async (kind) => {
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, kind);
    expect(getByTestId("settings-channel-mirror")).not.toBeChecked();
    expect(await screen.findByText(/关闭聊天镜像.*共享记忆/)).toBeTruthy();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "codex_shared_memory")).toBe(false);
  });

  it("下钻导航:列表 → 飞书详情 → 返回", async () => {
    const { getByTestId, queryByTestId } = render(<SettingsChannel />);
    // 列表页三行可见
    expect(getByTestId("settings-channel-item-feishu")).toBeTruthy();
    expect(getByTestId("settings-channel-item-slack")).toBeTruthy();
    expect(getByTestId("settings-channel-item-wecom")).toBeTruthy();
    // 进飞书详情:App ID 输入可见
    fireEvent.click(getByTestId("settings-channel-item-feishu"));
    expect(getByTestId("settings-channel-app-id")).toBeTruthy();
    expect(queryByTestId("settings-channel-item-feishu")).toBeNull();
    // 返回 → 回列表
    fireEvent.click(getByTestId("settings-detail-back"));
    await waitFor(() => expect(queryByTestId("settings-channel-app-id")).toBeNull());
    expect(getByTestId("settings-channel-item-feishu")).toBeTruthy();
  });

  it("列表行状态文案:未配置 / 已配置未运行 / 运行中(feishu);slack 非 running 一律未运行", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_status") {
        return { running: false, kind: null, last_error: null };
      }
      return undefined;
    });
    const first = render(<SettingsChannel />);
    // 吸掉挂载期异步状态刷新(refreshChannelStatusOnce 写 store)
    await act(async () => {
      await Promise.resolve();
    });
    // 未配置(无 App ID、未运行)
    expect(
      first.getByTestId("settings-channel-item-feishu").textContent,
    ).toContain("未配置");
    expect(
      first.getByTestId("settings-channel-item-slack").textContent,
    ).toContain("未运行");
    first.unmount();

    // 已配置但未运行
    useStore.setState({ channelAppId: "cli_a1" });
    const second = render(<SettingsChannel />);
    await act(async () => {
      await Promise.resolve();
    });
    expect(
      second.getByTestId("settings-channel-item-feishu").textContent,
    ).toContain("未运行");
    second.unmount();

    // 运行中(全局 status 按行 kind 匹配;slack 行不因 feishu 运行而变)
    useStore.setState({ channelAppId: "" });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_status") {
        return { running: true, kind: "feishu", last_error: null };
      }
      return undefined;
    });
    const third = render(<SettingsChannel />);
    await waitFor(() => {
      expect(
        third.getByTestId("settings-channel-item-feishu").textContent,
      ).toContain("运行中");
    });
    expect(
      third.getByTestId("settings-channel-item-slack").textContent,
    ).toContain("未运行");
  });

  it("「启用」checkbox:勾选 = channelKind + channelEnabled 双写;取消只清 enabled", () => {
    // store 停在 slack:飞书详情的 checkbox 因此未勾选( checked 看
    // channelEnabled && channelKind === kind)
    useStore.setState({ channelKind: "slack", channelEnabled: false });
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    const toggle = getByTestId("settings-channel-enabled") as HTMLInputElement;
    expect(toggle.checked).toBe(false);
    fireEvent.click(toggle);
    expect(useStore.getState().channelKind).toBe("feishu");
    expect(useStore.getState().channelEnabled).toBe(true);
    fireEvent.click(toggle);
    expect(useStore.getState().channelEnabled).toBe(false);
    // 取消只清 enabled,不动 kind
    expect(useStore.getState().channelKind).toBe("feishu");
  });

  it("wecom 列表行:非存量用户 disabled 不可进详情(2026-08-23 起暂未开放,单向门挡新选择)", () => {
    const { getByTestId, queryByTestId } = render(<SettingsChannel />);
    const wecom = getByTestId("settings-channel-item-wecom");
    expect(wecom.className).toContain("settings-item-row--disabled");
    expect(wecom.textContent).toContain("即将支持");
    // disabled 行无 button 语义,点击不进详情(jsdom fireEvent 直派
    // 合成事件,但 disabled 行根本不挂 onClick)
    expect(wecom.getAttribute("role")).toBeNull();
    fireEvent.click(wecom);
    expect(queryByTestId("settings-channel-bot-id")).toBeNull();
    expect(getByTestId("settings-channel-item-feishu")).toBeTruthy();
  });

  it("wecom 存量用户(channelKind === wecom):行可点进详情,副行显示状态,start 用 channelBotId 作 app_id", async () => {
    // 单向门不挡存量用户:channelKind 持久化停在 wecom 时,行可点、
    // 详情页可见 BotID 表单,启动按 wecom 语义装配(botId 身份值)。
    useStore.setState({
      channelKind: "wecom",
      channelBotId: "bot_9",
      channelAllowlist: ["u1"],
      llm: {
        ...useStore.getState().llm,
        provider: "openai-compatible",
        apiKey: "sk-custom",
        reasoningModel: "",
      },
    });
    const { getByTestId, queryByTestId } = render(<SettingsChannel />);
    const wecom = getByTestId("settings-channel-item-wecom");
    expect(wecom.className).not.toContain("settings-item-row--disabled");
    expect(wecom.getAttribute("role")).toBe("button");
    // 存量用户副行是状态(已配置未运行),不是「暂未开放」后缀
    expect(wecom.textContent).toContain("未运行");
    expect(wecom.textContent).not.toContain("即将支持");

    fireEvent.click(wecom);
    // 详情页:BotID 输入可见,飞书 App ID / slack 表单不渲染
    expect(getByTestId("settings-channel-bot-id")).toBeTruthy();
    expect(queryByTestId("settings-channel-app-id")).toBeNull();
    expect(queryByTestId("settings-channel-slack-bot-token")).toBeNull();

    fireEvent.click(getByTestId("settings-channel-start"));
    await waitFor(() => {
      expect(
        invokeMock.mock.calls.some((c) => c[0] === "channel_start"),
      ).toBe(true);
    });
    const payload = invokeMock.mock.calls.find(
      (c) => c[0] === "channel_start",
    )![1] as { args: Record<string, unknown> };
    expect(payload.args.kind).toBe("wecom");
    expect(payload.args.app_id).toBe("bot_9");
    expect(payload.args.api_key).toBe("sk-custom");
    // 空 reasoningModel 归一化为 null(Rust Option<String>)
    expect(payload.args.reasoning_model).toBeNull();
  });

  it("飞书详情页点启动会先钉住 channelKind 再装配", async () => {
    // 渠道 Kind 停在 slack:在飞书详情点启动必须先翻回 feishu,否则
    // startChannelFromStore 装配出 slack 的 args。
    useStore.setState({
      channelKind: "slack",
      channelAppId: "cli_a1",
      channelAllowlist: ["ou_x"],
    });
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    fireEvent.click(getByTestId("settings-channel-start"));
    await waitFor(() => {
      expect(
        invokeMock.mock.calls.some((c) => c[0] === "channel_start"),
      ).toBe(true);
    });
    expect(useStore.getState().channelKind).toBe("feishu");
    const payload = invokeMock.mock.calls.find(
      (c) => c[0] === "channel_start",
    )![1] as { args: Record<string, unknown> };
    expect(payload.args.kind).toBe("feishu");
    expect(payload.args.app_id).toBe("cli_a1");
  });

  it("key={kind} remount:secret 保存标记不跨详情页复用", async () => {
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    const secret = getByTestId("settings-channel-secret") as HTMLInputElement;
    fireEvent.change(secret, { target: { value: "s1" } });
    fireEvent.blur(secret);
    await waitFor(() => {
      expect(secret.placeholder).toContain("已保存");
    });
    // 返回再进同一详情:remount 后 dirty 标记重置
    fireEvent.click(getByTestId("settings-detail-back"));
    await screen.findByTestId("settings-channel-item-feishu");
    enterChannelDetail(getByTestId, "feishu");
    const secret2 = getByTestId("settings-channel-secret") as HTMLInputElement;
    expect(secret2.placeholder).toBe("");
    expect(secret2.value).toBe("");
  });

  it("allowlist textarea 每行一个 id,trim 后过滤空白行写回 store", () => {
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    fireEvent.change(getByTestId("settings-channel-allowlist"), {
      target: { value: "ou_Alice\n\n  ou_Bob  \n   \nu_Carol" },
    });
    expect(useStore.getState().channelAllowlist).toEqual([
      "ou_Alice",
      "ou_Bob",
      "u_Carol",
    ]);
  });

  it("键入换行不被回声 effect 吃掉;外部写入仍同步回 textarea", () => {
    // 2026-08-23 review 回归锁:onAllowlistChange 每次击键把解析结果写回
    // store,旧的回声 effect 无条件 join("\n") 回写文本态,尾部换行在
    // 解析时被滤掉 → 用户按 Enter 换行立即被吃掉。修复后仅当 store 值
    // 与本地文本解析结果不一致(变更来自外部)时才回写。
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    const textarea = getByTestId(
      "settings-channel-allowlist",
    ) as HTMLTextAreaElement;

    // 输入第一行 + Enter(尾部换行尚未产生新 id):换行必须留在文本态。
    fireEvent.change(textarea, { target: { value: "ou_Alice\n" } });
    expect(useStore.getState().channelAllowlist).toEqual(["ou_Alice"]);
    expect(textarea.value).toBe("ou_Alice\n");

    // 继续输入第二行:中间空行同样不被规范化掉。
    fireEvent.change(textarea, { target: { value: "ou_Alice\n\nou_B" } });
    expect(useStore.getState().channelAllowlist).toEqual(["ou_Alice", "ou_B"]);
    expect(textarea.value).toBe("ou_Alice\n\nou_B");

    // 外部写入(扫码回填路径):store 与文本解析结果不一致 → 回写。
    act(() => {
      useStore.getState().setChannelAllowlist(["ou_creator"]);
    });
    expect(textarea.value).toBe("ou_creator");
  });

  it("start 按钮按 snake_case 组装 args;内置 provider 时 api_key 传空串", async () => {
    useStore.setState({
      channelKind: "feishu",
      channelAppId: "cli_a1",
      channelAllowlist: ["ou_x"],
      // coding 模式总闸快照(2026-08-22 镜像对齐):开 → coding_mode: true 透传
      codingMode: true,
      llm: {
        ...useStore.getState().llm,
        provider: "yunhou",
        model: "deepseek-v4-flash",
        reasoningModel: "deepseek-v4-flash",
        thinking: true,
        apiKey: "sk-stale-byok-key",
        baseUrl: "https://api.deepseek.com/v1",
      },
    });
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    fireEvent.click(getByTestId("settings-channel-start"));
    await waitFor(() => {
      expect(
        invokeMock.mock.calls.some((c) => c[0] === "channel_start"),
      ).toBe(true);
    });
    expect(invokeMock).toHaveBeenCalledWith("channel_start", {
      args: {
        kind: "feishu",
        app_id: "cli_a1",
        allowlist: ["ou_x"],
        model: "deepseek-v4-flash",
        reasoning_model: "deepseek-v4-flash",
        thinking_enabled: true,
        api_key: "",
        base_url: "https://api.deepseek.com/v1",
        locale: "zh-CN",
        // coding 模式总闸快照(2026-08-22 镜像对齐):store.codingMode 透传
        coding_mode: true,
        // v38(2026-08-22 镜像开关): 默认 false 随 start 下发
        mirror_enabled: false,
      },
    });
  });

  // ── 2026-09-20:Slack 渠道(Task 6)──────────────────────────────────────

  it("slack 详情页显示 bot token 与 app token 两个 secret 输入,无 appId/BotID 输入", () => {
    const { getByTestId, queryByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "slack");
    expect(getByTestId("settings-channel-slack-bot-token")).toBeTruthy();
    expect(getByTestId("settings-channel-slack-app-token")).toBeTruthy();
    expect(queryByTestId("settings-channel-app-id")).toBeNull();
    expect(queryByTestId("settings-channel-bot-id")).toBeNull();
    // feishu/wecom 共用的单 secret 输入在 slack 下不渲染
    expect(queryByTestId("settings-channel-secret")).toBeNull();
  });

  it("slack 两个 token 失焦分别写 channel_slack_bot_token / channel_slack_app_token", async () => {
    useStore.setState({ channelKind: "slack" });
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "slack");
    const bot = getByTestId("settings-channel-slack-bot-token");
    fireEvent.change(bot, { target: { value: "xoxb-fake" } });
    fireEvent.blur(bot);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("secret_set", {
        key: "channel_slack_bot_token",
        value: "xoxb-fake",
      });
      // 成功后清空输入(截屏卫生),等清空落定再断言(异步未落定即读反模式)
      expect((bot as HTMLInputElement).value).toBe("");
    });
    const app = getByTestId("settings-channel-slack-app-token");
    fireEvent.change(app, { target: { value: "xapp-fake" } });
    fireEvent.blur(app);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("secret_set", {
        key: "channel_slack_app_token",
        value: "xapp-fake",
      });
      expect((app as HTMLInputElement).value).toBe("");
    });
  });

  it("slack 平台 start:无身份 ID 输入,app_id 传空串,仅需 allowlist 非空", async () => {
    useStore.setState({
      channelKind: "slack",
      channelAppId: "",
      channelBotId: "",
      channelAllowlist: ["U123"],
    });
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "slack");
    // 无身份 ID 也不禁用启动(付费快照默认 active)
    expect(getByTestId("settings-channel-start")).toBeEnabled();
    fireEvent.click(getByTestId("settings-channel-start"));
    await waitFor(() => {
      expect(
        invokeMock.mock.calls.some((c) => c[0] === "channel_start"),
      ).toBe(true);
    });
    const payload = invokeMock.mock.calls.find(
      (c) => c[0] === "channel_start",
    )![1] as { args: Record<string, unknown> };
    expect(payload.args.kind).toBe("slack");
    expect(payload.args.app_id).toBe("");
    expect(payload.args.allowlist).toEqual(["U123"]);
  });

  it("secret 失焦走 secret_set 进 keychain,且明文不落 localStorage、不进 store", async () => {
    const spy = vi.spyOn(localStorage.__proto__, "setItem");
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    const secret = getByTestId("settings-channel-secret");
    fireEvent.change(secret, {
      target: { value: "super-secret-value-xyz" },
    });
    fireEvent.blur(secret);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("secret_set", {
        key: "channel_feishu_app_secret",
        value: "super-secret-value-xyz",
      });
      // 2026-09-11:清空输入发生在 `secret_set` await 返回之后。此前只等
      // invoke 被调用就同步读 input.value —— 慢 runner(CI ubuntu)上
      // invoke 已记录、清空尚未落定即断言,偶发假失败(异步未落定即读)。
      expect((secret as HTMLInputElement).value).toBe("");
    });
    // 成功后清空输入(截屏卫生)
    expect((secret as HTMLInputElement).value).toBe("");
    // store 里没有任何字段承载 secret
    const st = useStore.getState() as unknown as Record<string, unknown>;
    for (const [k, v] of Object.entries(st)) {
      if (typeof v === "string") {
        expect(`${k}=${v}`).not.toContain("super-secret-value-xyz");
      }
    }
    // localStorage 的所有写入都不含明文(persist 写的是 partialize 白名单)
    for (const call of spy.mock.calls) {
      expect(String(call[0]) + String(call[1])).not.toContain(
        "super-secret-value-xyz",
      );
    }
    spy.mockRestore();
  });

  it("挂载时拉取 channel_status 并在详情页渲染运行状态行", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_status") {
        return { running: true, kind: "feishu", last_error: null };
      }
      return undefined;
    });
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    await waitFor(() => {
      expect(getByTestId("settings-channel-status").textContent).toContain(
        "运行中",
      );
    });
  });

  // 2026-08-26:running 时不再掩藏 last_error —— B4 把 WS 重连错误实时
  // 写进槽,「显示运行中、实际入站全死」必须在状态行可见。
  it("运行中但 last_error 有值 → 状态行并列显示最近连接错误", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_status") {
        return {
          running: true,
          kind: "feishu",
          last_error: "feishu ws 连接超时(10s)",
          mirror_target: true,
        };
      }
      return undefined;
    });
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    await waitFor(() => {
      const text = getByTestId("settings-channel-status").textContent ?? "";
      expect(text).toContain("运行中");
      expect(text).toContain("feishu ws 连接超时(10s)");
    });
  });

  it("面板挂载后每 5s 轮询一次 channel_status(last_error 实时性)", async () => {
    vi.useFakeTimers();
    try {
      render(<SettingsChannel />);
      await act(async () => {
        await Promise.resolve();
      });
      const before = invokeMock.mock.calls.filter(
        (c) => c[0] === "channel_status",
      ).length;
      expect(before).toBeGreaterThanOrEqual(1);
      await act(async () => {
        vi.advanceTimersByTime(5000);
        await Promise.resolve();
      });
      const after = invokeMock.mock.calls.filter(
        (c) => c[0] === "channel_status",
      ).length;
      expect(after).toBeGreaterThan(before);
    } finally {
      vi.useRealTimers();
    }
  });

  // ── 2026-08-24:镜像开关与顶栏「同步到飞书」强一致 ────────────────────
  // Rust channel_set_mirror 未运行也 Ok(仅写共享标志);顶栏(App.tsx)
  // 无条件调用,Settings 曾因 statusRunning 门控在状态陈旧(不轮询)时
  // 跳过下发 —— 运行中渠道与 store 偏好漂移。对齐为无条件调用。
  // 2026-09-06:invoke 失败回滚 store(store 先写后同步,失败曾致开关与
  // Rust 共享标志漂移并持续到下次 channel_start)。

  it("镜像开关:状态显示未运行也无条件调 channel_set_mirror(与顶栏同一语义),store 即时更新", async () => {
    // channel_status 应答未运行(默认 mockResolvedValue(undefined) →
    // status 保持 null,等同 statusRunning=false 的陈旧路径)。
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    const checkbox = getByTestId("settings-channel-mirror") as HTMLInputElement;
    expect(checkbox.checked).toBe(false);
    fireEvent.click(checkbox);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("channel_set_mirror", {
        args: { enabled: true },
      });
    });
    expect(useStore.getState().channelMirrorEnabled).toBe(true);
    expect(checkbox.checked).toBe(true);
  });

  it("镜像开关 invoke 失败 → 回滚 store + error toast(2026-09-06)", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_set_mirror") throw new Error("ipc broken");
      return undefined;
    });
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    const checkbox = getByTestId("settings-channel-mirror") as HTMLInputElement;
    expect(checkbox.checked).toBe(false);
    fireEvent.click(checkbox);
    await waitFor(() => {
      expect(showToast).toHaveBeenCalledWith("error", expect.any(String));
    });
    // 回滚:store 与复选框都回到 false
    expect(useStore.getState().channelMirrorEnabled).toBe(false);
    expect(checkbox.checked).toBe(false);
  });

  // 2026-09-20:镜像文案按所选平台联动(此前硬编码「飞书」,选 Slack
  // 时仍显示同步到飞书)。镜像能力本身渠道无关(channel_tauri.rs
  // build_mirror_sink 走 ChannelTransport trait),纯文案修正。
  // 2026-10-13 下钻化:平台名按详情页 prop kind 计算,不再读
  // store.channelKind —— 用例改为「进哪个详情页显示哪个平台」。
  it("镜像开关文案按详情页平台联动:slack 详情显示 Slack,feishu 详情显示飞书", async () => {
    setTestLocale("zh-CN");
    const { getByTestId, getByText, queryByText } = render(
      <SettingsChannel />,
    );
    enterChannelDetail(getByTestId, "slack");
    expect(getByText("镜像桌面聊天到Slack")).toBeTruthy();
    expect(
      getByText((t) => t.includes("实时同步到Slack(内容经Slack服务器传输)")),
    ).toBeTruthy();
    expect(queryByText("镜像桌面聊天到飞书")).toBeNull();

    fireEvent.click(getByTestId("settings-detail-back"));
    await waitFor(() => expect(getByTestId("settings-channel-item-feishu")).toBeVisible());
    enterChannelDetail(getByTestId, "feishu");
    expect(getByText("镜像桌面聊天到飞书")).toBeTruthy();
    expect(queryByText("镜像桌面聊天到Slack")).toBeNull();
  });

  it("镜像开关失败回滚不覆盖用户的再次扳动(在途期间用户又点开 → 不回滚)", async () => {
    let rejectSet: ((e: Error) => void) | null = null;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_set_mirror") {
        await new Promise<void>((_res, rej) => {
          rejectSet = rej;
        });
      }
      return undefined;
    });
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    const checkbox = getByTestId("settings-channel-mirror") as HTMLInputElement;
    fireEvent.click(checkbox); // true,invoke 挂起
    expect(useStore.getState().channelMirrorEnabled).toBe(true);
    // 在途期间用户再次扳动(直接写 store 等价于另一入口的操作)
    act(() => {
      useStore.getState().setChannelMirrorEnabled(false);
    });
    rejectSet!(new Error("ipc broken"));
    await waitFor(() => {
      expect(showToast).toHaveBeenCalledWith("error", expect.any(String));
    });
    // 用户后来的操作为准,不被旧失败回滚覆盖
    expect(useStore.getState().channelMirrorEnabled).toBe(false);
  });

  // ── B2(2026-08-26):镜像开关的状态可见性 hint ─────────────────────────
  // 开关只写 store + 共享标志,渠道未运行 / 绑定未建立时开关形同虚设且
  // 无任何提示(全新装机 sessions.json 不存在即后者)。三种状态组合:
  // 未运行警告 / 未绑定引导 / status null(未查询)不显示。

  it("镜像开 + status 未运行 → 显示「渠道未连接」警告,不显示绑定引导", async () => {
    useStore.setState({ channelMirrorEnabled: true });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_status") {
        return { running: false, kind: null, last_error: null, mirror_target: false };
      }
      return undefined;
    });
    const { getByTestId, queryByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    const hint = await screen.findByTestId("settings-channel-mirror-not-running");
    expect(hint.textContent).toContain("渠道未连接");
    expect(queryByTestId("settings-channel-mirror-no-target")).toBeNull();
  });

  it("镜像开 + 运行中但 mirror_target=false → 显示绑定引导,不显示未连接警告", async () => {
    useStore.setState({ channelMirrorEnabled: true });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_status") {
        return { running: true, kind: "feishu", last_error: null, mirror_target: false };
      }
      return undefined;
    });
    const { getByTestId, queryByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    const hint = await screen.findByTestId("settings-channel-mirror-no-target");
    expect(hint.textContent).toContain("建立镜像绑定");
    expect(queryByTestId("settings-channel-mirror-not-running")).toBeNull();
  });

  it("镜像开 + 运行中且 mirror_target=true → 两条 hint 都不显示", async () => {
    useStore.setState({ channelMirrorEnabled: true });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_status") {
        return { running: true, kind: "feishu", last_error: null, mirror_target: true };
      }
      return undefined;
    });
    const { getByTestId, queryByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    await waitFor(() => {
      expect(getByTestId("settings-channel-status").textContent).toContain(
        "运行中",
      );
    });
    expect(queryByTestId("settings-channel-mirror-not-running")).toBeNull();
    expect(queryByTestId("settings-channel-mirror-no-target")).toBeNull();
  });

  it("镜像开 + status 未查询(null) → 两条 hint 都不显示", async () => {
    useStore.setState({ channelMirrorEnabled: true });
    invokeMock.mockImplementation(async () => undefined);
    const { getByTestId, queryByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    await act(async () => {
      await Promise.resolve();
    });
    expect(queryByTestId("settings-channel-mirror-not-running")).toBeNull();
    expect(queryByTestId("settings-channel-mirror-no-target")).toBeNull();
  });

  // ── 2026-08-22 Task 11:飞书扫码即连 ──────────────────────────────────

  it("扫码流:start → 弹窗二维码 → status pending→done 自动回填 appId/allowlist;secret 不落 localStorage", async () => {
    const spy = vi.spyOn(localStorage.__proto__, "setItem");
    let statusCalls = 0;
    let started = false;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_provision_feishu_start") {
        started = true;
        return { verification_url: "https://open.feishu.cn/page/cli?user_code=X" };
      }
      if (cmd === "channel_provision_feishu_status") {
        // fix round-2 I-2 后面板 mount 也补查一次 status:此时扫码尚未
        // 发起,应答 idle(与真实 Rust 侧初值一致),不消耗下方两阶段序列。
        if (!started) return { state: "idle" };
        statusCalls += 1;
        if (statusCalls <= 1) return { state: "pending" };
        return { state: "done", app_id: "cli_auto", open_id: "ou_creator" };
      }
      return undefined;
    });

    const { getByTestId, queryByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    fireEvent.click(getByTestId("settings-channel-provision-button"));

    // 弹窗出现且渲染二维码(mock 的 data URL)
    await waitFor(() => {
      expect(getByTestId("settings-channel-provision-modal")).toBeTruthy();
    });
    await waitFor(() => {
      const img = getByTestId(
        "settings-channel-provision-qrcode",
      ) as HTMLImageElement;
      expect(img.src).toBe("data:image/png;base64,FAKEQR");
    });

    // 轮询:第一次 pending(弹窗仍在),第二次 done → 自动回填 + 关窗。
    // 弹窗挂载即轮询一次,之后每 2s 一次 —— 第二次在 ~2s 后到达。
    await waitFor(
      () => {
        expect(useStore.getState().channelAppId).toBe("cli_auto");
      },
      { timeout: 6000 },
    );
    await waitFor(() => {
      expect(useStore.getState().channelAllowlist).toEqual(["ou_creator"]);
    });
    expect(queryByTestId("settings-channel-provision-modal")).toBeNull();

    // secret 不落 localStorage:整个流程没有任何 keychain 明文回写,
    // persist 快照里也不存在 app_secret 形态的字段
    for (const call of spy.mock.calls) {
      expect(String(call[1])).not.toContain("secret");
    }
    spy.mockRestore();
  });

  it("扫码流 error 态:弹窗内展示错误文案且不自动关窗", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_provision_feishu_start") {
        return { verification_url: "https://open.feishu.cn/page/cli?user_code=X" };
      }
      if (cmd === "channel_provision_feishu_status") {
        return { state: "error", error: "用户拒绝了应用注册" };
      }
      return undefined;
    });

    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    fireEvent.click(getByTestId("settings-channel-provision-button"));
    await waitFor(() => {
      expect(getByTestId("settings-channel-provision-error").textContent).toContain(
        "用户拒绝",
      );
    });
    // 错误是终态但弹窗保留,由用户手动关闭
    expect(getByTestId("settings-channel-provision-modal")).toBeTruthy();
    // store 不被错误路径污染
    expect(useStore.getState().channelAppId).toBe("");
  });

  // ── 2026-08-22 fix round-2 I-2:关窗/重载后的恢复路径 ─────────────────

  it("恢复路径:mount 补查 provision status 为 done 时回填 appId/allowlist 并 toast 提示", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_provision_feishu_status") {
        // 场景:用户在上一窗口发起扫码后提前关窗(或 WebView 重载),
        // 此后才扫码完成 —— secret 已写 Keychain,面板要负责补回填。
        return { state: "done", app_id: "cli_recovered", open_id: "ou_creator" };
      }
      return undefined;
    });

    render(<SettingsChannel />);
    await waitFor(() => {
      expect(useStore.getState().channelAppId).toBe("cli_recovered");
    });
    await waitFor(() => {
      expect(useStore.getState().channelAllowlist).toEqual(["ou_creator"]);
    });
    expect(showToast).toHaveBeenCalledWith(
      "info",
      expect.stringContaining("扫码配置"),
    );
  });

  it("pending 提示:mount 补查发现进行中的会话时列表页显示提示行;error 态不显示", async () => {
    let state = "pending";
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_provision_feishu_status") {
        return state === "pending"
          ? { state: "pending" }
          : { state: "error", error: "二维码已过期" };
      }
      return undefined;
    });

    const first = render(<SettingsChannel />);
    await waitFor(() => {
      expect(
        first.getByTestId("settings-channel-provision-pending-hint"),
      ).toBeTruthy();
    });
    expect(first.queryByTestId("settings-channel-provision-modal")).toBeNull();
    // store 不被 pending 路径触碰
    expect(useStore.getState().channelAppId).toBe("");
    first.unmount();

    // error 是终态且弹窗轮询已消费过文案,恢复路径不动作、不显示提示行
    state = "error";
    const second = render(<SettingsChannel />);
    await act(async () => {
      await Promise.resolve();
    });
    expect(
      second.queryByTestId("settings-channel-provision-pending-hint"),
    ).toBeNull();
  });

  // ── final-review fix:配置不齐(装配返回 false)不得假报成功 ───────────

  it("startChannelFromStore 返回 false 时报错误 toast 而非成功 toast,且不发起 channel_start", async () => {
    // 身份 + allowlist 填齐(start 按钮可点),但 mock 装配返回 false
    // —— 对应 identity 空 / allowlist 空 时 startChannelFromStore 的
    // 静默跳过分支被其他状态触发(如 store 快照与 UI 状态竞态)。
    useStore.setState({
      channelKind: "feishu",
      channelAppId: "cli_a1",
      channelAllowlist: ["ou_x"],
    });
    startFromStoreMock.mockResolvedValue(false);
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    fireEvent.click(getByTestId("settings-channel-start"));
    await waitFor(() => {
      expect(showToast).toHaveBeenCalledWith(
        "error",
        expect.stringContaining("配置不齐"),
      );
    });
    expect(showToast).not.toHaveBeenCalledWith(
      "info",
      expect.any(String),
    );
    // 未走 channel_start 成功路径
    expect(
      invokeMock.mock.calls.some((c) => c[0] === "channel_start"),
    ).toBe(false);
    // 启动未成功 → 不得置 boot 自动拉起门控
    expect(useStore.getState().channelEnabled).toBe(false);
  });

  // ── 2026-08-24:手动启动成功 =  durable 启用 ─────────────────────────
  // 事故复盘:用户手动启动渠道但没勾「启用 IM 渠道」,app 更新重启后
  // boot 自动拉起被 channelEnabled=false 静默门控,渠道整夜未启动、
  // IM 消息无响应。手动启动是显式意图,成功后应同步置 channelEnabled,
  // 与 boot 自动拉起门控(App.tsx)对齐。
  // 2026-09-06 对称修正:手动停止 = 关闭 —— onStop 成功同时清
  // channelEnabled(此前不动 flag,停止后重启 app 又被 boot 静默拉起,
  // 「停止」看起来没生效)。

  it("start 成功后自动置 channelEnabled=true(boot 自动拉起门控),复选框同步勾选", async () => {
    useStore.setState({
      channelKind: "feishu",
      channelAppId: "cli_a1",
      channelAllowlist: ["ou_x"],
    });
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    const toggle = getByTestId("settings-channel-enabled") as HTMLInputElement;
    expect(toggle.checked).toBe(false);
    fireEvent.click(getByTestId("settings-channel-start"));
    await waitFor(() => {
      expect(
        invokeMock.mock.calls.some((c) => c[0] === "channel_start"),
      ).toBe(true);
    });
    expect(useStore.getState().channelEnabled).toBe(true);
    expect(toggle.checked).toBe(true);
  });

  it("start 失败(invoke 抛错)不置 channelEnabled", async () => {
    useStore.setState({
      channelKind: "feishu",
      channelAppId: "cli_a1",
      channelAllowlist: ["ou_x"],
    });
    startFromStoreMock.mockRejectedValue(new Error("keychain missing"));
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    fireEvent.click(getByTestId("settings-channel-start"));
    await waitFor(() => {
      expect(showToast).toHaveBeenCalledWith("error", expect.any(String));
    });
    expect(useStore.getState().channelEnabled).toBe(false);
  });

  it("stop 成功后置 channelEnabled=false(2026-09-06:手动停止=关闭,重启不再自动拉起),复选框同步取消勾选", async () => {
    useStore.setState({
      channelEnabled: true,
      channelKind: "feishu",
      channelAppId: "cli_a1",
      channelAllowlist: ["ou_x"],
    });
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    const toggle = getByTestId("settings-channel-enabled") as HTMLInputElement;
    expect(toggle.checked).toBe(true);
    fireEvent.click(getByTestId("settings-channel-stop"));
    await waitFor(() => {
      expect(
        invokeMock.mock.calls.some((c) => c[0] === "channel_stop"),
      ).toBe(true);
    });
    expect(useStore.getState().channelEnabled).toBe(false);
    expect(toggle.checked).toBe(false);
  });

  it("stop 失败(invoke 抛错)不动 channelEnabled(渠道可能仍在跑,保留「希望在线」语义)", async () => {
    useStore.setState({
      channelEnabled: true,
      channelKind: "feishu",
      channelAppId: "cli_a1",
      channelAllowlist: ["ou_x"],
    });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "channel_stop") throw new Error("ipc broken");
      return undefined;
    });
    const { getByTestId } = render(<SettingsChannel />);
    enterChannelDetail(getByTestId, "feishu");
    fireEvent.click(getByTestId("settings-channel-stop"));
    await waitFor(() => {
      expect(showToast).toHaveBeenCalledWith("error", expect.any(String));
    });
    expect(useStore.getState().channelEnabled).toBe(true);
  });

  // ── 2026-08-25 门禁(2026-11-09 收敛为登录门)──────────────────────────

  // 2026-11-09(BYOK 全功能):订阅过期(expired)不再禁用启动 —— 已登录即可。
  it("已登录但订阅过期:start 按钮可用,无订阅提示", () => {
    useAuth.setState({
      snapshot: makeSnapshot({
        status: "expired",
        trial_expires_at: null,
        subscription_expires_at: new Date(Date.now() - 86400000).toISOString(),
      }),
    });
    useStore.setState({
      channelKind: "feishu",
      channelAppId: "cli_a1",
      channelAllowlist: ["ou_x"],
    });
    render(<SettingsChannel />);
    enterChannelDetail(screen.getByTestId, "feishu");
    expect(screen.getByTestId("settings-channel-start")).toBeEnabled();
    expect(
      screen.queryByTestId("settings-channel-paid-hint"),
    ).not.toBeInTheDocument();
    expect(
      screen.queryByTestId("settings-channel-login-hint"),
    ).not.toBeInTheDocument();
  });

  it("未登录:start 按钮 disabled 且显示登录提示", () => {
    useAuth.setState({ snapshot: null });
    useStore.setState({
      channelKind: "feishu",
      channelAppId: "cli_a1",
      channelAllowlist: ["ou_x"],
    });
    render(<SettingsChannel />);
    enterChannelDetail(screen.getByTestId, "feishu");
    expect(screen.getByTestId("settings-channel-start")).toBeDisabled();
    expect(screen.getByTestId("settings-channel-login-hint")).toBeInTheDocument();
  });

  // 登录/登出翻转必须触发重渲染 —— selector 订阅 snapshot 存在性,
  // 按钮与提示实时自愈。
  it("登出→登录翻转:start 按钮与登录提示实时自愈(重渲染)", () => {
    useAuth.setState({ snapshot: null });
    useStore.setState({
      channelKind: "feishu",
      channelAppId: "cli_a1",
      channelAllowlist: ["ou_x"],
    });
    render(<SettingsChannel />);
    enterChannelDetail(screen.getByTestId, "feishu");
    expect(screen.getByTestId("settings-channel-start")).toBeDisabled();
    expect(screen.getByTestId("settings-channel-login-hint")).toBeInTheDocument();

    act(() => {
      useAuth.setState({ snapshot: makeSnapshot() });
    });
    expect(screen.getByTestId("settings-channel-start")).toBeEnabled();
    expect(
      screen.queryByTestId("settings-channel-login-hint"),
    ).not.toBeInTheDocument();
  });

  // ── 2026-09-06(任务 8):渠道观测(最近入站 + 非准入丢弃计数)─────────────

  const baseStatus = {
    running: true,
    kind: "feishu",
    last_error: null,
    mirror_target: true,
    last_frame_at: null as number | null,
    last_inbound_at: null as number | null,
    dropped_not_allowlisted: 0,
  };

  it("last_inbound_at 为 null → 「最近收到消息:从未」", () => {
    useStore.setState({ channelStatus: { ...baseStatus } });
    render(<SettingsChannel />);
    enterChannelDetail(screen.getByTestId, "feishu");
    expect(screen.getByTestId("settings-channel-last-inbound").textContent).toBe(
      "最近收到消息:从未",
    );
  });

  it("last_inbound_at 5 分钟前 → 「5 分钟前」", () => {
    useStore.setState({
      channelStatus: {
        ...baseStatus,
        last_inbound_at: Math.floor(Date.now() / 1000) - 300,
      },
    });
    render(<SettingsChannel />);
    enterChannelDetail(screen.getByTestId, "feishu");
    expect(screen.getByTestId("settings-channel-last-inbound").textContent).toBe(
      "最近收到消息:5 分钟前",
    );
  });

  it("status 为 null(未查询/查询失败)→ 观测行不显示", () => {
    useStore.setState({ channelStatus: null });
    render(<SettingsChannel />);
    enterChannelDetail(screen.getByTestId, "feishu");
    expect(screen.queryByTestId("settings-channel-last-inbound")).toBeNull();
    expect(screen.queryByTestId("settings-channel-dropped")).toBeNull();
  });

  it("dropped_not_allowlisted > 0 → 显示丢弃计数与白名单引导;= 0 不显示", () => {
    useStore.setState({
      channelStatus: { ...baseStatus, dropped_not_allowlisted: 7 },
    });
    const first = render(<SettingsChannel />);
    enterChannelDetail(first.getByTestId, "feishu");
    const dropped = screen.getByTestId("settings-channel-dropped");
    expect(dropped.textContent).toContain("7");
    expect(dropped.textContent).toContain("白名单");
    first.unmount();

    useStore.setState({
      channelStatus: { ...baseStatus, dropped_not_allowlisted: 0 },
    });
    const second = render(<SettingsChannel />);
    enterChannelDetail(second.getByTestId, "feishu");
    expect(screen.queryByTestId("settings-channel-dropped")).toBeNull();
  });

  it("EN locale:观测行英文渲染", () => {
    setTestLocale("en");
    useStore.setState({
      channelStatus: { ...baseStatus, dropped_not_allowlisted: 2 },
    });
    render(<SettingsChannel />);
    enterChannelDetail(screen.getByTestId, "feishu");
    expect(screen.getByTestId("settings-channel-last-inbound").textContent).toBe(
      "Last inbound message: never",
    );
    expect(screen.getByTestId("settings-channel-dropped").textContent).toContain(
      "Dropped 2 message(s)",
    );
  });
});

describe("IM 凭据离开保护", () => {
  it("失焦保存失败后保留输入，继续编辑或重试保存都不启动渠道", async () => {
    let rejectSecret = true;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "secret_set" && rejectSecret) throw new Error("keychain locked");
      return undefined;
    });
    render(<SettingsNavigationHarness><SettingsChannel /></SettingsNavigationHarness>);
    enterChannelDetail(screen.getByTestId, "feishu");
    const input = screen.getByTestId("settings-channel-secret");
    fireEvent.change(input, { target: { value: "synthetic-secret" } });
    await act(async () => fireEvent.blur(input));
    fireEvent.click(screen.getByRole("button", { name: "Leave editor" }));
    expect(getDraftLeave()?.canSave).toBe(true);
    await act(async () => resolveDraftLeave("save"));
    expect(screen.queryByText("Destination reached")).toBeNull();
    expect(input).toHaveValue("synthetic-secret");
    fireEvent.click(screen.getByTestId("settings-detail-back"));
    expect(getDraftLeave()).not.toBeNull();
    await act(async () => resolveDraftLeave("continue"));
    expect(input).toHaveValue("synthetic-secret");
    rejectSecret = false;
    fireEvent.click(screen.getByRole("button", { name: "Leave editor" }));
    await act(async () => resolveDraftLeave("save"));
    expect(screen.getByText("Destination reached")).toBeInTheDocument();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "channel_start" || cmd === "channel_provision_feishu_start")).toBe(false);
    expect(JSON.stringify(localStorage)).not.toContain("synthetic-secret");
  });

  it("凭据保存在途不能离开，失焦和保存不会重复提交", async () => {
    let resolveSave!: () => void;
    invokeMock.mockImplementation((cmd: string) => cmd === "secret_set"
      ? new Promise<void>((resolve) => { resolveSave = resolve; })
      : Promise.resolve(undefined));
    render(<SettingsNavigationHarness><SettingsChannel /></SettingsNavigationHarness>);
    enterChannelDetail(screen.getByTestId, "feishu");
    const input = screen.getByTestId("settings-channel-secret");
    fireEvent.change(input, { target: { value: "synthetic-secret" } });
    fireEvent.blur(input);
    fireEvent.blur(input);
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Leave editor" })));
    expect(screen.queryByText("Destination reached")).toBeNull();
    expect(getDraftLeave()).toBeNull();
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "secret_set")).toHaveLength(1);
    await act(async () => resolveSave());
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Leave editor" })));
    expect(screen.getByText("Destination reached")).toBeInTheDocument();
  });

  it("Slack 保存后继续覆盖两把待保存凭据，放弃不写 keychain", async () => {
    const first = render(<SettingsNavigationHarness><SettingsChannel /></SettingsNavigationHarness>);
    enterChannelDetail(screen.getByTestId, "slack");
    fireEvent.change(screen.getByTestId("settings-channel-slack-bot-token"), { target: { value: "xoxb-test-only" } });
    fireEvent.change(screen.getByTestId("settings-channel-slack-app-token"), { target: { value: "xapp-test-only" } });
    fireEvent.click(screen.getByRole("button", { name: "Leave editor" }));
    await act(async () => resolveDraftLeave("save"));
    expect(screen.getByText("Destination reached")).toBeInTheDocument();
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "secret_set").map(([, args]) => args)).toEqual([
      { key: "channel_slack_bot_token", value: "xoxb-test-only" },
      { key: "channel_slack_app_token", value: "xapp-test-only" },
    ]);
    first.unmount();
    invokeMock.mockClear();
    render(<SettingsNavigationHarness><SettingsChannel /></SettingsNavigationHarness>);
    enterChannelDetail(screen.getByTestId, "slack");
    fireEvent.change(screen.getByTestId("settings-channel-slack-bot-token"), { target: { value: "discard-test" } });
    fireEvent.click(screen.getByTestId("settings-detail-back"));
    await act(async () => resolveDraftLeave("discard"));
    expect(screen.getByTestId("settings-channel-item-slack")).toBeInTheDocument();
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "secret_set")).toBe(false);
  });
});
