// v41(2026-09-02 schedule_manage):chat 内 LLM 定时任务变更授权卡片 e2e。
// Rust schedule_manage 的 mutation(add/remove/set_enabled)emit
// schedule_change_requested(snake_case,无 message_id / ts)→ 前端
// llmEventListener(闸门豁免)append ScheduleChangeCard → 用户决策由
// 卡片 handler 直接调 store action(schedules 真相源在前端,无 Rust
// respond 命令),批准后再补一个 host 回合(llm_chat,user_text 带
// [host] 前缀)让 LLM 向用户确认结果。
// 这里用 __YH_E2E__.emitLlmEvent 模拟 Rust 侧事件,覆盖:
//   1. add → 允许:卡片 granted + store.schedules 新增 + 自动补 host 回合
//   2. add → 拒绝:卡片 denied + store 不变 + 不补回合
//   3. remove → 允许:目标任务从 store 消失 + 补 host 回合
//   4. list 快照上行:发消息触发 llm_chat,args.schedules snake_case 形状
//   5. Settings → Schedules 次数上限冒烟(脏值拒绝已有
//      SettingsSchedules.test.tsx 单测,e2e 只验合法值真实入库 + 列表进度)
//
// seed 说明(与 chat.spec.ts / model-switcher.spec.ts 同款):用 v22 旧
// 形态走完整迁移链 —— llm.apiKey 明文经迁移进 shim keychain
// (initSecretsFromKeychain),v39 派生 byok profile;若以 persist 当前版本
// (v41)seed,partialize 不落 apiKey,boot 后 store.llm.apiKey 为空,
// runAgent 的前置校验(key 缺失)会让 llm_chat 根本发不出去。
// chatSessionId + 占位消息防 boot step 4 把消息流清空(schedules.spec.ts
// 同款竞态);schedules 经 migrate 的元素级类型过滤原样保留。
import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";
import { seedStore } from "./helpers/hotkey";

// v22 旧形态 seed(走迁移链;理由见文件头注释)。
const SEED_VERSION = 22;

const BASE_SEED: Record<string, unknown> = {
  llm: {
    provider: "openai-compatible",
    baseUrl: "https://api.deepseek.com/v1",
    apiKey: "sk-test",
    model: "deepseek-v4-flash",
    reasoningModel: "deepseek-reasoner",
    thinking: false,
    maxContextMessages: 50,
  },
  shell: { sessionId: "e2e-session", shell: "/bin/zsh", cwd: "~/.kaya" },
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
  chatSessionId: "s_e2e",
  chatSessionStartedAt: 1,
  messages: [{ id: "m_seed", role: "user", content: "seed-msg", createdAt: 1 }],
  schedules: [],
};

/** schedule_change_requested 事件 payload(不含 kind/conversation_id,
 *  由 emitScheduleChange 补齐)。字段与 Rust wire 一一对应。 */
interface ScheduleChangePayload {
  change_id: string;
  action: "add" | "remove" | "set_enabled";
  schedule_id?: string;
  enabled?: boolean;
  prompt?: string;
  schedule_kind?: "interval" | "daily";
  interval_minutes?: number;
  daily_time?: string;
  max_runs?: number;
}

async function emitScheduleChange(
  page: Page,
  evt: ScheduleChangePayload,
): Promise<void> {
  await page.evaluate((e) => {
    // 与 tui-control-grant.spec.ts 相同:固定 conversationId;本事件本就
    // 豁免 conversation 闸门,这里对齐惯例。
    window.__YH_E2E__.setConversationId("c_e2e");
    window.__YH_E2E__.emitLlmEvent({
      kind: "schedule_change_requested",
      conversation_id: "c_e2e",
      ...e,
    });
  }, evt);
}

/** 读内存 zustand store 的 schedules(__zustandStore__ 是 e2e 既有
 *  断言通道,见 coding-mode-watch.spec.ts 等)。 */
async function readSchedules(
  page: Page,
): Promise<Array<Record<string, unknown>>> {
  return page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const store = w.__zustandStore__ as
      | { getState: () => { schedules: Array<Record<string, unknown>> } }
      | undefined;
    if (!store) throw new Error("__zustandStore__ not exposed in test env");
    return store.getState().schedules.map((s) => ({ ...s }));
  });
}

/** shim 的 llmChatCalls 是独立数组(clearInvokeLog 清不到),boot 本身
 *  不调 llm_chat,无需清理。 */
interface LlmChatCall {
  args?: {
    user_text?: string;
    schedules?: Array<Record<string, unknown>>;
  };
}

