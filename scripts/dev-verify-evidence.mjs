// Task 3(设计 §5.5 / §6.2):evidence 只读查询。
//
// 固定操作闭集 list_runs / get_trace / read_backend_log /
// get_scenario_evidence / get_report;run id、scenario id、cursor、limit 严格
// 校验(limit 默认 50、最多 200)。路径只允许明确 reportRoot / runRoot 下的
// 本 run 文档与 app_log JSONL:逐段 lstat 拒绝 symlink、realpath 前缀校验拒绝
// 目录穿越与其它 checkout,不存在任意路径入口。输出只含固定元数据(trace 经
// 键白名单投影、backend log 只回 ts/tag/level + 严格形状的 verify scope),
// 绝不透出 token、secret、terminal 正文、env 值或截图二进制。
//
// 分页 cursor 单调不后退;坏行/非法形状标 degraded 不补造;缺失文件如实报
// verify_evidence_not_found;单页输出 ≤1MiB(maxOutputBytes 可注入更小值做
// 预算测试)。
import { lstatSync, readFileSync, readdirSync, realpathSync } from "node:fs";
import { join, resolve, sep } from "node:path";
import { assertEvidenceSchema } from "./dev-verify-report.mjs";
import { isScopeFailureCode } from "./dev-verify-scope.mjs";

const RUN_ID_RE = /^[a-z0-9]{12}$/;
const SCENARIO_ID_RE = /^[a-z0-9][a-z0-9_-]{0,63}$/;
const OPERATIONS = new Set([
  "list_runs",
  "get_trace",
  "read_backend_log",
  "get_scenario_evidence",
  "get_report",
]);
const TRACE_KEYS = new Set([
  "action_seq", "run_id", "scenario_id", "revision", "route",
  "started_ms", "duration_ms", "outcome", "w3c_error", "scope_error", "bytes_in", "bytes_out", "testid",
]);
const OUTCOMES = new Set(["ok", "error", "unknown"]);

const DEFAULT_LIMIT = 50;
const MAX_LIMIT = 200;
const MAX_OUTPUT_BYTES = 1024 * 1024;
const MAX_FILE_BYTES = 32 * 1024 * 1024;
const LIST_RUNS_MAX = 100;

function fail(code, msg) {
  const e = new Error(`${code}: ${msg}`);
  e.code = code;
  return e;
}

/**
 * 在 root 下逐段解析 parts:已存在的中间段不得为 symlink;目标 realpath
 * 必须仍在 root realpath 之内(拒绝目录穿越与其它 checkout)。
 * @returns {{path: string, missing: boolean}}
 */
function safeResolve(root, parts) {
  const rootReal = realpathSync(resolve(root)); // 根不存在时由调用方判 not_found
  let cur = resolve(root);
  for (const part of parts) {
    cur = join(cur, part);
    let st = null;
    try { st = lstatSync(cur); } catch { st = null; }
    if (st?.isSymbolicLink()) throw fail("verify_evidence_rejected", "symlink not allowed");
  }
  let real;
  try { real = realpathSync(cur); } catch { return { path: cur, missing: true }; }
  if (real !== rootReal && !real.startsWith(rootReal + sep)) {
    throw fail("verify_evidence_rejected", "path escapes evidence root");
  }
  if (lstatSync(real).isDirectory()) throw fail("verify_evidence_rejected", "not a file");
  return { path: real, missing: false };
}

function readBoundedLines(path) {
  const st = lstatSync(path);
  if (!st.isFile() || st.size > MAX_FILE_BYTES) throw fail("verify_evidence_rejected", "file over budget");
  return readFileSync(path, "utf8").split("\n");
}

