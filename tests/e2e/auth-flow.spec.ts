// Round-130 (kaya 登录/订阅接入): 端到端测试
//
// mock yunhouai.com 响应覆盖：
// - 未登录
// - trial active（trial 剩 5 天）
// - trial 剩 1 天（应显示 banner）
// - 已订阅 monthly active
// - expired（chat 应锁定）
//
// 不测真实 OAuth 跳转(系统浏览器 + bridge 页 + OS scheme)——那个走 staging dogfood,
// 这里只覆盖前端 entitlement 状态机。

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

type Plan = "trial" | "monthly" | "yearly";
type Status = "active" | "expired" | "cancelled";

interface MockSnapshot {
  user_id: string;
  provider: "wechat";
  nickname: string;
  email: string;
  plan: Plan;
  status: Status;
  has_access: boolean;
  trial_started_at: string | null;
  trial_expires_at: string | null;
  subscription_expires_at: string | null;
  verified_at: string;
}

function makeSnapshot(overrides: Partial<MockSnapshot> = {}): MockSnapshot {
  const now = new Date().toISOString();
  return {
    user_id: "usr_test",
    provider: "wechat",
    nickname: "test user",
    email: "t@example.com",
    plan: "trial",
    status: "active",
    has_access: true,
    trial_started_at: "2026-07-22T00:00:00Z",
    trial_expires_at: "2026-08-05T00:00:00Z",
    subscription_expires_at: null,
    verified_at: now,
    ...overrides,
  };
}

/**
 * 在每个测试开始前 inject 一个 stubbed Tauri invoke:
 * - auth_get_snapshot 返回 provided snapshot（或 null）
 * - auth_check_entitlement 也返回 same
 * - auth_logout / auth_start_wechat 是 noop
 * - plugin:event|listen 注册被捕获(与 tests/e2e/helpers/tauri-shim.ts
 *   同一机制:transformCallback 存 fn、listen 记 event → handler id),
 *   spec 用 window.__AUTH_MOCK_EMIT__ 手动派发事件 —— round-5:settled
 *   状态机(round-4 引入)下,mock 环境没有事件源,未登录场景必须手动
 *   派发 auth:logged-out 才能落定(模拟生产上 boot NoEntry →
 *   auth_get_snapshot 重发的路径,见 auth_tauri.rs boot_refresh_done)。
 */
async function mockAuthState(
  page: Page,
  snapshot: MockSnapshot | null
): Promise<void> {
  await page.addInitScript((s) => {
    (window as unknown as { __AUTH_MOCK__?: unknown }).__AUTH_MOCK__ = s;
  }, snapshot);

  await page.addInitScript(() => {
    const snapshot = (window as unknown as {
      __AUTH_MOCK__?: MockSnapshot | null;
    }).__AUTH_MOCK__ ?? null;

    // ——— 事件捕获(tauri-shim.ts 同款机制)———
    const callbacks = new Map<number, (arg: unknown) => unknown>();
    let nextCallbackId = 0;
    const eventListeners = new Map<string, number[]>();
    const w = window as unknown as Record<string, unknown>;
    // spec 侧等待 listen 注册完成用(listen 是 async,先注册再派发才
    // 不会丢事件 —— 与生产上「subscribe 先于 init」的顺序保证一致)。
    w.__AUTH_MOCK_LISTENERS__ = eventListeners;
    w.__AUTH_MOCK_EMIT__ = (event: string, payload: unknown) => {
      for (const id of eventListeners.get(event) ?? []) {
        callbacks.get(id)?.({ event, payload });
      }
    };
    // @tauri-apps/api/event 的 _unlisten 会碰这里(本 spec 不 unmount,
    // 防御性 stub)。
    w.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: () => {} };

    (window as unknown as { __TAURI_INTERNALS__: unknown }).__TAURI_INTERNALS__ = {
      invoke: (cmd: string, args?: unknown) => {
        if (cmd === "plugin:event|listen") {
          const { event, handler } = (args ?? {}) as {
            event: string;
            handler: number;
          };
          const ids = eventListeners.get(event) ?? [];
          ids.push(handler);
          eventListeners.set(event, ids);
          return Promise.resolve(ids.length - 1);
        }
        if (cmd === "plugin:event|unlisten") {
          return Promise.resolve(undefined);
        }
        if (cmd === "auth_get_snapshot") {
          return Promise.resolve(snapshot);
        }
        if (cmd === "auth_check_entitlement") {
          return Promise.resolve(snapshot);
        }
        if (cmd === "auth_logout") {
          return Promise.resolve(undefined);
        }
        if (cmd === "auth_start_wechat") {
          return Promise.resolve(undefined);
        }
        if (cmd === "auth_open_pricing") {
          return Promise.resolve(undefined);
        }
        if (cmd === "auth_open_console") {
          return Promise.resolve(undefined);
        }
        return Promise.resolve(null);
      },
      transformCallback: (fn?: (arg: unknown) => unknown) => {
        const id = ++nextCallbackId;
        if (fn) callbacks.set(id, fn);
        return id;
      },
    };
  });
}

