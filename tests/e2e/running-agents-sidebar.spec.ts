// 运行中 agent 状态栏 e2e(2026-09-14,spec docs/superpowers/specs/
// 2026-09-14-running-agents-sidebar-design.md Task 7):
//   1. coding 开 + snapshot 有 agent:展开侧栏见卡片,点击绑定并聚焦输入框;
//   2. coding 关:rail 置灰不可点开;
//   3. waiting 选项按钮调 interaction_answer。
// 预置 store 形状:version 51 当前持久化 shape(单 tab 单 pane,paneId
// "pane-1" —— wire 的 tab_id 实为 paneId,见 src/lib/runningAgents.ts)。
// 种子版本必须跟着 store 的当前版本走 —— 种低版会触发 migrate:v48 迁移
// 规则「agentsSidebarOpen 一律置 true」会把用例显式种的 false 冲掉,
// 侧栏进场即展开,rail 断言全挂(2026-09-21 实测)。
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";
import { seedStore } from "./helpers/hotkey";

// version 51 当前 shape:migrate 不跑,payload 原样 rehydrate;boot 把
// alive+无 sessionId 的 pane 归一成 pending,Terminal mount 走 D1 重建。
// v48 起 agentsSidebarOpen 缺省 = true(持久显示);要「rail 先进场」的
// 用例显式种 false,不然侧栏一进来就是展开态。
function seed(codingMode: boolean) {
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
          layout: { kind: "leaf", paneId: "pane-1" },
          panes: {
            "pane-1": {
              id: "pane-1",
              title: "kimi",
              createdAt: 1,
              cwd: "~/.kaya",
              status: "alive",
            },
          },
          activePaneId: "pane-1",
          createdAt: 1,
        },
      ],
      activeTabId: "tab_seed_1",
    },
    codingMode,
    shellAlive: true,
    viewMode: "split",
    lastActivePane: "terminal",
    // v48 缺省是 true(默认展开);多数用例从 rail 收起态开始,显式种 false。
    agentsSidebarOpen: false,
  };
}

const SNAPSHOT = [
  {
    tab_id: "pane-1",
    agent_id: "kimi-code",
    display_name: "Kimi Code",
    state: "waiting",
    excerpt: "Run this command?",
    options: [{ key: "1", label: "Yes" }],
  },
];

test("coding 开 + snapshot 有 agent:展开侧栏见卡片,点击绑定并聚焦输入框", async ({
  page,
}) => {
  await installTauriShim(page);
  // init script 按注册序执行:shim 先装好 __YH_E2E__,这里再覆写 snapshot。
  await page.addInitScript((entries) => {
    window.__YH_E2E__.setAgentStatusSnapshot(entries);
  }, SNAPSHOT);
  await seedStore(page, seed(true), 51);
  await page.goto("/");
  await waitForBoot(page);

  await page.locator('[data-testid="agents-sidebar-rail"]:visible').click();
  const card = page.locator('[data-testid="agents-sidebar-item-pane-1"]:visible');
  // 实例 ID = `<display_name> #<序号>`,会话内稳定。
  await expect(card).toContainText("Kimi Code #1");
  await expect(card).toContainText("Run this command?");

  await card.locator(".agents-card-name").click();
  // 绑定三件事:agentTarget 写入(卡片出现「已绑定」徽标)+ 聚焦输入框。
  await expect(card.locator(".agents-card-bound")).toBeVisible();
  await expect(page.getByTestId("composer-input")).toBeFocused();
  const bound = await page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const store = w.__zustandStore__ as
      | { getState: () => { agentTarget: { tabId: string; label: string } | null } }
      | undefined;
    return store?.getState().agentTarget ?? null;
  });
  expect(bound?.tabId).toBe("pane-1");
  expect(bound?.label).toBe("Kimi Code #1");
});

test("coding 关:rail 置灰不可点开", async ({ page }) => {
  await installTauriShim(page);
  await seedStore(page, seed(false), 51);
  await page.goto("/");
  await waitForBoot(page);

  const rail = page.locator('[data-testid="agents-sidebar-rail"]:visible');
  await expect(rail).toHaveAttribute("aria-disabled", "true");
  await rail.click({ force: true });
  await expect(page.locator('[data-testid="agents-sidebar"]:visible')).toHaveCount(0);
});

