// SettingsPeer（单脑 + 远程节点 v2）组件测试。
//
// 覆盖：
// - 顶部直接展示跨机通道连接状态（remote_status），移除 PeerProjectsSettings /
//   allow_host_chat / auto_grant；
// - 总开关默认关 + 下方设备列表禁用态与「总开关未开启，以下授权暂不生效」提示；
// - 三态模式切换（off / observe / control）与失败回滚；
// - 初始 devices 竞态修复（peerSync 实时更新不被晚到的 peer_list 覆盖）；
// - 版本不兼容设备徽标与禁用操控；
// - 本机非 AGY 协作 Agent 清单圈定（排除 antigravity-cli；离线已配置设备照常展示并可取消勾选）；
// - 空名/控制字符清洗与初始读取失败 toast 提示。

import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { render, screen, fireEvent, waitFor, cleanup, act } from "@testing-library/react";
import { invokeMock, listenMock, toastErrorMock, toastWarningMock } from "../../test/setup";
import { useAuth } from "../../lib/auth";
import { __resetAgentsCacheForTests } from "../../lib/agentsCache";
import { __resetPeerSyncForTests, __seedPeerDeviceForTest } from "../../lib/peerSync";
import { resolveToggledPeerAgents, SettingsPeer } from "../SettingsPeer";
import type { PeerAccessConfigV2, PeerInfoV2 } from "../../lib/peer";
import type { RemoteStatus } from "../../lib/remote";
import type { AgentInfo } from "../../lib/agents";

let currentConfig: PeerAccessConfigV2;
let currentDevices: PeerInfoV2[];
let currentRemoteStatus: RemoteStatus;
let currentLocalAgents: AgentInfo[];

function mkAgent(id: string, displayName: string, installed = true): AgentInfo {
  return {
    id,
    display_name: displayName,
    homepage: null,
    installed,
    version: installed ? "1.0.0" : null,
    install_methods: [],
    can_uninstall: false,
    can_update: false,
    detect_command: id,
    extra_commands: [],
    aliases: [],
    launch_command: id,
    resume_command: null,
    bin_path: installed ? `/usr/local/bin/${id}` : null,
    runtime_visible: installed ? true : null,
    repair_available: false,
  };
}

function mockBackend(
  cfg: PeerAccessConfigV2,
  devices: PeerInfoV2[],
  remote: Partial<RemoteStatus> = {},
  localAgents: AgentInfo[] = [
    mkAgent("kimi-code", "Kimi Code"),
    mkAgent("claude-code", "Claude Code"),
    mkAgent("antigravity-cli", "Antigravity CLI"),
  ],
) {
  currentConfig = cfg;
  currentDevices = devices;
  currentRemoteStatus = {
    running: cfg.enabled,
    connected: cfg.enabled,
    status: cfg.enabled ? "online" : null,
    spa_enabled: false,
    peer_enabled: cfg.enabled,
    enabled: false,
    device_id: "self-dev",
    device_name: "本机 Mac",
    transport: cfg.enabled ? "online" : null,
    incompatible_peers: [],
    last_error: null,
    last_frame_at: null,
    last_inbound_at: null,
    ...remote,
  };
  currentLocalAgents = localAgents;
  invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
    if (cmd === "peer_access_get") {
      return {
        version: 2,
        enabled: currentConfig.enabled,
        devices: { ...currentConfig.devices },
      };
    }
    if (cmd === "peer_access_set") {
      currentConfig = (args as { config: PeerAccessConfigV2 }).config;
      currentRemoteStatus = {
        ...currentRemoteStatus,
        peer_enabled: currentConfig.enabled,
        running: currentConfig.enabled,
        connected: currentConfig.enabled,
        status: currentConfig.enabled ? "online" : null,
      };
      return undefined;
    }
    if (cmd === "peer_list") return currentDevices;
    if (cmd === "remote_status") return { ...currentRemoteStatus };
    if (cmd === "agents_list") return { agents: currentLocalAgents, warnings: [] };
    return undefined;
  });
}

