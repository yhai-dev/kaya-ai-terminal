// 定时任务 e2e(2026-09-02):seed 一条 createdAt 在过去、已 due 的
// interval 任务,boot 的 initSchedules 立即 due-check 应发起 host 回合
// (llm_chat invoke 被 shim 记录,chat 出现 host banner 消息)。
//
// 注意(F11 修正):migrate 的 schedules 行是 `?? []` + 元素级类型过滤
// (F3)—— 保留旧值,不是「抹掉」。seedStore 第三参传 persist 当前版本
// (40)的真正理由是:version 相等时 zustand 跳过 migrate,seed 原样
// rehydrate,因此 seed 的 state shape 必须与 partialize 落盘 shape 对齐
// (走 migrate 则要经得起整条 v22→v40 迁移链,无此必要)。
// helpers/hotkey.ts 的 seedStore 默认 version=22,必须显式传 40。
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";
import { seedStore } from "./helpers/hotkey";

const PERSIST_VERSION = 40;

const SEED = {
  llm: {
    provider: "openai-compatible",
    baseUrl: "https://api.deepseek.com/v1",
    apiKey: "sk-test",
    model: "deepseek-v4-flash",
    reasoningModel: "deepseek-reasoner",
    thinking: false,
    maxContextMessages: 50,
  },
  shell: { shell: "/bin/zsh", cwd: "~/.kaya" },
  // version=40 不走 migrate,tab 必须是 v31+ 当前 shape(layout/panes),
  // 与 partialize 落盘 shape 一致(pane 只存 id/title/createdAt/cwd/status,
  // sessionId/hasForeground 是 runtime 字段)。
  terminal: {
    tabs: [{
      id: "tab_seed_1",
      layout: { kind: "leaf", paneId: "tab_seed_1" },
      panes: {
        tab_seed_1: {
          id: "tab_seed_1", title: "shell", createdAt: 1,
          cwd: "~/.kaya", status: "alive",
        },
      },
      activePaneId: "tab_seed_1",
      createdAt: 1,
    }],
    activeTabId: "tab_seed_1",
  },
  viewMode: "split",
  lastActivePane: "terminal",
  // boot step 4(App.tsx):chatSessionId 为空、或 chatSessionId 在但
  // messages 为空都会 startNewChatSession() 清空消息流 —— 调度器 fire
  // 的 host 消息会被它抹掉(竞态:initSchedules 的立即 due-check 与 boot
  // IIFE 并发)。seed 一条占位消息让 boot 走「restored → continue」分支。
  chatSessionId: "s_e2e",
  chatSessionStartedAt: 1,
  messages: [{ id: "m_seed", role: "user", content: "seed-msg", createdAt: 1 }],
  schedules: [
    {
      id: "sch_e2e",
      // v3.0.7 起 entropy 兜底字符类含 `-`/`_`,20+ 字符的全大写连字符
      // 标识符(如 "E2E-SCHEDULED-PROMPT")会被当 secret 脱敏 —— 任务
      // prompt 出门前过用户输入 guard 是设计内行为,改用非 entropy 形态。
      prompt: "e2e 定时任务提示语",
      kind: "interval",
      intervalMinutes: 10,
      enabled: true,
      // createdAt 在 1 小时前:boot 立即 due-check 时已到期
      createdAt: Date.now() - 60 * 60_000,
    },
  ],
};

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  await seedStore(page, SEED, PERSIST_VERSION);
});

test("boot due-check:到期定时任务自动发起 host 回合", async ({ page }) => {
  await page.goto("/");
  // 不用 waitForBoot 的「○ 就绪」判定:shim 非 live 的 llm_chat 只记录
  // 不发 chat_finished,host 回合开始后状态停在「LLM 工作中」。等终端
  // 挂载即可,随后 poll invoke log。
  await expect(page.locator(".terminal-body").first()).toBeVisible({
    timeout: 15_000,
  });
  // llm_chat 被调用(调度器 fire → runAgent → llmChat)
  await expect
    .poll(async () => {
      const log = await page.evaluate(() =>
        window.__YH_E2E__.getInvokeLog(),
      );
      return log.filter((c) => c.cmd === "llm_chat").length;
    }, { timeout: 15_000 })
    .toBeGreaterThan(0);
  // chat 里出现 host banner 的用户消息(内容为任务 prompt)
  await expect(page.getByText("e2e 定时任务提示语")).toBeVisible();
  // lastRunAt 已推进(防重:同一 boot 周期内不再二次 fire)
  const runs = await page.evaluate(() =>
    window
      .__YH_E2E__.getInvokeLog()
      .filter((c) => c.cmd === "llm_chat").length,
  );
  expect(runs).toBe(1);
});

test("disabled 的到期任务不触发", async ({ page }) => {
  await seedStore(
    page,
    {
      ...SEED,
      schedules: [{ ...SEED.schedules[0], enabled: false }],
    },
    PERSIST_VERSION,
  );
  await page.goto("/");
  await waitForBoot(page);
  // 等一小段确认没有 llm_chat(boot 自身不发 llm_chat)。
  // 窗口依据:boot 的 initSchedules 立即 due-check,disabled 任务若有
  // 漏判,fire 在 boot 后毫秒内即发生 —— 2s 是保守裕量,不是卡点。
  await page.waitForTimeout(2_000);
  const runs = await page.evaluate(() =>
    window
      .__YH_E2E__.getInvokeLog()
      .filter((c) => c.cmd === "llm_chat").length,
  );
  expect(runs).toBe(0);
});
