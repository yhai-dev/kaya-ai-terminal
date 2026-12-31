import {mkdirSync} from 'node:fs';
import {isAbsolute, join} from 'node:path';
import {fileURLToPath} from 'node:url';

const contractFiles = new URL('../../fixtures/g2/', import.meta.url);
export const G2_CONTRACTS = Object.freeze([
  Object.freeze({path: fileURLToPath(new URL('measurement-contract.md', contractFiles)),
    sha256: '738354dd9cf306b7595b6762bf27c16bf46988cd8706f2c033498c4ad3dbb150'}),
  Object.freeze({path: fileURLToPath(new URL('measurement-groups.md', contractFiles)),
    sha256: '4a288cf25087b3546c027e46daa8bceaa4ac38da80673b9daae826165ecc23fe'}),
]);

export function g2EvidencePath(ctx, kind) {
  const {runId, g2EvidenceDir} = ctx ?? {};
  if (typeof runId !== 'string' || !/^[a-f0-9]{12}$/.test(runId) ||
      typeof kind !== 'string' || !/^[a-z0-9][a-z0-9-]{0,79}$/.test(kind) ||
      typeof g2EvidenceDir !== 'string' || !isAbsolute(g2EvidenceDir)) {
    throw new Error('g2_evidence_path_invalid');
  }
  mkdirSync(g2EvidenceDir, {recursive: true, mode: 0o700});
  return join(g2EvidenceDir, `${runId}-${kind}.jsonl`);
}