const DEV_B: PeerInfoV2 = {
  device_id: "dev-b",
  device_name: "公司 PC",
  online: true,
  protocol_v: 2,
  incompatible_version: false,
  last_seen_ms: 1000,
};

beforeEach(() => {
  __resetPeerSyncForTests();
  __resetAgentsCacheForTests();
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
  useAuth.setState({
    snapshot: {
      user_id: "usr_1",
      provider: "wechat",
      nickname: "test",
      email: "t@e.com",
      plan: "monthly",
      status: "active",
      has_access: true,
      trial_started_at: null,
      trial_expires_at: null,
      subscription_expires_at: "2099-01-01T00:00:00Z",
      verified_at: new Date().toISOString(),
    },
  });
});

afterEach(() => {
  cleanup();
});

describe("SettingsPeer — 通道状态、总开关与禁用态", () => {
  it("顶部展示跨机通道状态且不再渲染 PeerProjectsSettings", async () => {
    mockBackend(
      { version: 2, enabled: true, devices: {} },
      [DEV_B],
      { connected: true, status: "online", peer_enabled: true },
    );
    render(<SettingsPeer />);
    expect(await screen.findByText("公司 PC")).toBeInTheDocument();
    expect(screen.getByTestId("settings-peer-channel-status")).toHaveTextContent("已连接");
    expect(screen.queryByTestId("peer-project-settings")).toBeNull();
    expect(screen.queryByTestId("settings-peer-disabled-banner")).toBeNull();
  });

  it("总开关关闭时渲染禁用提示且设备权限控件 disabled", async () => {
    mockBackend({ version: 2, enabled: false, devices: {} }, [DEV_B]);
    render(<SettingsPeer />);
    expect(await screen.findByText("公司 PC")).toBeInTheDocument();
    expect(screen.getByTestId("settings-peer-enabled")).not.toBeChecked();
    expect(screen.getByTestId("settings-peer-failclosed")).toBeInTheDocument();
    expect(screen.getByTestId("settings-peer-disabled-banner")).toHaveTextContent(
      "总开关未开启，以下授权暂不生效",
    );
    expect(screen.getByTestId("settings-peer-mode-dev-b-off")).toBeDisabled();
    expect(screen.getByTestId("settings-peer-mode-dev-b-observe")).toBeDisabled();
    expect(screen.getByTestId("settings-peer-mode-dev-b-control")).toBeDisabled();
  });

  it("切换总开关调用 peer_access_set({ config }) 并同步刷新通道状态", async () => {
    mockBackend({ version: 2, enabled: false, devices: {} }, [DEV_B]);
    render(<SettingsPeer />);
    const master = await screen.findByTestId("settings-peer-enabled");
    await waitFor(() => expect(master).not.toBeDisabled());
    fireEvent.click(master);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("peer_access_set", {
        config: { version: 2, enabled: true, devices: {} },
      });
    });
    await waitFor(() => {
      expect(screen.getByTestId("settings-peer-channel-status")).toHaveTextContent("已连接");
    });
  });

  it("peer_access_set 失败时 toast 报错并回滚总开关", async () => {
    mockBackend({ version: 2, enabled: false, devices: {} }, [DEV_B]);
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_access_get") return { version: 2, enabled: false, devices: {} };
      if (cmd === "peer_access_set") throw new Error("disk full");
      if (cmd === "peer_list") return currentDevices;
      if (cmd === "remote_status") return currentRemoteStatus;
      if (cmd === "agents_list") return { agents: currentLocalAgents, warnings: [] };
      return undefined;
    });
    render(<SettingsPeer />);
    const master = await screen.findByTestId("settings-peer-enabled");
    await waitFor(() => expect(master).not.toBeDisabled());
    fireEvent.click(master);
    await waitFor(() => expect(master).not.toBeChecked());
    expect(toastErrorMock).toHaveBeenCalled();
  });
});

