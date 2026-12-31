// 任务队列 e2e(2026-09-19,Task 8;2026-09-21 跨 Agent ToDoList 重设计
// Task 15 适配;2026-10-10 感知底座 Task 9:验收回合并入 perceive):
// 条目三态 pending/running/failed(store todoList,引擎
// handoffDispatch)。语义:busy 边沿把「目标在忙」的 pending 条目接管为
// running(2026-09-26 adopt,不烧 attempts);idle 边沿对 running 条目触发
// 感知回合;未授权 / 无注册实例时接管/询问/派发都不发生。
// 面板入口自 2026-09-21 起只有 Chat 的 TodoDock(QueuePanel 已删),
// 行操作 e2e 覆盖在 cross-agent-todo.spec.ts,本 spec 锁引擎链路。
// 时序断言一律 expect.poll(AGENTS.md 时序三反模式),落定纪律照
// coding-mode-watch.spec.ts:78-120。
//
// 关键隔离设计:感知/负向用例的队列事件打在 QUEUE_PANE(未播种进
// terminal.tabs)上。runningAgents 对不在 store 里的 pane 不登记,而队列
// 引擎的感知触发(running + idle)不含 pane 存活检查;watcher 不再自动起
// 模型回合,spec 只锁队列链路本身。接管用例相反:adopt 闸要求
// runningAgents 注册表里有该 pane 的 busy 实例(注册有 findPaneById 守卫),
// 故 ASK_PANE 必须播种,并沿用 codingMode 关闭的隔离 fixture。
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

const SEED_PANE = "tab_seed_1";
const ASK_PANE = "tab_queue_ask";
const QUEUE_PANE = "pane_queue_1";
const AGENT = "kimi-code";

// addInitScript(fn) 的种子函数必须自包含(函数体被 toString 序列化,闭包
// 变量带不过去),范式照 coding-mode-watch.spec.ts:8-52。
// persist v51 形状:tasks/taskFolders + todoList 三 key,version 51(同版本
// rehydrate 不走 migrate,tab 直接给 v31+ 的 layout/panes 形状)。
// ASK_PANE 播成第二个单 pane tab(时机询问用例需要它被 findPaneById 认下)。
// 同版本 seed 不过 migrate,activeModelId 必须显式指到 shim 模型库条目 p_c0de0001
// (缺省 "builtin" 时 keychain 回填跳过,seeded apiKey 被迁移清空后 Chat
// 停在「请先配 API key」);modelLibrarySynced: true 防 boot 上推幻影。
function seedStore() {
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
              layout: { kind: "leaf", paneId: "tab_seed_1" },
              panes: {
                tab_seed_1: {
                  id: "tab_seed_1",
                  sessionId: "",
                  title: "kimi",
                  cwd: "~/.kaya",
                  hasForeground: true,
                  status: "alive",
                  createdAt: 1,
                },
              },
              activePaneId: "tab_seed_1",
              createdAt: 1,
            },
            {
              id: "tab_queue_ask",
              layout: { kind: "leaf", paneId: "tab_queue_ask" },
              panes: {
                tab_queue_ask: {
                  id: "tab_queue_ask",
                  sessionId: "",
                  title: "kimi-2",
                  cwd: "~/.kaya",
                  hasForeground: true,
                  status: "alive",
                  createdAt: 2,
                },
              },
              activePaneId: "tab_queue_ask",
              createdAt: 2,
            },
          ],
          activeTabId: "tab_seed_1",
        },
        tasks: [],
        taskFolders: [],
        todoList: [],
        activeModelId: "p_c0de0001:deepseek-v4-flash", // v2(2026-10-16):compound `<provider_id>:<model_id>`
        modelLibrarySynced: true,
        codingMode: true,
        shellAlive: true,
        viewMode: "split",
        lastActivePane: "terminal",
      },
      version: 51,
    }),
  );
}

interface LlmChatCall {
  cmd: string;
  args: {
    args?: {
      user_text?: string;
      host_turn?: boolean;
      queue_item_ids?: string[];
      queue_snapshot?: Array<{ id: string; title: string; state: string }>;
    };
  };
}

async function llmChatCalls(
  page: import("@playwright/test").Page,
): Promise<LlmChatCall[]> {
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  return log.filter((c) => c.cmd === "llm_chat") as unknown as LlmChatCall[];
}

function emitInteraction(
  page: import("@playwright/test").Page,
  kind: "busy" | "idle",
  pane: string,
) {
  return page.evaluate(
    ([k, p]) => {
      window.__YH_E2E__.emitInteractionEvent({
        kind: k as "busy" | "idle",
        tab_id: p,
        agent_id: "kimi-code",
        excerpt: "",
      });
    },
    [kind, pane],
  );
}

