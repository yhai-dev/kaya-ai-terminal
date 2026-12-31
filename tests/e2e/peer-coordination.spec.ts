// 跨机协同（Single-Brain + Remote Node v2）E2E 全链路验证：
//   1. SettingsPeer v2：顶部通道状态、总开关门控、本机非 AGY Agent 显式作用域圈定
//      （all / specific 与末项禁取消防提权）、离线已配置设备保留、incompatible_version；
//   2. hello + agent_event (v2) → 侧栏远程卡片（含 codingMode=false 可见、
//      observe 只读标记、instance_number 与 cwd/project 只读行、乱序不复活）；
//   3. 单脑远程绑定：Composer 常驻绑定条 + 一键解绑；发送消息统一走 llm_chat
//      主聊天流（shellAlive=false 不误拦，绝不再调 peer_host_request/peer_dispatch）；
//   4. 远程 waiting 交互确认（camelCase 顶层入参 + observe 模式不可操作原因）
//      与按需 peer_agent_read（screen & report 双入口）；
//   5. remote_grant_requested (local_exec) 与 grant_sync 帧消费（失配拒收、零点击消解、
//      以及本地批准后权威 grant_sync 覆盖终态）；
//   6. TodoDock 远程派发 v2：peer_agent_write 契约、NeedGrant 弹卡与批准推进 running、
//      bye 断连与 reload 重启收敛 failed(sensing_failed) 防重派。
import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

const DEV_B = "dev-b";
const DEV_B_NAME = "公司 PC";
const REMOTE_TAB = "tab-9";
const REMOTE_PANE = `remote:${DEV_B}:${REMOTE_TAB}`;
const AGENT = "kimi-code";

function makeRemoteTodo(id: string) {
  return {
    id,
    title: "修绿远端登录测试",
    brief: "跑登录页测试并确认全绿",
    target: {
      agentId: AGENT,
      deviceId: DEV_B,
      paneId: REMOTE_PANE,
    },
    state: "pending" as const,
    attempts: 0,
    createdAt: 1_700_000_000_000,
  };
}

const seededStorePages = new WeakSet<Page>();

/** 每条测试至多调用一次：Node 侧 WeakSet 防重复注册，页面侧 sessionStorage + localStorage 双闸防 reload 覆盖持久化态。 */
async function seedStoreOnce(
  page: Page,
  opts?: {
    codingMode?: boolean;
    shellAlive?: boolean;
    todoList?: unknown[];
  },
): Promise<void> {
  if (seededStorePages.has(page)) {
    throw new Error("seedStoreOnce must only be called once per page");
  }
  seededStorePages.add(page);
  await page.addInitScript((seedOpts) => {
    const seedGuardKey = "__YH_E2E_STORE_SEEDED__";
    if (sessionStorage.getItem(seedGuardKey) !== null) return;
    sessionStorage.setItem(seedGuardKey, "1");
    if (localStorage.getItem("kaya") !== null) return;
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
          todoList: seedOpts?.todoList ?? [],
          // 指向 tauri-shim 预置模型库条目 p_c0de0001，避免缺失模型 fail-closed 拦截发送。
          activeModelId: "p_c0de0001:deepseek-v4-flash",
          modelLibrarySynced: true,
          codingMode: seedOpts?.codingMode ?? true,
          shellAlive: seedOpts?.shellAlive ?? true,
          viewMode: "split",
          lastActivePane: "terminal",
          agentsSidebarOpen: true,
        },
        version: 60,
      }),
    );
  }, opts);
}

async function waitPeerBridgeReady(page: Page) {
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
}

function emitPeer(
  page: Page,
  frame: Record<string, unknown>,
  from = DEV_B,
  direction: "incoming" | "local_exec" = "incoming",
) {
  return page.evaluate(
    ([f, fromDevice, dir]) =>
      window.__YH_E2E__.emitPeerFrame({
        from_device_id: fromDevice as string,
        direction: dir as "incoming" | "local_exec",
        frame: f as { type: string } & Record<string, unknown>,
      }),
    [frame, from, direction],
  );
}

function emitHello(page: Page, protocolV = 2, deviceName = DEV_B_NAME) {
  return emitPeer(page, {
    type: "hello",
    device_name: deviceName,
    protocol_v: protocolV,
  });
}

async function bringRemoteAgentOnline(
  page: Page,
  opts?: { generation?: string; accessMode?: "observe" | "control"; instanceNumber?: number },
) {
  await emitHello(page, 2);
  await emitPeer(page, {
    type: "agent_event",
    pane_id: REMOTE_TAB,
    agent_id: AGENT,
    generation: opts?.generation ?? "123:456",
    event_kind: "idle",
    access_mode: opts?.accessMode ?? "control",
    excerpt: "回到提示符",
    ...(opts?.instanceNumber ? { instance_number: opts.instanceNumber } : {}),
  });
  const card = page.getByTestId(`agents-sidebar-item-${REMOTE_PANE}`);
  await expect(card).toBeVisible();
  return card;
}

/** 仅在首载经 `peer_agent_snapshot` 播种已在线远端空闲实例（`isSeed: true`），
 *  避免 `codingMode=true` 下实时 `idle` 边沿触发 250ms Coding 自动汇报并使 mock `llm_chat`
 *  常驻 `llmStreaming=true`（高负载/降速 E2E 竞态）；`page.reload()` 后 `sessionStorage` 已置位，
 *  快照自动回落为空以便验证重启后的重连路径。 */
