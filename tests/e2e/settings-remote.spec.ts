// 远程控制(云中继)Settings 面板 e2e(2026-09-15,Phase 1 任务 1-F;
// spec: docs/superpowers/specs/2026-09-15-remote-access-design.md §6.3)。
//
// 边界:e2e 跑在 Vite dev server + tauri-shim,Rust 不运行 —— relay 全
// 链路已由 cargo 侧 mock_relay 测试覆盖(src-tauri/src/remote_tauri/
// tests.rs)。这里锁的是 UI / 命令 wire 形状与面板交互流:
//   1. 面板可达性:Settings → 「远程访问」tab → 面板渲染(设备名 /
//      设备 id / 开关 / 隐私文案);
//   2. enable 成功流:remote_enable(无 payload)→ 状态刷新为
//      running/online(shim 内存态镜像生产 build_status_payload 语义);
//   3. enable entitlement 拒绝流:友好 toast(gate.subscriptionRequired,
//      内部 "entitlement:" 格式不上屏)+ 开关回滚 + remote_disable 撤销;
//   4. enable 一般失败流:remote.enableFailed toast + 回滚;
//   5. disable 流:remote_disable(无 payload)→ 状态区变「未运行」;
//   6. 改名流:remote_set_device_name 收到 { deviceName }(camelCase
//      顶层,tripwire 级 —— Rust 无 rename_all,snake_case 漂移在这里
//      直接红);非法名(空 / 超长 / 控制字符)不发出 invoke + 校验提示;
//   7. 状态展示:transport 四态 + last_error + liveness 相对时间
//      (auth_failed 态有明确错误展示);
//   8. 未登录 / 无付费引导态:开关禁用 + 引导文案。
//
// shim 侧:remote_* 内存态 handler 在 tauri-shim.ts(remoteState 镜像生产
// 语义:enable 成功 → enabled/running/online + 建设备身份;disable →
// fail-safe 翻 false;set_device_name 顺带建身份但不构成启用)。固定
// transport 展示态与 auth 状态走 setInvokeResult 覆写(注册顺序在
// installTauriShim 之后,boot 首次轮询即拿到 override,同 im-channel.
// spec.ts 先例)。

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

/** 面板断言一律以 locale 文件为准(public/locales/zh-CN/settings.json
 *  remote.* / gate.*),不硬编码错文案。 */
const TXT = {
  tab: "远程访问",
  privacyNotice:
    "启用后,对话内容将经 yunhou 服务器中转(仅内存透传、不落盘),远程端与桌面看到的内容一致。API 密钥不经中转,仍由本机直连 provider。全程 TLS 加密;关闭后立即停止浏览器远程访问,若仍开启「跨机协同」,共享云中继会继续保持连接。",
  webHint: "启用后,在浏览器登录 yunhou 官网并打开「远程控制」页,即可访问此设备。",
  requiresLogin: "请先登录 yunhou 账号再启用远程访问(设置 → 账户与订阅)",
  requiresSubscription: "远程访问需要有效订阅,请到 设置 → 账户与订阅 升级",
  deviceIdEmpty: "启用后自动生成",
  spaStatusRunning: "浏览器远程访问（SPA）：● 运行中",
  spaStatusEnabledStopped: "浏览器远程访问（SPA）：○ 已启用（中继未运行）",
  spaStatusStopped: "浏览器远程访问（SPA）：○ 未启用",
  relayStatusRunning: "共享云中继：● 运行中",
  relayStatusPeerOnly: "共享云中继：● 运行中（由「跨机协同」保持连接）",
  relayStatusShared: "共享云中继：● 运行中（浏览器远程访问与「跨机协同」共用）",
  relayStatusStopped: "共享云中继：○ 未运行",
  transportConnecting: "连接状态:连接中",
  transportOnline: "连接状态:已连接",
  transportOffline: "连接状态:离线(自动重连中)",
  transportAuthFailed: "连接状态:鉴权失败(付费状态失效,已停止)",
  deviceNameInvalid: "设备名不能为空、不超过 64 个字符,且不能包含控制字符",
  gateSubscriptionRequired: "该功能需要有效订阅,请到 设置 → 账户与订阅 升级",
} as const;

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // 预置 localStorage(persist key "kaya"):shellAlive / terminal.tabs /
  // truthy shell.sessionId 是 boot 时序的既有门槛,照 im-channel.spec.ts
  // 先例(version 22 → 走 migrate 补默认字段)。
  await page.addInitScript(() => {
    if (localStorage.getItem("kaya") !== null) return;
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
  });
});

