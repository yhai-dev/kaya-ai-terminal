// 运行中 Agent 实例级运行时配置 e2e(2026-10-29 Task 6,spec
// docs/superpowers/specs/2026-10-29-agent-runtime-config-design.md):
//   1. 忙碌时保存 → 零执行;该实例报空闲后自动执行一次(结果回灌状态栏);
//   2. 模型 / 思考 / Permission 一次提交:**wire 载荷**字段有序(后端的逐
//      字段执行顺序由 Rust 侧 tests::supported_fields_run_in_fixed_order 锁,
//      本 spec 不重复断言后端顺序);
//   3. 远程实例只读(无配置入口);
//   4. 实例退出 → 待生效意图作废,不执行;
//   5. 同类型换实例 → 后端代号闸零写入,旧意图作废(不是可见错误);
//   6. 执行期不可用(not_idle)→ **命令级拒绝**,保持待生效,不算可见错误;
//   7. 全部字段失败 → 零成功:不回灌状态栏,既有状态不被抹掉;
//   8. 部分字段成功 → 状态栏**合并**回灌,无关既有字段不被抹掉;
//   9. 执行失败可见 + 手动重试。
//
// 全部走 mock Tauri(shim):不发真实按键、不碰真实 agent 会话、不改外部
// CLI 安装。
//
// 时序纪律(AGENTS.md 时序三反模式):一律 expect.poll / toBeVisible 等
// 落定;waitForTimeout 只用于负向断言(退出后不执行)的观察窗口 —— 窗口
// 越宽松断言越强,慢 runner 不会假红。
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";
import { seedStore } from "./helpers/hotkey";

const PANE = "pane-1";
const AGENT = "claude-code";

/**
 * store 种子(version 64 当前 shape:migrate 不跑,payload 原样 rehydrate)。
 *
 * `agentsSidebarOpen: true` —— 侧栏常驻展开，实例配置从更多操作进入。
 * `codingMode: true` —— 非 coding 时侧栏降级为置灰 rail,卡片不渲染。
 */
function seedState() {
  return {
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
    terminal: {
      tabs: [
        {
          id: "tab_seed_1",
          layout: { kind: "leaf", paneId: PANE },
          panes: {
            [PANE]: {
              id: PANE,
              title: "claude",
              createdAt: 1,
              cwd: "~/.kaya",
              status: "alive",
            },
          },
          activePaneId: PANE,
          createdAt: 1,
        },
      ],
      activeTabId: "tab_seed_1",
    },
    codingMode: true,
    shellAlive: true,
    viewMode: "split",
    lastActivePane: "terminal",
    agentsSidebarOpen: true,
  };
}

/** 首屏 agent 快照(全量 reconcile 的唯一来源)。 */
function snapshot(state: "idle" | "running", status?: Record<string, string>, agentId = AGENT) {
  return [
    {
      tab_id: PANE,
      agent_id: agentId,
      display_name: agentId === "kimi-code" ? "Kimi Code" : "Claude Code",
      state,
      excerpt: "",
      options: [],
      ...(status ? { status } : {}),
    },
  ];
}

/**
 * 启动页面并把运行中 agent 种成给定状态。
 *
 * `status` = 屏幕上**已经存在**的状态段(模型 / 思考 / 权限)—— 用来验证
 * 执行后的状态回灌是「合并」而不是「整份替换」。
 */
async function boot(
  page: import("@playwright/test").Page,
  state: "idle" | "running",
  status?: Record<string, string>,
  agentId = AGENT,
) {
  await installTauriShim(page);
  // init script 按注册序执行:shim 先装好 __YH_E2E__,这里再覆写快照。
  await page.addInitScript((entries) => {
    window.__YH_E2E__.setAgentStatusSnapshot(entries);
  }, snapshot(state, status, agentId));
  await seedStore(page, seedState(), 64);
  await page.goto("/");
  await waitForBoot(page);
  await expect(page.getByTestId(`agents-sidebar-item-${PANE}`)).toBeVisible();
  await page.getByTestId(`agents-sidebar-item-${PANE}`).locator("summary").click();
}

