// P1 Task 9 (2026-08-16): chat 控制 tab 授权流 e2e。
// Rust terminal_write 命中未授权 tab 时 emit tui_control_grant_requested
// (llm channel, snake_case 字段) → 前端 llmEventListener 向消息流 append
// 授权卡片(grant-card,Task 3 卡片化契约)→ 用户决定经
// control_grant_respond(snake_case 参数)回写 Rust 授权表,卡片翻终态摘要
// (grant-summary,data-status = granted/denied/superseded/expired)。
// 这里用 __YH_E2E__.emitLlmEvent 模拟 Rust 侧事件,断言三条路径:
//   允许 → control_grant_respond { allow: true }  + data-status="granted"
//   拒绝 → control_grant_respond { allow: false } + data-status="denied"
//   同 tab 第二次请求 → 旧卡翻 superseded,新卡允许时回写新 pid
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // 与 chat.spec.ts 相同的预置:跳过"请先配 API key"提示 + 一个存活 tab,
  // 让 boot effect 走完、llm listener 安装完毕。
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
      }),
    );
  });
});

async function emitGrantRequest(
  page: import("@playwright/test").Page,
  args: { tabId: string; agentId: string; pid: number },
) {
  await page.evaluate(({ tabId, agentId, pid }) => {
    // 与 chat.spec.ts 相同:固定 conversationId,使事件不被 listener 的
    // conversation_id 闸门丢弃(未开始 turn 时闸门放行,这里对齐惯例)。
    window.__YH_E2E__.setConversationId("c_e2e");
    window.__YH_E2E__.emitLlmEvent({
      kind: "tui_control_grant_requested",
      conversation_id: "c_e2e",
      // 本事件 wire 上没有 message_id(shim 类型已按此建模)。
      tab_id: tabId,
      agent_id: agentId,
      pid,
      ts: 0,
    });
  }, args);
}

async function grantRespondCalls(page: import("@playwright/test").Page) {
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  return log.filter((c) => c.cmd === "control_grant_respond");
}

test("授权请求事件 → 卡片 → 允许 → 回写 allow=true", async ({ page }) => {
  await page.goto("/");
  // 等 shell 就绪(boot 完成,llm listener 已安装)
  await waitForBoot(page, { timeout: 15_000 });
  // 清掉 boot 期间的 invoke,只留本用例的调用
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  await emitGrantRequest(page, {
    tabId: "tab_seed_1",
    agentId: "claude-code",
    pid: 8152,
  });

  const card = page.getByTestId("grant-card");
  await expect(card).toBeVisible();
  // 文案含 agent 名;2026-09-07(简单有效)起不再显示裸 pid ——
  // 「授权绑定当前进程」由文案表达,pid 数字对用户无行动价值。
  // 卡片正文与原 modal 同一 common:controlGrant.message 文案源。
  await expect(card).toContainText("claude-code");
  await expect(card).not.toContainText("8152");

  await page.getByTestId("grant-allow").click();
  await expect(page.getByTestId("grant-summary")).toHaveAttribute(
    "data-status",
    "granted",
  );

  const calls = await grantRespondCalls(page);
  expect(calls).toHaveLength(1);
  expect(calls[0].args).toMatchObject({
    tab_id: "tab_seed_1",
    agent_id: "claude-code",
    pid: 8152,
    allow: true,
  });
});

test("授权请求事件 → 卡片 → 拒绝 → 回写 allow=false", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  await emitGrantRequest(page, {
    tabId: "tab_seed_1",
    agentId: "kimi-code",
    pid: 9200,
  });

  const card = page.getByTestId("grant-card");
  await expect(card).toBeVisible();
  await expect(card).toContainText("kimi-code");

  await page.getByTestId("grant-deny").click();
  await expect(page.getByTestId("grant-summary")).toHaveAttribute(
    "data-status",
    "denied",
  );

  const calls = await grantRespondCalls(page);
  expect(calls).toHaveLength(1);
  expect(calls[0].args).toMatchObject({
    tab_id: "tab_seed_1",
    agent_id: "kimi-code",
    pid: 9200,
    allow: false,
  });
});

test("同 tab 第二次授权请求取代第一张卡片", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  await emitGrantRequest(page, {
    tabId: "tab_seed_1",
    agentId: "kimi-code",
    pid: 9200,
  });
  await expect(page.getByTestId("grant-card")).toBeVisible();
  await emitGrantRequest(page, {
    tabId: "tab_seed_1",
    agentId: "kimi-code",
    pid: 9300,
  });

  // 旧卡翻 superseded 摘要,新卡仍 pending(同一 tab 同一时刻只一张待决卡)。
  await expect(page.getByTestId("grant-summary").first()).toHaveAttribute(
    "data-status",
    "superseded",
  );
  await expect(page.getByTestId("grant-card")).toBeVisible();

  // 点新卡的允许 → respond 携带新 pid。
  await page.getByTestId("grant-allow").click();

  const calls = await grantRespondCalls(page);
  expect(calls).toHaveLength(1);
  expect(calls[0].args).toMatchObject({
    tab_id: "tab_seed_1",
    agent_id: "kimi-code",
    pid: 9300,
    allow: true,
  });
});