async function llmChatCalls(page: Page): Promise<LlmChatCall[]> {
  const calls = await page.evaluate(() => window.__YH_E2E__.getLlmChatCalls());
  return calls.map((c) => c.args as LlmChatCall);
}

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  await seedStore(page, BASE_SEED, SEED_VERSION);
});

test("add 授权卡 → 允许:卡片翻 granted + store 新增 + 自动补 host 回合", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page);

  await emitScheduleChange(page, {
    change_id: "chg_add_1",
    action: "add",
    prompt: "说 hello",
    schedule_kind: "interval",
    interval_minutes: 1,
    max_runs: 10,
  });

  const card = page.getByTestId("schedule-change-card");
  await expect(card).toBeVisible();
  // 摘要文案:chat:scheduleRequest.summaryAdd =
  // 「新增:每 1 分钟「说 hello」(最多 10 次)」
  await expect(card).toContainText("说 hello");
  await expect(card).toContainText("每 1 分钟");
  await expect(card).toContainText("最多 10 次");

  await page.getByTestId("schedule-change-allow").click();
  const summary = page.getByTestId("schedule-change-summary");
  await expect(summary).toHaveAttribute("data-status", "granted");
  await expect(summary).toContainText("已允许");

  // store.schedules 新增一条,字段按卡片 payload 落库
  await expect.poll(() => readSchedules(page)).toHaveLength(1);
  const [created] = await readSchedules(page);
  expect(created).toMatchObject({
    prompt: "说 hello",
    kind: "interval",
    intervalMinutes: 1,
    maxRuns: 10,
    enabled: true,
  });
  // runCount 是调度器内部计数,addSchedule 初始化不带
  expect(created.runCount).toBeUndefined();

  // 批准后自动补 host 回合:llm_chat 被调,user_text 带 [host] 前缀 +
  // 变更摘要 + 「不要重复调用」纪律文案(chat:grants.scheduleHostGranted)。
  // fireHostTurn 走动态 import("./llm"),用 poll 等它落地。
  await expect
    .poll(async () => (await llmChatCalls(page)).length, { timeout: 10_000 })
    .toBe(1);
  const [call] = await llmChatCalls(page);
  expect(call.args?.user_text).toContain("[host]");
  expect(call.args?.user_text).toContain("说 hello");
  expect(call.args?.user_text).toContain("不要重复调用");
});

test("add 授权卡 → 拒绝:卡片翻 denied + store 不变 + 不补回合", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page);

  await emitScheduleChange(page, {
    change_id: "chg_add_2",
    action: "add",
    prompt: "说 hello",
    schedule_kind: "interval",
    interval_minutes: 1,
  });

  const card = page.getByTestId("schedule-change-card");
  await expect(card).toBeVisible();

  await page.getByTestId("schedule-change-deny").click();
  const summary = page.getByTestId("schedule-change-summary");
  await expect(summary).toHaveAttribute("data-status", "denied");
  await expect(summary).toContainText("已拒绝");

  // store 不变;deny 路径是同步 store 更新(不调 fireHostTurn),
  // 800ms 裕量确认没有任何 llm_chat 发出。
  await page.waitForTimeout(800);
  expect(await readSchedules(page)).toHaveLength(0);
  expect(await llmChatCalls(page)).toHaveLength(0);
});

