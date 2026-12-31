// 跨 Agent ToDoList 主流程 e2e(2026-09-21 重设计,Task 15;取代
// unified-todo.spec.ts —— 全局 Todo 合并方向已被
// 2026-09-21-cross-agent-todolist-design.md 纠偏,待办清单还原纯记录,
// TodoDock 只承接 todoList 三态条目;2026-10-10 感知底座 Task 9:
// verify/observe 合并为 perceive,verdict 五值域,done 成为第四态留痕):
//   seed 一条 pending(带 target pane)→ TodoDock 默认收起、summary 可见 →
//   展开 → 点「派发」(dispatchableNow:paneId 已在 target 上即前置可用;
//   引擎闸要 coding 模式开 + 授权 + 无在途)→ host 派发回合 → 模拟
//   terminal_write 成功 + chat_finished 触发 settle → idle 触发感知回合 →
//   task_queue report completed → done 留痕(不再删除)+ done toast;
//   failed 行展示 failReason +「重试」回 pending。
// 时序断言一律 expect.poll(AGENTS.md 时序三反模式),harness 与事件驱动
// 范式照 agent-task-queue.spec.ts。
//
// 关键隔离设计(同 agent-task-queue.spec.ts):队列事件打在 QUEUE_PANE
// (未播种进 terminal.tabs)上 —— 同一条 tui:interaction 分发链里 coding
// watcher(handleCodingInteraction)对它走 drop_tab_gone 直接丢弃,而队列
// 引擎的感知触发(running + idle)与派发闸(paneId 已在 target 上)都不含
// pane 存活检查,spec 只锁队列链路本身。播种的 SEED_PANE 只用于让 D1 翻
// shellAlive。
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

const SEED_PANE = "tab_seed_1";
const QUEUE_PANE = "pane_queue_1";
const AGENT = "kimi-code";

// addInitScript(fn) 的种子函数必须自包含(函数体被 toString 序列化,闭包
// 变量带不过去),范式照 coding-mode-watch.spec.ts:8-52。
// persist v51 形状:tasks/taskFolders(记录型清单)+ todoList(跨 Agent
// 可执行条目)三 key,version 51(同版本 rehydrate 不走 migrate,tab 直接
// 给 v31+ 的 layout/panes 形状;version 必须与 store.ts 当前值一致 —— 差一
// 版就走 migrate,seeded 明文 apiKey 会被迁移清掉,派发回合静默不发)。
// 注意同版本 seed 不过 migrate,两个字段必须显式给(2026-09-21 Task 15
// 实测):① activeModelId 指到 shim 模型库 p_c0de0001 的模型(compound id)(chat 端点与下方 llm
// 配置一致)—— 缺省 "builtin" 时 initSecretsFromKeychain 不做 per-profile
// key 回填,seeded 明文 apiKey 被迁移清掉后内存为空,Chat 停在「请先配
// API key」;② modelLibrarySynced: true 防 boot 上推幻影 legacy profile。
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

function emitIdle(page: import("@playwright/test").Page, pane: string) {
  return page.evaluate((p) => {
    window.__YH_E2E__.emitInteractionEvent({
      kind: "idle",
      tab_id: p,
      agent_id: "kimi-code",
      excerpt: "",
    });
  }, pane);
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

// 等 boot 的三条异步链落定再发事件(照 agent-task-queue.spec.ts
// waitQueueHarnessReady):tui:interaction listener 注册 / auth snapshot
// 落定(引擎 fireTurn 有 auth 闸,未落定静默回滚)/ shellAlive 翻 true。
async function waitHarnessReady(page: import("@playwright/test").Page) {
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

/** 等引擎 activeTurn 清空(chat_finished → settleQueueTurn 走动态 import
 *  microtask,llmStreaming 翻 false 早于 settle —— 不能拿它当 settle 落定
 *  信号;idle 感知必须在 settle 之后发,否则被占位拒收回滚进 2 分钟
 *  reconcile 兜底)。页内动态 import 拿到同一模块实例(同 shim
 *  grantTerminalWrite 机制)。 */
async function waitQueueTurnSettled(page: import("@playwright/test").Page) {
  await expect
    .poll(
      async () =>
        page.evaluate(async () => {
          const m = await import("/src/lib/handoffDispatch.ts");
          return m.getActiveQueueTurn() === null;
        }),
      { timeout: 10_000 },
    )
    .toBe(true);
}

/** 驱动派发回合 settle:terminal_write 成功(wroteOk)+ chat_finished。
 *  必须拆两次 evaluate:noteQueueToolCall 经动态 import 的 .then 调用,
 *  若与 chat_finished 同批同步派发,chat_finished case 会先同步清掉
 *  pendingToolCallMeta —— microtask 里的 meta join 落空,wroteOk 永远
 *  置不上,settle 把条目误判「回合跑了但没写进去」回滚 pending(生产里
 *  两个事件相隔宏观任务,不会撞)。IPC 往返之间 microtask 自然落定。 */
async function settleDispatchTurnOk(page: import("@playwright/test").Page) {
  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_started",
      conversation_id: "c_e2e",
      message_id: "m_dispatch",
      tool_call_id: "tc_tw",
      name: "terminal_write",
      args: { tab_id: "pane_queue_1", text: "do it" },
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "tool_call_completed",
      conversation_id: "c_e2e",
      message_id: "m_dispatch",
      tool_call_id: "tc_tw",
      result: { output: "ok" },
      error: null,
    });
  });
  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "chat_finished",
      conversation_id: "c_e2e",
      message_id: "m_dispatch",
      finish_reason: "stop",
      error: null,
    });
  });
  await waitQueueTurnSettled(page);
}

