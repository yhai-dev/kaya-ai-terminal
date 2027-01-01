// SettingsGateway(模型网关 Phase 1 T13,2026-10-13;常驻内部网关收敛 2026-12-15)组件测试。
//
// 覆盖:状态行(运行中 · 端口 / 已停止)/ 无关闭总开关(settings-gateway-toggle 已移除)/
// 异常停止态重试按钮(settings-gateway-retry 调 gateway_set_enabled({enabled:true}))/
// 外部客户端访问开关(settings-gateway-external-access 调 gateway_set_flags({external_access}))/
// flags 开关(claude_direct / strict_unknown)/ blocked_by owner 冲突置灰(§14.5:不显示重试按钮,
// 一切写操作禁用 + 占用方展示)/ owner-blocked 与 gateway_always_on sentinel 错误的本地化 toast /
// 令牌表增删行 + 保存 payload / 前端校验拦截(非法行不发 invoke)/ 脱敏档位独立 select。

import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { createRef } from "react";
import { act, render, screen, waitFor, cleanup, fireEvent } from "@testing-library/react";
import { invokeMock, openUrlMock, setTestLocale } from "../../test/setup";
import { useStore } from "../../lib/store";
import { toast } from "../../lib/toast";
import { SettingsGateway } from "../SettingsGateway";
import { SettingsOutputProtection, type SettingsOutputProtectionHandle } from "../SettingsOutputProtection";
import type { GatewayStatus, TokenMapEntry } from "../../lib/gateway";
import type { ModelProvider } from "../../lib/modelLibrary";
import { GATEWAY_ALIAS_DOC_URL } from "../../lib/gateway";
import { __resetProviderCatalogCacheForTests } from "../../lib/providerCatalog";

/** 可变后端状态:测试内改 current 即可模拟命令后的翻转。 */
let current: GatewayStatus;
let tokenMap: TokenMapEntry[];
/** model_library_list 的返回值;undefined = 未 mock(命令落到 undefined)。 */
let libraryProviders: ModelProvider[] | undefined;

function mockBackend(
  initial: Partial<GatewayStatus> = {},
  mapEntries: TokenMapEntry[] = [],
  library?: ModelProvider[],
) {
  current = {
    enabled: false,
    app_enabled: true,
    running: false,
    port: null,
    blocked_by: null,
    claude_direct: false,
    strict_unknown: false,
    scrub_level: "balanced",
    tokenized_requests: 0,
    warned_events: 0,
    unknown_paths: 0,
    catalog: [],
    projection_diag: [],
    upstream_timeouts: 0,
    upstream_stream_errors: 0,
    ...initial,
  };
  tokenMap = mapEntries;
  libraryProviders = library;
  invokeMock.mockImplementation((cmd: string, args?: unknown) => {
    if (cmd === "gateway_get_status") return Promise.resolve({ ...current });
    if (cmd === "gateway_privacy_stats")
      return Promise.resolve({
        by_category: [],
        by_day: [],
        by_agent: [],
        by_route: [],
        by_action: [],
        restored_records: 0,
        restore_events: 0,
        total: 0,
      });
    if (cmd === "gateway_privacy_records")
      return Promise.resolve({ records: [], total: 0, raw_total: 0, clearable_total: 0 });
    if (cmd === "model_library_list")
      return Promise.resolve(libraryProviders === undefined ? undefined : libraryProviders.map((p) => ({ ...p })));
    if (cmd === "gateway_set_enabled") {
      const a = (args as { args: { enabled: boolean } }).args;
      if (!a.enabled) return Promise.reject("gateway_always_on");
      current = {
        ...current,
        app_enabled: true,
        running: true,
        port: current.port ?? 19737,
      };
      return Promise.resolve({ ...current });
    }
    if (cmd === "gateway_set_flags") {
      const a = (args as {
        args: {
          external_access?: boolean;
          claude_direct?: boolean;
          strict_unknown?: boolean;
        };
      }).args;
      current = {
        ...current,
        ...(a.claude_direct !== undefined ? { claude_direct: a.claude_direct } : {}),
        ...(a.strict_unknown !== undefined ? { strict_unknown: a.strict_unknown } : {}),
        ...(a.external_access !== undefined
          ? {
              enabled: a.external_access,
              ...(a.external_access
                ? { app_enabled: true, running: true, port: current.port ?? 19737 }
                : {}),
            }
          : {}),
      };
      return Promise.resolve({ ...current });
    }
    if (cmd === "gateway_set_scrub_level") {
      const a = (args as { args: { level: GatewayStatus["scrub_level"] } }).args;
      current = { ...current, scrub_level: a.level };
      return Promise.resolve(undefined);
    }
    if (cmd === "gateway_token_map_get")
      return Promise.resolve(tokenMap.map((e) => ({ ...e })));
    if (cmd === "gateway_token_map_set") {
      tokenMap = (args as { args: { entries: TokenMapEntry[] } }).args.entries;
      return Promise.resolve(undefined);
    }
    return Promise.resolve(undefined);
  });
}