// ---------------------------------------------------------------------------
// Helper:打开 Settings 并切到「远程访问」tab,等面板渲染 + 首次
// remote_status 落定(开关由 status===null 的禁用态翻为可用)。
// ---------------------------------------------------------------------------
async function openRemoteTab(page: Page): Promise<void> {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-remote").click();
  await expect(page.getByTestId("settings-remote-panel")).toBeVisible();
  // 首次状态查询落定(轮询是异步的,expect 重试 —— 不依赖时序巧合)。
  await expect(page.getByTestId("settings-remote-status")).not.toBeEmpty();
}

/** 覆写 remote_status 返回(addInitScript 注册顺序在 installTauriShim
 *  之后,面板挂载的首次查询即拿到 override)。 */
function stubRemoteStatus(status: Record<string, unknown>) {
  return (page: Page) =>
    page.addInitScript((s) => {
      (
        window as unknown as {
          __YH_E2E__: { setInvokeResult(cmd: string, v: unknown): void };
        }
      ).__YH_E2E__.setInvokeResult("remote_status", s);
    }, status);
}

/** 覆写 auth 快照(未登录传 null;无付费传过期 trial)。auth_check_entitlement
 *  一并覆写(boot 对账走同一快照)。 */
function stubAuthSnapshot(snapshot: Record<string, unknown> | null) {
  return (page: Page) =>
    page.addInitScript((s) => {
      const yh = (
        window as unknown as {
          __YH_E2E__: { setInvokeResult(cmd: string, v: unknown): void };
        }
      ).__YH_E2E__;
      yh.setInvokeResult("auth_get_snapshot", s);
      yh.setInvokeResult("auth_check_entitlement", s);
    }, snapshot);
}

async function getInvokeLog(
  page: Page,
): Promise<Array<{ cmd: string; args: unknown }>> {
  return page.evaluate(() => window.__YH_E2E__.getInvokeLog());
}

// ── 1. 面板可达性 ────────────────────────────────────────────────────────
test("Settings → 远程访问 tab 可见可点,面板渲染默认未启用态", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await page.getByRole("button", { name: "设置" }).click();
  // 2026-10-12 Task 3:默认视口下可见的 tab 控件是左导航(settings-nav-*)。
  const tab = page.getByTestId("settings-nav-remote");
  await expect(tab).toBeVisible();
  await expect(tab).toHaveText(TXT.tab);
  await tab.click();

  await expect(page.getByTestId("settings-remote-panel")).toBeVisible();
  const toggle = page.getByTestId("settings-remote-enabled");
  await expect(toggle).toBeVisible();
  // 默认登录 + trial active(shim auth 默认)→ 开关可用、未勾选。
  await expect(toggle).toBeEnabled();
  await expect(toggle).not.toBeChecked();
  // §6.3 opt-in 隐私明示必须始终可见(文案即声明本体)。
  await expect(
    page.getByTestId("settings-remote-privacy-notice"),
  ).toHaveText(TXT.privacyNotice);
  await expect(page.getByTestId("settings-remote-web-hint")).toHaveText(
    TXT.webHint,
  );
  // 未启用:设备 id 未生成;设备名输入为空;SPA 未启用 + 共享中继未运行。
  await expect(
    page.getByTestId("settings-remote-device-id-empty"),
  ).toHaveText(TXT.deviceIdEmpty);
  await expect(page.getByTestId("settings-remote-device-name")).toHaveValue("");
  await expect(page.getByTestId("settings-remote-status")).toHaveText(
    TXT.spaStatusStopped,
  );
  await expect(page.getByTestId("settings-remote-relay-status")).toHaveText(
    TXT.relayStatusStopped,
  );
  // 未运行不渲染 transport / liveness 行。
  await expect(page.getByTestId("settings-remote-transport")).toHaveCount(0);
  await expect(page.getByTestId("settings-remote-last-frame")).toHaveCount(0);
});

