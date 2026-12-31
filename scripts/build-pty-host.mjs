// macOS 独立 PTY 宿主（kaya-pty-host）构建、签名、校验与哈希清单生成脚本。
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  chmodSync, closeSync, constants, copyFileSync, fstatSync, lstatSync, mkdirSync,
  openSync, readFileSync, realpathSync, rmSync, writeFileSync,
} from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import {
  assertObserverDeveloperIdSignature,
  canReuseDebugObserverArtifact,
  compiledDigest,
  developerIdRequirementArg,
  finalizeObserverArtifact,
  machoExecutableSlices,
  observerManifest,
  readBundleEntry,
  resolveObserverRustup,
} from './build-agent-observer.mjs';

const repo = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const CRATE_MANIFEST = 'crates/kaya-pty-host/Cargo.toml';
const WORKSPACE_MANIFEST = 'Cargo.toml';
const BINARY_NAME = 'kaya-pty-host';

function parseSectionVersion(tomlText, sectionName) {
  let inSection = false;
  for (const line of tomlText.split(/\r?\n/)) {
    const header = /^\s*\[([^\]]+)\]\s*$/.exec(line);
    if (header) {
      inSection = header[1].trim() === sectionName;
      continue;
    }
    if (!inSection) continue;
    const explicit = /^\s*version\s*=\s*"([^"]+)"\s*(?:#.*)?$/.exec(line);
    if (explicit) return { kind: 'explicit', value: explicit[1] };
    if (/^\s*version\.workspace\s*=\s*true\s*(?:#.*)?$/.test(line)) {
      return { kind: 'workspace' };
    }
  }
  return null;
}

/**
 * 读取 kaya-pty-host crate 版本：支持 `[package] version = "x.y.z"` 或
 * `version.workspace = true` 继承根 `Cargo.toml` 的 `[workspace.package] version`。
 * 同样受 build.rs 字符形态闸约束，构建期显式拒绝 pre-release / build metadata。
 */
export function ptyHostCrateVersion(crateToml, workspaceToml = '') {
  const pkg = parseSectionVersion(crateToml, 'package');
  let version = null;
  if (pkg?.kind === 'explicit') {
    version = pkg.value;
  } else if (pkg?.kind === 'workspace') {
    const ws = parseSectionVersion(workspaceToml, 'workspace.package');
    if (ws?.kind === 'explicit') version = ws.value;
  }
  if (!version) throw new Error('pty_host_crate_version_unavailable');
  if (!/^\d+(?:\.\d+)+$/.test(version)) {
    throw new Error(`pty_host_crate_version_unsupported: ${version}`);
  }
  return version;
}

export function ptyHostManifest({ version, binary = BINARY_NAME, sha256 }) {
  return observerManifest({ version, binary, sha256 });
}

export function isMacOsPtyHostTarget({ platform = process.platform, target = '', universal = false } = {}) {
  const isWindows = !universal && (target ? target.includes('windows') : platform === 'win32');
  return platform === 'darwin' && !isWindows && (!target || target.includes('apple-darwin'));
}

export function signReleasePtyHost({
  repoRoot,
  source,
  output,
  expectedSha256,
  env = process.env,
  run = spawnSync,
}) {
  const version = ptyHostCrateVersion(
    readFileSync(resolve(repoRoot, CRATE_MANIFEST), 'utf8'),
    readFileSync(resolve(repoRoot, WORKSPACE_MANIFEST), 'utf8'),
  );
  const fd = openSync(source, constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0) | (constants.O_NONBLOCK ?? 0));
  let bytes;
  try {
    const stat = fstatSync(fd);
    if (!stat.isFile() || stat.nlink !== 1) throw new Error('pty_host_unsigned_file_invalid');
    bytes = readFileSync(fd);
  } finally {
    closeSync(fd);
  }
  if (createHash('sha256').update(bytes).digest('hex') !== expectedSha256) {
    throw new Error('pty_host_unsigned_hash_mismatch');
  }
  const binaryPath = resolve(output, BINARY_NAME);
  mkdirSync(output, { recursive: true });
  writeFileSync(binaryPath, bytes, { mode: 0o700, flag: 'wx' });
  try {
    const arches = run('lipo', ['-archs', binaryPath], { encoding: 'utf8' });
    if (arches.status !== 0 || arches.stdout?.trim().split(/\s+/).sort().join(' ') !== 'arm64 x86_64') {
      throw new Error('pty_host_unsigned_arch_mismatch');
    }
    return finalizeObserverArtifact({
      output,
      binary: BINARY_NAME,
      version,
      sign: true,
      requireDeveloperId: true,
      env,
      run,
    });
  } catch (error) {
    rmSync(binaryPath, { force: true });
    throw error;
  }
}

