// 手动隔离回归：先编译 test-only example，再验证真实 Wry 退出等待回收。
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { mkdtempSync, rmSync, statSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

const args = process.argv.slice(2);
const eventLoopOnly = args.length === 1 && args[0] === '--event-loop-only';
if (args.length && !eventLoopOnly) throw new Error('unknown exit verification mode');
if (process.platform !== 'darwin') throw new Error('real exit regression requires macOS');
const sidecar = eventLoopOnly ? null : process.env.KAYA_EXIT_TEST_SIDECAR;
if (!eventLoopOnly && (!sidecar || !statSync(sidecar, { throwIfNoEntry: false })?.isFile())) {
  throw new Error('sidecar verification requires KAYA_EXIT_TEST_SIDECAR');
}
if (process.env.KAYA_EXIT_USE_PREBUILT !== '1') {
  const build = spawnSync('cargo', ['build', '-p', 'kaya', '--example', 'codex-exit-reclaim', '--features', 'isolated-test'], { stdio: 'inherit' });
  assert.equal(build.status, 0, 'isolated exit example must build');
}
const home = mkdtempSync(join(tmpdir(), 'kaya-exit-reclaim-'));
let launched = false;
let exited = false;
let output = '';
let child;
let releaseTimer;
function within(promise, ms) {
  let timer;
  const expired = new Promise((resolve) => { timer = setTimeout(() => resolve(null), ms); });
  return Promise.race([promise, expired]).finally(() => clearTimeout(timer));
}

try {
  const executable = resolve(process.env.CARGO_TARGET_DIR || 'target', 'debug/examples/codex-exit-reclaim');
  child = spawn(executable, [], {
    env: {
      HOME: home,
      TMPDIR: home,
      PATH: process.env.PATH || '/usr/bin:/bin',
      ...(sidecar && { KAYA_EXIT_TEST_SIDECAR: resolve(sidecar) }),
    },
    stdio: ['pipe', 'pipe', 'pipe'],
  });
  let errors = '';
  let released = false;
  child.once('spawn', () => { launched = true; });
  child.stdin.on('error', () => {});
  const done = new Promise((resolveDone, reject) => {
    child.once('error', reject);
    child.once('close', (code, signal) => {
      exited = true;
      resolveDone({ code, signal });
    });
  });
  const release = () => {
    if (!child.stdin.destroyed && !child.stdin.writableEnded) child.stdin.end('release\n');
  };
  child.stderr.setEncoding('utf8').on('data', (chunk) => { errors += chunk; });
  child.stdout.setEncoding('utf8').on('data', (chunk) => {
    output += chunk;
    if (!released && output.includes('shutdown-waiting\n')) {
      released = true;
      releaseTimer = setTimeout(release, 4_250);
    }
  });
  const outcome = await within(done, 20_000);
  if (!outcome) {
    // 唤醒仍拥有 sidecar 句柄的宿主，等其自行收尾。超时不能用杀宿主替代回收证明。
    release();
    await within(done, 10_000);
    throw new Error('real event loop timed out');
  }
  const { code, signal } = outcome;
  assert.equal(code, 0, `exit ${code}/${signal}: ${errors}\n${output}`);
  assert.match(errors, /exit shutdown: timed out waiting; reclamation unknown, still waiting/);
  if (sidecar) assert.doesNotMatch(errors, /process tree reclamation unconfirmed/);
  const marks = [
    'shutdown-waiting',
    'shutdown-completed',
    ...(sidecar ? ['sidecar-reaped'] : []),
    'exit-requested',
    'exit-event',
    'loop-returned',
  ];
  const positions = marks.map((mark) => output.indexOf(`${mark}\n`));
  assert.ok(positions.every((position) => position >= 0), `missing exit markers: ${output}`);
  assert.ok(positions.every((position, i) => i === 0 || positions[i - 1] < position), `wrong exit ordering: ${output}`);
  console.log(sidecar ? 'real Wry exit reaped the verified sidecar' : 'real Wry exit waited for shutdown and completed');
} finally {
  clearTimeout(releaseTimer);
  if (!launched || (exited && (eventLoopOnly || output.includes('sidecar-reaped\n')))) {
    rmSync(home, { recursive: true, force: true });
  } else {
    console.error(`process reclamation unconfirmed; retained isolated directory ${home}`);
    child?.unref();
    child?.stdout.destroy();
    child?.stderr.destroy();
  }
}