/** trace 行严格投影:只保留白名单键与合法类型;未知键/坏形状标 degraded。 */
function projectTraceLine(line, lineNo) {
  let obj;
  try { obj = JSON.parse(line); } catch {
    return { entry: { line: lineNo, degraded: true }, degraded: true };
  }
  const degraded = { entry: { line: lineNo, degraded: true }, degraded: true };
  if (typeof obj !== "object" || obj === null || Array.isArray(obj)) return degraded;
  if (!Number.isInteger(obj.action_seq) || obj.action_seq < 1) return degraded;
  if (typeof obj.route !== "string" || obj.route.length > 64) return degraded;
  if (!OUTCOMES.has(obj.outcome)) return degraded;
  const entry = { action_seq: obj.action_seq, route: obj.route, outcome: obj.outcome };
  let dirty = Object.keys(obj).some((k) => !TRACE_KEYS.has(k));
  if (typeof obj.run_id === "string" && RUN_ID_RE.test(obj.run_id)) entry.run_id = obj.run_id;
  else if (obj.run_id !== undefined) dirty = true;
  if (typeof obj.scenario_id === "string" && SCENARIO_ID_RE.test(obj.scenario_id)) entry.scenario_id = obj.scenario_id;
  else if (obj.scenario_id !== undefined) dirty = true;
  if (Number.isInteger(obj.revision) && obj.revision >= 0) entry.revision = obj.revision;
  else if (obj.revision !== undefined) dirty = true;
  if (Number.isFinite(obj.started_ms)) entry.started_ms = obj.started_ms;
  if (Number.isFinite(obj.duration_ms) && obj.duration_ms >= 0) entry.duration_ms = obj.duration_ms;
  if (typeof obj.w3c_error === "string" && obj.w3c_error.length <= 128) entry.w3c_error = obj.w3c_error;
  else if (obj.w3c_error !== undefined) dirty = true;
  if (obj.scope_error !== undefined) {
    if (obj.outcome === "error" && obj.w3c_error === "verify_trace_rejected" && isScopeFailureCode(obj.scope_error)) {
      entry.scope_error = obj.scope_error;
    } else dirty = true;
  }
  if (Number.isInteger(obj.bytes_in) && obj.bytes_in >= 0) entry.bytes_in = obj.bytes_in;
  if (Number.isInteger(obj.bytes_out) && obj.bytes_out >= 0) entry.bytes_out = obj.bytes_out;
  if (typeof obj.testid === "string" && SCENARIO_ID_RE.test(obj.testid)) entry.testid = obj.testid;
  else if (obj.testid !== undefined) dirty = true;
  return { entry, degraded: dirty };
}

/** app_log payload.verify 严格形状校验;不合法整块丢弃(不透出、不报错)。 */
function projectVerify(v) {
  if (typeof v !== "object" || v === null || Array.isArray(v)) return null;
  if (Object.keys(v).some((k) => !["run_id", "scenario_id", "revision", "action_seq"].includes(k))) return null;
  if (typeof v.run_id !== "string" || !RUN_ID_RE.test(v.run_id)) return null;
  if (typeof v.scenario_id !== "string" || !SCENARIO_ID_RE.test(v.scenario_id)) return null;
  if (!Number.isInteger(v.revision) || v.revision < 0) return null;
  if (v.action_seq !== undefined && v.action_seq !== null && (!Number.isInteger(v.action_seq) || v.action_seq < 1)) return null;
  const out = { run_id: v.run_id, scenario_id: v.scenario_id, revision: v.revision };
  if (v.action_seq !== undefined) out.action_seq = v.action_seq;
  return out;
}

const RUNTIME_TARGET_VALUES = new Set([
  "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "auto",
  "manual", "accept edits", "ask when needed", "never ask", "read only", "plan", "build",
]);

function projectRuntimeOutcome(payload) {
  if (payload?.event !== "runtime_apply_field") return null;
  const allowedKeys = new Set(["event", "tab_id", "agent_id", "field", "target", "result", "error", "verify"]);
  if (Object.keys(payload).some((key) => !allowedKeys.has(key))) return { degraded: true };
  if (!["model", "thinking", "permission"].includes(payload.field)) return { degraded: true };
  if (!["applied", "failed"].includes(payload.result)) return { degraded: true };
  if (!["kimi-code", "codex", "claude-code", "opencode"].includes(payload.agent_id)) return { degraded: true };
  if (typeof payload.tab_id !== "string" || !/^[A-Za-z0-9-]{1,128}$/.test(payload.tab_id)) return { degraded: true };
  const targetValid = payload.field === "model"
    ? typeof payload.target === "string" && /^kaya\/[A-Za-z0-9][A-Za-z0-9._@-]{0,127}$/.test(payload.target)
    : RUNTIME_TARGET_VALUES.has(payload.target);
  if (!targetValid) return { degraded: true };
  if (payload.error !== undefined && (typeof payload.error !== "string" || !/^agent_runtime_[a-z_]+$/.test(payload.error))) {
    return { degraded: true };
  }
  const out = {
    event: payload.event,
    pane_id: payload.tab_id,
    field: payload.field,
    target: payload.target,
    result: payload.result,
  };
  if (payload.error) out.error = payload.error;
  return { values: out, degraded: false };
}

