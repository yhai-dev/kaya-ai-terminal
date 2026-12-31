import { test } from 'node:test';
import assert from 'node:assert/strict';
import { validateG2Setup, anchorG2Feed, summarizeG2Readiness } from './g2-setup.mjs';
import { ALL_SCENARIOS, SCENARIO_TIMEOUTS, resolveSetupScenarios, ensureRunWorkspaceTrust, scenarioUsesFixtureControl } from '../../../scripts/dev-verify.mjs';
import { mkdtempSync, existsSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const versions = {'kimi-code': '2.8.1', codex: '0.172.0', 'claude-code': '2.1.319', opencode: '1.19.5'};
const entries = () => Object.keys(versions).flatMap((agentId) => [0, 1].map((i) => ({agentId, paneId: `${agentId}-${i}`, cwd: '/isolated/work', ready: true, generation: `generation-${agentId}-${i}`})));
test('G2 setup 只接受四家各两个同项目且有不同实例身份的版本锁定 PTY', () => {
  assert.equal(validateG2Setup(entries(), versions, '/isolated/work').ok, true);
  const missing = entries(); missing.pop();
  assert.equal(validateG2Setup(missing, versions, '/isolated/work').ok, false);
  const duplicate = entries(); duplicate[1].paneId = duplicate[0].paneId;
  assert.equal(validateG2Setup(duplicate, versions, '/isolated/work').ok, false);
  const moved = entries(); moved[3].cwd = '/other';
  assert.equal(validateG2Setup(moved, versions, '/isolated/work').ok, false);
  const noIdentity = entries(); noIdentity[0].generation = null;
  assert.equal(validateG2Setup(noIdentity, versions, '/isolated/work').ok, false);
  assert.equal(validateG2Setup(entries(), {...versions, codex: '0.173.0'}, '/isolated/work').ok, false);
});
test('观察锚必须来自同一无缺口帧与精确实例，缺失或换代不能算有效锚', () => {
  const rows = entries();
  const frame = {epoch: 'e1', revision: '4', gap: false, initialized: true, instances: rows.map((r) => ({pane_id: r.paneId, agent_id: r.agentId, generation: r.generation, session_id: `session-${r.paneId}`, activity: 'unknown', turn: 'unknown'}))};
  assert.deepEqual(anchorG2Feed(rows, frame), {anchored: 8, unknown: 8, missing: 0});
  assert.equal(anchorG2Feed(rows, {...frame, gap: true}), null);
  assert.deepEqual(anchorG2Feed(rows, {...frame, instances: frame.instances.slice(1)}), {anchored:7, unknown:8, missing:1});
  const replaced = structuredClone(frame); replaced.instances[0].generation = 'other';
  assert.deepEqual(anchorG2Feed(rows, replaced), {anchored:7, unknown:8, missing:1});
  const shared = structuredClone(frame); shared.instances[1].session_id = shared.instances[0].session_id;
  assert.equal(anchorG2Feed(rows, shared), null);
});
test('原生就绪是独立读数，未知与 running 留在总数中', () => {
  const rows = entries().map((item, i) => ({...item, state: i < 2 ? 'idle' : i < 4 ? 'running' : null}));
  assert.deepEqual(summarizeG2Readiness(rows), {total:8, idle:2, running:2, unknown:4});
});
test('G2 setup 为显式闭集场景并带 boot 与 gateway 前置', () => {
  assert.ok(ALL_SCENARIOS.includes('g2-setup'));
  assert.equal(SCENARIO_TIMEOUTS['g2-setup'], 2400000);
  assert.deepEqual(resolveSetupScenarios(['g2-setup']), ['boot', 'gateway']);
  assert.ok(ALL_SCENARIOS.includes('g2-fixture-probe'));
  assert.deepEqual(resolveSetupScenarios(['g2-fixture-probe']), ['boot', 'gateway', 'g2-setup']);
  assert.ok(ALL_SCENARIOS.includes('g2-sample'));
  assert.deepEqual(resolveSetupScenarios(['g2-sample']), ['boot', 'gateway', 'g2-setup']);
});
test('只有 G2 setup 请求时才创建共同项目目录', () => {
  const home = mkdtempSync(join(tmpdir(), 'g2-trust-'));
  try {
    ensureRunWorkspaceTrust({home});
    assert.equal(existsSync(join(home, 'work')), false);
    ensureRunWorkspaceTrust({home}, {includeWork: true});
    assert.equal(existsSync(join(home, 'work')), true);
  } finally { rmSync(home, {recursive: true, force: true}); }
});

test('input-edit 是带固定 setup 的显式隔离验收场景', () => {
  assert.ok(ALL_SCENARIOS.includes('g2-input-edit'));
  assert.ok(SCENARIO_TIMEOUTS['g2-input-edit'] >= 600000);
  assert.deepEqual(resolveSetupScenarios(['g2-input-edit']), ['boot','gateway','g2-setup']);
});
test('bounded draft diagnostic 显式注册并使用同一 run 写租约',()=>{
 assert.ok(ALL_SCENARIOS.includes('g2-draft-diagnostic'));
 assert.deepEqual(resolveSetupScenarios(['g2-draft-diagnostic']),['boot','gateway','g2-setup']);
});


test('input-edit 需注入受控 fixture 状态，未注入不得开跑',()=>{
 assert.equal(scenarioUsesFixtureControl('g2-input-edit'), true);
 assert.equal(scenarioUsesFixtureControl('g2-setup'), false);
});
