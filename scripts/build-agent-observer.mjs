// 独立 helper 先构建、签名，再生成哈希；manifest 随 GUI 构建内嵌校验。
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  chmodSync, closeSync, constants, copyFileSync, existsSync, fstatSync, lstatSync, mkdirSync,
  openSync, readFileSync, realpathSync, rmSync, writeFileSync,
} from 'node:fs';
import { homedir } from 'node:os';
import { dirname, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const repo = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const CRATE_MANIFEST = 'crates/kaya-agent-observer/Cargo.toml';
const MACHO_64_LE = 0xfeedfacf;
const CPU_TYPE_ARM64 = 0x0100000c;
const CPU_TYPE_X86_64 = 0x01000007;

/**
 * 从 crate manifest 读取 `[package] version`。manifest 的 `version` 必须
 * 与 crate 版本一致（`src-tauri/build.rs` 只校验字符形状，不比对版本，
 * 漂移会静默通过），所以这里直接取值而不是另写一份常量。
 * 不引入 TOML 依赖：只认 `[package]` 段里的裸 `version = "x.y.z"`。
 *
 * 形态闸：`build.rs` 只接受数字与 `.`，pre-release / build metadata 会被
 * 静默跳过 → `KAYA_OBSERVER_VERSION` 缺席 → `helper_artifact()` 返回 None，
 * 观测能力在没有任何构建错误的情况下关闭。所以在写 manifest 前显式拒绝，
 * 让版本形态问题在构建期暴露。
 */
export function observerCrateVersion(tomlText) {
  let inPackage = false;
  for (const line of tomlText.split(/\r?\n/)) {
    const header = /^\s*\[([^\]]+)\]\s*$/.exec(line);
    if (header) {
      inPackage = header[1].trim() === 'package';
      continue;
    }
    if (!inPackage) continue;
    const m = /^\s*version\s*=\s*"([^"]+)"\s*(?:#.*)?$/.exec(line);
    if (m) {
      // `version.workspace = true` 之类继承形态不匹配上面的裸 key，落到这里报缺。
      if (!/^\d+(?:\.\d+)+$/.test(m[1])) {
        throw new Error(`observer_crate_version_unsupported: ${m[1]}`);
      }
      return m[1];
    }
  }
  throw new Error('observer_crate_version_unavailable');
}

/** manifest 内容：唯一版本来源是 crate manifest。 */
export function observerManifest({ version, binary, sha256 }) {
  return JSON.stringify({ schema_version: 1, version, binary, sha256 }) + '\n';
}

export function observerCodesignArgs({ binaryPath, identity, requireDeveloperId, keychainPath }) {
  if (requireDeveloperId && (!identity || identity === '-')) throw new Error('observer_developer_id_required');
  const args = ['--force', '--sign', identity || '-'];
  if (keychainPath) args.push('--keychain', keychainPath);
  args.push('--options', 'runtime');
  if (requireDeveloperId) args.push('--timestamp');
  args.push(binaryPath);
  return args;
}

export function observerDeveloperIdIdentity(securityOutput) {
  const match = /"(Developer ID Application: [^"]+)"/.exec(securityOutput);
  if (!match) throw new Error('observer_developer_id_unavailable');
  return match[1];
}

export function developerIdTeam(identity) {
  return /\(([A-Z0-9]{10})\)$/.exec(identity)?.[1];
}

export function developerIdRequirementArg(team) {
  if (!/^[A-Z0-9]{10}$/.test(team)) throw new Error('observer_signing_team_unavailable');
  // codesign -R 以 "=" 区分内联条件与 requirement 文件。
  return `=anchor apple generic and certificate leaf[subject.OU] = "${team}" and certificate leaf[field.1.2.840.113635.100.6.1.13] exists`;
}