beforeEach(() => {
  cleanup();
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
  openUrlMock.mockClear();
  __resetProviderCatalogCacheForTests();
  useStore.setState({ scrubLevel: "aggressive" });
  vi.spyOn(toast, "info").mockImplementation(() => {});
  vi.spyOn(toast, "error").mockImplementation(() => {});
});

afterEach(() => {
  setTestLocale("zh-CN");
  cleanup();
  vi.restoreAllMocks();
});

describe("SettingsGateway — 状态展示", () => {
  it("模型库读取触发网关自愈后重新读取权威状态并显示运行中 (H2)", async () => {
    mockBackend({ enabled: true, running: false, port: null });
    const base = invokeMock.getMockImplementation()!;
    let statusCalls = 0;
    let resolveFirst!: (value: GatewayStatus) => void;
    invokeMock.mockImplementation((cmd: string, args?: unknown) => {
      if (cmd === "gateway_get_status") {
        statusCalls += 1;
        if (statusCalls === 1) {
          return new Promise<GatewayStatus>((resolve) => {
            resolveFirst = resolve;
          });
        }
        return Promise.resolve({ ...current });
      }
      if (cmd === "model_library_list") {
        current = { ...current, running: true, port: 19737 };
        return Promise.resolve([]);
      }
      return base(cmd, args);
    });
    render(<SettingsGateway />);
    await waitFor(() => expect(statusCalls).toBe(2));
    await waitFor(() =>
      expect(screen.getByTestId("settings-gateway-status").textContent).toContain(
        "运行中 · 端口 19737",
      ),
    );
    await act(async () => {
      resolveFirst({ ...current, running: false, port: null });
      await Promise.resolve();
    });
    expect(screen.getByTestId("settings-gateway-status").textContent).toContain(
      "运行中 · 端口 19737",
    );
  });

  it.each([false, true])("授权写入成功回执不被迟到的状态读取覆盖 initial=%s (I1)", async (initialEnabled) => {
    mockBackend({ enabled: initialEnabled, running: true, port: 19737 });
    const base = invokeMock.getMockImplementation()!;
    let statusCalls = 0;
    let resolveStale!: (value: GatewayStatus) => void;
    const stale = { ...current };
    invokeMock.mockImplementation((cmd: string, args?: unknown) => {
      if (cmd === "gateway_get_status") {
        statusCalls += 1;
        if (statusCalls === 2) {
          return new Promise<GatewayStatus>((resolve) => {
            resolveStale = resolve;
          });
        }
        return base(cmd, args);
      }
      return base(cmd, args);
    });
    render(<SettingsGateway />);
    await waitFor(() => expect(statusCalls).toBe(2));
    const checkbox = screen.getByTestId("settings-gateway-external-access") as HTMLInputElement;
    await waitFor(() => expect(checkbox).not.toBeDisabled());
    fireEvent.click(checkbox);
    await waitFor(() => expect(checkbox.checked).toBe(!initialEnabled));
    await act(async () => {
      resolveStale(stale);
      await Promise.resolve();
    });
    expect(checkbox.checked).toBe(!initialEnabled);
  });

  it("渲染运行状态与端口 + 命中计数", async () => {
    mockBackend({
      enabled: true,
      running: true,
      port: 19737,
      tokenized_requests: 12,
      warned_events: 3,
      unknown_paths: 1,
    });
    render(<SettingsGateway />);
    await waitFor(() =>
      expect(screen.getByTestId("settings-gateway-status").textContent).toContain(
        "运行中",
      ),
    );
    expect(screen.getByTestId("settings-gateway-status").textContent).toContain(
      "19737",
    );
    const counters = screen.getByTestId("settings-gateway-counters");
    expect(counters.textContent).toContain("12");
    expect(counters.textContent).toContain("3");
    expect(counters.textContent).toContain("1");
    expect(screen.queryByTestId("settings-gateway-toggle")).toBeNull();
    expect(screen.queryByTestId("settings-gateway-retry")).toBeNull();
    expect(screen.getByTestId("settings-gateway-external-access")).toBeChecked();
  });

  it("内部常驻运行态（running: true, enabled: false）显示运行中与端口、无重试按钮、外部访问未勾选且可点击", async () => {
    mockBackend({
      app_enabled: true,
      enabled: false,
      running: true,
      port: 19737,
    });
    render(<SettingsGateway />);
    await waitFor(() =>
      expect(screen.getByTestId("settings-gateway-status").textContent).toContain(
        "运行中 · 端口 19737",
      ),
    );
    expect(screen.queryByTestId("settings-gateway-toggle")).toBeNull();
    expect(screen.queryByTestId("settings-gateway-retry")).toBeNull();
    const externalAccess = screen.getByTestId("settings-gateway-external-access");
    expect(externalAccess).not.toBeDisabled();
    expect(externalAccess).not.toBeChecked();
  });

  it("已停止状态 + 脱敏档位是网关独立 select(不跟随 store.scrubLevel)", async () => {
    // beforeEach 把聊天档 store.scrubLevel 置为 "aggressive" —— 本用例
    // 锁解耦:select 的值只来自 gateway_get_status,与聊天档无关。
    mockBackend();
    render(<SettingsOutputProtection />);
    await waitFor(() =>
      expect(screen.getByTestId("settings-gateway-status").textContent).toContain(
        "已停止",
      ),
    );
    const select = screen.getByTestId(
      "settings-gateway-scrub-level",
    ) as HTMLSelectElement;
    const saveBtn = screen.getByTestId("settings-save");
    expect(saveBtn).toHaveAttribute("type", "button");
    expect(saveBtn.closest(".settings-inline-actions")).not.toBeNull();
    expect(select.tagName).toBe("SELECT");
    expect(select.value).toBe("balanced");
    // 切换档位 → 直调 gateway_set_scrub_level 并以刷新后的 status 回显。
    fireEvent.change(select, { target: { value: "aggressive" } });
    await waitFor(() => expect(select.value).toBe("aggressive"));
    expect(invokeMock).toHaveBeenCalledWith("gateway_set_scrub_level", {
      args: { level: "aggressive" },
    });
  });
});