async function seedRemoteAgentSnapshotOnce(
  page: Page,
  opts?: { generation?: string; accessMode?: "observe" | "control"; instanceNumber?: number },
) {
  await page.addInitScript(
    ([devB, devBName, remoteTab, agent, generation, accessMode, instanceNumber]) => {
      const key = "__YH_E2E_REMOTE_SNAPSHOT_CONSUMED__";
      if (sessionStorage.getItem(key)) return;
      sessionStorage.setItem(key, "1");
      window.__YH_E2E__.setInvokeResult("peer_agent_snapshot", [
        {
          from_device_id: devB,
          frame: {
            type: "hello",
            device_name: devBName,
            protocol_v: 2,
          },
        },
        {
          from_device_id: devB,
          frame: {
            type: "agent_event",
            pane_id: remoteTab,
            agent_id: agent,
            generation,
            event_kind: "idle",
            access_mode: accessMode,
            excerpt: "回到提示符",
            ...(instanceNumber ? { instance_number: instanceNumber } : {}),
          },
        },
      ]);
    },
    [
      DEV_B,
      DEV_B_NAME,
      REMOTE_TAB,
      AGENT,
      opts?.generation ?? "123:456",
      opts?.accessMode ?? "control",
      opts?.instanceNumber ?? null,
    ] as const,
  );
}

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  await page.addInitScript(() => {
    window.__YH_E2E__.setInvokeResult("agents_list", {
      agents: [
        {
          id: "claude-code",
          display_name: "Claude Code",
          homepage: "https://docs.anthropic.com/en/docs/claude-code",
          installed: true,
          version: "1.0.0",
          install_methods: [],
          can_uninstall: true,
          can_update: false,
          launch_command: "claude",
          launch_readiness: "ready",
          resume_command: "claude --continue",
          detect_command: "claude",
          extra_commands: [],
          aliases: [],
          bin_path: "/usr/local/bin/claude",
          runtime_visible: true,
          repair_available: false,
        },
        {
          id: "kimi-code",
          display_name: "Kimi Code",
          homepage: "https://www.kimi.com/code",
          installed: true,
          version: "1.0.0",
          install_methods: [],
          can_uninstall: true,
          can_update: false,
          launch_command: "kimi",
          launch_readiness: "ready",
          resume_command: "kimi --continue",
          detect_command: "kimi",
          extra_commands: [],
          aliases: ["kimi-code"],
          bin_path: "/usr/local/bin/kimi",
          runtime_visible: true,
          repair_available: false,
        },
        {
          id: "antigravity-cli",
          display_name: "Antigravity CLI",
          homepage: "",
          installed: true,
          version: "1.0.0",
          install_methods: [],
          can_uninstall: false,
          can_update: false,
          launch_command: "agy",
          launch_readiness: "ready",
          resume_command: "",
          detect_command: "agy",
          extra_commands: [],
          aliases: ["agy"],
          bin_path: "/usr/local/bin/agy",
          runtime_visible: true,
          repair_available: false,
        },
      ],
      warnings: [],
    });
  });
});

test("SettingsPeer v2：通道状态、总开关门控、本机非 AGY Agent 圈定与版本不兼容", async ({
  page,
}) => {
  await seedStoreOnce(page);
  await page.addInitScript(() => {
    window.__YH_E2E__.setInvokeResult("peer_access_get", {
      version: 2,
      enabled: false,
      devices: {
        "dev-off": {
          device_name: "离线旧机",
          mode: "observe",
          agents: ["kimi-code"],
        },
        "dev-old": {
          device_name: "旧版本机",
          mode: "control",
          agents: ["claude-code"],
        },
      },
    });
    window.__YH_E2E__.setInvokeResult("peer_list", [
      {
        device_id: "dev-old",
        device_name: "旧版本机",
        online: true,
        protocol_v: 1,
        incompatible_version: true,
        last_seen_ms: 1,
      },
    ]);
  });

  await page.goto("/");
  await waitForBoot(page);
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-peer").click();

  await expect(page.getByTestId("settings-peer-panel")).toBeVisible();
  await expect(page.getByTestId("settings-peer-channel-status")).toBeVisible();
  await expect(page.getByTestId("settings-peer-disabled-banner")).toBeVisible();
  await expect(page.getByTestId("settings-peer-mode-dev-off-observe")).toBeDisabled();

  // 打开总开关 → 自动拉起 peer 通道，不引导跳去远程访问页。
  await page.getByTestId("settings-peer-enabled").click();
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.find((c) => c.cmd === "peer_access_set")?.args ?? null;
    })
    .toMatchObject({
      config: { version: 2, enabled: true },
    });
  await expect(page.getByTestId("settings-peer-disabled-banner")).toHaveCount(0);

  // 离线已配置设备照常展示，本机允许 Agent 列表只包含非 AGY 协作 Agent（排除 antigravity-cli）。
  // dev-off 初始圈定 ["kimi-code"] → 处于 specific 模式，且仅剩的已勾选 Agent 禁用防误放开为 []。
  const offlineCard = page.getByTestId("settings-peer-device-dev-off");
  await expect(offlineCard).toBeVisible();
  await expect(page.getByTestId("settings-peer-scope-dev-off-specific")).toBeChecked();
  await expect(page.getByTestId("settings-peer-scope-dev-off-all")).not.toBeChecked();
  await expect(page.getByTestId("settings-peer-agent-dev-off-kimi-code")).toBeChecked();
  await expect(page.getByTestId("settings-peer-agent-dev-off-kimi-code")).toBeDisabled();
  await expect(page.getByTestId("settings-peer-agent-dev-off-claude-code")).toBeVisible();
  await expect(page.getByTestId("settings-peer-agent-dev-off-claude-code")).toBeEnabled();
  await expect(page.getByTestId("settings-peer-agent-dev-off-claude-code")).not.toBeChecked();
  await expect(page.getByTestId("settings-peer-agent-dev-off-antigravity-cli")).toHaveCount(0);

  // 追加勾选 claude-code → 持久化 ["kimi-code", "claude-code"]，原唯一项随之恢复可操作。
  await page.getByTestId("settings-peer-agent-dev-off-claude-code").click();
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      const calls = log.filter((c) => c.cmd === "peer_access_set");
      return calls[calls.length - 1]?.args ?? null;
    })
    .toMatchObject({
      config: {
        devices: {
          "dev-off": { agents: ["kimi-code", "claude-code"] },
        },
      },
    });
  await expect(page.getByTestId("settings-peer-agent-dev-off-claude-code")).toBeChecked();
  await expect(page.getByTestId("settings-peer-agent-dev-off-kimi-code")).toBeEnabled();

  // 显式切到「全部非 AGY 协作 Agent」单选 → 持久化 agents: [] 并隐藏逐 Agent 勾选框。
  await page.getByTestId("settings-peer-scope-dev-off-all").click();
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      const calls = log.filter((c) => c.cmd === "peer_access_set");
      return calls[calls.length - 1]?.args ?? null;
    })
    .toMatchObject({
      config: {
        devices: {
          "dev-off": { agents: [] },
        },
      },
    });
  await expect(page.getByTestId("settings-peer-scope-dev-off-all")).toBeChecked();
  await expect(page.getByTestId("settings-peer-agent-dev-off-kimi-code")).toHaveCount(0);
  await expect(page.getByTestId("settings-peer-agent-dev-off-claude-code")).toHaveCount(0);

  // 协议版本不兼容设备展示升级徽标且操控被禁用（允许切回 off）。
  await expect(page.getByTestId("settings-peer-incompatible-dev-old")).toBeVisible();
  await expect(page.getByTestId("settings-peer-mode-dev-old-control")).toBeDisabled();
  await expect(page.getByTestId("settings-peer-mode-dev-old-off")).toBeEnabled();
});

