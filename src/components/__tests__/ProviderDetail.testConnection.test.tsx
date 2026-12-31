// ProviderDetail「测试连接」按钮(2026-10-20 批次一 Task 7)—— 组件级
// 回归锁:
//   1. 六态映射(status → i18n 文案):ok / auth / http_status(拆 code)/
//      timeout / network / skipped_oauth;
//   2. 禁用条件:条目未落库(!existsInLibrary)→ 按钮禁用;
//   3. OAuth provider 未登录 → 按钮禁用 + 直接显示「请先登录」,
//      **且不发任何请求**(invoke 计数为 0);
//   4. 预检类失败(零网络,error = model_fetch_* 哨兵)→ 复用模型发现
//      那套 reason 文案(比笼统「网络不可达」可诊断)。
//
// 组件是纯展示件(副作用只有一次 invoke),故直接渲染 ProviderDetail,
// 不经 SettingsModels 壳。

import { describe, it, expect, beforeEach } from "vitest";
import { render, screen, waitFor, fireEvent } from "@testing-library/react";
import { ProviderDetail } from "../settings/models/ProviderDetail";
import type { ProviderDraft } from "../settings/models/providerDraft";
import { invokeMock } from "../../test/setup";
import { __resetOAuthStatesForTests } from "../../lib/oauthStates";

function draft(overrides: Partial<ProviderDraft> = {}): ProviderDraft {
  return {
    id: "p_test0001",
    name: "Test Provider",
    apiKey: "",
    authKind: "api_key",
    preset_id: null,
    chat: {
      base_url: "https://api.example.com/v1",
      reasoning_model: null,
      thinking: "auto",
      max_context_messages: 50,
    },
    anthropic: null,
    openai: null,
    models: [{ id: "m1", enabled: true, vision: "auto" }],
    ...overrides,
  };
}

function renderDetail(overrides: Partial<Parameters<typeof ProviderDetail>[0]> = {}) {
  const props = {
    draft: draft(),
    saving: false,
    fetching: false,
    showKey: false,
    modelsFetchedAt: null,
    modelsFetchError: null,
    oauthStatus: null,
    oauthBusy: false,
    oauthNeedsSave: false,
    existsInLibrary: true,
    paidAccess: true,
    builtinThinkingAvailable: true,
    onDraftChange: () => {},
    onAuthKindChange: () => {},
    onApiKeyEdit: () => {},
    onToggleShowKey: () => {},
    onRefreshModels: () => {},
    onOAuthLogin: () => {},
    onOAuthCancel: () => {},
    onOAuthLogout: () => {},
    onSave: () => {},
    onDelete: () => {},
    ...overrides,
  };
  return render(<ProviderDetail {...props} />);
}

/** 取该命令的调用次数(「不发请求」断言用)。 */
function testConnectionCalls(): number {
  return invokeMock.mock.calls.filter(
    (c) => c[0] === "model_provider_test_connection",
  ).length;
}

beforeEach(() => {
  invokeMock.mockReset();
  __resetOAuthStatesForTests();
  invokeMock.mockImplementation((cmd: string) => {
    if (cmd === "model_provider_test_connection") {
      return Promise.resolve({ status: "ok", latency_ms: 123, error: null });
    }
    return Promise.resolve(undefined);
  });
});

