// 任务队列感知底座 e2e(2026-10-10,spec §10,Task 9):
//   ① 派发 → busy/idle → perceive → completed → done 留痕(不再删除)+
//      queue_snapshot 排除 done;
//   ② uncertain × 5 → failed(sensing_failed)→ TodoDock「标记完成」
//      人工路径 → done(verdictSummary=用户人工确认);
//   ③ coding 关闭边沿 → 汇报回合(mustReply host turn,只读无自报写入);
//   ④ 汇报回合 terminal_write 自报:已授权直写 agent_command / 未授权
//      弹卡不批准退化只读,两分支拆两个 test(照 tui-control-grant.spec.ts
//      的多场景分页先例,同一 test 里新开页面上下文过重)。
// 时序断言一律 expect.poll(AGENTS.md 时序三反模式);harness 与事件驱动
// 范式照 cross-agent-todo.spec.ts(helper 是有意的副本而非抽公共文件:
// 两个 spec 独立演进,e2e helper 抽取是独立工作)。
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

const SEED_PANE = "tab_seed_1";
const QUEUE_PANE = "pane_queue_1";
const AGENT = "kimi-code";

// seedStore 与 cross-agent-todo.spec.ts 同一份(函数体自包含约束同:
// addInitScript(fn) 的函数体被 toString 序列化,闭包变量带不过去)。
// version 51 照旧 —— migrate 51→58 的 todoList 直通分支不受本计划影响。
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
      must_reply?: boolean;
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

// 等 boot 的三条异步链落定再发事件(照 cross-agent-todo.spec.ts
// waitHarnessReady):tui:interaction listener 注册 / auth snapshot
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
  // apiKey 闸静默回滚,与 boot 的 initSecretsFromKeychain 竞速必偶发。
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

/** 页级 enqueue 薄包装(__YH_E2E__.enqueueQueueTask 的 page.evaluate 壳),
 *  返回新条目 id。 */
function enqueueQueueTask(
  page: import("@playwright/test").Page,
  pane: string,
  title: string,
): Promise<string> {
  return page.evaluate(
    ([p, t]) =>
      window.__YH_E2E__.enqueueQueueTask({
        title: t, brief: "b", agentId: "kimi-code", paneId: p,
      }),
    [pane, title] as const,
  );
}

/** 从 boot 到「感知回合已发出」的公共链路(driveToVerifyTurn 的感知底座
 *  改名拷贝,断言串「队列任务验收」→「队列感知」):seed pending → 展开
 *  dock → 点派发 → 派发回合 settle(wroteOk)→ idle 触发感知回合。
 *  返回条目 id。 */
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

/** ④ 共用现场:pane_queue_1 播种进 tabs(只进 panes 映射不进 layout,
 *  findPaneById 只查 panes)+ coding 暂关注入 idle 把 pane 注册进
 *  runningAgents(idle 态;watcher 不再自动起 host 回合,此处沿用既有
 *  coding 开关隔离 fixture,同 adopt 用例先例)+ coding 重开。
 *  结束后注册表里 pane_queue_1 是 idle 实例 —— 汇报自报链路的
 *  getRunningAgent 闸与 waitSelfReportSettled 的 idle 判定都靠它。
 *  注意(App.tsx 的 coding 开边沿 effect):翻回 coding 开会全量重拉
 *  agent_status_snapshot 并 reconcile —— snapshot 没有的条目按「已退出」
 *  抹掉,所以翻回前必须用 setAgentStatusSnapshot 把该 pane 喂给 shim
 *  (生产里 watcher 快照本就带它)。 */
async function seedQueuePaneIdle(page: import("@playwright/test").Page) {
  await page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const store = w.__zustandStore__ as {
      getState: () => {
        terminal: { tabs: Array<{ id: string; panes: Record<string, unknown> }> };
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
  // coding 关:handleCodingInteraction 走 drop_coding_mode_off 不起回合;
  // runningAgents 的 upsert 不受 coding 闸(事实状态,与回合判闸无关)。
  await emitIdle(page, QUEUE_PANE);
  await page.evaluate(() => {
    window.__YH_E2E__.setAgentStatusSnapshot([
      {
        tab_id: "pane_queue_1",
        agent_id: "kimi-code",
        display_name: "Kimi Code",
        state: "idle",
        excerpt: "",
        options: [],
      },
    ]);
  });
  await page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const store = w.__zustandStore__ as {
      setState: (partial: Record<string, unknown>) => void;
    };
    store.setState({ codingMode: true });
  });
  // 注册表落定(snapshot 回填是 promise;异步未落定即读是时序反模式 §3)。
  await expect
    .poll(async () =>
      page.evaluate(async () => {
        const m = await import("/src/lib/runningAgents.ts");
        return m.getRunningAgent("pane_queue_1")?.state ?? null;
      }),
    )
    .toBe("idle");
}

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  await page.addInitScript(seedStore);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await waitHarnessReady(page);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
});