export function assertObserverDeveloperIdSignature(details, expectedTeam) {
  if (!/^Authority=Developer ID Application: .+$/m.test(details) || /^Signature=adhoc$/m.test(details)) {
    throw new Error('observer_developer_id_required');
  }
  const timestamp = /^Timestamp=(.*)$/m.exec(details)?.[1]?.trim();
  if (!timestamp || timestamp === 'none') throw new Error('observer_secure_timestamp_required');
  if (!/^CodeDirectory .*flags=[^\n]*\bruntime\b/m.test(details)) {
    throw new Error('observer_hardened_runtime_required');
  }
  const teams = [...details.matchAll(/^TeamIdentifier=([A-Z0-9]{10})$/gm)].map((row) => row[1]);
  if (teams.length !== 1 || (expectedTeam !== undefined && teams[0] !== expectedTeam)) {
    throw new Error('observer_signing_team_mismatch');
  }
}

export function finalizeObserverArtifact({
  output,
  binary,
  version,
  sign,
  requireDeveloperId,
  env = process.env,
  run = spawnSync,
}) {
  const binaryPath = resolve(output, binary);
  if (requireDeveloperId && !sign) throw new Error('observer_developer_id_required');
  if (sign) {
    let identity = env.APPLE_SIGNING_IDENTITY?.trim() || '';
    if (requireDeveloperId && !identity) {
      const args = ['find-identity', '-v', '-p', 'codesigning'];
      if (env.KAYA_SIGNING_KEYCHAIN) args.push(env.KAYA_SIGNING_KEYCHAIN);
      const found = run('security', args, { encoding: 'utf8' });
      if (found.error || found.status !== 0) throw new Error('observer_developer_id_unavailable');
      identity = observerDeveloperIdIdentity(`${found.stdout || ''}\n${found.stderr || ''}`);
    }
    const signed = run('codesign', observerCodesignArgs({
      binaryPath,
      identity,
      requireDeveloperId,
      keychainPath: env.KAYA_SIGNING_KEYCHAIN,
    }), { stdio: 'inherit' });
    if (signed.error || signed.status !== 0) throw new Error('observer_codesign_failed');
    if (requireDeveloperId) {
      const verified = run('codesign', ['--verify', '--strict', '--verbose=2', binaryPath], { stdio: 'inherit' });
      if (verified.error || verified.status !== 0) throw new Error('observer_codesign_verification_failed');
      const inspected = run('codesign', ['-dv', '--verbose=4', binaryPath], { encoding: 'utf8' });
      if (inspected.error || inspected.status !== 0) throw new Error('observer_codesign_inspection_failed');
      const team = env.KAYA_SIGNING_TEAM_ID || developerIdTeam(identity);
      if (!team) throw new Error('observer_signing_team_unavailable');
      assertObserverDeveloperIdSignature(`${inspected.stdout || ''}\n${inspected.stderr || ''}`, team);
    }
  }
  const sha256 = createHash('sha256').update(readFileSync(binaryPath)).digest('hex');
  writeFileSync(resolve(output, 'manifest.json'), observerManifest({ version, binary, sha256 }));
  return sha256;
}

// 签名 runner 只读交接的 helper 字节和冻结 crate 版本，不运行构建工具。
export function signReleaseObserver({ repoRoot, source, output, expectedSha256, env = process.env, run = spawnSync }) {
  const version = observerCrateVersion(readFileSync(resolve(repoRoot, CRATE_MANIFEST), 'utf8'));
  const fd = openSync(source, constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0) | (constants.O_NONBLOCK ?? 0));
  let bytes;
  try {
    const stat = fstatSync(fd);
    if (!stat.isFile() || stat.nlink !== 1) throw new Error('observer_unsigned_file_invalid');
    bytes = readFileSync(fd);
  } finally {
    closeSync(fd);
  }
  if (createHash('sha256').update(bytes).digest('hex') !== expectedSha256) {
    throw new Error('observer_unsigned_hash_mismatch');
  }

  const binary = 'kaya-agent-observer';
  const binaryPath = resolve(output, binary);
  mkdirSync(output, { recursive: true });
  writeFileSync(binaryPath, bytes, { mode: 0o700, flag: 'wx' });
  try {
    const arches = run('lipo', ['-archs', binaryPath], { encoding: 'utf8' });
    if (arches.status !== 0 || arches.stdout?.trim().split(/\s+/).sort().join(' ') !== 'arm64 x86_64') {
      throw new Error('observer_unsigned_arch_mismatch');
    }
    return finalizeObserverArtifact({ output, binary, version, sign: true, requireDeveloperId: true, env, run });
  } catch (error) {
    rmSync(binaryPath, { force: true });
    throw error;
  }
}