describe("ProviderDetail 测试连接(2026-10-20 批次一 Task 7)", () => {
  it("点击后展示 ok 态文案(可达 · 123ms)", async () => {
    renderDetail();
    const button = await screen.findByTestId("settings-test-connection");
    expect(button.textContent).toBe("测试连接");
    fireEvent.click(button);
    await waitFor(() =>
      expect(screen.getByTestId("settings-test-connection-result").textContent).toBe(
        "可达 · 123ms",
      ),
    );
    expect(testConnectionCalls()).toBe(1);
  });

  it("auth 态:端点可达但凭据可能无效(401/403)", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "model_provider_test_connection") {
        return Promise.resolve({
          status: "auth",
          latency_ms: 42,
          error: "model_fetch_auth",
        });
      }
      return Promise.resolve(undefined);
    });
    renderDetail();
    fireEvent.click(await screen.findByTestId("settings-test-connection"));
    await waitFor(() =>
      expect(screen.getByTestId("settings-test-connection-result").textContent).toBe(
        "端点可达,凭据可能无效(401/403)",
      ),
    );
  });

  it("http_status 态:从 error 拆出 code 插值", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "model_provider_test_connection") {
        return Promise.resolve({
          status: "http_status",
          latency_ms: 42,
          error: "http_status:500",
        });
      }
      return Promise.resolve(undefined);
    });
    renderDetail();
    fireEvent.click(await screen.findByTestId("settings-test-connection"));
    await waitFor(() =>
      expect(screen.getByTestId("settings-test-connection-result").textContent).toBe(
        "端点可达,HTTP 500",
      ),
    );
  });

  it("timeout / network 两态各自文案", async () => {
    for (const [status, text] of [
      ["timeout", "连接超时"],
      ["network", "网络不可达"],
    ] as const) {
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "model_provider_test_connection") {
          return Promise.resolve({
            status,
            latency_ms: null,
            error: status === "timeout" ? "model_fetch_timeout" : "model_fetch_network",
          });
        }
        return Promise.resolve(undefined);
      });
      const { unmount } = renderDetail();
      fireEvent.click(await screen.findByTestId("settings-test-connection"));
      await waitFor(() =>
        expect(screen.getByTestId("settings-test-connection-result").textContent).toBe(
          text,
        ),
      );
      unmount();
    }
  });

  it("预检失败(零网络,error = model_fetch_missing_key)→ 复用模型发现的 reason 文案", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "model_provider_test_connection") {
        return Promise.resolve({
          status: "network",
          latency_ms: null,
          error: "model_fetch_missing_key",
        });
      }
      return Promise.resolve(undefined);
    });
    renderDetail();
    fireEvent.click(await screen.findByTestId("settings-test-connection"));
    await waitFor(() =>
      expect(screen.getByTestId("settings-test-connection-result").textContent).toBe(
        "尚未配置 API Key",
      ),
    );
  });

  // 2026-10-21(review Important #1):预检哨兵 → 徽标文案必须**逐个**对上。
  // 此前只覆盖 4 个哨兵,另外 3 个(本地读库失败 / keychain 失败 /
  // 供应商已删除)落到笼统的「网络不可达」—— 本地故障说成网络不可达是
  // **事实性错误**;not-found 还是前缀形态,集合查表匹配不到。
  it.each([
    ["model_fetch_no_endpoint", "没有可用于获取模型的端点"],
    ["model_fetch_missing_key", "尚未配置 API Key"],
    ["model_fetch_invalid_base_url", "Base URL 不合法"],
    ["model_fetch_auth_unsupported", "暂不支持该认证方式"],
    ["model_fetch_library_read_failed", "读取本地模型库失败"],
    ["model_fetch_keychain_failed", "读取系统钥匙串失败"],
    ["model_fetch_migration_read_failed", "读取本地模型库失败,请备份并修复模型库后重试"],
    ["model_fetch_migration_write_failed", "迁移本地模型库写入失败,请检查本地文件权限后重试"],
    ["model_provider_not_found:p_abc12345", "供应商尚未保存或已被删除"],
  ] as const)(
    "预检哨兵 %s → %s",
    async (error, expected) => {
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "model_provider_test_connection") {
          return Promise.resolve({
            status: "network",
            latency_ms: null,
            error,
          });
        }
        return Promise.resolve(undefined);
      });
      const { unmount } = renderDetail();
      fireEvent.click(await screen.findByTestId("settings-test-connection"));
      await waitFor(() =>
        expect(screen.getByTestId("settings-test-connection-result").textContent).toBe(
          expected,
        ),
      );
      // 本地失败类绝不显示「网络不可达」(事实性错误)。
      if (error.startsWith("model_fetch_library_read_failed") ||
          error.startsWith("model_fetch_keychain_failed") ||
          error.startsWith("model_provider_not_found:")) {
        expect(
          screen.getByTestId("settings-test-connection-result").textContent,
        ).not.toBe("网络不可达");
      }
      unmount();
    },
  );

  it("传输类失败(model_fetch_network / model_fetch_timeout)仍走六态文案,不进预检映射", async () => {
    for (const [status, error, expected] of [
      ["network", "model_fetch_network", "网络不可达"],
      ["timeout", "model_fetch_timeout", "连接超时"],
    ] as const) {
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd === "model_provider_test_connection") {
          return Promise.resolve({
            status,
            latency_ms: null,
            error,
          });
        }
        return Promise.resolve(undefined);
      });
      const { unmount } = renderDetail();
      fireEvent.click(await screen.findByTestId("settings-test-connection"));
      await waitFor(() =>
        expect(screen.getByTestId("settings-test-connection-result").textContent).toBe(
          expected,
        ),
      );
      unmount();
    }
  });

  it("条目未落库 → 按钮禁用(命令读的是库状态,未落库必然 not-found)", async () => {
    renderDetail({ existsInLibrary: false });
    const button = await screen.findByTestId("settings-test-connection");
    expect((button as HTMLButtonElement).disabled).toBe(true);
  });

  it("OAuth provider 未登录 → 按钮禁用 + 显示「请先登录」,且不发请求", async () => {
    renderDetail({
      draft: draft({ authKind: "oauth" }),
      oauthStatus: { state: "idle" } as never,
    });
    const button = await screen.findByTestId("settings-test-connection");
    expect((button as HTMLButtonElement).disabled).toBe(true);
    await waitFor(() =>
      expect(screen.getByTestId("settings-test-connection-result").textContent).toBe(
        "OAuth 未登录或已过期,请先登录",
      ),
    );
    // 关键不变量:跳过路径**零请求**。
    expect(testConnectionCalls()).toBe(0);
  });

  it("OAuth provider 已登录 → 按钮可用,点击正常发一次请求", async () => {
    renderDetail({
      draft: draft({ authKind: "oauth" }),
      oauthStatus: { state: "authorized" } as never,
    });
    const button = await screen.findByTestId("settings-test-connection");
    expect((button as HTMLButtonElement).disabled).toBe(false);
    fireEvent.click(button);
    await waitFor(() => expect(testConnectionCalls()).toBe(1));
  });

  // 2026-10-21(final fix wave · review I6):「端点不在白名单」这类
  // **再登录也修不好**的失败必须显示精确文案 —— 此前一律显示「请先登录」,
  // 用户反复登录仍不见好(死循环)。
  it("skipped_oauth 带哨兵(端点未白名单)→ 显示白名单文案,不是「请先登录」", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "model_provider_test_connection") {
        return Promise.resolve({
          status: "skipped_oauth",
          latency_ms: null,
          error: "oauth_endpoint_not_allowlisted",
        });
      }
      return Promise.resolve(undefined);
    });
    renderDetail({
      draft: draft({ authKind: "oauth" }),
      oauthStatus: { state: "authorized" } as never,
    });
    fireEvent.click(await screen.findByTestId("settings-test-connection"));
    await waitFor(() => {
      const text = screen.getByTestId("settings-test-connection-result")
        .textContent as string;
      expect(text).toContain("白名单");
      expect(text).not.toContain("请先登录");
    });
  });

  it("skipped_oauth 不带哨兵(真的没登录)→ 仍是通用「请先登录」", async () => {
    invokeMock.mockImplementation((cmd: string) => {
      if (cmd === "model_provider_test_connection") {
        return Promise.resolve({
          status: "skipped_oauth",
          latency_ms: null,
          error: null,
        });
      }
      return Promise.resolve(undefined);
    });
    renderDetail({
      draft: draft({ authKind: "oauth" }),
      oauthStatus: { state: "authorized" } as never,
    });
    fireEvent.click(await screen.findByTestId("settings-test-connection"));
    await waitFor(() =>
      expect(screen.getByTestId("settings-test-connection-result").textContent).toBe(
        "OAuth 未登录或已过期,请先登录",
      ),
    );
  });
});