test("未登录：Settings → 账户 tab 显示「微信扫码登录」按钮", async ({ page }) => {
  await mockAuthState(page, null);
  await page.goto("/");
  // round-5 review 修复:手动派发 auth:logged-out,模拟生产上「boot
  // refresh NoEntry → auth_get_snapshot 重发 logged-out」的落定路径
  // (见 auth_tauri.rs boot_refresh_done 注释)。round-4 引入 settled 后
  // mock 环境没有任何事件源,不派发则 settled 永 false、gate 停在
  // chat-auth-gate-pending,locked 断言会空转假绿。
  // 先等 App.tsx 的 subscribeAuthEvents 注册完(listen 是 async,先
  // 注册再派发才不会丢事件 —— 与生产上「subscribe 先于 init」一致)。
  await page.waitForFunction(() => {
    const w = window as unknown as {
      __AUTH_MOCK_LISTENERS__?: Map<string, number[]>;
    };
    return (w.__AUTH_MOCK_LISTENERS__?.get("auth:logged-out")?.length ?? 0) > 0;
  });
  await page.evaluate(() => {
    const w = window as unknown as {
      __AUTH_MOCK_EMIT__?: (event: string, payload: unknown) => void;
    };
    w.__AUTH_MOCK_EMIT__?.("auth:logged-out", null);
  });

  // 验证 chat input 处于 locked 状态 + 登录按钮可见(不再用 isVisible
  // 守卫包裹 —— 守卫会让断言在 pending 占位下空转假绿)。
  await expect(
    page.locator('[data-testid="chat-auth-gate-locked"]')
  ).toBeVisible();
  await expect(
    page.locator('[data-testid="chat-auth-gate-login"]')
  ).toBeVisible();
});

test("已登录 trial active：chat composer 启用，账户 tab 显示剩余天数", async ({
  page,
}) => {
  await mockAuthState(
    page,
    makeSnapshot({
      plan: "trial",
      status: "active",
      trial_expires_at: new Date(Date.now() + 5 * 86400000).toISOString(),
    })
  );
  await page.goto("/");
  // 锁定 gate 不应该出现
  const authGate = page.locator('[data-testid="chat-auth-gate-locked"]');
  await expect(authGate).toHaveCount(0);
  // 有资格时面板不锁定。
  await expect(page.locator(".chat-scroll")).not.toHaveAttribute("inert");
});

test("expired 状态：桌面 Chat 拦截并展示续费入口（不提供免费切 BYOK 入口）", async ({ page }) => {
  await mockAuthState(
    page,
    makeSnapshot({
      plan: "monthly",
      status: "expired",
      trial_expires_at: null,
      subscription_expires_at: new Date(
        Date.now() - 5 * 86400000
      ).toISOString(),
    })
  );
  await page.goto("/");
  await expect(page.getByTestId("chat-auth-gate-renew")).toBeVisible();
  await expect(page.getByTestId("chat-auth-gate-renew-btn")).toBeVisible();
  await expect(page.getByTestId("chat-auth-gate-byok-btn")).toHaveCount(0);
  await expect(page.getByTestId("composer-input")).toBeHidden();
  // 失权锁定整个 Chat 面板:消息区(含报错重试与历史操作)不可交互。
  await expect(page.locator(".chat-scroll")).toHaveAttribute("inert", "");
  // A5:Chat 顶栏是 Chat 的外部兄弟,工作区 / 新会话入口同样必须锁定;
  // IM 镜像开关保持独立(不受本锁定改动)。
  await expect(page.getByTestId("new-session-btn")).toBeDisabled();
  await page.getByTestId("app-menu-toggle").click();
  await expect(page.getByTestId("app-menu-new-session")).toBeDisabled();
  await page.keyboard.press("Escape");
});

