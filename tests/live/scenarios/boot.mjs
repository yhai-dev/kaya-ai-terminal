// Task 4: boot 场景 —— driver 在 WebView 内执行。
//
// 断言应用已 boot、mock-auth 登录快照为 paid、网关 listener 已 running(空
// 路由)。**不得调用任何写命令**;登录只走既有 mock-auth/UI seam(Settings →
// 账户 → 高级 → 粘贴 refresh_token,auth_complete_callback 生产命令)。
// 本子场景不操作 PTY —— 首个自动 PTY 可能因网关端口未就绪而失败,这是
// 预期行为,由 gateway 场景经真实 UI 重连覆盖。
import { ui, readOnly, snapshotHasPaidAccess, openSettingsTab } from "../webdriver-page.mjs";

// mock-auth 的 paid 分派:refresh_token 反转后 take(4) == "paid"(auth_tauri.rs
// fetch_entitlement_mock 的 rev-take-4 语义;"rt_diap" 是生产测试同款值)。
const MOCK_PAID_REFRESH_TOKEN = "rt_diap";

export async function loginViaPasteToken({ signal }) {
  await openSettingsTab("account", { signal });
  await ui.clickTestId("account-advanced-toggle", { signal });
  await ui.fillTestId("account-advanced-refresh-token", MOCK_PAID_REFRESH_TOKEN, { signal });
  await ui.clickTestId("account-advanced-submit", { signal });
  // 登录落定:auth_get_snapshot 返回非 null 且 paid。
  await ui.waitFor(
    async () => snapshotHasPaidAccess(await readOnly.authSnapshot().catch(() => null)),
    { signal, timeout: 15_000 },
  );
}

export async function boot(ctx) {
  const { signal } = ctx;
  // 1) 应用 boot:设置入口与终端面板已挂载(真实 DOM)。
  await ui.waitFor(
    async () => (await ui.visible(ui.byTestId("settings-btn"))) && (await ui.visible(ui.byTestId("terminal-panel"))),
    { signal, timeout: 60_000 },
  );
  // 2) mock 登录(既有 UI seam,见上)。
  await loginViaPasteToken({ signal });
  // 3) 生产只读 wrapper 读回:登录快照 + 网关运行态。
  const snap = await readOnly.authSnapshot();
  const gw = await readOnly.gatewayStatus();
  return {
    booted: true,
    login_paid: snapshotHasPaidAccess(snap),
    gateway_running: gw.running === true,
    gateway_port: typeof gw.port === "number" ? gw.port : null,
  };
}
