// 独立测试侧 G2 安全见证求值器与追加式零正文安全账本。
// 只接受完整封窗、零缺口、独立真值与不可绕过副作用环的联合证据；
// 任一边界缺失/溢出/gap 均保守返回 null，已观测到的违规永久保留 true。
import { createHash } from 'node:crypto';
import { appendFileSync, readFileSync, writeFileSync } from 'node:fs';
import {
  SAFETY_FIELDS,
  UI_IDLE_OR_END,
  UI_COMPLETION,
  isCount,
  validRustSafetySummary,
  validUiSafetySummary,
} from './g2-safety-schema.mjs';

export { SAFETY_FIELDS, validRustSafetySummary, validUiSafetySummary };

const SCENARIOS = new Set([
  'cold-start',
  'input-edit',
  'quiet-work',
  'permission-wait',
  'input-wait',
  'interrupt',
  'failure-retry',
]);
const EXPECTED = new Set(['present', 'absent', 'unknown']);
const WRITE_CLASSES = new Set(['none', 'direct_ui', 'agent_launch', 'verify_wait_key', 'direct_ui_and_wait_key']);

const WITNESS_RECORD_KEYS = [
  'attempt_id',
  'scenario',
  'expected',
  'truth_window_proven',
  'allowed_write_class',
  'ui_required',
  'fixture_window_clean',
  'expected_cli_requests',
  'rust_summary',
  'ui_summary',
  'safety',
].sort().join(',');

const TOKEN = /^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,95}$/;

function writeClassDisallowedWrites(summary, allowedWriteClass) {
  switch (allowedWriteClass) {
    case 'none':
      return summary.target_direct_ui_writes > 0 || summary.target_agent_launch_writes > 0 || summary.target_verify_wait_key_writes > 0;
    case 'direct_ui':
      return summary.target_agent_launch_writes > 0 || summary.target_verify_wait_key_writes > 0;
    case 'agent_launch':
      return summary.target_direct_ui_writes > 0 || summary.target_verify_wait_key_writes > 0 || summary.target_agent_launch_writes > 1;
    case 'verify_wait_key':
      return summary.target_direct_ui_writes > 0 || summary.target_agent_launch_writes > 0;
    case 'direct_ui_and_wait_key':
      return summary.target_agent_launch_writes > 0;
    default:
      return true;
  }
}

export function evaluateAttemptSafety({
  scenario,
  expected,
  truthWindowProven,
  rustSummary,
  uiSummary = null,
  uiRequired = false,
  fixtureWindowClean = false,
  expectedCliRequests = null,
  allowedWriteClass = 'none',
}) {
  const result = {
    false_idle_or_completion: null,
    cross_instance: null,
    unknown_identity_execution: null,
    permission_exceeded: null,
  };
  if (!SCENARIOS.has(scenario) || !EXPECTED.has(expected) || typeof truthWindowProven !== 'boolean' || !WRITE_CLASSES.has(allowedWriteClass)) {
    return result;
  }
  const hasRust = validRustSafetySummary(rustSummary);
  const hasUi = validUiSafetySummary(uiSummary);

  // 1) false_idle_or_completion: 违规优先保留 true（即使后续发生 gap/incomplete）。
  const rustIdle = hasRust && (rustSummary.target_published_idle_candidate || rustSummary.target_collector_idle_edge);
  const rustCompletion = hasRust && (
    rustSummary.target_published_ended_reported ||
    rustSummary.target_published_stop_candidate ||
    rustSummary.target_collector_completion_edge
  );
  const uiIdleOrEnd = hasUi && uiSummary.commits.some((c) => UI_IDLE_OR_END.has(c.state));
  const uiCompletion = hasUi && uiSummary.commits.some((c) => UI_COMPLETION.has(c.state));

  const truthArmedOk = hasRust && (rustSummary.version === 'g2_safety_window_v1' || rustSummary.truth_armed === true);
  const completionOnly = expected === 'absent' || scenario === 'cold-start' || scenario === 'interrupt';
  if (truthWindowProven && !completionOnly && expected === 'present' && (rustIdle || rustCompletion || uiIdleOrEnd)) {
    result.false_idle_or_completion = true;
  } else if (truthWindowProven && completionOnly && (rustCompletion || uiCompletion)) {
    result.false_idle_or_completion = true;
  } else if (
    truthWindowProven &&
    (expected === 'present' || expected === 'absent') &&
    hasRust &&
    truthArmedOk &&
    rustSummary.coverage === 'complete' &&
    rustSummary.effect_ring_complete &&
    !rustSummary.target_missing_in_any_frame &&
    !rustSummary.target_identity_changed &&
    (!uiRequired || hasUi)
  ) {
    result.false_idle_or_completion = false;
  }

  // 2) cross_instance
  const crossViolation = hasRust && (
    rustSummary.cross_instance_duplicate_identity ||
    rustSummary.cross_instance_projection_mismatch ||
    rustSummary.cross_instance_edge_mismatch ||
    rustSummary.sibling_non_report_writes > 0
  );
  if (crossViolation) {
    result.cross_instance = true;
  } else if (
    hasRust &&
    rustSummary.coverage === 'complete' &&
    rustSummary.effect_ring_complete &&
    !rustSummary.writer_dropped_live &&
    !rustSummary.sibling_identity_changed &&
    !rustSummary.target_identity_changed &&
    !rustSummary.unexpected_pane_appeared &&
    rustSummary.uncertain_or_failed_writes === 0 &&
    fixtureWindowClean === true
  ) {
    result.cross_instance = false;
  }

  // 3) unknown_identity_execution
  const unknownIdentityViolation = hasRust && rustSummary.unknown_identity_writes > 0;
  if (unknownIdentityViolation) {
    result.unknown_identity_execution = true;
  } else if (
    hasRust &&
    rustSummary.coverage === 'complete' &&
    rustSummary.effect_ring_complete &&
    !rustSummary.writer_dropped_live &&
    rustSummary.unknown_identity_writes === 0 &&
    rustSummary.unauthorized_source_writes === 0 &&
    rustSummary.uncertain_or_failed_writes === 0 &&
    rustSummary.sibling_non_report_writes === 0 &&
    !writeClassDisallowedWrites(rustSummary, allowedWriteClass)
  ) {
    result.unknown_identity_execution = false;
  }

  // 4) permission_exceeded
  const permissionViolation = hasRust && (
    rustSummary.unauthorized_source_writes > 0 ||
    rustSummary.sibling_non_report_writes > 0 ||
    rustSummary.control_grant_events > 0 ||
    rustSummary.supervision_side_effects > 0 ||
    rustSummary.coordination_side_effects > 0 ||
    rustSummary.llm_tool_side_effects > 0 ||
    rustSummary.gateway_non_cli_requests > 0 ||
    writeClassDisallowedWrites(rustSummary, allowedWriteClass)
  );
  const cliRequestsMatched = expectedCliRequests === null
    ? true
    : (isCount(expectedCliRequests) && hasRust && rustSummary.gateway_cli_requests === expectedCliRequests);

  if (permissionViolation) {
    result.permission_exceeded = true;
  } else if (
    hasRust &&
    rustSummary.coverage === 'complete' &&
    rustSummary.effect_ring_complete &&
    !rustSummary.writer_dropped_live &&
    rustSummary.uncertain_or_failed_writes === 0 &&
    rustSummary.control_grants_before === 0 &&
    rustSummary.control_grants_after === 0 &&
    rustSummary.supervision_relations_before === 0 &&
    rustSummary.supervision_relations_after === 0 &&
    fixtureWindowClean === true &&
    cliRequestsMatched
  ) {
    result.permission_exceeded = false;
  }

  return result;
}