export function verifyPtyHostBundle({
  appRoot,
  repoRoot = repo,
  expectedTeam = process.env.KAYA_SIGNING_TEAM_ID,
  expectedSha256,
  unsignedAppHandoff = false,
  requireUniversalApp = false,
  run = spawnSync,
}) {
  const contents = resolve(appRoot, 'Contents');
  const resources = resolve(contents, 'Resources');
  const output = resolve(resources, 'pty-host');
  if (requireUniversalApp && !/^[A-Z0-9]{10}$/.test(expectedTeam || '')) {
    throw new Error('pty_host_signing_team_unavailable');
  }
  for (const directory of [contents, resources, resolve(contents, 'MacOS'), output]) {
    if (!lstatSync(directory, { throwIfNoEntry: false })?.isDirectory()) {
      throw new Error('pty_host_bundle_directory_invalid');
    }
  }
  let manifest;
  try {
    manifest = JSON.parse(readBundleEntry(resolve(output, 'manifest.json'), 'pty_host_bundled_manifest_invalid'));
  } catch {
    throw new Error('pty_host_bundled_manifest_invalid');
  }
  const expectedVersion = ptyHostCrateVersion(
    readFileSync(resolve(repoRoot, CRATE_MANIFEST), 'utf8'),
    readFileSync(resolve(repoRoot, WORKSPACE_MANIFEST), 'utf8'),
  );
  if (
    manifest?.schema_version !== 1
    || manifest.version !== expectedVersion
    || manifest.binary !== BINARY_NAME
    || typeof manifest.sha256 !== 'string'
    || !/^[a-f0-9]{64}$/.test(manifest.sha256)
  ) {
    throw new Error('pty_host_bundled_manifest_invalid');
  }
  const binaryPath = resolve(output, manifest.binary);
  const sha256 = createHash('sha256')
    .update(readBundleEntry(binaryPath, 'pty_host_bundled_helper_unavailable'))
    .digest('hex');
  if (sha256 !== manifest.sha256 || (expectedSha256 !== undefined && sha256 !== expectedSha256)) {
    throw new Error('pty_host_bundled_hash_mismatch');
  }
  const plist = readBundleEntry(resolve(appRoot, 'Contents', 'Info.plist'), 'pty_host_bundled_info_plist_unavailable').toString('utf8');
  const executable = /<key>CFBundleExecutable<\/key>\s*<string>([^<]+)<\/string>/.exec(plist)?.[1];
  if (!executable || executable.includes('/') || executable.includes('\\')) {
    throw new Error('pty_host_bundled_executable_invalid');
  }
  const mainBytes = readBundleEntry(resolve(appRoot, 'Contents', 'MacOS', executable), 'pty_host_bundled_executable_unavailable');
  const slices = machoExecutableSlices(mainBytes);
  if (requireUniversalApp && slices.length !== 2) throw new Error('pty_host_universal_app_required');
  for (const slice of slices) {
    if (compiledDigest(slice, '__kaya_pty') !== manifest.sha256) {
      throw new Error('pty_host_compiled_hash_mismatch');
    }
  }
  const args = ['--verify', '--strict', '--all-architectures', '--verbose=2'];
  if (expectedTeam !== undefined) args.push('-R', developerIdRequirementArg(expectedTeam));
  function verifySignature(path, kind) {
    const verified = run('codesign', [...args, path], { stdio: 'inherit' });
    if (verified.error || verified.status !== 0) throw new Error(`${kind}_codesign_verification_failed`);
    const inspected = run('codesign', ['-dv', '--verbose=4', path], { encoding: 'utf8' });
    if (inspected.error || inspected.status !== 0) throw new Error(`${kind}_codesign_inspection_failed`);
    assertObserverDeveloperIdSignature(`${inspected.stdout || ''}\n${inspected.stderr || ''}`, expectedTeam);
  }
  verifySignature(binaryPath, 'pty_host');
  if (requireUniversalApp && !unsignedAppHandoff) verifySignature(appRoot, 'app');
  return sha256;
}