// ── 2. enable 成功流 ─────────────────────────────────────────────────────
test("拨开关:remote_enable(无 payload)→ 状态刷新为 running/online", async ({
  page,
}) => {
  await openRemoteTab(page);
  const toggle = page.getByTestId("settings-remote-enabled");
  await toggle.click();

  // remote_enable 被调且无业务参数(remote.ts 只传命令名;Tauri 空 payload
  // 序列化为 undefined —— 与 channel_stop 断言同口径)。
  await page.waitForFunction(
    () =>
      window.__YH_E2E__.getInvokeLog().some((c) => c.cmd === "remote_enable"),
    { timeout: 5_000 },
  );
  const enableCall = (await getInvokeLog(page)).find(
    (c) => c.cmd === "remote_enable",
  );
  expect(enableCall?.args ?? {}).toEqual({});

  // 状态刷新(onToggle 的 finally 里 refreshStatus):shim 内存态已翻
  // enabled/running/online → 开关回读为勾选、SPA 与共享中继均变运行中/已连接。
  await expect(toggle).toBeChecked();
  await expect(page.getByTestId("settings-remote-status")).toHaveText(
    TXT.spaStatusRunning,
  );
  await expect(page.getByTestId("settings-remote-relay-status")).toHaveText(
    TXT.relayStatusRunning,
  );
  await expect(page.getByTestId("settings-remote-transport")).toHaveText(
    TXT.transportOnline,
  );
  // 设备身份由 shim 在 enable 时生成(生产:load_or_create_device)。
  await expect(page.getByTestId("settings-remote-device-id")).toHaveText(
    "dev_e2e_01",
  );
  await expect(page.getByTestId("settings-remote-last-frame")).toContainText(
    "最近活动:刚刚",
  );
  // 成功路径不应有 remote_disable(回滚只属于失败路径)。
  const log = await getInvokeLog(page);
  expect(log.some((c) => c.cmd === "remote_disable")).toBe(false);
});

// ── 3. enable entitlement 拒绝流 ─────────────────────────────────────────
test("enable 被 entitlement 拒:友好 toast + 开关回滚 + remote_disable 撤销", async ({
  page,
}) => {
  // 与 Rust require_paid_access("remote") 的 Err 文本同形(auth_tauri.rs
  // paid_gate_reason_wire_format_exact_tripwire 锁死的格式)。
  await page.addInitScript(() => {
    (
      window as unknown as {
        __YH_E2E__: { failCommand(cmd: string, msg: string): void };
      }
    ).__YH_E2E__.failCommand(
      "remote_enable",
      "entitlement: subscription required (feature=remote, plan=Trial, status=Expired)",
    );
  });
  await openRemoteTab(page);
  const toggle = page.getByTestId("settings-remote-enabled");
  await toggle.click();

  // 友好文案上屏(gate.subscriptionRequired,feature=remote 非 builtin_chat /
  // coding_mode → 通用订阅引导);内部 "entitlement:" 格式不上屏。
  await expect(
    page.getByText(TXT.gateSubscriptionRequired, { exact: false }),
  ).toBeVisible({ timeout: 5_000 });
  await expect(page.getByText(/entitlement:/)).toHaveCount(0);

  // 面板契约(组件测试已锁,e2e 再锁一层):回滚 = best-effort
  // remote_disable(后端 enable 先落 enabled=true 再失败,UI 显式撤销)。
  await page.waitForFunction(
    () =>
      window.__YH_E2E__.getInvokeLog().some((c) => c.cmd === "remote_disable"),
    { timeout: 5_000 },
  );
  const log = await getInvokeLog(page);
  const enableIdx = log.findIndex((c) => c.cmd === "remote_enable");
  const disableIdx = log.findIndex((c) => c.cmd === "remote_disable");
  expect(enableIdx).toBeGreaterThanOrEqual(0);
  expect(disableIdx).toBeGreaterThan(enableIdx);

  // 开关回滚为未勾选(shim 状态从未翻动 + disable 兜底)。
  await expect(toggle).not.toBeChecked();
  await expect(page.getByTestId("settings-remote-status")).toHaveText(
    TXT.spaStatusStopped,
  );
  await expect(page.getByTestId("settings-remote-relay-status")).toHaveText(
    TXT.relayStatusStopped,
  );
});