test("waiting 索引只开抽屉，显式应答才调 interaction_answer", async ({ page }) => {
  await installTauriShim(page);
  await page.addInitScript((entries) => {
    window.__YH_E2E__.setAgentStatusSnapshot(entries);
  }, SNAPSHOT);
  await seedStore(page, seed(true), 51);
  await page.goto("/");
  await waitForBoot(page);

  await page.locator('[data-testid="agents-sidebar-rail"]:visible').click();
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  await page.getByTestId("agents-sidebar-pending-pane-1").click();
  const answer = page.getByTestId("pending-waiting-pane-1").getByRole("button", { name: "1 Yes" });
  await expect(answer).toBeVisible();
  expect(await page.evaluate(() => window.__YH_E2E__.getInvokeLog().filter((c) => c.cmd === "interaction_answer"))).toHaveLength(0);
  await answer.click();

  await expect
    .poll(async () => {
      const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
      return log.find((c) => c.cmd === "interaction_answer")?.args ?? null;
    })
    .toEqual({ tabId: "pane-1", key: "1" });
});

// 2026-09-14 窄距布局:chat pane 内宽 < 480 时展开态降级为浮层抽屉,
// Chat 不被挤压;点卡片联动后抽屉收起。
test("窄窗口:侧栏展开为浮层抽屉(overlay),不挤压 Chat;点卡片后收起", async ({
  page,
}) => {
  await page.setViewportSize({ width: 900, height: 700 });
  await installTauriShim(page);
  await page.addInitScript((entries) => {
    window.__YH_E2E__.setAgentStatusSnapshot(entries);
  }, SNAPSHOT);
  await seedStore(page, seed(true), 51);
  await page.goto("/");
  await waitForBoot(page);

  await page.locator('[data-testid="agents-sidebar-rail"]:visible').click();
  const sidebar = page.locator('[data-testid="agents-sidebar"]:visible');
  await expect(sidebar).toHaveClass(/agents-sidebar--overlay/);

  // 抽屉覆盖在 Chat 上:Chat 容器宽度不被侧栏吃掉(≈ pane-chat 全宽)。
  await page.locator('[data-testid="agents-sidebar-item-pane-1"]:visible .agents-card-name').click();
  // 点卡片 = 联动 + 抽屉收起(回到 rail)。
  await expect(sidebar).toHaveCount(0);
  await expect(page.locator('[data-testid="agents-sidebar-rail"]:visible')).toBeVisible();
});

// 2026-09-15 布局修复:小窗口下 240px 抽屉盖住大半 Chat(可见区仅 ~119px,
// 输入框被裁),空列表时几无脱困路径。浮层态渲染背板,点抽屉外即关。
test("窄窗口:浮层抽屉带背板,点背板收起侧栏", async ({ page }) => {
  await page.setViewportSize({ width: 805, height: 700 });
  await installTauriShim(page);
  await seedStore(page, seed(true), 51);
  await page.goto("/");
  await waitForBoot(page);

  await page.locator('[data-testid="agents-sidebar-rail"]:visible').click();
  const sidebar = page.locator('[data-testid="agents-sidebar"]:visible');
  await expect(sidebar).toHaveClass(/agents-sidebar--overlay/);
  const backdrop = page.getByTestId("agents-sidebar-backdrop");
  await expect(backdrop).toBeVisible();

  // 背板中心被抽屉盖住(抽屉 z-100 > 背板 z-99),点 Chat 可见区
  // (抽屉右缘之外)——那里命中的元素是背板。
  const box = await backdrop.boundingBox();
  if (!box) throw new Error("backdrop 无布局盒");
  await page.mouse.click(box.x + box.width - 20, box.y + box.height / 2);

  await expect(sidebar).toHaveCount(0);
  await expect(page.locator('[data-testid="agents-sidebar-rail"]:visible')).toBeVisible();
});

