// ProviderGatewayStatus 组件测试(2026-10-20 批次一 Task 5,fix round 2):
// 锁住 i18n key 路径正确性 —— `useTranslation(["settings","errors"])` 配
// 默认 ns=settings,`t(\`agents.gateway.projectionReason.${r}\`)` 直达
// `settings.json` 的 `agents.gateway.projectionReason.{tail}` 节点。前
// 轮 review 抓到 ProviderGatewayStatus.tsx:141 把 `settings.` 前缀写两
// 遍,react-i18next 找不到节点会把 key 整串回显 —— 本测试用 negative
// 断言锁定「绝不出现 `settings.agents` 或 raw `projectionReason.<reason>`
// 串」。
//
// 该组件在测试期间需要清掉 oauthStates 模块级缓存(useOAuthStates 订阅),
// 否则跨用例残留会让 OAuth 卡分支误触发。

import { describe, it, expect, beforeEach, afterEach } from "vitest";
import { act, render, waitFor, screen } from "@testing-library/react";
import { ProviderGatewayStatus } from "../settings/models/ProviderGatewayStatus";
import { useStore } from "../../lib/store";
import type { ModelProvider } from "../../lib/modelLibrary";
import type { GatewayStatus } from "../../lib/gateway";
import { invokeMock, setTestLocale } from "../../test/setup";
import { __resetOAuthStatesForTests, setOAuthStatus } from "../../lib/oauthStates";

/**
 * `gateway_get_status` 全量夹具(2026-10-21 review Minor #6):此前六处
 * 各自手写响应体,`upstream_timeouts` / `upstream_stream_errors` 等必填
 * 字段缺省 —— 组件将来读这两个字段会静默拿到 undefined,测试却依然绿。
 * 工厂给出**完整**响应骨架,各用例只覆写自己关心的字段。
 */
function gatewayStatusFixture(
  overrides: Partial<GatewayStatus> = {},
): GatewayStatus {
  return {
    enabled: true,
    running: true,
    port: 19737,
    blocked_by: null,
    claude_direct: false,
    scrub_level: "balanced",
    strict_unknown: false,
    tokenized_requests: 0,
    warned_events: 0,
    unknown_paths: 0,
    catalog: [],
    projection_diag: [],
    upstream_timeouts: 0,
    upstream_stream_errors: 0,
    ...overrides,
  };
}

beforeEach(() => {
  invokeMock.mockReset();
  // 跨用例残留会让 oauthStates 误触发 OAuth 卡分支;ProviderGatewayStatus
  // 整体隐藏路径见模块头注释。
  __resetOAuthStatesForTests();
});

// 文件级 locale 复位:末尾用例会切到 en,不复原会污染后续文件(全局状态)。
afterEach(() => {
  setTestLocale("zh-CN");
});

