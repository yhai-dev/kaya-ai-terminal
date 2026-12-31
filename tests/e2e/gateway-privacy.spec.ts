// 网关隐私保护统计视图 e2e(2026-10-21;2026-10-24 顶部子 Tab + 组合筛选)。
// 实现 src/components/settings/gateway/PrivacyStatsView.tsx。
//
// 边界:Rust 不运行,`gateway_privacy_stats` / `gateway_privacy_records`
// / `gateway_privacy_clear` 经 setInvokeResult(round-24 覆盖机制)钉死;
// 锁的是本视图的核心隐私语义与交互流:
//   1. 顶部子 Tab 直达 + 动作 / 类别 chip + 天/周/月重分桶;
//   2. Agent / 类别 / 模型 / 搜索组合过滤进入同一次查询;
//   3. 模型、出现次数、首次出现可见;原文/令牌默认遮罩,点击行才展开;
//   4. 选择性清空:ConfirmDialog 确认文案带可清除记录数;清空成功后按当前
//      筛选重查(删除落定前读到的旧快照不得成为最终视图)。

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

const ORIGINAL = "alice@example.com";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  await page.addInitScript((original) => {
    if (localStorage.getItem("kaya") === null) {
      localStorage.setItem(
        "kaya",
        JSON.stringify({
          state: {
            llm: {
              provider: "yunhou",
              baseUrl: "https://api.deepseek.com/v1",
              apiKey: "sk-test",
              model: "deepseek-v4-flash",
              reasoningModel: "deepseek-v4-flash",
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
    }
    const yh = window.__YH_E2E__;
    // PrivacyStats / records / clear 的 wire 形状镜像 src/lib/gatewayPrivacy.ts。
    yh.setInvokeResult("gateway_privacy_stats", {
      by_category: [{ category: "email", action: "tokenized", count: 1 }],
      by_day: [{ date: "2026-10-21", category: "email", action: "tokenized", count: 1 }],
      by_agent: [{ agent: "claude-code", category: "email", action: "tokenized", count: 1 }],
      by_route: [
        { route_entry: "p_1:m-x", category: "email", action: "tokenized", count: 1 },
      ],
      by_action: [{ action: "tokenized", count: 1, unique: 1 }],
      restored_records: 1,
      restore_events: 1,
      total: 1,
    });
    yh.setInvokeResult("gateway_privacy_records", {
      records: [
        {
          record_type: "tokenize",
          id: "r1",
          ts: "2026-10-21T01:00:00Z",
          agent: "claude-code",
          route_entry: "p_1:m-x",
          category: "email",
          action: "tokenized",
          original,
          token: "kaytok_email_XYZ",
          restore_count: 1,
          last_restore_ts: "2026-10-21T01:00:05Z",
          occurrences: 2,
          first_seen: "2026-10-20T01:00:00Z",
          last_seen: "2026-10-21T01:00:00Z",
        },
      ],
      total: 1,
      raw_total: 2,
      clearable_total: 2,
    });
    yh.setInvokeResult("gateway_privacy_clear", { cleared: 1 });
    // 2026-10-27 Task 7:零内容请求指标(结构上无原文 / 令牌 / 字段路径)。
    yh.setInvokeResult("gateway_request_stats", {
      total: 10,
      transformed: 2,
      upstream_4xx: 1,
      restored_exact: 3,
    });
    yh.setInvokeResult("gateway_request_events", {
      events: [
        {
          schema_version: 1,
          request_id: "req-e2e-1",
          ts: "2026-10-21T01:00:00Z",
          app_version: "3.2.1",
          rule_version: "gateway-privacy-actions-v2",
          agent: "claude-code",
          route_entry: "p_1:m-x",
          protocol: "chat",
          stream: true,
          transformed_fields: 2,
          category_counts: { email: 1 },
          existing_placeholders: 1,
          media_preserved: 0,
          media_rejected: 0,
          restored_exact: 3,
          outcome: "completed",
          upstream_status: 200,
        },
      ],
      total: 1,
    });
  }, ORIGINAL);
});

/** boot 就绪 → Settings → 左导航「网关」tab(导航写法同
 *  settings-gateway.spec.ts::openGatewayTab)。
 *
 *  `prepare` 在 boot 就绪后、打开设置前执行,用于按用例覆写
 *  `gateway_privacy_records` 等 mock(隐私视图挂载时即发查询)。 */
async function openPrivacyView(page: Page, prepare?: () => Promise<void>) {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  if (prepare) await prepare();
  await page.getByTestId("app-menu-toggle").click();
  await page.getByRole("menuitem", { name: "网关隐私事件", exact: true }).click();
  const view = page.locator(".privacy-stats-view");
  await expect(view.getByTestId("privacy-period-day")).toBeVisible();
  // 两类次级信息默认折叠;原生 details 的可见性必须在真实浏览器里验证。
  for (const testId of ["request-audit", "privacy-advanced"]) {
    const disclosure = view.getByTestId(testId);
    await expect(disclosure).not.toHaveAttribute("open", "");
    const summary = disclosure.locator("summary");
    await summary.click();
    await expect(disclosure).toHaveAttribute("open", "");
  }
  return view;
}

test("隐私保护统计:顶部子 Tab + 组合筛选 + 遮罩展开 + 选择性清空", async ({ page }) => {
  const view = await openPrivacyView(page);

  // 零内容请求指标:四项固定口径 + 最近请求事件行(无原文)。
  await expect(view.getByTestId("request-stat-total")).toHaveText("10");
  await expect(view.getByTestId("request-stat-transformed")).toHaveText("2");
  await expect(view.getByTestId("request-stat-upstream-4xx")).toHaveText("1");
  await expect(view.getByTestId("request-stat-restored")).toHaveText("3");
  await expect(view.getByTestId("request-event-req-e2e-1")).toBeVisible();

  await expect(view.locator(".privacy-chip")).toHaveCount(2);
  await expect(view.getByTestId("privacy-agent-chip-claude-code")).toBeVisible();

  // 天/周/月重分桶(2026-10-21 → 周桶 2026-10-19 / 月桶 2026-10)。
  const bucketCell = view.getByTestId("privacy-trend-bucket").first();
  await expect(bucketCell).toHaveText("2026-10-21");
  await view.getByTestId("privacy-period-week").click();
  await expect(bucketCell).toHaveText("2026-10-19");
  await view.getByTestId("privacy-period-month").click();
  // 整格相等(不是容器子串):月桶错映射成 "2026-1" / "2026-10-01" 都会红。
  await expect(bucketCell).toHaveText("2026-10");
  await view.getByTestId("privacy-period-day").click();

  const record = view.getByTestId("privacy-record-r1");
  await expect(record).toBeVisible();
  const tableViewport = view.locator(".privacy-records-scroll").last();
  await expect
    .poll(async () =>
      tableViewport.evaluate((el) => el.scrollWidth <= el.clientWidth + 1),
    )
    .toBe(true);
  await expect(view.getByTestId("record-model-r1")).toHaveText("m-x");
  await expect(view.getByTestId("record-occurrences-r1")).toHaveText("2");
  const original = view.getByTestId("record-original-r1");
  await expect(original).not.toHaveText(ORIGINAL);
  await expect(original).toHaveText(/^al•+om$/);
  await record.click();
  await expect(original).toHaveText(ORIGINAL);
  await expect(view.getByTestId("privacy-log-path")).toHaveText("/tmp/kaya-e2e/.kaya/gateway/privacy-events.jsonl");
  await view.getByTestId("record-open-log-r1").click();
  await view.getByTestId("open-request-log").click();
  await expect.poll(() => page.evaluate(() =>
    window.__YH_E2E__.getInvokeLog().filter(c => c.cmd === "gateway_open_log").map(c => c.args),
  )).toEqual([{kind: "privacy"}, {kind: "request"}]);

  await record.click();
  await expect(original).toHaveText(/^al•+om$/);

  // Agent / 类别 / 模型 / 搜索组合过滤,所有维度都进入同一次查询。
  await view.getByTestId("privacy-agent-chip-claude-code").click();
  await view.getByTestId("privacy-category-email-tokenized").click();
  await view.getByTestId("privacy-model").selectOption("p_1:m-x");
  await view.getByTestId("privacy-search").fill("needle");
  await expect
    .poll(async () =>
      page.evaluate(() =>
        window.__YH_E2E__.getInvokeLog().some((c) => {
          if (c.cmd !== "gateway_privacy_records") return false;
          const args = c.args as {
            agent?: string;
            category?: string;
            routeEntry?: string;
            query?: string;
          };
          return (
            args.agent === "claude-code" &&
            args.category === "email" &&
            args.routeEntry === "p_1:m-x" &&
            args.query === "needle"
          );
        }),
      ),
    )
    .toBe(true);

  // 清空当前筛选:确认文案使用**可清除**记录数,确认后(后端重查)明细清空。
  await view.getByTestId("privacy-clear").click();
  await expect(page.getByTestId("confirm-dialog")).toBeVisible();
  await expect(page.getByTestId("confirm-dialog")).toContainText("可清除的 2 条原始记录");
  // 清空成功后的重查由后端返回新事实,显式 mock 空响应(不依赖组件本地置零)。
  await page.evaluate(() => {
    window.__YH_E2E__.setInvokeResult("gateway_privacy_records", {
      records: [],
      total: 0,
      raw_total: 0,
      clearable_total: 0,
    });
  });
  await page.getByTestId("confirm-dialog-ok").click();
  await expect(view.getByTestId("privacy-record-r1")).toHaveCount(0);
  await expect(view.getByText(ORIGINAL)).toHaveCount(0);
});

test("带时间窗的选择性清空:确认条数用可清除数,清空后坏 ts 记录仍在", async ({ page }) => {
  const mkRecord = (id: string, ts: string) => ({
    record_type: "tokenize",
    id,
    ts,
    agent: "claude-code",
    route_entry: "p_1:m-x",
    category: "email",
    action: "tokenized",
    original: `user-${id}@example.com`,
    token: "kaytok_email_XYZ",
    restore_count: 0,
    occurrences: 1,
    first_seen: ts,
    last_seen: ts,
  });
  const valid = mkRecord("valid", "2026-10-21T01:00:00Z");
  const bad = mkRecord("bad", "2026-10-21-broken");
  const mixed = {
    records: [valid, bad],
    total: 2,
    raw_total: 2,
    // 坏 ts 在时间窗下可见但不可删:可清除数只有有效记录 1 条。
    clearable_total: 1,
  };
  const remaining = { records: [bad], total: 1, raw_total: 1, clearable_total: 0 };

  const view = await openPrivacyView(page, async () => {
    await page.evaluate(
      (payload) =>
        window.__YH_E2E__.setInvokeResult("gateway_privacy_records", payload),
      mixed,
    );
  });

  // 选一个带时间窗的范围(过滤值本身由 mock 忽略,视图仍按响应渲染)。
  await view.getByTestId("privacy-range-7d").click();
  await expect
    .poll(async () =>
      page.evaluate(() => {
        const calls = window.__YH_E2E__
          .getInvokeLog()
          .filter((call) => call.cmd === "gateway_privacy_records");
        const last = calls.at(-1)?.args as { since?: string } | undefined;
        return Boolean(last?.since);
      }),
    )
    .toBe(true);
  await expect(view.getByTestId("privacy-record-valid")).toBeVisible();
  await expect(view.getByTestId("privacy-record-bad")).toBeVisible();
  await expect(view.getByTestId("privacy-clear")).toBeEnabled();

  await view.getByTestId("privacy-clear").click();
  await expect(page.getByTestId("confirm-dialog")).toContainText("可清除的 1 条原始记录");

  // 清空成功后组件按当前筛选重查:只剩坏 ts 记录,可清除数归零。
  await page.evaluate(
    (payload) =>
      window.__YH_E2E__.setInvokeResult("gateway_privacy_records", payload),
    remaining,
  );
  await page.getByTestId("confirm-dialog-ok").click();

  await expect(view.getByTestId("privacy-record-valid")).toHaveCount(0);
  await expect(view.getByTestId("privacy-record-bad")).toBeVisible();
  await expect(view.getByTestId("privacy-clear")).toBeDisabled();
});

test("明细 v2 维度:内容类型筛选只作用明细,旧记录显示未知版本", async ({ page }) => {
  // 偏好夹具全部是明显假的:不出现真实邮箱 / 密钥形态的可用凭据。
  const legacy = {
    record_type: "tokenize",
    id: "legacy",
    ts: "2026-10-20T01:00:00Z",
    agent: "codex",
    route_entry: "p_2:m-y",
    category: "email",
    action: "tokenized",
    original: "user-3OnvoYgS@example.com",
    restore_count: 0,
    occurrences: 1,
  };
  const v2 = {
    ...legacy,
    id: "v2",
    schema_version: 2,
    request_id: "req-e2e-2",
    app_version: "3.2.1",
    rule_version: "gateway-privacy-actions-v2",
    protocol: "chat",
    field_path: "messages[0].content",
    content_kind: "prose",
    decision_reason: "named_secret_tokenized",
  };
  const view = await openPrivacyView(page, async () => {
    await page.evaluate(
      (payload) =>
        window.__YH_E2E__.setInvokeResult("gateway_privacy_records", payload),
      { records: [v2, legacy], total: 2, raw_total: 2, clearable_total: 2 },
    );
  });

  // v2 明细:展开后显示字段路径 / 请求 id / 版本 / 决策原因。
  await view.getByTestId("privacy-record-v2").click();
  await expect(view.getByTestId("record-content-kind-v2")).toHaveText("正文");
  await expect(view.getByTestId("record-decision-reason-v2")).toHaveText(
    "named_secret_tokenized",
  );
  await expect(view.getByTestId("record-field-path-v2")).toHaveText(
    "messages[0].content",
  );
  await expect(view.getByTestId("record-request-id-v2")).toHaveText("req-e2e-2");
  await expect(view.getByTestId("record-version-v2")).toContainText("3.2.1");

  // 旧记录:展开后缺 version / content kind 时显示「未知」,不冒充新规则结果。
  await view.getByTestId("privacy-record-legacy").click();
  await expect(view.getByTestId("record-version-legacy")).toHaveText("未知版本");
  await expect(view.getByTestId("record-content-kind-legacy")).toHaveText(
    "未知内容类型",
  );

  // 内容类型筛选进明细查询。
  await view.getByTestId("privacy-content-kind").selectOption("prose");
  await expect
    .poll(async () =>
      page.evaluate(() =>
        window.__YH_E2E__.getInvokeLog().some((c) => {
          if (c.cmd !== "gateway_privacy_records") return false;
          return (c.args as { contentKind?: string }).contentKind === "prose";
        }),
      ),
    )
    .toBe(true);

  // 请求面板不吃明细专属维度(两个数据源不支持的维度不得互相串)。
  const leaked = await page.evaluate(() =>
    window.__YH_E2E__
      .getInvokeLog()
      .filter(
        (c) => c.cmd === "gateway_request_stats" || c.cmd === "gateway_request_events",
      )
      .some((c) => {
        const args = (c.args ?? {}) as Record<string, unknown>;
        return (
          "contentKind" in args ||
          "decisionReason" in args ||
          "category" in args ||
          "confidence" in args ||
          "query" in args
        );
      }),
  );
  expect(leaked).toBe(false);
});

test("清空部分失败:明细已清、请求事件未清时给出专门文案并重查", async ({ page }) => {
  const view = await openPrivacyView(page, async () => {
    await page.evaluate(() =>
      window.__YH_E2E__.failCommand(
        "gateway_privacy_clear",
        "privacy_request_log_clear_failed",
      ),
    );
  });

  await view.getByTestId("privacy-clear-all").click();
  await page.getByTestId("confirm-dialog-ok").click();

  // 不声称全部成功、也不声称全部未删:显式「明细已清 / 部分关联事件未清」。
  await expect(view.getByTestId("privacy-clear-partial")).toContainText(
    "部分关联事件未能清除",
  );
  // 失败后请求面板重查(不假定 UI 已空)。
  await expect
    .poll(async () =>
      page.evaluate(
        () =>
          window.__YH_E2E__
            .getInvokeLog()
            .filter((c) => c.cmd === "gateway_request_stats").length,
      ),
    )
    .toBeGreaterThan(1);
});

test("请求指标:媒体筛选(媒体保留 / 媒体拒绝)进两条请求命令", async ({ page }) => {
  // 零内容事件夹具(结构上无原文 / 令牌 / 字段路径):只有维度与计数。
  const mediaEvent = {
    schema_version: 1,
    request_id: "req-media-1",
    ts: "2026-10-21T02:00:00Z",
    app_version: "3.2.1",
    rule_version: "gateway-privacy-actions-v2",
    agent: "claude-code",
    route_entry: "p_1:m-x",
    protocol: "chat",
    stream: false,
    transformed_fields: 0,
    category_counts: {},
    existing_placeholders: 0,
    media_preserved: 2,
    media_rejected: 0,
    restored_exact: 0,
    outcome: "completed",
    upstream_status: 200,
  };
  const view = await openPrivacyView(page, async () => {
    await page.evaluate(
      (payload) =>
        window.__YH_E2E__.setInvokeResult("gateway_request_events", payload),
      { events: [mediaEvent], total: 1 },
    );
  });

  // 事件行直接显示两条媒体计数(0 也显示,不隐藏)。
  await expect(view.getByTestId("request-event-req-media-1")).toBeVisible();
  await expect(view.getByTestId("request-event-preserved-req-media-1")).toHaveText("2");
  await expect(view.getByTestId("request-event-rejected-req-media-1")).toHaveText("0");

  await view.getByTestId("request-media").selectOption("preserved");
  // 指标与列表必须吃同一维度(筛了列表没筛指标 = 两处口径打架)。
  await expect
    .poll(async () =>
      page.evaluate(() =>
        ["gateway_request_stats", "gateway_request_events"].every((cmd) =>
          window.__YH_E2E__
            .getInvokeLog()
            .some(
              (c) =>
                c.cmd === cmd &&
                (c.args as { media?: string } | undefined)?.media === "preserved",
            ),
        ),
      ),
    )
    .toBe(true);
});
