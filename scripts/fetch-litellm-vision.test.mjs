// fetch-litellm-vision.mjs 蒸馏规则的离线测试(node --test;scripts/ 目录无
// vitest 惯例,node 内置 test runner 零依赖)。
// 覆盖:key 归一化(多段 provider 前缀取尾段)、sample_spec / 非布尔
// supports_vision 跳过、多 provider 撞名 **true 优先**(误杀方向是硬阻断,
// 见脚本头权衡注释)、产物按 key 排序、--check 比对忽略 fetched_at。
import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  normalizeModelKey,
  distillVision,
  renderSnapshot,
  snapshotEqual,
  resolveProxy,
} from './fetch-litellm-vision.mjs';

test('normalizeModelKey:小写 + 取最后一个 "/" 之后的片段', () => {
  assert.equal(normalizeModelKey('gpt-4o'), 'gpt-4o');
  assert.equal(normalizeModelKey('GPT-4O'), 'gpt-4o');
  assert.equal(normalizeModelKey('azure_ai/deepseek-v4-flash'), 'deepseek-v4-flash');
  assert.equal(
    normalizeModelKey('bedrock/ap-northeast-1/deepseek.v3.2'),
    'deepseek.v3.2',
  );
  assert.equal(
    normalizeModelKey('fireworks_ai/accounts/fireworks/models/deepseek-v4-flash'),
    'deepseek-v4-flash',
  );
});

test('distillVision:只收严格布尔的 supports_vision,缺失/其它值跳过', () => {
  const out = distillVision({
    'gpt-4o': { supports_vision: true },
    'deepseek-chat': { supports_vision: false },
    'some-model': {}, // 缺失字段
    'string-flag': { supports_vision: 'yes' }, // 非布尔
    sample_spec: { supports_vision: true }, // 顶层样例条目,跳过
    'null-entry': null,
  });
  assert.deepEqual(out, { 'gpt-4o': true, 'deepseek-chat': false });
});

test('distillVision:多 provider 撞同名归一 id 时 true 优先(两个方向都锁死)', () => {
  // false 在前、true 在后:true 必须赢。
  assert.deepEqual(
    distillVision({
      'fireworks_ai/deepseek-v4-flash': { supports_vision: false },
      'deepseek/deepseek-v4-flash': { supports_vision: true },
    }),
    { 'deepseek-v4-flash': true },
  );
  // true 在前、false 在后:true 不许被打回(false 误杀 = 发送被硬阻断)。
  assert.deepEqual(
    distillVision({
      'deepseek/deepseek-v4-flash': { supports_vision: true },
      'fireworks_ai/deepseek-v4-flash': { supports_vision: false },
    }),
    { 'deepseek-v4-flash': true },
  );
  // 全是 false:正常落 false。
  assert.deepEqual(
    distillVision({
      'tencent/deepseek-v4-pro': { supports_vision: false },
      'novita/deepseek/deepseek-v4-pro': { supports_vision: false },
    }),
    { 'deepseek-v4-pro': false },
  );
});

test('renderSnapshot:按 key 排序 + _meta 三字段', () => {
  const text = renderSnapshot(
    { 'z-model': true, 'a-model': false },
    { source: 'https://example/src.json', fetchedAt: '2026-10-03' },
  );
  const doc = JSON.parse(text);
  assert.deepEqual(doc._meta, {
    source: 'https://example/src.json',
    fetched_at: '2026-10-03',
    entries: 2,
  });
  assert.deepEqual(Object.keys(doc.models), ['a-model', 'z-model']);
  assert.ok(text.endsWith('\n'));
});

test('snapshotEqual:忽略 fetched_at,其余逐字段比对', () => {
  const a = renderSnapshot({ m: true }, { fetchedAt: '2026-10-03' });
  const b = renderSnapshot({ m: true }, { fetchedAt: '2026-11-01' });
  assert.ok(snapshotEqual(a, b), '只差 fetched_at 不算漂移');
  const c = renderSnapshot({ m: false }, { fetchedAt: '2026-10-03' });
  assert.ok(!snapshotEqual(a, c), 'models 值变了算漂移');
  const d = renderSnapshot({ m: true, n: true }, { fetchedAt: '2026-10-03' });
  assert.ok(!snapshotEqual(a, d), '条目数变了算漂移');
  assert.ok(!snapshotEqual('not json', a), '坏 JSON 按漂移处理');
});

test('resolveProxy:默认不启用硬编码代理，并按优先级解析显式代理环境变量', () => {
  assert.equal(resolveProxy({}), null);
  assert.equal(resolveProxy({ HTTPS_PROXY: '   ', http_proxy: '' }), null);
  assert.equal(
    resolveProxy({ http_proxy: 'http://proxy-http-lower:8080' }),
    'http://proxy-http-lower:8080',
  );
  assert.equal(
    resolveProxy({
      HTTPS_PROXY: '  http://proxy-https:8080  ',
      HTTP_PROXY: 'http://proxy-http:8080',
    }),
    'http://proxy-https:8080',
  );
  assert.equal(
    resolveProxy({
      KAYA_FETCH_PROXY: '  http://override:9000  ',
      HTTPS_PROXY: 'http://proxy-https:8080',
    }),
    'http://override:9000',
  );
  for (const disable of ['', '   ', 'direct', 'DIRECT', ' none ']) {
    assert.equal(
      resolveProxy({
        KAYA_FETCH_PROXY: disable,
        HTTPS_PROXY: 'http://proxy-https:8080',
      }),
      null,
    );
  }
});