/** 一次 `agent_runtime_config_apply` 的 wire 入参(camelCase 顶层)。 */
interface RuntimeApplyCall {
  tabId: string;
  agentId: string;
  changes: Record<string, string>;
  /** 实例代号是**不透明字符串**(`<pid>:<started_at>`)—— 数字形态在真实
   *  系统上会溢出 u64 / 超出 JS 安全整数范围(2026-10-30 review M2)。 */
  expectedGeneration?: string;
}

async function runtimeApplyCalls(
  page: import("@playwright/test").Page,
): Promise<RuntimeApplyCall[]> {
  return page.evaluate(() => window.__YH_E2E__.getRuntimeApplyCalls());
}

/** 驱动 watcher 的 tui:interaction 增量(状态迁移 / 退出 / 状态栏)。 */
async function emitInteraction(
  page: import("@playwright/test").Page,
  payload: {
    kind:
      | "waiting"
      | "resolved"
      | "idle"
      | "busy"
      | "agent_appeared"
      | "agent_exited"
      | "status_update";
    tab_id: string;
    agent_id: string;
    excerpt: string;
    options?: { key: string; label: string }[];
  },
) {
  await page.evaluate((p) => window.__YH_E2E__.emitInteractionEvent(p), payload);
}

/**
 * 让该 pane 的模型字段可选(经网关托管 + 凭据就绪 + 行支持思考)。
 *
 * 生产里模型列表来自**真实目录**(网关快照 × 模型库);shim 默认的模型库
 * 里没有带思考能力的行,思考档位会随「所选模型不支持思考」被禁用 —— 这里
 * 装一份专用目录:provider id 沿用 keychain 里已有 key 的 `p_c0de0001`
 * (凭据就绪),模型带 `capabilities: ["thinking"]` + 档位集合。
 */
async function enableModelField(
  page: import("@playwright/test").Page,
  agentId = "claude-code",
  efforts = ["low", "medium", "high"],
) {
  await page.evaluate(({ target, declared }) => {
    window.__YH_E2E__.setModelLibrary([
      {
        id: "p_c0de0001",
        name: "DeepSeek",
        chat: {
          base_url: "https://api.deepseek.com/v1",
          reasoning_model: null,
          thinking: "on",
          max_context_messages: 50,
        },
        anthropic: { base_url: "https://api.deepseek.com/v1" },
        openai: { base_url: "https://api.deepseek.com/v1" },
        models: [
          {
            id: "deepseek-v4-flash",
            capabilities: ["thinking"],
            thinking_efforts: declared,
          },
        ],
      },
    ]);
    // 该 agent 经网关接入(via_gateway = per-agent 网关开关)。
    window.__YH_E2E__.setModelConfig(target, {
      entry_id: "p_c0de0001",
      model_id: "deepseek-v4-flash",
      via_gateway: true,
    });
  }, { target: agentId, declared: efforts });
  // 网关「开着」→ 网关快照带全量目录(credential_ready 由此现算)。
  await page.evaluate(() => {
    const t = (
      window as unknown as {
        __TAURI_INTERNALS__: {
          invoke(cmd: string, args?: unknown): Promise<unknown>;
        };
      }
    ).__TAURI_INTERNALS__;
    return t.invoke("gateway_set_enabled", { args: { enabled: true } }).then(() =>
      t.invoke("gateway_set_flags", { args: { external_access: true } }),
    );
  });
}

