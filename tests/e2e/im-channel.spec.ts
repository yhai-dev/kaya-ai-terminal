// E2E coverage for the IM channel Settings flow (2026-08-21 Task 9,
// spec: docs/superpowers/specs/2026-08-21-im-channels-design.md).
// Verifies:
//   1. Settings → channel tab 填配置后点启动:channel_start 被 invoke,
//      wire args 与 Rust ChannelStartArgs 逐字对齐(snake_case、allowlist
//      数组、内置 yunhou provider 下 api_key 为空串 —— camelCase 漂移在
//      这里直接红)。
//   2. 点停止 → channel_stop 被 invoke(无业务参数)。
//   3. App Secret 失焦保存走 keychain(secret_set),localStorage 的
//      persist 快照里没有 secret 明文。
//   4. Slack 渠道(2026-09-20 Task 7):radio 选 Slack 后双 token
//      (bot / app)失焦各入 keychain,无身份 ID —— channel_start 的
//      kind 为 "slack"、app_id 为空串,状态行显示运行中。
//
// shim 侧:channel_start / channel_stop / channel_status handler 在
// tauri-shim.ts(keychain 命令 mock 天然覆盖 secret_*)。

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

const APP_ID = "cli_e2e_app";
const SECRET = "feishu-secret-e2e-9f3a";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // 预置 localStorage(persist key "kaya"):llm.provider 用内置
  // "yunhou" —— channelStart 对内置 provider 发 api_key ""(llm.ts::
  // runAgent 同款先例),用例①断言这个形状;shellAlive / terminal.tabs /
  // truthy shell.sessionId 是 boot 时序的既有门槛,照 search-providers.
  // spec.ts 先例。
  await page.addInitScript(() => {
    // 仅首载播种:reload 时 addInitScript 会重跑,若无条件覆盖会把
    // persist 写回的快照冲掉(镜像开关用例要断言 reload 后状态仍在)。
    if (localStorage.getItem("kaya") !== null) return;
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: {
            provider: "yunhou",
            baseUrl: "https://api.deepseek.com/v1",
            apiKey: "sk-test",
            model: "deepseek-v4-flash",
            // 非出厂默认值:v22→新版的 migrate 会把老出厂默认
            // "deepseek-reasoner" 覆盖成新默认(store.ts v13 迁移),
            // 自定义值才能原样存活并出现在 start args 的 reasoning_model 上。
            reasoningModel: "custom-reasoner-e2e",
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
      }),
    );
  });
});

// ---------------------------------------------------------------------------
// Helper:打开 Settings 并切到 channel tab,等面板渲染出来。
// 2026-10-13 下钻化:channel tab 是渠道列表(飞书 / Slack / 企微行),
// 配置表单在按渠道详情页 —— openFeishuDetail / 各用例自行点行进详情。
// ---------------------------------------------------------------------------
async function openChannelTab(page: Page): Promise<void> {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-channel").click();
  await expect(page.getByTestId("settings-channel-panel")).toBeVisible();
}

/** 打开飞书详情页(配置表单所在;列表行 testid settings-channel-item-feishu)。 */
async function openFeishuDetail(page: Page): Promise<void> {
  await openChannelTab(page);
  await page.getByTestId("settings-channel-item-feishu").click();
  await expect(page.getByTestId("settings-channel-app-id")).toBeVisible();
}

// 填满启动前置条件(App ID + allowlist),secret 单独由各用例控制。
async function fillStartableConfig(page: Page): Promise<void> {
  await page.getByTestId("settings-channel-app-id").fill(APP_ID);
  await page
    .getByTestId("settings-channel-allowlist")
    .fill("ou_alpha\nou_beta\n\n");
}