test("① 派发 → perceive → completed → done 留痕 + 快照排除", async ({ page }) => {
  const itemId = await driveToPerceiveTurn(page, {
    title: "联调登录页",
    brief: "验收标准:登录跳转",
  });
  // completed verdict + evidence(对照 cross-agent-todo.spec.ts 旧 pass 用例,
  // report 必须落在 perceive 回合在途时)。
  await page.evaluate((id) => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "queue_mutation_requested",
      mutation_id: "qm_report_completed_1",
      conversation_id: "c_e2e",
      action: "report",
      item_id: id,
      verdict: "completed",
      verdict_summary: "登录跳转验证通过",
      evidence: "git log 新增 2 个 commit",
    });
  }, itemId);
  // 先等 completed 落 done(verdict 处理的落定信号)再发 chat_finished:
  // queue_mutation 经动态 import 的 .then 分发(handleQueueMutation),
  // 首次还含 Vite 模块拉取 —— 同批/紧随发 chat_finished 会被 settle
  // 抢在前面,verdict 变迟到结论被忽略,条目滞留 running。
  await expect
    .poll(async () => {
      const list = await readTodoList<{ id: string; state: string; evidence?: string }[]>(page);
      const hit = list.find((t) => t.id === itemId);
      return hit ? `${hit.state}:${hit.evidence ?? ""}` : "gone";
    })
    .toBe("done:git log 新增 2 个 commit");
  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "chat_finished", conversation_id: "c_e2e", message_id: "m_p",
      finish_reason: "stop", error: null,
    });
  });
  await waitQueueTurnSettled(page);
  // 快照排除 done:已发出的 llm_chat 里 queue_snapshot 无 done 条目。
  const calls = await llmChatCalls(page);
  for (const c of calls) {
    expect(c.args.args?.queue_snapshot?.some((i) => i.state === "done") ?? false).toBe(false);
  }
});

test("② uncertain × 5 → sensing_failed → 标记完成人工路径", async ({ page }) => {
  await page.evaluate(
    (pane) => window.__YH_E2E__.grantTerminalWrite(pane, "kimi-code"),
    QUEUE_PANE,
  );
  const itemId = await enqueueQueueTask(page, QUEUE_PANE, "联调登录页");
  // 注入时钟(PERCEIVE_MIN_INTERVAL_MS=30s 感知防抖:连续两轮 idle 触发
  // 之间必须推时钟越过防抖窗,等真实墙钟是绝对阈值反模式 §1;阈值由
  // 常量推导,语义硬顶 = SENSING_STUCK_MAX=5 轮)。
  await page.evaluate(async () => {
    const w = window as unknown as Record<string, unknown>;
    w.__queueFakeNow = 1_700_000_000_000;
    const m = await import("/src/lib/handoffDispatch.ts");
    m.__setQueueClockForTests(() => w.__queueFakeNow as number);
  });
  // 预取 queueMutations(queue_mutation 事件经动态 import 分发,首次含
  // Vite 模块拉取;预取后「report evaluate → chat_finished evaluate」之间
  // microtask 必然落定,显式 uncertain 路径确定性生效)。
  await page.evaluate(() => import("/src/lib/queueMutations.ts"));
  // 直接置 running(绕过派发,聚焦感知收敛;页内 store action)。
  await page.evaluate(async (id) => {
    const w = window as unknown as { __zustandStore__: { getState(): { markAgentTodoRunning(id: string, paneId: string): boolean } } };
    await w.__zustandStore__.getState().markAgentTodoRunning(id, "pane_queue_1");
  }, itemId);
  // 5 轮 perceive → uncertain(SENSING_STUCK_MAX=5,墙钟无关:
  // 每轮由 settle 驱动,计数由引擎内部累加;轮次上限由常量推导)。
  for (let round = 0; round < 5; round++) {
    // 每轮先推 31s 越过感知防抖(PERCEIVE_MIN_INTERVAL_MS=30s 推导)。
    await page.evaluate(() => {
      const w = window as unknown as Record<string, number>;
      w.__queueFakeNow = (w.__queueFakeNow ?? 0) + 31_000;
    });
    await emitIdle(page, QUEUE_PANE);
    await expect
      .poll(async () =>
        page.evaluate(async () => {
          const m = await import("/src/lib/handoffDispatch.ts");
          return m.getActiveQueueTurn()?.phase ?? null;
        }),
      )
      .toBe("perceive");
    // report 与 chat_finished 拆两次 evaluate:queue_mutation 经动态
    // import 的 .then 落 handleQueueMutation,与 chat_finished 同批同步
    // 派发会被 settle 抢在前面(verdict 变迟到结论被忽略;IPC 往返之间
    // microtask 自然落定,同 settleDispatchTurnOk 注释纪律)。
    await page.evaluate(
      ([id, n]) => {
        window.__YH_E2E__.emitLlmEvent({
          kind: "queue_mutation_requested",
          mutation_id: `qm_uncertain_${n}`,
          conversation_id: "c_e2e",
          action: "report",
          item_id: id,
          verdict: "uncertain",
          verdict_summary: `证据不足 ${n}`,
        });
      },
      [itemId, round] as const,
    );
    await page.evaluate((n) => {
      window.__YH_E2E__.emitLlmEvent({
        kind: "chat_finished", conversation_id: "c_e2e", message_id: `m_u_${n}`,
        finish_reason: "stop", error: null,
      });
    }, round);
    await waitQueueTurnSettled(page);
  }
  // 第 5 次落 failed(sensing_failed),TodoDock 出「重新观察/标记完成」。
  await expect
    .poll(async () => {
      const list = await readTodoList<{ id: string; state: string; failCause?: string }[]>(page);
      const hit = list.find((t) => t.id === itemId);
      return `${hit?.state}/${hit?.failCause ?? ""}`;
    })
    .toBe("failed/sensing_failed");
  await page.getByTestId("todo-dock-summary").click();
  await page.getByTestId(`todo-markdone-${itemId}`).click();
  await expect
    .poll(async () => {
      const list = await readTodoList<{ id: string; state: string; verdictSummary?: string }[]>(page);
      const hit = list.find((t) => t.id === itemId);
      return `${hit?.state}/${hit?.verdictSummary ?? ""}`;
    })
    .toBe("done/用户人工确认完成");
});