test("忙碌保存后空闲自动生效,失败可重试", async ({ page }) => {
  await boot(page, "running");

  await page.getByTestId(`agent-runtime-config-open-${PANE}`).click();
  await expect(page.getByTestId(`agent-runtime-config-${PANE}`)).toBeVisible();
  await page.getByTestId(`agent-runtime-config-permission-${PANE}`).selectOption("auto");
  await page.getByTestId(`agent-runtime-config-save-${PANE}`).click();

  // 忙碌 → 只排队,零执行。
  await expect(page.getByTestId(`agent-runtime-config-state-${PANE}`)).toContainText(
    "待生效",
  );
  expect(await runtimeApplyCalls(page)).toHaveLength(0);

  // 该实例报空闲 → 自动执行一次。
  await emitInteraction(page, {
    kind: "idle",
    tab_id: PANE,
    agent_id: AGENT,
    excerpt: "",
    options: [],
  });
  await expect.poll(() => runtimeApplyCalls(page)).toHaveLength(1);
  const [call] = await runtimeApplyCalls(page);
  expect(call.tabId).toBe(PANE);
  expect(call.agentId).toBe(AGENT);
  expect(call.changes).toEqual({ permission: "auto" });
  // 保存时记下的实例代号随执行请求下行(后端执行前复核那道闸)。
  // 代号是**不透明字符串**(2026-10-30 最终评审 CRITICAL 1:数字形态会
  // 越界 / 被 IPC 舍入)。
  expect(typeof call.expectedGeneration).toBe("string");
  // 执行结果回灌状态栏(生产:registry → watcher 扇出 status_update)。
  // 状态栏把 Permission 渲染成 i18n 标签(`agentsSidebar.perm.auto`)。
  await expect(page.getByTestId(`agents-card-status-${PANE}`)).toContainText(
    "从不询问",
  );
});

test("Kimi Permission 已取得 session-only 证据:可编辑，思考仍可用", async ({ page }) => {
  await boot(page, "idle", undefined, "kimi-code");
  await enableModelField(page, "kimi-code");
  await page.getByTestId(`agent-runtime-config-open-${PANE}`).click();
  await expect(page.getByTestId(`agent-runtime-config-permission-${PANE}`)).toBeEnabled();
  await expect(page.getByTestId(`agent-runtime-config-thinking-${PANE}`)).toBeEnabled();
  expect(await runtimeApplyCalls(page)).toHaveLength(0);
});

test("四家 Agent 的模型 / 思考 / Permission 控件都已开放", async ({ page }) => {
  // 共同回归(前端侧):四家 × 三项的开放矩阵必须**全部可编辑** ——
  // 任一家被误关,这里立刻红。后端能力表由
  // `src-tauri/src/agent_runtime_config_tauri.rs::production_verified_fields`
  // 镜像,前端矩阵由 `src/lib/agentRuntimeConfig.ts` 镜像。
  for (const agentId of ["claude-code", "kimi-code", "opencode", "codex"]) {
    await boot(page, "idle", undefined, agentId);
    await enableModelField(page, agentId);
    await page.getByTestId(`agent-runtime-config-open-${PANE}`).click();
    await expect(
      page.getByTestId(`agent-runtime-config-model-${PANE}`),
      `${agentId} 的模型字段应可编辑`,
    ).toBeEnabled();
    await expect(
      page.getByTestId(`agent-runtime-config-thinking-${PANE}`),
      `${agentId} 的思考字段应可编辑`,
    ).toBeEnabled();
    await expect(
      page.getByTestId(`agent-runtime-config-permission-${PANE}`),
      `${agentId} 的 Permission 字段应可编辑`,
    ).toBeEnabled();
    expect(await runtimeApplyCalls(page)).toHaveLength(0);
  }
});

test("模型 / 思考 / Permission 一次提交:wire 载荷字段有序", async ({ page }) => {
  await boot(page, "idle");
  await enableModelField(page);

  await page.getByTestId(`agent-runtime-config-open-${PANE}`).click();
  await expect(page.getByTestId(`agent-runtime-config-${PANE}`)).toBeVisible();
  const model = page.getByTestId(`agent-runtime-config-model-${PANE}`);
  await expect(model).toBeEnabled();
  const thinking = page.getByTestId(`agent-runtime-config-thinking-${PANE}`);
  await expect(thinking).toBeEnabled();

  await model.selectOption("kaya/p_c0de0001");
  await thinking.selectOption("high");
  await page.getByTestId(`agent-runtime-config-permission-${PANE}`).selectOption("auto");
  await page.getByTestId(`agent-runtime-config-save-${PANE}`).click();

  await expect.poll(() => runtimeApplyCalls(page)).toHaveLength(1);
  const [call] = await runtimeApplyCalls(page);
  // **wire 载荷**的字段顺序(前端提交顺序):模型 → 思考 → Permission。
  //
  // 这里只验证前端载荷顺序。后端apply_in_order及长模型导航回归覆盖执行；
  // 三字段通用fixture使用仍支持Permission的Claude，不重新放开Kimi。
  expect(Object.keys(call.changes)).toEqual(["model", "thinking", "permission"]);
  expect(call.changes).toEqual({
    model: "kaya/p_c0de0001",
    thinking: "high",
    permission: "auto",
  });
});