test("hello + agent_event (v2) → codingMode=false 仍展示远程卡片与只读字段", async ({
  page,
}) => {
  await seedStoreOnce(page, { codingMode: false });
  await page.goto("/");
  await waitForBoot(page);
  await waitPeerBridgeReady(page);

  const initialCodingMode = await page.evaluate(() => {
    const w = window as unknown as {
      __zustandStore__?: { getState: () => { codingMode: boolean } };
    };
    return w.__zustandStore__?.getState().codingMode ?? null;
  });
  expect(initialCodingMode).toBe(false);

  await emitHello(page, 2);
  await emitPeer(page, {
    type: "agent_event",
    pane_id: REMOTE_TAB,
    agent_id: AGENT,
    generation: "42:4",
    event_kind: "busy",
    access_mode: "observe",
    instance_number: 4,
    excerpt: "正在索引仓库",
    cwd: "/Users/x/projects/kaya",
    project: "Kaya",
  });

  const card = page.getByTestId(`agents-sidebar-item-${REMOTE_PANE}`);
  await expect(card).toBeVisible();
  await expect(card).toContainText("kimi-code #4");
  await expect(page.getByTestId(`agents-card-device-${REMOTE_PANE}`)).toHaveText(DEV_B_NAME);
  await expect(page.getByTestId(`agents-card-observe-${REMOTE_PANE}`)).toBeVisible();
  await expect(page.getByTestId(`agents-card-project-${REMOTE_PANE}`)).toHaveText("Kaya");
  await expect(page.getByTestId(`agents-card-project-edit-${REMOTE_PANE}`)).toHaveCount(0);
  await expect(page.getByTestId(`agents-card-cwd-${REMOTE_PANE}`)).toContainText("kaya");
  // 本地 tab 卡片不混入。
  await expect(page.getByTestId("agents-sidebar-item-tab_seed_1")).toHaveCount(0);
});

test("单脑远程绑定：Composer 常驻绑定条、一键解绑，消息统一走 llm_chat（shellAlive=false 不拦）", async ({
  page,
}) => {
  await seedStoreOnce(page, { codingMode: true, shellAlive: false });
  await seedRemoteAgentSnapshotOnce(page, {
    generation: "42:4",
    accessMode: "control",
    instanceNumber: 4,
  });
  await page.goto("/");
  await waitForBoot(page);
  await waitPeerBridgeReady(page);

  // boot 期间 shell 创建可能已把 shellAlive 置 true，显式拉回 false 并验证桌面 Codex 可在终端离线时独立工作。
  await page.evaluate(() => {
    const w = window as unknown as {
      __zustandStore__: {
        getState: () => { shellAlive: boolean; setShellAlive: (v: boolean) => void };
      };
    };
    w.__zustandStore__.getState().setShellAlive(false);
  });
  const shellAliveAfterForce = await page.evaluate(() => {
    const w = window as unknown as {
      __zustandStore__: { getState: () => { shellAlive: boolean } };
    };
    return w.__zustandStore__.getState().shellAlive;
  });
  expect(shellAliveAfterForce).toBe(false);
  await expect(page.getByTestId("composer-hint")).toHaveCount(0);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  const composer = page.getByTestId("composer-input");
  await composer.fill("本地终端离线时也可以使用 Codex");
  await expect(page.locator(".send-btn")).toBeEnabled();
  await composer.press("Enter");
  await expect.poll(() => page.evaluate(() => window.__YH_E2E__.getLlmChatCalls().length)).toBe(1);
  await page.evaluate(() => {
    const wire = window.__YH_E2E__.getLlmChatCalls()[0].args as { args: { conversation_id: string } };
    window.__YH_E2E__.emitLlmEvent({
      kind: "chat_finished", conversation_id: wire.args.conversation_id, finish_reason: "stop", ts: Date.now(),
    });
  });
  await expect(composer).toHaveValue("");

  const card = page.getByTestId(`agents-sidebar-item-${REMOTE_PANE}`);
  await expect(card).toBeVisible();

  await card.locator(".agents-card-name").click();
  await expect(page.getByTestId("composer-bound-bar")).toBeVisible();
  await expect(page.getByTestId("composer-bound-target")).toContainText(DEV_B_NAME);
  await expect(page.getByTestId("composer-bound-target")).toContainText("kimi-code #4");
  await expect(page.getByTestId("composer-hint")).toHaveCount(0);

  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await composer.fill("帮我查看远端 Kimi 状态");
  await composer.press("Enter");

  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.some((c) => c.cmd === "llm_chat");
    })
    .toBe(true);
  const calls = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(calls.some((c) => c.cmd === "peer_host_request" || c.cmd === "peer_dispatch")).toBe(false);

  // 一键解绑后绑定条消失。
  await page.getByTestId("composer-unbind").click();
  await expect(page.getByTestId("composer-bound-bar")).toHaveCount(0);
});

