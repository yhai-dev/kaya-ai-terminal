// Round-130: auth store 单测
import { describe, it, expect, vi, beforeEach } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(),
}));

// login-failed / login-external listener 动态 import("./toast") —— mock 掉
// 以断言 toast 调用且不触达真实 DOM。
vi.mock("../toast", () => ({
  showToast: vi.fn(),
}));

import { isNeverExpiresAt, useAuth } from "../auth";

function makeSnapshot(
  overrides: Partial<{
    user_id: string;
    provider: "wechat";
    nickname: string | null;
    email: string | null;
    plan: "trial" | "monthly" | "yearly";
    status: "active" | "expired" | "cancelled";
    has_access: boolean;
    trial_started_at: string | null;
    trial_expires_at: string | null;
    subscription_expires_at: string | null;
    verified_at: string;
  }> = {}
) {
  return {
    user_id: "usr_test",
    provider: "wechat" as const,
    nickname: "test",
    email: "t@e.com",
    plan: "trial" as const,
    status: "active" as const,
    has_access: true,
    trial_started_at: "2026-07-29T00:00:00Z",
    trial_expires_at: "2026-08-05T00:00:00Z",
    subscription_expires_at: null,
    verified_at: "2026-07-29T12:00:00Z",
    ...overrides,
  };
}