test("remove 授权卡 → 允许:目标任务从 store 消失 + 补 host 回合", async ({
  page,
}) => {
  // 预置一条不到期的 interval 任务(createdAt=now + 600 分钟间隔,
  // boot due-check 不会 fire,避免干扰 llm_chat 计数)。
  await seedStore(
    page,
    {
      ...BASE_SEED,
      schedules: [{
        id: "sch_e2e",
        prompt: "E2E-REMOVE-ME",
        kind: "interval",
        intervalMinutes: 600,
        enabled: true,
        createdAt: Date.now(),
      }],
    },
    SEED_VERSION,
  );
  await page.goto("/");
  await waitForBoot(page);
  expect(await readSchedules(page)).toHaveLength(1);

  await emitScheduleChange(page, {
    change_id: "chg_rm_1",
    action: "remove",
    schedule_id: "sch_e2e",
  });

  const card = page.getByTestId("schedule-change-card");
  await expect(card).toBeVisible();
  // 2026-09-07(review round-2 E1):summaryRemove 插 prompt 标签「E2E-REMOVE-ME」,
  // 不再插裸 id(Settings 列表只显示 prompt,用户无 id→prompt 对照面)。
  await expect(card).toContainText("E2E-REMOVE-ME");
  await expect(card).not.toContainText("sch_e2e");

  await page.getByTestId("schedule-change-allow").click();
  await expect(page.getByTestId("schedule-change-summary")).toHaveAttribute(
    "data-status",
    "granted",
  );
  // 2026-09-07(review round-3 F-1):终态行渲染决策时快照(summarySnapshot)
  // —— 批准 remove 后任务已删,live 重算只剩裸 UUID;此前 e2e 只断
  // data-status,终态文本回归三轮未抓到,这里补上。
  const grantedRow = page.getByTestId("schedule-change-summary");
  await expect(grantedRow).toContainText("E2E-REMOVE-ME");
  await expect(grantedRow).not.toContainText("sch_e2e");

  await expect.poll(() => readSchedules(page)).toHaveLength(0);
  await expect
    .poll(async () => (await llmChatCalls(page)).length, { timeout: 10_000 })
    .toBe(1);
  const [call] = await llmChatCalls(page);
  expect(call.args?.user_text).toContain("[host]");
  expect(call.args?.user_text).toContain("删除任务「E2E-REMOVE-ME」");
});

test("list 快照上行:llm_chat args.schedules 为 snake_case 投影", async ({
  page,
}) => {
  // 预置一条 disabled daily 任务(disabled → boot due-check 不 fire),
  // 带齐可选字段,验证投影不丢字段、不泄 camelCase。
  await seedStore(
    page,
    {
      ...BASE_SEED,
      schedules: [{
        id: "sch_snap",
        prompt: "snapshot-probe",
        kind: "daily",
        dailyTime: "09:30",
        enabled: false,
        lastRunAt: 1700000000000,
        runCount: 2,
        maxRuns: 5,
        createdAt: 1,
      }],
    },
    SEED_VERSION,
  );
  await page.goto("/");
  await waitForBoot(page);

  // 发一条普通消息触发 runAgent → llm_chat(composer 交互对齐
  // chat.spec.ts:textarea 无 testid,按 placeholder 定位)。
  await page.getByPlaceholder("有什么需要帮忙的吗？").fill("hi");
  await page.getByRole("button", { name: "发送" }).click();

  await expect
    .poll(async () => (await llmChatCalls(page)).length, { timeout: 10_000 })
    .toBeGreaterThan(0);
  const calls = await llmChatCalls(page);
  const schedules = calls[0].args?.schedules;
  expect(Array.isArray(schedules)).toBe(true);
  expect(schedules).toHaveLength(1);
  const item = schedules![0];
  expect(item).toMatchObject({
    id: "sch_snap",
    prompt: "snapshot-probe",
    kind: "daily",
    daily_time: "09:30",
    enabled: false,
    last_run_at: 1700000000000,
    run_count: 2,
    max_runs: 5,
  });
  // 可选字段缺省 = undefined(daily 任务无 interval_minutes;真实 wire 经
  // JSON 序列化丢 undefined,shim 记的是序列化前的对象,键可能残留但值
  // 必为 undefined);camelCase 键名一律不得出现(wire format 是
  // snake_case 的项目级约定)。
  expect(item.interval_minutes).toBeUndefined();
  for (const key of Object.keys(item)) {
    expect(key).toMatch(/^[a-z][a-z0-9_]*$/);
  }
});

test("Settings → Schedules:次数上限合法值入库 + 列表显示触发进度", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page);

  await page.getByTestId("app-menu-toggle").click();
  await page.getByRole("menuitem", { name: "定时任务", exact: true }).click();
  await expect(page.getByTestId("settings-schedules-panel")).toBeVisible();

  await page.getByTestId("schedule-form-prompt").fill("E2E-MAX-RUNS");
  await page.getByTestId("schedule-form-interval").fill("5");
  await page.getByTestId("schedule-form-max-runs").fill("3");
  await page.getByTestId("schedule-form-add").click();

  // 真实入库(addSchedule 不丢合法 maxRuns)
  await expect.poll(() => readSchedules(page)).toHaveLength(1);
  const [created] = await readSchedules(page);
  expect(created).toMatchObject({
    prompt: "E2E-MAX-RUNS",
    kind: "interval",
    intervalMinutes: 5,
    maxRuns: 3,
    enabled: true,
  });
  // 列表进度「已触发 0/3 次」(settings:schedules.runsProgress)
  await expect(
    page.locator('[data-testid^="schedule-progress-"]'),
  ).toContainText("0/3");
});