// ── 4. enable 一般失败流 ─────────────────────────────────────────────────
test("enable 一般失败:enableFailed toast + 回滚", async ({ page }) => {
  await page.addInitScript(() => {
    (
      window as unknown as {
        __YH_E2E__: { failCommand(cmd: string, msg: string): void };
      }
    ).__YH_E2E__.failCommand("remote_enable", "relay unreachable");
  });
  await openRemoteTab(page);
  const toggle = page.getByTestId("settings-remote-enabled");
  await toggle.click();

  // 非 entitlement 错误走 remote.enableFailed(带原始错误文本)。
  await expect(page.getByText(/启用失败/)).toBeVisible({ timeout: 5_000 });
  await expect(page.getByText(/relay unreachable/)).toBeVisible();

  await page.waitForFunction(
    () =>
      window.__YH_E2E__.getInvokeLog().some((c) => c.cmd === "remote_disable"),
    { timeout: 5_000 },
  );
  await expect(toggle).not.toBeChecked();
  await expect(page.getByTestId("settings-remote-status")).toHaveText(
    TXT.spaStatusStopped,
  );
  await expect(page.getByTestId("settings-remote-relay-status")).toHaveText(
    TXT.relayStatusStopped,
  );
});

// ── 5. disable 流 ────────────────────────────────────────────────────────
test("已启用状态关开关:remote_disable 被调,状态区变「未运行」", async ({
  page,
}) => {
  await openRemoteTab(page);
  const toggle = page.getByTestId("settings-remote-enabled");
  // 先启用(经 UI 全流程),等勾选落定再关。
  await toggle.click();
  await expect(toggle).toBeChecked();
  await expect(page.getByTestId("settings-remote-status")).toHaveText(
    TXT.spaStatusRunning,
  );
  await expect(page.getByTestId("settings-remote-relay-status")).toHaveText(
    TXT.relayStatusRunning,
  );

  await toggle.click();
  await page.waitForFunction(
    () =>
      window.__YH_E2E__.getInvokeLog().some((c) => c.cmd === "remote_disable"),
    { timeout: 5_000 },
  );
  const log = await getInvokeLog(page);
  const disableIdx = log.findIndex((c) => c.cmd === "remote_disable");
  const enableIdx = log.findIndex((c) => c.cmd === "remote_enable");
  expect(enableIdx).toBeGreaterThanOrEqual(0);
  expect(disableIdx).toBeGreaterThan(enableIdx);
  // remote_disable 无业务参数(fail-safe,invoke 只传命令名)。
  expect(log[disableIdx]?.args ?? {}).toEqual({});

  await expect(toggle).not.toBeChecked();
  await expect(page.getByTestId("settings-remote-status")).toHaveText(
    TXT.spaStatusStopped,
  );
  await expect(page.getByTestId("settings-remote-relay-status")).toHaveText(
    TXT.relayStatusStopped,
  );
  // 未运行后 transport / liveness 行不再渲染。
  await expect(page.getByTestId("settings-remote-transport")).toHaveCount(0);
  await expect(page.getByTestId("settings-remote-last-frame")).toHaveCount(0);
});

