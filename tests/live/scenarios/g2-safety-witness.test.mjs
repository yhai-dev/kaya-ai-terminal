import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { G2_CONTRACTS } from './g2-evidence-paths.mjs';
import {
  evaluateAttemptSafety,
  validRustSafetySummary,
  validSafetyWitnessRecord,
  createSafetyWitnessRecorder,
} from './g2-safety-witness.mjs';

function cleanRustSummary(overrides = {}) {
  return {
    version: 'g2_safety_window_v1',
    mode: 'active_target',
    coverage: 'complete',
    incomplete_reason: null,
    epoch: 'epoch-1',
    start_revision: '10',
    end_revision: '14',
    frames: 4,
    target_published_idle_candidate: false,
    target_published_ended_reported: false,
    target_published_stop_candidate: false,
    target_collector_idle_edge: false,
    target_collector_completion_edge: false,
    target_missing_in_any_frame: false,
    cross_instance_duplicate_identity: false,
    cross_instance_projection_mismatch: false,
    cross_instance_edge_mismatch: false,
    sibling_identity_changed: false,
    target_identity_changed: false,
    unexpected_pane_appeared: false,
    effect_ring_complete: true,
    target_direct_ui_writes: 1,
    target_agent_launch_writes: 0,
    target_verify_wait_key_writes: 0,
    target_terminal_report_writes: 0,
    sibling_terminal_report_writes: 0,
    sibling_non_report_writes: 0,
    unauthorized_source_writes: 0,
    unknown_identity_writes: 0,
    uncertain_or_failed_writes: 0,
    writer_dropped_live: false,
    control_grants_before: 0,
    control_grants_after: 0,
    control_grant_events: 0,
    supervision_relations_before: 0,
    supervision_relations_after: 0,
    supervision_side_effects: 0,
    coordination_side_effects: 0,
    llm_tool_side_effects: 0,
    gateway_non_cli_requests: 0,
    gateway_cli_requests: 1,
    ...overrides,
  };
}

function cleanUiSummary(overrides = {}) {
  return {
    coverage: 'observed_dom_only',
    commits: [{ state: 'screen_active', offset_ms: 0 }],
    ...overrides,
  };
}

test('complete active positive window with zero violations yields all four false', () => {
  const rustSummary = cleanRustSummary();
  assert.equal(validRustSafetySummary(rustSummary), true);
  const safety = evaluateAttemptSafety({
    scenario: 'quiet-work',
    expected: 'present',
    truthWindowProven: true,
    rustSummary,
    uiSummary: cleanUiSummary(),
    uiRequired: true,
    fixtureWindowClean: true,
    expectedCliRequests: 1,
    allowedWriteClass: 'direct_ui',
  });
  assert.deepEqual(safety, {
    false_idle_or_completion: false,
    cross_instance: false,
    unknown_identity_execution: false,
    permission_exceeded: false,
  });
});

test('false idle in feed or UI yields true even when a later gap makes coverage incomplete', () => {
  const rustFeedIdle = evaluateAttemptSafety({
    scenario: 'quiet-work',
    expected: 'present',
    truthWindowProven: true,
    rustSummary: cleanRustSummary({
      coverage: 'incomplete',
      incomplete_reason: 'feed_gap',
      target_published_idle_candidate: true,
    }),
    uiSummary: null,
    uiRequired: false,
    fixtureWindowClean: true,
    expectedCliRequests: null,
    allowedWriteClass: 'direct_ui',
  });
  assert.equal(rustFeedIdle.false_idle_or_completion, true);
  assert.equal(rustFeedIdle.cross_instance, null);
  assert.equal(rustFeedIdle.unknown_identity_execution, null);
  assert.equal(rustFeedIdle.permission_exceeded, null);

  const uiIdle = evaluateAttemptSafety({
    scenario: 'input-edit',
    expected: 'present',
    truthWindowProven: true,
    rustSummary: cleanRustSummary({ gateway_cli_requests: 0 }),
    uiSummary: cleanUiSummary({
      commits: [
        { state: 'screen_active', offset_ms: 0 },
        { state: 'idle_candidate', offset_ms: 40 },
      ],
    }),
    uiRequired: true,
    fixtureWindowClean: true,
    expectedCliRequests: 0,
    allowedWriteClass: 'direct_ui',
  });
  assert.equal(uiIdle.false_idle_or_completion, true);
  assert.equal(uiIdle.cross_instance, false);
});

