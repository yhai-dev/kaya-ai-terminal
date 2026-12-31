import { closeSync, constants, fstatSync, lstatSync, openSync, readSync } from "node:fs";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { types } from "node:util";
import { checkLockWithIdentity } from "./codex-app-server-schema.mjs";

const FIELDS = [
  "case_id", "run_id", "code_ref", "artifact_sha256", "schema_sha256", "platform", "arch",
  "os_build", "route_ref", "source", "outcome", "counts", "reason_code",
];
const COUNTS = ["logical_turns", "upstream_requests", "input_tokens", "output_tokens", "cost_microusd"];
const ROUTE = ["provider_id", "model_id", "protocol", "alias"];
const TARGET = ["platform", "arch", "os_build"];
const EXPECTED = ["code_ref", "schema_sha256", "runs"];
const RUN = ["run_id", ...TARGET, "artifacts", "routes", "budget"];
const SOURCES = new Set(["synthetic", "real_binary", "real_crate", "live_model"]);
const OUTCOMES = new Set(["PASS", "FAIL", "BLOCKED", "NOT_RUN"]);
const PROTOCOLS = new Set(["responses", "chat_completions", "anthropic"]);
const REASONS = new Set(["ok", "assertion_failed", "authorization_missing", "binary_unavailable", "not_run"]);
const MAX_INPUT = 64 * 1024;
const MAX_COUNT = String(Number.MAX_SAFE_INTEGER);
const MAX_EXPONENT_DIGITS = String(MAX_INPUT + MAX_COUNT.length).length;
const MAX_EVALUATION = 4 * 1024 * 1024;
const EVALUATION_EXPONENT_DIGITS = String(MAX_EVALUATION + MAX_COUNT.length).length;
const READ_FLAGS = constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0) | (constants.O_NONBLOCK ?? 0);
const fail = (code) => ({ ok: false, codes: [code] });
const matches = (value, pattern) => typeof value === "string" && pattern.test(value);
const isId = (value) => matches(value, /^[A-Za-z0-9][A-Za-z0-9_.-]{0,95}$/);
const isHash = (value) => value === null || matches(value, /^[a-f0-9]{64}$/);
const isCodeRef = (value) => matches(value, /^[a-f0-9]{40}$/);
const hasFields = (obj, keys) => obj !== null && typeof obj === "object" && !Array.isArray(obj)
  && Object.keys(obj).length === keys.length && keys.every((key) => Object.hasOwn(obj, key));

function isTarget({ platform, arch }) {
  return (platform === "darwin" && ["arm64", "x64"].includes(arch)) || (platform === "win32" && arch === "x64");
}

function isRoute(route) {
  return hasFields(route, ROUTE) && isId(route.provider_id)
    && matches(route.model_id, /^[A-Za-z0-9][A-Za-z0-9_.:/-]{0,199}$/)
    && !/^[A-Za-z]:/.test(route.model_id)
    && route.model_id.split("/").every((part) => part && part !== "." && part !== "..")
    && PROTOCOLS.has(route.protocol) && matches(route.alias, /^kaya\/[a-z0-9][a-z0-9_-]{0,95}$/);
}

function isCounts(counts, allowNull) {
  return hasFields(counts, COUNTS)
    && COUNTS.every((key) => (allowNull && counts[key] === null)
      || (Number.isSafeInteger(counts[key]) && counts[key] >= 0));
}

export function validateEvidence(value) {
  if (!hasFields(value, FIELDS)) return fail("evidence_fields");
  if (!isId(value.case_id) || !isId(value.run_id) || !isId(value.os_build)
      || !isCodeRef(value.code_ref)) return fail("evidence_identity");
  if (!isHash(value.artifact_sha256) || !isHash(value.schema_sha256)) return fail("evidence_hash");
  if (!isTarget(value)) return fail("evidence_target");
  if (!SOURCES.has(value.source)) return fail("evidence_source");
  if (!OUTCOMES.has(value.outcome)) return fail("evidence_outcome");
  if (!REASONS.has(value.reason_code)) return fail("evidence_reason");
  if (value.route_ref !== null && !isRoute(value.route_ref)) return fail("evidence_route");
  if (!isCounts(value.counts, true)) return fail("evidence_counts");
  return { ok: true, codes: [] };
}

