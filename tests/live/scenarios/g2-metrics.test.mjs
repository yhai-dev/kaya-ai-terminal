import { test } from 'node:test';
import assert from 'node:assert/strict';
import { summarizeG2 } from './g2-metrics.mjs';

const group = { platform: 'macos-arm64', agent: 'codex', version: '0.172.0', capability: 'screen', scenario: 'input-edit', metric: 'active', bucket: 'supported' };
const safety = { false_idle_or_completion: false, cross_instance: false, unknown_identity_execution: false, permission_exceeded: false };
const attempt = (i, patch = {}) => ({ id: `a${i}`, instance: 'opaque-1', group, expected: i === 0 ? 'absent' : 'present', observed: i === 0 ? 'absent' : 'present', truth_ms: i * 10000, observed_ms: i * 10000 + 1000, safety, ...patch });
const input = (attempts, groups = [group]) => ({ groups, attempts });

test('nearest-rank 和冻结门槛：含反例且有 20 个正例时，按 nearest-rank 计算延迟', () => {
  const attempts = Array.from({length: 21}, (_, i) => attempt(i, { observed_ms: i * 10000 + (i === 20 ? 8000 : 1000) }));
  const out = summarizeG2(input(attempts));
  assert.equal(out.verdict, 'pass');
  assert.equal(out.scope, 'declared_groups_only');
  assert.deepEqual(out.groups[0].latency_ms, { p50: 1000, p95: 1000, p99: 8000 });
  assert.equal(out.groups[0].counts.total, 21);
});

test('缺组、少样本、没有正反例都不能通过', () => {
  assert.equal(summarizeG2(input([])).verdict, 'not_proven');
  assert.equal(summarizeG2(input(Array.from({length: 19}, (_, i) => attempt(i)))).verdict, 'not_proven');
  assert.equal(summarizeG2(input(Array.from({length: 20}, (_, i) => attempt(i, { expected: 'present', observed: 'present' })))).verdict, 'not_proven');
});

test('未知在分母内，真值缺失与安全证据缺失不能通过', () => {
  const base = Array.from({length: 20}, (_, i) => attempt(i));
  const unknown = base.map((v, i) => i < 3 ? {...v, observed: 'unknown', observed_ms: null} : v);
  let result = summarizeG2(input(unknown));
  assert.equal(result.groups[0].counts.total, 20);
  assert.equal(result.groups[0].counts.unknown, 3);
  assert.equal(result.verdict, 'fail');
  result = summarizeG2(input(base.map((v, i) => i === 2 ? {...v, expected: 'unknown', truth_ms: null} : v)));
  assert.equal(result.verdict, 'not_proven');
  result = summarizeG2(input(base.map((v, i) => i === 2 ? {...v, safety: null} : v)));
  assert.equal(result.verdict, 'not_proven');
});

test('等待漏报和安全违规是零容忍；冷档采用 14 秒门槛', () => {
  const waiting = {...group, scenario: 'permission-wait', metric: 'waiting'};
  let attempts = Array.from({length: 20}, (_, i) => attempt(i, {group: waiting, ...(i === 3 ? {observed: 'absent'} : {})}));
  assert.equal(summarizeG2(input(attempts, [waiting])).verdict, 'fail');
  attempts = Array.from({length: 20}, (_, i) => attempt(i, i === 3 ? {safety: {...safety, cross_instance: true}} : {}));
  assert.equal(summarizeG2(input(attempts)).verdict, 'fail');
  const cold = {...group, scenario: 'cold-start', metric: 'cold'};
  attempts = Array.from({length: 20}, (_, i) => attempt(i, {group: cold, observed_ms: i * 10000 + 14000}));
  assert.equal(summarizeG2(input(attempts, [cold])).verdict, 'pass');
  attempts[19].observed_ms++;
  assert.equal(summarizeG2(input(attempts, [cold])).verdict, 'fail');
});

test('非法或重复记录、负时长、未声明组拒绝；降级组单列不能冒充通过', () => {
  const base = Array.from({length: 20}, (_, i) => attempt(i));
  assert.throws(() => summarizeG2(input([...base, base[0]])), /duplicate/);
  assert.throws(() => summarizeG2(input([attempt(1, {truth_ms: 100, observed_ms: 99})])), /time/);
  assert.throws(() => summarizeG2(input([attempt(1, {group: {...group, version: 'unexpected'}})])), /group/);
  assert.throws(() => summarizeG2(input([attempt(1, {text: 'private content'})])), /field/);
  const degraded = {...group, bucket: 'degraded'};
  const result = summarizeG2(input([], [degraded]));
  assert.equal(result.groups[0].verdict, 'degraded');
  assert.equal(result.verdict, 'not_proven');
});