// 2026-09-15 二次布局修订(用户截图实证):窄窗口下持久化 open=true 若被
// 原样恢复,抽屉一进来就盖住大半 Chat,背板只是脱困路径、进场画面仍是
// 坏的。窄距浮层态改为 transient:持久化偏好只管内联(宽)态,窄距只认
// 显式点 rail;关闭不写回偏好,变宽后按偏好还原内联展开。
test("窄窗口:持久化 open 不恢复为抽屉,点 rail 才展开,交互不改写偏好", async ({
  page,
}) => {
  await page.setViewportSize({ width: 805, height: 700 });
  await installTauriShim(page);
  await seedStore(page, { ...seed(true), agentsSidebarOpen: true }, 51);
  await page.goto("/");
  await waitForBoot(page);

  // 进场:只有 rail,没有抽屉、没有背板,Chat 输入框全宽可用。
  await expect(page.locator('[data-testid="agents-sidebar-rail"]:visible')).toBeVisible();
  await expect(page.locator('[data-testid="agents-sidebar"]:visible')).toHaveCount(0);
  await expect(page.getByTestId("agents-sidebar-backdrop")).toHaveCount(0);
  await expect(page.getByTestId("composer-input")).toBeVisible();

  // 显式点 rail → 浮层抽屉 + 背板;点背板收起。
  await page.locator('[data-testid="agents-sidebar-rail"]:visible').click();
  await expect(page.locator('[data-testid="agents-sidebar"]:visible')).toHaveClass(
    /agents-sidebar--overlay/,
  );
  const backdrop = page.getByTestId("agents-sidebar-backdrop");
  await expect(backdrop).toBeVisible();
  const box = await backdrop.boundingBox();
  if (!box) throw new Error("backdrop 无布局盒");
  await page.mouse.click(box.x + box.width - 20, box.y + box.height / 2);
  await expect(page.locator('[data-testid="agents-sidebar"]:visible')).toHaveCount(0);

  // 持久化偏好不被窄距交互改写(宽窗口仍按偏好还原内联展开)。
  const persisted = await page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const store = w.__zustandStore__ as
      | { getState: () => { agentsSidebarOpen: boolean } }
      | undefined;
    return store?.getState().agentsSidebarOpen ?? null;
  });
  expect(persisted).toBe(true);
});

// 2026-09-17 可辨识性:卡片 cwd 独立行(home 折叠 + 基名加粗)+
// running 态活动摘要(snapshot 携带 / busy 事件更新)。
test("卡片显示 cwd 独立行与 running 摘要;busy 事件刷新摘要", async ({
  page,
}) => {
  await installTauriShim(page);
  await page.addInitScript(() => {
    window.__YH_E2E__.setAgentStatusSnapshot([
      {
        tab_id: "pane-1",
        agent_id: "kimi-code",
        display_name: "Kimi Code",
        state: "running",
        excerpt: "正在写测试",
        options: [],
      },
    ]);
  });
  // shim 的 get_home_dir = /Users/example;pane cwd 用绝对路径验证折叠。
  const seeded = seed(true);
  seeded.terminal.tabs[0].panes["pane-1"].cwd = "/Users/example/github/example-project";
  await seedStore(page, seeded, 51);
  await page.goto("/");
  await waitForBoot(page);

  await page.locator('[data-testid="agents-sidebar-rail"]:visible').click();
  const card = page.locator('[data-testid="agents-sidebar-item-pane-1"]:visible');
  // running 摘要可见
  await expect(card).toContainText("正在写测试");
  // cwd 独立行:home 折叠 + 基名加粗
  const cwdLine = page.getByTestId("agents-card-cwd-pane-1");
  await expect(cwdLine).toContainText("~/github/");
  await expect(cwdLine.locator(".agents-card-cwd-base")).toHaveText(
    "example-project",
  );

  // busy 事件携带新摘要 → 卡片更新
  await page.evaluate(() => {
    window.__YH_E2E__.emitInteractionEvent({
      kind: "busy",
      tab_id: "pane-1",
      agent_id: "kimi-code",
      excerpt: "跑 e2e 验证",
      options: [],
    });
  });
  await expect(card).toContainText("跑 e2e 验证");
  await expect(card).not.toContainText("正在写测试");
});