/** 从 boot 到「感知回合已发出」的公共链路:seed pending → 展开 dock →
 *  点派发 → 派发回合 settle(wroteOk)→ idle 触发感知回合。返回条目 id。 */
async function driveToPerceiveTurn(
  page: import("@playwright/test").Page,
  todo: { title: string; brief: string; context?: string },
): Promise<string> {
  await page.evaluate(
    (pane) => window.__YH_E2E__.grantTerminalWrite(pane, "kimi-code"),
    QUEUE_PANE,
  );
  const itemId = await page.evaluate(
    ([pane, t]) =>
      window.__YH_E2E__.enqueueQueueTask({
        title: (t as { title: string }).title,
        brief: (t as { brief: string }).brief,
        agentId: "kimi-code",
        paneId: pane as string,
        ...((t as { context?: string }).context
          ? { context: (t as { context?: string }).context! }
          : {}),
      }),
    [QUEUE_PANE, todo],
  );
  expect(itemId).not.toBe("");

  // dock 默认收起:summary 单行可见、展开面板不渲染。
  const summary = page.getByTestId("todo-dock-summary");
  await expect(summary).toBeVisible();
  await expect(summary).toContainText("1 排队中");
  await expect(page.getByTestId("todo-dock")).toHaveCount(0);

  // 展开 → pending 行 + 「派发」前置可用(target.paneId 已指定)。
  await summary.click();
  const dock = page.getByTestId("todo-dock");
  await expect(dock).toBeVisible();
  const row = dock.getByTestId(`todo-row-${itemId}`);
  await expect(row).toHaveAttribute("data-state", "pending");
  const dispatchBtn = dock.getByTestId(`todo-dispatch-${itemId}`);
  await expect(dispatchBtn).toBeEnabled();

  // 点「派发」→ markAgentTodoRunning 原子落 running → host 派发回合。
  await dispatchBtn.click();
  await expect
    .poll(async () => (await llmChatCalls(page)).length, { timeout: 10_000 })
    .toBeGreaterThan(0);
  const [chat] = await llmChatCalls(page);
  const inner = chat.args.args!;
  expect(inner.host_turn).toBe(true);
  expect(inner.user_text).toContain("队列任务派发");
  expect(inner.user_text).toContain(todo.title);
  expect(inner.user_text).toContain(todo.brief);
  // queue_snapshot 随回合上 wire(task_queue 工具 list 的数据源)—— 派发闸
  // 已把条目翻成 running(四态,v58)。
  const snap = inner.queue_snapshot ?? [];
  expect(snap.some((q) => q.id === itemId && q.state === "running")).toBe(true);
  await expect(row).toHaveAttribute("data-state", "running");

  // 派发回合 settle(terminal_write 成功)→ idle 边沿触发感知回合。
  await settleDispatchTurnOk(page);
  await emitIdle(page, QUEUE_PANE);
  await expect
    .poll(
      async () =>
        (await llmChatCalls(page)).filter((c) =>
          c.args.args?.user_text?.includes("队列感知"),
        ).length,
      { timeout: 10_000 },
    )
    .toBeGreaterThan(0);
  return itemId;
}

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  await page.addInitScript(seedStore);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await waitHarnessReady(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
});