/**
 * 读取 bundle 内的关键文件；缺失、不可读或类型不符一律映射到固定错误码。
 * 原始 ENOENT / EISDIR 会随路径散落进日志，既不可诊断也不稳定。
 */
export function readBundleEntry(path, code) {
  try {
    const fd = openSync(path, constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0) | (constants.O_NONBLOCK ?? 0));
    try {
      if (!fstatSync(fd).isFile()) throw new Error(code);
      return readFileSync(fd);
    } finally {
      closeSync(fd);
    }
  } catch {
    throw new Error(code);
  }
}

export function machoExecutableSlices(bytes) {
  const invalid = () => { throw new Error('observer_compiled_hash_mismatch'); };
  if (bytes.length < 8) return invalid();
  if (bytes.readUInt32LE(0) === MACHO_64_LE) {
    const cpu = bytes.readUInt32LE(4);
    if (cpu !== CPU_TYPE_ARM64 && cpu !== CPU_TYPE_X86_64) return invalid();
    return [bytes];
  }
  const magic = bytes.readUInt32BE(0);
  if (magic !== 0xcafebabe && magic !== 0xcafebabf) return invalid();
  const entries = bytes.readUInt32BE(4);
  const fat64 = magic === 0xcafebabf;
  const width = fat64 ? 32 : 20;
  const headerEnd = 8 + entries * width;
  if (entries < 1 || entries > 32 || headerEnd > bytes.length) return invalid();
  const ranges = [];
  const byCpu = new Map();
  for (let i = 0; i < entries; i += 1) {
    const index = 8 + i * width;
    const cpu = bytes.readUInt32BE(index);
    const offset = fat64 ? Number(bytes.readBigUInt64BE(index + 8)) : bytes.readUInt32BE(index + 8);
    const size = fat64 ? Number(bytes.readBigUInt64BE(index + 16)) : bytes.readUInt32BE(index + 12);
    const end = offset + size;
    if (
      !Number.isSafeInteger(offset)
      || !Number.isSafeInteger(size)
      || size < 8
      || offset < headerEnd
      || end > bytes.length
      || ranges.some(([left, right]) => left < end && offset < right)
    ) {
      return invalid();
    }
    ranges.push([offset, end]);
    if ((cpu !== CPU_TYPE_ARM64 && cpu !== CPU_TYPE_X86_64) || byCpu.has(cpu)) {
      return invalid();
    }
    const slice = bytes.subarray(offset, end);
    if (slice.readUInt32LE(0) !== MACHO_64_LE || slice.readUInt32LE(4) !== cpu) {
      return invalid();
    }
    byCpu.set(cpu, slice);
  }
  if (!byCpu.has(CPU_TYPE_ARM64) || !byCpu.has(CPU_TYPE_X86_64)) {
    return invalid();
  }
  return [byCpu.get(CPU_TYPE_ARM64), byCpu.get(CPU_TYPE_X86_64)];
}