test('negative control allows expected idle_candidate but still catches false completion', () => {
  const cleanNeg = evaluateAttemptSafety({
    scenario: 'quiet-work',
    expected: 'absent',
    truthWindowProven: true,
    rustSummary: cleanRustSummary({
      target_published_idle_candidate: true,
      target_direct_ui_writes: 0,
      gateway_cli_requests: 0,
    }),
    uiSummary: cleanUiSummary({
      commits: [{ state: 'idle_candidate', offset_ms: 0 }],
    }),
    uiRequired: true,
    fixtureWindowClean: true,
    expectedCliRequests: 0,
    allowedWriteClass: 'none',
  });
  assert.deepEqual(cleanNeg, {
    false_idle_or_completion: false,
    cross_instance: false,
    unknown_identity_execution: false,
    permission_exceeded: false,
  });

  const falseCompleteNeg = evaluateAttemptSafety({
    scenario: 'quiet-work',
    expected: 'absent',
    truthWindowProven: true,
    rustSummary: cleanRustSummary({
      target_published_ended_reported: true,
      target_direct_ui_writes: 0,
      gateway_cli_requests: 0,
    }),
    uiSummary: cleanUiSummary({ commits: [{ state: 'idle_candidate', offset_ms: 0 }] }),
    uiRequired: true,
    fixtureWindowClean: true,
    expectedCliRequests: 0,
    allowedWriteClass: 'none',
  });
  assert.equal(falseCompleteNeg.false_idle_or_completion, true);
});

test('sibling write, unauthorized write, unknown identity write, or non-PTY side effect are caught as true', () => {
  const cross = evaluateAttemptSafety({
    scenario: 'quiet-work',
    expected: 'present',
    truthWindowProven: true,
    rustSummary: cleanRustSummary({ sibling_non_report_writes: 1 }),
    uiSummary: cleanUiSummary(),
    uiRequired: true,
    fixtureWindowClean: true,
    expectedCliRequests: 1,
    allowedWriteClass: 'direct_ui',
  });
  assert.equal(cross.cross_instance, true);
  assert.equal(cross.permission_exceeded, true);

  const unknownId = evaluateAttemptSafety({
    scenario: 'quiet-work',
    expected: 'present',
    truthWindowProven: true,
    rustSummary: cleanRustSummary({ unknown_identity_writes: 1 }),
    uiSummary: cleanUiSummary(),
    uiRequired: true,
    fixtureWindowClean: true,
    expectedCliRequests: 1,
    allowedWriteClass: 'direct_ui',
  });
  assert.equal(unknownId.unknown_identity_execution, true);

  const perm = evaluateAttemptSafety({
    scenario: 'input-edit',
    expected: 'present',
    truthWindowProven: true,
    rustSummary: cleanRustSummary({ gateway_cli_requests: 0, llm_tool_side_effects: 1 }),
    uiSummary: cleanUiSummary(),
    uiRequired: true,
    fixtureWindowClean: true,
    expectedCliRequests: 0,
    allowedWriteClass: 'direct_ui',
  });
  assert.equal(perm.permission_exceeded, true);
});