// 2026-09-20 卡片状态行:snapshot 携带 status(模型 / thinking / 权限 /
// context)即渲染;status_update 事件实时更新(context% 增长);不起 host
// 回合(codingMode 侧 status_update 提前 return,不打扰 chat)。
test("卡片状态行:snapshot 渲染四段,status_update 实时更新", async ({
  page,
}) => {
  await installTauriShim(page);
  await page.addInitScript(() => {
    window.__YH_E2E__.setAgentStatusSnapshot([
      {
        tab_id: "pane-1",
        agent_id: "kimi-code",
        display_name: "Kimi Code",
        state: "running",
        excerpt: "",
        options: [],
        status: {
          model: "K3",
          thinking: "high",
          permission: "never ask",
          context_pct: 13,
          context_detail: "132k/1M",
        },
      },
    ]);
  });
  await seedStore(page, seed(true), 51);
  await page.goto("/");
  await waitForBoot(page);

  await page.locator('[data-testid="agents-sidebar-rail"]:visible').click();
  const line = page.getByTestId("agents-card-status-pane-1");
  await expect(line).toContainText("K3");
  await expect(line).toContainText("思考 high");
  await expect(line).toContainText("从不询问");
  await expect(line).toContainText("上下文 13% (132k/1M)");

  // status_update:context% 变化 → 状态行实时刷新,状态 pill 不变
  await page.evaluate(() => {
    window.__YH_E2E__.emitInteractionEvent({
      kind: "status_update",
      tab_id: "pane-1",
      agent_id: "kimi-code",
      excerpt: "",
      options: [],
      status: {
        model: "K3",
        thinking: "high",
        permission: "auto",
        context_pct: 47,
        context_detail: "482k/1M",
      },
    });
  });
  await expect(line).toContainText("上下文 47% (482k/1M)");
  await expect(
    page.locator('[data-testid="agents-sidebar-item-pane-1"]:visible').locator(".agents-pill--running"),
  ).toBeVisible();
});

// 2026-09-19 持久显示(docked):terminal 满屏(chat 面板隐藏但保留)
// 时状态栏常驻 —— in-flow 占 app-body 左缘(收起 20px rail / 展开 200px
// 内联面板,terminal 相应变窄,不用浮层:浮层会盖住终端首列,当日用户
// 反馈否决);开合读写持久化偏好(v48 默认 true:进场即展开,‹ 收起并记住)。
test("terminal 满屏:状态栏内联常驻,进场默认展开,‹ 收起写回偏好", async ({
  page,
}) => {
  await installTauriShim(page);
  await page.addInitScript((entries) => {
    window.__YH_E2E__.setAgentStatusSnapshot(entries);
  }, SNAPSHOT);
  await seedStore(
    page,
    { ...seed(true), viewMode: "terminal-focused", agentsSidebarOpen: true },
    49,
  );
  await page.goto("/");
  await waitForBoot(page);

  // 进场即展开(持久化 open=true):内联面板,无浮层无背板。
  const sidebar = page.locator('[data-testid="agents-sidebar"]:visible');
  await expect(sidebar).toHaveClass(/agents-sidebar--docked/);
  await expect(sidebar).not.toHaveClass(/agents-sidebar--overlay/);
  await expect(page.getByTestId("agents-sidebar-backdrop")).toHaveCount(0);
  await expect(
    page.locator('[data-testid="agents-sidebar-item-pane-1"]:visible'),
  ).toContainText("Kimi Code #1");

  // ‹ 收起 → 回到常驻 rail,偏好写回 false。
  await page.locator('[data-testid="agents-sidebar-collapse"]:visible').click();
  await expect(sidebar).toHaveCount(0);
  await expect(page.locator('[data-testid="agents-sidebar-rail"]:visible')).toBeVisible();
  const persisted = await page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const store = w.__zustandStore__ as
      | { getState: () => { agentsSidebarOpen: boolean } }
      | undefined;
    return store?.getState().agentsSidebarOpen ?? null;
  });
  expect(persisted).toBe(false);

  // 点 rail 重新展开(写回 true),仍是内联面板。
  await page.locator('[data-testid="agents-sidebar-rail"]:visible').click();
  await expect(page.locator('[data-testid="agents-sidebar"]:visible')).toHaveClass(
    /agents-sidebar--docked/,
  );
});

