// Task 4 集成(设计 §6):proxy onScope → 页面 recordVerifyAction 的转发器。
//
// trace proxy 的每个 traced 动作先调 onScope({run_id, scenario_id,
// revision, action_seq});本模块把该 scope 经**裸上游** W3C
// /session/:id/execute/async 转发给页面全局 window.__recordVerifyAction
// (测试/live/scenarios/verify-scope.mjs,只随验收 Vite 实例注入)——
// 绝不递归穿过 proxy(否则 scope 登记自身会被追踪成新动作)。
//
// 时序:POST /session 时页面 session 尚不存在 → 该 scope 延后保存;
// supervisor 从 MCP connect_app 拿到 sessionId 后调 attachSession()
// 立即补登;此后每个动作先登记 scope 再执行。普通登记失败只拒绝该动作;
// 补登失败使 forwarder 进入 failed 态,后续动作也拒绝。
//
// 硬边界:scope 只含固定四键元数据;script 模板不含 proxy token、端口、
// runHome 等任何配置;自由文本没有入口。
const HEX12 = /^[0-9a-f]{12}$/;
const SCENARIO_ID_RE = /^[A-Za-z0-9_-]{1,64}$/;

export const SCOPE_PAGE_GLOBAL = "__recordVerifyAction";
const EXECUTE_TIMEOUT_MS = 15_000;
const PAGE_ERRORS = new Set([
  "invalid_scope", "scope_module_missing", "scope_module_threw",
  "scope_registration_failed", "scope_action_log_failed",
]);
const SCOPE_FAILURES = new Set([
  ...PAGE_ERRORS,
  "scope_header_timeout", "scope_response_timeout", "scope_unreachable",
  "scope_response_read_failed", "scope_webdriver_script_timeout", "scope_webdriver_http_error",
  "scope_page_rejected", "scope_forwarder_failed", "scope_unknown_failure",
]);

export function isScopeFailureCode(code) {
  return SCOPE_FAILURES.has(code);
}

function scopeForwardError(code) {
  return Object.assign(new Error(`verify_scope_forward_failed: ${code}`), { scopeFailure: code });
}

/** 严格四键形状校验;合法返回原对象,非法返回 null(与 Rust parse_scope 同口径)。 */
export function validateScope(scope) {
  if (typeof scope !== "object" || scope === null || Array.isArray(scope)) return null;
  const keys = Object.keys(scope);
  if (keys.some((k) => !["run_id", "scenario_id", "revision", "action_seq"].includes(k))) return null;
  if (typeof scope.run_id !== "string" || !HEX12.test(scope.run_id)) return null;
  if (typeof scope.scenario_id !== "string" || !SCENARIO_ID_RE.test(scope.scenario_id)) return null;
  if (!Number.isInteger(scope.revision) || scope.revision < 0) return null;
  if (scope.action_seq !== undefined && scope.action_seq !== null && (!Number.isInteger(scope.action_seq) || scope.action_seq < 1)) return null;
  return scope;
}

/** 固定 script 模板:scope 经 JSON.stringify 内嵌,无其它动态内容。 */
function buildScopeScript(scope) {
  return [
    "const done = arguments[arguments.length - 1];",
    `const scope = ${JSON.stringify(scope)};`,
    `const fn = window.${SCOPE_PAGE_GLOBAL};`,
    'if (typeof fn !== "function") { done({ ok: false, error: "scope_module_missing" }); }',
    'else { Promise.resolve(fn(scope)).then((r) => done(r)).catch(() => done({ ok: false, error: "scope_module_threw" })); }',
  ].join("\n");
}

/** 裸上游 execute/async(不经 proxy):转发一个 scope,等待页面回执。 */
export async function rawExecuteAsync({ upstreamPort, sessionId, scope, timeoutMs = EXECUTE_TIMEOUT_MS, fetchImpl = fetch }) {
  if (!Number.isInteger(upstreamPort) || upstreamPort < 1 || upstreamPort > 65535) throw new TypeError("invalid upstream port");
  if (typeof sessionId !== "string" || !/^[A-Za-z0-9-]+$/.test(sessionId)) throw new TypeError("invalid session id");
  const valid = validateScope(scope);
  if (!valid) throw new Error("verify_scope_rejected: invalid scope shape");
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  let res, body;
  try {
    res = await fetchImpl(`http://127.0.0.1:${upstreamPort}/session/${sessionId}/execute/async`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ script: buildScopeScript(valid), args: [] }),
      redirect: "manual",
      signal: controller.signal,
    });
    body = await res.json();
  } catch {
    if (controller.signal.aborted) {
      throw scopeForwardError(res ? "scope_response_timeout" : "scope_header_timeout");
    }
    throw scopeForwardError(res ? "scope_response_read_failed" : "scope_unreachable");
  } finally {
    clearTimeout(timer);
  }
  const value = body?.value;
  if (!res.ok) {
    throw scopeForwardError(value?.error === "script timeout"
      ? "scope_webdriver_script_timeout" : "scope_webdriver_http_error");
  }
  if (value?.ok !== true) {
    throw scopeForwardError(PAGE_ERRORS.has(value?.error) ? value.error : "scope_page_rejected");
  }
  return true;
}

/**
 * 创建 scope 转发器(每个 run 一个,与 trace proxy 的 onScope 生命周期一致)。
 * @param {{runId: string}} opts run_id(与 isolated manifest 逐字相等)
 */
export function createScopeForwarder({ runId }) {
  if (typeof runId !== "string" || !HEX12.test(runId)) throw new TypeError("invalid runId");
  let upstreamPort = null;
  let sessionId = null;
  let pending = []; // session id 返回前的标准初始化 scope(有界 FIFO)
  let failed = false;

  const forward = async (scope) => rawExecuteAsync({ upstreamPort, sessionId, scope });

  const onScope = async (scope) => {
    const valid = validateScope(scope);
    if (!valid) throw new Error("verify_scope_rejected: invalid scope shape");
    if (valid.run_id !== runId) throw new Error("verify_scope_rejected: foreign run_id");
    if (failed) throw scopeForwardError("scope_forwarder_failed");
    if (sessionId === null) {
      const previous = pending.at(-1);
      if (pending.length >= 64 || (valid.action_seq != null && previous?.action_seq != null && valid.action_seq <= previous.action_seq)) {
        throw new Error("verify_scope_rejected: out_of_order before session attach");
      }
      pending.push(valid);
      return true;
    }
    await forward(valid);
    return true;
  };

  const attachSession = async ({ upstreamPort: port, sessionId: sid }) => {
    if (!Number.isInteger(port) || port < 1 || port > 65535) throw new TypeError("invalid upstream port");
    if (typeof sid !== "string" || sid.length === 0) throw new TypeError("invalid session id");
    upstreamPort = port;
    sessionId = sid;
    const queued = pending;
    pending = [];
    const deadline = Date.now() + EXECUTE_TIMEOUT_MS;
    try {
      for (;;) {
        try {
          for (const scope of queued) await forward(scope);
          return true;
        } catch (error) {
          if (error?.scopeFailure !== "scope_module_missing" || Date.now() >= deadline) throw error;
          await new Promise((resolve) => setTimeout(resolve, 100));
        }
      }
    } catch (error) {
      failed = true;
      throw error;
    }
  };

  const detachSession = () => {
    if (pending.length > 0) throw new Error("verify_scope_rejected: detach_with_unflushed_scope");
    sessionId = null;
    upstreamPort = null;
    return true;
  };

  return {
    onScope,
    attachSession,
    detachSession,
    state: () => ({ attached: sessionId !== null, failed, pending: pending.length > 0 }),
  };
}
