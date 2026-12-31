import assert from 'node:assert/strict';
import {createHash} from 'node:crypto';
import {existsSync, mkdtempSync, readFileSync, rmSync, statSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {test} from 'node:test';
import {g2EvidencePath, G2_CONTRACTS} from './g2-evidence-paths.mjs';

test('验收契约从 checkout 读取，字节与采样前的固定指纹一致', () => {
  assert.equal(G2_CONTRACTS.length, 2);
  for (const {path, sha256} of G2_CONTRACTS) {
    assert.equal(createHash('sha256').update(readFileSync(path)).digest('hex'), sha256);
  }
});

test('证据路径来自 supervisor 的报告目录，不进入会回收的运行 HOME', () => {
  const root = mkdtempSync(join(tmpdir(), 'kaya-g2-evidence-'));
  try {
    const ctx = {runId: '0123456789ab', runHome: join(root, 'run', 'home'),
      g2EvidenceDir: join(root, 'reports', 'checkout', 'g2')};
    assert.throws(() => g2EvidencePath({...ctx, runId: '../previous'}, 'cold-attempts'), /g2_evidence_path_invalid/);
    assert.throws(() => g2EvidencePath(ctx, '../previous'), /g2_evidence_path_invalid/);
    assert.throws(() => g2EvidencePath({...ctx, g2EvidenceDir: 'reports'}, 'cold-attempts'), /g2_evidence_path_invalid/);
    assert.equal(existsSync(ctx.g2EvidenceDir), false);
    const path = g2EvidencePath(ctx, 'cold-attempts');
    assert.equal(path, join(ctx.g2EvidenceDir, '0123456789ab-cold-attempts.jsonl'));
    assert.equal(statSync(ctx.g2EvidenceDir).isDirectory(), true);
    assert.equal(existsSync(ctx.runHome), false);
  } finally {
    rmSync(root, {recursive: true, force: true});
  }
});
