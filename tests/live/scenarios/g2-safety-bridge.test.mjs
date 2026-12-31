import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { validRustSafetySummary, validUiSafetySummary } from './g2-safety-schema.mjs';

const source = readFileSync(new URL('./verify-scope.mjs', import.meta.url), 'utf8').replace(/^import .*;\s*$/gm, '');
const handle = '00000000-0000-4000-8000-000000000001';
const binding = { pane_id: 'pane-1', agent_id: 'codex', generation: '10:100', session_id: 'session-1' };

function cleanRustSummary() {
  return {
    version: 'g2_safety_window_v1',
    mode: 'active_target',
    coverage: 'complete',
    incomplete_reason: null,
    epoch: 'epoch-1',
    start_revision: '1',
    end_revision: '3',
    frames: 2,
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
    gateway_cli_requests: 0,
  };
}

function loadBridge({ invokeResult } = {}) {
  const win = {};
  const uiCalls = [];
  const invokeCalls = [];
  const probe = {
    begin: (s) => { uiCalls.push(['begin', s]); return handle; },
    finish: (h) => { uiCalls.push(['finish', h]); return { coverage: 'observed_dom_only', commits: [{ state: 'running', offset_ms: 0 }] }; },
    cancel: (h) => { uiCalls.push(['cancel', h]); return true; },
  };
  const invoke = async (cmd, args) => {
    invokeCalls.push([cmd, args]);
    if (invokeResult) return invokeResult(cmd, args);
    if (cmd === 'verify_g2_safety_begin') return handle;
    if (cmd === 'verify_g2_safety_mark_truth') return true;
    if (cmd === 'verify_g2_safety_finish') return cleanRustSummary();
    if (cmd === 'verify_g2_safety_cancel') return true;
    throw new Error('unexpected_ipc');
  };
  const names = [
    'window', 'document', 'invoke', 'createUiWindowProbe',
    'validRustSafetySummary', 'validUiSafetySummary',
    'getRunningAgent', 'useStore', 'findPaneById',
    'localObservationFor', 'usesObservationFeed',
    'subscribeNativeObservation', 'subscribeRunningAgents', 'mainStateForProjection',
  ];
  const fn = new Function(...names, `${source}\nreturn window.__verifyReadOnly`);
  const read = fn(
    win, {}, invoke, () => probe,
    validRustSafetySummary, validUiSafetySummary,
    ...Array(8).fill(() => {}),
  );
  return { read, uiCalls, invokeCalls };
}

test('ui_window_begin/finish/cancel enforce closed shapes and reject unknown keys', async () => {
  const { read, uiCalls } = loadBridge();
  const req = { operation: 'ui_window_begin', pane_id: 'pane-1', agent: 'codex', generation: '10:100', session_id: 'session-1' };
  assert.deepEqual(await read(req), { ok: true, value: handle });
  assert.deepEqual(await read({ ...req, marker: 'bad' }), { ok: false, code: 'read_only_rejected' });
  assert.deepEqual(await read({ operation: 'ui_window_finish', attempt_id: handle }), {
    ok: true,
    value: { coverage: 'observed_dom_only', commits: [{ state: 'running', offset_ms: 0 }] },
  });
  assert.deepEqual(await read({ operation: 'ui_window_cancel', attempt_id: handle }), { ok: true, value: true });
  assert.deepEqual(await read({ operation: 'ui_window_finish', attempt_id: 'not-uuid' }), { ok: false, code: 'read_only_rejected' });
  assert.equal(uiCalls.length, 3);
});

test('g2_safety_begin/mark_truth/finish/cancel enforce strict schema and validate Rust summary DTO', async () => {
  const { read, invokeCalls } = loadBridge();
  assert.deepEqual(await read({
    operation: 'g2_safety_begin',
    safety_mode: 'active_target',
    agent: 'codex',
    target: binding,
    expected_all: [binding],
    idle_check_armed: false,
  }), { ok: true, value: handle });
  // active_target with null target must be rejected
  assert.deepEqual(await read({
    operation: 'g2_safety_begin',
    safety_mode: 'active_target',
    agent: 'codex',
    target: null,
    expected_all: [],
    idle_check_armed: false,
  }), { ok: false, code: 'read_only_rejected' });
  // cold_positive with null target is allowed
  assert.deepEqual(await read({
    operation: 'g2_safety_begin',
    safety_mode: 'cold_positive',
    agent: 'kimi-code',
    target: null,
    expected_all: [],
    idle_check_armed: true,
  }), { ok: true, value: handle });
  assert.deepEqual(await read({
    operation: 'g2_safety_mark_truth',
    attempt_id: handle,
    truth_active: true,
  }), { ok: true, value: true });
  const finished = await read({
    operation: 'g2_safety_finish',
    attempt_id: handle,
    target: null,
  });
  assert.equal(finished.ok, true);
  assert.equal(finished.value.coverage, 'complete');
  assert.deepEqual(await read({
    operation: 'g2_safety_cancel',
    attempt_id: handle,
  }), { ok: true, value: true });
  assert.equal(invokeCalls.length, 5);
});

test('g2_safety_finish rejects malformed Rust safety summary', async () => {
  const { read } = loadBridge({
    invokeResult: async () => ({ version: 'g2_safety_window_v1', bad: true }),
  });
  assert.deepEqual(await read({
    operation: 'g2_safety_finish',
    attempt_id: handle,
    target: null,
  }), { ok: false, code: 'read_only_failed' });
});

test('setup freeze IPC only accepts eight bindings and a boolean receipt', async () => {
  const bindings = ['codex','codex','kimi-code','kimi-code','claude-code','claude-code','opencode','opencode']
    .map((agent_id,i)=>({pane_id:`pane-${i}`,agent_id,generation:`30:${i}`,session_id:`session-${i}`}));
  const {read,invokeCalls} = loadBridge({invokeResult:() => true});
  const request = {operation:'g2_safety_freeze_setup',expected_all:bindings};
  assert.deepEqual(await read({...request,expected_all:bindings.slice(0,7)}), {ok:false,code:'read_only_rejected'});
  assert.deepEqual(await read({...request,agent:'codex'}), {ok:false,code:'read_only_rejected'});
  assert.equal(invokeCalls.length,0);
  assert.deepEqual(await read(request), {ok:true,value:true});
  assert.deepEqual(invokeCalls,[['verify_g2_safety_freeze_setup',{expected_all:bindings}]]);
});