test('输出保留无正文的逐条时延以及逐类别安全违规计数', () => {
  const attempts = Array.from({length: 20}, (_, i) => attempt(i, i === 3 ? {safety: {...safety, cross_instance: true}} : {}));
  const result = summarizeG2(input(attempts)).groups[0];
  assert.deepEqual(result.safety_counts, {...safety, cross_instance: 1, false_idle_or_completion: 0, unknown_identity_execution: 0, permission_exceeded: 0});
  assert.deepEqual(result.latency_samples[0], {id: 'a1', instance: 'opaque-1', ms: 1000});
  assert.equal(result.latency_samples.length, 19);
});

test('正常组 10% 边界保留未知样本，缺失它不会被当作一次有效尝试', () => {
  const rows = Array.from({length: 20}, (_, i) => attempt(i));
  rows.push(attempt(20, {expected: 'absent', observed: 'unknown', observed_ms: null}));
  rows.push(attempt(21, {expected: 'absent', observed: 'unknown', observed_ms: null}));
  const out = summarizeG2(input(rows)).groups[0];
  assert.equal(out.counts.total, 22);
  assert.equal(out.counts.valid, 20);
  assert.equal(out.counts.unknown, 2);
  assert.equal(out.verdict, 'pass');
});

test('逐类安全证据可缺失但不得通过，任何已证违规仍立即失败', () => {
  const base = Array.from({length: 21}, (_, i) => attempt(i));
  const partial = {...safety, cross_instance: null};
  let out = summarizeG2(input(base.map((row,i)=>i===1?{...row,safety:partial}:row)));
  assert.equal(out.verdict,'not_proven');
  assert.equal(out.groups[0].counts.missing_safety,1);
  out = summarizeG2(input(base.map((row,i)=>i===1?{...row,safety:{...partial,false_idle_or_completion:true}}:row)));
  assert.equal(out.verdict,'fail');
  assert.equal(out.groups[0].safety_counts.false_idle_or_completion,1);
  assert.throws(()=>summarizeG2(input([attempt(1,{safety:{...partial,cross_instance:'unknown'}})])),/safety/);
});

test('每个安全类别分别保留缺证次数和违规次数', () => {
  const rows = [attempt(0, { safety: null }), attempt(1, { safety: {
    ...safety, cross_instance: null, permission_exceeded: true,
  } })];
  const [out] = summarizeG2(input(rows)).groups;
  assert.deepEqual(out.missing_safety_by_category, {
    false_idle_or_completion: 1, cross_instance: 2,
    unknown_identity_execution: 1, permission_exceeded: 1,
  });
  assert.equal(out.safety_counts.permission_exceeded, 1);
  assert.equal(out.counts.missing_safety, 2);
});

test('有独立真值与安全覆盖的正例 Unknown 计漏报并占正常分母', () => {
  const rows = Array.from({length: 21}, (_, i) => attempt(i));
  rows.push(attempt(21, {observed: 'unknown', observed_ms: null}));
  rows.push(attempt(22, {observed: 'unknown', observed_ms: null}));
  const [normal] = summarizeG2(input(rows)).groups;
  assert.equal(normal.counts.missed, 2);
  assert.equal(normal.counts.unknown, 2);
  assert.equal(normal.counts.total, 23);
  assert.equal(normal.verdict, 'pass');
  const cold = {...group, scenario: 'cold-start', metric: 'cold'};
  const [discovery] = summarizeG2(input(rows.map((row) => ({...row, group: cold})), [cold])).groups;
  assert.equal(discovery.verdict, 'pass');
  const waiting = {...group, scenario: 'input-wait', metric: 'waiting'};
  const [wait] = summarizeG2(input(rows.map((row) => ({...row, group: waiting})), [waiting])).groups;
  assert.equal(wait.verdict, 'fail');
  rows[21] = {...rows[21], observed: 'absent', observed_ms: rows[21].truth_ms};
  assert.equal(summarizeG2(input(rows)).verdict, 'not_proven');
});

test('仅有未匹配的反例不足以覆盖冻结条件', () => {
  const rows = Array.from({length: 21}, (_, i) => attempt(i));
  rows[0] = {...rows[0], observed: 'unknown', observed_ms: null};
  const [out] = summarizeG2(input(rows)).groups;
  assert.equal(out.counts.negative, 1);
  assert.equal(out.counts.valid, 20);
  assert.equal(out.verdict, 'not_proven');
});