describe("SettingsGateway — 外部访问开关、异常重试与 flags", () => {
  it("勾选与取消外部客户端访问发送 gateway_set_flags({external_access}) 且关闭后内部监听保持运行", async () => {
    mockBackend({ app_enabled: true, enabled: false, running: true, port: 19737 });
    render(<SettingsGateway />);
    const externalAccess = screen.getByTestId("settings-gateway-external-access");
    await waitFor(() => expect(externalAccess).not.toBeDisabled());
    expect(externalAccess).not.toBeChecked();

    fireEvent.click(externalAccess);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("gateway_set_flags", {
        args: { external_access: true },
      }),
    );
    await waitFor(() => expect(externalAccess).toBeChecked());
    expect(screen.getByTestId("settings-gateway-status").textContent).toContain(
      "运行中 · 端口 19737",
    );

    fireEvent.click(externalAccess);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("gateway_set_flags", {
        args: { external_access: false },
      }),
    );
    await waitFor(() => expect(externalAccess).not.toBeChecked());
    expect(screen.getByTestId("settings-gateway-status").textContent).toContain(
      "运行中 · 端口 19737",
    );
    expect(screen.queryByTestId("settings-gateway-retry")).toBeNull();
  });

  it("异常停止态显示已停止与重试启动按钮，点击调 gateway_set_enabled({enabled:true}) 恢复且此时外部访问仍可勾选", async () => {
    mockBackend({ app_enabled: true, enabled: false, running: false, port: null });
    const { unmount } = render(<SettingsGateway />);
    await waitFor(() =>
      expect(screen.getByTestId("settings-gateway-status").textContent).toContain("已停止"),
    );
    expect(screen.queryByTestId("settings-gateway-toggle")).toBeNull();
    const retryBtn = screen.getByTestId("settings-gateway-retry");
    expect(retryBtn).not.toBeDisabled();
    expect(retryBtn.textContent).toContain("重试启动");

    const externalAccess = screen.getByTestId("settings-gateway-external-access");
    expect(externalAccess).not.toBeDisabled();

    fireEvent.click(retryBtn);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("gateway_set_enabled", {
        args: { enabled: true },
      }),
    );
    await waitFor(() =>
      expect(screen.getByTestId("settings-gateway-status").textContent).toContain(
        "运行中 · 端口 19737",
      ),
    );
    expect(screen.queryByTestId("settings-gateway-retry")).toBeNull();
    expect(externalAccess).not.toBeChecked();
    unmount();

    // 异常停止态下直接勾选外部访问开关，也能由后端自动拉起内部监听并更新状态。
    mockBackend({ app_enabled: true, enabled: false, running: false, port: null });
    render(<SettingsGateway />);
    const stoppedExternal = screen.getByTestId("settings-gateway-external-access");
    await waitFor(() => expect(stoppedExternal).not.toBeDisabled());
    fireEvent.click(stoppedExternal);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("gateway_set_flags", {
        args: { external_access: true },
      }),
    );
    await waitFor(() => expect(stoppedExternal).toBeChecked());
    await waitFor(() =>
      expect(screen.getByTestId("settings-gateway-status").textContent).toContain(
        "运行中 · 端口 19737",
      ),
    );
    expect(screen.queryByTestId("settings-gateway-retry")).toBeNull();
  });

  it("Claude 直连 / 未知路径 strict 开关各发 gateway_set_flags 单 flag payload", async () => {
    mockBackend({ enabled: true, running: true, port: 19737 });
    render(<><SettingsGateway /><SettingsOutputProtection /></>);
    const claudeDirect = screen.getByTestId("settings-gateway-claude-direct");
    const strictUnknown = screen.getByTestId("settings-gateway-strict-unknown");
    await waitFor(() => expect(claudeDirect).not.toBeDisabled());

    fireEvent.click(claudeDirect);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("gateway_set_flags", {
        args: { claude_direct: true },
      }),
    );
    await waitFor(() => expect(claudeDirect).toBeChecked());

    fireEvent.click(strictUnknown);
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("gateway_set_flags", {
        args: { strict_unknown: true },
      }),
    );
    await waitFor(() => expect(strictUnknown).toBeChecked());
  });

  it("重试启动拒绝 owner-blocked sentinel → 本地化占用 toast + 状态重拉并移除重试按钮", async () => {
    mockBackend();
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "gateway_get_status") return Promise.resolve({ ...current });
      if (cmd === "gateway_set_enabled") {
        // 后端 fail-closed:占用事实刚发生,status 重拉后面板应进入置灰态。
        current = { ...current, blocked_by: "com.kaya.dev" };
        return Promise.reject(new Error("gateway_owner_blocked:com.kaya.dev"));
      }
      if (cmd === "gateway_token_map_get") return Promise.resolve([]);
      return Promise.resolve(undefined);
    });
    render(<SettingsGateway />);
    const retryBtn = await screen.findByTestId("settings-gateway-retry");
    await waitFor(() => expect(retryBtn).not.toBeDisabled());
    fireEvent.click(retryBtn);
    await waitFor(() =>
      expect(toast.error).toHaveBeenCalledWith(
        expect.stringContaining("com.kaya.dev"),
      ),
    );
    // sentinel 前缀不原样透出
    expect(toast.error).not.toHaveBeenCalledWith(
      expect.stringContaining("gateway_owner_blocked"),
    );
    // 状态重拉后进入 blocked 置灰态，且不再显示重试按钮
    await waitFor(() =>
      expect(screen.queryByTestId("settings-gateway-retry")).toBeNull(),
    );
    expect(screen.getByTestId("settings-gateway-external-access")).toBeDisabled();
    expect(screen.getByTestId("settings-gateway-status").textContent).toContain(
      "com.kaya.dev",
    );
  });

  it("令牌表读取失败时提示文件位置并保留重试按钮", async () => {
    mockBackend();
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "gateway_get_status") return Promise.resolve({ ...current });
      if (cmd === "gateway_set_enabled") return Promise.reject("gateway_token_map_load_failed");
      return Promise.resolve(undefined);
    });
    render(<SettingsGateway />);
    const retryBtn = await screen.findByTestId("settings-gateway-retry");
    await waitFor(() => expect(retryBtn).not.toBeDisabled());
    fireEvent.click(retryBtn);
    await waitFor(() =>
      expect(toast.error).toHaveBeenCalledWith(expect.stringContaining("token-map.json")),
    );
    expect(screen.getByTestId("settings-gateway-retry")).not.toBeDisabled();
    expect(screen.getByTestId("settings-gateway-external-access")).not.toBeDisabled();
  });

  it("写操作收到 gateway_always_on sentinel 时提示内部网关不可关闭且不透出裸 sentinel", async () => {
    mockBackend({ app_enabled: true, enabled: false, running: true, port: 19737 });
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "gateway_get_status") return Promise.resolve({ ...current });
      if (cmd === "gateway_set_flags") return Promise.reject("gateway_always_on");
      return Promise.resolve(undefined);
    });
    render(<SettingsGateway />);
    const externalAccess = screen.getByTestId("settings-gateway-external-access");
    await waitFor(() => expect(externalAccess).not.toBeDisabled());
    fireEvent.click(externalAccess);
    await waitFor(() =>
      expect(toast.error).toHaveBeenCalledWith("内部网关默认常驻，不可关闭"),
    );
    expect(toast.error).not.toHaveBeenCalledWith(
      expect.stringContaining("gateway_always_on"),
    );
  });

  it("status === null（加载中）不渲染重试按钮且禁用外部访问；重试在途（busy）禁用重试按钮与外部访问", async () => {
    let resolveStatus!: (v: GatewayStatus) => void;
    let resolveRetry!: (v: GatewayStatus) => void;
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "gateway_get_status") {
        return new Promise<GatewayStatus>((r) => {
          resolveStatus = r;
        });
      }
      if (cmd === "gateway_set_enabled") {
        return new Promise<GatewayStatus>((r) => {
          resolveRetry = r;
        });
      }
      return Promise.resolve(undefined);
    });
    render(<SettingsGateway />);
    expect(screen.queryByTestId("settings-gateway-retry")).toBeNull();
    expect(screen.getByTestId("settings-gateway-external-access")).toBeDisabled();

    resolveStatus({
      app_enabled: true,
      enabled: false,
      running: false,
      port: null,
      blocked_by: null,
      claude_direct: false,
      strict_unknown: false,
      scrub_level: "balanced",
      tokenized_requests: 0,
      warned_events: 0,
      unknown_paths: 0,
      catalog: [],
      projection_diag: [],
      upstream_timeouts: 0,
      upstream_stream_errors: 0,
    });

    const retryBtn = await screen.findByTestId("settings-gateway-retry");
    await waitFor(() => expect(retryBtn).not.toBeDisabled());
    fireEvent.click(retryBtn);
    await waitFor(() => expect(retryBtn).toBeDisabled());
    expect(screen.getByTestId("settings-gateway-external-access")).toBeDisabled();

    resolveRetry({
      app_enabled: true,
      enabled: false,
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
      upstream_timeouts: 0,
      upstream_stream_errors: 0,
    });
    await waitFor(() =>
      expect(screen.queryByTestId("settings-gateway-retry")).toBeNull(),
    );
    expect(screen.getByTestId("settings-gateway-external-access")).not.toBeDisabled();
  });

  it("en locale 下正常渲染重试按钮、更新后的占用提示与 gateway_always_on 错误文案", async () => {
    setTestLocale("en");
    mockBackend({ app_enabled: true, enabled: false, running: false, port: null });
    const { unmount } = render(<SettingsGateway />);
    const retryBtn = await screen.findByTestId("settings-gateway-retry");
    expect(retryBtn.textContent).toBe("Retry start");
    unmount();

    mockBackend({ blocked_by: "com.kaya.dev" });
    const { unmount: unmountBlocked } = render(<SettingsGateway />);
    const blockedHint = await screen.findByTestId("settings-gateway-blocked-hint");
    expect(blockedHint.textContent).toBe(
      "The gateway is held by another kaya instance (com.kaya.dev). This window can take over and edit gateway settings once that instance exits.",
    );
    unmountBlocked();

    mockBackend({ app_enabled: true, enabled: false, running: true, port: 19737 });
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "gateway_get_status") return Promise.resolve({ ...current });
      if (cmd === "gateway_set_flags") return Promise.reject("gateway_always_on");
      return Promise.resolve(undefined);
    });
    render(<SettingsGateway />);
    const externalAccess = screen.getByTestId("settings-gateway-external-access");
    await waitFor(() => expect(externalAccess).not.toBeDisabled());
    fireEvent.click(externalAccess);
    await waitFor(() =>
      expect(toast.error).toHaveBeenCalledWith(
        "Internal gateway stays on by default and cannot be turned off",
      ),
    );
  });
});