test("远程实例只读:无配置入口", async ({ page }) => {
  await installTauriShim(page);
  await seedStore(page, seedState(), 64);
  await page.goto("/");
  await waitForBoot(page);

  // 等 peer:frame listener 注册落定(在此之前 emitPeerFrame 会丢帧)。
  await expect
    .poll(
      async () => {
        const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
        return log.some(
          (c) =>
            c.cmd === "plugin:event|listen" &&
            JSON.stringify(c.args).includes("peer:frame"),
        );
      },
      { timeout: 15_000 },
    )
    .toBe(true);

  const remotePane = "remote:dev-b:tab-9";
  await page.evaluate(() => {
    window.__YH_E2E__.emitPeerFrame({
      from_device_id: "dev-b",
      direction: "incoming",
      frame: {
        type: "hello",
        device_name: "公司 PC",
        protocol_v: 2,
      },
    });
  });
  await page.evaluate((agentId) => {
    window.__YH_E2E__.emitPeerFrame({
      from_device_id: "dev-b",
      direction: "incoming",
      frame: {
        type: "agent_event",
        pane_id: "tab-9",
        agent_id: agentId,
        generation: "123:456",
        event_kind: "idle",
        access_mode: "observe",
        excerpt: "回到提示符",
      },
    });
  }, AGENT);

  const card = page.getByTestId(`agents-sidebar-item-${remotePane}`);
  await expect(card).toBeVisible();
  // 远程实例只读:没有配置入口。
  await expect(page.getByTestId(`agent-runtime-config-open-${remotePane}`)).toHaveCount(0);
});

test("实例退出后待生效意图作废,不执行", async ({ page }) => {
  await boot(page, "running");

  await page.getByTestId(`agent-runtime-config-open-${PANE}`).click();
  await page.getByTestId(`agent-runtime-config-permission-${PANE}`).selectOption("auto");
  await page.getByTestId(`agent-runtime-config-save-${PANE}`).click();
  await expect(page.getByTestId(`agent-runtime-config-state-${PANE}`)).toContainText(
    "待生效",
  );

  // 实例退出 → 旧意图作废。
  await emitInteraction(page, {
    kind: "agent_exited",
    tab_id: PANE,
    agent_id: AGENT,
    excerpt: "",
    options: [],
  });
  await expect(page.getByTestId(`agents-sidebar-item-${PANE}`)).toHaveCount(0);

  // 负向断言:退出后即便再报空闲也不执行(观察窗口给足,慢 runner 不假红)。
  await emitInteraction(page, {
    kind: "idle",
    tab_id: PANE,
    agent_id: AGENT,
    excerpt: "",
    options: [],
  });
  await page.waitForTimeout(1_000);
  expect(await runtimeApplyCalls(page)).toHaveLength(0);
});