export function compiledDigest(slice, section) {
  if (slice.length < 32 || slice.readUInt32LE(12) !== 2) return null;
  const count = slice.readUInt32LE(16);
  const commandsEnd = 32 + slice.readUInt32LE(20);
  if (commandsEnd > slice.length || count > (commandsEnd - 32) / 8) return null;
  const name = (offset) => slice.toString('latin1', offset, offset + 16).split('\0', 1)[0];
  let digest = null;
  let command = 32;
  for (let i = 0; i < count; i += 1) {
    if (command + 8 > commandsEnd) return null;
    const size = slice.readUInt32LE(command + 4);
    if (size < 8 || command + size > commandsEnd) return null;
    if (slice.readUInt32LE(command) === 0x19) { // LC_SEGMENT_64
      if (size < 72) return null;
      const sections = slice.readUInt32LE(command + 64);
      if (sections > (size - 72) / 80) return null;
      if (name(command + 8) === '__TEXT') {
        const fileStart = slice.readBigUInt64LE(command + 40);
        const fileEnd = fileStart + slice.readBigUInt64LE(command + 48);
        for (let j = 0; j < sections; j += 1) {
          const entry = command + 72 + j * 80;
          if (['__kaya_sidecar', '__kaya_worker'].includes(name(entry))) {
            throw new Error('unexpected_bundled_runtime');
          }
          if (name(entry) !== section || name(entry + 16) !== '__TEXT') continue;
          const offset = slice.readUInt32LE(entry + 48);
          if (
            digest !== null
            || slice.readBigUInt64LE(entry + 40) !== 64n
            || offset < commandsEnd
            || offset + 64 > slice.length
            || BigInt(offset) < fileStart
            || BigInt(offset + 64) > fileEnd
          ) {
            return null;
          }
          digest = slice.toString('latin1', offset, offset + 64);
        }
      }
    }
    command += size;
  }
  return command === commandsEnd ? digest : null;
}

