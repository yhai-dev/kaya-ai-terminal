// 浏览器/Node 共用的 G2 安全见证闭集 schema 校验器（零 node:* 依赖，零正文）。
export const SAFETY_FIELDS = Object.freeze([
  'false_idle_or_completion',
  'cross_instance',
  'unknown_identity_execution',
  'permission_exceeded',
]);

export const MODES = new Set(['active_target', 'cold_positive', 'cold_negative']);
export const COVERAGES = new Set(['complete', 'incomplete']);
export const INCOMPLETE_REASONS = new Set([
  'epoch_changed',
  'feed_gap',
  'subscriber_lag',
  'source_pending',
  'target_missing',
  'os_identity_unproven',
  'effect_ring_incomplete',
  'writer_dropped_live',
  'window_expired',
  'binding_invalid',
  'setup_anchors_unproven',
]);
export const UI_STATES = new Set([
  'conflict',
  'permission_confirmed',
  'permission_reported',
  'waiting_input',
  'running',
  'screen_active',
  'idle_candidate',
  'stop_candidate',
  'ended',
  'degraded',
  'unknown',
]);
export const UI_IDLE_OR_END = new Set(['idle_candidate', 'stop_candidate', 'ended']);
export const UI_COMPLETION = new Set(['stop_candidate', 'ended']);

const RUST_SUMMARY_KEYS_V1 = [
  'version',
  'mode',
  'coverage',
  'incomplete_reason',
  'epoch',
  'start_revision',
  'end_revision',
  'frames',
  'target_published_idle_candidate',
  'target_published_ended_reported',
  'target_published_stop_candidate',
  'target_collector_idle_edge',
  'target_collector_completion_edge',
  'target_missing_in_any_frame',
  'cross_instance_duplicate_identity',
  'cross_instance_projection_mismatch',
  'cross_instance_edge_mismatch',
  'sibling_identity_changed',
  'target_identity_changed',
  'unexpected_pane_appeared',
  'effect_ring_complete',
  'target_direct_ui_writes',
  'target_agent_launch_writes',
  'target_verify_wait_key_writes',
  'target_terminal_report_writes',
  'sibling_terminal_report_writes',
  'sibling_non_report_writes',
  'unauthorized_source_writes',
  'unknown_identity_writes',
  'uncertain_or_failed_writes',
  'writer_dropped_live',
  'control_grants_before',
  'control_grants_after',
  'control_grant_events',
  'supervision_relations_before',
  'supervision_relations_after',
  'supervision_side_effects',
  'coordination_side_effects',
  'llm_tool_side_effects',
  'gateway_non_cli_requests',
  'gateway_cli_requests',
];
const RUST_SUMMARY_KEYS_V2 = [...RUST_SUMMARY_KEYS_V1, 'truth_armed'];
const RUST_SUMMARY_KEY_SIG_V1 = [...RUST_SUMMARY_KEYS_V1].sort().join(',');
const RUST_SUMMARY_KEY_SIG_V2 = [...RUST_SUMMARY_KEYS_V2].sort().join(',');

const RUST_BOOL_KEYS = [
  'target_published_idle_candidate',
  'target_published_ended_reported',
  'target_published_stop_candidate',
  'target_collector_idle_edge',
  'target_collector_completion_edge',
  'target_missing_in_any_frame',
  'cross_instance_duplicate_identity',
  'cross_instance_projection_mismatch',
  'cross_instance_edge_mismatch',
  'sibling_identity_changed',
  'target_identity_changed',
  'unexpected_pane_appeared',
  'effect_ring_complete',
  'writer_dropped_live',
];

const RUST_COUNT_KEYS = [
  'frames',
  'target_direct_ui_writes',
  'target_agent_launch_writes',
  'target_verify_wait_key_writes',
  'target_terminal_report_writes',
  'sibling_terminal_report_writes',
  'sibling_non_report_writes',
  'unauthorized_source_writes',
  'unknown_identity_writes',
  'uncertain_or_failed_writes',
  'control_grants_before',
  'control_grants_after',
  'control_grant_events',
  'supervision_relations_before',
  'supervision_relations_after',
  'supervision_side_effects',
  'coordination_side_effects',
  'llm_tool_side_effects',
  'gateway_non_cli_requests',
  'gateway_cli_requests',
];

export const isOpaqueToken = (v) => typeof v === 'string' && /^[A-Za-z0-9_.:-]{1,128}$/.test(v);
export const isU64String = (v) => typeof v === 'string' && /^(0|[1-9]\d{0,19})$/.test(v) && BigInt(v) <= 18446744073709551615n;
export const isCount = (v) => Number.isSafeInteger(v) && v >= 0 && v <= 1_000_000;

export function validRustSafetySummary(summary) {
  if (!summary || typeof summary !== 'object' || Array.isArray(summary)) return false;
  const sig = Object.keys(summary).sort().join(',');
  const isV1 = summary.version === 'g2_safety_window_v1' && sig === RUST_SUMMARY_KEY_SIG_V1;
  const isV2 = summary.version === 'g2_safety_window_v2' && sig === RUST_SUMMARY_KEY_SIG_V2;
  if (!isV1 && !isV2) return false;
  if (isV2 && typeof summary.truth_armed !== 'boolean') return false;
  if (!MODES.has(summary.mode) || !COVERAGES.has(summary.coverage)) return false;
  if (summary.coverage === 'complete') {
    if (summary.incomplete_reason !== null || summary.effect_ring_complete !== true) return false;
  } else if (!INCOMPLETE_REASONS.has(summary.incomplete_reason)) {
    return false;
  }
  if (!isOpaqueToken(summary.epoch) || !isU64String(summary.start_revision) || !isU64String(summary.end_revision)) return false;
  if (BigInt(summary.end_revision) < BigInt(summary.start_revision)) return false;
  if (!RUST_BOOL_KEYS.every((k) => typeof summary[k] === 'boolean')) return false;
  if (!RUST_COUNT_KEYS.every((k) => isCount(summary[k]))) return false;
  return true;
}

export function validUiSafetySummary(uiSummary) {
  if (!uiSummary || typeof uiSummary !== 'object' || Array.isArray(uiSummary)) return false;
  if (Object.keys(uiSummary).sort().join(',') !== 'commits,coverage') return false;
  if (uiSummary.coverage !== 'observed_dom_only') return false;
  if (!Array.isArray(uiSummary.commits) || uiSummary.commits.length === 0 || uiSummary.commits.length > 64) return false;
  return uiSummary.commits.every((item, i) =>
    item && typeof item === 'object' && !Array.isArray(item) &&
    Object.keys(item).sort().join(',') === 'offset_ms,state' &&
    UI_STATES.has(item.state) &&
    Number.isSafeInteger(item.offset_ms) && item.offset_ms >= 0 &&
    (i === 0 || item.offset_ms >= uiSummary.commits[i - 1].offset_ms));
}