test("同类型换实例:后端代号闸零写入,旧意图作废(不是可见错误)", async ({ page }) => {
  await boot(page, "running");

  await page.getByTestId(`agent-runtime-config-open-${PANE}`).click();
  await page.getByTestId(`agent-runtime-config-permission-${PANE}`).selectOption("auto");
  await page.getByTestId(`agent-runtime-config-save-${PANE}`).click();
  await expect(page.getByTestId(`agent-runtime-config-state-${PANE}`)).toContainText(
    "待生效",
  );
  // 忙碌 → 还没发执行请求。
  expect(await runtimeApplyCalls(page)).toHaveLength(0);

  // 保存后、执行前:同类型的另一个实例顶替(agentId 不变,代号变了)。
  await page.evaluate(() =>
    window.__YH_E2E__.setRuntimeInstance("pane-1", { generation: "2002:0" }),
  );
  await emitInteraction(page, {
    kind: "idle",
    tab_id: PANE,
    agent_id: AGENT,
    excerpt: "",
    options: [],
  });

  // 执行请求发出去了,但带着**保存时的旧代号** → 后端那道闸零写入作废。
  await expect.poll(() => runtimeApplyCalls(page)).toHaveLength(1);
  const [call] = await runtimeApplyCalls(page);
  expect(call.expectedGeneration).not.toBe("2002:0");

  // 作废 ≠ 报错:卡片不再有待生效行,也不出现「执行失败」。
  await expect(page.getByTestId(`agent-runtime-config-state-${PANE}`)).toHaveCount(0);
  // 零写入的另一半:执行结果**没有**回灌状态栏(被拒的那次不产生副作用)。
  await expect(page.getByTestId(`agents-card-status-${PANE}`)).toHaveCount(0);
});

test("执行期不可用(not_idle):命令级拒绝,保持待生效、不算可见错误", async ({ page }) => {
  await boot(page, "idle");
  await enableModelField(page);
  // 生产里 not_idle 是**命令级 Err**(固定码 `agent_runtime_not_idle`),
  // 不是逐字段失败 —— Rust 侧 `agent_runtime::execute_runtime_patch_guarded`
  // 直接 `Err(RUNTIME_ERR_NOT_IDLE)`,命令层原样抛给前端。这里用 reject
  // 注入,让前端走**真实的 invoke reject 路径**(`settleFailure` →
  // `extractCode` → `classifyOutcome`),而不是「resolve 后带失败字段」。
  await page.evaluate(() =>
    window.__YH_E2E__.setRuntimeApplyOutcome("pane-1", {
      applied: [],
      failed: [],
      reject: "agent_runtime_not_idle",
    }),
  );

  await page.getByTestId(`agent-runtime-config-open-${PANE}`).click();
  await page.getByTestId(`agent-runtime-config-permission-${PANE}`).selectOption("auto");
  await page.getByTestId(`agent-runtime-config-save-${PANE}`).click();

  await expect.poll(() => runtimeApplyCalls(page)).toHaveLength(1);
  // 暂不可执行 → 保持待生效(等下一次空闲边沿),不弹错误。
  await expect(page.getByTestId(`agent-runtime-config-state-${PANE}`)).toContainText(
    "待生效",
  );
  await expect(page.getByTestId(`agent-runtime-config-state-${PANE}`)).not.toContainText(
    "执行失败",
  );
  // 命令级拒绝 = 零写入:不得回灌状态栏。
  await expect(page.getByTestId(`agents-card-status-${PANE}`)).toHaveCount(0);

  // 命令级拒绝**保持待生效**,但**不阻断用户的下一次显式保存**
  // (2026-10-30 最终评审 IMPORTANT 6):用户又保存了一次 = 新的显式意图,
  // 必须**立刻**再执行一次 —— 否则它会一直卡到「agent 离开 idle 再回来」
  // 那条边沿,而 agent 一直空闲时那条边沿永远不会来(用户看到的就是
  // 「保存了但什么都没发生」)。
  await page.getByTestId(`agent-runtime-config-open-${PANE}`).click();
  await page.getByTestId(`agent-runtime-config-thinking-${PANE}`).selectOption("high");
  await page.getByTestId(`agent-runtime-config-save-${PANE}`).click();
  await expect.poll(() => runtimeApplyCalls(page)).toHaveLength(2);
  // 仍然被同一个码拒绝 → 保持待生效(不是可见错误)。
  await expect(page.getByTestId(`agent-runtime-config-state-${PANE}`)).toContainText(
    "待生效",
  );

  // 自动触发仍然**只认 idle 边沿**:重复的 idle 报告不是边沿,不得紧密
  // 重试。
  await emitInteraction(page, {
    kind: "idle",
    tab_id: PANE,
    agent_id: AGENT,
    excerpt: "",
    options: [],
  });
  await page.waitForTimeout(500);
  expect(await runtimeApplyCalls(page)).toHaveLength(2);

  // 离开 idle 再回来 → 边沿触发,自动再执行一次(仍然被同一个码拒绝)。
  await emitInteraction(page, {
    kind: "busy",
    tab_id: PANE,
    agent_id: AGENT,
    excerpt: "",
    options: [],
  });
  await emitInteraction(page, {
    kind: "idle",
    tab_id: PANE,
    agent_id: AGENT,
    excerpt: "",
    options: [],
  });
  await expect.poll(() => runtimeApplyCalls(page)).toHaveLength(3);
});