test("③ coding 关闭边沿 → 汇报回合(只读,无自报写入)", async ({ page }) => {
  await enqueueQueueTask(page, QUEUE_PANE, "联调登录页");
  // 关 coding(store 直写,覆盖顶栏/菜单/付费丢失三条路径的共同终点)。
  await page.evaluate(() => {
    const w = window as unknown as { __zustandStore__: { getState(): { codingMode: boolean }; setState(p: { codingMode: boolean }): void } };
    w.__zustandStore__.setState({ codingMode: false });
  });
  // 汇报回合(mustReply host turn):user_text 含「进展汇总」。
  await expect
    .poll(async () => {
      const calls = await llmChatCalls(page);
      return calls.some((c) => (c.args.args?.user_text ?? "").includes("进展汇总"));
    })
    .toBe(true);
  const [reportChat] = (await llmChatCalls(page)).filter((c) =>
    (c.args.args?.user_text ?? "").includes("进展汇总"),
  );
  expect(reportChat.args.args!.host_turn).toBe(true);
  expect(reportChat.args.args!.must_reply).toBe(true);
  // coding 关:不发起 agent_command 自报(汇报落定后再读 invoke log,
  // 异步未落定即读是时序反模式 §3)。
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(log.filter((c) => c.cmd === "agent_command")).toHaveLength(0);
});

test("④ 汇报自报:已授权直写 agent_command,汇总回合照常", async ({ page }) => {
  await seedQueuePaneIdle(page);
  await enqueueQueueTask(page, QUEUE_PANE, "联调登录页");
  // 预授权(页内经 controlGrants.__grantForTests 的 shim 包装):已授权
  // 分支不经授权卡,汇总直接 agentCommand 自报写入。
  await page.evaluate(
    (pane) => window.__YH_E2E__.grantTerminalWrite(pane, "kimi-code"),
    QUEUE_PANE,
  );
  await page.getByTestId("todo-dock-summary").click();
  await page.getByTestId("todo-report-progress").click();
  // 已授权 → 直接 agent_command(恰好一次:该 pane 唯一任务 pane)。
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.filter((c) => c.cmd === "agent_command").length;
    })
    .toBe(1);
  // 自报落屏(pane 本就在 idle,waitSelfReportSettled 首 tick 即过)→
  // 汇总回合照常起跑。
  await expect
    .poll(async () =>
      (await llmChatCalls(page)).filter((c) =>
        (c.args.args?.user_text ?? "").includes("进展汇总"),
      ).length,
    )
    .toBeGreaterThan(0);
});

test("④ 汇报自报:未授权弹卡不批准,退化只读不写 pane", async ({ page }) => {
  await seedQueuePaneIdle(page);
  await enqueueQueueTask(page, QUEUE_PANE, "联调登录页");
  // 不授权:control_grant_request 弹卡(shim 恒返回 "emitted",不批准)→
  // 登记待汇报,本轮不写;汇总回合退化只读照常起跑。
  await page.getByTestId("todo-dock-summary").click();
  await page.getByTestId("todo-report-progress").click();
  // 先等汇总回合落定再读 invoke log(异步未落定即读是时序反模式 §3)。
  await expect
    .poll(async () =>
      (await llmChatCalls(page)).filter((c) =>
        (c.args.args?.user_text ?? "").includes("进展汇总"),
      ).length,
    )
    .toBeGreaterThan(0);
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(log.filter((c) => c.cmd === "control_grant_request")).toHaveLength(1);
  // 拒绝路径:整段流程没有一次自报写入。
  expect(log.filter((c) => c.cmd === "agent_command")).toHaveLength(0);
});