/** 读 store 的 todoList 投影(页内 __zustandStore__,与 enqueueQueueTask 同款机制)。 */
function readTodoList<T>(page: import("@playwright/test").Page): Promise<T> {
  return page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const store = w.__zustandStore__ as {
      getState: () => { todoList: unknown[] };
    };
    return store.getState().todoList as unknown as T;
  });
}

// 等 boot 的三条异步链落定再发事件(照 coding-mode-watch.spec.ts:85-120):
// tui:interaction listener 注册 / auth snapshot 落定(引擎 fireTurn 与
// 时机询问都有 auth 闸,未落定静默回滚)/ shellAlive 翻 true。
async function waitQueueHarnessReady(page: import("@playwright/test").Page) {
  await expect
    .poll(
      async () => {
        const log = await page.evaluate(() =>
          window.__YH_E2E__.getInvokeLog(),
        );
        return log.some(
          (c) =>
            c.cmd === "plugin:event|listen" &&
            JSON.stringify(c.args).includes("tui:interaction"),
        );
      },
      { timeout: 15_000 },
    )
    .toBe(true);
  await expect(page.getByTestId("account-chip-logged-in")).toBeVisible({
    timeout: 15_000,
  });
  // 等 keychain 回填落定(apiKey 进 llm 快照)再发事件:引擎 fireTurn 的
  // apiKey 闸静默回滚,与 boot 的 initSecretsFromKeychain 竞速必偶发
  // (2026-09-21 Task 15 debug 实测)。
  await expect
    .poll(
      () =>
        page.evaluate(() => {
          const w = window as unknown as Record<string, unknown>;
          const store = w.__zustandStore__ as
            | { getState: () => { llm: { apiKey: string } } }
            | undefined;
          return (store?.getState().llm.apiKey ?? "") !== "";
        }),
      { timeout: 15_000 },
    )
    .toBe(true);
  await expect
    .poll(
      () =>
        page.evaluate(() => {
          const w = window as unknown as Record<string, unknown>;
          const store = w.__zustandStore__ as
            | { getState: () => { shellAlive: boolean } }
            | undefined;
          return store?.getState().shellAlive ?? false;
        }),
      { timeout: 15_000 },
    )
    .toBe(true);
}

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  await page.addInitScript(seedStore);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await waitQueueHarnessReady(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
});

// 2026-09-26 接管(spec 2026-09-26-todo-adopt-realtime-design §4.2):
// 「边沿 → 时机询问」被「边沿 → 接管」取代 —— busy 边沿把目标在忙的
// pending 条目认领为 running(不烧 attempts),idle 边沿直接走感知;
// 时机询问只剩「一直没开工」的场景(vitest 覆盖,见 handoffDispatch.test.ts)。
test("busy 边沿接管(running、attempts 不烧)→ idle 边沿触发感知回合", async ({
  page,
}) => {
  // 沿用旧用例的隔离 fixture:ASK_PANE 已播种,关闭 codingMode 聚焦
  // 队列链路;watcher 不再对 idle 自动起模型回合。
  await page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const store = w.__zustandStore__ as {
      setState: (p: Record<string, unknown>) => void;
    };
    store.setState({ codingMode: false });
  });
  const itemId = await page.evaluate(
    (pane) =>
      window.__YH_E2E__.enqueueQueueTask({
        title: "联调登录页",
        brief: "b",
        agentId: "kimi-code",
        paneId: pane,
      }),
    ASK_PANE,
  );
  expect(itemId).not.toBe("");

  // busy 边沿:注册表(busy 事件已 upsert)确认目标在忙 → 接管为 running,
  // attempts 不烧(没派发就不记账),记 adopted/adoptedFrom。
  await emitInteraction(page, "busy", ASK_PANE);
  await expect
    .poll(async () =>
      (
        await readTodoList<
          Array<{ state: string; attempts: number; adopted?: boolean; adoptedFrom?: string }>
        >(page)
      )
        .map((t) => `${t.state}:${t.attempts}:${t.adopted ?? ""}:${t.adoptedFrom ?? ""}`)
        .join(","),
    )
    .toBe("running:0:true:pane");
  // 接管不起回合(验收等 idle)。
  expect(await llmChatCalls(page)).toHaveLength(0);

  // idle 边沿:既有 running 感知路径起火 —— 无需手动派发,闭环自动。
  await emitInteraction(page, "idle", ASK_PANE);
  await expect
    .poll(
      async () =>
        (await llmChatCalls(page)).filter((c) =>
          c.args.args?.user_text?.includes("队列感知"),
        ).length,
      { timeout: 10_000 },
    )
    .toBeGreaterThan(0);
  const [chat] = (await llmChatCalls(page)).filter((c) =>
    c.args.args?.user_text?.includes("队列感知"),
  );
  const inner = chat.args.args!;
  expect(inner.host_turn).toBe(true);
  expect(inner.user_text).toContain("联调登录页");
  expect(inner.user_text).toContain('item_id: "task_ref_1"');
  expect(inner.user_text).not.toContain(itemId);
  expect(inner.queue_item_ids).toEqual([itemId]);
  // queue_snapshot 随回合上 wire:条目已是 running(接管后快照同步)。
  const snap = inner.queue_snapshot ?? [];
  expect(snap.some((q) => q.id === itemId && q.state === "running")).toBe(true);
});