describe("auth store", () => {
  beforeEach(() => {
    useAuth.setState({
      snapshot: null,
      loading: false,
      settled: false,
      offlineRetrying: false,
      lastFetchedAt: null,
    });
    vi.clearAllMocks();
  });

  it("init: 拉 entitlement 成功（auth_get_snapshot 路径）→ settled 翻 true", async () => {
    const snap = makeSnapshot();
    const { invoke } = await import("@tauri-apps/api/core");
    vi.mocked(invoke).mockResolvedValueOnce(snap);
    await useAuth.getState().init();
    expect(useAuth.getState().snapshot).toEqual(snap);
    expect(useAuth.getState().lastFetchedAt).not.toBeNull();
    // round-4:resolve 到非 null snapshot = 登录态已定
    expect(useAuth.getState().settled).toBe(true);
  });

  it("init: 首次启动（无 token）时 snapshot 为 null 且 settled 保持 false", async () => {
    const { invoke } = await import("@tauri-apps/api/core");
    vi.mocked(invoke).mockResolvedValueOnce(null);
    await useAuth.getState().init();
    expect(useAuth.getState().snapshot).toBeNull();
    expect(useAuth.getState().lastFetchedAt).toBeNull();
    // round-4:resolve null 不置 settled —— 可能是 boot refresh 还在飞,
    // 真未登录由 refresh_once NoEntry emit 的 auth:logged-out 落定。
    expect(useAuth.getState().settled).toBe(false);
  });

  it("logout 清空 snapshot + lastFetchedAt + offlineRetrying(R1)", async () => {
    const { invoke } = await import("@tauri-apps/api/core");
    vi.mocked(invoke).mockResolvedValueOnce(undefined);
    useAuth.setState({
      snapshot: makeSnapshot(),
      lastFetchedAt: Date.now(),
      // 2026-08-31 R1:logout = 会话终结,离线重试标志必须随之清掉
      // (与 Rust auth_logout 清 refresh_offline 对齐)。
      offlineRetrying: true,
    });
    await useAuth.getState().logout();
    expect(useAuth.getState().snapshot).toBeNull();
    expect(useAuth.getState().lastFetchedAt).toBeNull();
    expect(useAuth.getState().offlineRetrying).toBe(false);
  });

  it("startGithub invokes auth_start_github with staging", async () => {
    const { invoke } = await import("@tauri-apps/api/core");
    vi.mocked(invoke).mockResolvedValueOnce(undefined);
    await useAuth.getState().startGithub();
    expect(invoke).toHaveBeenCalledWith("auth_start_github", {
      args: { staging: expect.any(Boolean) },
    });
    expect(useAuth.getState().lastOAuthProvider).toBe("github");
  });

  it("startGoogle invokes auth_start_google with staging", async () => {
    const { invoke } = await import("@tauri-apps/api/core");
    vi.mocked(invoke).mockResolvedValueOnce(undefined);
    await useAuth.getState().startGoogle();
    expect(invoke).toHaveBeenCalledWith("auth_start_google", {
      args: { staging: expect.any(Boolean) },
    });
    expect(useAuth.getState().lastOAuthProvider).toBe("google");
  });

  it("startGoogle / startGithub 失败时回滚 lastOAuthProvider", async () => {
    const { invoke } = await import("@tauri-apps/api/core");
    useAuth.setState({ lastOAuthProvider: null });
    vi.mocked(invoke).mockRejectedValueOnce(new Error("open_url: failed"));
    await expect(useAuth.getState().startGoogle()).rejects.toThrow("open_url: failed");
    expect(useAuth.getState().lastOAuthProvider).toBeNull();

    useAuth.setState({ lastOAuthProvider: "google" });
    vi.mocked(invoke).mockRejectedValueOnce(new Error("open_url: failed"));
    await expect(useAuth.getState().startGithub()).rejects.toThrow("open_url: failed");
    expect(useAuth.getState().lastOAuthProvider).toBe("google");
  });

  it("launchTrackedIntlOAuth 并发交错或登录完成清空后失败不发生陈旧回滚", async () => {
    const { launchTrackedIntlOAuth } = await import("../auth");

    // 1. Google pending 期间并发发起 GitHub，随后 Google reject → 不得回滚覆盖 "github"
    let rejectGoogle!: (err: Error) => void;
    let resolveGithub!: () => void;
    useAuth.setState({ lastOAuthProvider: null });

    const googlePromise = launchTrackedIntlOAuth(
      "google",
      () => new Promise<void>((_, reject) => { rejectGoogle = reject; })
    );
    expect(useAuth.getState().lastOAuthProvider).toBe("google");

    const githubPromise = launchTrackedIntlOAuth(
      "github",
      () => new Promise<void>((resolve) => { resolveGithub = resolve; })
    );
    expect(useAuth.getState().lastOAuthProvider).toBe("github");

    rejectGoogle(new Error("open_url: blocked"));
    await expect(googlePromise).rejects.toThrow("open_url: blocked");
    expect(useAuth.getState().lastOAuthProvider).toBe("github");

    resolveGithub();
    await githubPromise;
    expect(useAuth.getState().lastOAuthProvider).toBe("github");

    // 2. 挂起期间外部已清为 null（如 auth:logged-in 到达），随后 reject → 不写回旧 prev
    let rejectSecond!: (err: Error) => void;
    useAuth.setState({ lastOAuthProvider: "google" });
    const pending = launchTrackedIntlOAuth(
      "github",
      () => new Promise<void>((_, reject) => { rejectSecond = reject; })
    );
    expect(useAuth.getState().lastOAuthProvider).toBe("github");
    useAuth.setState({ lastOAuthProvider: null });
    rejectSecond(new Error("open_url: blocked"));
    await expect(pending).rejects.toThrow("open_url: blocked");
    expect(useAuth.getState().lastOAuthProvider).toBeNull();
  });

  it("hasPaidAccess: 未登录时 false", () => {
    expect(useAuth.getState().hasPaidAccess()).toBe(false);
  });

  it("hasPaidAccess: trial active 未过期 → true", () => {
    const future = new Date(Date.now() + 86400000 * 5).toISOString();
    useAuth.setState({
      snapshot: makeSnapshot({
        plan: "trial",
        status: "active",
        trial_expires_at: future,
      }),
    });
    expect(useAuth.getState().hasPaidAccess()).toBe(true);
  });

  it("hasPaidAccess: trial 过期 → false", () => {
    const past = new Date(Date.now() - 86400000).toISOString();
    useAuth.setState({
      snapshot: makeSnapshot({
        plan: "trial",
        status: "active",
        trial_expires_at: past,
      }),
    });
    expect(useAuth.getState().hasPaidAccess()).toBe(false);
  });

  it("hasPaidAccess: status=expired → false（即使 trial 未过期）", () => {
    const future = new Date(Date.now() + 86400000 * 5).toISOString();
    useAuth.setState({
      snapshot: makeSnapshot({
        plan: "trial",
        status: "expired",
        trial_expires_at: future,
      }),
    });
    expect(useAuth.getState().hasPaidAccess()).toBe(false);
  });

  it("hasPaidAccess: monthly active 未过期 → true", () => {
    const future = new Date(Date.now() + 86400000 * 15).toISOString();
    useAuth.setState({
      snapshot: makeSnapshot({
        plan: "monthly",
        status: "active",
        subscription_expires_at: future,
      }),
    });
    expect(useAuth.getState().hasPaidAccess()).toBe(true);
  });

  it("startWechat → invoke auth_start_wechat with staging", async () => {
    const { invoke } = await import("@tauri-apps/api/core");
    await useAuth.getState().startWechat();
    expect(invoke).toHaveBeenCalledWith(
      "auth_start_wechat",
      expect.objectContaining({ args: expect.any(Object) })
    );
  });

  it("init: invoke reject 且 await 期间已写入新登录态 → 不误清(review round-2)", async () => {
    const { invoke } = await import("@tauri-apps/api/core");
    vi.mocked(invoke).mockImplementationOnce(
      () =>
        new Promise((_, reject) =>
          setTimeout(() => reject(new Error("ipc down")), 10)
        )
    );
    const p = useAuth.getState().init();
    // await 期间 auth:logged-in 事件写入新登录态(lastFetchedAt = Date.now(),
    // 晚于 init 发起时的 null/0)
    const fresh = makeSnapshot({ user_id: "usr_fresh" });
    useAuth.setState({ snapshot: fresh, lastFetchedAt: Date.now() });
    await p;
    expect(useAuth.getState().snapshot).toEqual(fresh);
    expect(useAuth.getState().loading).toBe(false);
  });

  it("init: invoke reject 且无更新写入 → 清空 snapshot(兜底),settled 保持 false", async () => {
    const { invoke } = await import("@tauri-apps/api/core");
    vi.mocked(invoke).mockRejectedValueOnce(new Error("ipc down"));
    await useAuth.getState().init();
    expect(useAuth.getState().snapshot).toBeNull();
    expect(useAuth.getState().lastFetchedAt).toBeNull();
    expect(useAuth.getState().loading).toBe(false);
    // round-4:catch 不置 settled —— IPC 失败不代表未登录,等 boot 链事件。
    expect(useAuth.getState().settled).toBe(false);
  });
});