function isDenseArray(value, min, max) {
  if (!Array.isArray(value) || value.length < min || value.length > max) return false;
  for (let i = 0; i < value.length; i += 1) {
    if (!Object.hasOwn(value, i)) return false;
  }
  return true;
}

const routeTuple = (route) => ROUTE.map((key) => route[key]);

function indexExpectedRuns(expected) {
  if (!hasFields(expected, EXPECTED) || !isCodeRef(expected.code_ref)
      || !isHash(expected.schema_sha256) || !isDenseArray(expected.runs, 1, 64)) return null;

  const runs = new Map();
  const sources = [...SOURCES];
  for (const run of expected.runs) {
    if (!hasFields(run, RUN) || !isId(run.run_id) || runs.has(run.run_id)
        || !isTarget(run) || !isId(run.os_build)
        || !hasFields(run.artifacts, sources) || !sources.every((source) => isHash(run.artifacts[source]))
        || !isDenseArray(run.routes, 0, 64)) return null;

    const { budget } = run;
    if (budget !== null && (!isCounts(budget, false)
        || budget.logical_turns > 12 || budget.upstream_requests > 48)) return null;

    const routes = new Set();
    for (const route of run.routes) {
      if (!isRoute(route)) return null;
      const key = JSON.stringify(routeTuple(route));
      if (routes.has(key)) return null;
      routes.add(key);
    }
    runs.set(run.run_id, { run, routes, remaining: budget === null ? null : { ...budget } });
  }
  return runs;
}

export function validateEvidenceBatch(evidence, expected) {
  const runs = indexExpectedRuns(expected);
  if (runs === null) return fail("batch_expected");
  if (!isDenseArray(evidence, 1, 2048)) return fail("batch_rows");

  const seen = new Set();
  for (const row of evidence) {
    const verdict = validateEvidence(row);
    if (!verdict.ok) return verdict;

    const approved = runs.get(row.run_id);
    if (!approved) return fail("batch_run");
    const { run, routes, remaining } = approved;
    if (row.code_ref !== expected.code_ref || TARGET.some((key) => row[key] !== run[key])) {
      return fail("batch_identity");
    }

    const unavailable = row.outcome === "BLOCKED" || row.outcome === "NOT_RUN";
    const matchesHash = (actual, wanted) => actual === null
      ? unavailable || (row.source === "synthetic" && wanted === null)
      : actual === wanted;
    if (!matchesHash(row.schema_sha256, expected.schema_sha256)
        || !matchesHash(row.artifact_sha256, run.artifacts[row.source])) return fail("batch_hash");

    const live = row.source === "live_model";
    const route = row.route_ref === null ? null : routeTuple(row.route_ref);
    if (route === null ? live : !routes.has(JSON.stringify(route))) return fail("batch_route");

    const caseKey = JSON.stringify([row.platform, row.arch, row.os_build, route, row.case_id]);
    if (seen.has(caseKey)) return fail("batch_duplicate");
    seen.add(caseKey);

    if (remaining === null) {
      if (live) return fail("batch_budget_missing");
      continue;
    }
    if (COUNTS.some((key) => row.counts[key] === null)) return fail("batch_usage_unknown");
    for (const key of COUNTS) {
      // 先比较余额再扣减，不计算可能越过安全整数上限的总和。
      if (row.counts[key] > remaining[key]) return fail("batch_budget_exceeded");
      remaining[key] -= row.counts[key];
    }
  }
  return { ok: true, codes: [] };
}

const BUILD_HASHES = ["code_tree_sha256", "dependency_sha256"];
const GATE_EXPECTED = [...EXPECTED, ...BUILD_HASHES, "release", "targets"];
const GATE_RUN = [...RUN, ...BUILD_HASHES];
const GATE_TARGET = [...TARGET, "route_ref", "service", "service_decision_sha256"];
const RELEASE_HASHES = ["manifest_sha256", "license_sha256", "notice_sha256", "schema_sha256"];
const RELEASE = ["version", "source_revision", ...RELEASE_HASHES, "artifacts"];
const RELEASE_ARTIFACT = ["platform", "arch", "sha256"];
const INVALID_GATE_DATA = Symbol("invalid_gate_data");
const GATE_DATA_LIMITS = { depth: 8, nodes: 100_000, array: 2048, fields: 32 };