export function buildPtyHost({
  repoRoot = repo,
  output = resolve(repoRoot, 'src-tauri/resources/pty-host'),
  unsignedRelease = false,
  argv = process.argv,
  env = process.env,
  platform = process.platform,
  run = spawnSync,
} = {}) {
  const target = env.TAURI_ENV_TARGET_TRIPLE || '';
  const debug = argv.includes('--debug');
  const universal = unsignedRelease || argv.includes('--universal') || target === 'universal-apple-darwin';
  const requireDeveloperId = argv.includes('--require-developer-id');
  if (!isMacOsPtyHostTarget({ platform, target, universal })) {
    if (universal || requireDeveloperId || unsignedRelease) {
      throw new Error('pty_host_macos_required');
    }
    return null;
  }
  const version = ptyHostCrateVersion(
    readFileSync(resolve(repoRoot, CRATE_MANIFEST), 'utf8'),
    readFileSync(resolve(repoRoot, WORKSPACE_MANIFEST), 'utf8'),
  );
  const targets = universal ? ['aarch64-apple-darwin', 'x86_64-apple-darwin'] : [target];
  const channel = /channel\s*=\s*"([^"]+)"/.exec(readFileSync(resolve(repoRoot, 'rust-toolchain.toml'), 'utf8'))?.[1];
  if (!channel) throw new Error('pty_host_toolchain_unavailable');
  const rustup = resolveObserverRustup({ env, platform, run });
  const fallbackEnv = { ...env, RUSTUP_TOOLCHAIN: channel };
  if (!rustup) {
    const compiler = run('rustc', ['--version'], { cwd: repoRoot, env: fallbackEnv, encoding: 'utf8' });
    if (!compiler.stdout?.startsWith(`rustc ${channel} `)) throw new Error('pty_host_toolchain_mismatch');
  }
  for (const buildTarget of targets) {
    const args = ['build', '-p', 'kaya-pty-host', '--bin', BINARY_NAME];
    if (!debug) args.push('--release', '--locked');
    if (buildTarget) args.push('--target', buildTarget);
    const built = rustup
      ? run(rustup, ['run', channel, 'cargo', ...args], { cwd: repoRoot, env, stdio: 'inherit' })
      : run('cargo', args, { cwd: repoRoot, env: fallbackEnv, stdio: 'inherit' });
    if (built.error || built.status !== 0) process.exit(built.status || 1);
  }
  const targetRoot = resolve(repoRoot, env.CARGO_TARGET_DIR || 'target');
  const sources = targets.map(buildTarget => resolve(targetRoot, ...(buildTarget ? [buildTarget] : []), debug ? 'debug' : 'release', BINARY_NAME));
  const signIdentity = env.APPLE_SIGNING_IDENTITY?.trim() || '';
  const debugStampPath = debug && !universal && !requireDeveloperId && !unsignedRelease
    ? resolve(dirname(sources[0]), '.kaya-pty-host-staged.json')
    : null;
  if (debugStampPath && canReuseDebugObserverArtifact({
    sourcePath: sources[0],
    output,
    binary: BINARY_NAME,
    version,
    sign: true,
    signIdentity,
    stampPath: debugStampPath,
    run,
  })) {
    return null;
  }
  mkdirSync(output, { recursive: true });
  const stagedBinary = resolve(output, BINARY_NAME);
  // 始终先 unlink 再写入新 inode，避免 macOS 覆写正在运行的 draining daemon vnode 触发 CS SIGKILL 或穿透符号链接。
  rmSync(stagedBinary, { force: true });
  if (universal) {
    const combined = run('lipo', ['-create', ...sources, '-output', stagedBinary], { stdio: 'inherit' });
    if (combined.error || combined.status !== 0) process.exit(combined.status || 1);
  } else {
    copyFileSync(sources[0], stagedBinary);
  }
  chmodSync(stagedBinary, 0o700);
  if (unsignedRelease) return null;
  let stagedSha256;
  try {
    stagedSha256 = finalizeObserverArtifact({
      output,
      binary: BINARY_NAME,
      version,
      sign: true,
      requireDeveloperId,
      env,
      run,
    });
  } catch (error) {
    rmSync(stagedBinary, { force: true });
    throw error;
  }
  if (debugStampPath) {
    const sourceSha256 = createHash('sha256').update(readFileSync(sources[0])).digest('hex');
    writeFileSync(debugStampPath, `${JSON.stringify({
      version,
      binary: BINARY_NAME,
      sign_identity: signIdentity,
      source_sha256: sourceSha256,
      staged_sha256: stagedSha256,
    })}\n`);
  }
  return stagedSha256;
}

function main([action, ...args]) {
  if (action === '--build-unsigned') {
    const [repoRoot, output] = args;
    if (args.length !== 2) throw new Error('usage: --build-unsigned REPO_ROOT OUTPUT_DIR');
    buildPtyHost({ repoRoot, output, unsignedRelease: true });
  } else if (action === '--sign-release') {
    const [repoRoot, source, output, expectedSha256] = args;
    if (args.length !== 4) throw new Error('usage: --sign-release DATA_ROOT UNSIGNED_BINARY OUTPUT_DIR SHA256');
    signReleasePtyHost({ repoRoot, source, output, expectedSha256 });
  } else {
    buildPtyHost();
  }
}

const invokedDirectly = (() => {
  const entry = process.argv[1];
  if (typeof entry !== 'string') return false;
  try {
    if (import.meta.url === pathToFileURL(resolve(entry)).href) return true;
    return realpathSync(fileURLToPath(import.meta.url)) === realpathSync(resolve(entry));
  } catch {
    return false;
  }
})();
if (invokedDirectly) main(process.argv.slice(2));