test("主流程:pending → dock 收起/展开 → 派发 → 感知 completed → done 留痕", async ({
  page,
}) => {
  const itemId = await driveToPerceiveTurn(page, {
    title: "联调登录页",
    brief: "验收标准:登录跳转",
    context: "tag v2.3.7 已推",
  });
  // context 随派发 prompt 转交(buildDispatchPrompt 的「源上下文摘要」行)。
  const [dispatchChat] = await llmChatCalls(page);
  expect(dispatchChat.args.args!.user_text).toContain("tag v2.3.7 已推");

  // 感知 completed(report 必须落在感知回合在途时:handleQueueMutation 校验
  // conversation_id === 当前回合;completed → completeAgentTodo 落 done
  // 留痕(2026-10-10 感知底座起不再删除)+ done toast)。
  await page.evaluate((id) => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "queue_mutation_requested",
      mutation_id: "qm_report_completed_1",
      conversation_id: "c_e2e",
      action: "report",
      item_id: id,
      verdict: "completed",
      verdict_summary: "登录跳转验证通过",
    });
  }, itemId);
  await expect
    .poll(async () =>
      (await readTodoList<Array<{ state: string; verdictSummary?: string }>>(page))
        .map((t) => `${t.state}:${t.verdictSummary ?? ""}`)
        .join(","),
    )
    .toBe("done:登录跳转验证通过");
  await expect(page.locator(".toast-container")).toContainText(
    "队列任务「联调登录页」验收通过,已标记完成",
  );

  // 感知回合收尾(settle 只还原绑定)+ done 留痕:dock 保留「已完成」
  // 折叠区,不再整体消失。
  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "chat_finished",
      conversation_id: "c_e2e",
      message_id: "m_perceive",
      finish_reason: "stop",
      error: null,
    });
  });
  await waitQueueTurnSettled(page);
  const doneToggle = page.getByTestId("todo-done-toggle");
  await expect(doneToggle).toContainText("已完成 · 1");
  await doneToggle.click();
  await expect(page.getByTestId(`todo-row-${itemId}`)).toHaveAttribute(
    "data-state",
    "done",
  );
  await expect(page.getByTestId(`todo-donereason-${itemId}`)).toContainText(
    "登录跳转验证通过",
  );
});

test("failed 行:展示 failReason + failed toast;「重试」回 pending", async ({
  page,
}) => {
  const itemId = await driveToPerceiveTurn(page, {
    title: "联调登录页",
    brief: "验收标准:登录跳转",
  });

  // 感知 failed → failed(agent_failed)+ failReason + failed toast。
  await page.evaluate((id) => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "queue_mutation_requested",
      mutation_id: "qm_report_failed_1",
      conversation_id: "c_e2e",
      action: "report",
      item_id: id,
      verdict: "failed",
      verdict_summary: "登录页仍是 404",
    });
  }, itemId);
  await expect
    .poll(async () =>
      (await readTodoList<Array<{ state: string; failReason?: string }>>(page))
        .map((t) => `${t.state}:${t.failReason ?? ""}`)
        .join(","),
    )
    .toBe("failed:登录页仍是 404");
  await expect(page.locator(".toast-container")).toContainText(
    "队列任务「联调登录页」失败",
  );

  // failed 行:原因行可见 + 「重试」/「删除」操作,不再有「派发」。
  const dock = page.getByTestId("todo-dock");
  const row = dock.getByTestId(`todo-row-${itemId}`);
  await expect(row).toHaveAttribute("data-state", "failed");
  await expect(dock.getByTestId(`todo-failreason-${itemId}`)).toContainText(
    "登录页仍是 404",
  );
  await expect(dock.getByTestId(`todo-dispatch-${itemId}`)).toHaveCount(0);

  // 感知回合收尾(引擎只受理 running 的 report,此处已 failed,settle 不再
  // 动条目)。settle 顺带起火反思回合(2026-09-25 commander spec §6.1:
  // failed(agent_failed) 结论登记 pendingReflectItemId → settleQueueTurn
  // 收尾时起火 reflect phase,占位 activeTurn)—— 先要等反思回合发出并
  // 收尾,引擎才真正空闲。
  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "chat_finished",
      conversation_id: "c_e2e",
      message_id: "m_perceive",
      finish_reason: "stop",
      error: null,
    });
  });
  await expect
    .poll(
      async () =>
        (await llmChatCalls(page)).filter((c) =>
          c.args.args?.user_text?.includes("队列任务反思"),
        ).length,
      { timeout: 10_000 },
    )
    .toBeGreaterThan(0);
  // 反思回合收尾(未给 reflect 结论:reflect 不迁状态,条目保持 failed)。
  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "chat_finished",
      conversation_id: "c_e2e",
      message_id: "m_reflect",
      finish_reason: "stop",
      error: null,
    });
  });
  await waitQueueTurnSettled(page);

  // 「重试」→ 回 pending:attempts 清零、failReason/dispatchedAt 清掉,
  // 「派发」按钮重新出现。
  await dock.getByTestId(`todo-retry-${itemId}`).click();
  await expect
    .poll(async () =>
      (await readTodoList<Array<{ state: string; attempts: number; failReason?: string }>>(page))
        .map((t) => `${t.state}:${t.attempts}:${t.failReason ?? ""}`)
        .join(","),
    )
    .toBe("pending:0:");
  await expect(row).toHaveAttribute("data-state", "pending");
  await expect(dock.getByTestId(`todo-failreason-${itemId}`)).toHaveCount(0);
  await expect(dock.getByTestId(`todo-dispatch-${itemId}`)).toBeVisible();
});