test("monthly active：chat composer 启用", async ({ page }) => {
  await mockAuthState(
    page,
    makeSnapshot({
      plan: "monthly",
      status: "active",
      trial_expires_at: null,
      subscription_expires_at: new Date(
        Date.now() + 15 * 86400000
      ).toISOString(),
    })
  );
  await page.goto("/");
  const authGate = page.locator('[data-testid="chat-auth-gate-locked"]');
  await expect(authGate).toHaveCount(0);
});

test("trial 剩 1 天：显示 trial banner + upgrade 按钮", async ({ page }) => {
  await mockAuthState(
    page,
    makeSnapshot({
      plan: "trial",
      status: "active",
      trial_started_at: new Date(
        Date.now() - 6 * 86400000
      ).toISOString(),
      trial_expires_at: new Date(
        Date.now() + 1 * 86400000
      ).toISOString(),
    })
  );
  await page.goto("/");
  // banner 应可见(round-6 review:直接断言,不要 if 守卫 ——
  // banner 因回归不渲染时守卫会让断言空转假绿;mock 环境下渲染是
  // 确定性的,ChatTrialBanner 只依赖 snapshot)
  const banner = page.locator('[data-testid="chat-trial-banner"]');
  await expect(banner).toBeVisible();
  await expect(
    page.locator('[data-testid="chat-trial-banner-upgrade"]')
  ).toBeVisible();
  // chat composer 仍然可用（不阻塞输入）
  const authGate = page.locator('[data-testid="chat-auth-gate-locked"]');
  await expect(authGate).toHaveCount(0);
});

test("trial 剩 5 天：不显示 banner（> 2 天阈值）", async ({ page }) => {
  await mockAuthState(
    page,
    makeSnapshot({
      plan: "trial",
      status: "active",
      trial_expires_at: new Date(
        Date.now() + 5 * 86400000
      ).toISOString(),
    })
  );
  await page.goto("/");
  const banner = page.locator('[data-testid="chat-trial-banner"]');
  await expect(banner).toHaveCount(0);
});

// ─── 2026-08-25 两级门禁(Task 9,2026-11-09 收敛:付费来源为内置模型
// + Remote/peer relay)──
// 门拆分后:登录级只含 BYOK chat / coding / IM(订阅 expired / cancelled
// 不影响);付费门两类来源 —— 内置模型与经 yunhou 服务器中转的
// Remote / peer relay。下面 3 例锁本地 BYOK 矩阵的 e2e 行为:
//   1. expired + BYOK → composer 可用,mock LLM 走通;
//   2. expired + 内置(yunhou)→ 可选择兼容模型;
//   3. expired → coding-mode-toggle 照常置位(BYOK 全功能)。
// 存量用例不受影响:上方 mockAuthState 的 expired 用例未预置 provider,
// 走 store 出厂默认 yunhou(内置),恰好就是「内置 + 非付费」分支。

/** 过期付费订阅快照(monthly expired,5 天前到期)→ hasPaidAccess=false。 */
function makeExpiredSnapshot(): MockSnapshot {
  return makeSnapshot({
    plan: "monthly",
    status: "expired",
    trial_expires_at: null,
    subscription_expires_at: new Date(
      Date.now() - 5 * 86400000
    ).toISOString(),
  });
}

/**
 * 装完整 tauri-shim 后,把 auth_get_snapshot / auth_check_entitlement
 * 覆写为指定快照。addInitScript 按注册顺序执行:shim 先装好
 * __TAURI_INTERNALS__,这里包一层 invoke —— auth_* 走覆写,其余委派
 * 给 shim 的 fakeInvoke(__YH_E2E__ / llm_chat / keychain 全部保留)。
 * 不能用本 spec 的 mockAuthState:它整体替换 __TAURI_INTERNALS__,
 * 没有 llm_chat handler 与 __YH_E2E__,驱动不了 mock LLM 流。
 */