test("start invokes channel_start with snake_case args (builtin api_key empty)", async ({
  page,
}) => {
  await openFeishuDetail(page);
  await fillStartableConfig(page);
  // secret 失焦保存:先有 blur 才有 secret_set(与启停无关,但同屏验证
  // 完整配置流)。fill 后显式 blur 触发 onBlur → secretSet。
  await page.getByTestId("settings-channel-secret").fill(SECRET);
  await page.getByTestId("settings-channel-secret").blur();

  // 启动按钮在 identity + allowlist 就绪后才可点(SettingsChannel 的
  // startDisabled 门槛,secret 不是必要条件)。
  const startButton = page.getByTestId("settings-channel-start");
  await expect(startButton).toBeEnabled();
  await startButton.click();

  // 成功 toast(UI 层反馈)+ invoke 落到 shim。
  await expect(page.getByText("渠道已启动", { exact: false })).toBeVisible({
    timeout: 5_000,
  });
  await page.waitForFunction(
    () => window.__YH_E2E__.getLastChannelStartArgs() !== null,
    { timeout: 5_000 },
  );

  const payload = (await page.evaluate(
    () => window.__YH_E2E__.getLastChannelStartArgs(),
  )) as { args?: Record<string, unknown> } | null;
  expect(payload).not.toBeNull();

  // 形状断言:key 集合必须与 Rust ChannelStartArgs 字段逐字对齐
  // (snake_case、无多余字段)。
  const inner = payload?.args ?? {};
  expect(Object.keys(inner).sort()).toEqual([
    "allowlist",
    "api_key",
    "app_id",
    "base_url",
    "coding_mode",
    "kind",
    "locale",
    "mirror_enabled",
    "model",
    "reasoning_model",
    "thinking_enabled",
  ]);
  expect(inner.kind).toBe("feishu");
  expect(inner.app_id).toBe(APP_ID);
  // textarea 按行解析成数组,空白行被滤掉。
  expect(inner.allowlist).toEqual(["ou_alpha", "ou_beta"]);
  expect(inner.model).toBe("deepseek-v4-flash");
  expect(inner.reasoning_model).toBe("custom-reasoner-e2e");
  expect(inner.thinking_enabled).toBe(false);
  // 内置 yunhou provider 不携带个人 BYOK key(Rust 走 JWT refresher)。
  expect(inner.api_key).toBe("");
  expect(inner.base_url).toBe("https://api.deepseek.com/v1");
  expect(inner.locale).toBe("zh-CN");
  // coding 模式总闸快照随 start 下发(store 默认 false)。
  expect(inner.coding_mode).toBe(false);

  // secret 走 keychain 而非 start args:start 入参里没有 secret 字段
  // (上面的 key 集合断言已锁),单独确认 secret_set 确实发生。注意
  // invokeLog 里第一条 secret_set 可能是 boot 时 initSecretsFromKeychain
  // 的 llm_api_key 迁移写 —— 按 channel key 过滤。
  const secretSetCall = await page.evaluate(() => {
    const calls = window.__YH_E2E__.getInvokeLog();
    return (
      calls.find(
        (c) =>
          c.cmd === "secret_set" &&
          (c.args as { key?: string } | null)?.key ===
            "channel_feishu_app_secret",
      ) ?? null
    );
  });
  expect(secretSetCall?.args).toEqual({
    key: "channel_feishu_app_secret",
    value: SECRET,
  });
});

test("stop invokes channel_stop after a start", async ({ page }) => {
  await openFeishuDetail(page);
  await fillStartableConfig(page);
  await page.getByTestId("settings-channel-start").click();
  await page.waitForFunction(
    () =>
      window.__YH_E2E__
        .getInvokeLog()
        .some((c) => c.cmd === "channel_start"),
    { timeout: 5_000 },
  );

  await page.getByTestId("settings-channel-stop").click();
  await page.waitForFunction(
    () => window.__YH_E2E__.getInvokeLog().some((c) => c.cmd === "channel_stop"),
    { timeout: 5_000 },
  );

  // channel_stop 无业务参数(channelClient.ts 只传命令名;Tauri 把空
  // payload 序列化成 {});且发生在 start 之后。
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  const startIdx = log.findIndex((c) => c.cmd === "channel_start");
  const stopIdx = log.findIndex((c) => c.cmd === "channel_stop");
  expect(startIdx).toBeGreaterThanOrEqual(0);
  expect(stopIdx).toBeGreaterThan(startIdx);
  expect(log[stopIdx]?.args ?? {}).toEqual({});
});

