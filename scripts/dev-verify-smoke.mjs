// Task 4 集成:webdriver-smoke 固定场景 —— 真实桌面最小闭环。
// 全程经 MCP stdio(automation + evidence 两个 server)驱动:
//   connect_app → (session URL 必须属于本桌面 origin) → scope 建立 →
//   inspect_ui → click settings-btn → wait models nav 可见 → close_app →
//   镜像后端日志 → get_trace 与 read_backend_log 的 action_seq 集合对齐。
// 任一步失败即停(不再发动作);判定结果只含固定布尔/计数,不含正文、
// selector 自由文本、token 或 MCP 原始返回。
const SETTINGS_BTN = '[data-testid="settings-btn"]';
const MODELS_NAV = '[data-testid="settings-tab-models"],[data-testid="settings-nav-models"]';

function notProven(checks, failed) {
  return { result: "not_proven", failed, checks };
}

export async function runWebdriverSmoke({
  runId,
  expectedOrigin,
  proxy,
  upstreamPort,
  forwarder,
  automation,
  evidence,
  mirror,
  fetchImpl = fetch,
} = {}) {
  const checks = {
    connected: false, url_owned: false, scope_attached: false,
    actions_ok: false, action_seq_match: false, no_token_leak: true,
    action_seq_count: 0,
  };
  const leakScan = [];
  const scan = (value) => { leakScan.push(JSON.stringify(value?.structuredContent ?? value)); };

  // 1) connect_app:proxy 建 session,登记延后 scope。
  const connected = await automation.call("connect_app", {});
  scan(connected);
  if (connected?.isError) return notProven(checks, "connect_app");
  const sessionId = connected?.structuredContent?.data?.sessionId;
  if (typeof sessionId !== "string" || sessionId.length === 0) return notProven(checks, "connect_app");
  checks.connected = true;

  // 2) 会话归属:页面 URL 必须是本桌面 origin,不是同机其它应用。
  try {
    const res = await fetchImpl(`${proxy.origin}/session/${sessionId}/url`, {
      headers: { "x-kaya-verify-token": proxy.token },
    });
    const body = await res.json();
    const pageUrl = typeof body?.value === "string" ? body.value : body?.value?.url;
    if (!res.ok || typeof pageUrl !== "string" || !pageUrl.startsWith(expectedOrigin)) {
      return notProven(checks, "url_owned");
    }
    checks.url_owned = true;
  } catch {
    return notProven(checks, "url_owned");
  }

  // 3) scope 建立:补登 create_session 的延后 scope;失败即停(后续动作
  //    零转发由 forwarder failed 态保证)。
  try {
    await forwarder.attachSession({ upstreamPort, sessionId });
    checks.scope_attached = true;
  } catch {
    return notProven(checks, "scope_attached");
  }

  // 4) 真实 UI 动作(每步失败即停,不重试)。
  const steps = [
    ["wait_for_element", { selector: SETTINGS_BTN, state: "visible", timeout: 30000 }],
    ["inspect_ui", { limit: 20, maxTextLength: 80 }],
    ["click_element", { selector: SETTINGS_BTN }],
    ["wait_for_element", { selector: MODELS_NAV, state: "visible", timeout: 15000 }],
    ["close_app", {}],
  ];
  for (const [name, args] of steps) {
    const out = await automation.call(name, args);
    scan(out);
    if (out?.isError) return notProven(checks, name);
  }
  checks.actions_ok = true;

  // 5) 证据:镜像后端日志,trace 与后端 verify_action 的 action_seq 集合对齐。
  try {
    if (typeof mirror === "function") await mirror();
    const [trace, backend] = await Promise.all([
      evidence.call("get_trace", { run_id: runId, limit: 200 }),
      evidence.call("read_backend_log", { run_id: runId, limit: 200 }),
    ]);
    scan(trace); scan(backend);
    if (trace?.isError || backend?.isError) return notProven(checks, "evidence");
    const traceSeqs = (trace.structuredContent?.entries ?? []).map((e) => e.action_seq);
    const backendSeqs = (backend.structuredContent?.entries ?? [])
      .filter((e) => e.tag === "verify_action" && Number.isInteger(e.verify?.action_seq))
      .map((e) => e.verify.action_seq);
    const uniq = (xs) => [...new Set(xs)].sort((a, b) => a - b);
    const match = traceSeqs.length > 0 &&
      JSON.stringify(uniq(traceSeqs)) === JSON.stringify(uniq(backendSeqs));
    checks.action_seq_count = uniq(traceSeqs).length;
    checks.action_seq_match = match;
    if (!match) return notProven(checks, "action_seq_match");
  } catch {
    return notProven(checks, "evidence");
  }

  // 6) token 零透出:所有 MCP/代理返回里不得出现 proxy token。
  if (leakScan.some((text) => text.includes(proxy.token))) {
    checks.no_token_leak = false;
    return notProven(checks, "token_leak");
  }

  return { result: "proven", checks };
}