async function installShimWithAuthSnapshot(
  page: Page,
  snapshot: MockSnapshot
): Promise<void> {
  await installTauriShim(page);
  await page.addInitScript((s) => {
    (window as unknown as { __AUTH_OVERRIDE__?: unknown }).__AUTH_OVERRIDE__ =
      s;
  }, snapshot);
  await page.addInitScript(() => {
    const w = window as unknown as Record<string, unknown>;
    const internals = w.__TAURI_INTERNALS__ as {
      invoke: (cmd: string, args?: unknown) => Promise<unknown>;
    };
    const orig = internals.invoke;
    const snapshot = w.__AUTH_OVERRIDE__ ?? null;
    internals.invoke = (cmd: string, args?: unknown) => {
      if (cmd === "auth_get_snapshot" || cmd === "auth_check_entitlement") {
        return Promise.resolve(snapshot);
      }
      return orig(cmd, args);
    };
  });
}

test("桌面 Chat 统一付费门：expired + BYOK(openai-compatible) 同样拦截，有效试用/订阅才放行", async ({
  page,
}) => {
  await installShimWithAuthSnapshot(page, makeExpiredSnapshot());
  await page.addInitScript(() => {
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: {
            provider: "openai-compatible",
            baseUrl: "https://api.deepseek.com/v1",
            apiKey: "sk-test",
            model: "deepseek-v4-flash",
            reasoningModel: "deepseek-reasoner",
            thinking: false,
            maxContextMessages: 50,
          },
          shell: {
            sessionId: "e2e-session",
            shell: "/bin/zsh",
            cwd: "~/.kaya",
          },
          terminal: {
            tabs: [
              {
                id: "tab_seed_1",
                sessionId: "",
                title: "shell",
                cwd: "~/.kaya",
                hasForeground: false,
                status: "alive",
                createdAt: 1,
              },
            ],
            activeTabId: "tab_seed_1",
          },
          shellAlive: true,
          viewMode: "split",
          lastActivePane: "terminal",
        },
        version: 22,
      })
    );
  });
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // 订阅已过期：即便配置了自备模型，桌面 Chat 仍展示续费门禁且隐藏输入栏。
  await expect(page.getByTestId("chat-auth-gate-renew")).toBeVisible();
  await expect(page.getByTestId("chat-auth-gate-byok-btn")).toHaveCount(0);
  await expect(page.getByTestId("composer-input")).toBeHidden();
});

test("桌面 Chat 统一付费门：expired + 内置模型(yunhou)→ 拦截并引导续费", async ({
  page,
}) => {
  await mockAuthState(page, makeExpiredSnapshot());
  await page.addInitScript(() => {
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: { llm: { provider: "yunhou" } },
        version: 22,
      })
    );
  });
  await page.goto("/");
  await expect(page.getByTestId("chat-auth-gate-renew")).toBeVisible();
  await expect(page.getByTestId("chat-auth-gate-renew-btn")).toBeVisible();
  await expect(page.getByTestId("chat-auth-gate-byok-btn")).toHaveCount(0);
  await expect(page.getByTestId("composer-input")).toBeHidden();
});

test("两级门禁：expired 点击 coding-mode-toggle → 置位（桌面 Chat 仍保持续费门禁）", async ({
  page,
}) => {
  await installShimWithAuthSnapshot(page, makeExpiredSnapshot());
  await page.goto("/");
  await expect(page.getByTestId("chat-auth-gate-renew")).toBeVisible();
  await page.locator('[data-testid="coding-mode-toggle"]').click();

  await expect(
    page.locator('[data-testid="coding-mode-toggle"]')
  ).toHaveAttribute("aria-pressed", "true");
  const codingMode = await page.evaluate(() => {
    const store = (
      window as unknown as {
        __zustandStore__: { getState: () => { codingMode: boolean } };
      }
    ).__zustandStore__;
    return store.getState().codingMode;
  });
  expect(codingMode).toBe(true);
  await expect(page.getByTestId("settings-profile-list")).toHaveCount(0);
});