// 2026-09-22 决策链闭环(spec 2026-09-22-todolist-decision-chain-design
// §6,Task 9):点「派发」时目标 pane 未授权 → 不再只 toast 拒绝,而是
// 顺带请求授权(control_grant_request)+ 登记 pendingDispatch;批准后
// respondGrantRequest 分流回派发引擎重走完整闸序(断层 3 修复:不起
// 队列盲的裸补回合)。
const QUEUE_PANE = "pane_queue_1";

// 队列链路需要 coding 模式开 + 模型库条目回填 apiKey,上方 beforeEach
// 的 v22 种子没有这些字段 —— 本用例后注册一个 init script 覆盖
// localStorage(addInitScript 按注册顺序执行,后写胜出)。seed 形状与
// 版本选择照 cross-agent-todo.spec.ts seedStore(同分支实测可用:
// activeModelId 指到 shim 模型库 p_c0de0001 的模型(compound id),缺省 "builtin" 时
// initSecretsFromKeychain 不做 per-profile key 回填,seeded 明文
// apiKey 被迁移清掉后内存为空,派发回合静默不发)。
function seedQueueGrantStore() {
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

interface QueueLlmChatCall {
  cmd: string;
  args: {
    args?: {
      user_text?: string;
      host_turn?: boolean;
    };
  };
}

async function queueLlmChatCalls(
  page: import("@playwright/test").Page,
): Promise<QueueLlmChatCall[]> {
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  return log.filter((c) => c.cmd === "llm_chat") as unknown as QueueLlmChatCall[];
}

async function grantRequestCalls(page: import("@playwright/test").Page) {
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  return log.filter((c) => c.cmd === "control_grant_request");
}

test("队列派发顺带授权:no_grant 弹卡,批准后自动重新派发", async ({ page }) => {
  await page.addInitScript(seedQueueGrantStore);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  // 引擎 fireTurn 有 apiKey/auth 静默闸(静默回滚不报错):等 keychain
  // 回填与登录快照落定再操作,否则与 boot 竞速偶发不发回合(同
  // cross-agent-todo.spec.ts waitHarnessReady 的实测教训)。
  await expect(page.getByTestId("account-chip-logged-in")).toBeVisible({
    timeout: 15_000,
  });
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
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  // 目标 pane 不做 grantTerminalWrite:闸序停在 no_grant。QUEUE_PANE
  // 不播种进 terminal.tabs(派发闸与授权顺带链路都不含 pane 存活检查,
  // 隔离设计同 cross-agent-todo.spec.ts 头注释)。
  const itemId = await page.evaluate(
    (pane) =>
      window.__YH_E2E__.enqueueQueueTask({
        title: "联调登录页",
        brief: "验收标准:登录跳转",
        agentId: "kimi-code",
        paneId: pane,
      }),
    QUEUE_PANE,
  );
  expect(itemId).not.toBe("");

  // 展开 dock → 点「派发」(dispatchableNow:paneId 已在 target 上即
  // 前置可用,未授权不前置禁用)。
  await page.getByTestId("todo-dock-summary").click();
  const dispatchBtn = page.getByTestId(`todo-dispatch-${itemId}`);
  await expect(dispatchBtn).toBeEnabled();
  await dispatchBtn.click();

  // no_grant 顺带请求授权:control_grant_request(snake_case wire,
  // rename_all 锁在 Rust 侧)+ toast 告知「授权后自动派发」;条目保持
  // pending,不烧 attempts。
  await expect
    .poll(async () => (await grantRequestCalls(page)).length, {
      timeout: 10_000,
    })
    .toBe(1);
  const [grantReq] = await grantRequestCalls(page);
  expect(grantReq.args).toMatchObject({ tab_id: QUEUE_PANE });
  await expect(page.locator(".toast-container")).toContainText(
    "已请求终端写入授权,授权后自动派发",
  );
  await expect(page.getByTestId(`todo-row-${itemId}`)).toHaveAttribute(
    "data-state",
    "pending",
  );

  // 模拟 Rust 校验通过后 emit 的授权卡(回合外事件:conversation_id
  // 空串,llmEventListener 对该 kind 豁免会话闸门)。
  await page.evaluate((pane) => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "tui_control_grant_requested",
      conversation_id: "",
      tab_id: pane,
      agent_id: "kimi-code",
      pid: 9600,
      ts: 0,
    });
  }, QUEUE_PANE);
  const card = page.getByTestId("grant-card");
  await expect(card).toBeVisible();
  await expect(card).toContainText("kimi-code");

  // 点「允许」→ control_grant_respond 回写 + 卡片翻 granted。
  await page.getByTestId("grant-allow").click();
  await expect(page.getByTestId("grant-summary")).toHaveAttribute(
    "data-status",
    "granted",
  );
  await expect
    .poll(async () => (await grantRespondCalls(page)).length)
    .toBe(1);
  const [respond] = await grantRespondCalls(page);
  expect(respond.args).toMatchObject({
    tab_id: QUEUE_PANE,
    agent_id: "kimi-code",
    pid: 9600,
    allow: true,
  });

  // 批准分流:该 pane 有 pendingDispatch → 不起裸补回合,重走完整派发
  // 闸(此时已授权)→ host 派发回合;条目原子翻 running。
  await expect
    .poll(
      async () =>
        (await queueLlmChatCalls(page)).filter((c) =>
          c.args.args?.user_text?.includes("队列任务派发"),
        ).length,
      { timeout: 10_000 },
    )
    .toBeGreaterThan(0);
  const dispatchChat = (await queueLlmChatCalls(page)).find((c) =>
    c.args.args?.user_text?.includes("队列任务派发"),
  )!;
  expect(dispatchChat.args.args!.host_turn).toBe(true);
  expect(dispatchChat.args.args!.user_text).toContain("联调登录页");
  await expect(page.getByTestId(`todo-row-${itemId}`)).toHaveAttribute(
    "data-state",
    "running",
  );
});

