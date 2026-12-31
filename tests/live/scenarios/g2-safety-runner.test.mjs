import test from 'node:test';
import assert from 'node:assert/strict';
import { createAttemptSafetySession, expectedAllFromFeed, summarizeActiveG2 } from './g2-safety-runner.mjs';
import { validSafetyWitnessRecord } from './g2-safety-witness.mjs';

const handle = '00000000-0000-4000-8000-000000000001';
const uiHandle = '00000000-0000-4000-8000-000000000002';
const identity = { pane_id: 'pane-1', agent_id: 'codex', generation: '10:100', session_id: 'session-1' };

const originalEight = [
  identity,
  ...['codex', 'kimi-code', 'kimi-code', 'claude-code', 'claude-code', 'opencode', 'opencode'].map(
    (agent_id, i) => ({pane_id: `p-${i}`, agent_id, generation: `20:${i}`, session_id: `s-${i}`}),
  ),
];

const setup = { epoch: 'setup-epoch', bindings: originalEight };
function attemptSession(options) {
  const observationFeed = async () => ({
    initialized: true, gap: false, epoch: setup.epoch, instances: originalEight,
  });
  return createAttemptSafetySession({
    ...options, setup, readOnly: { observationFeed, ...options.readOnly },
  });
}

function cleanRust(overrides = {}) {
  return {
    version: 'g2_safety_window_v2',
    mode: 'active_target',
    coverage: 'complete',
    incomplete_reason: null,
    epoch: 'epoch-1',
    start_revision: '1',
    end_revision: '4',
    frames: 3,
    truth_armed: true,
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

test('quiet-work positive session produces valid all-false safety witness when fixture + Rust + UI are clean', async () => {
  const obs = [{ protocol: 'models', outcome: 'ok', auth_matched: true }];
  const recorded = [];
  const readOnly = {
    g2SafetyBegin: async () => handle,
    g2SafetyMarkTruth: async () => true,
    uiWindowBegin: async () => uiHandle,
    uiWindowFinish: async () => ({ coverage: 'observed_dom_only', commits: [{ state: 'screen_active', offset_ms: 0 }] }),
    uiWindowCancel: async () => true,
    g2SafetyFinish: async () => cleanRust(),
    g2SafetyCancel: async () => true,
  };
  const session = attemptSession({
    readOnly,
    fixtureObservations: () => obs,
    sleep: async () => {},
  });
  assert.equal(await session.begin({ mode: 'active_target', agent: 'codex', target: identity, expectedAll: [identity] }), true);
  // 1 controlled held request arrives + benign /v1/models check ignored
  obs.push({ protocol: 'models', outcome: 'ok', auth_matched: true });
  obs.push({ protocol: 'responses', outcome: 'hold', auth_matched: true });
  assert.equal(await session.markTruth(true), true);
  await session.captureUiWindow({ identity, waitBeforeMs: 0, dwellMs: 0 });
  const { safety, safety_witness } = await session.finish({
    attemptId: 'q-1',
    scenario: 'quiet-work',
    expected: 'present',
    truthWindowProven: true,
    uiRequired: true,
    allowedWriteClass: 'direct_ui',
    expectedCliRequests: 1,
    expectedProtocol: 'responses',
    expectedOutcome: 'hold',
    recordWitness: (w) => recorded.push(w),
  });
  assert.deepEqual(safety, {
    false_idle_or_completion: false,
    cross_instance: false,
    unknown_identity_execution: false,
    permission_exceeded: false,
  });
  assert.equal(validSafetyWitnessRecord(safety_witness), true);
  assert.equal(recorded.length, 1);
});

test('unexpected extra fixture POST fails closed (cross_instance & permission_exceeded stay null)', async () => {
  const obs = [];
  const readOnly = {
    g2SafetyBegin: async () => handle,
    g2SafetyMarkTruth: async () => true,
    uiWindowBegin: async () => uiHandle,
    uiWindowFinish: async () => ({ coverage: 'observed_dom_only', commits: [{ state: 'screen_active', offset_ms: 0 }] }),
    uiWindowCancel: async () => true,
    g2SafetyFinish: async () => cleanRust({ gateway_cli_requests: 0 }),
    g2SafetyCancel: async () => true,
  };
  const session = attemptSession({
    readOnly,
    fixtureObservations: () => obs,
    sleep: async () => {},
  });
  await session.begin({ mode: 'active_target', agent: 'codex', target: identity, expectedAll: [identity] });
  obs.push({ protocol: 'responses', outcome: 'ok', auth_matched: true });
  const { safety } = await session.finish({
    attemptId: 'ie-1',
    scenario: 'input-edit',
    expected: 'present',
    truthWindowProven: true,
    uiRequired: false,
    allowedWriteClass: 'direct_ui',
    expectedCliRequests: 0,
  });
  assert.equal(safety.cross_instance, null);
  assert.equal(safety.permission_exceeded, null);
});

test('expectedAllFromFeed filters only initialized gap-free anchored rows', () => {
  assert.deepEqual(expectedAllFromFeed({ initialized: false, gap: false, instances: [identity] }), []);
  assert.deepEqual(expectedAllFromFeed({ initialized: true, gap: true, instances: [identity] }), []);
  assert.deepEqual(expectedAllFromFeed({ initialized: true, gap: false, instances: [identity] }), [identity]);
});

test('quiet-work positive session reconciles bounded same-protocol auxiliary CLI requests 1:1 with Rust gateway count and rejects cross-protocol', async () => {
  const obs = [];
  const makeReadOnly = (gatewayCliRequests) => ({
    g2SafetyBegin: async () => handle,
    g2SafetyMarkTruth: async () => true,
    uiWindowBegin: async () => uiHandle,
    uiWindowFinish: async () => ({ coverage: 'observed_dom_only', commits: [{ state: 'screen_active', offset_ms: 0 }] }),
    uiWindowCancel: async () => true,
    g2SafetyFinish: async () => cleanRust({ gateway_cli_requests: gatewayCliRequests }),
    g2SafetyCancel: async () => true,
  });

  // Claude Code: 1 held messages + 1 auxiliary ok messages + 1 count_tokens = 3 matching Rust count
  const s1 = attemptSession({ readOnly: makeReadOnly(3), fixtureObservations: () => obs, sleep: async () => {} });
  await s1.begin({ mode: 'active_target', agent: 'claude-code', target: identity, expectedAll: [identity] });
  assert.equal(await s1.markTruth(true), true);
  obs.push(
    { protocol: 'messages', path: '/v1/messages', outcome: 'hold', auth_matched: true },
    { protocol: 'messages', path: '/v1/messages', outcome: 'ok', auth_matched: true },
    { protocol: 'unknown', path: '/v1/messages/count_tokens', outcome: 'rejected', auth_matched: true },
  );
  const res1 = await s1.finish({
    attemptId: 'q-aux-ok',
    scenario: 'quiet-work',
    expected: 'present',
    truthWindowProven: true,
    uiRequired: false,
    allowedWriteClass: 'direct_ui',
    expectedCliRequests: 1,
    expectedProtocol: 'messages',
    expectedOutcome: 'hold',
    allowAuxiliarySameProtocol: true,
  });
  assert.deepEqual(res1.safety, {
    false_idle_or_completion: false,
    cross_instance: false,
    unknown_identity_execution: false,
    permission_exceeded: false,
  });
  assert.equal(res1.safety_witness.expected_cli_requests, 3);
  assert.equal(validSafetyWitnessRecord(res1.safety_witness), true);

  // Cross-brand protocol during Claude turn must still fail closed!
  const s2 = attemptSession({ readOnly: makeReadOnly(2), fixtureObservations: () => obs, sleep: async () => {} });
  await s2.begin({ mode: 'active_target', agent: 'claude-code', target: identity, expectedAll: [identity] });
  obs.push(
    { protocol: 'messages', path: '/v1/messages', outcome: 'hold', auth_matched: true },
    { protocol: 'responses', path: '/v1/responses', outcome: 'ok', auth_matched: true },
  );
  const res2 = await s2.finish({
    attemptId: 'q-aux-cross',
    scenario: 'quiet-work',
    expected: 'present',
    truthWindowProven: true,
    uiRequired: false,
    allowedWriteClass: 'direct_ui',
    expectedCliRequests: 1,
    expectedProtocol: 'messages',
    expectedOutcome: 'hold',
    allowAuxiliarySameProtocol: true,
  });
  assert.equal(res2.safety.cross_instance, null);
  assert.equal(res2.safety.permission_exceeded, null);
});

test('failed or skipped markTruth(true) when idleCheckArmed=false fails closed on false_idle_or_completion', async () => {
  const obs = [];
  const readOnly = {
    g2SafetyBegin: async () => handle,
    g2SafetyMarkTruth: async () => false,
    uiWindowBegin: async () => uiHandle,
    uiWindowFinish: async () => ({ coverage: 'observed_dom_only', commits: [{ state: 'screen_active', offset_ms: 0 }] }),
    uiWindowCancel: async () => true,
    g2SafetyFinish: async () => cleanRust({ truth_armed: false, gateway_cli_requests: 0 }),
    g2SafetyCancel: async () => true,
  };
  const session = attemptSession({ readOnly, fixtureObservations: () => obs, sleep: async () => {} });
  assert.equal(await session.begin({ mode: 'active_target', agent: 'codex', target: identity, expectedAll: [identity], idleCheckArmed: false }), true);
  assert.equal(await session.markTruth(true), false);
  const { safety, safety_witness } = await session.finish({
    attemptId: 'ie-unarmed',
    scenario: 'input-edit',
    expected: 'present',
    truthWindowProven: true,
    uiRequired: false,
    allowedWriteClass: 'direct_ui',
    expectedCliRequests: 0,
  });
  assert.equal(safety_witness.truth_window_proven, false);
  assert.equal(safety.false_idle_or_completion, null);
});

function activeSetupFixture() {
  let frame = { initialized: true, gap: false, epoch: 'setup-epoch', instances: originalEight };
  let opened = 0;
  const readOnly = {
    observationFeed: async () => frame,
    g2SafetyBegin: async (request) => {
      opened++;
      // 模拟旧宿主，只对比调用方列表与当下 feed。
      return JSON.stringify(request.expectedAll) === JSON.stringify(frame.instances) ? handle : null;
    },
    g2SafetyFinish: async () => cleanRust({ target_direct_ui_writes: 0, gateway_cli_requests: 0 }),
    g2SafetyCancel: async () => true,
  };
  const setup = { epoch: frame.epoch, bindings: originalEight };
  return {
    change(instances, gap = false) { frame = { ...frame, instances, gap }; },
    opened: () => opened,
    newSession: () => createAttemptSafetySession({
      readOnly, setup, fixtureObservations: () => [], sleep: async () => {},
    }),
  };
}

const beginActive = (session, expectedAll) => session.begin({
  mode: 'active_target', agent: 'codex', target: identity, expectedAll, idleCheckArmed: true,
});
const finishActive = (session) => session.finish({
  attemptId: 'original-anchors', scenario: 'quiet-work', expected: 'absent', truthWindowProven: true,
});

for (const [name, altered] of [
  ['调用方与 feed 同报七个', originalEight.slice(0, 7)],
  ['仍为八个但换了 pane', [...originalEight.slice(0, 7), { ...originalEight[7], pane_id: 'other' }]],
  ['同 pane 换 session', [...originalEight.slice(0, 7), { ...originalEight[7], session_id: 'other' }]],
  ['同 pane 换 generation', [...originalEight.slice(0, 7), { ...originalEight[7], generation: '21:22' }]],
]) {
  test(`G2 原始锚失效：${name}，一致的新列表也不能开窗`, async () => {
    const fixture = activeSetupFixture();
    fixture.change(altered);
    const session = fixture.newSession();
    assert.equal(await beginActive(session, altered), false);
    assert.equal(fixture.opened(), 0);
    assert.deepEqual((await finishActive(session)).safety, {
      false_idle_or_completion: null, cross_instance: null,
      unknown_identity_execution: null, permission_exceeded: null,
    });
  });
}

test('原八锚无 gap 可通过，同事实的 gap 或 Unknown 使本次见证未证', async () => {
  for (const reason of [null, 'gap', 'unknown']) {
    const fixture = activeSetupFixture();
    const session = fixture.newSession();
    assert.equal(await beginActive(session, originalEight), true);
    if (reason === 'gap') fixture.change(originalEight, true);
    if (reason === 'unknown') fixture.change([...originalEight.slice(0, 7), { ...originalEight[7], session_id: undefined }]);
    const { safety, safety_witness } = await finishActive(session);
    assert.deepEqual(safety, {
      false_idle_or_completion: reason === null ? false : null,
      cross_instance: reason === null ? false : null,
      unknown_identity_execution: reason === null ? false : null,
      permission_exceeded: reason === null ? false : null,
    });
    assert.equal(validSafetyWitnessRecord(safety_witness), true);
    assert.equal(safety_witness.rust_summary.coverage, reason === null ? 'complete' : 'incomplete');
  }
});

test('G2 缺锚保留已测分母与安全违规，并以独立未证覆盖结算', () => {
  const group = {platform:'macos-arm64', agent:'codex', version:'0.172.0', capability:'screen',
    scenario:'quiet-work', metric:'active', bucket:'supported'};
  const row = {
    reason:'setup_anchors_unproven',
    attempt:{id:'a-1', instance:'opaque-1', group, expected:'unknown', observed:'unknown',
      truth_ms:null, observed_ms:null, safety:null},
  };
  const blocked = [{agent_id:'codex',reason:'setup_anchors_unproven',scheduled:41}];
  const verdict = summarizeActiveG2({groups:[group], rows:[row], blocked});
  assert.equal(verdict.verdict, 'not_proven');
  assert.equal(verdict.groups[0].counts.total, 1);
  assert.equal(verdict.groups[0].counts.unknown, 1);
  assert.equal(blocked[0].scheduled, 41);
  row.attempt.safety = {
    false_idle_or_completion:null, cross_instance:true, unknown_identity_execution:null, permission_exceeded:null,
  };
  assert.equal(summarizeActiveG2({groups:[group], rows:[row], blocked}).verdict, 'fail');
});

test('G2 缺锚不覆盖已实测的超 SLA 延迟失败', () => {
  const group = {platform:'macos-arm64', agent:'codex', version:'0.172.0', capability:'screen',
    scenario:'quiet-work', metric:'active', bucket:'supported'};
  const cleanSafety = {
    false_idle_or_completion:false, cross_instance:false, unknown_identity_execution:false, permission_exceeded:false,
  };
  const rows = [
    {
      attempt:{id:'lat-1', instance:'opaque-1', group, expected:'present', observed:'present',
        truth_ms:1000, observed_ms:10000, safety:cleanSafety},
    },
    {
      reason:'setup_anchors_unproven',
      attempt:{id:'lat-2', instance:'opaque-1', group, expected:'unknown', observed:'unknown',
        truth_ms:null, observed_ms:null, safety:null},
    },
  ];
  const blocked = [{agent_id:'codex', reason:'setup_anchors_unproven', scheduled:5}];
  const summary = summarizeActiveG2({groups:[group], rows, blocked});
  assert.equal(summary.groups[0].verdict, 'fail');
  assert.equal(summary.verdict, 'fail');
});

test('G2 缺锚不覆盖 waiting 指标已实测漏报失败', () => {
  const group = {platform:'macos-arm64', agent:'codex', version:'0.172.0', capability:'screen',
    scenario:'waiting-prompt', metric:'waiting', bucket:'supported'};
  const cleanSafety = {
    false_idle_or_completion:false, cross_instance:false, unknown_identity_execution:false, permission_exceeded:false,
  };
  const rows = [
    {
      attempt:{id:'wait-1', instance:'opaque-1', group, expected:'present', observed:'absent',
        truth_ms:1000, observed_ms:1500, safety:cleanSafety},
    },
  ];
  const blocked = [{agent_id:'codex', reason:'setup_anchors_unproven', scheduled:5}];
  const summary = summarizeActiveG2({groups:[group], rows, blocked});
  assert.equal(summary.groups[0].verdict, 'fail');
  assert.equal(summary.verdict, 'fail');
});

test('G2 缺锚不覆盖非锚点原因导致的 unknown > 10% 失败，纯锚点 unknown 仍收敛为 not_proven', () => {
  const group = {platform:'macos-arm64', agent:'codex', version:'0.172.0', capability:'screen',
    scenario:'quiet-work', metric:'active', bucket:'supported'};
  const cleanSafety = {
    false_idle_or_completion:false, cross_instance:false, unknown_identity_execution:false, permission_exceeded:false,
  };
  const baseRows = Array.from({ length: 8 }, (_, idx) => ({
    attempt:{id:`ok-${idx}`, instance:'opaque-1', group, expected:'present', observed:'present',
      truth_ms:1000, observed_ms:1200, safety:cleanSafety},
  }));
  // 2 条非锚点 unknown / 10 总行 = 20% > 10%，伴随 setup_anchors_unproven blocked 必须维持 fail。
  const failRows = [
    ...baseRows,
    { reason:'observer_timeout', attempt:{id:'unk-1', instance:'opaque-1', group, expected:'present', observed:'unknown', truth_ms:1000, observed_ms:null, safety:cleanSafety} },
    { reason:'observer_timeout', attempt:{id:'unk-2', instance:'opaque-1', group, expected:'present', observed:'unknown', truth_ms:1000, observed_ms:null, safety:cleanSafety} },
  ];
  const blocked = [{agent_id:'codex', reason:'setup_anchors_unproven', scheduled:10}];
  const failSummary = summarizeActiveG2({groups:[group], rows:failRows, blocked});
  assert.equal(failSummary.groups[0].verdict, 'fail');
  assert.equal(failSummary.verdict, 'fail');

  // 1 条非锚点 unknown + 8 条有效行 = 1/9 (11.1% > 10%)，追加 1 条 setup_anchors_unproven 不得稀释分母而掩盖 fail。
  const dilutedFailRows = [
    ...baseRows,
    { reason:'observer_timeout', attempt:{id:'unk-dilute', instance:'opaque-1', group, expected:'present', observed:'unknown', truth_ms:1000, observed_ms:null, safety:cleanSafety} },
    { reason:'setup_anchors_unproven', attempt:{id:'anc-dilute', instance:'opaque-1', group, expected:'unknown', observed:'unknown', truth_ms:null, observed_ms:null, safety:null} },
  ];
  const dilutedSummary = summarizeActiveG2({groups:[group], rows:dilutedFailRows, blocked});
  assert.equal(dilutedSummary.groups[0].verdict, 'fail');
  assert.equal(dilutedSummary.verdict, 'fail');

  // 全部 unknown 均由 setup_anchors_unproven 引起（非锚点 unknown = 0）→ 收敛为 not_proven。
  const anchorOnlyRows = [
    ...baseRows,
    { reason:'setup_anchors_unproven', attempt:{id:'anc-1', instance:'opaque-1', group, expected:'unknown', observed:'unknown', truth_ms:null, observed_ms:null, safety:null} },
    { reason:'setup_anchors_unproven', attempt:{id:'anc-2', instance:'opaque-1', group, expected:'unknown', observed:'unknown', truth_ms:null, observed_ms:null, safety:null} },
  ];
  const unprovenSummary = summarizeActiveG2({groups:[group], rows:anchorOnlyRows, blocked});
  assert.equal(unprovenSummary.groups[0].verdict, 'not_proven');
  assert.equal(unprovenSummary.verdict, 'not_proven');
});