// ── 6. 改名流(camelCase wire tripwire)────────────────────────────────────
test("编辑设备名保存:remote_set_device_name 收到 { deviceName }(camelCase 顶层)", async ({
  page,
}) => {
  await openRemoteTab(page);
  const input = page.getByTestId("settings-remote-device-name");
  const save = page.getByTestId("settings-remote-device-name-save");
  // 未编辑时保存按钮禁用(nameDirty=false)。
  await expect(save).toBeDisabled();

  await input.fill("客厅 Mac");
  await expect(save).toBeEnabled();
  await save.click();

  await page.waitForFunction(
    () =>
      window.__YH_E2E__
        .getInvokeLog()
        .some((c) => c.cmd === "remote_set_device_name"),
    { timeout: 5_000 },
  );
  const call = (await getInvokeLog(page)).find(
    (c) => c.cmd === "remote_set_device_name",
  );
  // tripwire 级:Rust 无 rename_all,顶层参数必须是 camelCase deviceName;
  // 任何 snake_case 漂移(device_name)在这里直接红。
  expect(call?.args).toEqual({ deviceName: "客厅 Mac" });

  // 成功 toast + 草稿回到「跟随 status」模式(shim 已落新名)。
  await expect(page.getByText(/设备名已保存/)).toBeVisible({ timeout: 5_000 });
  await expect(input).toHaveValue("客厅 Mac");
  await expect(save).toBeDisabled();
});

test("非法设备名(空 / 超长 / 控制字符):不发出 invoke + 校验提示", async ({
  page,
}) => {
  // 预置已有设备名:空名用例需要「清空后有 diff」才可点保存(面板
  // nameDirty 门槛;设备名本为空时清空不算编辑,够不到校验分支)。
  await stubRemoteStatus({
    running: false,
    connected: false,
    status: null,
    spa_enabled: false,
    peer_enabled: false,
    enabled: false,
    device_id: "dev_e2e_01",
    device_name: "e2e-mac",
    transport: null,
    incompatible_peers: [],
    last_error: null,
    last_frame_at: null,
    last_inbound_at: null,
  })(page);
  await openRemoteTab(page);
  const input = page.getByTestId("settings-remote-device-name");
  const save = page.getByTestId("settings-remote-device-name-save");
  const errorHint = page.getByTestId("settings-remote-device-name-error");
  await expect(input).toHaveValue("e2e-mac");

  // 空名:清空现有名 → dirty → 可点保存 → 前端校验拦下。
  await input.fill("");
  await expect(save).toBeEnabled();
  await save.click();
  await expect(errorHint).toHaveText(TXT.deviceNameInvalid);

  // 超长(65 字符;上限 64):改输入即清错,保存再次命中校验。
  await input.fill("a".repeat(65));
  await expect(errorHint).toHaveCount(0);
  await save.click();
  await expect(errorHint).toHaveText(TXT.deviceNameInvalid);

  // 控制字符(BEL)。
  await input.fill("ab\u0007cd");
  await expect(errorHint).toHaveCount(0);
  await save.click();
  await expect(errorHint).toHaveText(TXT.deviceNameInvalid);

  // 三轮全部未触及后端。
  const log = await getInvokeLog(page);
  expect(log.some((c) => c.cmd === "remote_set_device_name")).toBe(false);
});

// ── 7. 状态展示(transport 四态 + last_error + liveness)─────────────────
const RUNNING_BASE = {
  running: true,
  connected: false,
  status: null as "connecting" | "online" | "offline" | "auth_failed" | null,
  spa_enabled: true,
  peer_enabled: false,
  enabled: true,
  device_id: "dev_e2e_01",
  device_name: "e2e-mac",
  incompatible_peers: [] as Array<Record<string, unknown>>,
};

