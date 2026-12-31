// 云端 Token 用量上传 e2e(2026-10-26,Task 5)。
//
// 覆盖场景:
//   1. 登录 boot 完成后不触发前端上传命令(set_enabled / sync_now);
//   2. 勾选 → 预览 → 确认后开启上传(参数为 camelCase),随后手动同步;
//   3. 未确认预览不上传;revoked 状态可见并要求显式重新同意;
//   4. `usage-upload:status` 事件更新「最近成功同步」;
//   5. 数据范围文案:purpose 准确 / 自动同步说明 / 上传清单 9 项(含
//      同意版本号)/ JWT 独立安全说明 / 回填的账号历史隔离;
//   6. 自动同步在途:主 pill 仍是开/关态 + 独立「同步中…」徽标,手动
//      按钮禁用,`last_error` 展示友好说明(原始固定码只留在 data-error-code);
//   7. 未开启的卡片即便状态 `syncing=true` 也不显示「同步中」。
//
// shim 默认 `usage_upload_get_status` 返回**关闭**态 ⇒ 所有旧 e2e
// 不触发前端上传命令(本 spec 之外的用例不会调用 set_enabled / sync_now)。
import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

type InvokeCall = { cmd: string; args: unknown };

async function invokeLog(page: Page): Promise<InvokeCall[]> {
  return page.evaluate(() => window.__YH_E2E__.getInvokeLog());
}

async function countCalls(page: Page, cmd: string): Promise<number> {
  return (await invokeLog(page)).filter((c) => c.cmd === cmd).length;
}

/** boot 到「就绪」(登录态由 shim 默认提供)。 */
async function gotoApp(page: Page): Promise<void> {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
}

/** 打开设置 → 数据共享。 */
async function openAccountTab(page: Page): Promise<void> {
  await page.getByRole("button", { name: "设置" }).click();
  await expect(page.getByTestId("settings-nav")).toBeVisible();
  await page.getByTestId("settings-nav-data-sharing").click();
  await expect(page.getByTestId("usage-upload-card")).toBeVisible();
}

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
});

test("1. 登录 boot 完成后不触发前端上传命令", async ({ page }) => {
  // gotoApp 已等待确定性的 boot 就绪条件,不再用固定墙钟睡眠。
  await gotoApp(page);
  // 此处只断言 shim 能观察到的前端 IPC;Rust worker 默认关闭时零网络的
  // 保证由 Rust 侧测试锁定,不能从这个前端 shim 用例推出。
  expect(await countCalls(page, "usage_upload_set_enabled")).toBe(0);
  expect(await countCalls(page, "usage_upload_sync_now")).toBe(0);
});

test("2. 勾选 → 预览 → 确认后开启上传(camelCase 参数),随后手动同步", async ({
  page,
}) => {
  await gotoApp(page);
  await openAccountTab(page);

  // 勾选只展开数据范围预览 —— 此时零上传。
  await page.getByTestId("usage-upload-enabled").click();
  await expect(page.getByTestId("usage-upload-preview")).toBeVisible();
  expect(await countCalls(page, "usage_upload_set_enabled")).toBe(0);

  // 首次无上传状态的历史归属边界必须在确认前可见，不能等独立history按钮。
  const firstPreview = page.getByTestId("usage-upload-backfill-note");
  await expect(firstPreview).toContainText("没有旧上传状态的首次确认可能立即回填本机历史");
  await expect(firstPreview).toContainText("无法识别未被观察到的账号切换");
  await expect(firstPreview).toContainText("可能包含此前账号期间的用量");
  await expect(firstPreview).toContainText("已有 v1 旧上传状态按保守转换处理");
  expect(await countCalls(page, "usage_upload_set_enabled")).toBe(0);
  expect(await countCalls(page, "usage_upload_backfill_history")).toBe(0);

  // 确认后开启:命令参数是 camelCase(与 Rust 顶层参数映射一致)。
  await page.getByTestId("usage-upload-consent-confirm").click();
  await expect
    .poll(async () => countCalls(page, "usage_upload_set_enabled"))
    .toBe(1);
  const call = (await invokeLog(page)).find(
    (c) => c.cmd === "usage_upload_set_enabled",
  )!;
  expect(call.args).toEqual({
    enabled: true,
    consentVersion: "kaya-usage-upload-v2",
    expectedScope: "shim-consent-initial",
  });
  await expect(page.getByTestId("usage-upload-enabled")).toBeChecked();

  // 手动同步走 sync_now。
  const syncBtn = page.getByTestId("usage-upload-sync-now");
  await expect(syncBtn).toBeEnabled();
  await syncBtn.click();
  await expect
    .poll(async () => countCalls(page, "usage_upload_sync_now"))
    .toBe(1);
  await expect(page.getByTestId("usage-upload-last-result")).toContainText(
    "已是最新",
  );
});