test("远程 waiting 交互回答与按需 read_agent_output（screen / report）；observe 只读拦截", async ({
  page,
}) => {
  await seedStoreOnce(page);
  await page.goto("/");
  await waitForBoot(page);
  await waitPeerBridgeReady(page);

  await bringRemoteAgentOnline(page, { generation: "123:456", accessMode: "control" });
  await emitPeer(page, {
    type: "agent_event",
    pane_id: REMOTE_TAB,
    agent_id: AGENT,
    generation: "123:456",
    event_kind: "waiting",
    access_mode: "control",
    excerpt: "允许执行测试？",
    waiting_token: "wait-1",
    options: [{ key: "1", label: "允许测试" }],
  });

  await page.getByTestId(`agents-sidebar-pending-${REMOTE_PANE}`).click();
  const drawer = page.getByTestId("pending-decisions-drawer");
  await expect(drawer.getByTestId("interaction-card-origin")).toContainText(DEV_B_NAME);
  await drawer.locator('[data-decision-key="1"]').click();

  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.find((call) => call.cmd === "peer_interaction_answer")?.args ?? null;
    })
    .toEqual({
      deviceId: DEV_B,
      paneId: REMOTE_TAB,
      agentId: AGENT,
      generation: "123:456",
      waitingToken: "wait-1",
      key: "1",
    });

  await page.keyboard.press("Escape");
  const card = page.getByTestId(`agents-sidebar-item-${REMOTE_PANE}`);
  await card.locator("summary").click();
  await page.getByTestId(`agents-remote-output-open-${REMOTE_PANE}`).click();
  await page.getByTestId("agents-remote-read-output").click();
  await expect(page.getByTestId("agents-remote-output")).toHaveText("remote screen output");

  await page.getByTestId("agents-remote-read-report").click();
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.filter((c) => c.cmd === "peer_agent_read").map((c) => c.args);
    })
    .toEqual([
      {
        deviceId: DEV_B,
        paneId: REMOTE_TAB,
        agentId: AGENT,
        generation: "123:456",
        mode: "screen",
      },
      {
        deviceId: DEV_B,
        paneId: REMOTE_TAB,
        agentId: AGENT,
        generation: "123:456",
        mode: "report",
      },
    ]);

  // observe 模式下的 waiting 不提供可执行按钮并显示不可用原因。
  await emitPeer(page, {
    type: "agent_event",
    pane_id: REMOTE_TAB,
    agent_id: AGENT,
    generation: "123:456",
    event_kind: "waiting",
    access_mode: "observe",
    excerpt: "只读确认",
    waiting_token: "wait-2",
    options: [{ key: "1", label: "继续" }],
  });
  await page.getByTestId("agents-remote-back").click();
  await page.getByTestId(`agents-sidebar-pending-${REMOTE_PANE}`).click();
  const drawerAfter = page.getByTestId("pending-decisions-drawer");
  await expect(drawerAfter.getByTestId("interaction-unavailable-reason")).toBeVisible();
  await expect(drawerAfter.locator("[data-decision-key]")).toHaveCount(0);
});

test("grant_sync 帧消费：失配帧不消解，匹配帧在零点击下直接消解授权卡", async ({
  page,
}) => {
  await seedStoreOnce(page);
  await page.goto("/");
  await waitForBoot(page);
  await waitPeerBridgeReady(page);

  await emitHello(page, 2);
  await emitPeer(
    page,
    {
      type: "remote_grant_requested",
      grant_id: "g-sync-only",
      device_id: DEV_B,
      device_name: DEV_B_NAME,
      pane_id: REMOTE_TAB,
      agent_id: AGENT,
      generation: "123:456",
      preview: "远端同步消解测试",
    },
    DEV_B,
    "local_exec",
  );

  await expect(page.getByTestId("grant-card")).toBeVisible();
  await expect(page.getByTestId("grant-summary")).toHaveCount(0);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  // 来源设备不匹配或 generation 不匹配的 grant_sync 必须被拒收，卡片保持待决。
  await emitPeer(
    page,
    {
      type: "grant_sync",
      grant_id: "g-sync-only",
      pane_id: REMOTE_TAB,
      agent_id: AGENT,
      generation: "123:456",
      action: "resolved",
      status: "denied",
    },
    "dev-wrong",
  );
  await emitPeer(
    page,
    {
      type: "grant_sync",
      grant_id: "g-sync-only",
      pane_id: REMOTE_TAB,
      agent_id: AGENT,
      generation: "999:999",
      action: "resolved",
      status: "denied",
    },
    DEV_B,
  );
  await page.waitForTimeout(150);
  await expect(page.getByTestId("grant-card")).toBeVisible();
  await expect(page.getByTestId("grant-summary")).toHaveCount(0);

  // 五元组完全匹配的 grant_sync(resolved, denied) 在零本地点击下直接消解授权卡。
  await emitPeer(
    page,
    {
      type: "grant_sync",
      grant_id: "g-sync-only",
      pane_id: REMOTE_TAB,
      agent_id: AGENT,
      generation: "123:456",
      action: "resolved",
      status: "denied",
    },
    DEV_B,
  );
  await expect(page.getByTestId("grant-card")).toHaveCount(0);
  await expect(page.getByTestId("grant-summary")).toBeVisible();
  await expect(page.getByTestId("grant-summary")).toHaveAttribute("data-status", "denied");

  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  expect(log.filter((c) => c.cmd === "peer_grant_respond")).toHaveLength(0);
});