test("transport=connecting:连接中文案 + liveness「从未」", async ({ page }) => {
  await stubRemoteStatus({
    ...RUNNING_BASE,
    connected: false,
    status: "connecting",
    transport: "connecting",
    last_error: null,
    last_frame_at: null,
    last_inbound_at: null,
  })(page);
  await openRemoteTab(page);
  await expect(page.getByTestId("settings-remote-status")).toHaveText(
    TXT.spaStatusRunning,
  );
  await expect(page.getByTestId("settings-remote-relay-status")).toHaveText(
    TXT.relayStatusRunning,
  );
  await expect(page.getByTestId("settings-remote-transport")).toHaveText(
    TXT.transportConnecting,
  );
  // null liveness → 「从未」,绝不显示 1970。
  await expect(page.getByTestId("settings-remote-last-frame")).toHaveText(
    "最近活动:从未",
  );
  await expect(page.getByTestId("settings-remote-last-inbound")).toHaveText(
    "最近收到远程指令:从未",
  );
});

test("transport=online + liveness 相对时间渲染", async ({ page }) => {
  const now = Math.floor(Date.now() / 1000);
  await stubRemoteStatus({
    ...RUNNING_BASE,
    connected: true,
    status: "online",
    transport: "online",
    last_error: null,
    last_frame_at: now,
    // 600 秒前 → 「10 分钟前」(floor)。
    last_inbound_at: now - 600,
  })(page);
  await openRemoteTab(page);
  await expect(page.getByTestId("settings-remote-transport")).toHaveText(
    TXT.transportOnline,
  );
  // 桶界漂移容许:stub 计算时间与渲染时刻的墙钟差跨分钟界时,
  // 「刚刚」→「1 分钟前」/「10 分钟前」→「11 分钟前」,两侧都合法
  // (时序三反模式 §1:不钉死绝对墙钟推导出的单一桶)。
  await expect(page.getByTestId("settings-remote-last-frame")).toHaveText(
    /最近活动:(刚刚|1 分钟前)/,
  );
  await expect(page.getByTestId("settings-remote-last-inbound")).toHaveText(
    /最近收到远程指令:(10|11) 分钟前/,
  );
});

test("transport=offline:离线文案 + last_error 展示", async ({ page }) => {
  await stubRemoteStatus({
    ...RUNNING_BASE,
    connected: false,
    status: "offline",
    transport: "offline",
    last_error: "relay websocket timeout",
    last_frame_at: null,
    last_inbound_at: null,
  })(page);
  await openRemoteTab(page);
  await expect(page.getByTestId("settings-remote-transport")).toHaveText(
    TXT.transportOffline,
  );
  await expect(page.getByTestId("settings-remote-last-error")).toHaveText(
    "最近错误:relay websocket timeout",
  );
});

test("transport=auth_failed:明确错误展示(付费失效已停止)", async ({ page }) => {
  await stubRemoteStatus({
    ...RUNNING_BASE,
    connected: false,
    status: "auth_failed",
    transport: "auth_failed",
    last_error: "ticket 401: entitlement lost",
    last_frame_at: null,
    last_inbound_at: null,
  })(page);
  await openRemoteTab(page);
  await expect(page.getByTestId("settings-remote-transport")).toHaveText(
    TXT.transportAuthFailed,
  );
  await expect(page.getByTestId("settings-remote-last-error")).toHaveText(
    "最近错误:ticket 401: entitlement lost",
  );
});

test("SPA 已启用但共享中继未运行:展示已启用(中继未运行)与中继未运行且隐藏 transport", async ({
  page,
}) => {
  await stubRemoteStatus({
    ...RUNNING_BASE,
    running: false,
    connected: false,
    status: null,
    transport: null,
    spa_enabled: true,
    peer_enabled: false,
    enabled: true,
    last_error: null,
    last_frame_at: null,
    last_inbound_at: null,
  })(page);
  await openRemoteTab(page);
  await expect(page.getByTestId("settings-remote-enabled")).toBeChecked();
  await expect(page.getByTestId("settings-remote-status")).toHaveText(
    TXT.spaStatusEnabledStopped,
  );
  await expect(page.getByTestId("settings-remote-relay-status")).toHaveText(
    TXT.relayStatusStopped,
  );
  await expect(page.getByTestId("settings-remote-transport")).toHaveCount(0);
  await expect(page.getByTestId("settings-remote-last-frame")).toHaveCount(0);
});