test("secret never lands in the localStorage persist snapshot", async ({
  page,
}) => {
  await openFeishuDetail(page);
  await page.getByTestId("settings-channel-app-id").fill(APP_ID);
  await page.getByTestId("settings-channel-secret").fill(SECRET);
  await page.getByTestId("settings-channel-secret").blur();

  // persist 写入是 trailing-edge debounced 500ms(debouncedStorage.ts),
  // 直接断言会假绿。等快照里出现本次填的 appId —— 证明 secret 失焦之后
  // 至少有一次含最新 channel 配置的 flush 落盘,再对同一份原始字符串做
  // 明文检查才有意义。
  await page.waitForFunction(
    (appId) => (localStorage.getItem("kaya") ?? "").includes(appId),
    APP_ID,
    { timeout: 10_000 },
  );
  const raw = await page.evaluate(() => localStorage.getItem("kaya") ?? "");
  expect(raw).toContain(APP_ID);
  expect(raw).not.toContain(SECRET);
});

// ── 飞书镜像开关(2026-08-22 镜像对齐 P1,Task 8)──────────────────────────
// 勾选镜像开关后 start:channel_start args 带 mirror_enabled: true;
// persist v38 下重载页面开关仍保持勾选。
test("mirror toggle persists and channel_start carries mirror_enabled", async ({ page }) => {
  await openFeishuDetail(page);
  await fillStartableConfig(page);
  await page.getByTestId("settings-channel-mirror").check();
  await page.getByTestId("settings-channel-start").click();
  await page.waitForFunction(
    () => window.__YH_E2E__.getLastChannelStartArgs() !== null,
    { timeout: 5_000 },
  );
  const payload = (await page.evaluate(() => window.__YH_E2E__.getLastChannelStartArgs())) as {
    args?: Record<string, unknown>;
  };
  expect(payload?.args?.mirror_enabled).toBe(true);
  // persist v38:重载后开关仍在。persist 写入是 trailing-edge debounced
  // 500ms(debouncedStorage.ts),先等本次勾选落盘再 reload,否则假红。
  await page.waitForFunction(
    () => (localStorage.getItem("kaya") ?? "").includes('"channelMirrorEnabled":true'),
    { timeout: 10_000 },
  );
  await page.reload();
  await openFeishuDetail(page);
  await expect(page.getByTestId("settings-channel-mirror")).toBeChecked();
});

