// E2E: 关于弹窗 / 检查更新弹窗(2026-08-09 v2:二者拆分,均走系统菜单)
//
// 覆盖:
//   1. Chat 空状态副落点:显示 "v1.0.3 · kaya"
//   2. 菜单「关于 kaya」→ AboutDialog:图标 / 产品名 / 版本行
//      (v{version} ({commit})) / 版权行 —— 极简,不再有 6 行构建元信息
//   3. About 弹窗跟 Chat empty state 看到的版本号一致(共享 store.appInfo)
//   4. "Get App Info" singleton 命令在 boot 时被 invoke 一次,无 args wrapper
//   5. dev 构建(build_mode=debug)版本行追加 " · debug"
//   6. 菜单「检查更新…」→ UpdateDialog:打开即自动检查,有更新时给出
//      「前往下载」下一步(经 opener 打开下载页)
//
// 菜单事件由 shim 的 __YH_E2E__.emitMenuAction(id) 模拟 Rust 侧
//  emit("menu://action", id)(src-tauri/src/menu_tauri.rs)。

import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // 强制 chat empty state —— 没 apiKey 也行(empty state 不依赖 apiKey,
  // 只看 messages.length === 0)。也避免 isReady 后才 enable chat。
  await page.addInitScript(() => {
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: {
            provider: "openai-compatible",
            baseUrl: "https://api.deepseek.com/v1",
            apiKey: "",
            model: "deepseek-v4-flash",
            reasoningModel: "deepseek-v4-flash",
            thinking: false,
            maxContextMessages: 50,
          },
          // cwd 必须用 "~/.kaya"(跟 store.ts defaultShell + v18
          // migrate 一致)。如果写 "~" 会让 expandCwd 把 PTY 锚到 $HOME(而非
          // 默认根),跟其他 e2e spec 的 cwd 默认不一致,新增 cwd 依赖的测试
          // 会踩到这个不一致。
          shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
          scrubLevel: "aggressive",
          chatSessionId: "s_e2e_about",
          chatSessionStartedAt: Date.now(),
          messages: [],
        },
        // version 有意停在 18(store 当前是 28):这个 seed 的
        // apiKey="" + baseUrl=默认 + model=出厂默认 → hasCustom=false,
        // v28 migrate 确定性落到 provider=yunhou —— 覆盖"老用户升级
        // 跑 migrate"路径。若改回 28 则跳过 migrate,覆盖的是"新装无迁移"
        // 路径。两条路径对 about 测试等价(about 只读 appInfo),
        // 但 provider 判定变化时(如 migrate 抛错)会连坐这里。
        version: 18,
      }),
    );
  });
});

function emitMenu(page: import("@playwright/test").Page, id: string) {
  return page.evaluate(
    (menuId) =>
      (
        window as unknown as {
          __YH_E2E__: { emitMenuAction(id: string): void };
        }
      ).__YH_E2E__.emitMenuAction(menuId),
    id,
  );
}

test("Chat empty state shows 'v1.0.3 · kaya'", async ({ page }) => {
  await page.goto("/");
  // 等 boot —— shim 的 get_app_info 默认返回 1.0.3,empty state 渲染这个版本
  await expect(page.getByText("kaya").first()).toBeVisible({
    timeout: 15_000,
  });
  const versionLabel = page.getByTestId("empty-version");
  await expect(versionLabel).toBeVisible();
  await expect(versionLabel).toContainText("v1.0.3");
  await expect(versionLabel).toContainText("kaya");
});

test("菜单「关于 kaya」→ AboutDialog 渲染图标 / 产品名 / 版本行 / 版权", async ({
  page,
}) => {
  await page.goto("/");
  // 等 boot + Chat empty state 出现,确保 appInfo 已经 hydrate 到 store
  await expect(page.getByTestId("empty-version")).toBeVisible({ timeout: 15_000 });

  await emitMenu(page, "about");

  const dialog = page.getByTestId("about-dialog");
  await expect(dialog).toBeVisible();
  await expect(dialog.locator("img.about-icon")).toBeVisible();
  await expect(page.getByTestId("about-product-name")).toHaveText("kaya");
  // 版本行:v{version} ({git_commit}),shim 默认 1.0.3 / e2e1234
  await expect(page.getByTestId("about-version")).toHaveText(
    "v1.0.3 (e2e1234)",
  );
  await expect(page.getByTestId("about-copyright")).toContainText("2026");
  // 拆分契约:关于弹窗不再有任何更新 UI
  await expect(page.getByTestId("update-dialog")).toHaveCount(0);
});