// app_log 只投影固定元数据、verify 范围及少数闭集诊断，不回传自由 payload。
function projectLogLine(line, lineNo) {
  let obj;
  try { obj = JSON.parse(line); } catch {
    return { entry: { line: lineNo, degraded: true }, degraded: true };
  }
  if (typeof obj !== "object" || obj === null || Array.isArray(obj)) {
    return { entry: { line: lineNo, degraded: true }, degraded: true };
  }
  const tsValid =
    (typeof obj.ts === "string" && /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}/.test(obj.ts) && !Number.isNaN(Date.parse(obj.ts))) ||
    (typeof obj.ts === "number" && Number.isFinite(obj.ts));
  if (!tsValid || typeof obj.tag !== "string" || obj.tag.length > 64 || typeof obj.level !== "string" || obj.level.length > 16) {
    return { entry: { line: lineNo, degraded: true }, degraded: true };
  }
  const entry = { ts: obj.ts, tag: obj.tag, level: obj.level };
  const verify = projectVerify(obj.payload?.verify);
  if (verify) entry.verify = verify;
  if (obj.tag === "agent_launch") {
    const { phase, agent_id, pane_id, attempt_id } = obj.payload ?? {};
    const id = (value) => typeof value === "string" && /^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(value);
    const valid = ["queued", "sending", "sent", "observed", "exited", "unconfirmed", "not_sent"].includes(phase) &&
      ["kimi-code", "codex", "claude-code", "opencode"].includes(agent_id) && id(attempt_id) && id(pane_id) &&
      Object.keys(obj.payload).every((key) => ["phase", "agent_id", "pane_id", "attempt_id", "verify"].includes(key));
    if (valid) entry.launch = { phase, agent_id, pane_id, attempt_id };
    return { entry, degraded: !valid };
  }
  if (obj.tag === "agent_runtime_config" && obj.payload?.event === "runtime_apply_field") {
    const outcome = projectRuntimeOutcome(obj.payload);
    Object.assign(entry, outcome.values);
    return { entry, degraded: outcome.degraded };
  }
  if (obj.tag === "agent_runtime" && ["runtime_driver_gate", "runtime_write_gate"].includes(obj.payload?.event)) {
    const valid = Object.keys(obj.payload).every((key) => ["event", "reason", "verify"].includes(key)) &&
      typeof obj.payload.reason === "string" && /^[a-z][a-z0-9_]{0,127}$/.test(obj.payload.reason);
    if (valid) {
      entry.event = obj.payload.event;
      entry.reason = obj.payload.reason;
    }
    return { entry, degraded: !valid };
  }
  if (obj.tag === "agent_runtime" && obj.payload?.event === "runtime_open_sequence") {
    const valid = Object.keys(obj.payload).every((key) => key === "event" || key === "verify");
    if (valid) entry.event = "runtime_open_sequence";
    return { entry, degraded: !valid };
  }
  return { entry, degraded: false };
}

/**
 * 行级 scenario 过滤的显式谓词(read_backend_log 的 scenario_id 参数)。
 *
 * 只放行两类行(reviewer Minor-1 fix round 1,行为经测试钉死):
 * (a) **合法字符串且等于当前场景**的 runtime 行 —— runtime 行 = 投影
 *     自带 event 键(runtime_open_sequence / runtime_apply_field);
 * (b) **无 scope / 非法 scope** 的 runtime 行(null / 数字 / 非法字符串
 *     / verify 整体非法)—— 它们必须落入客户端 unscoped/rejected 诊断
 *     通道,绝不在过滤层静默吞(projectVerify 对非法 verify 块整体置空:
 *     verify 缺失 = 无 scope 或非法 scope,两种都放行给客户端按 scope
 *     形状判定)。
 *
 * 其余(非本场景的 runtime 行、非 runtime 行)不回 —— 不再占 limit /
 * cursor 预算。无 scenarioId(过滤未启用)→ 全放行(既有口径)。
 */
export function scenarioFilterKeep(entry, scenarioId) {
  if (scenarioId === null) return true;
  if (!entry || entry.event === undefined) return false; // 非 runtime 行:不回
  // verify 缺失(= 无 scope,或投影已把非法 verify 块整体置空)→ 诊断通道。
  if (entry.verify === undefined || entry.verify === null) return true;
  // 过滤层自身再认一道 scope 形状(projectVerify 正常已把关;这里是显式
  // 兜底,绝不依赖投影副作用):非字符串(null / 数字)或非法字符串的
  // scenario_id → 非法 scope,放行给客户端 unscoped/rejected 通道。
  const sid = entry.verify.scenario_id;
  if (typeof sid !== "string" || !SCENARIO_ID_RE.test(sid)) return true;
  return sid === scenarioId;
}