// ── 顶栏镜像开关(2026-08-23 review 补测)────────────────────────────────
// App.tsx 顶栏 coding 开关旁的 data-testid="mirror-toggle":与 Settings →
// IM 渠道的 checkbox 同一 store 字段(channelMirrorEnabled),点击即时调
// channel_set_mirror 同步 Rust 侧共享标志。覆盖:开关可见/可切换、
// 切换时的 Tauri 命令 wire shape({ args: { enabled } },snake_case)。
// 2026-09-01 三态化:开关跟渠道死活走 —— !running / 未绑定(mirror_target
// =false)时置灰、点击只给引导不动开关;本用例要测「可切换」,所以先经
// setInvokeResult 预置 running + 已绑定的 channel_status(addInitScript
// 注册顺序在 installTauriShim 之后,boot 首次轮询即拿到 override,
// 不用等 15s 全局轮询补拉;同 persist-error-banner.spec.ts 先例)。
// shim 侧:channel_set_mirror 无专属 handler,fakeInvoke 对未知命令记录
// invokeLog 后返回 undefined(channelClient 不读返回值),无需 shim 扩展。
test("top-bar mirror toggle flips store and invokes channel_set_mirror with snake_case args", async ({
  page,
}) => {
  await page.addInitScript(() => {
    (
      window as unknown as {
        __YH_E2E__: { setInvokeResult(cmd: string, v: unknown): void };
      }
    ).__YH_E2E__.setInvokeResult("channel_status", {
      running: true,
      kind: "feishu",
      last_error: null,
      mirror_target: true,
    });
  });
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  const toggle = page.getByTestId("mirror-toggle");
  await expect(toggle).toBeVisible();
  // 三态门槛:渠道运行中 + 已绑定 → 非置灰态(轮询是异步的,expect 重试)。
  await expect(toggle).not.toHaveClass(/mirror-toggle--disabled/);
  await expect(toggle).toHaveAttribute("aria-pressed", "false");

  // 开:store 翻转 + channel_set_mirror { args: { enabled: true } }。
  await toggle.click();
  await expect(toggle).toHaveAttribute("aria-pressed", "true");
  await expect(toggle).toHaveClass(/mirror-toggle--active/);
  await page.waitForFunction(
    () =>
      window.__YH_E2E__
        .getInvokeLog()
        .some((c) => c.cmd === "channel_set_mirror"),
    { timeout: 5_000 },
  );
  const onCall = await page.evaluate(() =>
    window.__YH_E2E__
      .getInvokeLog()
      .find((c) => c.cmd === "channel_set_mirror"),
  );
  expect(onCall?.args).toEqual({ args: { enabled: true } });

  // 关:再次点击 → enabled: false。
  await toggle.click();
  await expect(toggle).toHaveAttribute("aria-pressed", "false");
  await page.waitForFunction(
    () =>
      window.__YH_E2E__
        .getInvokeLog()
        .filter((c) => c.cmd === "channel_set_mirror").length >= 2,
    { timeout: 5_000 },
  );
  const calls = await page.evaluate(() =>
    window.__YH_E2E__
      .getInvokeLog()
      .filter((c) => c.cmd === "channel_set_mirror"),
  );
  expect(calls[1]?.args).toEqual({ args: { enabled: false } });
});

// ── 飞书扫码即连(2026-08-22 Task 11)──────────────────────────────────────
// 两阶段:先默认 pending —— 弹窗与二维码可见;再 override 为 done ——
// 下一轮轮询命中后 App ID / allowlist 自动回填、secret 不落 localStorage。
test("feishu QR provisioning auto-fills appId + allowlist when status is done", async ({
  page,
}) => {
  await openFeishuDetail(page);

  await page.getByTestId("settings-channel-provision-button").click();

  // Phase 1(pending):shim 默认 handler 返回二维码 URL,弹窗渲染出 <img>
  // (真实 canvas 生成 data URL)。
  await expect(
    page.getByTestId("settings-channel-provision-qrcode"),
  ).toBeVisible({ timeout: 10_000 });
  await expect(
    page.getByTestId("settings-channel-provision-waiting"),
  ).toBeVisible();

  // Phase 2(done):override 后最迟 ~2s 的下一轮轮询命中。
  await page.evaluate(() => {
    (
      window as unknown as {
        __YH_E2E__: { setInvokeResult(cmd: string, v: unknown): void };
      }
    ).__YH_E2E__.setInvokeResult("channel_provision_feishu_status", {
      state: "done",
      app_id: "cli_auto_qr",
      open_id: "ou_creator",
    });
  });

  await expect(page.getByText("应用已创建", { exact: false })).toBeVisible({
    timeout: 10_000,
  });
  await expect(page.getByTestId("settings-channel-app-id")).toHaveValue(
    "cli_auto_qr",
  );
  await expect(page.getByTestId("settings-channel-allowlist")).toHaveValue(
    "ou_creator",
  );
  await expect(
    page.getByTestId("settings-channel-provision-modal"),
  ).toHaveCount(0);

  // start 确实落到了 shim。
  const started = await page.evaluate(() =>
    window.__YH_E2E__
      .getInvokeLog()
      .some((c) => c.cmd === "channel_provision_feishu_start"),
  );
  expect(started).toBe(true);

  // 自动回填只动 appId / allowlist;secret 从未经过前端 —— persist 快照
  // (debounce 后)里既无 app_secret 形态字段也无任何 secret 明文。
  await page.waitForFunction(
    () => (localStorage.getItem("kaya") ?? "").includes("cli_auto_qr"),
    { timeout: 10_000 },
  );
  const raw = await page.evaluate(() => localStorage.getItem("kaya") ?? "");
  expect(raw).toContain("cli_auto_qr");
  expect(raw).not.toContain("app_secret");
});