test("未授权且无注册实例:busy→idle 零回合、不弹授权卡、条目留 pending", async ({
  page,
}) => {
  await page.evaluate(
    (pane) =>
      window.__YH_E2E__.enqueueQueueTask({
        title: "联调登录页",
        brief: "b",
        agentId: "kimi-code",
        paneId: pane,
      }),
    QUEUE_PANE,
  );

  await emitInteraction(page, "busy", QUEUE_PANE);
  await emitInteraction(page, "idle", QUEUE_PANE);

  // 观察窗:语义断言「窗口内零调用」,非时序阈值(同 coding-mode-watch
  // 「coding 模式关闭」用例的负向断言范式)。QUEUE_PANE 未播种:coding
  // watcher drop_tab_gone;队列引擎的 busy→idle 边沿成立,但时机询问闸
  // 要求注册表里有该 pane 的 idle 实例(未播种 → upsertPresence 被
  // findPaneById 拒 → 永远注册不上),询问与派发都不会发生。
  await page.waitForTimeout(2_000);
  expect(await llmChatCalls(page)).toHaveLength(0);
  // 授权卡只能由 LLM 的 tui_control_grant_requested 事件产生,队列引擎
  // 自己不弹卡。
  await expect(page.getByTestId("grant-card")).toHaveCount(0);
  // 条目留在 pending 等授权(没被误翻 running / 误计 attempts)。
  const queueState = await readTodoList<
    Array<{ state: string; attempts?: number; target?: unknown }>
  >(page);
  expect(
    queueState.map((t) => ({ state: t.state, attempts: t.attempts ?? 0 })),
  ).toEqual([{ state: "pending", attempts: 0 }]);
});

test("感知闭环:running 后 idle → 感知回合发出", async ({ page }) => {
  await page.evaluate(
    (pane) => window.__YH_E2E__.grantTerminalWrite(pane, "kimi-code"),
    QUEUE_PANE,
  );
  const itemId = await page.evaluate(async (pane) => {
    // 固定已经真实命中信用卡规则的 UUID；不能靠重抽随机 ID 隐藏协议错误。
    const id = "0733ef50-8261-4723-8829-22c3f8321637";
    const w = window as unknown as Record<string, unknown>;
    const store = w.__zustandStore__ as {
      setState: (update: (state: { todoList: unknown[] }) => { todoList: unknown[] }) => void;
      getState: () => {
        markAgentTodoRunning: (id: string, paneId: string) => boolean;
      };
    };
    // 模拟从本地恢复的已有任务，再由生产 action 转为 running。
    store.setState((state) => ({ todoList: [...state.todoList, {
      id, title: "联调登录页", brief: "验收标准:登录跳转",
      target: { agentId: "kimi-code", paneId: pane }, state: "pending",
      attempts: 0, everDispatched: false, createdAt: Date.now(),
    }] }));
    // markAgentTodoRunning 原子落 running(attempts+1 + 回填 paneId +
    // dispatchedAt,T4 条款②),模拟「派发回合已 report ok」落定后的状态。
    await store.getState().markAgentTodoRunning(id, pane);
    return id;
  }, QUEUE_PANE);

  await emitInteraction(page, "idle", QUEUE_PANE);

  await expect
    .poll(
      async () =>
        (await llmChatCalls(page)).filter((c) =>
          c.args.args?.user_text?.includes("队列感知"),
        ).length,
      { timeout: 10_000 },
    )
    .toBeGreaterThan(0);
  // 断言落在过滤后命中的感知调用上(v2.3.4 review H2)—— 此前断言
  // llmChatCalls[0],靠的是「本用例恰好没有更早的 llm_chat」这一隐式
  // 前提,前置再有别的回合(如调度器补发)即误判。
  const [chat] = (await llmChatCalls(page)).filter((c) =>
    c.args.args?.user_text?.includes("队列感知"),
  );
  expect(chat.args.args!.host_turn).toBe(true);
  expect(chat.args.args!.user_text).toContain("联调登录页");
  // 模型只拿本回合短引用；原 ID 经 sidecar 对齐真实任务，普通脱敏不放宽。
  expect(chat.args.args!.user_text).toContain('item_id: "task_ref_1"');
  expect(chat.args.args!.user_text).not.toContain(itemId);
  expect(chat.args.args!.queue_item_ids).toEqual([itemId]);
  expect(chat.args.args!.queue_snapshot).toEqual(expect.arrayContaining([
    expect.objectContaining({ id: itemId, state: "running" }),
  ]));
});