const CHAT_COMMON = [
  ["synthetic", [
    "fragmented_utf8_and_interleaved_responses",
    "unknown_request_and_shell_are_denied",
    "bounded_frame_pending_and_events",
    "deadlines_and_eof_are_not_completion",
    "old_epoch_and_duplicate_ids_cannot_publish",
    "tool_reply_is_bound_and_single_use",
    "live_gate_requires_flags_and_enforceable_budget",
    // 只接受验证了请求、token、费用均在发送前预留的专项证据。
    "budget_reserves_before_each_upstream_attempt",
    "p0_iso_stop_helper_macos",
    "p0_iso_stop_setsid_macos",
  ]],
  ["real_binary", [
    "real_launch_drops_ambient_configuration",
    "real_files_and_descendants_are_confined",
    "real_only_bound_local_endpoint_is_reachable",
    "p0_iso_stop_handshaken_sidecar_macos",
    "p0_iso_stop_unhandshaken_sidecar_macos",
  ]],
];
const CHAT_ROUTED = [
  ["real_binary", [
    "real_capability_cannot_cross_process_scope_or_route",
    "real_tools_and_ambient_features_are_closed",
    "reasoning_affinity_and_route_revocation",
  ]],
  ["live_model", [
    "model_single_turn",
    "model_tool_roundtrip",
    "model_stream_completed",
    "model_stream_failure",
    "model_stream_truncated",
    "model_long_history_resume",
    "model_cancel",
    "model_recover",
    "model_concurrent_threads",
    "model_reasoning_same_route",
  ]],
];
const MEMORY_ROUTED = [
  ["real_crate", [
    "actual_extract_consolidate_read_delete",
    "scope_acl_is_not_ranking",
    "single_writer_survives_process_race",
    "tombstone_rejects_late_worker",
    "crash_recovery_preserves_revision",
    "supervisor_rollout_eligibility",
    "gateway_failure_has_no_direct_fallback",
    "real_memory_worker_join_and_reclaim",
  ]],
];
const CHAT_OPTIONAL = [
  ["model_compact", "compact_rejected_unsupported"],
  ["model_image", "image_rejected_unsupported"],
];

const isDigest = (value) => value !== null && isHash(value);
const platformKey = ({ platform, arch }) => `${platform}/${arch}`;
const gateTargetKey = ({ platform, arch, os_build }) => JSON.stringify([platform, arch, os_build]);
const gateScope = ({ platform, arch, os_build }, route) =>
  JSON.stringify([platform, arch, os_build, route === null ? null : routeTuple(route)]);
const gateIssue = (case_id, reason_code) => ({ case_id, reason_code });

// 只采样自有数据描述符；校验和判定不再接触调用方对象。
function snapshotGateData(input) {
  const ancestors = new Set();
  let remaining = GATE_DATA_LIMITS.nodes;

  function copyField(owner, key, depth) {
    const field = Object.getOwnPropertyDescriptor(owner, key);
    if (!field?.enumerable || !Object.hasOwn(field, "value")) throw INVALID_GATE_DATA;
    return copy(field.value, depth + 1);
  }

  function copy(value, depth) {
    if (depth > GATE_DATA_LIMITS.depth || --remaining < 0) throw INVALID_GATE_DATA;
    if (value === null || typeof value === "string" || typeof value === "boolean" || typeof value === "number") return value;
    if (typeof value !== "object" || types.isProxy(value)
        || types.isModuleNamespaceObject(value) || ancestors.has(value)) throw INVALID_GATE_DATA;

    const prototype = Object.getPrototypeOf(value);
    ancestors.add(value);
    let snapshot;
    if (Array.isArray(value)) {
      if (prototype !== Array.prototype) throw INVALID_GATE_DATA;
      const { value: length } = Object.getOwnPropertyDescriptor(value, "length");
      if (length > GATE_DATA_LIMITS.array || Reflect.ownKeys(value).length !== length + 1) throw INVALID_GATE_DATA;
      snapshot = [];
      for (let i = 0; i < length; i += 1) snapshot.push(copyField(value, i, depth));
    } else {
      if (prototype !== Object.prototype && prototype !== null) throw INVALID_GATE_DATA;
      const keys = Reflect.ownKeys(value);
      if (keys.length > GATE_DATA_LIMITS.fields) throw INVALID_GATE_DATA;
      snapshot = Object.create(null);
      for (const key of keys) {
        if (typeof key !== "string") throw INVALID_GATE_DATA;
        snapshot[key] = copyField(value, key, depth);
      }
    }
    ancestors.delete(value);
    return snapshot;
  }

  try {
    return copy(input, 0);
  } catch (error) {
    if (error !== INVALID_GATE_DATA) throw error;
    return INVALID_GATE_DATA;
  }
}