// ── 顶栏镜像 icon 三态(2026-09-01 镜像跟随绑定,Task 5)─────────────────
// mirror-toggle 跟渠道死活走(App.tsx 三态化):渠道未运行 / 未绑定
// (channel_status.mirror_target=false)→ 置灰(aria-disabled +
// mirror-toggle--disabled),点击不动开关、只给引导 toast;已绑定才可
// 正常开关。置灰态点击用 force:aria-disabled 会挡 Playwright 的
// enabled actionability 检查,但 UI 刻意保持可点(点击 = 引导),force
// 模拟的是真实用户点击。
// 状态预置走 addInitScript 里 setInvokeResult(注册顺序在 installTauriShim
// 之后,boot 首次 channel_status 轮询即拿到 override,绕开 15s 全局轮询
// 的补拉延迟;同 persist-error-banner.spec.ts 先例)。
function stubChannelStatus(status: {
  running: boolean;
  kind: string | null;
  last_error: string | null;
  mirror_target: boolean;
}) {
  return (page: Page) =>
    page.addInitScript((s) => {
      (
        window as unknown as {
          __YH_E2E__: { setInvokeResult(cmd: string, v: unknown): void };
        }
      ).__YH_E2E__.setInvokeResult("channel_status", s);
    }, status);
}

test("镜像 icon:渠道未运行时置灰,点击给启动引导 toast", async ({
  page,
}) => {
  // 默认 channel_status = stopped / mirror_target=false(shim 默认 mock)。
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  const btn = page.getByTestId("mirror-toggle");
  await expect(btn).toHaveClass(/mirror-toggle--disabled/);
  await expect(btn).toHaveAttribute("aria-disabled", "true");
  await btn.click({ force: true });
  // 置灰点击不动开关。
  await expect(btn).not.toHaveClass(/mirror-toggle--active/);
  // 引导路径:先 toast「正在尝试启动」,种子 store 无渠道配置 →
  // startChannelFromStore 返回 false → 「配置不齐」warning toast。
  await expect(page.getByText(/正在尝试启动/)).toBeVisible();
  await expect(page.getByText(/无法启动|配置不齐/)).toBeVisible();
});

test("镜像 icon:运行中但未绑定时点击给绑定引导", async ({ page }) => {
  await stubChannelStatus({
    running: true,
    kind: "feishu",
    last_error: null,
    mirror_target: false,
  })(page);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  const btn = page.getByTestId("mirror-toggle");
  // 运行中但未绑定仍属置灰态(等 boot 首次轮询落 store,expect 重试)。
  await expect(btn).toHaveClass(/mirror-toggle--disabled/);
  await expect(btn).toHaveAttribute("aria-disabled", "true");
  await btn.click({ force: true });
  await expect(btn).not.toHaveClass(/mirror-toggle--active/);
  await expect(page.getByText(/发一条消息/)).toBeVisible();
});

test("镜像 icon:已绑定时可正常开关", async ({ page }) => {
  await stubChannelStatus({
    running: true,
    kind: "feishu",
    last_error: null,
    mirror_target: true,
  })(page);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  const btn = page.getByTestId("mirror-toggle");
  await expect(btn).not.toHaveClass(/mirror-toggle--disabled/);
  await expect(btn).toHaveAttribute("aria-disabled", "false");
  await btn.click();
  await expect(btn).toHaveClass(/mirror-toggle--active/);
  await expect(btn).toHaveAttribute("aria-pressed", "true");
  await btn.click();
  await expect(btn).not.toHaveClass(/mirror-toggle--active/);
  await expect(btn).toHaveAttribute("aria-pressed", "false");
});