test("About 弹窗和 empty state 共享同一版本 (store.appInfo 单源)", async ({
  page,
}) => {
  await page.goto("/");
  const emptyVersionText = await page
    .getByTestId("empty-version")
    .innerText({ timeout: 15_000 });
  await emitMenu(page, "about");
  const aboutVersionText = await page
    .getByTestId("about-version")
    .innerText();
  // 两个地方必须读到同一个版本 —— 都是 v1.0.3 (shim 默认)
  expect(aboutVersionText).toContain("v1.0.3");
  expect(emptyVersionText).toContain("v1.0.3");
});

test("get_app_info is invoked at boot with NO args wrapper (singleton)", async ({
  page,
}) => {
  await page.goto("/");
  // 等 boot 跑完(Chat empty state 出现 = boot 走完了 get_app_info)
  await expect(page.getByTestId("empty-version")).toBeVisible({ timeout: 15_000 });

  const calls = (await page.evaluate(
    () => (window as any).__YH_E2E__.getInvokeLog(),
  )) as Array<{ cmd: string; args: unknown }>;
  const appInfoCall = calls.find((c) => c.cmd === "get_app_info");
  expect(appInfoCall).toBeDefined();
  // Singleton exception —— args 必须是空 object `{}`(@tauri-apps/api/core 的
  // invoke() 默认 args = {}),绝不能是 `{ args: {...} }`(参考 CLAUDE.md
  // "Tauri command call shape")。这一条锁住未来 PR 不会偷偷把 get_app_info
  // 包装到 args envelope 里。
  expect(appInfoCall!.args).toEqual({});
  expect(appInfoCall!.args).not.toEqual(
    expect.objectContaining({ args: expect.anything() }),
  );
});

test("dev build_mode 在版本行追加 ' · debug'", async ({ page }) => {
  // 覆盖 shim 的默认 get_app_info,模拟 dev 构建
  await page.addInitScript(() => {
    (
      window as unknown as {
        __YH_E2E__: { setInvokeResult(cmd: string, v: unknown): void };
      }
    ).__YH_E2E__.setInvokeResult("get_app_info", {
      version: "1.0.3",
      product_name: "kaya-dev",
      bundle_id: "com.kaya.dev",
      git_commit: "dev1234",
      build_time: "2026-06-28T14:32:01Z",
      build_mode: "debug",
    });
  });
  await page.goto("/");
  await expect(page.getByTestId("empty-version")).toBeVisible({ timeout: 15_000 });
  await expect(page.getByTestId("empty-version")).toContainText("kaya-dev");

  await emitMenu(page, "about");
  await expect(page.getByTestId("about-product-name")).toHaveText("kaya-dev");
  await expect(page.getByTestId("about-version")).toHaveText(
    "v1.0.3 (dev1234) · debug",
  );
});

test("菜单「检查更新…」→ UpdateDialog 自动检查并给出「前往下载」下一步", async ({
  page,
}) => {
  // 在 boot 自动检查之前就位 stub(boot 会消耗一次,UpdateDialog 打开再查一次)
  await page.addInitScript(() => {
    (
      window as unknown as {
        __YH_E2E__: { setInvokeResult(cmd: string, v: unknown): void };
      }
    ).__YH_E2E__.setInvokeResult("check_app_update", {
      current_version: "1.0.3",
      latest_version: "1.0.4",
      release_url: "https://www.yunhouai.com/download/kaya-1.0.4-universal.dmg",
      has_update: true,
      channel: "stable",
      current_stage: "stable",
      latest_stage: "stable",
      waiting_for_channel: false,
    });
  });
  await page.goto("/");
  await expect(page.getByTestId("empty-version")).toBeVisible({ timeout: 15_000 });

  await emitMenu(page, "check_update");

  // 打开即自动检查 → 有更新:新版本号 + 当前版本 + 下载按钮
  const available = page.getByTestId("update-available");
  await expect(available).toBeVisible();
  await expect(available).toContainText("v1.0.4");
  await expect(available).toContainText("v1.0.3");
  // 关于弹窗没有被一起打开(弹窗互斥 + 拆分契约)
  await expect(page.getByTestId("about-dialog")).toHaveCount(0);

  // 下一步:「前往下载」经 opener 打开下载页(side-channel 断言)
  await page.getByTestId("update-download").click();
  await expect
    .poll(() =>
      page.evaluate(
        () =>
          (window as unknown as { __YH_E2E__: { lastExternalUrl: string | null } })
            .__YH_E2E__.lastExternalUrl,
      ),
    )
    .toBe("https://www.yunhouai.com/download/kaya-1.0.4-universal.dmg");
});

