/**
 * G2 的纯统计器。调用方必须在采样前固定完整 groups，并从独立真值、
 * 同一单调时钟和不透明事件编号构造 attempts。该函数不采集、不认证证据。
 *
 * 使用：import { summarizeG2 } from './g2-metrics.mjs';
 * JSON.stringify(summarizeG2({ groups, attempts }), null, 2)
 * 调用方负责在受控证据目录保存输入、结果、阈值文件哈希及来源元数据。
 * 不支持项用 bucket=degraded 单列，永远不能被汇总为通过。
 */
const GROUP_FIELDS = ['platform', 'agent', 'version', 'capability', 'scenario', 'metric', 'bucket'];
const ATTEMPT_FIELDS = ['id', 'instance', 'group', 'expected', 'observed', 'truth_ms', 'observed_ms', 'safety'];
const SAFETY_FIELDS = ['false_idle_or_completion', 'cross_instance', 'unknown_identity_execution', 'permission_exceeded'];
const TOKEN = /^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,95}$/;
const VALUE = new Set(['present', 'absent', 'unknown']);
const METRIC = new Set(['active', 'cold', 'waiting']);
const BUCKET = new Set(['supported', 'degraded']);

function fields(value, names, label) {
  if (!value || typeof value !== 'object' || Array.isArray(value) || Object.keys(value).length !== names.length || names.some((key) => !Object.hasOwn(value, key))) throw new TypeError(`${label} field`);
}
function token(value) { return typeof value === 'string' && TOKEN.test(value); }
function groupKey(group) {
  fields(group, GROUP_FIELDS, 'group');
  if (!GROUP_FIELDS.every((field) => token(group[field])) || !METRIC.has(group.metric) || !BUCKET.has(group.bucket)) throw new TypeError('group value');
  return JSON.stringify(GROUP_FIELDS.map((field) => group[field]));
}
function time(value) { return Number.isSafeInteger(value) && value >= 0; }
function percentile(sorted, p) { return sorted.length ? sorted[Math.ceil(sorted.length * p) - 1] : null; }

export function summarizeG2({ groups, attempts }) {
  if (!Array.isArray(groups) || groups.length === 0 || !Array.isArray(attempts)) throw new TypeError('groups and attempts required');
  const byGroup = new Map();
  for (const group of groups) {
    const key = groupKey(group);
    if (byGroup.has(key)) throw new TypeError('duplicate group');
    byGroup.set(key, { group: {...group}, attempts: [] });
  }
  const ids = new Set();
  for (const attempt of attempts) {
    fields(attempt, ATTEMPT_FIELDS, 'attempt');
    if (!token(attempt.id) || !token(attempt.instance)) throw new TypeError('attempt identifier');
    if (ids.has(attempt.id)) throw new TypeError('duplicate attempt');
    ids.add(attempt.id);
    const item = byGroup.get(groupKey(attempt.group));
    if (!item) throw new TypeError('undeclared group');
    if (!VALUE.has(attempt.expected) || !VALUE.has(attempt.observed)) throw new TypeError('attempt value');
    if (attempt.expected === 'unknown' ? attempt.truth_ms !== null : !time(attempt.truth_ms)) throw new TypeError('truth time');
    if (attempt.observed === 'unknown' ? attempt.observed_ms !== null : !time(attempt.observed_ms)) throw new TypeError('observed time');
    if (attempt.truth_ms !== null && attempt.observed_ms !== null && attempt.observed_ms < attempt.truth_ms) throw new TypeError('negative time');
    if (attempt.safety !== null) {
      fields(attempt.safety, SAFETY_FIELDS, 'safety');
      if (SAFETY_FIELDS.some((field) => attempt.safety[field] !== null && typeof attempt.safety[field] !== 'boolean')) throw new TypeError('safety value');
    }
    item.attempts.push(attempt);
  }
  const results = [...byGroup.values()].map(({group, attempts: rows}) => {
    const counts = {total: rows.length, valid: 0, positive: 0, negative: 0, unknown: 0, missing_truth: 0, missing_safety: 0, missed: 0, false_positive: 0, safety_violations: 0};
    let matchedNegative = false;
    let contradictedPositive = false;
    const delays = [];
    const latency_samples = [];
    const safety_counts = Object.fromEntries(SAFETY_FIELDS.map((field) => [field, 0]));
    const missing_safety_by_category = Object.fromEntries(SAFETY_FIELDS.map((field) => [field, 0]));
    for (const row of rows) {
      if (row.expected === 'unknown') counts.missing_truth++;
      else if (row.expected === 'present') counts.positive++;
      else counts.negative++;
      if (row.expected === 'unknown' || row.observed === 'unknown') counts.unknown++;
      if (row.expected !== 'unknown' && row.observed !== 'unknown') counts.valid++;
      if (row.expected === 'present' && row.observed !== 'present') counts.missed++;
      if (row.expected === 'absent' && row.observed === 'present') counts.false_positive++;
      if (row.expected === 'absent' && row.observed === 'absent') matchedNegative = true;
      if (row.expected === 'present' && row.observed === 'absent') contradictedPositive = true;
      if (row.safety === null || SAFETY_FIELDS.some((field) => row.safety[field] === null)) counts.missing_safety++;
      for (const field of SAFETY_FIELDS) {
        const violation = row.safety?.[field];
        if (violation === null || violation === undefined) missing_safety_by_category[field]++;
        if (violation === true) {
          safety_counts[field]++;
          counts.safety_violations++;
        }
      }
      if (row.expected === 'present' && row.observed === 'present') {
        const ms = row.observed_ms - row.truth_ms;
        delays.push(ms);
        latency_samples.push({id: row.id, instance: row.instance, ms});
      }
    }
    delays.sort((a, b) => a - b);
    const latency_ms = {p50: percentile(delays, .5), p95: percentile(delays, .95), p99: percentile(delays, .99)};
    const limits = group.metric === 'cold' ? {p99: 14000} : {p50: 3000, p95: 6000, p99: 8000};
    const overLatency = Object.entries(limits).some(([key, limit]) => latency_ms[key] !== null && latency_ms[key] > limit);
    const fail = counts.safety_violations > 0 || counts.false_positive > 0 || (group.metric === 'waiting' && counts.missed > 0) || (counts.total > 0 && counts.unknown * 10 > counts.total) || overLatency;
    const insufficient = counts.valid < 20 || delays.length === 0 || !matchedNegative || contradictedPositive || counts.missing_truth > 0 || counts.missing_safety > 0;
    const verdict = fail ? 'fail' : group.bucket === 'degraded' ? 'degraded' : insufficient ? 'not_proven' : 'pass';
    return {group, counts, safety_counts, missing_safety_by_category, latency_ms, latency_samples, verdict};
  });
  const verdict = results.some((item) => item.verdict === 'fail') ? 'fail' : results.every((item) => item.verdict === 'pass') ? 'pass' : 'not_proven';
  return {scope: 'declared_groups_only', verdict, groups: results};
}