describe("ProviderGatewayStatus", () => {
  it("projection_diag 命中时渲染本地化 reason label(锁 snake_case i18n key 直达)", async () => {
    // mock gateway_get_status:claude-code 有 excluded 包含该 provider。
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "gateway_get_status") {
        return Promise.resolve(
          gatewayStatusFixture({
            projection_diag: [
              {
                agent_id: "claude-code",
                included: 1, included_by_provider: { p_test: 1 },
                excluded: [
                  {
                    provider_id: "p_test",
                    provider_name: "MiniMax",
                    model_id: "m1",
                    reason: "credential_not_ready",
                  },
                ],
                authoritative: true,
              },
              { agent_id: "kimi-code", included: 0, included_by_provider: { p_test: 0 }, excluded: [], authoritative: true },
              { agent_id: "opencode", included: 0, included_by_provider: { p_test: 0 }, excluded: [], authoritative: true },
              { agent_id: "codex", included: 0, included_by_provider: { p_test: 0 }, excluded: [], authoritative: true },
            ],
          }),
        );
      }
      return Promise.resolve(undefined);
    });

    render(
      <ProviderGatewayStatus providerId="p_test" existsInLibrary={true} />,
    );

    // 区块 testid 可见(等 effect 跑完拉 status)
    await waitFor(() =>
      expect(
        screen.getByTestId("settings-provider-gateway-status"),
      ).toBeTruthy(),
    );

    const list = screen.getByTestId("settings-provider-gateway-status");

    // 正面断言:本地化文案出现(由 `settings.json` 的
    // `agents.gateway.projectionReason.credential_not_ready` 翻译)。
    expect(list.textContent).toContain("凭据未就绪");

    // 负面断言(防 `settings.agents` 前缀误写导致的 raw key 回退):
    //   1. 不含 `settings.agents` 字符串(t 找不到节点时把整段 key 写回);
    //   2. 不含 raw `projectionReason.credential_not_ready` 串。
    expect(list.textContent).not.toContain("settings.agents");
    expect(list.textContent).not.toContain("projectionReason.credential_not_ready");
  });

  it("projection_diag 缺失时:卡仍渲染(标题 + 卡内附加内容),但诊断明细不渲染", () => {
    // 2026-10-21 review Minor #3:卡不再整体自隐 —— 「测试连接」入口与本
    // 卡同卡(spec §9),卡整体消失会让按钮变成没有标题的孤儿行。隐藏的
    // 只是**诊断明细**(读不到 status 时没有信息量)。
    invokeMock.mockImplementation(() => Promise.resolve(undefined));
    const { container } = render(
      <ProviderGatewayStatus providerId="p_test" existsInLibrary={true}>
        <button data-testid="settings-test-connection">测试连接</button>
      </ProviderGatewayStatus>,
    );
    // 卡在(标题 + 附加内容在)
    expect(
      container.querySelector('[data-testid="settings-provider-gateway-status"]'),
    ).not.toBeNull();
    expect(
      screen.getByTestId("settings-test-connection"),
    ).toBeTruthy();
    // 但诊断明细(四个 agent 的列表)不渲染
    expect(
      container.querySelector(".settings-provider-gateway-status-list"),
    ).toBeNull();
  });

  it("条目未落库时:卡渲染但诊断明细不渲染(未落库条目在投影里查不到)", async () => {
    // 未落库条目在 projection_diag 里查不到 → 会被算成「四个 agent 全部
    // 已接入」(假象),故明细只在已落库时渲染。
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "gateway_get_status") {
        return Promise.resolve(gatewayStatusFixture());
      }
      return Promise.resolve(undefined);
    });
    const { container } = render(
      <ProviderGatewayStatus providerId="p_test" existsInLibrary={false} />,
    );
    await waitFor(() =>
      expect(
        screen.getByTestId("settings-provider-gateway-status"),
      ).toBeTruthy(),
    );
    expect(
      container.querySelector(".settings-provider-gateway-status-list"),
    ).toBeNull();
  });

  // ── 2026-10-21 final fix wave · review I1 ──────────────────────────
  it("authoritative=false(网关未运行):渲染中性态,不渲染「已接入」也不渲染「凭据未就绪」", async () => {
    // 回归:凭据状态**从未被检查**时,UI 不得断言「凭据未就绪」,也不得把
    // 「没记排除」读成「已接入」。
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "gateway_get_status") {
        return Promise.resolve(
          gatewayStatusFixture({
            enabled: false,
            running: false,
            port: null,
            projection_diag: [
              {
                agent_id: "claude-code",
                included: 0, included_by_provider: { p_test: 0 },
                excluded: [],
                authoritative: false,
              },
              {
                agent_id: "kimi-code",
                included: 0, included_by_provider: { p_test: 0 },
                excluded: [],
                authoritative: false,
              },
            ],
          }),
        );
      }
      return Promise.resolve(undefined);
    });
    render(<ProviderGatewayStatus providerId="p_test" existsInLibrary={true} />);
    await waitFor(() =>
      expect(
        screen.getByTestId("settings-provider-gateway-status-unknown"),
      ).toBeTruthy(),
    );
    const card = screen.getByTestId("settings-provider-gateway-status");
    expect(card.textContent).toContain("接入状态未知");
    expect(card.textContent).not.toContain("已接入");
    expect(card.textContent).not.toContain("凭据未就绪");
  });

  it("authoritative=false 时:即使 excluded 非空也不渲染「凭据未就绪」原因", async () => {
    // 权威性缺失时整段排除结论不可信(诊断可能来自旧快照)—— 只给中性态。
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "gateway_get_status") {
        return Promise.resolve(
          gatewayStatusFixture({
            enabled: false,
            running: false,
            port: null,
            projection_diag: [
              {
                agent_id: "claude-code",
                included: 0, included_by_provider: { p_test: 0 },
                excluded: [
                  {
                    provider_id: "p_test",
                    provider_name: "MiniMax",
                    model_id: "m1",
                    reason: "credential_not_ready",
                  },
                ],
                authoritative: false,
              },
            ],
          }),
        );
      }
      return Promise.resolve(undefined);
    });
    render(<ProviderGatewayStatus providerId="p_test" existsInLibrary={true} />);
    await waitFor(() =>
      expect(
        screen.getByTestId("settings-provider-gateway-status-unknown"),
      ).toBeTruthy(),
    );
    const card = screen.getByTestId("settings-provider-gateway-status");
    expect(card.textContent).not.toContain("凭据未就绪");
    expect(card.textContent).not.toContain("已接入");
  });

  // ── 2026-10-21 final fix wave · review I2 ──────────────────────────
  it("无该 agent 的诊断条目(从未评估):整行省略,不渲染「已接入」", async () => {
    // 回归:agent 无绑定 → sync 跳过 → projection_diag 里没有它的条目。
    // 旧实现把「查不到条目」当成「0 条排除」→ 渲染「已接入」(假象)。
    // 修法(review I2 允许的两种之一):整行省略 —— 从未评估既不是
    // 「已接入」也不是「未接入」。
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "gateway_get_status") {
        return Promise.resolve(
          gatewayStatusFixture({
            projection_diag: [
              {
                agent_id: "claude-code",
                included: 2, included_by_provider: { p_test: 2 },
                excluded: [],
                authoritative: true,
              },
              {
                agent_id: "kimi-code",
                included: 0, included_by_provider: { p_test: 0 },
                excluded: [
                  {
                    provider_id: "p_test",
                    provider_name: "MiniMax",
                    model_id: "m1",
                    reason: "credential_not_ready",
                  },
                ],
                authoritative: true,
              },
            ],
          }),
        );
      }
      return Promise.resolve(undefined);
    });
    render(<ProviderGatewayStatus providerId="p_test" existsInLibrary={true} />);
    await waitFor(() =>
      expect(
        screen.getByTestId("settings-provider-gateway-status-claude-code"),
      ).toBeTruthy(),
    );
    // 评估过且全部接入的 agent:「已接入」(included > 0 + 无排除)。
    expect(
      screen.getByTestId("settings-provider-gateway-status-claude-code")
        .textContent,
    ).toContain("已接入");
    // 评估过但被排除的 agent:「未接入 + 原因」。
    expect(
      screen.getByTestId("settings-provider-gateway-status-kimi-code")
        .textContent,
    ).toContain("未接入");
    // 从未评估的 agent(opencode / codex 无条目):整行不存在,绝不渲染
    // 「已接入」。
    expect(
      screen.queryByTestId("settings-provider-gateway-status-opencode"),
    ).toBeNull();
    expect(
      screen.queryByTestId("settings-provider-gateway-status-codex"),
    ).toBeNull();
    const card = screen.getByTestId("settings-provider-gateway-status");
    expect(card.textContent).not.toContain("OpenCode");
  });

  it("评估过但 included=0(该 provider 无模型):不渲染「已接入」", async () => {
    // 「0 条排除」+「没有任何候选」→ 说「已接入」是假的(review I2 的
    // hasInclusion 闸)。
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "gateway_get_status") {
        return Promise.resolve(
          gatewayStatusFixture({
            projection_diag: [
              {
                agent_id: "claude-code",
                included: 0, included_by_provider: { p_test: 0 },
                excluded: [],
                authoritative: true,
              },
            ],
          }),
        );
      }
      return Promise.resolve(undefined);
    });
    render(<ProviderGatewayStatus providerId="p_test" existsInLibrary={true} />);
    await waitFor(() =>
      expect(
        screen.getByTestId("settings-provider-gateway-status-claude-code"),
      ).toBeTruthy(),
    );
    const row = screen.getByTestId(
      "settings-provider-gateway-status-claude-code",
    );
    expect(row.textContent).toContain("无可用模型");
    expect(row.textContent).not.toContain("已接入");
  });

  it("en locale:未接入原因的括号与分隔符不串 CJK 标点", async () => {
    // 2026-10-21 review Minor:摘要此前硬编码全角括号与「、」,en 界面下
    // 串味。括号 / 分隔符进 i18n 模板后,这里锁 en 形态。
    setTestLocale("en");
    invokeMock.mockResolvedValue(
      gatewayStatusFixture({
        projection_diag: [
          {
            agent_id: "claude-code",
            included: 1,
            included_by_provider: { p_test: 1 },
            excluded: [
              {
                provider_id: "p_test",
                provider_name: "MiniMax",
                model_id: "m1",
                reason: "credential_not_ready",
              },
              {
                provider_id: "p_test",
                provider_name: "MiniMax",
                model_id: "m2",
                reason: "model_disabled",
              },
            ],
            authoritative: true,
          },
        ],
      }),
    );
    render(<ProviderGatewayStatus providerId="p_test" existsInLibrary />);
    const row = await waitFor(() =>
      screen.getByTestId("settings-provider-gateway-status-claude-code"),
    );
    expect(row.textContent).toContain(
      "(Credentials not ready, Model disabled)",
    );
    expect(row.textContent).not.toContain("、");
    expect(row.textContent).not.toContain("（");
  });
});