describe("SettingsGateway — owner 冲突置灰(§14.5)", () => {
  it("blocked_by 非空:不显示重试按钮、外部访问/flags/令牌表编辑全部禁用并显示占用方与更新提示", async () => {
    mockBackend({ blocked_by: "com.kaya.dev" }, [{ truth: "张伟", token: "person-a" }]);
    render(<><SettingsGateway /><SettingsOutputProtection /></>);
    await waitFor(() =>
      expect(screen.getAllByTestId("settings-gateway-status")[0].textContent).toContain(
        "com.kaya.dev",
      ),
    );
    expect(screen.queryByTestId("settings-gateway-toggle")).toBeNull();
    expect(screen.queryByTestId("settings-gateway-retry")).toBeNull();
    expect(screen.getByTestId("settings-gateway-external-access")).toBeDisabled();
    expect(screen.getByTestId("settings-gateway-claude-direct")).toBeDisabled();
    expect(screen.getByTestId("settings-gateway-strict-unknown")).toBeDisabled();
    const blockedHint = screen.getAllByTestId("settings-gateway-blocked-hint")[0];
    expect(blockedHint).toBeInTheDocument();
    expect(blockedHint.textContent).toContain("该实例退出后，此处才能接管网关与修改设置");
    // 令牌表(M-c:同为共享 ~/.kaya/gateway/ 状态)同样「不参与写」
    await waitFor(() =>
      expect(screen.getByTestId("settings-token-map-truth-0")).toBeInTheDocument(),
    );
    expect(screen.getByTestId("settings-token-map-truth-0")).toBeDisabled();
    expect(screen.getByTestId("settings-token-map-token-0")).toBeDisabled();
    expect(screen.getByTestId("settings-token-map-delete-0")).toBeDisabled();
    expect(screen.getByTestId("settings-token-map-add")).toBeDisabled();
    expect(screen.getByTestId("settings-token-map-save")).toBeDisabled();
  });
});