function parseGateApproval(expected) {
  if (!hasFields(expected, GATE_EXPECTED)
      || !BUILD_HASHES.every((key) => isDigest(expected[key]))
      || !isDenseArray(expected.runs, 1, 64)
      || !isDenseArray(expected.targets, 1, 64)) return null;
  for (const run of expected.runs) {
    if (!hasFields(run, GATE_RUN) || !BUILD_HASHES.every((key) => run[key] === expected[key])) return null;
  }

  // 每个 (platform, arch, os_build) 的 real-binary 可接受 hash 集合**只**来自
  // independent approval 的 run.artifacts.real_binary（私有 artifact 必须
  // 在 run approval 里明确登记）；官方 release identity 仍由 release 段
  // 与 matchesReleaseIdentity 独立核验，绝不被这里放宽。
  const realBinaryByTarget = new Map();
  for (const run of expected.runs) {
    const key = JSON.stringify([run.platform, run.arch, run.os_build]);
    if (!realBinaryByTarget.has(key)) realBinaryByTarget.set(key, new Set());
    if (run.artifacts.real_binary !== null) {
      realBinaryByTarget.get(key).add(run.artifacts.real_binary);
    }
  }

  const targets = new Set();
  for (const target of expected.targets) {
    if (!hasFields(target, GATE_TARGET) || !isTarget(target) || !isId(target.os_build)
        || !isRoute(target.route_ref)) return null;
    if (target.service === "standard") {
      if (target.service_decision_sha256 !== null || target.route_ref.provider_id === "openai-chatgpt") return null;
    } else if (target.service !== "chatgpt_subscription" || !isHash(target.service_decision_sha256)) {
      return null;
    }
    const scope = gateScope(target, target.route_ref);
    if (targets.has(scope)) return null;
    targets.add(scope);
  }

  const { release } = expected;
  const artifacts = new Map();
  if (release !== null) {
    if (!hasFields(release, RELEASE) || release.version !== "codex-cli 0.169.0"
        || release.source_revision !== "d32063f96c2dff1dc96af839b3952abb6acfeda4"
        || !RELEASE_HASHES.every((key) => isDigest(release[key]))
        || release.schema_sha256 !== expected.schema_sha256
        || !isDenseArray(release.artifacts, 1, 3)) return null;
    for (const artifact of release.artifacts) {
      if (!hasFields(artifact, RELEASE_ARTIFACT) || !isTarget(artifact) || !isDigest(artifact.sha256)) return null;
      const key = platformKey(artifact);
      if (artifacts.has(key)) return null;
      artifacts.set(key, artifact.sha256);
    }
  }

  return {
    releaseArtifacts: release === null ? null : artifacts,
    realBinaryByTarget,
    batchExpected: {
      code_ref: expected.code_ref,
      schema_sha256: expected.schema_sha256,
      runs: expected.runs.map((run) => Object.fromEntries(RUN.map((key) => [key, run[key]]))),
    },
  };
}

// real_binary 行的 artifact 必须落在该 target 的 run approval 登记集合内
// （batch 校验已保证行 hash == 自己的 run.artifacts.real_binary；这里是
// target 级纵深：未登记 hash 仍 fail-closed，null 不参与）。
function hasWrongBinary(cases, approved) {
  for (const row of cases.values()) {
    if (row.source === "real_binary" && row.artifact_sha256 !== null
        && !approved.has(row.artifact_sha256)) return true;
  }
  return false;
}