// ── Slack 渠道(2026-09-20 Task 7)─────────────────────────────────────────
// Task 6 交付的 Settings UI:radio 选 Slack → 无身份 ID 输入(凭据全走
// keychain),bot token / app token 两个独立 secret 输入,失焦各写一条
// keychain 条目;start 装配(channelClient.startChannelFromStore)对 slack
// 传 kind: "slack" + app_id: ""。状态行由 onStart finally 的 refreshStatus
// 命中 mock 的 channel_status(running + kind slack)后显示运行中。
const SLACK_BOT_TOKEN = "xoxb-e2e-bot-token-9f3a";
const SLACK_APP_TOKEN = "xapp-e2e-app-token-9f3a";

test("slack:双 token 失焦入 keychain,start 带 kind slack + 空 app_id,状态行运行中", async ({
  page,
}) => {
  // 启动前预置 running 状态:onStart 的 finally 会 refreshStatus,立即
  // 命中本 override,状态行显示「运行中(slack)」。
  await stubChannelStatus({
    running: true,
    kind: "slack",
    last_error: null,
    mirror_target: false,
  })(page);
  await openChannelTab(page);

  // 2026-10-13 下钻化:radio 已消亡 —— 渠道列表点 Slack 行进详情页
  // (slack 无身份 ID 输入,详情页直接是指引文案 + 双 token)。
  await page.getByTestId("settings-channel-item-slack").click();
  await expect(page.getByTestId("settings-channel-slack-guide")).toBeVisible();

  // 两个 token 各自失焦保存(secret_set 落 keychain,不入 persist)。
  await page
    .getByTestId("settings-channel-slack-bot-token")
    .fill(SLACK_BOT_TOKEN);
  await page.getByTestId("settings-channel-slack-bot-token").blur();
  await page
    .getByTestId("settings-channel-slack-app-token")
    .fill(SLACK_APP_TOKEN);
  await page.getByTestId("settings-channel-slack-app-token").blur();

  // slack 的启动门槛只剩 allowlist 非空 + 付费(无身份 ID 要求)。
  await page.getByTestId("settings-channel-allowlist").fill("U123");
  const startButton = page.getByTestId("settings-channel-start");
  await expect(startButton).toBeEnabled();
  await startButton.click();

  await expect(page.getByText("渠道已启动", { exact: false })).toBeVisible({
    timeout: 5_000,
  });
  await page.waitForFunction(
    () => window.__YH_E2E__.getLastChannelStartArgs() !== null,
    { timeout: 5_000 },
  );
  const payload = (await page.evaluate(() =>
    window.__YH_E2E__.getLastChannelStartArgs(),
  )) as { args?: Record<string, unknown> } | null;
  expect(payload).not.toBeNull();
  const inner = payload?.args ?? {};
  expect(inner.kind).toBe("slack");
  expect(inner.app_id).toBe("");
  expect(inner.allowlist).toEqual(["U123"]);

  // 两把 token 各走一条 keychain 条目(与 feishu 用例同款按 key 过滤,
  // 避开 boot 迁移写的 llm_api_key)。
  const secretCalls = await page.evaluate(() =>
    window.__YH_E2E__.getInvokeLog().filter((c) => c.cmd === "secret_set"),
  );
  const botCall = secretCalls.find(
    (c) =>
      (c.args as { key?: string } | null)?.key === "channel_slack_bot_token",
  );
  const appCall = secretCalls.find(
    (c) =>
      (c.args as { key?: string } | null)?.key === "channel_slack_app_token",
  );
  expect(botCall?.args).toEqual({
    key: "channel_slack_bot_token",
    value: SLACK_BOT_TOKEN,
  });
  expect(appCall?.args).toEqual({
    key: "channel_slack_app_token",
    value: SLACK_APP_TOKEN,
  });

  // 状态行:refreshStatus 命中 mock 的 channel_status → 运行中(slack)。
  await expect(page.getByTestId("settings-channel-status")).toContainText(
    "运行中(slack)",
    { timeout: 10_000 },
  );
});
