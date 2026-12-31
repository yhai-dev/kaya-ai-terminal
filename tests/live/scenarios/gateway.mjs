// Task 4: gateway 场景 —— driver 在 WebView 内**只做 UI setup 并返回非敏感
// 证据**(G 裁决:占位 token 绝不进控制协议/报告/日志,页面不直接发网关协议
// 请求;协议冒烟由 supervisor 在 onResult 后从本运行 HOME 的配置读占位 token、
// 直接从 Node 向本 run 网关发四协议最小请求)。
//
// 步骤:1) Settings → 模型 → 添加 provider「isolated mock」(Custom 模板,
// base_url=fixture origin)→ 真实 API key 输入框保存 synthetic key(fixtureApiKey
// 由 driver 配置注入,仅验收 Vite 实例可见)→ 2) Agents 面板绑定 kimi-code →
// 3) 等网关 running 后经真实 UI 新建 PTY tab(此前自动 PTY 若拿到
// sandbox_unavailable 由重连覆盖)→ 4) 生产只读 wrapper 读回端口/绑定/配置形态。
import { ui, readOnly, openSettingsTab, activePaneId } from "../webdriver-page.mjs";

const MODEL_ID = "live-a";

async function addFixtureProvider(ctx) {
  const { signal, fixtureOrigin, fixtureApiKey } = ctx;
  await openSettingsTab("models", { signal });
  await ui.clickFirstVisibleTestId(["settings-profile-add", "settings-profile-add-mobile"], { signal });
  await ui.waitTestId("settings-preset-picker", { signal });
  await ui.fillTestId("settings-preset-search", "Custom", { signal });
  await ui.clickTestId("settings-preset-item-custom", { signal });
  const baseUrl = await ui.fillTestId("settings-base-url", `${fixtureOrigin}/v1`, { signal });
  if (baseUrl.value !== `${fixtureOrigin}/v1`) throw new Error("base_url_fill_mismatch");
  await ui.fillTestId("settings-api-key", fixtureApiKey, { signal });
  // 三个协议切片全部指向本 run fixture(Chat / Anthropic / OpenAI wire=both),
  // 使网关四协议冒烟(models / chat 流式+非流式 / responses / messages)都有路由。
  const anthropicToggle = await ui.waitTestId("settings-anthropic-enabled", { signal });
  if (!(await anthropicToggle.getProperty("checked"))) await anthropicToggle.click();
  await ui.fillTestId("settings-anthropic-base-url", `${fixtureOrigin}`, { signal });
  const openaiToggle = await ui.waitTestId("settings-openai-enabled", { signal });
  if (!(await openaiToggle.getProperty("checked"))) await openaiToggle.click();
  await ui.fillTestId("settings-openai-base-url", `${fixtureOrigin}/v1`, { signal });
  const wire = await ui.waitTestId("settings-openai-wire", { signal });
  await ui.selectOption(wire, (o) => o.value === "both");
  await ui.fillTestId(`settings-model-id-0`, MODEL_ID, { signal });
  await ui.clickTestId("settings-detail-save", { signal });
  // 「新增即生效」投影:只读桥接返回 activeModelId = <provider_id>:live-a。
  await ui.waitFor(async () => {
    const active = await readOnly.activeModelId().catch(() => null);
    return active?.endsWith(`:${MODEL_ID}`) ? active : null;
  }, { signal, timeout: 15_000 });
}

// 网关绑定(真实 UI):Agents 面板 → 目标 agent 卡片 → 网关卡 → 选模型 →
// 打开网关开关。Task 6H 起按 agent 参数化(kimi-code / codex 共用同一
// 条真实路径),agent 自己的 testid 后缀是 agent id。
export async function bindAgent(ctx, agentId) {
  const { signal } = ctx;
  // 模型库编辑后仍在设置页；经可见的「Agent 接入」导航进入，不点隐藏的工作区侧栏。
  await openSettingsTab("agents", { signal });
  await ui.waitTestId(`agent-card-${agentId}`, { signal });
  await ui.clickTestId(`agent-card-${agentId}`, { signal });
  // 网关卡先重拉模型库(providers===null 时是 loading 态);加载失败有
  // 专属 testid,先于超时判出。
  await ui.waitFor(async () => {
    if (await ui.visible(ui.byTestId(`agent-gateway-loadfailed-${agentId}`))) {
      throw new Error(`wait_for_timeout:agent-gateway-loadfailed-${agentId}`);
    }
    return (await ui.visible(ui.byTestId(`agent-gateway-model-select-${agentId}`))) ? true : null;
  }, { signal, timeout: 60_000 });
  const select = ui.byTestId(`agent-gateway-model-select-${agentId}`);
  await ui.selectOption(select, (o) => o.value.endsWith(`:${MODEL_ID}`));
  await ui.clickTestId(`agent-gateway-toggle-${agentId}`, { signal });
  // bind 后可能弹「现在启用网关?」确认:网关已随 boot 运行,弹则确认。
  await new Promise((r) => setTimeout(r, 500));
  const confirmBtn = ui.byTestId("confirm-dialog-ok");
  if (await ui.visible(confirmBtn)) await confirmBtn.click();
  // 绑定收敛:网关目录出现 kaya/<slug> 别名行且凭据就绪(只读 wrapper),
  // **并且库里的绑定已是 via_gateway** —— 只有目录行不够(目录行来自库
  // 里的模型,与「这个 agent 是否已接入」无关;绑定没落库时 Agent 的
  // 配置文件里没有模型,状态栏也就没有模型段)。
  await ui.waitFor(async () => {
    const gw = await readOnly.gatewayStatus().catch(() => null);
    return gw?.catalog?.some((row) => row.alias?.startsWith("kaya/") && row.credential_ready === true);
  }, { signal, timeout: 60_000 });
  await ui.waitFor(async () => {
    const overview = await readOnly.modelLibraryOverview().catch(() => null);
    return overview?.bindings?.[agentId]?.via_gateway === true ? true : null;
  }, { signal, timeout: 60_000 });
  const gw = await readOnly.gatewayStatus();
  if (ctx.setGatewayPort) await ctx.setGatewayPort(gw.port);
}