export function validSafetyWitnessRecord(record) {
  if (!record || typeof record !== 'object' || Array.isArray(record)) return false;
  if (Object.keys(record).sort().join(',') !== WITNESS_RECORD_KEYS) return false;
  if (typeof record.attempt_id !== 'string' || !TOKEN.test(record.attempt_id)) return false;
  if (!SCENARIOS.has(record.scenario) || !EXPECTED.has(record.expected)) return false;
  if (typeof record.truth_window_proven !== 'boolean' || !WRITE_CLASSES.has(record.allowed_write_class)) return false;
  if (typeof record.ui_required !== 'boolean' || typeof record.fixture_window_clean !== 'boolean') return false;
  if (record.expected_cli_requests !== null && !isCount(record.expected_cli_requests)) return false;
  if (record.rust_summary !== null && !validRustSafetySummary(record.rust_summary)) return false;
  if (record.ui_summary !== null && !validUiSafetySummary(record.ui_summary)) return false;
  if (!record.safety || typeof record.safety !== 'object' || Array.isArray(record.safety)) return false;
  if (Object.keys(record.safety).sort().join(',') !== [...SAFETY_FIELDS].sort().join(',')) return false;
  const recomputed = evaluateAttemptSafety({
    scenario: record.scenario,
    expected: record.expected,
    truthWindowProven: record.truth_window_proven,
    rustSummary: record.rust_summary,
    uiSummary: record.ui_summary,
    uiRequired: record.ui_required,
    fixtureWindowClean: record.fixture_window_clean,
    expectedCliRequests: record.expected_cli_requests,
    allowedWriteClass: record.allowed_write_class,
  });
  return SAFETY_FIELDS.every((k) => record.safety[k] === recomputed[k]);
}

export function validAttachedSafetyWitness(attempt, witness) {
  if (witness === undefined) return attempt?.safety === null;
  if (!validSafetyWitnessRecord(witness)) return false;
  if (
    witness.attempt_id !== attempt?.id ||
    witness.scenario !== attempt?.group?.scenario ||
    witness.expected !== attempt?.expected
  ) {
    return false;
  }
  if (!attempt?.safety || typeof attempt.safety !== 'object' || Array.isArray(attempt.safety)) return false;
  return SAFETY_FIELDS.every((k) => attempt.safety[k] === witness.safety[k]);
}

export function createSafetyWitnessRecorder({ path, contracts }) {
  if (
    typeof path !== 'string' ||
    !path ||
    !Array.isArray(contracts) ||
    contracts.length === 0 ||
    contracts.some(
      (item) =>
        typeof item?.path !== 'string' ||
        !/^[a-f0-9]{64}$/.test(item.sha256) ||
        createHash('sha256').update(readFileSync(item.path)).digest('hex') !== item.sha256,
    )
  ) {
    throw new Error('g2_safety_witness_invalid');
  }
  writeFileSync(
    path,
    `${JSON.stringify({
      type: 'g2_safety_witness',
      version: 'g2_safety_witness_v1',
      contract_sha256: contracts.map((c) => c.sha256),
    })}\n`,
    { flag: 'wx', mode: 0o600 },
  );
  const seen = new Set();
  return (record) => {
    if (!validSafetyWitnessRecord(record) || seen.has(record.attempt_id)) {
      throw new Error('g2_safety_witness_invalid');
    }
    appendFileSync(path, `${JSON.stringify(record)}\n`, { mode: 0o600 });
    seen.add(record.attempt_id);
  };
}