test("remote_grant_requested (local_exec) → 无记住设备选项 → peer_grant_respond → 权威 grant_sync 覆盖终态", async ({
  page,
}) => {
  await seedStoreOnce(page);
  await page.goto("/");
  await waitForBoot(page);
  await waitPeerBridgeReady(page);

  await emitHello(page, 2);
  await emitPeer(
    page,
    {
      type: "remote_grant_requested",
      grant_id: "g1",
      device_id: DEV_B,
      device_name: DEV_B_NAME,
      pane_id: REMOTE_TAB,
      agent_id: AGENT,
      generation: "123:456",
      preview: "把登录页测试修绿",
    },
    DEV_B,
    "local_exec",
  );

  const card = page.getByTestId("grant-card");
  await expect(card).toBeVisible();
  await expect(page.getByTestId("grant-card-origin")).toContainText(DEV_B_NAME);
  await expect(page.getByTestId("grant-card-preview")).toContainText("把登录页测试修绿");
  await expect(page.getByTestId("grant-remember")).toHaveCount(0);

  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await page.getByTestId("grant-allow").click();
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.find((c) => c.cmd === "peer_grant_respond")?.args ?? null;
    })
    .toEqual({
      deviceId: DEV_B,
      grantId: "g1",
      paneId: REMOTE_TAB,
      agentId: AGENT,
      generation: "123:456",
      approved: true,
    });
  await expect(page.getByTestId("grant-summary")).toHaveAttribute("data-status", "granted");

  // 本地点击批准后仍消费权威 grant_sync 终态（write_failed / stale_instance 翻转至 expired）。
  await emitPeer(page, {
    type: "grant_sync",
    grant_id: "g1",
    pane_id: REMOTE_TAB,
    agent_id: AGENT,
    generation: "123:456",
    action: "resolved",
    status: "write_failed",
    code: "stale_instance",
  });
  await expect(page.getByTestId("grant-summary")).toHaveAttribute("data-status", "expired");
});

test("TodoDock 远程派发 v2：peer_agent_write 契约、NeedGrant 弹卡与批准后 grant_sync 推进 running", async ({
  page,
}) => {
  const TODO_ID = "todo-remote-approve";
  await seedStoreOnce(page, {
    codingMode: true,
    todoList: [makeRemoteTodo(TODO_ID)],
  });
  await page.addInitScript(() => {
    window.__YH_E2E__.setInvokeResult("peer_agent_write", {
      status: "need_grant",
      grant_id: "g-todo-1",
      preview: "修绿远端登录测试",
    });
  });

  await seedRemoteAgentSnapshotOnce(page, { generation: "123:456", accessMode: "control" });
  await page.goto("/");
  await waitForBoot(page);
  await waitPeerBridgeReady(page);
  await expect(page.getByTestId(`agents-sidebar-item-${REMOTE_PANE}`)).toBeVisible();

  await page.getByTestId("todo-dock-summary").click();
  const dock = page.getByTestId("todo-dock");
  await expect(dock).toBeVisible();
  const row = dock.getByTestId(`todo-row-${TODO_ID}`);
  await expect(row).toHaveAttribute("data-state", "pending");
  await expect(dock.getByTestId(`todo-device-${TODO_ID}`)).toHaveText(DEV_B_NAME);
  const dispatchBtn = dock.getByTestId(`todo-dispatch-${TODO_ID}`);
  await expect(dispatchBtn).toBeEnabled();

  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await row.hover();
  await dispatchBtn.click();

  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.find((c) => c.cmd === "peer_agent_write")?.args ?? null;
    })
    .toMatchObject({
      deviceId: DEV_B,
      paneId: REMOTE_TAB,
      agentId: AGENT,
      generation: "123:456",
      submit: true,
      queueOnGrant: true,
      origin: { kind: "todo_dock", todo_id: TODO_ID },
    });
  const writeCall = (await page.evaluate(() => window.__YH_E2E__.getInvokeLog())).find(
    (c) => c.cmd === "peer_agent_write",
  );
  expect((writeCall?.args as { text?: string })?.text).toContain("修绿远端登录测试");
  expect((writeCall?.args as { text?: string })?.text).toContain("跑登录页测试并确认全绿");

  await expect(page.getByTestId("grant-card")).toBeVisible();
  await expect(page.getByTestId("grant-card-origin")).toContainText(DEV_B_NAME);
  await expect(page.getByTestId("grant-card-preview")).toContainText("修绿远端登录测试");
  await expect(page.getByTestId("grant-remember")).toHaveCount(0);
  await expect(row).toHaveAttribute("data-state", "pending");
  await expect(dispatchBtn).toBeDisabled();

  await page.getByTestId("grant-allow").click();
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.find((c) => c.cmd === "peer_grant_respond")?.args ?? null;
    })
    .toEqual({
      deviceId: DEV_B,
      grantId: "g-todo-1",
      paneId: REMOTE_TAB,
      agentId: AGENT,
      generation: "123:456",
      approved: true,
    });

  await emitPeer(page, {
    type: "grant_sync",
    grant_id: "g-todo-1",
    pane_id: REMOTE_TAB,
    agent_id: AGENT,
    generation: "123:456",
    action: "resolved",
    status: "approved_and_executed",
  });
  await expect(row).toHaveAttribute("data-state", "running");
  await expect(dock.getByTestId(`todo-dispatch-${TODO_ID}`)).toHaveCount(0);
  await expect(page.getByTestId("grant-summary")).toHaveAttribute("data-status", "granted");
});