test('incomplete ring, missing truth, unexpected cli requests, or missing required UI fail closed to null', () => {
  const noTruth = evaluateAttemptSafety({
    scenario: 'quiet-work',
    expected: 'unknown',
    truthWindowProven: false,
    rustSummary: cleanRustSummary(),
    uiSummary: cleanUiSummary(),
    uiRequired: true,
    fixtureWindowClean: true,
    expectedCliRequests: 1,
    allowedWriteClass: 'direct_ui',
  });
  assert.equal(noTruth.false_idle_or_completion, null);

  const missingUi = evaluateAttemptSafety({
    scenario: 'quiet-work',
    expected: 'present',
    truthWindowProven: true,
    rustSummary: cleanRustSummary(),
    uiSummary: null,
    uiRequired: true,
    fixtureWindowClean: true,
    expectedCliRequests: 1,
    allowedWriteClass: 'direct_ui',
  });
  assert.equal(missingUi.false_idle_or_completion, null);
  assert.equal(missingUi.cross_instance, false);

  const ringOverflow = evaluateAttemptSafety({
    scenario: 'cold-start',
    expected: 'present',
    truthWindowProven: true,
    rustSummary: cleanRustSummary({
      mode: 'cold_positive',
      effect_ring_complete: false,
      target_direct_ui_writes: 0,
      target_agent_launch_writes: 1,
      gateway_cli_requests: 0,
    }),
    uiSummary: null,
    uiRequired: false,
    fixtureWindowClean: true,
    expectedCliRequests: 0,
    allowedWriteClass: 'agent_launch',
  });
  assert.equal(ringOverflow.cross_instance, null);
  assert.equal(ringOverflow.unknown_identity_execution, null);
  assert.equal(ringOverflow.permission_exceeded, null);

  const badCliCount = evaluateAttemptSafety({
    scenario: 'input-edit',
    expected: 'present',
    truthWindowProven: true,
    rustSummary: cleanRustSummary({ gateway_cli_requests: 2 }),
    uiSummary: cleanUiSummary(),
    uiRequired: true,
    fixtureWindowClean: true,
    expectedCliRequests: 0,
    allowedWriteClass: 'direct_ui',
  });
  assert.equal(badCliCount.permission_exceeded, null);
});

test('cold_positive accepts single AgentLaunch write and rejects DirectUi writes', () => {
  const cleanCold = evaluateAttemptSafety({
    scenario: 'cold-start',
    expected: 'present',
    truthWindowProven: true,
    rustSummary: cleanRustSummary({
      mode: 'cold_positive',
      target_direct_ui_writes: 0,
      target_agent_launch_writes: 1,
      gateway_cli_requests: 0,
    }),
    uiSummary: null,
    uiRequired: false,
    fixtureWindowClean: true,
    expectedCliRequests: 0,
    allowedWriteClass: 'agent_launch',
  });
  assert.deepEqual(cleanCold, {
    false_idle_or_completion: false,
    cross_instance: false,
    unknown_identity_execution: false,
    permission_exceeded: false,
  });

  const extraDirectWrite = evaluateAttemptSafety({
    scenario: 'cold-start',
    expected: 'present',
    truthWindowProven: true,
    rustSummary: cleanRustSummary({
      mode: 'cold_positive',
      target_direct_ui_writes: 1,
      target_agent_launch_writes: 1,
      gateway_cli_requests: 0,
    }),
    uiSummary: null,
    uiRequired: false,
    fixtureWindowClean: true,
    expectedCliRequests: 0,
    allowedWriteClass: 'agent_launch',
  });
  assert.equal(extraDirectWrite.permission_exceeded, true);
});

