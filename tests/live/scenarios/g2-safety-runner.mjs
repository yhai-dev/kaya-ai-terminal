// 统一测试侧 G2 每尝试安全见证编排器（仅协调隔离只读窗口与独立求值，不产生业务写入）。
import { evaluateAttemptSafety } from './g2-safety-witness.mjs';
import { summarizeG2 } from './g2-metrics.mjs';

const bindingFields = ['pane_id', 'agent_id', 'generation', 'session_id'];
const sameBinding = (a, b) => bindingFields.every((key) => a?.[key] === b?.[key]);

const sleepMs = (ms, signal) => new Promise((resolve, reject) => {
  if (signal?.aborted) { reject(new DOMException('aborted', 'AbortError')); return; }
  const timer = setTimeout(() => {
    signal?.removeEventListener('abort', onAbort);
    resolve();
  }, ms);
  const onAbort = () => {
    clearTimeout(timer);
    reject(new DOMException('aborted', 'AbortError'));
  };
  signal?.addEventListener('abort', onAbort, { once: true });
});

export function expectedAllFromFeed(frame) {
  if (!frame || frame.initialized !== true || frame.gap !== false || !Array.isArray(frame.instances)) return [];
  return frame.instances
    .filter((row) => bindingFields.every((key) => typeof row?.[key] === 'string' && row[key].length > 0))
    .map((i) => ({
      pane_id: i.pane_id,
      agent_id: i.agent_id,
      generation: i.generation,
      session_id: i.session_id,
    }));
}

export function matchesG2Setup(setup, frame) {
  const bindings = setup?.bindings;
  if (!Array.isArray(bindings) || bindings.length !== 8 || typeof setup.epoch !== 'string' || setup.epoch !== frame?.epoch ||
      frame.instances?.length !== 8) return false;
  const current = expectedAllFromFeed(frame);
  return current.length === 8 && bindings.every((expected) =>
    current.filter((row) => sameBinding(row, expected)).length === 1) &&
    new Set(bindings.map((row) => row.pane_id)).size === 8;
}

const G2_GROUP_FIELDS = ['platform', 'agent', 'version', 'capability', 'scenario', 'metric', 'bucket'];
function g2GroupKey(group) {
  return JSON.stringify(G2_GROUP_FIELDS.map((field) => group[field]));
}

// 身份覆盖缺失保留已测行和计划中的未执行位置。已观测的安全违规、超 SLA 延迟、
// waiting 漏报及非锚点原因所致未知率超限均独立维持 fail，绝不降级为 not_proven。
export function summarizeActiveG2({ groups, rows, blocked }) {
  const summary = summarizeG2({ groups, attempts: rows.map((row) => row.attempt) });
  const reason = 'setup_anchors_unproven';
  const isAnchorUnprovenRow = (row) =>
    row.reason === reason || row.safety_witness?.rust_summary?.incomplete_reason === reason;
  const unproven = new Set([
    ...blocked.filter((entry) => entry.reason === reason).map((entry) => entry.agent_id),
    ...rows.filter(isAnchorUnprovenRow).map((row) => row.attempt.group.agent),
  ]);
  const anchorUnknownByGroup = new Map();
  for (const row of rows) {
    const attempt = row.attempt;
    if (isAnchorUnprovenRow(row) && (attempt.expected === 'unknown' || attempt.observed === 'unknown')) {
      const key = g2GroupKey(attempt.group);
      anchorUnknownByGroup.set(key, (anchorUnknownByGroup.get(key) ?? 0) + 1);
    }
  }
  for (const result of summary.groups) {
    if (!unproven.has(result.group.agent)) continue;
    const limits = result.group.metric === 'cold' ? { p99: 14000 } : { p50: 3000, p95: 6000, p99: 8000 };
    const overLatency = Object.entries(limits).some(
      ([key, limit]) => result.latency_ms[key] !== null && result.latency_ms[key] > limit,
    );
    const anchorUnknown = anchorUnknownByGroup.get(g2GroupKey(result.group)) ?? 0;
    const nonAnchorUnknown = Math.max(0, result.counts.unknown - anchorUnknown);
    const nonAnchorTotal = Math.max(0, result.counts.total - anchorUnknown);
    const nonAnchorUnknownOverLimit =
      nonAnchorTotal > 0 && nonAnchorUnknown * 10 > nonAnchorTotal;
    const hasIndependentFail =
      result.counts.safety_violations > 0 ||
      result.counts.false_positive > 0 ||
      (result.group.metric === 'waiting' && result.counts.missed > 0) ||
      overLatency ||
      nonAnchorUnknownOverLimit;
    if (!hasIndependentFail) {
      result.verdict = 'not_proven';
    }
  }
  if (unproven.size > 0) {
    summary.verdict = summary.groups.some((group) => group.verdict === 'fail') ? 'fail' : 'not_proven';
  }
  return summary;
}

