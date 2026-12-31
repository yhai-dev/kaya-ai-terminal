// OAuth 状态易失缓存的入口纪律:`refreshOAuthStatus` 只把回指本次请求、
// 且仍属于最新代际的响应落缓存;错位 / 迟到响应不写缓存也不 notify。

import { act, renderHook } from "@testing-library/react";
import { beforeEach, describe, expect, it } from "vitest";
import { invokeMock } from "../../test/setup";
import type { ProviderOAuthStatus } from "../providerOauth";
import {
  __resetOAuthStatesForTests,
  clearOAuthStatus,
  oauthStatesVersion,
  refreshOAuthStatus,
  setOAuthStatus,
  useOAuthStates,
} from "../oauthStates";

const status = (
  providerId: string,
  state: ProviderOAuthStatus["state"],
): ProviderOAuthStatus => ({
  provider_id: providerId,
  state,
  user_code: null,
  verification_url: null,
  error: null,
});

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((res) => {
    resolve = res;
  });
  return { promise, resolve };
}

beforeEach(() => {
  __resetOAuthStatesForTests();
  invokeMock.mockReset();
});

describe("refreshOAuthStatus", () => {
  it("命中请求键:落缓存 + notify", async () => {
    invokeMock.mockResolvedValue(status("p_a", "authorized"));
    const before = oauthStatesVersion();
    const st = await refreshOAuthStatus("p_a");
    expect(st?.state).toBe("authorized");
    expect(oauthStatesVersion()).toBeGreaterThan(before);
    // 只读快照也可取到(与左栏 / 状态卡同源)。
    expect(useOAuthStates).toBeTypeOf("function");
    expect(invokeMock).toHaveBeenCalledWith("provider_oauth_status", {
      providerId: "p_a",
    });
  });

  it("响应 provider_id 错位:丢弃且不写缓存、不 notify", async () => {
    invokeMock.mockResolvedValue(status("p_other", "authorized"));
    const before = oauthStatesVersion();
    const st = await refreshOAuthStatus("p_want");
    expect(st).toBeNull();
    expect(oauthStatesVersion()).toBe(before);
  });

  it("命令 reject:返回 null 且不落缓存", async () => {
    invokeMock.mockRejectedValue("provider_not_found");
    const before = oauthStatesVersion();
    expect(await refreshOAuthStatus("p_x")).toBeNull();
    expect(oauthStatesVersion()).toBe(before);
  });

  it("同 provider 的迟到旧响应不能覆盖更新的 expired 状态", async () => {
    const older = deferred<ProviderOAuthStatus>();
    const newer = deferred<ProviderOAuthStatus>();
    invokeMock
      .mockImplementationOnce(() => older.promise)
      .mockImplementationOnce(() => newer.promise);
    const { result } = renderHook(() => useOAuthStates());
    const olderRequest = refreshOAuthStatus("p_a");
    const newerRequest = refreshOAuthStatus("p_a");

    await act(async () => {
      newer.resolve(status("p_a", "expired"));
      expect(await newerRequest).toMatchObject({ state: "expired" });
    });
    const afterNewer = oauthStatesVersion();
    await act(async () => {
      older.resolve(status("p_a", "authorized"));
      expect(await olderRequest).toBeNull();
    });

    expect(result.current.p_a?.state).toBe("expired");
    expect(oauthStatesVersion()).toBe(afterNewer);
  });

  it("start 等显式状态写入会使已在途的旧读取失效", async () => {
    const pending = deferred<ProviderOAuthStatus>();
    invokeMock.mockImplementationOnce(() => pending.promise);
    const { result } = renderHook(() => useOAuthStates());
    const request = refreshOAuthStatus("p_a");
    act(() => setOAuthStatus(status("p_a", "expired")));

    await act(async () => {
      pending.resolve(status("p_a", "authorized"));
      expect(await request).toBeNull();
    });
    expect(result.current.p_a?.state).toBe("expired");
  });

  it("logout 清缓存也会使在途读取失效,旧 authorized 不得复活", async () => {
    const pending = deferred<ProviderOAuthStatus>();
    const { result } = renderHook(() => useOAuthStates());
    act(() => setOAuthStatus(status("p_a", "authorized")));
    invokeMock.mockImplementationOnce(() => pending.promise);
    const request = refreshOAuthStatus("p_a");
    act(() => clearOAuthStatus("p_a"));
    expect(result.current.p_a).toBeUndefined();

    await act(async () => {
      pending.resolve(status("p_a", "authorized"));
      expect(await request).toBeNull();
    });
    expect(result.current.p_a).toBeUndefined();
  });
});