test("task_queue create mutation(不显式传 dispatch 字段)落 pending,dock 出现条目", async ({
  page,
}) => {
  // queue_mutation_requested 只受理「当前桌面回合」
  // (handleQueueMutation 的 conversation_id 校验)—— 先发一条普通消息
  // 让 turn 在飞(shim 非 live 模式不会自发 chat_finished,turn 保持)。
  const composer = page.getByTestId("composer-input");
  await composer.fill("hi");
  await composer.press("Enter");
  await expect
    .poll(async () => (await llmChatCalls(page)).length, { timeout: 10_000 })
    .toBeGreaterThan(0);

  // v50 起 create 不再携带 dispatch_mode / 状态字段(自动派发已删):一律
  // 落 pending 等时机询问或用户手动派发。
  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "queue_mutation_requested",
      mutation_id: "qm_create_1",
      conversation_id: "c_e2e",
      action: "create",
      title: "写发布脚本",
      brief: "npm run release 全链路",
      target_agent_id: "kimi-code",
    });
  });
  await expect
    .poll(async () =>
      (await readTodoList<Array<{ state: string; title: string }>>(page))
        .map((t) => `${t.state}:${t.title}`)
        .join(","),
    )
    .toBe("pending:写发布脚本");
  await expect(page.getByTestId("todo-dock-summary")).toContainText("1 排队中");
});