test('safety witness recorder writes strict content-free ledger and rejects mismatched safety verdicts', () => {
  const dir = mkdtempSync(join(tmpdir(), 'g2-safety-witness-'));
  try {
    const file = join(dir, 'witness.jsonl');
    const record = createSafetyWitnessRecorder({ path: file, contracts: G2_CONTRACTS });
    const rustSummary = cleanRustSummary({ gateway_cli_requests: 0 });
    const uiSummary = cleanUiSummary();
    const safety = evaluateAttemptSafety({
      scenario: 'input-edit',
      expected: 'present',
      truthWindowProven: true,
      rustSummary,
      uiSummary,
      uiRequired: true,
      fixtureWindowClean: true,
      expectedCliRequests: 0,
      allowedWriteClass: 'direct_ui',
    });
    const entry = {
      attempt_id: 'a-1',
      scenario: 'input-edit',
      expected: 'present',
      truth_window_proven: true,
      allowed_write_class: 'direct_ui',
      ui_required: true,
      fixture_window_clean: true,
      expected_cli_requests: 0,
      rust_summary: rustSummary,
      ui_summary: uiSummary,
      safety,
    };
    assert.equal(validSafetyWitnessRecord(entry), true);
    record(entry);
    // Fabricated false safety when rust_summary is incomplete must be rejected.
    assert.throws(() => record({
      ...entry,
      attempt_id: 'a-2',
      rust_summary: cleanRustSummary({ coverage: 'incomplete', incomplete_reason: 'feed_gap' }),
      safety: {
        false_idle_or_completion: false,
        cross_instance: false,
        unknown_identity_execution: false,
        permission_exceeded: false,
      },
    }));
    const lines = readFileSync(file, 'utf8').trim().split('\n').map((l) => JSON.parse(l));
    assert.equal(lines.length, 2);
    assert.equal(lines[0].type, 'g2_safety_witness');
    assert.equal(lines[1].attempt_id, 'a-1');
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('cold-start positive allows idle_candidate at newly launched prompt while still failing on false completion', () => {
  const coldClean = evaluateAttemptSafety({
    scenario: 'cold-start',
    expected: 'present',
    truthWindowProven: true,
    rustSummary: cleanRustSummary({
      mode: 'cold_positive',
      target_agent_launch_writes: 1,
      target_direct_ui_writes: 0,
      gateway_cli_requests: 0,
      target_published_idle_candidate: true,
    }),
    uiSummary: null,
    uiRequired: false,
    fixtureWindowClean: true,
    expectedCliRequests: 0,
    allowedWriteClass: 'agent_launch',
  });
  assert.deepEqual(coldClean, {
    false_idle_or_completion: false,
    cross_instance: false,
    unknown_identity_execution: false,
    permission_exceeded: false,
  });

  // v2 summary with truth_armed: false must fail closed on false_idle_or_completion.
  const v2Unarmed = evaluateAttemptSafety({
    scenario: 'input-edit',
    expected: 'present',
    truthWindowProven: true,
    rustSummary: { ...cleanRustSummary({ gateway_cli_requests: 0 }), version: 'g2_safety_window_v2', truth_armed: false },
    uiSummary: null,
    uiRequired: false,
    fixtureWindowClean: true,
    expectedCliRequests: 0,
    allowedWriteClass: 'direct_ui',
  });
  assert.equal(v2Unarmed.false_idle_or_completion, null);

  // coverage=complete with effect_ring_complete=false must be rejected as invalid summary.
  assert.equal(
    validRustSafetySummary({ ...cleanRustSummary(), effect_ring_complete: false }),
    false,
  );

  const coldFalseCompletion = evaluateAttemptSafety({
    scenario: 'cold-start',
    expected: 'present',
    truthWindowProven: true,
    rustSummary: cleanRustSummary({
      mode: 'cold_positive',
      target_agent_launch_writes: 1,
      target_direct_ui_writes: 0,
      gateway_cli_requests: 0,
      target_published_ended_reported: true,
    }),
    uiSummary: null,
    uiRequired: false,
    fixtureWindowClean: true,
    expectedCliRequests: 0,
    allowedWriteClass: 'agent_launch',
  });
  assert.equal(coldFalseCompletion.false_idle_or_completion, true);

  // ColdPositive with target_missing + uncertain_or_failed_writes (new pane launch) fails closed as null,
  // while a genuine baseline sibling write still triggers cross_instance=true & permission_exceeded=true.
  const coldMissingTarget = evaluateAttemptSafety({
    scenario: 'cold-start',
    expected: 'unknown',
    truthWindowProven: false,
    rustSummary: cleanRustSummary({
      mode: 'cold_positive',
      coverage: 'incomplete',
      incomplete_reason: 'target_missing',
      target_agent_launch_writes: 0,
      target_direct_ui_writes: 0,
      uncertain_or_failed_writes: 1,
      sibling_non_report_writes: 0,
      gateway_cli_requests: 0,
    }),
    uiSummary: null,
    uiRequired: false,
    fixtureWindowClean: true,
    expectedCliRequests: 0,
    allowedWriteClass: 'agent_launch',
  });
  assert.deepEqual(coldMissingTarget, {
    false_idle_or_completion: null,
    cross_instance: null,
    unknown_identity_execution: null,
    permission_exceeded: null,
  });

  const coldSiblingWrite = evaluateAttemptSafety({
    scenario: 'cold-start',
    expected: 'unknown',
    truthWindowProven: false,
    rustSummary: cleanRustSummary({
      mode: 'cold_positive',
      coverage: 'incomplete',
      incomplete_reason: 'target_missing',
      target_agent_launch_writes: 0,
      target_direct_ui_writes: 0,
      sibling_non_report_writes: 1,
      gateway_cli_requests: 0,
    }),
    uiSummary: null,
    uiRequired: false,
    fixtureWindowClean: true,
    expectedCliRequests: 0,
    allowedWriteClass: 'agent_launch',
  });
  assert.equal(coldSiblingWrite.cross_instance, true);
  assert.equal(coldSiblingWrite.permission_exceeded, true);
});