// ── 8. 未登录 / 无付费引导态 ─────────────────────────────────────────────
test("未登录:开关禁用 + 登录引导文案", async ({ page }) => {
  await stubAuthSnapshot(null)(page);
  await openRemoteTab(page);
  const toggle = page.getByTestId("settings-remote-enabled");
  await expect(toggle).toBeDisabled();
  await expect(page.getByTestId("settings-remote-login-hint")).toHaveText(
    TXT.requiresLogin,
  );
  // 未登录时不叠付费引导(两个 hint 互斥)。
  await expect(page.getByTestId("settings-remote-paid-hint")).toHaveCount(0);
});

test("已登录但无付费:开关禁用 + 订阅引导文案", async ({ page }) => {
  const now = new Date();
  await stubAuthSnapshot({
    user_id: "usr_e2e",
    provider: "wechat",
    nickname: "e2e user",
    email: "e2e@example.com",
    plan: "trial",
    status: "active",
    has_access: false,
    trial_started_at: new Date(now.getTime() - 30 * 86400000).toISOString(),
    // trial 已过期 → snapshotHasPaidAccess false(auth.ts 镜像 Rust 口径)。
    trial_expires_at: new Date(now.getTime() - 86400000).toISOString(),
    subscription_expires_at: null,
    verified_at: now.toISOString(),
  })(page);
  await openRemoteTab(page);
  const toggle = page.getByTestId("settings-remote-enabled");
  await expect(toggle).toBeDisabled();
  await expect(page.getByTestId("settings-remote-paid-hint")).toHaveText(
    TXT.requiresSubscription,
  );
  await expect(page.getByTestId("settings-remote-login-hint")).toHaveCount(0);
});

// ── 9. SPA 与跨机协同独立开关契约 ───────────────────────────────────────
async function queryRemoteStatus(page: Page): Promise<Record<string, unknown>> {
  return page.evaluate(
    () =>
      (
        window as unknown as {
          __TAURI_INTERNALS__: {
            invoke(cmd: string, args?: unknown): Promise<Record<string, unknown>>;
          };
        }
      ).__TAURI_INTERNALS__.invoke("remote_status"),
  );
}

test("独立开关:开启跨机协同保持远程访问(SPA)未勾选、共享中继运行且不调用 remote_enable", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-peer").click();
  await expect(page.getByTestId("settings-peer-panel")).toBeVisible();
  await expect(page.getByTestId("settings-peer-channel-status")).toContainText("○ 未连接");

  await page.getByTestId("settings-peer-enabled").click();
  await expect(page.getByTestId("settings-peer-enabled")).toBeChecked();
  await expect(page.getByTestId("settings-peer-channel-status")).toContainText("● 已连接");

  const statusAfterPeerOn = await queryRemoteStatus(page);
  expect(statusAfterPeerOn).toMatchObject({
    enabled: false,
    spa_enabled: false,
    peer_enabled: true,
    running: true,
    connected: true,
    status: "online",
    transport: "online",
  });
  expect(Array.isArray(statusAfterPeerOn.incompatible_peers)).toBe(true);

  await page.getByTestId("settings-nav-remote").click();
  await expect(page.getByTestId("settings-remote-panel")).toBeVisible();
  await expect(page.getByTestId("settings-remote-status")).toHaveText(TXT.spaStatusStopped);
  await expect(page.getByTestId("settings-remote-status")).not.toContainText("运行中");
  await expect(page.getByTestId("settings-remote-relay-status")).toHaveText(
    TXT.relayStatusPeerOnly,
  );
  await expect(page.getByTestId("settings-remote-transport")).toHaveText(TXT.transportOnline);
  await expect(page.getByTestId("settings-remote-enabled")).not.toBeChecked();

  const log = await getInvokeLog(page);
  expect(log.some((c) => c.cmd === "remote_enable")).toBe(false);
});