test("UpdateDialog 切换 Beta 通道展示 RC 候选,切回 Stable 且当前更高时显示不自动降级", async ({
  page,
}) => {
  await page.addInitScript(() => {
    (
      window as unknown as {
        __YH_E2E__: { setInvokeResult(cmd: string, v: unknown): void };
      }
    ).__YH_E2E__.setInvokeResult("check_app_update", {
      current_version: "3.3.6",
      latest_version: "3.3.6",
      release_url: "https://www.yunhouai.com/downloads/kaya/v3.3.6/kaya-v3.3.6-macos-universal.dmg",
      has_update: false,
      channel: "stable",
      current_stage: "stable",
      latest_stage: "stable",
      waiting_for_channel: false,
    });
  });
  await page.goto("/");
  await expect(page.getByTestId("empty-version")).toBeVisible({ timeout: 15_000 });

  await emitMenu(page, "check_update");
  await expect(page.getByTestId("update-uptodate")).toBeVisible();

  // 切到 Beta:返回 RC 候选
  await page.evaluate(() => {
    (
      window as unknown as {
        __YH_E2E__: { setInvokeResult(cmd: string, v: unknown): void };
      }
    ).__YH_E2E__.setInvokeResult("check_app_update", {
      current_version: "3.3.6",
      latest_version: "3.4.0-rc.1",
      release_url: "https://www.yunhouai.com/downloads/kaya/v3.4.0-rc.1/kaya-v3.4.0-rc.1-macos-universal.dmg",
      has_update: true,
      channel: "beta",
      current_stage: "stable",
      latest_stage: "rc",
      waiting_for_channel: false,
    });
  });
  await page.getByTestId("update-channel-select").selectOption("beta");
  const available = page.getByTestId("update-available");
  await expect(available).toBeVisible();
  await expect(available).toContainText("v3.4.0-rc.1");
  await expect(available).toContainText("RC");

  // 切回 Stable 且当前版本高于通道最新:显示不自动降级且不提供安装按钮
  await page.evaluate(() => {
    (
      window as unknown as {
        __YH_E2E__: { setInvokeResult(cmd: string, v: unknown): void };
      }
    ).__YH_E2E__.setInvokeResult("check_app_update", {
      current_version: "3.4.0-rc.1",
      latest_version: "3.3.6",
      release_url: "https://www.yunhouai.com/downloads/kaya/v3.3.6/kaya-v3.3.6-macos-universal.dmg",
      has_update: false,
      channel: "stable",
      current_stage: "rc",
      latest_stage: "stable",
      waiting_for_channel: true,
    });
  });
  await page.getByTestId("update-channel-select").selectOption("stable");
  const waiting = page.getByTestId("update-waiting");
  await expect(waiting).toBeVisible();
  await expect(waiting).toContainText("不会自动降级");
  await expect(page.getByTestId("update-install")).toHaveCount(0);

  // 验证传给后端的通道参数确实包含 stable 与 beta
  const updateCalls = (await page.evaluate(
    () => (window as any).__YH_E2E__.getInvokeLog(),
  )) as Array<{ cmd: string; args: { channel?: string } }>;
  const channels = updateCalls
    .filter((c) => c.cmd === "check_app_update")
    .map((c) => c.args?.channel);
  expect(channels).toContain("beta");
  expect(channels).toContain("stable");
});