test("全部字段失败:零成功 → 不回灌状态栏,既有状态不被抹掉", async ({ page }) => {
  // 屏幕上**已有**模型与思考档位(与本次执行无关的两段)。
  await boot(page, "idle", { model: "kaya/old-model", thinking: "low" });
  await page.evaluate(() =>
    window.__YH_E2E__.setRuntimeApplyOutcome("pane-1", {
      applied: [],
      failed: [{ field: "permission", code: "agent_runtime_verify_failed" }],
    }),
  );

  await page.getByTestId(`agent-runtime-config-open-${PANE}`).click();
  await page.getByTestId(`agent-runtime-config-permission-${PANE}`).selectOption("auto");
  await page.getByTestId(`agent-runtime-config-save-${PANE}`).click();

  await expect.poll(() => runtimeApplyCalls(page)).toHaveLength(1);
  // 失败可见(逐字段失败 ≠ 命令级拒绝)。
  await expect(page.getByTestId(`agent-runtime-config-state-${PANE}`)).toContainText(
    "执行失败",
  );
  // **一个字段都没成功 → 不发 status_update**:屏幕上的既有状态原样保留,
  // 既没被抹掉,也没被一份空状态替换掉。
  const statusLine = page.getByTestId(`agents-card-status-${PANE}`);
  await expect(statusLine).toContainText("kaya/old-model");
  await expect(statusLine).toContainText("思考 low");
  await expect(statusLine).not.toContainText("从不询问");
});

test("部分字段成功:状态栏合并回灌,无关既有字段不被抹掉", async ({ page }) => {
  // 屏幕上已有模型与思考档位;本次请求改三个字段,但只有 Permission 成功。
  await boot(page, "idle", { model: "kaya/old-model", thinking: "low" });
  await enableModelField(page);
  await page.evaluate(() =>
    window.__YH_E2E__.setRuntimeApplyOutcome("pane-1", {
      applied: ["permission"],
      failed: [
        { field: "model", code: "agent_runtime_verify_failed" },
        { field: "thinking", code: "agent_runtime_verify_failed" },
      ],
    }),
  );

  await page.getByTestId(`agent-runtime-config-open-${PANE}`).click();
  await page.getByTestId(`agent-runtime-config-model-${PANE}`).selectOption("kaya/p_c0de0001");
  await page.getByTestId(`agent-runtime-config-thinking-${PANE}`).selectOption("high");
  await page.getByTestId(`agent-runtime-config-permission-${PANE}`).selectOption("auto");
  await page.getByTestId(`agent-runtime-config-save-${PANE}`).click();

  await expect.poll(() => runtimeApplyCalls(page)).toHaveLength(1);
  // 逐字段结算:成功的进 applied,失败的留在 failed。
  const statusLine = page.getByTestId(`agents-card-status-${PANE}`);
  // 成功的字段回灌。
  await expect(statusLine).toContainText("从不询问");
  // **合并**而非整份替换:与本次无关的既有段原样存活。
  await expect(statusLine).toContainText("kaya/old-model");
  await expect(statusLine).toContainText("思考 low");
  // 失败的两个字段**没有**被写成请求里的值(未被核验的值不得进状态栏)。
  await expect(statusLine).not.toContainText("kaya/p_c0de0001");
  await expect(statusLine).not.toContainText("思考 high");
});