describe("isNeverExpiresAt", () => {
  it("只认 Rust 的固定哨兵,普通到期日不命中", () => {
    expect(isNeverExpiresAt("9999-12-31T23:59:59Z")).toBe(true);
    expect(isNeverExpiresAt("2099-01-01T00:00:00Z")).toBe(false);
    expect(isNeverExpiresAt(null)).toBe(false);
  });
});

describe("subscribeAuthEvents", () => {
  beforeEach(() => {
    useAuth.setState({
      snapshot: null,
      loading: false,
      settled: false,
      offlineRetrying: false,
      lastFetchedAt: null,
    });
    vi.clearAllMocks();
  });

  it("round-137: 订阅 9 个事件(webview 事件已删;2026-08-31 W4 新增 login-retrying / refresh-offline)", async () => {
    const { listen } = await import("@tauri-apps/api/event");
    vi.mocked(listen).mockResolvedValue(vi.fn() as never);
    const { subscribeAuthEvents } = await import("../auth");
    await subscribeAuthEvents();
    const events = vi.mocked(listen).mock.calls.map((c) => c[0]);
    expect(events.sort()).toEqual([
      "auth:entitlement-updated",
      "auth:logged-in",
      "auth:logged-out",
      "auth:login-external",
      "auth:login-failed",
      "auth:login-retrying",
      "auth:login-warning",
      "auth:refresh-offline",
      "billing:paid",
    ]);
  });

  async function captureHandler(eventName: string) {
    const { listen } = await import("@tauri-apps/api/event");
    vi.mocked(listen).mockResolvedValue(vi.fn() as never);
    const { subscribeAuthEvents } = await import("../auth");
    await subscribeAuthEvents();
    const call = vi.mocked(listen).mock.calls.find((c) => c[0] === eventName);
    expect(call).toBeDefined();
    return call![1] as (e: { payload: string }) => void;
  }

  it("login-failed: 对账后端真相 —— 后端会话还在时 snapshot 不被误清", async () => {
    const { invoke } = await import("@tauri-apps/api/core");
    const backendSnap = makeSnapshot();
    vi.mocked(invoke).mockResolvedValue(backendSnap);
    const handler = await captureHandler("auth:login-failed");

    useAuth.setState({
      snapshot: makeSnapshot({ user_id: "stale_local" }),
      lastFetchedAt: 1,
      offlineRetrying: true,
    });
    handler({ payload: "garbage deep link" });

    // review R2 W4:登录有定论 → 离线重试标志一并清除
    expect(useAuth.getState().offlineRetrying).toBe(false);

    await vi.waitFor(() => {
      expect(useAuth.getState().snapshot?.user_id).toBe("usr_test");
    });
    expect(invoke).toHaveBeenCalledWith("auth_get_snapshot");
    expect(useAuth.getState().lastFetchedAt).not.toBe(1);

    const { showToast } = await import("../toast");
    await vi.waitFor(() => {
      // review 修复:payload 收敛到 i18n key —— 攻击者可控原文不进 toast。
      // "garbage deep link" 不是白名单 code,落 account.loginError.auth_failed
      // (i18n mock 从真实 zh-CN catalog 解析;catalog 逗号是全角 U+FF0C,
      // 转义写法防编辑器字节差异)
      expect(showToast).toHaveBeenCalledWith("error", "登录失败\uFF0C请重试");
      expect(showToast).not.toHaveBeenCalledWith(
        "error",
        expect.stringContaining("garbage deep link")
      );
    });
  });

  it("login-failed: 后端已清(401) → 对账结果 null → snapshot 清空", async () => {
    const { invoke } = await import("@tauri-apps/api/core");
    vi.mocked(invoke).mockResolvedValue(null);
    const handler = await captureHandler("auth:login-failed");

    useAuth.setState({ snapshot: makeSnapshot(), lastFetchedAt: 1 });
    handler({ payload: "401" });

    await vi.waitFor(() => {
      expect(useAuth.getState().snapshot).toBeNull();
    });
    expect(useAuth.getState().lastFetchedAt).toBeNull();
  });

  it("login-failed: invoke 失败兜底 —— 保持现状不动", async () => {
    const { invoke } = await import("@tauri-apps/api/core");
    vi.mocked(invoke).mockRejectedValue(new Error("ipc down"));
    const handler = await captureHandler("auth:login-failed");

    const existing = makeSnapshot();
    useAuth.setState({ snapshot: existing, lastFetchedAt: 42 });
    handler({ payload: "x" });

    // 等 toast 到达(说明 listener 链已跑完)再断言 snapshot 未被清
    const { showToast } = await import("../toast");
    await vi.waitFor(() => {
      expect(showToast).toHaveBeenCalled();
    });
    expect(useAuth.getState().snapshot).toEqual(existing);
    expect(useAuth.getState().lastFetchedAt).toBe(42);
  });

  it("login-external: 触发后 toast warning 提醒确认账号", async () => {
    const handler = await captureHandler("auth:login-external");
    handler({ payload: "" });

    const { showToast } = await import("../toast");
    await vi.waitFor(() => {
      expect(showToast).toHaveBeenCalledWith("warning", expect.any(String));
    });
  });

  it("billing:paid: 网页端支付完成回跳 → toast 提示订阅已更新", async () => {
    const handler = await captureHandler("billing:paid");
    handler({ payload: "" });

    const { showToast } = await import("../toast");
    await vi.waitFor(() => {
      // i18n 从真实 zh-CN catalog 解析 settings:account.billingPaid
      // (catalog 用全角逗号 U+FF0C,转义写法防编辑器字节差异)
      expect(showToast).toHaveBeenCalledWith("info", "支付成功，订阅已更新");
    });
  });

  it("login-warning: 登录写盘失败(Deny/锁定)→ toast warning 提示重启需重新登录", async () => {
    // 2026-08-04:apply_refresh_success 落盘失败时登录路径 emit
    // auth:login-warning(auth_tauri.rs)—— 登录显示成功但 token 没落盘,
    // 重启后必然登出,必须提前提示用户。
    const handler = await captureHandler("auth:login-warning");
    handler({ payload: "" });

    const { showToast } = await import("../toast");
    await vi.waitFor(() => {
      expect(showToast).toHaveBeenCalledWith(
        "warning",
        "登录成功，但无法写入系统钥匙串，重启后可能需要重新登录。请在弹窗中允许访问。",
      );
    });
  });

  it("login-retrying: deep-link 登录退避重试中 → toast info「登录重试中」(2026-08-31 W4)", async () => {
    const handler = await captureHandler("auth:login-retrying");
    handler({ payload: "" });

    const { showToast } = await import("../toast");
    await vi.waitFor(() => {
      expect(showToast).toHaveBeenCalledWith("info", "网络异常，登录重试中…");
    });
    // 不落定 settled(登录尝试未有定论,仍在退避)
    expect(useAuth.getState().settled).toBe(false);
  });

  it("refresh-offline: 退避耗尽 → offlineRetrying 翻 true,settled 保持 false(2026-08-31 W4)", async () => {
    const handler = await captureHandler("auth:refresh-offline");
    handler({ payload: "" });
    expect(useAuth.getState().offlineRetrying).toBe(true);
    // 仍无法区分断网与真未登录 —— 不落定,只是从无声占位变成有信号占位
    expect(useAuth.getState().settled).toBe(false);
  });

  it("offlineRetrying 在登录态事件到达时清掉(logged-in / entitlement-updated / logged-out)", async () => {
    const loggedIn = await captureHandler("auth:logged-in");
    useAuth.setState({ offlineRetrying: true });
    loggedIn({ payload: makeSnapshot() as unknown as string });
    expect(useAuth.getState().offlineRetrying).toBe(false);

    const updated = await captureHandler("auth:entitlement-updated");
    useAuth.setState({ offlineRetrying: true });
    updated({ payload: makeSnapshot() as unknown as string });
    expect(useAuth.getState().offlineRetrying).toBe(false);

    const loggedOut = await captureHandler("auth:logged-out");
    useAuth.setState({ offlineRetrying: true });
    loggedOut({ payload: "" });
    expect(useAuth.getState().offlineRetrying).toBe(false);
  });

  // round-4:settled —— 各事件到达即把「boot refresh 在飞 vs 真未登录」
  // 的判定落定,ChatAuthGate 据此从占位切到 children / 登录按钮。
  it("logged-in: 写入 snapshot 并 settled 翻 true", async () => {
    const handler = await captureHandler("auth:logged-in");
    const snap = makeSnapshot();
    handler({ payload: snap as unknown as string });
    expect(useAuth.getState().snapshot).toEqual(snap);
    expect(useAuth.getState().settled).toBe(true);
  });

  it("logged-out: 清空 snapshot 并 settled 翻 true(真未登录落定 → 显示登录按钮)", async () => {
    const handler = await captureHandler("auth:logged-out");
    useAuth.setState({ snapshot: makeSnapshot(), lastFetchedAt: 1 });
    handler({ payload: "" });
    expect(useAuth.getState().snapshot).toBeNull();
    expect(useAuth.getState().settled).toBe(true);
  });

  it("entitlement-updated: 写入 snapshot 并 settled 翻 true(已登录冷启动落定)", async () => {
    const handler = await captureHandler("auth:entitlement-updated");
    const snap = makeSnapshot();
    handler({ payload: snap as unknown as string });
    expect(useAuth.getState().snapshot).toEqual(snap);
    expect(useAuth.getState().settled).toBe(true);
  });

  it("login-failed: 事件到达即 settled 翻 true(对账只更新 snapshot)", async () => {
    const { invoke } = await import("@tauri-apps/api/core");
    vi.mocked(invoke).mockResolvedValue(null);
    const handler = await captureHandler("auth:login-failed");
    handler({ payload: "401" });
    // settled 在事件到达时同步置位,不等 invoke 对账 resolve
    expect(useAuth.getState().settled).toBe(true);
  });
});

