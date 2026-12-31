import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { appendFileSync, chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import {
  assertObserverDeveloperIdSignature,
  finalizeObserverArtifact,
  observerCodesignArgs,
  observerDeveloperIdIdentity,
  verifyObserverBundle,
} from "./build-agent-observer.mjs";

const identity = "Developer ID Application: Example Corp (TESTTEAM01)";
const validDetails = [
  "CodeDirectory v=20500 size=1085 flags=0x10000(runtime) hashes=27+2 location=embedded",
  `Authority=${identity}`,
  "Authority=Developer ID Certification Authority",
  "Timestamp=Nov 15, 2026 at 23:50:00",
  "TeamIdentifier=TESTTEAM01",
  "Runtime Version=26.5.0",
  "",
].join("\n");

test("Release 签名拒绝 ad-hoc 回退并带 hardened runtime 与 secure timestamp", () => {
  assert.throws(
    () => observerCodesignArgs({ binaryPath: "/tmp/helper", identity: "-", requireDeveloperId: true }),
    /observer_developer_id_required/,
  );
  assert.throws(
    () => observerCodesignArgs({ binaryPath: "/tmp/helper", identity: "", requireDeveloperId: true }),
    /observer_developer_id_required/,
  );
  const args = observerCodesignArgs({
    binaryPath: "/tmp/helper",
    identity,
    requireDeveloperId: true,
    keychainPath: "/tmp/kaya-signing.keychain-db",
  });
  assert.deepEqual(args, [
    "--force",
    "--sign",
    identity,
    "--keychain",
    "/tmp/kaya-signing.keychain-db",
    "--options",
    "runtime",
    "--timestamp",
    "/tmp/helper",
  ]);
});

test("Developer ID 自动发现只接受有效签名身份", () => {
  const securityOutput = [
    `  1) 9CDDE3458264E2DA58693335B3D2A1B95228F688 "${identity}"`,
    '  2) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA "Apple Development: Example (ABCDEFGHIJ)"',
    "     2 valid identities found",
    "",
  ].join("\n");
  assert.equal(observerDeveloperIdIdentity(securityOutput), identity);
  assert.throws(() => observerDeveloperIdIdentity("     0 valid identities found\n"), /observer_developer_id_unavailable/);
});

test("签名读回必须同时证明 Developer ID、hardened runtime 与 secure timestamp", () => {
  assert.doesNotThrow(() => assertObserverDeveloperIdSignature(validDetails));
  assert.throws(
    () => assertObserverDeveloperIdSignature(validDetails.replace(`Authority=${identity}\n`, "Signature=adhoc\n")),
    /observer_developer_id_required/,
  );
  assert.throws(
    () => assertObserverDeveloperIdSignature(validDetails.replace("Timestamp=Nov 15, 2026 at 23:50:00", "Timestamp=none")),
    /observer_secure_timestamp_required/,
  );
  assert.throws(
    () => assertObserverDeveloperIdSignature(validDetails.replace("Timestamp=Nov 15, 2026 at 23:50:00\n", "")),
    /observer_secure_timestamp_required/,
  );
  assert.throws(
    () => assertObserverDeveloperIdSignature(validDetails.replace("flags=0x10000(runtime)", "flags=0x0")),
    /observer_hardened_runtime_required/,
  );
});

test("manifest 在最终签名与读回校验之后生成，哈希匹配签名后的字节", () => {
  const output = mkdtempSync(join(tmpdir(), "observer-signing-"));
  const binaryPath = join(output, "kaya-agent-observer");
  const manifestPath = join(output, "manifest.json");
  writeFileSync(binaryPath, "unsigned observer");
  const calls = [];
  const run = (command, args) => {
    calls.push([command, ...args]);
    if (command === "security") {
      assert.ok(args.includes("/tmp/kaya-signing.keychain-db"));
      return { status: 0, stdout: `  1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA "${identity}"\n`, stderr: "" };
    }
    if (args.includes("--sign")) {
      assert.equal(existsSync(manifestPath), false, "codesign 前不得生成 manifest");
      appendFileSync(binaryPath, "\nDeveloper ID signature");
      return { status: 0, stdout: "", stderr: "" };
    }
    if (args.includes("--verify")) return { status: 0, stdout: "", stderr: "" };
    if (args.includes("-dv")) return { status: 0, stdout: "", stderr: validDetails };
    throw new Error(`unexpected command: ${command} ${args.join(" ")}`);
  };
  const sha256 = finalizeObserverArtifact({
    output,
    binary: "kaya-agent-observer",
    version: "0.1.0",
    sign: true,
    requireDeveloperId: true,
    env: { KAYA_SIGNING_KEYCHAIN: "/tmp/kaya-signing.keychain-db" },
    run,
  });
  const signedBytes = readFileSync(binaryPath);
  const expected = createHash("sha256").update(signedBytes).digest("hex");
  assert.equal(sha256, expected);
  assert.equal(JSON.parse(readFileSync(manifestPath, "utf8")).sha256, expected);
  assert.equal(calls.length, 4);
  assert.equal(calls[0][0], "security");
  assert.ok(calls[1].includes("--timestamp"));
  assert.ok(calls[1].includes("--keychain"));
  assert.ok(calls[2].includes("--verify"));
  assert.ok(calls[3].includes("-dv"));
});

function makeMainMachO(sections, cpu = 0x0100000c) {
  const entries = Object.entries(sections);
  const size = 72 + entries.length * 80;
  const data = 32 + size;
  const bytes = Buffer.alloc(data + entries.length * 64);
  bytes.writeUInt32LE(0xfeedfacf, 0);
  bytes.writeUInt32LE(cpu, 4);
  bytes.writeUInt32LE(2, 12);
  bytes.writeUInt32LE(1, 16);
  bytes.writeUInt32LE(size, 20);
  bytes.writeUInt32LE(0x19, 32);
  bytes.writeUInt32LE(size, 36);
  bytes.write("__TEXT", 40);
  bytes.writeBigUInt64LE(BigInt(bytes.length), 80);
  bytes.writeUInt32LE(entries.length, 96);
  for (const [i, [name, digest]] of entries.entries()) {
    const entry = 104 + i * 80;
    bytes.write(name, entry);
    bytes.write("__TEXT", entry + 16);
    bytes.writeBigUInt64LE(64n, entry + 40);
    bytes.writeUInt32LE(data + i * 64, entry + 48);
    bytes.write(digest, data + i * 64);
  }
  return bytes;
}

function makeUniversalMachO(arm, intel) {
  const header = Buffer.alloc(48);
  header.writeUInt32BE(0xcafebabe, 0);
  header.writeUInt32BE(2, 4);
  header.writeUInt32BE(0x0100000c, 8);
  header.writeUInt32BE(header.length, 16);
  header.writeUInt32BE(arm.length, 20);
  header.writeUInt32BE(0x01000007, 28);
  header.writeUInt32BE(header.length + arm.length, 36);
  header.writeUInt32BE(intel.length, 40);
  return Buffer.concat([header, arm, intel]);
}

test("打包后 helper、manifest、主程序内嵌哈希与签名必须一致", () => {
  const cases = {
    valid: undefined,
    tampered: /observer_bundled_hash_mismatch/,
    "compiled-mismatch": /observer_compiled_hash_mismatch/,
    "version-mismatch": /observer_bundled_manifest_invalid/,
    adhoc: /observer_developer_id_required/,
    "no-plist": /observer_bundled_info_plist_unavailable/,
    "plist-unreadable": /observer_bundled_info_plist_unavailable/,
    "binary-plist": /observer_bundled_executable_invalid/,
    "no-helper": /observer_bundled_helper_unavailable/,
    "no-main": /observer_bundled_executable_unavailable/,
    "main-unreadable": /observer_bundled_executable_unavailable/,
  };
  for (const [mode, failure] of Object.entries(cases)) {
    const temp = mkdtempSync(join(tmpdir(), "observer-bundle-"));
    const appRoot = join(temp, "kaya.app");
    const resources = join(appRoot, "Contents", "Resources", "agent-observation");
    const macos = join(appRoot, "Contents", "MacOS");
    mkdirSync(resources, { recursive: true });
    mkdirSync(macos, { recursive: true });
    const bytes = Buffer.from(mode === "tampered" ? "tampered helper" : "signed helper");
    const expected = createHash("sha256").update("signed helper").digest("hex");
    if (mode !== "no-helper") writeFileSync(join(resources, "kaya-agent-observer"), bytes);
    writeFileSync(join(resources, "manifest.json"), JSON.stringify({
      schema_version: 1,
      version: mode === "version-mismatch" ? "9.9.9" : "0.1.0",
      binary: "kaya-agent-observer",
      sha256: expected,
    }));
    const plistPath = join(appRoot, "Contents", "Info.plist");
    if (mode === "plist-unreadable") mkdirSync(plistPath, { recursive: true });
    else if (mode === "binary-plist") writeFileSync(plistPath, Buffer.from([0x62, 0x70, 0x6c, 0x69, 0x73, 0x74, 0x30, 0x30, 0x00, 0xff, 0xfe]));
    else if (mode !== "no-plist") writeFileSync(plistPath, "<?xml version=\"1.0\"?><plist><dict><key>CFBundleExecutable</key><string>kaya</string></dict></plist>");
    const mainPath = join(macos, "kaya");
    if (mode === "main-unreadable") mkdirSync(mainPath, { recursive: true });
    else if (mode !== "no-main") {
      writeFileSync(
        mainPath,
        mode === "compiled-mismatch"
          ? makeMainMachO({ __kaya_obs: "0".repeat(64) })
          : makeUniversalMachO(
              makeMainMachO({ __kaya_obs: expected }, 0x0100000c),
              makeMainMachO({ __kaya_obs: expected }, 0x01000007),
            ),
      );
    }
    const run = (command, args) => {
      if (args.includes("--verify")) {
        const requirement = args[args.indexOf("-R") + 1];
        assert.equal(requirement, '=anchor apple generic and certificate leaf[subject.OU] = "TESTTEAM01" and certificate leaf[field.1.2.840.113635.100.6.1.13] exists');
        if (mode === "valid" && process.platform === "darwin") {
          // 使用系统签名文件验证实际 argv 进入条件求值，并拒绝不匹配的 Team。
          const system = spawnSync("/usr/bin/codesign", [...args.slice(0, -1), "/usr/bin/true"], { encoding: "utf8" });
          assert.ifError(system.error);
          assert.equal(system.status, 3, system.stderr);
          assert.match(system.stderr, /failed to satisfy specified code requirement/);
        }
        return { status: 0, stdout: "", stderr: "" };
      }
      if (args.includes("-dv")) {
        return {
          status: 0,
          stdout: "",
          stderr: mode === "adhoc"
            ? "CodeDirectory v=20500 size=1 flags=0x10002(adhoc,runtime)\nSignature=adhoc\nTeamIdentifier=not set\n"
            : validDetails,
        };
      }
      throw new Error(`unexpected command: ${command}`);
    };
    const verify = () => verifyObserverBundle({ appRoot, expectedTeam: "TESTTEAM01", run });
    if (failure) assert.throws(verify, failure, `${mode} 必须有固定错误码`);
    else assert.equal(verify(), expected);
  }
});

test("universal 主程序只允许双架构 __TEXT,__kaya_obs 均匹配当前 helper 摘要", (t) => {
  const temp = mkdtempSync(join(tmpdir(), "observer-arch-slices-"));
  t.after(() => rmSync(temp, { recursive: true, force: true }));
  const appRoot = join(temp, "kaya.app");
  const resources = join(appRoot, "Contents", "Resources", "agent-observation");
  const macos = join(appRoot, "Contents", "MacOS");
  mkdirSync(resources, { recursive: true });
  mkdirSync(macos, { recursive: true });
  const expected = createHash("sha256").update("signed helper").digest("hex");
  const stale = "f".repeat(64);
  writeFileSync(join(resources, "kaya-agent-observer"), "signed helper");
  writeFileSync(join(resources, "manifest.json"), JSON.stringify({
    schema_version: 1,
    version: "0.1.0",
    binary: "kaya-agent-observer",
    sha256: expected,
  }));
  writeFileSync(join(appRoot, "Contents", "Info.plist"), "<?xml version=\"1.0\"?><plist><dict><key>CFBundleExecutable</key><string>kaya</string></dict></plist>");
  const mainPath = join(macos, "kaya");
  const run = (command, args) => {
    if (args.includes("--verify")) return { status: 0, stdout: "", stderr: "" };
    if (args.includes("-dv")) return { status: 0, stdout: "", stderr: validDetails };
    throw new Error(`unexpected command: ${command}`);
  };

  // thin arm64 与 thin x86_64 各自匹配均通过
  for (const cpu of [0x0100000c, 0x01000007]) {
    writeFileSync(mainPath, makeMainMachO({ __kaya_obs: expected }, cpu));
    assert.equal(verifyObserverBundle({ appRoot, expectedTeam: "TESTTEAM01", run }), expected);
  }

  const verifyRelease = () => verifyObserverBundle({
    appRoot, expectedTeam: "TESTTEAM01", run, requireUniversalApp: true,
  });
  assert.throws(verifyRelease, /observer_universal_app_required/);
  const validSlice = (cpu, extra = {}) => makeMainMachO({ __kaya_obs: expected, ...extra }, cpu);
  const arm = validSlice(0x0100000c);
  const intel = validSlice(0x01000007);
  writeFileSync(mainPath, makeUniversalMachO(arm, intel));
  assert.equal(verifyRelease(), expected);
  const verifyUnsigned = (unsignedAppHandoff, team = "TESTTEAM01") => verifyObserverBundle({
    appRoot, expectedTeam: team, requireUniversalApp: true, unsignedAppHandoff,
    run(command, args) {
      if (args.includes("--verify") && args.at(-1) === appRoot) return { status: 1 };
      return run(command, args);
    },
  });
  assert.throws(() => verifyUnsigned(false), /app_codesign_verification_failed/);
  assert.equal(verifyUnsigned(true), expected);
  assert.throws(() => verifyUnsigned(true, ""), /observer_signing_team_unavailable/);

  for (const resource of ["codex-app-server", "codex-memory-worker"]) {
    const path = join(resources, "..", resource);
    mkdirSync(path);
    assert.throws(verifyRelease, /unexpected_bundled_runtime/);
    rmSync(path, { recursive: true });
    symlinkSync("absent", path);
    assert.throws(verifyRelease, /unexpected_bundled_runtime/);
    rmSync(path);
  }
  for (const section of ["__kaya_sidecar", "__kaya_worker"]) {
    const extra = { [section]: stale };
    writeFileSync(mainPath, makeUniversalMachO(validSlice(0x0100000c, extra), intel));
    assert.throws(verifyRelease, /unexpected_bundled_runtime/);
    writeFileSync(mainPath, makeUniversalMachO(arm, validSlice(0x01000007, extra)));
    assert.throws(verifyRelease, /unexpected_bundled_runtime/);
  }

  // universal 仅 arm64 匹配（x86_64 缺失或陈旧）→ 拒绝
  writeFileSync(
    mainPath,
    makeUniversalMachO(
      makeMainMachO({ __kaya_obs: expected }, 0x0100000c),
      makeMainMachO({}, 0x01000007),
    ),
  );
  assert.throws(
    () => verifyObserverBundle({ appRoot, expectedTeam: "TESTTEAM01", run }),
    /observer_compiled_hash_mismatch/,
  );

  writeFileSync(
    mainPath,
    makeUniversalMachO(
      makeMainMachO({ __kaya_obs: expected }, 0x0100000c),
      makeMainMachO({ __kaya_obs: stale }, 0x01000007),
    ),
  );
  assert.throws(
    () => verifyObserverBundle({ appRoot, expectedTeam: "TESTTEAM01", run }),
    /observer_compiled_hash_mismatch/,
  );

  // universal 仅 x86_64 匹配（arm64 缺失或陈旧）→ 拒绝
  writeFileSync(
    mainPath,
    makeUniversalMachO(
      makeMainMachO({ __kaya_obs: stale }, 0x0100000c),
      makeMainMachO({ __kaya_obs: expected }, 0x01000007),
    ),
  );
  assert.throws(
    () => verifyObserverBundle({ appRoot, expectedTeam: "TESTTEAM01", run }),
    /observer_compiled_hash_mismatch/,
  );

  // 仅在非 __TEXT,__kaya_obs 区域出现明文摘要 → 默认严格模式拒绝
  writeFileSync(mainPath, Buffer.concat([makeMainMachO({}, 0x0100000c), Buffer.from(expected, "ascii")]));
  assert.throws(
    () => verifyObserverBundle({ appRoot, expectedTeam: "TESTTEAM01", run }),
    /observer_compiled_hash_mismatch/,
  );

  // 在通用发布入口仅接受两个切片均包含有效摘要段的产物。
  const mockBin = join(temp, "mock-bin");
  mkdirSync(mockBin, { recursive: true });
  writeFileSync(
    join(mockBin, "codesign"),
    `#!/bin/bash
if [[ "$*" == *"-dv"* ]]; then
  cat <<'EOF' >&2
${validDetails}EOF
fi
exit 0
`,
    { mode: 0o755 },
  );
  const cliRepoRoot = join(temp, "cli-repo");
  mkdirSync(join(cliRepoRoot, "crates/kaya-agent-observer"), { recursive: true });
  writeFileSync(join(cliRepoRoot, "crates/kaya-agent-observer/Cargo.toml"), '[package]\nversion = "0.1.0"\n');
  writeFileSync(mainPath, makeUniversalMachO(arm, intel));
  const cliScript = new URL("./verify-agent-observer-bundle.mjs", import.meta.url).pathname;
  const cliEnv = { ...process.env, PATH: `${mockBin}:${process.env.PATH}`, KAYA_SIGNING_TEAM_ID: "TESTTEAM01" };
  const verifyCli = (...flags) => spawnSync(process.execPath, [cliScript, appRoot, cliRepoRoot, expected, ...flags], {
    env: cliEnv, encoding: "utf8",
  });
  assert.equal(verifyCli("--require-universal-app").status, 0);
  assert.equal(verifyCli("--require-universal-app", "--unsigned-app-handoff").status, 0);
  assert.notEqual(verifyCli("--unsigned-app-handoff").status, 0);
  writeFileSync(mainPath, arm);
  assert.match(verifyCli("--require-universal-app").stderr, /observer_universal_app_required/);
  const unknownFlagCli = spawnSync(
    process.execPath,
    [cliScript, appRoot, cliRepoRoot, expected, "--unknown-flag"],
    { env: cliEnv, encoding: "utf8" },
  );
  assert.notEqual(unknownFlagCli.status, 0);
  assert.match(unknownFlagCli.stderr, /unknown flag: --unknown-flag/);

  // fat 仅有单架构切片 → 拒绝
  const singleFatHeader = Buffer.alloc(28);
  const armOnly = makeMainMachO({ __kaya_obs: expected }, 0x0100000c);
  singleFatHeader.writeUInt32BE(0xcafebabe, 0);
  singleFatHeader.writeUInt32BE(1, 4);
  singleFatHeader.writeUInt32BE(0x0100000c, 8);
  singleFatHeader.writeUInt32BE(28, 16);
  singleFatHeader.writeUInt32BE(armOnly.length, 20);
  writeFileSync(mainPath, Buffer.concat([singleFatHeader, armOnly]));
  assert.throws(
    () => verifyObserverBundle({ appRoot, expectedTeam: "TESTTEAM01", run }),
    /observer_compiled_hash_mismatch/,
  );
});

test("stdin 导入 helper 工具时不进入构建入口", (t) => {
  const tmp = mkdtempSync(join(tmpdir(), "observer-import-"));
  t.after(() => rmSync(tmp, { recursive: true, force: true }));
  const tool = join(tmp, "build-agent-observer.mjs");
  const url = new URL("./build-agent-observer.mjs", import.meta.url);
  copyFileSync(url, tool);
  // 该目录没有 crate，任何误触发都在 cargo 或 codesign 之前失败。
  const result = spawnSync(process.execPath, ["--input-type=module", "-"], {
    cwd: tmp, input: 'import "./build-agent-observer.mjs";', encoding: "utf8",
  });
  assert.equal(result.status, 0, result.stderr);
});

test("unsigned 入口只构建并合并双架构，交付目录只有 helper", { skip: process.platform !== "darwin" }, (t) => {
  const tmp = mkdtempSync(join(tmpdir(), "observer-unsigned-build-"));
  t.after(() => rmSync(tmp, { recursive: true, force: true }));
  const source = join(tmp, "source");
  const crate = join(source, "crates/kaya-agent-observer");
  const output = join(tmp, "output");
  const bin = join(tmp, "bin");
  const calls = join(tmp, "calls");
  const tool = join(tmp, "build-agent-observer.mjs");
  mkdirSync(crate, { recursive: true });
  mkdirSync(bin);
  copyFileSync(new URL("./build-agent-observer.mjs", import.meta.url), tool);
  writeFileSync(join(crate, "Cargo.toml"), '[package]\nversion = "1.2.3"\n');
  writeFileSync(join(source, "rust-toolchain.toml"), '[toolchain]\nchannel = "1.96.0"\n');
  writeFileSync(join(bin, "rustup"), '#!/bin/bash\nset -e\nprintf "%s\\n" "$*" >> "$CALLS"\nfor target in "$@"; do :; done\n'
    + 'out="$CARGO_TARGET_DIR/$target/release"\nmkdir -p "$out"\nprintf "%s" "$target" > "$out/kaya-agent-observer"\n', { mode: 0o755 });
  writeFileSync(join(bin, "lipo"), '#!/bin/bash\n[[ "$1" == -create && "$4" == -output ]] || exit 1\ncat "$2" "$3" > "$5"\n', { mode: 0o755 });
  for (const command of ["codesign", "security"]) {
    writeFileSync(join(bin, command), '#!/bin/bash\nexit 96\n', { mode: 0o755 });
  }
  const result = spawnSync(process.execPath, [tool, "--build-unsigned", source, output], {
    cwd: tmp, encoding: "utf8",
    env: { ...process.env, PATH: bin + ":" + process.env.PATH,
      CARGO_HOME: tmp, CARGO_TARGET_DIR: join(tmp, "target"), CALLS: calls },
  });
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(readFileSync(calls, "utf8").trim().split("\n"), [
    "run 1.96.0 cargo build -p kaya-agent-observer --bin kaya-agent-observer --release --locked --target aarch64-apple-darwin",
    "run 1.96.0 cargo build -p kaya-agent-observer --bin kaya-agent-observer --release --locked --target x86_64-apple-darwin",
  ]);
  assert.equal(readFileSync(join(output, "kaya-agent-observer"), "utf8"), "aarch64-apple-darwinx86_64-apple-darwin");
  assert.equal(existsSync(join(output, "manifest.json")), false);
});

test("发布 signer 只签交接摘要匹配的 universal helper，并从冻结 crate 取版本", async (t) => {
  const { signReleaseObserver } = await import("./build-agent-observer.mjs");
  const tmp = mkdtempSync(join(tmpdir(), "observer-signing-handoff-"));
  t.after(() => rmSync(tmp, { recursive: true, force: true }));
  const repoRoot = join(tmp, "data");
  const crate = join(repoRoot, "crates/kaya-agent-observer");
  const source = join(tmp, "unsigned");
  const output = join(tmp, "signed");
  const binary = join(output, "kaya-agent-observer");
  mkdirSync(crate, { recursive: true });
  writeFileSync(join(crate, "Cargo.toml"), '[package]\nversion = "1.2.3"\n');
  writeFileSync(source, "reviewed helper bytes");
  const expectedSha256 = createHash("sha256").update(readFileSync(source)).digest("hex");
  const calls = [];
  let architectures = "arm64";
  const run = (command, args) => {
    calls.push(command);
    if (command === "lipo") return { status: 0, stdout: architectures };
    assert.equal(command, "codesign");
    if (args.includes("--sign")) appendFileSync(binary, "signed");
    return { status: 0, stderr: validDetails };
  };
  const sign = (sha256) => signReleaseObserver({
    repoRoot, source, output, expectedSha256: sha256, env: { APPLE_SIGNING_IDENTITY: identity }, run,
  });
  assert.throws(() => sign("1".repeat(64)), /observer_unsigned_hash_mismatch/);
  assert.deepEqual(calls, []);
  assert.throws(() => sign(expectedSha256), /observer_unsigned_arch_mismatch/);
  assert.deepEqual(calls, ["lipo"]);
  assert.equal(existsSync(binary), false);
  architectures = "x86_64 arm64";
  const signedSha256 = sign(expectedSha256);
  assert.notEqual(signedSha256, expectedSha256);
  assert.deepEqual(JSON.parse(readFileSync(join(output, "manifest.json"), "utf8")), {
    schema_version: 1, version: "1.2.3", binary: "kaya-agent-observer", sha256: signedSha256,
  });
});

test("强制 Developer ID 时禁止跳过签名", () => {
  const output = mkdtempSync(join(tmpdir(), "observer-unsigned-"));
  writeFileSync(join(output, "kaya-agent-observer"), "unsigned observer");
  assert.throws(
    () => finalizeObserverArtifact({
      output,
      binary: "kaya-agent-observer",
      version: "0.1.0",
      sign: false,
      requireDeveloperId: true,
    }),
    /observer_developer_id_required/,
  );
  assert.equal(existsSync(join(output, "manifest.json")), false);
});

test("签名或 secure timestamp 校验失败时不得生成 manifest", () => {
  for (const failure of ["identity", "sign", "timestamp"]) {
    const output = mkdtempSync(join(tmpdir(), `observer-${failure}-`));
    writeFileSync(join(output, "kaya-agent-observer"), "unsigned observer");
    const run = (command, args) => {
      if (command === "security") return { status: 0, stdout: "     0 valid identities found\n", stderr: "" };
      if (args.includes("--sign")) {
        if (failure === "sign") return { status: 1, stdout: "", stderr: "codesign failed" };
        appendFileSync(join(output, "kaya-agent-observer"), "signed without timestamp");
        return { status: 0, stdout: "", stderr: "" };
      }
      if (args.includes("--verify")) return { status: 0, stdout: "", stderr: "" };
      return { status: 0, stdout: "", stderr: validDetails.replace(/Timestamp=.*\n/, "Timestamp=none\n") };
    };
    assert.throws(
      () => finalizeObserverArtifact({
        output,
        binary: "kaya-agent-observer",
        version: "0.1.0",
        sign: true,
        requireDeveloperId: true,
        env: failure === "identity" ? {} : { APPLE_SIGNING_IDENTITY: identity },
        run,
      }),
      failure === "sign"
        ? /observer_codesign_failed/
        : failure === "identity"
          ? /observer_developer_id_unavailable/
          : /observer_secure_timestamp_required/,
    );
    assert.equal(existsSync(join(output, "manifest.json")), false);
  }
});