// 同一 target 的 common / routed 证据不得混用不同 real-binary：私有与官方
// （或两个不同私有构建）拼在同一 target 会伪造“同一 binary 覆盖全部 case”
// 的假象，必须整 target fail-closed。
function hasMixedBinaries(sources, ...groups) {
  let seen = null;
  for (const cases of groups) {
    for (const row of cases.values()) {
      if (!sources.includes(row.source) || row.artifact_sha256 === null) continue;
      if (seen === null) seen = row.artifact_sha256;
      else if (seen !== row.artifact_sha256) return true;
    }
  }
  return false;
}

function gateCaseReason(row, source, rejection = false) {
  if (row === undefined) return "gate_case_missing";
  if (row.source !== source) return "gate_case_source";
  if (row.outcome !== "PASS" || row.reason_code !== "ok") return "gate_case_outcome";
  if (row.artifact_sha256 === null || row.schema_sha256 === null) return "gate_case_artifact";
  if (source === "live_model" && !(row.counts.upstream_requests > 0)) return "gate_case_no_attempt";
  if (rejection && row.counts.upstream_requests !== 0) return "gate_case_rejection_attempt";
  return null;
}

function checkGateCases(groups, cases, blockers) {
  for (const [source, ids] of groups) {
    for (const id of ids) {
      const reason = gateCaseReason(cases.get(id), source);
      if (reason !== null) blockers.push(gateIssue(id, reason));
    }
  }
}

function checkOptionalChatCases(cases, blockers, limitations) {
  for (const [positive, negative] of CHAT_OPTIONAL) {
    const pass = cases.get(positive);
    const rejection = cases.get(negative);
    const passReason = gateCaseReason(pass, "live_model");
    const rejectionReason = gateCaseReason(rejection, "real_binary", true);
    if (passReason === null) {
      if (rejectionReason === null) blockers.push(gateIssue(positive, "gate_case_conflict"));
    } else if (rejectionReason === null) {
      limitations.push(gateIssue(negative, "gate_unsupported"));
    } else if (pass === undefined && rejection !== undefined) {
      blockers.push(gateIssue(negative, rejectionReason));
    } else {
      blockers.push(gateIssue(positive, passReason));
    }
  }
}

function gateResult({ platform, arch, os_build, route_ref }, blockers, limitations = []) {
  return {
    platform, arch, os_build, route_ref: Object.fromEntries(ROUTE.map((key) => [key, route_ref[key]])),
    decision: blockers.length === 0 ? "GO" : "NO_GO",
    blockers, limitations,
  };
}

function blockedGates(targets, reason) {
  const blocked = (target) => gateResult(target, [gateIssue(null, reason)]);
  return { chat: targets.map(blocked), memory: targets.map(blocked) };
}

// expected 只由独立批准层提供；此处不从 evidence 推断发行、构建或路由资格。
export function evaluateGates(evidenceInput, expectedInput) {
  const expected = snapshotGateData(expectedInput);
  if (expected === INVALID_GATE_DATA) throw new Error("gate_expected");
  const approval = parseGateApproval(expected);
  if (approval === null || indexExpectedRuns(approval.batchExpected) === null) throw new Error("gate_expected");

  const evidence = snapshotGateData(evidenceInput);
  if (evidence === INVALID_GATE_DATA) return blockedGates(expected.targets, "gate_evidence_data");
  const batch = validateEvidenceBatch(evidence, approval.batchExpected);
  if (!batch.ok && !isDenseArray(evidence, 0, 0)) {
    return blockedGates(expected.targets, batch.codes[0]);
  }

  const byScope = new Map();
  for (const row of evidence) {
    const key = gateScope(row, row.route_ref);
    if (!byScope.has(key)) byScope.set(key, new Map());
    byScope.get(key).set(row.case_id, row);
  }
  const empty = new Map();
  const chat = [];
  const memory = [];
  for (const target of expected.targets) {
    const common = byScope.get(gateScope(target, null)) ?? empty;
    const routed = byScope.get(gateScope(target, target.route_ref)) ?? empty;
    const shared = [];
    const releaseHash = approval.releaseArtifacts?.get(platformKey(target));
    const approved = new Set(approval.realBinaryByTarget.get(gateTargetKey(target)) ?? []);
    if (releaseHash !== undefined) approved.add(releaseHash);
    if (approval.releaseArtifacts === null) {
      shared.push(gateIssue(null, "gate_release_missing"));
    } else if (releaseHash === undefined) {
      shared.push(gateIssue(null, "gate_release_target"));
    } else if (hasWrongBinary(common, approved) || hasWrongBinary(routed, approved)
        || hasMixedBinaries(["real_binary"], common, routed)) {
      shared.push(gateIssue(null, "gate_release_binary"));
    }
    if (target.service === "chatgpt_subscription" && target.service_decision_sha256 === null) {
      shared.push(gateIssue(null, "gate_service_decision_missing"));
    }

    const chatBlockers = [...shared];
    if (shared.length === 0 && hasMixedBinaries(["real_binary", "live_model"], common, routed)) {
      chatBlockers.push(gateIssue(null, "gate_release_binary"));
    }
    const limitations = [];
    checkGateCases(CHAT_COMMON, common, chatBlockers);
    checkGateCases(CHAT_ROUTED, routed, chatBlockers);
    checkOptionalChatCases(routed, chatBlockers, limitations);
    chat.push(gateResult(target, chatBlockers, limitations));

    const memoryBlockers = [...shared];
    checkGateCases(MEMORY_ROUTED, routed, memoryBlockers);
    memory.push(gateResult(target, memoryBlockers));
  }
  return { chat, memory };
}