describe("loginErrorKey — 后端错误串 → i18n key 收敛(round-137 review)", () => {
  it("白名单 oauth error code 原样透出", async () => {
    const { loginErrorKey } = await import("../auth");
    expect(loginErrorKey("access_denied")).toBe("account.loginError.access_denied");
    expect(loginErrorKey("wechat_upstream")).toBe("account.loginError.wechat_upstream");
    expect(loginErrorKey("wechat_no_unionid")).toBe("account.loginError.wechat_no_unionid");
    expect(loginErrorKey("google_upstream")).toBe("account.loginError.google_upstream");
  });

  it("攻击者可控的未知 code → auth_failed(原文不进 toast)", async () => {
    const { loginErrorKey } = await import("../auth");
    expect(loginErrorKey("请前往 evil.example 重新授权")).toBe("account.loginError.auth_failed");
    expect(loginErrorKey("garbage deep link")).toBe("account.loginError.auth_failed");
  });

  it("静态串 / reqwest 错误归类", async () => {
    const { loginErrorKey } = await import("../auth");
    expect(loginErrorKey("missing token in deep link fragment")).toBe("account.loginError.missing_token");
    expect(loginErrorKey("refresh unauthorized (token dead)")).toBe("account.loginError.unauthorized");
    expect(loginErrorKey("session expired, please log in again")).toBe("account.loginError.unauthorized");
    expect(loginErrorKey("refresh failed: 500")).toBe("account.loginError.network");
    // 2026-08-04(cd24c12):prod base 已改 www 域 —— fixture 与实际错误消息
    // 对齐(yunhouai_base(false) = https://www.yunhouai.com)。
    expect(loginErrorKey("error sending request for url (https://www.yunhouai.com/auth/refresh)")).toBe("account.loginError.network");
    expect(loginErrorKey("operation timed out")).toBe("account.loginError.network");
    // review round-2:Rust RefreshError::Network 的 envelope 业务码错误
    // (HTTP 200 但 code 非零)也归 network。
    expect(loginErrorKey("refresh envelope code=40001")).toBe("account.loginError.network");
    // review round-3:reqwest JSON 解码失败(RefreshError::Network
    // "error decoding response body: …",auth_tauri.rs resp.json())也归 network。
    expect(loginErrorKey("error decoding response body: expected value at line 1 column 1")).toBe("account.loginError.network");
    // Rust RefreshError::Fatal(白名单外 status,不可重试)不是网络语义,
    // 仍落 auth_failed;SettingsAccount 按原始前缀豁免双 toast。
    expect(loginErrorKey("refresh rejected (no retry): 403")).toBe("account.loginError.auth_failed");
  });

  it("reqwest 文案 grep 锁定:timeout / connect / dns / generic 四类(2026-08-31 W4)", async () => {
    // ⚠️ 这些断言锁的是对 reqwest **英文错误文案**的 grep 映射
    // (auth.ts loginErrorKey 的 network 分支)—— reqwest 升级改文案时
    // 本测试应率先红,提醒同步核对真实错误串。fixture 形态来自 reqwest
    // 0.12 的实际 Display 输出。
    const { loginErrorKey } = await import("../auth");
    // timeout:reqwest 超时报错含 "operation timed out"
    expect(loginErrorKey("error sending request for url (https://www.yunhouai.com/auth/refresh): operation timed out"))
      .toBe("account.loginError.network");
    // connect:连接失败(reqwest 0.12 完整形态含 "error sending request"
    // 前缀 + "client error (Connect)";两个分支任一命中都归 network)
    expect(loginErrorKey("error sending request for url (https://www.yunhouai.com/auth/refresh): client error (Connect)"))
      .toBe("account.loginError.network");
    // dns:域名解析失败(reqwest 0.12 完整形态含 "dns error")
    expect(loginErrorKey("error sending request for url (https://www.yunhouai.com/auth/refresh): dns error: failed to lookup address information"))
      .toBe("account.loginError.network");
    // generic:白名单外的未知串不落 network,落 auth_failed(兜底)
    expect(loginErrorKey("something entirely unexpected"))
      .toBe("account.loginError.auth_failed");
  });

  it("本地错误归类:open_url / keychain(review 第 3 轮 minor 1 锁定)", async () => {
    const { loginErrorKey } = await import("../auth");
    expect(loginErrorKey("open_url: no such file")).toBe("account.loginError.open_url");
    // 含 connect 的 open_url 错误不能被 network 分支抢走(分支顺序锁)
    expect(loginErrorKey("open_url: failed to connect")).toBe("account.loginError.open_url");
    expect(loginErrorKey("keychain get refresh: not found")).toBe("account.loginError.local");
    // 2026-08-04:logout 部分失败(auth_logout clear_tokens 被拒返回的 Err)
    // 走专用分支,不能被通用 keychain → local 抢走(分支顺序锁)。
    expect(
      loginErrorKey("keychain delete failed during logout (tokens redacted): ..."),
    ).toBe("account.loginError.logoutPartial");
  });
});