test("TodoDock 远程派发 v2：NeedGrant 期间对端 bye 断连收口 failed，重连 idle 后零重派", async ({
  page,
}) => {
  const TODO_ID = "todo-remote-bye";
  await seedStoreOnce(page, {
    codingMode: true,
    todoList: [makeRemoteTodo(TODO_ID)],
  });
  await page.addInitScript(() => {
    window.__YH_E2E__.setInvokeResult("peer_agent_write", {
      status: "need_grant",
      grant_id: "g-todo-bye",
      preview: "修绿远端登录测试",
    });
  });

  await seedRemoteAgentSnapshotOnce(page, { generation: "123:456", accessMode: "control" });
  await page.goto("/");
  await waitForBoot(page);
  await waitPeerBridgeReady(page);
  await expect(page.getByTestId(`agents-sidebar-item-${REMOTE_PANE}`)).toBeVisible();

  await page.getByTestId("todo-dock-summary").click();
  const dock = page.getByTestId("todo-dock");
  const row = dock.getByTestId(`todo-row-${TODO_ID}`);
  const dispatchBtn = dock.getByTestId(`todo-dispatch-${TODO_ID}`);
  await expect(dispatchBtn).toBeEnabled();

  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await row.hover();
  await dispatchBtn.click();

  await expect(page.getByTestId("grant-card")).toBeVisible();
  await expect(row).toHaveAttribute("data-state", "pending");
  await expect(dispatchBtn).toBeDisabled();

  await emitPeer(page, { type: "bye", reason: "disconnect" });

  await expect(page.getByTestId("grant-card")).toHaveCount(0);
  await expect(page.getByTestId("grant-summary")).toHaveAttribute("data-status", "expired");
  await expect(row).toHaveAttribute("data-state", "failed");
  await expect(dock.getByTestId(`todo-failreason-${TODO_ID}`)).toBeVisible();
  await expect(dock.getByTestId(`todo-reobserve-${TODO_ID}`)).toBeVisible();
  await expect(dock.getByTestId(`todo-markdone-${TODO_ID}`)).toBeVisible();
  await expect(dock.getByTestId(`todo-dispatch-${TODO_ID}`)).toHaveCount(0);
  await expect(dock.getByTestId(`todo-retry-${TODO_ID}`)).toHaveCount(0);

  // 对端重连并上报 idle 后条目仍保持 failed，且不会再次触发 peer_agent_write。
  await bringRemoteAgentOnline(page, { generation: "123:456", accessMode: "control" });
  await page.waitForTimeout(300);
  await expect(row).toHaveAttribute("data-state", "failed");
  await expect(dock.getByTestId(`todo-dispatch-${TODO_ID}`)).toHaveCount(0);
  await expect(dock.getByTestId(`todo-retry-${TODO_ID}`)).toHaveCount(0);
  const writes = (await page.evaluate(() => window.__YH_E2E__.getInvokeLog())).filter(
    (c) => c.cmd === "peer_agent_write",
  );
  expect(writes).toHaveLength(1);
});