test("3. 未确认预览不上传;revoked 状态可见并要求重新同意", async ({ page }) => {
  await gotoApp(page);
  // 撤销态(生产:云端 device_revoked → 本机 revoked + 零网络)。
  await page.evaluate(() =>
    window.__YH_E2E__.setUsageUploadStatus({
      revoked: true,
      consent_required: true,
    }),
  );
  await openAccountTab(page);
  await expect(page.getByTestId("usage-upload-revoked")).toBeVisible();

  // 勾选 → 预览:确认前零调用。
  await page.getByTestId("usage-upload-enabled").click();
  await expect(page.getByTestId("usage-upload-preview")).toBeVisible();
  await expect(page.getByTestId("usage-upload-revoked-preview")).toBeVisible();
  expect(await countCalls(page, "usage_upload_set_enabled")).toBe(0);
  expect(await countCalls(page, "usage_upload_sync_now")).toBe(0);
});

test("4. usage-upload:status 事件更新「最近成功同步」", async ({ page }) => {
  await gotoApp(page);
  await openAccountTab(page);
  const lastSync = page.getByTestId("usage-upload-last-sync");
  await expect(lastSync).toBeVisible();

  await page.evaluate(() =>
    window.__YH_E2E__.emitUsageUploadStatus({
      enabled: true,
      consent_required: false,
      last_sync_at: "2026-10-26T08:00:00Z",
    }),
  );
  // 展示层把 UTC RFC3339 换算成本机时区的可读时间(2026-10-28)——
  // 期望值在**页面里**算(浏览器的 locale / 时区才是组件用的那一份)。
  const expected = await page.evaluate(
    (iso) => new Date(iso).toLocaleString(),
    "2026-10-26T08:00:00Z",
  );
  await expect(lastSync).toHaveText(expected);
  await expect(lastSync).not.toHaveText("2026-10-26T08:00:00Z");
  await expect(page.getByTestId("usage-upload-enabled")).toBeChecked();
});

test("5. 数据范围文案:purpose 准确 + 自动同步说明 + 清单 9 项 + JWT 独立说明", async ({
  page,
}) => {
  await gotoApp(page);
  await openAccountTab(page);

  // purpose 必须准确描述上传范围:聚合 token 计数与请求次数 / source /
  // agent / 归一化供应商键(preset / builtin / cli / custom)与模型 id /
  // 设备 id 随每次上传发送;OS / kaya 版本 / 同意版本只随设备注册发送。
  const purpose = page.getByTestId("usage-upload-purpose");
  await expect(purpose).toContainText("聚合");
  await expect(purpose).toContainText("计数");
  await expect(purpose).toContainText("请求次数");
  await expect(purpose).toContainText("source");
  await expect(purpose).toContainText("agent");
  await expect(purpose).toContainText("供应商键");
  await expect(purpose).toContainText("preset");
  await expect(purpose).toContainText("builtin");
  await expect(purpose).toContainText("cli");
  await expect(purpose).toContainText("custom");
  await expect(purpose).toContainText("模型 id");
  await expect(purpose).toContainText("设备");
  await expect(purpose).toContainText("每次上传");
  await expect(purpose).toContainText("操作系统");
  await expect(purpose).toContainText("kaya 版本");
  await expect(purpose).toContainText("同意版本");
  await expect(purpose).toContainText("只随设备注册");
  await expect(purpose).toContainText("不包含");
  // 不再写不完整的「只上传计数与模型标识」。
  await expect(purpose).not.toContainText("只上传计数与模型标识");

  // 自动同步说明:零散事件通常几秒内 / 持续用量分批上传(轮次相隔几分钟)/
  // 无需手动 / 网络异常自动重试(软承诺,不是硬实时)。
  const autoNote = page.getByTestId("usage-upload-auto-sync-note");
  await expect(autoNote).toContainText("自动同步");
  await expect(autoNote).toContainText("通常几秒内");
  await expect(autoNote).toContainText("合并成若干轮上传");
  await expect(autoNote).toContainText("相隔几分钟");
  await expect(autoNote).toContainText("无需手动");
  await expect(autoNote).toContainText("自动重试");

  // 上传清单 9 项(含同意版本号);JWT 独立成安全说明(不在清单里)。
  await page.getByTestId("usage-upload-enabled").click();
  await expect(page.getByTestId("usage-upload-preview")).toBeVisible();
  // 引言不再声称「全部内容」(协议元数据不罗列),改说按数据类别说明。
  const intro = page.getByTestId("usage-upload-preview-intro");
  await expect(intro).toContainText("按数据类别");
  await expect(intro).not.toContainText("全部内容");
  await expect(intro).toContainText("确认前不会上传任何内容");
  const uploaded = page.getByTestId("usage-upload-uploaded");
  await expect(uploaded.locator("li")).toHaveCount(9);
  await expect(uploaded).not.toContainText("JWT");
  await expect(uploaded).toContainText("kaya-usage-upload-v2");
  const authNote = page.getByTestId("usage-upload-auth-note");
  await expect(authNote).toContainText("JWT");
  await expect(authNote).toContainText("鉴权");

  // 首次无状态与已有v1状态的不同历史范围都须在consent中可见。
  const backfill = page.getByTestId("usage-upload-backfill-note");
  await expect(backfill).toContainText("符合回填条件");
  await expect(backfill).toContainText("新到旧");
  await expect(backfill).toContainText("30 天");
  await expect(backfill).toContainText("当前桶无需等整点");
  await expect(backfill).toContainText("可信同账号关闭后重开");
  await expect(backfill).toContainText("旧状态的身份归属无法核验");
  await expect(backfill).toContainText("既有历史须另行明确确认");
  await expect(backfill).toContainText("已知撤销前及撤销后未重新授权期间的用量永不回填");
});