describe("SettingsPeer — 三态权限、本机非 AGY Agent 圈定与版本兼容", () => {
  it("支持 off / observe / control 三态切换，且不含 auto_grant / allow_host_chat", async () => {
    mockBackend({ version: 2, enabled: true, devices: {} }, [DEV_B]);
    render(<SettingsPeer />);
    const observe = await screen.findByTestId("settings-peer-mode-dev-b-observe");
    await waitFor(() => expect(observe).not.toBeDisabled());
    fireEvent.click(observe);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("peer_access_set", {
        config: {
          version: 2,
          enabled: true,
          devices: {
            "dev-b": { device_name: "公司 PC", mode: "observe", agents: [] },
          },
        },
      });
    });

    const control = await screen.findByTestId("settings-peer-mode-dev-b-control");
    await waitFor(() => expect(control).not.toBeDisabled());
    fireEvent.click(control);
    await waitFor(() => {
      const calls = invokeMock.mock.calls.filter(([cmd]) => cmd === "peer_access_set");
      const last = calls[calls.length - 1]![1] as { config: PeerAccessConfigV2 };
      expect(last.config.devices["dev-b"]?.mode).toBe("control");
    });
    expect(screen.getByText(/授权卡显式批准/)).toHaveTextContent("一次性等待票");

    const off = await screen.findByTestId("settings-peer-mode-dev-b-off");
    await waitFor(() => expect(off).not.toBeDisabled());
    fireEvent.click(off);
    await waitFor(() => {
      const calls = invokeMock.mock.calls.filter(([cmd]) => cmd === "peer_access_set");
      const last = calls[calls.length - 1]![1] as { config: PeerAccessConfigV2 };
      expect(last.config.devices["dev-b"]).toBeUndefined();
    });

    expect(screen.queryByTestId("settings-peer-autogrant-dev-b")).toBeNull();
    expect(screen.queryByTestId("settings-peer-hostchat-dev-b")).toBeNull();
  });

  it("Agent 圈定通过显式作用域单选呈现，严格排除 antigravity-cli 且禁止取消最后一个 Agent 退化为全放行", async () => {
    mockBackend(
      {
        version: 2,
        enabled: true,
        devices: {
          "dev-b": { device_name: "公司 PC", mode: "control", agents: [] },
        },
      },
      [DEV_B],
    );
    render(<SettingsPeer />);
    const scopeAll = await screen.findByTestId("settings-peer-scope-dev-b-all");
    const scopeSpecific = screen.getByTestId("settings-peer-scope-dev-b-specific");
    expect(scopeAll).toBeChecked();
    expect(scopeSpecific).not.toBeChecked();
    // agents: [] 在「全部本机非 AGY 协作 Agent」作用域下不得渲染未勾选的单个复选框
    expect(screen.queryByTestId("settings-peer-agent-dev-b-kimi-code")).toBeNull();
    expect(screen.queryByTestId("settings-peer-agent-dev-b-claude-code")).toBeNull();
    expect(screen.queryByTestId("settings-peer-agent-dev-b-antigravity-cli")).toBeNull();

    // 切到「仅限指定 Agent」持久化全部本机非 AGY ID（排除 antigravity-cli）
    await waitFor(() => expect(scopeSpecific).not.toBeDisabled());
    fireEvent.click(scopeSpecific);
    await waitFor(() => {
      const calls = invokeMock.mock.calls.filter(([cmd]) => cmd === "peer_access_set");
      const last = calls[calls.length - 1]![1] as { config: PeerAccessConfigV2 };
      expect(last.config.devices["dev-b"]?.agents).toEqual(["kimi-code", "claude-code"]);
    });

    const kimi = await screen.findByTestId("settings-peer-agent-dev-b-kimi-code");
    const claude = screen.getByTestId("settings-peer-agent-dev-b-claude-code");
    expect(kimi).toBeChecked();
    expect(claude).toBeChecked();
    expect(screen.queryByTestId("settings-peer-agent-dev-b-antigravity-cli")).toBeNull();
    expect(screen.queryByTestId("settings-peer-agents-last-hint-dev-b")).toBeNull();

    // 取消勾选其中 1 个后，仅剩的 1 个 Agent 禁用并展示撤权指引，绝不持久化 agents: []
    fireEvent.click(claude);
    await waitFor(() => {
      const calls = invokeMock.mock.calls.filter(([cmd]) => cmd === "peer_access_set");
      const last = calls[calls.length - 1]![1] as { config: PeerAccessConfigV2 };
      expect(last.config.devices["dev-b"]?.agents).toEqual(["kimi-code"]);
    });

    const soleKimi = await screen.findByTestId("settings-peer-agent-dev-b-kimi-code");
    expect(soleKimi).toBeChecked();
    expect(soleKimi).toBeDisabled();
    expect(screen.getByTestId("settings-peer-agents-last-hint-dev-b")).toHaveTextContent(
      /至少保留 1 个 Agent|Keep at least 1 agent/,
    );

    const callsBeforeAttempt = invokeMock.mock.calls.filter(
      ([cmd]) => cmd === "peer_access_set",
    ).length;
    fireEvent.click(soleKimi);
    await Promise.resolve();
    const callsAfterAttempt = invokeMock.mock.calls.filter(
      ([cmd]) => cmd === "peer_access_set",
    );
    expect(callsAfterAttempt).toHaveLength(callsBeforeAttempt);
    expect(
      callsAfterAttempt.some(([, arg]) => {
        const cfg = (arg as { config: PeerAccessConfigV2 }).config;
        return cfg.devices["dev-b"]?.agents.length === 0;
      }),
    ).toBe(false);

    // 显式切回「全部本机非 AGY 协作 Agent」才保存 agents: [] 并收起复选框
    fireEvent.click(screen.getByTestId("settings-peer-scope-dev-b-all"));
    await waitFor(() => {
      const calls = invokeMock.mock.calls.filter(([cmd]) => cmd === "peer_access_set");
      const last = calls[calls.length - 1]![1] as { config: PeerAccessConfigV2 };
      expect(last.config.devices["dev-b"]?.agents).toEqual([]);
    });
    expect(screen.queryByTestId("settings-peer-agent-dev-b-kimi-code")).toBeNull();

    // 切回「不允许」彻底删除该设备授权条目
    fireEvent.click(screen.getByTestId("settings-peer-mode-dev-b-off"));
    await waitFor(() => {
      const calls = invokeMock.mock.calls.filter(([cmd]) => cmd === "peer_access_set");
      const last = calls[calls.length - 1]![1] as { config: PeerAccessConfigV2 };
      expect(last.config.devices["dev-b"]).toBeUndefined();
    });
  });

  it("本机目录为空时禁用「仅限指定 Agent」单选并展示空目录提示", async () => {
    mockBackend(
      {
        version: 2,
        enabled: true,
        devices: {
          "dev-b": { device_name: "公司 PC", mode: "observe", agents: [] },
        },
      },
      [DEV_B],
      {},
      [mkAgent("antigravity-cli", "Antigravity CLI")],
    );
    render(<SettingsPeer />);
    expect(await screen.findByTestId("settings-peer-scope-dev-b-all")).toBeChecked();
    expect(await screen.findByTestId("settings-peer-agents-empty-dev-b")).toBeInTheDocument();
    expect(screen.getByTestId("settings-peer-scope-dev-b-specific")).toBeDisabled();
  });

  it("离线已配置设备照常展示，可调整指定 Agent 并在切回 off 时删除设备条目", async () => {
    mockBackend(
      {
        version: 2,
        enabled: true,
        devices: {
          "dev-old": {
            device_name: "旧笔记本",
            mode: "observe",
            agents: ["kimi-code", "claude-code"],
          },
        },
      },
      [DEV_B],
    );
    render(<SettingsPeer />);
    expect(await screen.findByText("旧笔记本")).toBeInTheDocument();
    expect(screen.getByTestId("settings-peer-online-dev-old")).toHaveTextContent(/离线|Offline/);
    expect(screen.getByTestId("settings-peer-scope-dev-old-specific")).toBeChecked();
    const claude = await screen.findByTestId("settings-peer-agent-dev-old-claude-code");
    expect(claude).toBeChecked();
    fireEvent.click(claude);
    await waitFor(() => {
      const calls = invokeMock.mock.calls.filter(([cmd]) => cmd === "peer_access_set");
      const last = calls[calls.length - 1]![1] as { config: PeerAccessConfigV2 };
      expect(last.config.devices["dev-old"]?.agents).toEqual(["kimi-code"]);
    });

    // 仅剩最后 1 个 kimi-code 时禁用，不会误把空数组写回造成全放行
    const kimi = await screen.findByTestId("settings-peer-agent-dev-old-kimi-code");
    expect(kimi).toBeChecked();
    expect(kimi).toBeDisabled();

    fireEvent.click(await screen.findByTestId("settings-peer-mode-dev-old-off"));
    await waitFor(() => {
      const calls = invokeMock.mock.calls.filter(([cmd]) => cmd === "peer_access_set");
      const last = calls[calls.length - 1]![1] as { config: PeerAccessConfigV2 };
      expect(last.config.devices["dev-old"]).toBeUndefined();
    });
  });

  it("版本不兼容设备显示升级提示并禁用 observe/control 与 Agent 作用域/选项设置", async () => {
    mockBackend(
      {
        version: 2,
        enabled: true,
        devices: {
          "dev-v1": { device_name: "旧端", mode: "control", agents: ["kimi-code", "claude-code"] },
        },
      },
      [
        {
          device_id: "dev-v1",
          device_name: "旧端",
          online: true,
          protocol_v: 1,
          incompatible_version: true,
          last_seen_ms: 1000,
        },
      ],
    );
    render(<SettingsPeer />);
    expect(await screen.findByTestId("settings-peer-incompatible-dev-v1")).toHaveTextContent(
      "对端版本过旧，请升级至最新版",
    );
    expect(screen.getByTestId("settings-peer-mode-dev-v1-observe")).toBeDisabled();
    expect(screen.getByTestId("settings-peer-mode-dev-v1-control")).toBeDisabled();
    expect(screen.getByTestId("settings-peer-scope-dev-v1-all")).toBeDisabled();
    expect(screen.getByTestId("settings-peer-scope-dev-v1-specific")).toBeDisabled();
    expect(screen.getByTestId("settings-peer-agent-dev-v1-kimi-code")).toBeDisabled();
    // 仍允许切回 off 撤权
    expect(screen.getByTestId("settings-peer-mode-dev-v1-off")).not.toBeDisabled();
  });

  it("P2-FE-7 (#1a): 已保存的未安装 Agent ID 在 specific 模式下照常渲染可见、不崩溃且绝不退化为 []", async () => {
    mockBackend(
      {
        version: 2,
        enabled: true,
        devices: {
          "dev-b": {
            device_name: "公司 PC",
            mode: "control",
            agents: ["legacy-removed-agent"],
          },
        },
      },
      [DEV_B],
      {},
      [mkAgent("kimi-code", "Kimi Code"), mkAgent("antigravity-cli", "Antigravity CLI")],
    );
    render(<SettingsPeer />);
    expect(await screen.findByTestId("settings-peer-scope-dev-b-specific")).toBeChecked();
    expect(screen.getByTestId("settings-peer-scope-dev-b-all")).not.toBeChecked();

    const uninstalledCheckbox = await screen.findByTestId(
      "settings-peer-agent-dev-b-legacy-removed-agent",
    );
    expect(uninstalledCheckbox).toBeChecked();
    expect(uninstalledCheckbox).toBeDisabled();
    expect(screen.getByText("legacy-removed-agent")).toBeInTheDocument();
    expect(screen.getByTestId("settings-peer-agents-last-hint-dev-b")).toBeInTheDocument();
    // 渲染与读取期间绝不写入 peer_access_set 退化为 []
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "peer_access_set")).toBe(false);

    // 勾选本机已安装的 kimi-code 后，两个选项均可交互，取消勾选未安装项后仅保留 kimi-code
    const kimi = screen.getByTestId("settings-peer-agent-dev-b-kimi-code");
    expect(kimi).not.toBeChecked();
    fireEvent.click(kimi);
    await waitFor(() => {
      const calls = invokeMock.mock.calls.filter(([cmd]) => cmd === "peer_access_set");
      const last = calls[calls.length - 1]![1] as { config: PeerAccessConfigV2 };
      expect(last.config.devices["dev-b"]?.agents).toEqual([
        "legacy-removed-agent",
        "kimi-code",
      ]);
    });

    await waitFor(() => expect(uninstalledCheckbox).not.toBeDisabled());
    fireEvent.click(uninstalledCheckbox);
    await waitFor(() => {
      const calls = invokeMock.mock.calls.filter(([cmd]) => cmd === "peer_access_set");
      const last = calls[calls.length - 1]![1] as { config: PeerAccessConfigV2 };
      expect(last.config.devices["dev-b"]?.agents).toEqual(["kimi-code"]);
    });
  });

  it("P2-FE-7 (#1b): 触发 onToggleAgent 最后一个 Agent 防护（纯函数与组件事件路径）拒绝 agents: [] 并弹出 agentsLastCannotUncheck 警告 toast", async () => {
    // 1. 纯辅助函数单测：取消最后一个合法 Agent 返回 last_agent；terminal_only 拒收
    expect(resolveToggledPeerAgents(["kimi-code"], "kimi-code", false)).toEqual({
      ok: false,
      reason: "last_agent",
    });
    expect(resolveToggledPeerAgents(["kimi-code", "antigravity-cli"], "kimi-code", false)).toEqual({
      ok: false,
      reason: "last_agent",
    });
    expect(resolveToggledPeerAgents(["kimi-code"], "antigravity-cli", true)).toEqual({
      ok: false,
      reason: "terminal_only",
    });
    expect(resolveToggledPeerAgents(["kimi-code", "claude-code"], "claude-code", false)).toEqual({
      ok: true,
      agents: ["kimi-code"],
    });

    // 2. 组件路径：绕过 DOM disabled 属性直接触发最后一个已选复选框的变更，验证 onToggleAgent 拒写并弹警告 toast
    toastWarningMock.mockClear();
    mockBackend(
      {
        version: 2,
        enabled: true,
        devices: {
          "dev-b": { device_name: "公司 PC", mode: "control", agents: ["kimi-code"] },
        },
      },
      [DEV_B],
    );
    render(<SettingsPeer />);
    const soleKimi = (await screen.findByTestId(
      "settings-peer-agent-dev-b-kimi-code",
    )) as HTMLInputElement;
    expect(soleKimi).toBeChecked();
    expect(soleKimi).toBeDisabled();

    // 模拟外部/竞态绕过 disabled 触发 onChange(checked=false)
    soleKimi.removeAttribute("disabled");
    fireEvent.click(soleKimi);
    await Promise.resolve();

    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "peer_access_set")).toBe(false);
    expect(toastWarningMock).toHaveBeenCalledWith(
      expect.stringMatching(/至少保留 1 个 Agent|Keep at least 1 agent/),
    );
  });
});