test("TodoDock 远程派发 v2：NeedGrant 持久化 remoteAttempt 经 reload 落重启未知 failed，重连后零重派", async ({
  page,
}) => {
  const TODO_ID = "todo-remote-reload";
  await seedStoreOnce(page, {
    codingMode: true,
    todoList: [makeRemoteTodo(TODO_ID)],
  });
  await page.addInitScript(() => {
    window.__YH_E2E__.setInvokeResult("peer_agent_write", {
      status: "need_grant",
      grant_id: "g-todo-reload",
      preview: "修绿远端登录测试",
    });
  });

  await seedRemoteAgentSnapshotOnce(page, { generation: "123:456", accessMode: "control" });
  await page.goto("/");
  await waitForBoot(page);
  await waitPeerBridgeReady(page);
  await expect(page.getByTestId(`agents-sidebar-item-${REMOTE_PANE}`)).toBeVisible();

  // 确认首载初始持久化状态与 UI 一致（pending、尚无 remoteAttempt）。
  const initialPersistedTodo = await page.evaluate((todoId) => {
    const raw = localStorage.getItem("kaya");
    if (!raw) return null;
    const parsed = JSON.parse(raw) as {
      state?: {
        todoList?: Array<{
          id: string;
          state?: string;
          failCause?: string;
          remoteAttempt?: unknown;
        }>;
      };
    };
    return parsed.state?.todoList?.find((t) => t.id === todoId) ?? null;
  }, TODO_ID);
  expect(initialPersistedTodo).toMatchObject({ id: TODO_ID, state: "pending" });
  expect(initialPersistedTodo?.remoteAttempt).toBeUndefined();

  await page.getByTestId("todo-dock-summary").click();
  const dock = page.getByTestId("todo-dock");
  const row = dock.getByTestId(`todo-row-${TODO_ID}`);
  const dispatchBtn = dock.getByTestId(`todo-dispatch-${TODO_ID}`);
  await expect(row).toHaveAttribute("data-state", "pending");
  await expect(dispatchBtn).toBeEnabled();

  await row.hover();
  await dispatchBtn.click();
  await expect(page.getByTestId("grant-card")).toBeVisible();
  await expect(row).toHaveAttribute("data-state", "pending");
  await expect(dispatchBtn).toBeDisabled();

  // 确认 remoteAttempt(pending_grant) 已持久化落盘，再触发页面 reload。
  await expect
    .poll(async () =>
      page.evaluate((todoId) => {
        const raw = localStorage.getItem("kaya");
        if (!raw) return null;
        const parsed = JSON.parse(raw) as {
          state?: {
            todoList?: Array<{
              id: string;
              remoteAttempt?: { status?: string; grantId?: string; deviceId?: string };
            }>;
          };
        };
        return parsed.state?.todoList?.find((t) => t.id === todoId)?.remoteAttempt ?? null;
      }, TODO_ID),
    )
    .toMatchObject({
      status: "pending_grant",
      grantId: "g-todo-reload",
      deviceId: DEV_B,
    });

  await page.reload();
  await waitForBoot(page);
  await waitPeerBridgeReady(page);

  await page.getByTestId("todo-dock-summary").click();
  const dockAfterReload = page.getByTestId("todo-dock");
  const rowAfterReload = dockAfterReload.getByTestId(`todo-row-${TODO_ID}`);
  await expect(rowAfterReload).toHaveAttribute("data-state", "failed");
  await expect(dockAfterReload.getByTestId(`todo-failreason-${TODO_ID}`)).toBeVisible();
  await expect(dockAfterReload.getByTestId(`todo-failreason-${TODO_ID}`)).toContainText(
    "应用重启时该跨机任务正在执行",
  );
  await expect(dockAfterReload.getByTestId(`todo-device-${TODO_ID}`)).toHaveText(DEV_B);
  await expect(dockAfterReload.getByTestId(`todo-reobserve-${TODO_ID}`)).toBeVisible();
  await expect(dockAfterReload.getByTestId(`todo-markdone-${TODO_ID}`)).toBeVisible();
  await expect(dockAfterReload.getByTestId(`todo-dispatch-${TODO_ID}`)).toHaveCount(0);
  await expect(dockAfterReload.getByTestId(`todo-retry-${TODO_ID}`)).toHaveCount(0);

  // 验证 reload 后 localStorage.kaya 已落盘对账后的 failed(sensing_failed) 态（未回滚为初始种子）。
  await expect
    .poll(async () =>
      page.evaluate((todoId) => {
        const raw = localStorage.getItem("kaya");
        if (!raw) return null;
        const parsed = JSON.parse(raw) as {
          state?: {
            todoList?: Array<{
              id: string;
              state?: string;
              failCause?: string;
              remoteAttempt?: unknown;
            }>;
          };
        };
        const todo = parsed.state?.todoList?.find((t) => t.id === todoId);
        return todo
          ? {
              state: todo.state,
              failCause: todo.failCause,
              hasRemoteAttempt: todo.remoteAttempt !== undefined,
            }
          : null;
      }, TODO_ID),
    )
    .toEqual({
      state: "failed",
      failCause: "sensing_failed",
      hasRemoteAttempt: false,
    });

  // 重连并收到 idle 后仍维持 failed，设备徽标恢复设备名，且 reload 后零次 peer_agent_write。
  await bringRemoteAgentOnline(page, { generation: "123:456", accessMode: "control" });
  await expect(dockAfterReload.getByTestId(`todo-device-${TODO_ID}`)).toHaveText(DEV_B_NAME);
  await page.waitForTimeout(300);
  await expect(rowAfterReload).toHaveAttribute("data-state", "failed");
  await expect(dockAfterReload.getByTestId(`todo-dispatch-${TODO_ID}`)).toHaveCount(0);
  await expect(dockAfterReload.getByTestId(`todo-retry-${TODO_ID}`)).toHaveCount(0);
  const writesAfterReload = (await page.evaluate(() => window.__YH_E2E__.getInvokeLog())).filter(
    (c) => c.cmd === "peer_agent_write",
  );
  expect(writesAfterReload).toHaveLength(0);
});

test("agent_exited 与 incompatible_version 后迟到帧不建卡、不触发写命令", async ({
  page,
}) => {
  await seedStoreOnce(page);
  await page.goto("/");
  await waitForBoot(page);
  await waitPeerBridgeReady(page);

  await bringRemoteAgentOnline(page, { generation: "123:456", accessMode: "control" });
  await emitPeer(page, {
    type: "agent_event",
    pane_id: REMOTE_TAB,
    agent_id: AGENT,
    generation: "123:456",
    event_kind: "agent_exited",
    access_mode: "control",
    excerpt: "",
  });
  await expect(page.getByTestId(`agents-sidebar-item-${REMOTE_PANE}`)).toHaveCount(0);

  await emitPeer(page, {
    type: "agent_event",
    pane_id: REMOTE_TAB,
    agent_id: AGENT,
    generation: "123:456",
    event_kind: "status_update",
    access_mode: "control",
    status: { model: "K3", context_pct: 13 },
  });
  await expect(page.getByTestId(`agents-sidebar-item-${REMOTE_PANE}`)).toHaveCount(0);

  await emitPeer(page, {
    type: "incompatible_version",
    device_name: "旧版本机",
    protocol_v: 1,
  });
  await emitPeer(page, {
    type: "agent_event",
    pane_id: REMOTE_TAB,
    agent_id: AGENT,
    generation: "999:1",
    event_kind: "busy",
    access_mode: "control",
    excerpt: "旧端",
  });
  await page.waitForTimeout(300);
  await expect(page.getByTestId(`agents-sidebar-item-${REMOTE_PANE}`)).toHaveCount(0);
});