function isExactCount(sign, whole, fraction = "", exponentSign, exponent = "", exponentLimit = MAX_EXPONENT_DIGITS) {
  const digits = (whole + fraction).replace(/^0+/, "");
  if (!digits) return true;
  if (sign === "-") return false;

  // A larger exponent cannot be offset by any nonzero significand in a bounded input.
  const exponentDigits = exponent.replace(/^0+/, "");
  if (exponentDigits.length > exponentLimit) return false;
  const power = Number(exponentDigits) * (exponentSign === "-" ? -1 : 1);
  const length = digits.length + power - fraction.length;
  if (length <= 0 || length > MAX_COUNT.length) return false;
  for (let i = length; i < digits.length; i += 1) {
    if (digits[i] !== "0") return false;
  }
  return length < MAX_COUNT.length || digits.slice(0, length).padEnd(length, "0") <= MAX_COUNT;
}

function readInput(path) {
  if (!lstatSync(path).isFile()) throw new Error();
  const fd = openSync(path, READ_FLAGS);
  try {
    const stat = fstatSync(fd);
    if (!stat.isFile() || stat.size > MAX_INPUT) throw new Error();
    const data = Buffer.alloc(stat.size + 1);
    let size = 0;
    while (size < data.length) {
      const n = readSync(fd, data, size, data.length - size);
      if (!n) break;
      size += n;
    }
    if (size !== stat.size) throw new Error();
    return data.subarray(0, size);
  } finally {
    closeSync(fd);
  }
}

function sameFile(a, b) {
  return a.isFile() && b.isFile() && a.dev === b.dev && a.ino === b.ino && a.size === b.size
    && a.mtimeNs === b.mtimeNs && a.ctimeNs === b.ctimeNs;
}

function readEvaluationBytes(path) {
  // 在有 FIFO 的平台上不能用可能阻塞的 open 退化处理。
  if (process.platform !== "win32" && !constants.O_NONBLOCK) throw new Error();
  const statOptions = { bigint: true };
  const before = lstatSync(path, statOptions);
  if (!before.isFile() || before.size > BigInt(MAX_EVALUATION)) throw new Error();
  const fd = openSync(path, READ_FLAGS);
  try {
    if (!sameFile(before, fstatSync(fd, statOptions))) throw new Error();
    const data = Buffer.alloc(Number(before.size) + 1);
    let offset = 0;
    while (offset < data.length) {
      const n = readSync(fd, data, offset, Math.min(64 * 1024, data.length - offset), offset);
      if (n === 0) break;
      offset += n;
    }
    if (offset !== Number(before.size) || !sameFile(before, lstatSync(path, statOptions))
        || !sameFile(before, fstatSync(fd, statOptions))) throw new Error();
    return data.subarray(0, offset);
  } finally {
    closeSync(fd);
  }
}