test("执行失败可见并可手动重试", async ({ page }) => {
  await boot(page, "idle");
  await page.evaluate(() =>
    window.__YH_E2E__.setRuntimeApplyOutcome("pane-1", {
      applied: [],
      failed: [{ field: "permission", code: "agent_runtime_verify_failed" }],
    }),
  );

  await page.getByTestId(`agent-runtime-config-open-${PANE}`).click();
  await page.getByTestId(`agent-runtime-config-permission-${PANE}`).selectOption("auto");
  await page.getByTestId(`agent-runtime-config-save-${PANE}`).click();

  await expect(page.getByTestId(`agent-runtime-config-state-${PANE}`)).toContainText(
    "执行失败",
  );
  await expect(page.getByTestId(`agent-runtime-config-state-${PANE}`)).toContainText(
    "已执行但未观察到目标状态",
  );
  await expect.poll(() => runtimeApplyCalls(page)).toHaveLength(1);

  // 重试:错误相位 → 显式重试再执行一次(失败不无限自动重试)。
  await page.evaluate(() =>
    window.__YH_E2E__.setRuntimeApplyOutcome("pane-1", {
      applied: ["permission"],
      failed: [],
    }),
  );
  await page.getByTestId(`agent-runtime-config-retry-${PANE}`).click();
  await expect.poll(() => runtimeApplyCalls(page)).toHaveLength(2);
});

test("Codex 原生拒绝收窄当前模型候选，换代后不复用旧证据", async ({ page }) => {
  await boot(page, "idle", undefined, "codex");
  await enableModelField(page, "codex", ["low", "high", "max"]);
  await page.evaluate((pane) =>
    window.__YH_E2E__.setRuntimeApplyOutcome(pane, {
      applied: [],
      failed: [{
        field: "thinking",
        code: "agent_runtime_unsupported",
        evidence: {
          model_alias: "kaya/p_c0de0001",
          available_values: ["low", "medium", "high", "xhigh"],
        },
      }],
    }), PANE);

  await page.getByTestId(`agent-runtime-config-open-${PANE}`).click();
  await page.getByTestId(`agent-runtime-config-thinking-${PANE}`).selectOption("max");
  await page.getByTestId(`agent-runtime-config-save-${PANE}`).click();
  await expect.poll(() => runtimeApplyCalls(page)).toHaveLength(1);

  await page.getByTestId(`agent-runtime-config-open-${PANE}`).click();
  const thinking = page.getByTestId(`agent-runtime-config-thinking-${PANE}`);
  await expect(page.getByTestId(`agents-runtime-native-evidence-${PANE}`)).toContainText(
    "low, medium, high, xhigh",
  );
  await expect(thinking.locator("option").allTextContents()).resolves.toEqual([
    "保持当前",
    "low",
    "medium",
    "high",
    "xhigh",
  ]);
  await expect(thinking).toHaveValue("");

  // 保存前的新鲜目录投影必须使用同一份原生证据。
  await thinking.selectOption("xhigh");
  await page.getByTestId(`agent-runtime-config-save-${PANE}`).click();
  await expect.poll(() => runtimeApplyCalls(page)).toHaveLength(2);
  expect((await runtimeApplyCalls(page))[1]?.changes).toEqual({ thinking: "xhigh" });

  // 同 pane 的真实代号换代后，旧证据失效，回到当前目录的显式集合。
  await page.evaluate((pane) =>
    window.__YH_E2E__.setRuntimeInstance(pane, { generation: "9002:0" }), PANE);
  await page.getByTestId(`agent-runtime-config-open-${PANE}`).click();
  await expect(thinking.locator("option").allTextContents()).resolves.toEqual([
    "保持当前",
    "low",
    "high",
    "max",
  ]);
  await expect(page.getByTestId(`agents-runtime-native-evidence-${PANE}`)).toHaveCount(0);
});