test("6. 自动同步在途:主 pill 仍是已开启 + 独立同步徽标;按钮禁用;last_error 走友好说明", async ({
  page,
}) => {
  await gotoApp(page);
  // 卡片在「账户」tab 挂载时才查一次状态 ⇒ 先改 shim 内存态再开 tab。
  await page.evaluate(() =>
    window.__YH_E2E__.setUsageUploadStatus({
      enabled: true,
      consent_required: false,
      syncing: true,
      last_error: "usage_upload_network",
    }),
  );
  await openAccountTab(page);

  // 主 pill 不被同步态替换(始终是开/关态)。
  await expect(page.getByTestId("usage-upload-state")).toContainText("已开启");
  await expect(page.getByTestId("usage-upload-state")).not.toContainText(
    "同步中",
  );
  // 同步中另用独立徽标。
  await expect(page.getByTestId("usage-upload-syncing")).toContainText("同步中");
  const syncBtn = page.getByTestId("usage-upload-sync-now");
  await expect(syncBtn).toContainText("同步中");
  await expect(syncBtn).toBeDisabled();

  // last_error:友好说明 + 原始固定码只留在 data-error-code(诊断用)。
  const lastError = page.getByTestId("usage-upload-last-error");
  await expect(lastError).toContainText("网络错误");
  await expect(lastError).toHaveAttribute(
    "data-error-code",
    "usage_upload_network",
  );
  await expect(lastError).not.toContainText("usage_upload_network");

  // 标签语义:最近**成功**同步。
  await expect(page.getByTestId("usage-upload-status")).toContainText(
    "最近成功同步",
  );
});

test("7. 未开启的卡片即便状态 syncing=true 也不显示「同步中」", async ({ page }) => {
  await gotoApp(page);
  await page.evaluate(() =>
    window.__YH_E2E__.setUsageUploadStatus({
      enabled: false,
      consent_required: true,
      syncing: true,
    }),
  );
  await openAccountTab(page);
  // ⚠ 必须等 consent-required 真正落到 DOM:否则默认态(false)会让断言
  // 假绿 —— 卡片压根还没拿到状态。
  await expect(page.getByTestId("usage-upload-consent-required")).toBeVisible();
  await expect(page.getByTestId("usage-upload-state")).toContainText("未开启");
  await expect(page.getByTestId("usage-upload-state")).not.toContainText(
    "同步中",
  );
  await expect(page.getByTestId("usage-upload-syncing")).toHaveCount(0);
});

