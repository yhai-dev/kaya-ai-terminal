import { verifyObserverBundle } from './build-agent-observer.mjs';

const positional = [];
let requireUniversalApp = false;
let unsignedAppHandoff = false;
for (const arg of process.argv.slice(2)) {
  if (arg === '--require-universal-app') {
    requireUniversalApp = true;
  } else if (arg === '--unsigned-app-handoff') {
    unsignedAppHandoff = true;
  } else if (arg.startsWith('--')) {
    throw new Error(`unknown flag: ${arg}`);
  } else {
    positional.push(arg);
  }
}
const [appRoot, repoRoot, expectedSha256] = positional;
if (!appRoot || positional.length > 3 || (unsignedAppHandoff && !requireUniversalApp)) {
  throw new Error('usage: node scripts/verify-agent-observer-bundle.mjs <app-path> [frozen-repo-root] [expected-signed-sha256] [--require-universal-app [--unsigned-app-handoff]]');
}
const sha256 = verifyObserverBundle({ appRoot, repoRoot, expectedSha256, requireUniversalApp, unsignedAppHandoff });
console.log(`observer bundle signature and SHA-256 verified: ${sha256}`);