describe("SettingsPeer — 竞态保护、设备名清洗与错误提示", () => {
  it("异步 peer_list 晚到时不覆盖 peerSync 已推送的实时设备更新", async () => {
    let resolvePeerList!: (list: PeerInfoV2[]) => void;
    mockBackend({ version: 2, enabled: true, devices: {} }, []);
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_access_get") return { version: 2, enabled: true, devices: {} };
      if (cmd === "peer_list") {
        return new Promise<PeerInfoV2[]>((resolve) => {
          resolvePeerList = resolve;
        });
      }
      if (cmd === "remote_status") return currentRemoteStatus;
      if (cmd === "agents_list") return { agents: currentLocalAgents, warnings: [] };
      return undefined;
    });

    render(<SettingsPeer />);
    await waitFor(() => expect(resolvePeerList).toBeTypeOf("function"));

    // 挂载期间收到 peerSync 实时设备更新
    act(() => {
      __seedPeerDeviceForTest({
        device_id: "dev-live",
        device_name: "实时新设备",
        online: true,
        protocol_v: 2,
        incompatible_version: false,
        last_seen_ms: 2000,
      });
    });
    expect(screen.getByText("实时新设备")).toBeInTheDocument();

    // 晚到的旧 peer_list（空列表）不得覆盖实时设备
    await act(async () => {
      resolvePeerList([]);
      await Promise.resolve();
    });
    expect(screen.getByText("实时新设备")).toBeInTheDocument();
  });

  it("空名 / 控制字符名过结构清洗并回落 device_id", async () => {
    mockBackend({ version: 2, enabled: false, devices: {} }, [
      {
        device_id: "dev-b",
        device_name: "\u200B\u202E",
        online: true,
        protocol_v: 2,
        incompatible_version: false,
        last_seen_ms: 1,
      },
      {
        device_id: "dev-c",
        device_name: "公\u0001司\u202E PC",
        online: true,
        protocol_v: 2,
        incompatible_version: false,
        last_seen_ms: 1,
      },
    ]);
    render(<SettingsPeer />);
    expect(await screen.findByText("dev-b")).toBeInTheDocument();
    expect(screen.getByText("公司 PC")).toBeInTheDocument();
  });

  it("初始读取失败时 toast 报错", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_access_get" || cmd === "peer_list") throw new Error("ipc down");
      if (cmd === "agents_list") return { agents: [], warnings: [] };
      return undefined;
    });
    render(<SettingsPeer />);
    await waitFor(() => expect(toastErrorMock).toHaveBeenCalled());
    expect(toastErrorMock.mock.calls.flat().join(" ")).toContain("读取跨机协同配置失败");
  });

  it("PR #223 Round-2 #15: 晚到的初始 remote_status 与保存后旧 remote_status 不得覆盖实时 remote:status 事件", async () => {
    let remoteStatusHandler: ((e: { payload: RemoteStatus }) => void) | null = null;
    listenMock.mockImplementation(async (event: string, handler: (e: { payload: unknown }) => void) => {
      if (event === "remote:status") {
        remoteStatusHandler = handler as (e: { payload: RemoteStatus }) => void;
      }
      return () => {};
    });

    const resolvers: Array<(s: RemoteStatus) => void> = [];
    mockBackend({ version: 2, enabled: false, devices: {} }, [DEV_B]);
    invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === "peer_access_get") {
        return { version: 2, enabled: currentConfig.enabled, devices: { ...currentConfig.devices } };
      }
      if (cmd === "peer_access_set") {
        currentConfig = (args as { config: PeerAccessConfigV2 }).config;
        return undefined;
      }
      if (cmd === "peer_list") return currentDevices;
      if (cmd === "agents_list") return { agents: currentLocalAgents, warnings: [] };
      if (cmd === "remote_status") {
        return new Promise<RemoteStatus>((resolve) => {
          resolvers.push(resolve);
        });
      }
      return undefined;
    });

    render(<SettingsPeer />);
    await waitFor(() => expect(resolvers.length).toBe(1));
    await waitFor(() => expect(remoteStatusHandler).toBeTypeOf("function"));

    // 1. 挂载初始 remote_status 在飞期间收到实时 remote:status(online)
    act(() => {
      remoteStatusHandler!({
        payload: {
          ...currentRemoteStatus,
          peer_enabled: true,
          running: true,
          connected: true,
          status: "online",
          transport: "online",
        },
      });
    });
    expect(screen.getByTestId("settings-peer-channel-status")).toHaveTextContent("已连接");

    // 2. 初始陈旧 remote_status 随后落定为 offline → 不得覆盖实时 online 状态
    await act(async () => {
      resolvers[0]!({
        ...currentRemoteStatus,
        peer_enabled: false,
        running: false,
        connected: false,
        status: "offline",
        transport: "offline",
      });
      await Promise.resolve();
    });
    expect(screen.getByTestId("settings-peer-channel-status")).toHaveTextContent("已连接");

    // 3. 保存切换总开关触发第 2 次 remote_status（挂起中），期间又收到更新的 live 事件(auth_failed)
    const master = await screen.findByTestId("settings-peer-enabled");
    await waitFor(() => expect(master).not.toBeDisabled());
    fireEvent.click(master);
    await waitFor(() => expect(resolvers.length).toBe(2));

    act(() => {
      remoteStatusHandler!({
        payload: {
          ...currentRemoteStatus,
          peer_enabled: true,
          running: true,
          connected: false,
          status: "auth_failed",
          transport: "auth_failed",
        },
      });
    });
    expect(screen.getByTestId("settings-peer-channel-status")).toHaveTextContent(/鉴权失败|Auth failed/);

    // 4. 保存后的陈旧 remote_status 落定为 connecting → 不得覆盖较新的 live 事件
    await act(async () => {
      resolvers[1]!({
        ...currentRemoteStatus,
        peer_enabled: true,
        running: true,
        connected: false,
        status: "connecting",
        transport: "connecting",
      });
      await Promise.resolve();
    });
    expect(screen.getByTestId("settings-peer-channel-status")).toHaveTextContent(/鉴权失败|Auth failed/);
  });

  it("PR #223 Round-3 #13: 必须在 remote:status listen 注册完成之后再发起初始 remote_status 查询，且在途期间 live 事件胜出", async () => {
    let resolveListen!: (unlisten: () => void) => void;
    let remoteStatusHandler: ((e: { payload: RemoteStatus }) => void) | null = null;
    listenMock.mockImplementation((event: string, handler: (e: { payload: unknown }) => void) => {
      if (event === "remote:status") {
        remoteStatusHandler = handler as (e: { payload: RemoteStatus }) => void;
        return new Promise<() => void>((resolve) => {
          resolveListen = resolve;
        });
      }
      return Promise.resolve(() => {});
    });

    let resolveStatus!: (s: RemoteStatus) => void;
    mockBackend({ version: 2, enabled: false, devices: {} }, [DEV_B]);
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_access_get") return { version: 2, enabled: false, devices: {} };
      if (cmd === "peer_list") return [DEV_B];
      if (cmd === "agents_list") return { agents: currentLocalAgents, warnings: [] };
      if (cmd === "remote_status") {
        return new Promise<RemoteStatus>((resolve) => {
          resolveStatus = resolve;
        });
      }
      return undefined;
    });

    render(<SettingsPeer />);
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });
    // listen 未落定前不得提前发出 remote_status 查询
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "remote_status")).toBe(false);

    // listen 落定后才发起一次 remote_status 查询
    await act(async () => {
      resolveListen(() => {});
      await Promise.resolve();
    });
    await waitFor(() => expect(resolveStatus).toBeTypeOf("function"));
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "remote_status")).toHaveLength(1);

    // remote_status 在飞期间收到实时 remote:status(online)
    act(() => {
      remoteStatusHandler!({
        payload: {
          ...currentRemoteStatus,
          peer_enabled: true,
          running: true,
          connected: true,
          status: "online",
          transport: "online",
        },
      });
    });
    expect(screen.getByTestId("settings-peer-channel-status")).toHaveTextContent("已连接");

    // 迟到的旧 remote_status(offline) 被单调版本号拒绝，live 状态保持
    await act(async () => {
      resolveStatus({
        ...currentRemoteStatus,
        peer_enabled: false,
        running: false,
        connected: false,
        status: "offline",
        transport: "offline",
      });
      await Promise.resolve();
    });
    expect(screen.getByTestId("settings-peer-channel-status")).toHaveTextContent("已连接");
  });

  it("PR #223 Round-3 #13 P2: listen('remote:status') 尚未落定即卸载时调用 unlisten() 且零 remote_status 查询", async () => {
    let resolveListen!: (unlisten: () => void) => void;
    const unlistenSpy = vi.fn();
    listenMock.mockImplementation((event: string) => {
      if (event === "remote:status") {
        return new Promise<() => void>((resolve) => {
          resolveListen = resolve;
        });
      }
      return Promise.resolve(() => {});
    });

    mockBackend({ version: 2, enabled: false, devices: {} }, [DEV_B]);
    const { unmount } = render(<SettingsPeer />);
    await waitFor(() => expect(resolveListen).toBeTypeOf("function"));
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "remote_status")).toBe(false);

    unmount();
    await act(async () => {
      resolveListen(unlistenSpy);
      await Promise.resolve();
    });

    expect(unlistenSpy).toHaveBeenCalledTimes(1);
    expect(invokeMock.mock.calls.some(([cmd]) => cmd === "remote_status")).toBe(false);
  });
});