it("同一供应商配置和 OAuth 状态改变后刷新投影诊断", async () => {
  const provider = { id: "p_live", name: "Live", models: [] } as unknown as ModelProvider;
  useStore.setState({ modelLibraryProviders: [provider] });
  let reason = "credential_not_ready";
  invokeMock.mockImplementation(async (cmd: string) => cmd === "gateway_get_status" ? {
    projection_diag: [{ agent_id: "codex", included: 0, included_by_provider: { p_test: 0 }, authoritative: true,
      excluded: [{ provider_id: "p_live", provider_name: "Live", model_id: "m", reason }] }],
  } : undefined);
  render(<ProviderGatewayStatus providerId="p_live" existsInLibrary />);
  await waitFor(() => expect(screen.getByTestId("settings-provider-gateway-status-codex").textContent).toContain("凭据未就绪"));
  reason = "protocol_incompatible";
  act(() => useStore.setState({ modelLibraryProviders: [{ ...provider, name: "Updated" }] }));
  await waitFor(() => expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "gateway_get_status")).toHaveLength(2));
  act(() => setOAuthStatus({ provider_id: "p_live", state: "authorized", user_code: null, verification_url: null, error: null }));
  await waitFor(() => expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "gateway_get_status")).toHaveLength(3));
  useStore.setState({ modelLibraryProviders: [] });
});