/**
 * 行级分页:cursor = 已消费行号(0 起从文件头),只向前;坏行标 degraded;
 * 条数到 limit 或输出到 maxOut 即停,next_cursor 指向最后消费行,EOF 为 null。
 *
 * scenarioId(Task 6P,全矩阵取证预算):非 null 时只回三类行 ——
 * (a) 本场景的 runtime 行(见 scenarioFilterKeep);
 * (b) **无 scope / 非法 scope 的 runtime 行**:客户端要据其拒成
 *     unscoped 诊断,不能在过滤层静默吞掉;
 * (c) degraded 占位行(既有口径)。非本场景的 runtime 行与非 runtime 行
 *     不再占 limit/cursor 预算 —— 客户端 32 页预算由此覆盖任意长度的
 *     全矩阵 app_log。判定语义不变:计数与结局仍由客户端按 scope 复核。
 */
function pageLines({ lines, cursor, limit, project, actionSeq, scenarioId, maxOut }) {
  const entries = [];
  let degraded = false;
  let truncated = false;
  let bytes = 2; // "{}"
  let consumed = cursor;
  for (let i = cursor; i < lines.length; i++) {
    if (lines[i] === "" && i === lines.length - 1) continue; // 末尾换行
    const { entry, degraded: d } = project(lines[i], i + 1);
    if (d) degraded = true;
    const matchesActionSeq = actionSeq === null || entry.verify?.action_seq === actionSeq;
    const matchesScenario = scenarioFilterKeep(entry, scenarioId);
    // 每条(含 degraded 占位)都计输出预算,超限置 truncated 停在该行之前。
    // 预算是**字节**预算:用 `Buffer.byteLength` 精确计量 —— UTF-16
    // `String.length` 在非 ASCII 正文下只算真实字节的一半到三分之一,
    // 会让一整页显著超预算。
    const s = JSON.stringify(entry);
    const sBytes = Buffer.byteLength(s, "utf8");
    if (bytes + sBytes + 1 > maxOut) {
      truncated = true;
      break; // i 未消费:next_cursor 仍指向前一行
    }
    bytes += sBytes + 1;
    if ((matchesActionSeq && matchesScenario) || entry.degraded) entries.push(entry);
    consumed = i + 1;
    if (entries.length >= limit) break;
  }
  const eof = consumed >= lines.length || (consumed === lines.length - 1 && lines[lines.length - 1] === "");
  const next_cursor = eof && !truncated ? null : String(consumed);
  return { entries, next_cursor, ...(degraded ? { degraded: true } : {}), ...(truncated ? { truncated: true } : {}) };
}

function listRuns(reportRoot, maxOut) {
  let names;
  try {
    names = readdirSync(resolve(reportRoot));
  } catch {
    throw fail("verify_evidence_not_found", "report root not accessible");
  }
  const entries = [];
  let bytes = 2;
  let truncated = false;
  for (const name of names) {
    const m = /^([a-z0-9]{12})\.json$/.exec(name);
    if (!m) continue;
    // symlink 条目不混入列表(也不报错:枚举面只跳过可疑项)。
    if (lstatSync(join(resolve(reportRoot), name)).isSymbolicLink()) continue;
    const hit = safeResolve(reportRoot, [name]);
    if (hit.missing) continue;
    const st = lstatSync(hit.path);
    const s = JSON.stringify({ run_id: m[1], mtime_ms: Math.floor(st.mtimeMs) });
    // 与 pageLines 同一口径:字节预算按 UTF-8 计量。
    const sBytes = Buffer.byteLength(s, "utf8");
    if (bytes + sBytes + 1 > maxOut) { truncated = true; break; }
    if (entries.length >= LIST_RUNS_MAX) { truncated = true; break; }
    bytes += sBytes + 1;
    entries.push({ run_id: m[1], mtime_ms: Math.floor(st.mtimeMs) });
  }
  entries.sort((a, b) => b.mtime_ms - a.mtime_ms);
  return { entries, next_cursor: null, ...(truncated ? { truncated: true } : {}) };
}