test("queue_mutation_requested 跨机原生 pane 解析：远端 target/watch 落 remote:<dev>:<pane> + TodoDock 可见，碰撞原生 ID 拒收", async ({
  page,
}) => {
  const DEV_C = "dev-c";
  const DEV_C_NAME = "家里 Mac";
  const WATCH_TAB = "tab-watch";
  const REMOTE_WATCH_PANE = `remote:${DEV_C}:${WATCH_TAB}`;

  // codingMode=true 下用 busy（非 idle/waiting）经 peer:frame 上线远端实例，
  // 不触发 250ms codingReports 抢占 llm_chat；同时注册与本机 tab_seed_1 同名原生 ID 的远端实例构造碰撞。
  await seedStoreOnce(page);
  await page.goto("/");
  await waitForBoot(page);
  await waitPeerBridgeReady(page);
  await expect(page.getByTestId("account-chip-logged-in")).toBeVisible({ timeout: 15_000 });

  await emitHello(page, 2, DEV_B_NAME);
  await emitPeer(
    page,
    {
      type: "agent_event",
      pane_id: REMOTE_TAB,
      agent_id: AGENT,
      generation: "123:456",
      event_kind: "busy",
      access_mode: "control",
      instance_number: 4,
      excerpt: "正在跑远端测试",
    },
    DEV_B,
  );
  await emitPeer(page, { type: "hello", device_name: DEV_C_NAME, protocol_v: 2 }, DEV_C);
  await emitPeer(
    page,
    {
      type: "agent_event",
      pane_id: WATCH_TAB,
      agent_id: "claude-code",
      generation: "789:10",
      event_kind: "busy",
      access_mode: "observe",
      instance_number: 2,
      excerpt: "只读构建中",
    },
    DEV_C,
  );
  await emitPeer(
    page,
    {
      type: "agent_event",
      pane_id: "tab_seed_1",
      agent_id: AGENT,
      generation: "789:11",
      event_kind: "busy",
      access_mode: "control",
      excerpt: "远端同名 pane",
    },
    DEV_C,
  );

  await expect(page.getByTestId(`agents-sidebar-item-${REMOTE_PANE}`)).toBeVisible();
  await expect(page.getByTestId(`agents-sidebar-item-${REMOTE_WATCH_PANE}`)).toBeVisible();

  // 启动一次真实聊天回合（使 getCurrentTurnConversationId() === "c_e2e"）。
  const composer = page.getByTestId("composer-input");
  await composer.fill("帮我编排跨机队列任务");
  await composer.press("Enter");
  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.some((c) => c.cmd === "llm_chat");
    })
    .toBe(true);

  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());

  // 1) 与本机 tab_seed_1 碰撞的原生 paneId 且未传 target_device_id → fail-closed（0 条创建，绝不回退本机）。
  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "queue_mutation_requested",
      mutation_id: "qm_e2e_peer_collision_1",
      conversation_id: "c_e2e",
      action: "create",
      title: "碰撞拒绝条目",
      brief: "不应被创建",
      target_agent_id: "kimi-code",
      target_pane_id: "tab_seed_1",
    });
  });

  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.some(
        (c) =>
          c.cmd === "app_log_append" &&
          JSON.stringify(c.args).includes("create_ambiguous_pane"),
      );
    })
    .toBe(true);
  expect(
    await page.evaluate(() => {
      const w = window as unknown as Record<string, unknown>;
      const store = w.__zustandStore__ as { getState: () => { todoList: unknown[] } };
      return store.getState().todoList;
    }),
  ).toHaveLength(0);
  await expect(page.getByTestId("todo-dock-summary")).toHaveCount(0);

  // 2) 唯一原生远程 target_pane_id (dev-b:tab-9) + 显式 observe 远程 watch_pane_id (dev-c:tab-watch)
  //    → 创建远端 Todo，target.paneId = remote:dev-b:tab-9, target.deviceId = dev-b, watchPaneId = remote:dev-c:tab-watch。
  await page.evaluate(
    ([remoteTab, watchTab, devC]) => {
      window.__YH_E2E__.emitLlmEvent({
        kind: "queue_mutation_requested",
        mutation_id: "qm_e2e_peer_remote_1",
        conversation_id: "c_e2e",
        action: "create",
        title: "远端修绿测试",
        brief: "等观察窗口空闲后跑全量测试",
        target_agent_id: "kimi-code",
        target_pane_id: remoteTab,
        watch_pane_id: watchTab,
        watch_device_id: devC,
      });
    },
    [REMOTE_TAB, WATCH_TAB, DEV_C] as const,
  );

  await expect
    .poll(async () =>
      page.evaluate(() => {
        const w = window as unknown as Record<string, unknown>;
        const store = w.__zustandStore__ as {
          getState: () => {
            todoList: Array<{
              id: string;
              title: string;
              state: string;
              watchPaneId?: string;
              target: { agentId: string; paneId?: string; deviceId?: string };
            }>;
          };
        };
        return store.getState().todoList;
      }),
    )
    .toMatchObject([
      {
        title: "远端修绿测试",
        state: "pending",
        target: {
          agentId: AGENT,
          paneId: REMOTE_PANE,
          deviceId: DEV_B,
        },
        watchPaneId: REMOTE_WATCH_PANE,
      },
    ]);

  const createdTodoId = await page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const store = w.__zustandStore__ as {
      getState: () => { todoList: Array<{ id: string }> };
    };
    return store.getState().todoList[0]!.id;
  });

  await page.getByTestId("todo-dock-summary").click();
  const dock = page.getByTestId("todo-dock");
  await expect(dock).toBeVisible();
  const row = dock.getByTestId(`todo-row-${createdTodoId}`);
  await expect(row).toHaveAttribute("data-state", "pending");
  await expect(dock.getByTestId(`todo-target-${createdTodoId}`)).toContainText("kimi-code #4");
  await expect(dock.getByTestId(`todo-device-${createdTodoId}`)).toHaveText(DEV_B_NAME);
  await expect(dock.getByTestId(`todo-dispatch-${createdTodoId}`)).toBeEnabled();

  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "chat_finished",
      conversation_id: "c_e2e",
      message_id: "m_remote_queue_e2e",
      finish_reason: "stop",
      error: null,
    });
  });
});