test("terminal 满屏:收起偏好进场只见常驻 rail", async ({
  page,
}) => {
  await installTauriShim(page);
  await seedStore(
    page,
    { ...seed(true), viewMode: "terminal-focused", agentsSidebarOpen: false },
    49,
  );
  await page.goto("/");
  await waitForBoot(page);

  // rail 常驻(不再随 chat 面板消失),无抽屉无背板。
  await expect(page.locator('[data-testid="agents-sidebar-rail"]:visible')).toBeVisible();
  await expect(page.locator('[data-testid="agents-sidebar"]:visible')).toHaveCount(0);
  await expect(page.getByTestId("agents-sidebar-backdrop")).toHaveCount(0);
});

// 固定侧栏保持紧凑；完整上下文通过状态 tooltip 查看。
test("terminal 满屏:208px 侧栏保留完整状态 tooltip", async ({
  page,
}) => {
  await installTauriShim(page);
  await page.addInitScript(() => {
    window.__YH_E2E__.setAgentStatusSnapshot([
      {
        tab_id: "pane-1",
        agent_id: "kimi-code",
        display_name: "Kimi Code",
        state: "running",
        excerpt: "",
        options: [],
        status: {
          model: "K3",
          thinking: "high",
          permission: "never ask",
          context_pct: 13,
          context_detail: "132k/1M",
        },
      },
    ]);
  });
  await seedStore(
    page,
    { ...seed(true), viewMode: "terminal-focused", agentsSidebarOpen: true },
    49,
  );
  await page.goto("/");
  await waitForBoot(page);

  const sidebar = page.locator('[data-testid="agents-sidebar"]:visible');
  await expect(sidebar).toHaveClass(/agents-sidebar--docked/);
  // 括号明细被容器查询隐藏，主段仍在。
  const detail = sidebar.locator(".agents-card-status-detail");
  await expect(detail).toBeHidden();
  const line = sidebar.getByTestId("agents-card-status-pane-1");
  await expect(line).toContainText("上下文 13%");

  await expect(sidebar).toHaveCSS("width", "208px");
  await expect(line).toHaveAttribute("title", /132k\/1M/);
});

test("959/960/961 往返保留输入、附件、pane 和终端 DOM；抽屉 Escape 恢复焦点", async ({
  page,
}) => {
  await installTauriShim(page);
  await page.addInitScript((entries) => {
    window.__YH_E2E__.setAgentStatusSnapshot(entries);
  }, SNAPSHOT);
  await seedStore(page, { ...seed(true), agentsSidebarOpen: true }, 51);
  await page.goto("/");
  await waitForBoot(page);

  const input = page.getByTestId("composer-input");
  await input.fill("跨断点保留草稿");
  await page.getByTestId("composer-file-input").setInputFiles({
    name: "test.png", mimeType: "image/png",
    buffer: Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==", "base64"),
  });
  await expect(page.getByTestId("composer-image-chip")).toHaveCount(1);
  await page.locator(".xterm").first().evaluate((el) => el.setAttribute("data-original-terminal", "true"));
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
  for (const width of [959, 960, 961, 959, 961]) {
    await page.setViewportSize({ width, height: 700 });
    const sidebar = page.locator('[data-testid="agents-sidebar"]:visible');
    if (width <= 960) {
      const rail = page.getByTestId("agents-sidebar-rail");
      await rail.click();
      await expect(sidebar).toHaveClass(/agents-sidebar--overlay/);
      await page.keyboard.press("Escape");
      await expect(rail).toBeFocused();
    } else {
      await expect(sidebar).toHaveClass(/agents-sidebar--docked/);
      await expect(sidebar).toHaveCSS("width", "208px");
    }
    await expect(input).toHaveValue("跨断点保留草稿");
    await expect(page.getByTestId("composer-image-chip")).toHaveCount(1);
    await expect(page.locator('[data-original-terminal="true"]')).toHaveCount(1);
  }
  expect(await page.evaluate(() => window.__YH_E2E__.getInvokeLog().filter((c) => c.cmd === "create_shell" || c.cmd === "terminal_write"))).toHaveLength(0);
});