// 2026-10-23 mid-turn 授权丢回合修复:授权卡在回合流式收尾窗口就可点击,
// 旧实现此刻静默跳过补回合(在途回合说完「请授权」就结束,没有下一次写入
// 会「自然吃到新授权」)。新语义:流式中批准 → 登记 deferred,回合结束
// (llmStreaming true→false 沿)后自动补 host 回合。
test("流式中批准授权卡:回合结束后自动补 host 回合(deferred resume)", async ({
  page,
}) => {
  // 与队列用例同理:runAgent 有 apiKey/auth 静默闸,需要 v51 种子 + 等
  // keychain 回填与登录快照落定,否则补回合静默不发 = 假绿。
  await page.addInitScript(seedQueueGrantStore);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await expect(page.getByTestId("account-chip-logged-in")).toBeVisible({
    timeout: 15_000,
  });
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
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  // 回合在途(流式中)→ 授权请求弹卡 → 点「允许」。
  await page.evaluate(() => window.__YH_E2E__.setLlmStreaming(true));
  await emitGrantRequest(page, {
    tabId: "tab_seed_1",
    agentId: "kimi-code",
    pid: 9200,
  });
  await expect(page.getByTestId("grant-card")).toBeVisible();
  await page.getByTestId("grant-allow").click();
  await expect(page.getByTestId("grant-summary")).toHaveAttribute(
    "data-status",
    "granted",
  );

  // 登记 deferred:同步点用 controlGrants 的登记计数(权威内存态),不用
  // toast 可见性 —— toast 5s 自动消失,慢 runner 上会在轮询到之前就没了,
  // 且 `.toast-container` 这类 CSS 选择器改样式即断(2026-10-23 review
  // round-8 minor)。deferredInfo 文案本身由
  // src/lib/__tests__/controlGrants.test.ts 的单元用例锁。
  await expect
    .poll(() => page.evaluate(() => window.__YH_E2E__.deferredResumeCount()), {
      timeout: 10_000,
    })
    .toBe(1);
  // 此刻不得有补发回合(按 resume 回合文本过滤,与无关的后台 host 回合隔离)。
  const resumeCalls = async () =>
    (await queueLlmChatCalls(page)).filter((c) =>
      c.args.args?.user_text?.includes("请重试刚才因未授权被暂停的写入"),
    );
  expect((await resumeCalls()).length).toBe(0);

  // 回合结束(streaming true→false 沿)→ 自动补 host 回合,请 agent 重试
  // 被暂停的写入。
  await page.evaluate(() => window.__YH_E2E__.setLlmStreaming(false));
  await expect
    .poll(async () => (await resumeCalls()).length, {
      timeout: 10_000,
    })
    .toBe(1);
  const [resume] = await resumeCalls();
  expect(resume.args.args?.host_turn).toBe(true);
  expect(resume.args.args?.user_text).toContain("kimi-code");
});