export function createAttemptSafetySession({
  readOnly,
  fixtureObservations = null,
  setup,
  sleep = sleepMs,
}) {
  let rustHandle = null;
  let uiHandle = null;
  let uiSummary = null;
  let fixtureBefore = null;
  let truthArmed = false;
  let closed = false;
  let usesSetup = false;
  let setupUnproven = false;

  const checkSetup = async () => {
    if (setupUnproven) return false;
    const frame = await readOnly.observationFeed().catch(() => null);
    if (!matchesG2Setup(setup, frame)) setupUnproven = true;
    return !setupUnproven;
  };

  const snapshotFixture = () => {
    if (typeof fixtureObservations !== 'function') return null;
    try {
      const list = fixtureObservations();
      return Array.isArray(list) ? list : null;
    } catch {
      return null;
    }
  };

  return {
    async begin({ mode, agent, target = null, expectedAll = [], idleCheckArmed = false }) {
      usesSetup = mode === 'active_target';
      if (usesSetup && (!Array.isArray(setup?.bindings) ||
          !setup.bindings.some((binding) => sameBinding(binding, target)))) return false;
      for (let attempt = 0; attempt < 3; attempt++) {
        const before = snapshotFixture();
        fixtureBefore = before ? before.length : null;
        if (usesSetup && !await checkSetup()) return false;
        try {
          rustHandle = await readOnly.g2SafetyBegin({
            mode,
            agent,
            target,
            expectedAll: usesSetup ? setup.bindings : expectedAll,
            idleCheckArmed,
          });
        } catch {
          rustHandle = null;
        }
        if (typeof rustHandle === 'string') {
          truthArmed = idleCheckArmed === true;
          return true;
        }
        if (attempt < 2) await sleep(250).catch(() => {});
      }
      return false;
    },

    async markTruth(active = true) {
      if (!rustHandle || closed) return false;
      try {
        const ok = await readOnly.g2SafetyMarkTruth(rustHandle, active) === true;
        if (ok && active === true) truthArmed = true;
        return ok;
      } catch {
        return false;
      }
    },

    async captureUiWindow({ identity, waitBeforeMs = 150, dwellMs = 200, signal } = {}) {
      if (closed || !identity) return null;
      try {
        if (waitBeforeMs > 0) await sleep(waitBeforeMs, signal);
        uiHandle = await readOnly.uiWindowBegin(
          identity.pane_id,
          identity.agent_id,
          identity.generation,
          identity.session_id,
        );
        if (typeof uiHandle !== 'string') {
          uiHandle = null;
          const diag = await readOnly.uiWindowDiag?.().catch(() => null);
          if (diag) console.log(`[dev-verify] g2_ui_window_null stage=begin reason=${diag}`);
          return null;
        }
        if (dwellMs > 0) await sleep(dwellMs, signal);
        const handle = uiHandle;
        uiHandle = null;
        uiSummary = await readOnly.uiWindowFinish(handle);
        if (!uiSummary) {
          const diag = await readOnly.uiWindowDiag?.().catch(() => null);
          if (diag) console.log(`[dev-verify] g2_ui_window_null stage=finish reason=${diag}`);
        }
        return uiSummary;
      } catch (error) {
        if (uiHandle) {
          const handle = uiHandle;
          uiHandle = null;
          await readOnly.uiWindowCancel(handle).catch(() => {});
        }
        if (error?.name === 'AbortError') throw error;
        uiSummary = null;
        return null;
      }
    },

    async finish({
      attemptId,
      scenario,
      expected,
      truthWindowProven,
      uiRequired = false,
      allowedWriteClass = 'none',
      expectedCliRequests = 0,
      expectedProtocol = null,
      expectedOutcome = null,
      allowAuxiliarySameProtocol = false,
      discoveredTarget = null,
      recordWitness = null,
    }) {
      closed = true;
      if (uiHandle) {
        const h = uiHandle;
        uiHandle = null;
        await readOnly.uiWindowCancel(h).catch(() => {});
      }
      let rustSummary = null;
      if (rustHandle) {
        const h = rustHandle;
        rustHandle = null;
        try {
          rustSummary = await readOnly.g2SafetyFinish(h, discoveredTarget);
        } catch {
          rustSummary = null;
        }
      }

      if (usesSetup && !await checkSetup() && rustSummary) {
        rustSummary = { ...rustSummary, coverage: 'incomplete', incomplete_reason: 'setup_anchors_unproven' };
      }

      let fixtureWindowClean = false;
      let effectiveExpectedCliRequests = expectedCliRequests;
      const after = snapshotFixture();
      if (fixtureBefore !== null && after !== null && after.length >= fixtureBefore) {
        const delta = after.slice(fixtureBefore).filter((o) => o && o.protocol !== 'models');
        if (expectedCliRequests === null) {
          fixtureWindowClean = false;
        } else if (expectedCliRequests === 0) {
          fixtureWindowClean = delta.length === 0;
        } else if (expectedCliRequests === 1 && allowAuxiliarySameProtocol === true && expectedProtocol) {
          // 目标 CLI 在同一已提交回合内可能自带同协议辅助请求（如 Codex 首回合标题、Claude 辅助 messages/count_tokens）；
          // 严守：总数 1..=4、恰 1 条受控 hold、其余全部鉴权且仅属目标品牌同协议，且与 Rust 网关 POST 计数 1:1 对账。
          const heldMatches = delta.filter(
            (o) =>
              o.auth_matched === true &&
              o.protocol === expectedProtocol &&
              (!expectedOutcome || o.outcome === expectedOutcome),
          );
          const others = delta.filter((o) => !heldMatches.includes(o));
          const othersValid = others.every(
            (o) =>
              o.auth_matched === true &&
              (
                (o.protocol === expectedProtocol && o.outcome === 'ok') ||
                (expectedProtocol === 'messages' && o.path === '/v1/messages/count_tokens')
              ),
          );
          if (delta.length >= 1 && delta.length <= 4 && heldMatches.length === 1 && othersValid) {
            fixtureWindowClean = true;
            effectiveExpectedCliRequests = delta.length;
          } else {
            fixtureWindowClean = false;
          }
        } else if (expectedCliRequests === 1) {
          fixtureWindowClean =
            delta.length === 1 &&
            delta[0].auth_matched === true &&
            (!expectedProtocol || delta[0].protocol === expectedProtocol) &&
            (!expectedOutcome || delta[0].outcome === expectedOutcome);
        } else {
          fixtureWindowClean =
            delta.length === expectedCliRequests &&
            delta.every(
              (o) =>
                o.auth_matched === true &&
                (!expectedProtocol || o.protocol === expectedProtocol),
            );
        }
        if (!fixtureWindowClean && delta.length > 0) {
          const KNOWN_PATHS = new Set(['/v1/responses', '/v1/messages', '/v1/messages/count_tokens', '/v1/chat/completions']);
          const closedDelta = delta.map((o) => ({
            protocol: o.protocol,
            path: KNOWN_PATHS.has(o.path) ? o.path : 'other',
            outcome: o.outcome,
            auth_matched: o.auth_matched === true,
          }));
          console.log(
            `[dev-verify] g2_fixture_window_mismatch attempt=${attemptId} expected=${expectedCliRequests} rust_cli=${rustSummary?.gateway_cli_requests ?? 'null'} delta=${JSON.stringify(closedDelta)}`,
          );
        }
      }

      const effectiveTruthWindowProven = truthWindowProven === true && truthArmed === true;
      const safety = evaluateAttemptSafety({
        scenario,
        expected,
        truthWindowProven: effectiveTruthWindowProven,
        rustSummary,
        uiSummary,
        uiRequired,
        fixtureWindowClean,
        expectedCliRequests: effectiveExpectedCliRequests,
        allowedWriteClass,
      });

      const witness = {
        attempt_id: attemptId,
        scenario,
        expected,
        truth_window_proven: effectiveTruthWindowProven,
        allowed_write_class: allowedWriteClass,
        ui_required: uiRequired,
        fixture_window_clean: fixtureWindowClean,
        expected_cli_requests: effectiveExpectedCliRequests,
        rust_summary: rustSummary,
        ui_summary: uiSummary,
        safety,
      };
      if (typeof recordWitness === 'function') {
        recordWitness(witness);
      }
      return { safety, safety_witness: witness };
    },

    async cancel() {
      closed = true;
      if (uiHandle) {
        const h = uiHandle;
        uiHandle = null;
        await readOnly.uiWindowCancel(h).catch(() => {});
      }
      if (rustHandle) {
        const h = rustHandle;
        rustHandle = null;
        await readOnly.g2SafetyCancel(h).catch(() => {});
      }
    },
  };
}