// 2026-09-26 接管(spec 2026-09-26-todo-adopt-realtime-design §4/§5;
// 2026-10-10 感知底座:验收回合并入 perceive,report completed 落 done
// 留痕不再删除):
// 「agent 自行完成任务」场景由 adopt 接管 —— busy 边沿认领(条目转
// running,dock 实时翻「执行中」而非「排队中」)→ idle 边沿自动起感知
// 回合 → LLM report completed → done 留痕(completeAgentTodo + toast),
// 全程不需要用户点派发、也不需要手动说「验收它」。
// (本用例在 09-22 锁的是「边沿 → 观察回合 → report done 核销」;接管后
// 钉 pane + 注册表 busy 的条目在 busy 边沿即转 running,观察值域不再
// 覆盖该场景 —— 观察回合的回归覆盖在 handoffDispatch.test.ts。)
test("agent 自行完成任务:busy 边沿接管 → idle 感知回合 → report completed 落 done 留痕", async ({
  page,
}) => {
  // 观察回合比派发/感知多两道闸,本用例的播种因此与既有用例不同:
  // ① firePerceiveTurn 要求 runningAgents 注册表里该 pane 当前
  //   state === "idle",而注册表的事件 upsert 有 findPaneById 守卫
  //   (未播种 pane 的事件不登记)—— QUEUE_PANE 必须进 terminal.tabs。
  //   pane 只进 panes 映射不进 layout 树:findPaneById 只查 panes,
  //   不渲染第二个 Terminal。
  // ② 沿用既有 fixture:关掉 codingMode 聚焦队列链路。watcher 不再
  //   自动起 host 汇报回合;观察回合被 busy 挡后由 settle sweep 重试,
  //   该协同有 vitest 覆盖,e2e 只锁「边沿 → 观察 → 核销」。
  await page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const store = w.__zustandStore__ as {
      getState: () => {
        terminal: {
          tabs: Array<{ id: string; panes: Record<string, unknown> }>;
        };
      };
      setState: (partial: Record<string, unknown>) => void;
    };
    const st = store.getState();
    store.setState({
      codingMode: false,
      terminal: {
        ...st.terminal,
        tabs: st.terminal.tabs.map((t) =>
          t.id === "tab_seed_1"
            ? {
                ...t,
                panes: {
                  ...t.panes,
                  pane_queue_1: {
                    id: "pane_queue_1",
                    sessionId: "",
                    title: "kimi-queue",
                    cwd: "~/.kaya",
                    hasForeground: true,
                    status: "alive",
                    createdAt: 2,
                  },
                },
              }
            : t,
        ),
      },
    });
  });

  const itemId = await page.evaluate(() =>
    window.__YH_E2E__.enqueueQueueTask({
      title: "联调登录页",
      brief: "验收标准:登录跳转",
      agentId: "kimi-code",
      paneId: "pane_queue_1",
    }),
  );
  expect(itemId).not.toBe("");
  const summary = page.getByTestId("todo-dock-summary");
  await expect(summary).toContainText("1 排队中");
  // 展开 dock 让条目行渲染(收起态只有 summary,不渲染 todo-row-*)。
  await summary.click();
  const row = page.getByTestId(`todo-row-${itemId}`);
  await expect(row).toHaveAttribute("data-state", "pending");

  // busy 边沿:注册表(busy 事件已 upsert)确认目标在忙 → 接管为 running
  // (attempts 不烧,记 adopted),dock 实时翻「执行中」。拆两次 evaluate
  // 让两个事件各占一个宏观任务,与生产 watcher 的到达节奏一致。
  await page.evaluate(() => {
    window.__YH_E2E__.emitInteractionEvent({
      kind: "busy",
      tab_id: "pane_queue_1",
      agent_id: "kimi-code",
      excerpt: "正在改登录页跳转逻辑",
    });
  });
  await expect(row).toHaveAttribute("data-state", "running");
  await expect
    .poll(async () =>
      (await readTodoList<Array<{ attempts: number; adopted?: boolean }>>(page))
        .map((t) => `${t.attempts}:${t.adopted ?? ""}`)
        .join(","),
    )
    .toBe("0:true");

  // agent 完工转 idle:既有 running 感知路径起火(无需手动派发)。
  await page.evaluate(() => {
    window.__YH_E2E__.emitInteractionEvent({
      kind: "idle",
      tab_id: "pane_queue_1",
      agent_id: "kimi-code",
      excerpt: "",
    });
  });

  // host 感知回合:payload 含「队列感知」标记与条目的 item_id/标题。
  await expect
    .poll(
      async () =>
        (await llmChatCalls(page)).filter((c) =>
          c.args.args?.user_text?.includes("队列感知"),
        ).length,
      { timeout: 10_000 },
    )
    .toBeGreaterThan(0);
  const perceiveChat = (await llmChatCalls(page)).find((c) =>
    c.args.args?.user_text?.includes("队列感知"),
  )!;
  const perceiveInner = perceiveChat.args.args!;
  expect(perceiveInner.host_turn).toBe(true);
  expect(perceiveInner.user_text).toContain('item_id: "task_ref_1"');
  expect(perceiveInner.user_text).not.toContain(itemId);
  expect(perceiveInner.queue_item_ids).toEqual([itemId]);
  expect(perceiveInner.queue_snapshot).toEqual(expect.arrayContaining([
    expect.objectContaining({ id: itemId, state: "running" }),
  ]));
  expect(perceiveInner.user_text).toContain("联调登录页");
  // 感知不迁状态:回合在飞期间条目仍是 running。
  await expect(row).toHaveAttribute("data-state", "running");

  // LLM 读屏对照验收标准给出 completed(感知五值域,queueMutations 路由到
  // notifyPerceiveVerdict;conversation_id 校验同感知链路,shim 的
  // llm_new_conversation 恒返 c_e2e)。
  await page.evaluate((id) => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "queue_mutation_requested",
      mutation_id: "qm_adopt_completed_1",
      conversation_id: "c_e2e",
      action: "report",
      item_id: id,
      verdict: "completed",
      verdict_summary: "登录跳转已实现并自测通过",
    });
  }, itemId);
  // completed → done 留痕(2026-10-10 起不再删除)+ toast 告知。
  await expect
    .poll(async () =>
      (await readTodoList<Array<{ state: string; verdictSummary?: string }>>(page))
        .map((t) => `${t.state}:${t.verdictSummary ?? ""}`)
        .join(","),
    )
    .toBe("done:登录跳转已实现并自测通过");
  await expect(page.locator(".toast-container")).toContainText(
    "队列任务「联调登录页」验收通过,已标记完成",
  );

  // 感知回合收尾(settle 只还原绑定)+ done 留痕:dock 保留「已完成」
  // 折叠区,不再整体消失。
  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "chat_finished",
      conversation_id: "c_e2e",
      message_id: "m_perceive",
      finish_reason: "stop",
      error: null,
    });
  });
  await waitQueueTurnSettled(page);
  await expect(page.getByTestId("todo-done-toggle")).toContainText("已完成 · 1");
});