test("UpdateDialog 切换 Beta 持久化到 v72,macOS 一键安装校验 expectedVersion 并处理 update_changed", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const e2e = (
      window as unknown as {
        __YH_E2E__: { setInvokeResult(cmd: string, v: unknown): void };
      }
    ).__YH_E2E__;
    e2e.setInvokeResult("check_app_update", {
      current_version: "3.3.6",
      latest_version: "3.3.6",
      release_url: "https://www.yunhouai.com/downloads/kaya/v3.3.6/kaya-v3.3.6-macos-universal.dmg",
      has_update: false,
      channel: "stable",
      current_stage: "stable",
      latest_stage: "stable",
      waiting_for_channel: false,
    });
  });
  await page.goto("/");
  await expect(page.getByTestId("empty-version")).toBeVisible({ timeout: 15_000 });

  // 切到 beta 并等待 debounced persist 写盘到 v72
  await emitMenu(page, "check_update");
  await expect(page.getByTestId("update-uptodate")).toBeVisible();
  await page.evaluate(() => {
    (
      window as unknown as {
        __YH_E2E__: { setInvokeResult(cmd: string, v: unknown): void };
      }
    ).__YH_E2E__.setInvokeResult("check_app_update", {
      current_version: "3.3.6",
      latest_version: "3.4.0-rc.1",
      release_url: "https://www.yunhouai.com/downloads/kaya/v3.4.0-rc.1/kaya-v3.4.0-rc.1-macos-universal.dmg",
      has_update: true,
      channel: "beta",
      current_stage: "stable",
      latest_stage: "rc",
      waiting_for_channel: false,
    });
  });
  await page.getByTestId("update-channel-select").selectOption("beta");
  await expect(page.getByTestId("update-available")).toContainText("v3.4.0-rc.1");

  await expect
    .poll(() =>
      page.evaluate(() => {
        const raw = localStorage.getItem("kaya");
        if (!raw) return null;
        const parsed = JSON.parse(raw) as {
          version?: number;
          state?: { updateChannel?: string; updateInfo?: unknown };
        };
        return {
          version: parsed.version,
          updateChannel: parsed.state?.updateChannel,
          hasUpdateInfo: "updateInfo" in (parsed.state ?? {}),
        };
      }),
    )
    .toEqual({ version: 72, updateChannel: "beta", hasUpdateInfo: false });

  if (process.platform === "win32") {
    // Windows 不暴露应用内一键安装
    await expect(page.getByTestId("update-install")).toHaveCount(0);
    await expect(page.getByTestId("update-download")).toBeVisible();
    return;
  }

  // macOS:点击「下载并安装」传 { channel: "beta", expectedVersion: "3.4.0-rc.1" },
  // 收到 update_changed 后清除下载态并自动重查最新候选 3.4.0-rc.2。
  await page.evaluate(() => {
    const e2e = (
      window as unknown as {
        __YH_E2E__: { setInvokeResult(cmd: string, v: unknown): void };
      }
    ).__YH_E2E__;
    e2e.setInvokeResult("install_app_update", {
      status: "update_changed",
      latest_version: "3.4.0-rc.2",
    });
    e2e.setInvokeResult("check_app_update", {
      current_version: "3.3.6",
      latest_version: "3.4.0-rc.2",
      release_url: "https://www.yunhouai.com/downloads/kaya/v3.4.0-rc.2/kaya-v3.4.0-rc.2-macos-universal.dmg",
      has_update: true,
      channel: "beta",
      current_stage: "stable",
      latest_stage: "rc",
      waiting_for_channel: false,
    });
  });

  await page.getByTestId("update-install").click();
  await expect(page.getByTestId("update-available")).toContainText("v3.4.0-rc.2");
  await expect(page.getByTestId("update-changed-notice")).toContainText("v3.4.0-rc.2");
  await expect(page.getByTestId("update-changed-notice")).not.toContainText("正在重新检查");
  await expect(page.getByTestId("update-installing")).toHaveCount(0);

  const installCalls = (await page.evaluate(
    () => (window as any).__YH_E2E__.getInvokeLog(),
  )) as Array<{ cmd: string; args: { channel?: string; expectedVersion?: string } }>;
  const installCall = installCalls.find((c) => c.cmd === "install_app_update");
  expect(installCall?.args).toEqual({
    channel: "beta",
    expectedVersion: "3.4.0-rc.1",
  });
});

test("短窗口中设置导航和页头不被长正文压缩", async ({
  page,
}) => {
  await page.setViewportSize({ width: 900, height: 520 });
  await page.goto("/");
  await waitForBoot(page);
  await page.getByTestId("settings-btn").click();
  await page.getByTestId("settings-nav-appearance-terminal").click();

  const header = page.locator(".settings-header");
  const before = await header.boundingBox();
  expect(before!.height).toBeGreaterThanOrEqual(64);
  await expect(page.locator(".settings-navigation")).toBeVisible();

  const btnHeights = await page
    .locator(".settings-nav-item")
    .evaluateAll((btns) => btns.map((b) => b.getBoundingClientRect().height));
  expect(btnHeights).toHaveLength(17);
  for (const bh of btnHeights) {
    expect(bh).toBeGreaterThanOrEqual(30);
  }
  await page.locator(".settings-content").evaluate(el => { el.scrollTop = el.scrollHeight; });
  expect(await header.boundingBox()).toEqual(before);
  await expect(page.getByTestId("settings-close")).toBeInViewport();
});

test("移动端分类抽屉中文标签不逐字换行且可直达最后一类", async ({
  page,
}) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto("/");
  await waitForBoot(page);
  await page.getByTestId("settings-btn").click();
  await page.locator(".settings-nav-toggle").click();
  await expect(page.locator(".settings-navigation")).toBeVisible();

  const btnHeights = await page
    .locator(".settings-nav-item")
    .evaluateAll((btns) => btns.map((b) => b.getBoundingClientRect().height));
  expect(btnHeights).toHaveLength(17);
  for (const bh of btnHeights) {
    expect(bh).toBeLessThan(42);
  }
  await page.getByTestId("settings-nav-about").click();
  await expect(page.locator(".settings-navigation")).not.toBeVisible();
  await expect(page.getByTestId("settings-close")).toBeInViewport();
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
});