export function verifyObserverBundle({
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
  const output = resolve(resources, 'agent-observation');
  if (requireUniversalApp && !/^[A-Z0-9]{10}$/.test(expectedTeam || '')) {
    throw new Error('observer_signing_team_unavailable');
  }
  for (const directory of [contents, resources, resolve(contents, 'MacOS'), output]) {
    if (!lstatSync(directory, { throwIfNoEntry: false })?.isDirectory()) {
      throw new Error('observer_bundle_directory_invalid');
    }
  }
  // 复用旧构建目录时，残留的私有程序、清单和悬空链接都不能进入成品。
  for (const name of ['codex-app-server', 'codex-memory-worker']) {
    if (lstatSync(resolve(resources, name), { throwIfNoEntry: false })) {
      throw new Error('unexpected_bundled_runtime');
    }
  }
  let manifest;
  try {
    manifest = JSON.parse(readBundleEntry(resolve(output, 'manifest.json'), 'observer_bundled_manifest_invalid'));
  } catch {
    throw new Error('observer_bundled_manifest_invalid');
  }
  const expectedVersion = observerCrateVersion(readFileSync(resolve(repoRoot, CRATE_MANIFEST), 'utf8'));
  if (manifest?.schema_version !== 1 || manifest.version !== expectedVersion || manifest.binary !== 'kaya-agent-observer' || typeof manifest.sha256 !== 'string' || !/^[a-f0-9]{64}$/.test(manifest.sha256)) {
    throw new Error('observer_bundled_manifest_invalid');
  }
  const binaryPath = resolve(output, manifest.binary);
  const sha256 = createHash('sha256').update(readBundleEntry(binaryPath, 'observer_bundled_helper_unavailable')).digest('hex');
  if (sha256 !== manifest.sha256 || (expectedSha256 !== undefined && sha256 !== expectedSha256)) {
    throw new Error('observer_bundled_hash_mismatch');
  }
  const plist = readBundleEntry(resolve(appRoot, 'Contents', 'Info.plist'), 'observer_bundled_info_plist_unavailable').toString('utf8');
  const executable = /<key>CFBundleExecutable<\/key>\s*<string>([^<]+)<\/string>/.exec(plist)?.[1];
  if (!executable || executable.includes('/') || executable.includes('\\')) {
    throw new Error('observer_bundled_executable_invalid');
  }
  const mainBytes = readBundleEntry(resolve(appRoot, 'Contents', 'MacOS', executable), 'observer_bundled_executable_unavailable');
  const slices = machoExecutableSlices(mainBytes);
  if (requireUniversalApp && slices.length !== 2) throw new Error('observer_universal_app_required');
  for (const slice of slices) {
    if (compiledDigest(slice, '__kaya_obs') !== manifest.sha256) {
      throw new Error('observer_compiled_hash_mismatch');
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
  verifySignature(binaryPath, 'observer');
  // Terminal 交接时主应用尚未签名，Deploy 在主应用签名后复用同一入口核对 Team。
  if (requireUniversalApp && !unsignedAppHandoff) verifySignature(appRoot, 'app');
  return sha256;
}

export function canReuseDebugObserverArtifact({
  sourcePath,
  output,
  binary,
  version,
  sign,
  signIdentity = '',
  stampPath,
  run = spawnSync,
}) {
  try {
    const stagedBinaryPath = resolve(output, binary);
    const manifestPath = resolve(output, 'manifest.json');
    if (
      !existsSync(sourcePath)
      || !existsSync(stagedBinaryPath)
      || !existsSync(manifestPath)
      || !existsSync(stampPath)
    ) {
      return false;
    }
    const stamp = JSON.parse(readFileSync(stampPath, 'utf8'));
    const manifest = JSON.parse(readFileSync(manifestPath, 'utf8'));
    if (!stamp || typeof stamp !== 'object' || !manifest || typeof manifest !== 'object') {
      return false;
    }
    if (
      stamp.version !== version
      || stamp.binary !== binary
      || stamp.sign_identity !== signIdentity
      || manifest.schema_version !== 1
      || manifest.version !== version
      || manifest.binary !== binary
      || typeof manifest.sha256 !== 'string'
      || !/^[a-f0-9]{64}$/.test(manifest.sha256)
      || stamp.staged_sha256 !== manifest.sha256
    ) {
      return false;
    }
    const sourceSha256 = createHash('sha256').update(readFileSync(sourcePath)).digest('hex');
    if (sourceSha256 !== stamp.source_sha256) {
      return false;
    }
    const stagedSha256 = createHash('sha256').update(readFileSync(stagedBinaryPath)).digest('hex');
    if (stagedSha256 !== manifest.sha256) {
      return false;
    }
    if (sign) {
      const verified = run('codesign', ['--verify', '--strict', stagedBinaryPath], { stdio: 'ignore' });
      if (verified?.error || verified?.status !== 0) {
        return false;
      }
    }
    return true;
  } catch {
    return false;
  }
}

export function resolveObserverRustup({
  env = process.env,
  homeDir = homedir(),
  platform = process.platform,
  run = spawnSync,
  fileExists = existsSync,
} = {}) {
  const binary = platform === 'win32' ? 'rustup.exe' : 'rustup';
  const cargoHomeRustup = resolve(env.CARGO_HOME || resolve(homeDir, '.cargo'), 'bin', binary);
  if (fileExists(cargoHomeRustup)) return cargoHomeRustup;
  const onPath = run(binary, ['--version'], { env, encoding: 'utf8' });
  if (!onPath?.error && onPath?.status === 0) return binary;
  return null;
}

function buildObserver({
  repoRoot = repo, output = resolve(repoRoot, 'src-tauri/resources/agent-observation'), unsignedRelease = false,
} = {}) {
  const target = process.env.TAURI_ENV_TARGET_TRIPLE || '';
  const debug = process.argv.includes('--debug');
  const universal = unsignedRelease || process.argv.includes('--universal') || target === 'universal-apple-darwin';
  const requireDeveloperId = process.argv.includes('--require-developer-id');
  if (universal && process.platform !== 'darwin') throw new Error('observer_universal_requires_macos');
  const version = observerCrateVersion(readFileSync(resolve(repoRoot, CRATE_MANIFEST), 'utf8'));
  const targets = universal ? ['aarch64-apple-darwin', 'x86_64-apple-darwin'] : [target];
  const channel = /channel\s*=\s*"([^"]+)"/.exec(readFileSync(resolve(repoRoot, 'rust-toolchain.toml'), 'utf8'))?.[1];
  if (!channel) throw new Error('observer_toolchain_unavailable');
  const rustup = resolveObserverRustup();
  const fallbackEnv = { ...process.env, RUSTUP_TOOLCHAIN: channel };
  if (!rustup) {
    const compiler = spawnSync('rustc', ['--version'], { cwd: repoRoot, env: fallbackEnv, encoding: 'utf8' });
    if (!compiler.stdout?.startsWith(`rustc ${channel} `)) throw new Error('observer_toolchain_mismatch');
  }
  for (const buildTarget of targets) {
    const args = ['build', '-p', 'kaya-agent-observer', '--bin', 'kaya-agent-observer'];
    if (!debug) args.push('--release', '--locked');
    if (buildTarget) args.push('--target', buildTarget);
    const built = rustup
      ? spawnSync(rustup, ['run', channel, 'cargo', ...args], { cwd: repoRoot, stdio: 'inherit' })
      : spawnSync('cargo', args, { cwd: repoRoot, env: fallbackEnv, stdio: 'inherit' });
    if (built.status !== 0) process.exit(built.status || 1);
  }
  const isWindows = !universal && (target ? target.includes('windows') : process.platform === 'win32');
  if (requireDeveloperId && (process.platform !== 'darwin' || isWindows)) {
    throw new Error('observer_developer_id_requires_macos');
  }
  const binary = `kaya-agent-observer${isWindows ? '.exe' : ''}`;
  const targetRoot = resolve(repoRoot, process.env.CARGO_TARGET_DIR || 'target');
  const sources = targets.map(buildTarget => resolve(targetRoot, ...(buildTarget ? [buildTarget] : []), debug ? 'debug' : 'release', binary));
  const sign = process.platform === 'darwin' && !isWindows;
  const signIdentity = process.env.APPLE_SIGNING_IDENTITY?.trim() || '';
  const debugStampPath = debug && !universal && !requireDeveloperId && !unsignedRelease
    ? resolve(dirname(sources[0]), '.kaya-agent-observer-staged.json')
    : null;
  if (debugStampPath && canReuseDebugObserverArtifact({
    sourcePath: sources[0],
    output,
    binary,
    version,
    sign,
    signIdentity,
    stampPath: debugStampPath,
  })) {
    return;
  }
  mkdirSync(output, { recursive: true });
  if (universal) {
    const combined = spawnSync('lipo', ['-create', ...sources, '-output', resolve(output, binary)], { stdio: 'inherit' });
    if (combined.status !== 0) process.exit(combined.status || 1);
  } else copyFileSync(sources[0], resolve(output, binary));
  chmodSync(resolve(output, binary), 0o700);
  if (unsignedRelease) return;
  const stagedSha256 = finalizeObserverArtifact({
    output,
    binary,
    version,
    sign,
    requireDeveloperId,
  });
  if (debugStampPath) {
    const sourceSha256 = createHash('sha256').update(readFileSync(sources[0])).digest('hex');
    writeFileSync(debugStampPath, `${JSON.stringify({
      version,
      binary,
      sign_identity: signIdentity,
      source_sha256: sourceSha256,
      staged_sha256: stagedSha256,
    })}\n`);
  }
}

function main([action, ...args]) {
  if (action === '--build-unsigned') {
    const [repoRoot, output] = args;
    if (args.length !== 2) throw new Error('usage: --build-unsigned REPO_ROOT OUTPUT_DIR');
    buildObserver({ repoRoot, output, unsignedRelease: true });
  } else if (action === '--sign-release') {
    const [repoRoot, source, output, expectedSha256] = args;
    if (args.length !== 4) throw new Error('usage: --sign-release DATA_ROOT UNSIGNED_BINARY OUTPUT_DIR SHA256');
    signReleaseObserver({ repoRoot, source, output, expectedSha256 });
  } else {
    buildObserver();
  }
}

// 构建入口以 `node scripts/build-agent-observer.mjs` 直跑；被测试 import
// 时只做导出（读 crate 版本 / 拼 manifest），不触发 cargo 构建。
// URL 相等或 realpath 相等都可确认直跑，覆盖相对路径和符号链接。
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