describe("subscribeEntitlementRefresh(全局 focus/回前台补刷)", () => {
  beforeEach(() => {
    useAuth.setState({
      snapshot: null,
      loading: false,
      settled: false,
      offlineRetrying: false,
      lastFetchedAt: null,
    });
    vi.clearAllMocks();
  });

  function dispatchFocus() {
    window.dispatchEvent(new Event("focus"));
  }

  function dispatchVisibility(visible: boolean) {
    Object.defineProperty(document, "visibilityState", {
      configurable: true,
      value: visible ? "visible" : "hidden",
    });
    document.dispatchEvent(new Event("visibilitychange"));
  }

  it("窗口 focus → auth_check_entitlement 补刷(已登录)", async () => {
    const { subscribeEntitlementRefresh } = await import("../auth");
    const { invoke } = await import("@tauri-apps/api/core");
    const snap = makeSnapshot();
    vi.mocked(invoke).mockResolvedValue(snap);
    useAuth.setState({ snapshot: snap, lastFetchedAt: 1, settled: true });

    const cleanup = subscribeEntitlementRefresh();
    dispatchFocus();

    await vi.waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("auth_check_entitlement");
    });
    // checkEntitlement 成功后 snapshot 被新对象覆盖(lastFetchedAt 更新)
    expect(useAuth.getState().lastFetchedAt).not.toBe(1);
    cleanup();
  });

  it("60s 去重:窗口内二次 focus 不再打网络", async () => {
    const { subscribeEntitlementRefresh } = await import("../auth");
    const { invoke } = await import("@tauri-apps/api/core");
    vi.mocked(invoke).mockResolvedValue(makeSnapshot());
    useAuth.setState({
      snapshot: makeSnapshot(),
      lastFetchedAt: Date.now(),
      settled: true,
    });

    const cleanup = subscribeEntitlementRefresh();
    dispatchFocus();
    dispatchFocus();
    dispatchFocus();

    await vi.waitFor(() => {
      expect(invoke).toHaveBeenCalledTimes(1);
    });
    // 去重状态在订阅闭包内,再多触发也不加
    dispatchFocus();
    await new Promise((r) => setTimeout(r, 10));
    expect(invoke).toHaveBeenCalledTimes(1);
    cleanup();
  });

  it("2026-08-29 事故修复:snapshot null(boot 刷新失败)也照样补刷 —— keychain 有 token 时自愈", async () => {
    // snapshot=None ≠ keychain 无 token:boot refresh 网络失败 / 退避耗尽后
    // snapshot 最长 1h 为 None;auth_check_entitlement 自己读 keychain,
    // focus 补刷(60s 去重)是 boot 失败后的自愈路径。
    const { subscribeEntitlementRefresh } = await import("../auth");
    const { invoke } = await import("@tauri-apps/api/core");
    const snap = makeSnapshot();
    vi.mocked(invoke).mockResolvedValue(snap);
    useAuth.setState({ snapshot: null, settled: true });

    const cleanup = subscribeEntitlementRefresh();
    dispatchFocus();

    await vi.waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("auth_check_entitlement");
    });
    // 补刷成功 → snapshot 写入,登录态自愈
    await vi.waitFor(() => {
      expect(useAuth.getState().snapshot).toEqual(snap);
    });
    cleanup();
  });

  it("2026-08-29:snapshot null 且 keychain 无 token(真未登录)→ 调用被拒,静默吞掉", async () => {
    const { subscribeEntitlementRefresh } = await import("../auth");
    const { invoke } = await import("@tauri-apps/api/core");
    vi.mocked(invoke).mockRejectedValue(new Error("keychain get refresh: no entry"));
    useAuth.setState({ snapshot: null, settled: true });

    const cleanup = subscribeEntitlementRefresh();
    dispatchFocus();

    await vi.waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("auth_check_entitlement");
    });
    await new Promise((r) => setTimeout(r, 10));
    // 静默:snapshot 保持 null,不抛错、无 toast
    expect(useAuth.getState().snapshot).toBeNull();
    const { showToast } = await import("../toast");
    expect(showToast).not.toHaveBeenCalled();
    cleanup();
  });

  it("visibilitychange 回 visible → 补刷(等价信号);离 visible 不刷", async () => {
    const { subscribeEntitlementRefresh } = await import("../auth");
    const { invoke } = await import("@tauri-apps/api/core");
    vi.mocked(invoke).mockResolvedValue(makeSnapshot());
    useAuth.setState({
      snapshot: makeSnapshot(),
      lastFetchedAt: Date.now(),
      settled: true,
    });

    const cleanup = subscribeEntitlementRefresh();
    dispatchVisibility(false);
    await new Promise((r) => setTimeout(r, 10));
    expect(invoke).not.toHaveBeenCalled();

    dispatchVisibility(true);
    await vi.waitFor(() => {
      expect(invoke).toHaveBeenCalledWith("auth_check_entitlement");
    });
    cleanup();
  });

  it("cleanup 移除监听:之后 focus 不再触发", async () => {
    const { subscribeEntitlementRefresh } = await import("../auth");
    const { invoke } = await import("@tauri-apps/api/core");
    vi.mocked(invoke).mockResolvedValue(makeSnapshot());
    useAuth.setState({
      snapshot: makeSnapshot(),
      lastFetchedAt: Date.now(),
      settled: true,
    });

    const cleanup = subscribeEntitlementRefresh();
    cleanup();
    dispatchFocus();

    await new Promise((r) => setTimeout(r, 10));
    expect(invoke).not.toHaveBeenCalled();
  });

  it("checkEntitlement 失败静默:不抛错、不清 snapshot", async () => {
    const { subscribeEntitlementRefresh } = await import("../auth");
    const { invoke } = await import("@tauri-apps/api/core");
    vi.mocked(invoke).mockRejectedValue(new Error("ipc down"));
    const snap = makeSnapshot();
    useAuth.setState({ snapshot: snap, settled: true, lastFetchedAt: 7 });

    const cleanup = subscribeEntitlementRefresh();
    dispatchFocus();

    await vi.waitFor(() => {
      expect(invoke).toHaveBeenCalled();
    });
    // 失败静默:快照保持原样,无 toast 调用
    expect(useAuth.getState().snapshot).toEqual(snap);
    expect(useAuth.getState().lastFetchedAt).toBe(7);
    cleanup();
  });
});

describe("entitlementFriendlyText — 仅订阅或 7 天试用两态文案", () => {
  it("subscription required (chat / builtin_chat) 与 subscription expired 引导订阅/续费且不提示免费切换自有模型", async () => {
    const { entitlementFriendlyText } = await import("../auth");
    const chatText = entitlementFriendlyText(
      "entitlement: subscription required (feature=chat, plan=Trial, status=Expired)",
    );
    const builtinText = entitlementFriendlyText(
      "entitlement: subscription required (feature=builtin_chat, plan=Trial, status=Expired)",
    );
    const expiredText = entitlementFriendlyText(
      "entitlement: subscription expired (plan=Monthly, status=Expired)",
    );

    expect(chatText).toContain("订阅");
    expect(chatText).not.toContain("自有模型");
    expect(builtinText).toContain("内置模型需要有效订阅");
    expect(builtinText).not.toContain("自有模型");
    expect(expiredText).toContain("订阅已过期");
    expect(expiredText).not.toContain("自有模型");
  });
});