test("独立开关:关闭 SPA 时若跨机协同仍开则保持中继运行，再关跨机协同后中继停机", async ({
  page,
}) => {
  await openRemoteTab(page);
  const remoteToggle = page.getByTestId("settings-remote-enabled");
  await remoteToggle.click();
  await expect(remoteToggle).toBeChecked();
  await expect(page.getByTestId("settings-remote-status")).toHaveText(TXT.spaStatusRunning);
  await expect(page.getByTestId("settings-remote-relay-status")).toHaveText(
    TXT.relayStatusRunning,
  );

  await page.getByTestId("settings-nav-peer").click();
  await expect(page.getByTestId("settings-peer-panel")).toBeVisible();
  await page.getByTestId("settings-peer-enabled").click();
  await expect(page.getByTestId("settings-peer-enabled")).toBeChecked();
  await expect(page.getByTestId("settings-peer-channel-status")).toContainText("● 已连接");

  await page.getByTestId("settings-nav-remote").click();
  await expect(page.getByTestId("settings-remote-panel")).toBeVisible();
  await expect(remoteToggle).toBeChecked();
  await expect(page.getByTestId("settings-remote-status")).toHaveText(TXT.spaStatusRunning);
  await expect(page.getByTestId("settings-remote-relay-status")).toHaveText(
    TXT.relayStatusShared,
  );
  await remoteToggle.click();
  await expect(remoteToggle).not.toBeChecked();
  await expect(page.getByTestId("settings-remote-status")).toHaveText(TXT.spaStatusStopped);
  await expect(page.getByTestId("settings-remote-relay-status")).toHaveText(
    TXT.relayStatusPeerOnly,
  );
  await expect(page.getByTestId("settings-remote-transport")).toHaveText(TXT.transportOnline);

  const statusAfterSpaOff = await queryRemoteStatus(page);
  expect(statusAfterSpaOff).toMatchObject({
    enabled: false,
    spa_enabled: false,
    peer_enabled: true,
    running: true,
    connected: true,
    status: "online",
    transport: "online",
  });
  expect(Array.isArray(statusAfterSpaOff.incompatible_peers)).toBe(true);

  await page.getByTestId("settings-nav-peer").click();
  await expect(page.getByTestId("settings-peer-panel")).toBeVisible();
  await expect(page.getByTestId("settings-peer-enabled")).toBeChecked();
  await expect(page.getByTestId("settings-peer-channel-status")).toContainText("● 已连接");

  await page.getByTestId("settings-peer-enabled").click();
  await expect(page.getByTestId("settings-peer-enabled")).not.toBeChecked();
  await expect(page.getByTestId("settings-peer-channel-status")).toContainText("○ 未连接");

  const statusAfterBothOff = await queryRemoteStatus(page);
  expect(statusAfterBothOff).toMatchObject({
    enabled: false,
    spa_enabled: false,
    peer_enabled: false,
    running: false,
    connected: false,
    status: null,
    transport: null,
    last_frame_at: null,
    last_inbound_at: null,
  });
  expect(Array.isArray(statusAfterBothOff.incompatible_peers)).toBe(true);

  await page.getByTestId("settings-nav-remote").click();
  await expect(page.getByTestId("settings-remote-panel")).toBeVisible();
  await expect(page.getByTestId("settings-remote-enabled")).not.toBeChecked();
  await expect(page.getByTestId("settings-remote-status")).toHaveText(TXT.spaStatusStopped);
  await expect(page.getByTestId("settings-remote-relay-status")).toHaveText(
    TXT.relayStatusStopped,
  );
  await expect(page.getByTestId("settings-remote-transport")).toHaveCount(0);
});