test("8. 回填被抑制时明说「最近 30 天未上传」,并提供显式回填入口(点击才调命令)", async ({
  page,
}) => {
  await gotoApp(page);
  await page.evaluate(() =>
    window.__YH_E2E__.setUsageUploadStatus({
      enabled: true,
      consent_required: false,
      consent_version: "kaya-usage-upload-v2",
      last_result: "synced",
      last_result_buckets: 3,
      backfill_suppression_reason: "account_change",
      backfill_history_available: true,
    }),
  );
  await openAccountTab(page);

  // 明说「最近 30 天未上传(原因)」。
  const note = page.getByTestId("usage-upload-backfill-suppressed");
  await expect(note).toBeVisible();
  await expect(note).toContainText("最近 30 天");
  await expect(note).toContainText("账号切换");

  // 「已同步 3 个用量桶」不得单独出现(会被读成「历史也传了」)。
  await expect(page.getByTestId("usage-upload-status")).toContainText(
    "不含最近 30 天历史",
  );

  // 显式回填:先有后果说明,点击后才调命令。
  const historyNote = page.getByTestId("usage-upload-backfill-history-note");
  await expect(historyNote).toBeVisible();
  await expect(historyNote).toContainText("历史");
  expect(await countCalls(page, "usage_upload_backfill_history")).toBe(0);

  await page.getByTestId("usage-upload-backfill-history").click();

  // ⚠ 这个动作会把「另一个账号期间的用量」推上云 ⇒ 必须先弹确认框
  // (默认安全:不确认就零调用)。
  const dialog = page.getByTestId("confirm-dialog");
  await expect(dialog).toBeVisible();
  await expect(dialog).toContainText("历史");
  expect(await countCalls(page, "usage_upload_backfill_history")).toBe(0);

  await page.getByTestId("confirm-dialog-ok").click();
  await expect
    .poll(async () => countCalls(page, "usage_upload_backfill_history"))
    .toBe(1);
});


test("legacy unknown 开启仅新用量，历史必须另行确认", async ({ page }) => {
  await gotoApp(page);
  await page.evaluate(() => window.__YH_E2E__.setUsageUploadStatus({ enabled: false, consent_required: true, paused_reason: "legacy_unverified", backfill_suppression_reason: "legacy_unverified", history_scope: null }));
  await openAccountTab(page);
  await expect(page.getByTestId("usage-upload-paused-legacy")).toContainText("无法核验");
  await page.getByTestId("usage-upload-enabled").click();
  expect(await countCalls(page, "usage_upload_set_enabled")).toBe(0);
  await page.getByTestId("usage-upload-consent-confirm").click();
  await expect(page.getByTestId("usage-upload-backfill-history")).toBeVisible();
  expect(await countCalls(page, "usage_upload_backfill_history")).toBe(0);
  await page.getByTestId("usage-upload-backfill-history").click();
  await expect(page.getByTestId("confirm-dialog")).toContainText("未被记录的旧撤销");
  expect(await countCalls(page, "usage_upload_backfill_history")).toBe(0);
  await page.getByTestId("confirm-dialog-ok").click();
  await expect.poll(async () => countCalls(page, "usage_upload_backfill_history")).toBe(1);
  const call = (await invokeLog(page)).find((c) => c.cmd === "usage_upload_backfill_history");
  expect(call?.args).toEqual({ expectedScope: "shim-legacy-confirmed-new-window" });
});

test("旧历史确认不能在状态换代后授权新范围", async ({ page }) => {
  await gotoApp(page);
  await page.evaluate(() => window.__YH_E2E__.setUsageUploadStatus({ enabled: true, consent_required: false, backfill_suppression_reason: "account_change", backfill_history_available: true, history_scope: "scope-before-aba" }));
  await openAccountTab(page);
  await page.getByTestId("usage-upload-backfill-history").click();
  await expect(page.getByTestId("confirm-dialog")).toBeVisible();
  await page.evaluate(() => window.__YH_E2E__.emitUsageUploadStatus({ history_scope: "scope-after-aba" }));
  await page.getByTestId("confirm-dialog-ok").click();
  await expect.poll(async () => countCalls(page, "usage_upload_backfill_history")).toBe(1);
  const call = (await invokeLog(page)).find((c) => c.cmd === "usage_upload_backfill_history");
  expect(call?.args).toEqual({ expectedScope: "scope-before-aba" });
  await expect(page.getByTestId("usage-upload-card")).toContainText("账号或授权范围已变化");
  await expect(page.getByTestId("usage-upload-backfill-history")).toBeVisible();
});


test("普通开启的旧预览不能跨账号代际启用，关闭无需scope", async ({ page }) => {
  await gotoApp(page);
  await openAccountTab(page);
  await page.getByTestId("usage-upload-enabled").click();
  await expect(page.getByTestId("usage-upload-preview")).toBeVisible();
  await page.evaluate(() => window.__YH_E2E__.emitUsageUploadStatus({ consent_scope: "scope-after-account-aba" }));
  await page.getByTestId("usage-upload-consent-confirm").click();
  await expect(page.getByTestId("usage-upload-card")).toContainText("账号或授权范围已变化");
  const call = (await invokeLog(page)).find((c) => c.cmd === "usage_upload_set_enabled");
  expect(call?.args).toEqual({ enabled: true, consentVersion: "kaya-usage-upload-v2", expectedScope: "shim-consent-initial" });
  expect(await countCalls(page, "usage_upload_sync_now")).toBe(0);
});