// kimi-code 的绑定入口(既有调用方不变)。
export async function bindKimiCode(ctx) {
  return bindAgent(ctx, "kimi-code");
}

// PTY 证据:**新建**一个 tab 并等它的 sessionId 落地(= 真实 PTY 经隔离
// 沙箱闸建起来了)。
export async function openFreshPty(ctx) {
  const { signal } = ctx;
  // 用 Settings 自带关闭按钮(不依赖嵌入式 WebDriver 的特殊按键)。
  await ui.closeSettings();
  await ui.waitFor(async () =>
    (await ui.browser.$$('[data-testid^="settings-tab-"]')).length === 0 ? true : null,
  { signal, timeout: 10_000 });
  const before = await activePaneId();
  const tabsBefore = (await ui.byTestIdAll("terminal-panel")).length;
  await ui.clickTestId("tab-strip-new", { signal, timeout: 30_000 });
  const paneId = await ui.waitFor(async () => {
    const id = await activePaneId();
    return id && id !== before ? id : null;
  }, { signal, timeout: 30_000 });
  await ui.waitFor(async () =>
    (await ui.byTestIdAll("terminal-panel")).length > tabsBefore ? true : null,
  { signal, timeout: 30_000 });
  // PTY 真建起来的证据 = pane 的 sessionId 已落地。「没有重连条」只是
  // 间接证据:失败横幅要等渲染才出现,PTY 被拒时它可能还没画出来 ——
  // 2026-11-10 桌面验收真实失败(沙箱探针拒绝建 PTY)就是这样被误报成
  // pty_created=true 的。这里以 sessionId 落地为准,不 ready 即失败。
  await ui.waitForStep(async () => {
    const ready = await readOnly.paneSessionReady(paneId).catch(() => false);
    return ready === true ? true : null;
  }, { signal, timeout: ctx.sessionTimeoutMs ?? 60_000, code: "pane-session" }).catch(() => {
    throw new Error("wait_for_timeout:pane_session");
  });
  return !(await ui.visible(ui.byTestId("terminal-reconnect")));
}

export async function gateway(ctx) {
  const { signal } = ctx;
  await addFixtureProvider(ctx);
  await bindKimiCode(ctx);
  const ptyOk = await openFreshPty(ctx);
  const gw = await readOnly.gatewayStatus();
  const library = await readOnly.modelLibraryList().catch(() => []);
  const provider = library.find((p) =>
    (p.models ?? []).some((m) => m.id === MODEL_ID) &&
    typeof p.chat?.base_url === "string" && p.chat.base_url.includes("127.0.0.1:"),
  );
  const endpoints = provider
    ? [provider.chat, provider.anthropic, provider.openai].filter(
        (e) => e && typeof e.base_url === "string" && e.base_url.length > 0)
    : [];
  return {
    ready: gw.running === true && ptyOk === true,
    gateway_port: typeof gw.port === "number" ? gw.port : null,
    alias_bound: gw.catalog?.some((row) => row.alias?.startsWith("kaya/") && row.credential_ready === true) === true,
    config_shape_ok: endpoints.length > 0 && typeof provider?.chat?.base_url === "string" && provider.chat.base_url.startsWith("http://127.0.0.1:"),
    provider_loopback_only: endpoints.length > 0 && endpoints.every((e) => e.base_url.startsWith("http://127.0.0.1:")),
    pty_created: ptyOk === true,
    model_id: MODEL_ID,
  };
}