describe("SettingsGateway — 用户令牌表编辑器(§14.4)", () => {
  it("增删行并提交 gateway_token_map_set(truth trim 后)", async () => {
    mockBackend({}, [{ truth: "张伟", token: "person-a" }]);
    render(<SettingsOutputProtection />);
    await waitFor(() =>
      expect(screen.getByTestId("settings-token-map-truth-0")).toHaveValue("张伟"),
    );

    // 新增一行并填写
    fireEvent.click(screen.getByTestId("settings-token-map-add"));
    const truth1 = screen.getByTestId("settings-token-map-truth-1");
    const token1 = screen.getByTestId("settings-token-map-token-1");
    fireEvent.change(truth1, { target: { value: "  李四  " } });
    fireEvent.change(token1, { target: { value: "person-b" } });

    fireEvent.click(screen.getByTestId("settings-token-map-save"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("gateway_token_map_set", {
        args: {
          entries: [
            { truth: "张伟", token: "person-a" },
            { truth: "李四", token: "person-b" },
          ],
        },
      }),
    );
    await waitFor(() =>
      expect(toast.info).toHaveBeenCalledWith(expect.stringContaining("已保存")),
    );

    // 删除第一行再保存
    fireEvent.click(screen.getByTestId("settings-token-map-delete-0"));
    expect(screen.queryByTestId("settings-token-map-truth-1")).toBeNull();
    fireEvent.click(screen.getByTestId("settings-token-map-save"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("gateway_token_map_set", {
        args: { entries: [{ truth: "李四", token: "person-b" }] },
      }),
    );
  });

  it("非法行(空真值 / 非法令牌)前端拦截,不发 invoke", async () => {
    mockBackend();
    render(<SettingsOutputProtection />);
    await waitFor(() =>
      expect(screen.getByTestId("settings-token-map-add")).toBeInTheDocument(),
    );
    fireEvent.click(screen.getByTestId("settings-token-map-add"));
    fireEvent.change(screen.getByTestId("settings-token-map-truth-0"), {
      target: { value: "   " },
    });
    fireEvent.change(screen.getByTestId("settings-token-map-token-0"), {
      target: { value: "person-a" },
    });
    fireEvent.click(screen.getByTestId("settings-token-map-save"));
    expect(screen.getByTestId("settings-token-map-error")).toBeInTheDocument();
    expect(invokeMock).not.toHaveBeenCalledWith(
      "gateway_token_map_set",
      expect.anything(),
    );

    fireEvent.change(screen.getByTestId("settings-token-map-truth-0"), {
      target: { value: "张伟" },
    });
    fireEvent.change(screen.getByTestId("settings-token-map-token-0"), {
      target: { value: "has space" },
    });
    fireEvent.click(screen.getByTestId("settings-token-map-save"));
    expect(screen.getByTestId("settings-token-map-error")).toBeInTheDocument();
    expect(invokeMock).not.toHaveBeenCalledWith(
      "gateway_token_map_set",
      expect.anything(),
    );
  });

  // 2026-10-16 发版 review round-3 M1:ref 暴露 isDirty —— Settings 切 tab /
  // 关窗丢弃确认闸的数据源;锁契约(编辑置 dirty,保存成功复位)。
  it("ref.isDirty 跟随草稿脏标记:编辑置位,保存成功后复位", async () => {
    mockBackend();
    const ref = createRef<SettingsOutputProtectionHandle>();
    render(<SettingsOutputProtection ref={ref} />);
    await waitFor(() =>
      expect(screen.getByTestId("settings-token-map-add")).toBeInTheDocument(),
    );
    expect(ref.current?.isDirty()).toBe(false);
    fireEvent.click(screen.getByTestId("settings-token-map-add"));
    expect(ref.current?.isDirty()).toBe(true);
    fireEvent.change(screen.getByTestId("settings-token-map-truth-0"), {
      target: { value: "张伟" },
    });
    fireEvent.change(screen.getByTestId("settings-token-map-token-0"), {
      target: { value: "person-a" },
    });
    fireEvent.click(screen.getByTestId("settings-token-map-save"));
    await waitFor(() => expect(ref.current?.isDirty()).toBe(false));
  });
});

// ─── 2026-10-19 全量目录 Task 16:模型目录只读区块(design §10.2)──────────
// 库(model_library_list)× 网关快照(gateway_get_status.catalog)合并;
// 三协议徽标 + 「可服务 agent」标签;别名用法文档链接(Rust 400 docs_url
// 的同一条链)。

describe("SettingsGateway — 模型目录只读区块", () => {
  /** 17 字段目录行(GatewayCatalogRowWire 形状)默认值 + 覆盖。 */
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

  const LIBRARY: ModelProvider[] = [
    {
      id: "p1",
      name: "DeepSeek",
      chat: null,
      anthropic: { base_url: "https://api.deepseek.com/anthropic" },
      openai: { base_url: "https://api.deepseek.com/v1", wire: "both" },
      models: [{ id: "m1", slug: "deepseek" }],
    },
  ];

  it("展示目录行、协议徽标与可服务 agent 标签", async () => {
    // anthropic + chat 切片(无原生 responses):可服务 claude-code /
    // kimi-code / opencode,codex 需要 responses 切片 → 不可服务。
    mockBackend(
      {
        enabled: true,
        running: true,
        port: 19737,
        catalog: [
          catalogRow({
            anthropic: true,
            openai: true,
            openai_chat: true,
            openai_responses: false,
          }),
        ],
      },
      [],
      LIBRARY,
    );
    render(<SettingsGateway />);
    const row = await screen.findByTestId("settings-gateway-catalog-row-p1:m1");
    expect(row.textContent).toContain("DeepSeek (m1)");
    expect(row.textContent).toContain("kaya/deepseek");
    // 协议徽标:Anthropic + Chat 在,Responses 不在。
    expect(row.textContent).toContain("Anthropic");
    expect(row.textContent).toContain("Chat");
    expect(row.textContent).not.toContain("Responses");
    // 可服务 agent 标签(brief Step 1 断言)。
    expect(screen.getByText("claude-code")).toBeInTheDocument();
    expect(screen.getByText("kimi-code")).toBeInTheDocument();
    expect(screen.getByText("opencode")).toBeInTheDocument();
    expect(screen.queryByText("codex")).toBeNull();
    // 网关在跑 + 凭据就绪 → 行可用(不灰显),头部统计展示。
    expect(row.className).not.toContain("agent-catalog-row--off");
    expect(screen.getByTestId("settings-gateway-catalog").textContent).toContain(
      "1 个可用模型",
    );
  });

  it("适配行显示 Responses→Chat 徽标;无 responses 切片时不显示", async () => {
    mockBackend(
      {
        enabled: true,
        running: true,
        port: 19737,
        catalog: [
          catalogRow({ adapter: "responses_to_chat" }),
          catalogRow({
            provider_id: "p2",
            model_id: "m2",
            provider_name: "Kimi",
            display_name: "Kimi (m2)",
            alias: "kaya/kimi",
            adapter: null,
          }),
        ],
      },
      [],
      LIBRARY,
    );
    render(<SettingsGateway />);
    const adapterRow = await screen.findByTestId(
      "settings-gateway-catalog-row-p1:m1",
    );
    expect(adapterRow.textContent).toContain("Responses→Chat");
    const nativeRow = screen.getByTestId("settings-gateway-catalog-row-p2:m2");
    expect(nativeRow.textContent).not.toContain("Responses→Chat");
  });

  // 2026-10-27(OpenAI ChatGPT 订阅):Chat / Anthropic 入站 → Responses 上游
  // 的**反向**适配(chat_to_responses / anthropic_to_responses)用中性的
  // 「Responses 上游适配」徽标 —— 一行同时有多个协议,按协议逐个标注会
  // 在 Codex 行上误导成「Anthropic→Responses」。
  it("ChatGPT 适配行显示中性的「Responses 上游适配」徽标", async () => {
    mockBackend(
      {
        enabled: true,
        running: true,
        port: 19737,
        catalog: [
          catalogRow({
            adapter: "anthropic_to_responses",
            openai_chat: true,
            openai_responses: true,
          }),
          catalogRow({
            provider_id: "p2",
            model_id: "m2",
            provider_name: "Kimi",
            display_name: "Kimi (m2)",
            alias: "kaya/kimi",
            adapter: null,
          }),
        ],
      },
      [],
      LIBRARY,
    );
    render(<SettingsGateway />);
    const adapterRow = await screen.findByTestId(
      "settings-gateway-catalog-row-p1:m1",
    );
    expect(adapterRow.textContent).toContain("Responses 上游适配");
    const nativeRow = screen.getByTestId("settings-gateway-catalog-row-p2:m2");
    expect(nativeRow.textContent).not.toContain("Responses 上游适配");
  });

  it("缺少凭据的行在网关在跑时灰显并标注原因;未启用时不按缺少凭据灰显", async () => {
    // 在跑:缺凭据 → 灰显 + 「缺少凭据」。
    mockBackend(
      {
        enabled: true,
        running: true,
        port: 19737,
        catalog: [catalogRow({ credential_ready: false })],
      },
      [],
      LIBRARY,
    );
    const { unmount } = render(<SettingsGateway />);
    const liveRow = await screen.findByTestId("settings-gateway-catalog-row-p1:m1");
    expect(liveRow.className).toContain("agent-catalog-row--off");
    expect(liveRow.textContent).toContain("缺少凭据");
    unmount();

    // 未启用:凭据状态未知 → 不灰显,标注「网关未启用」。
    mockBackend({ catalog: [catalogRow({ credential_ready: false })] }, [], LIBRARY);
    render(<SettingsGateway />);
    const offRow = await screen.findByTestId("settings-gateway-catalog-row-p1:m1");
    expect(offRow.className).not.toContain("agent-catalog-row--off");
    expect(screen.getByTestId("settings-gateway-catalog-off").textContent).toContain("网关未启用");
  });

  it("内部监听运行中但外部访问关闭时区分提示文案(不显示矛盾的「网关未启用」)", async () => {
    mockBackend({ enabled: false, running: true, port: 19738 }, [], LIBRARY);
    const { unmount } = render(<SettingsGateway />);
    const hint = await screen.findByTestId("settings-gateway-catalog-off");
    expect(hint.textContent).toContain("外部访问未开启");
    expect(hint.textContent).not.toContain("网关未启用");
    unmount();

    mockBackend({ enabled: false, running: false, port: null }, [], LIBRARY);
    render(<SettingsGateway />);
    const stoppedHint = await screen.findByTestId("settings-gateway-catalog-off");
    expect(stoppedHint.textContent).toContain("网关未启用");
  });

  it("网关未启用时展示模型库全量目录(快照缺行按库推导别名)", async () => {
    mockBackend({}, [], LIBRARY);
    render(<SettingsGateway />);
    // 快照无该行 → 库回退:alias 用库 slug「kaya/deepseek」。
    const row = await screen.findByTestId("settings-gateway-catalog-row-p1:m1");
    expect(row.textContent).toContain("kaya/deepseek");
    expect(screen.getByTestId("settings-gateway-catalog-off")).toBeInTheDocument();
  });

  it("别名用法文档链接点开 GATEWAY_ALIAS_DOC_URL(Rust 400 docs_url 同链)", async () => {
    mockBackend();
    render(<SettingsGateway />);
    const link = await screen.findByTestId("settings-gateway-catalog-doc-link");
    fireEvent.click(link);
    await waitFor(() =>
      expect(openUrlMock).toHaveBeenCalledWith(GATEWAY_ALIAS_DOC_URL),
    );
  });

  it("模型库为空且无目录行时展示空提示", async () => {
    mockBackend();
    render(<SettingsGateway />);
    expect(
      await screen.findByTestId("settings-gateway-catalog-empty"),
    ).toBeInTheDocument();
  });

  it("冷启动目录到达后重算视觉徽标", async () => {
    const provider: ModelProvider = {
      ...LIBRARY[0]!,
      preset_id: "acme",
    };
    mockBackend({}, [], [provider]);
    const baseImpl = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((cmd: string, args?: unknown) => {
      if (cmd === "provider_catalog_list") {
        return Promise.resolve([
          {
            id: "acme",
            name: "Acme",
            family: "openai",
            api: "https://api.deepseek.com/v1",
            endpoints: {
              anthropic: { base_url: "https://api.deepseek.com/anthropic" },
            },
            models: [{ id: "m1", input_modalities: ["text"] }],
            auth_kinds: ["api_key"],
            hidden: false,
          },
        ]);
      }
      return baseImpl(cmd, args);
    });
    render(<SettingsGateway />);
    const row = await screen.findByTestId("settings-gateway-catalog-row-p1:m1");
    await waitFor(() => expect(row.textContent).not.toContain("视觉"));
  });
});

describe("SettingsGateway — 保护入口归位", () => {
  it("网关只展示保护摘要，不能加载或修改隐私映射", async () => {
    mockBackend();
    render(<SettingsGateway />);
    await waitFor(() =>
      expect(screen.getByTestId("settings-gateway-status").textContent).toContain("已停止"),
    );
    expect(screen.queryByTestId("settings-gateway-toggle")).toBeNull();
    expect(screen.getByTestId("settings-gateway-retry")).toBeInTheDocument();
    expect(screen.getByTestId("settings-gateway-external-access")).toBeInTheDocument();
    expect(screen.queryByTestId("privacy-stats-view")).toBeNull();
    expect(screen.getByTestId("settings-gateway-protection-link")).toBeInTheDocument();
    expect(screen.queryByTestId("settings-token-map-add")).toBeNull();
    expect(screen.queryByTestId("settings-gateway-scrub-level")).toBeNull();
    expect(invokeMock).not.toHaveBeenCalledWith("gateway_token_map_get");
  });

  it("映射保存失败保留草稿，通用保存不触发服务开关", async () => {
    mockBackend({}, [{ truth: "alpha", token: "beta" }]);
    const base = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((cmd, args) => cmd === "gateway_token_map_set"
      ? Promise.reject(new Error("failed")) : base(cmd, args));
    const ref = createRef<SettingsOutputProtectionHandle>();
    render(<SettingsOutputProtection ref={ref} />);
    const truth = (await screen.findByTestId(
      "settings-token-map-truth-0",
    )) as HTMLInputElement;
    fireEvent.change(truth, { target: { value: "unsaved-draft" } });
    expect(await ref.current?.save()).toBe(false);
    expect(ref.current?.isDirty()).toBe(true);
    expect(
      (screen.getByTestId("settings-token-map-truth-0") as HTMLInputElement).value,
    ).toBe("unsaved-draft");
    expect(invokeMock).not.toHaveBeenCalledWith("gateway_set_enabled", expect.anything());
  });

  it("owner 未知或被占用时 imperative save 同样零写入", async () => {
    mockBackend({ blocked_by: "other" }, [{ truth: "alpha", token: "beta" }]);
    const ref = createRef<SettingsOutputProtectionHandle>();
    render(<SettingsOutputProtection ref={ref} />);
    await screen.findByTestId("settings-token-map-truth-0");
    expect(await ref.current?.save()).toBe(false);
    expect(invokeMock).not.toHaveBeenCalledWith("gateway_token_map_set", expect.anything());
  });
});