it("同供应商刷新保留诊断,切换供应商不显示旧诊断", async () => {
  const provider = { id: "p_live", name: "Live", models: [] } as unknown as ModelProvider;
  useStore.setState({ modelLibraryProviders: [provider] });
  const response = {
    projection_diag: [{ agent_id: "codex", included: 0, included_by_provider: { p_test: 0 }, authoritative: true,
      excluded: [{ provider_id: "p_live", provider_name: "Live", model_id: "m", reason: "credential_not_ready" }] }],
  };
  let release!: (value: typeof response) => void;
  invokeMock.mockImplementation(async (cmd: string) => cmd === "gateway_get_status" ? response : undefined);
  const view = render(<ProviderGatewayStatus providerId="p_live" existsInLibrary />);
  await waitFor(() => expect(screen.getByTestId("settings-provider-gateway-status-codex").textContent).toContain("凭据未就绪"));
  invokeMock.mockImplementation((cmd: string) => cmd === "gateway_get_status"
    ? new Promise<typeof response>((resolve) => { release = resolve; }) : Promise.resolve(undefined));
  act(() => useStore.setState({ modelLibraryProviders: [{ ...provider, name: "Updated" }] }));
  await waitFor(() => expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "gateway_get_status")).toHaveLength(2));
  expect(screen.getByTestId("settings-provider-gateway-status-codex").textContent).toContain("凭据未就绪");
  const resolveOld = release;
  view.rerender(<ProviderGatewayStatus providerId="p_other" existsInLibrary />);
  expect(screen.queryByTestId("settings-provider-gateway-status-codex")).toBeNull();
  await act(async () => resolveOld(response));
  expect(screen.queryByTestId("settings-provider-gateway-status-codex")).toBeNull();
  await act(async () => release({ projection_diag: [] }));
  useStore.setState({ modelLibraryProviders: [] });
});

it.each([{}, { p_a: 1 }])("不把其它供应商的全局入选计数当作当前接入: %j", async (counts) => {
  invokeMock.mockResolvedValue({ projection_diag: [{ agent_id: "codex", included: 1,
    included_by_provider: counts, excluded: [], authoritative: true }] });
  render(<ProviderGatewayStatus providerId="p_b" existsInLibrary />);
  await waitFor(() => expect(screen.getByTestId("settings-provider-gateway-status-codex").textContent).toContain("无可用模型"));
});

it("旧诊断缺供应商计数时显示未知,不猜已接入", async () => {
  invokeMock.mockResolvedValue({ projection_diag: [{ agent_id: "codex", included: 1,
    excluded: [], authoritative: true }] });
  render(<ProviderGatewayStatus providerId="p_b" existsInLibrary />);
  await waitFor(() => expect(screen.getByTestId("settings-provider-gateway-status-unknown")).toBeTruthy());
  expect(screen.queryByTestId("settings-provider-gateway-status-codex")).toBeNull();
});