function readJsonDocument(root, parts, kind) {
  let hit;
  try {
    hit = safeResolve(root, parts);
  } catch (e) {
    if (e?.code === "verify_evidence_rejected") throw e;
    throw fail("verify_evidence_not_found", `${kind} not found`);
  }
  if (hit.missing) throw fail("verify_evidence_not_found", `${kind} not found`);
  let parsed;
  try {
    parsed = JSON.parse(readFileSync(hit.path, "utf8"));
  } catch (e) {
    if (e?.code === "verify_evidence_rejected") throw e;
    throw fail("verify_evidence_degraded", `${kind} unreadable`);
  }
  assertEvidenceSchema(parsed);
  return { entry: parsed, next_cursor: null };
}

function readJsonl(runRoot, runId, fileName, project, { cursor, limit, actionSeq, scenarioId, maxOut }) {
  let hit;
  try {
    hit = safeResolve(runRoot, [runId, fileName]);
  } catch (e) {
    if (e?.code === "verify_evidence_rejected") throw e;
    throw fail("verify_evidence_not_found", fileName);
  }
  if (hit.missing) throw fail("verify_evidence_not_found", fileName);
  const lines = readBoundedLines(hit.path);
  return pageLines({ lines, cursor, limit, project, actionSeq, scenarioId, maxOut });
}

/**
 * 只读 evidence 查询(MCP 与测试共用同一入口)。
 */
export async function readEvidence({
  reportRoot,
  runRoot,
  runId,
  operation,
  cursor,
  limit = DEFAULT_LIMIT,
  action_seq,
  scenario_id,
  maxOutputBytes = MAX_OUTPUT_BYTES,
} = {}) {
  if (typeof reportRoot !== "string" || typeof runRoot !== "string") {
    throw fail("verify_evidence_rejected", "reportRoot/runRoot must be strings");
  }
  if (!OPERATIONS.has(operation)) throw fail("invalid_operation", String(operation));
  const maxOut = Math.min(Number.isInteger(maxOutputBytes) && maxOutputBytes > 0 ? maxOutputBytes : MAX_OUTPUT_BYTES, MAX_OUTPUT_BYTES);
  // list_runs 无 run_id 参数(spec §5.5),不强制 runId 校验。
  if (operation === "list_runs") return listRuns(reportRoot, maxOut);
  if (typeof runId !== "string" || !RUN_ID_RE.test(runId)) throw fail("invalid_run_id", String(runId));
  if (!Number.isInteger(limit) || limit < 1 || limit > MAX_LIMIT) throw fail("invalid_limit", String(limit));
  let cursorLine = 0;
  if (cursor !== undefined && cursor !== null) {
    const n = typeof cursor === "string" ? Number(cursor) : cursor;
    if (!Number.isInteger(n) || n < 0 || (typeof cursor === "string" && !/^\d+$/.test(cursor))) {
      throw fail("invalid_cursor", String(cursor));
    }
    cursorLine = n;
  }
  if (action_seq !== undefined && action_seq !== null && (!Number.isInteger(action_seq) || action_seq < 1)) {
    throw fail("invalid_action_seq", String(action_seq));
  }
  // Task 6P:scenario_id 行级过滤(read_backend_log 用;收窄不放宽 ——
  // 只回目标场景的 runtime 行 + 无 scope 诊断行 + degraded 行)。
  let scenarioFilter = null;
  if (scenario_id !== undefined && scenario_id !== null) {
    if (typeof scenario_id !== "string" || !SCENARIO_ID_RE.test(scenario_id)) {
      throw fail("invalid_scenario_id", String(scenario_id));
    }
    scenarioFilter = scenario_id;
  }

  if (operation === "get_report") return readJsonDocument(reportRoot, [`${runId}.json`], "report");
  if (operation === "get_scenario_evidence") {
    if (typeof scenario_id !== "string" || !SCENARIO_ID_RE.test(scenario_id)) {
      throw fail("invalid_scenario_id", String(scenario_id));
    }
    return readJsonDocument(runRoot, [runId, "evidence", `${scenario_id}.json`], "scenario evidence");
  }
  const fileName = operation === "get_trace" ? "trace.jsonl" : "app_log.jsonl";
  const project = operation === "get_trace" ? projectTraceLine : projectLogLine;
  return readJsonl(runRoot, runId, fileName, project, {
    cursor: cursorLine,
    limit,
    actionSeq: action_seq ?? null,
    // get_trace 的 scenario 维度在顶层 action_seq / 顶层 scenario_id
    // 投影,不走 verify scope 过滤。
    scenarioId: operation === "read_backend_log" ? scenarioFilter : null,
    maxOut,
  });
}