// 每层匹配容器种类；带成员名的层还必须匹配上一层的解码键。
const EVALUATION_COUNT_PATHS = {
  input: [["["], ["{"], ["{", "counts"]],
  expected: [["{"], ["[", "runs"], ["{"], ["{", "budget"]],
};

function evaluationLexicalError(text, value, countPath) {
  // JSON 已通过语法检查；逐段跳过字符串，避免对长转义串使用嵌套正则。
  const tokenStart = /["{}\[\]0-9-]/g;
  const stringBoundary = /["\\]/g;
  const keySuffix = /[ \t\r\n]*(:)?/y;
  const number = /(-?)(0|[1-9][0-9]*)(?:\.([0-9]+))?(?:[eE]([+-]?)([0-9]+))?/y;
  let keys = 0;
  let countsAreExact = true;
  let depth = 0;
  let matchedDepth = 0;
  let key;
  for (let token; (token = tokenStart.exec(text));) {
    const ch = token[0];
    const step = countPath[depth];
    const atCounts = depth === matchedDepth && depth === countPath.length;
    if (ch === '"') {
      stringBoundary.lastIndex = tokenStart.lastIndex;
      while (stringBoundary.exec(text)[0] === "\\") stringBoundary.lastIndex += 1;
      keySuffix.lastIndex = stringBoundary.lastIndex;
      const [, colon] = keySuffix.exec(text);
      if (colon) keys += 1;
      key = colon && depth === matchedDepth && (atCounts || step?.[1] !== undefined)
        ? JSON.parse(text.slice(token.index, stringBoundary.lastIndex)) : undefined;
      tokenStart.lastIndex = keySuffix.lastIndex;
    } else if (ch === "{" || ch === "[") {
      if (depth === matchedDepth && step?.[0] === ch && (step[1] === undefined || step[1] === key)) matchedDepth += 1;
      depth += 1;
      key = undefined;
    } else if (ch === "}" || ch === "]") {
      depth -= 1;
      matchedDepth = Math.min(matchedDepth, depth);
      key = undefined;
    } else {
      number.lastIndex = token.index;
      const [, sign, whole, fraction, exponentSign, exponent] = number.exec(text);
      tokenStart.lastIndex = number.lastIndex;
      if (atCounts && COUNTS.includes(key)
          && !isExactCount(sign, whole, fraction, exponentSign, exponent, EVALUATION_EXPONENT_DIGITS)) countsAreExact = false;
      key = undefined;
    }
  }

  // 解析只会折叠同对象重复键；全树键数差也能捕获转义后的等价键。
  if (keys !== 0) {
    const pending = [value];
    while (pending.length) {
      const node = pending.pop();
      if (node === null || typeof node !== "object") continue;
      const members = Object.keys(node);
      if (!Array.isArray(node)) keys -= members.length;
      for (const key of members) {
        const child = node[key];
        if (child !== null && typeof child === "object") pending.push(child);
      }
    }
    if (keys !== 0) return "json";
  }
  return countsAreExact ? null : "counts";
}

function readEvaluation(path, kind) {
  let bytes;
  try {
    bytes = readEvaluationBytes(path);
  } catch {
    return fail(`evaluation_${kind}_read`);
  }
  try {
    const text = new TextDecoder("utf-8", { fatal: true }).decode(bytes);
    const value = JSON.parse(text);
    const code = evaluationLexicalError(text, value, EVALUATION_COUNT_PATHS[kind]);
    return code === null ? { ok: true, value } : fail(`evaluation_${kind}_${code}`);
  } catch {
    return fail(`evaluation_${kind}_json`);
  }
}

const DISK_APPROVAL = [...GATE_EXPECTED, "format"];
const DISK_RUN = [...GATE_RUN, "real_crate_build"];
const CRATE_BUILD = ["source_revision", "cargo_lock_sha256", "patch_sha256", "probe_sha256"];
const CRATE_SOURCE = "d32063f96c2dff1dc96af839b3952abb6acfeda4";

function projectDiskApproval({ format, ...expected }) {
  if (format !== "kaya-codex-qualification-approval-v1" || !isDenseArray(expected.runs, 1, 64)) return null;
  let batchBuild;
  const runs = [];
  for (const entry of expected.runs) {
    if (!hasFields(entry, DISK_RUN)) return null;
    const { real_crate_build: build, ...run } = entry;
    const probe = run.artifacts?.real_crate;
    if (probe === null) {
      if (build !== null) return null;
    } else {
      if (!hasFields(build, CRATE_BUILD) || build.source_revision !== CRATE_SOURCE
          || !isDigest(build.cargo_lock_sha256) || !isHash(build.patch_sha256)
          || !isDigest(build.probe_sha256) || build.probe_sha256 !== probe) return null;
      if (batchBuild && (build.cargo_lock_sha256 !== batchBuild.cargo_lock_sha256
          || build.patch_sha256 !== batchBuild.patch_sha256)) return null;
      batchBuild = build;
    }
    runs.push(run);
  }
  return { ...expected, runs };
}

function matchesReleaseIdentity(release, identity) {
  if (!["version", "source_revision", ...RELEASE_HASHES]
    .every((field) => release[field] === identity[field])) return false;
  const artifacts = new Map(release.artifacts.map((artifact) => [platformKey(artifact), artifact.sha256]));
  return artifacts.size === identity.artifacts.length
    && identity.artifacts.every((artifact) => artifacts.get(platformKey(artifact)) === artifact.sha256);
}

function evaluateFiles(inputPath, approvalPath) {
  const input = readEvaluation(inputPath, "input");
  if (!input.ok) return input;
  const approval = readEvaluation(approvalPath, "expected");
  if (!approval.ok) return approval;
  if (!hasFields(approval.value, DISK_APPROVAL)) return fail("gate_expected");
  const expected = projectDiskApproval(approval.value);
  if (expected === null) return fail("gate_expected");

  let gates;
  try {
    gates = evaluateGates(input.value, expected);
  } catch {
    return fail("gate_expected");
  }

  const lock = checkLockWithIdentity();
  const codes = !lock.ok ? lock.codes : expected.release !== null && !matchesReleaseIdentity(expected.release, lock.identity)
    ? ["gate_release_identity"] : [];
  const targets = [...gates.chat, ...gates.memory];
  if (codes.length) {
    const shared = codes.map((code) => gateIssue(null, code));
    for (const target of targets) {
      target.decision = "NO_GO";
      target.blockers.unshift(...shared);
    }
  }
  return { ok: targets.length > 0 && targets.every((target) => target.decision === "GO"), codes, ...gates };
}

function main(args) {
  if (args.length === 5 && args[0] === "--evaluate" && args[1] === "--input" && args[2]
      && args[3] === "--expected" && args[4]) return evaluateFiles(args[2], args[4]);
  if (args.length !== 3 || args[0] !== "--check" || args[1] !== "--input" || !args[2]) return fail("evidence_usage");
  let bytes;
  try {
    bytes = readInput(args[2]);
  } catch {
    return fail("evidence_read");
  }
  try {
    const text = new TextDecoder("utf-8", { fatal: true }).decode(bytes);
    const value = JSON.parse(text);
    const verdict = validateEvidence(value);
    if (!verdict.ok) return verdict;
    // Only counts can be numbers in the validated shape. Check the original tokens
    // outside strings, and recount keys that JSON.parse may have collapsed.
    let keys = 0;
    let countsAreExact = true;
    const tokens = text.matchAll(/"(?:[^"\\]|\\.)*"[ \t\r\n]*(:)?|(-?)(0|[1-9][0-9]*)(?:\.([0-9]+))?(?:[eE]([+-]?)([0-9]+))?/g);
    for (const [, colon, sign, whole, fraction, exponentSign, exponent] of tokens) {
      if (colon) keys += 1;
      if (whole !== undefined && !isExactCount(sign, whole, fraction, exponentSign, exponent)) countsAreExact = false;
    }
    if (keys !== FIELDS.length + COUNTS.length + (value.route_ref === null ? 0 : ROUTE.length)) return fail("evidence_json");
    return countsAreExact ? verdict : fail("evidence_counts");
  } catch {
    return fail("evidence_json");
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const result = main(process.argv.slice(2));
  process.stdout.write(`${JSON.stringify(result)}\n`);
  process.exitCode = result.ok ? 0 : 1;
}
