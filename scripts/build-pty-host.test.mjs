import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { existsSync, linkSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  buildPtyHost,
  isMacOsPtyHostTarget,
  ptyHostCrateVersion,
  ptyHostManifest,
  signReleasePtyHost,
  verifyPtyHostBundle,
} from "./build-pty-host.mjs";

const root = fileURLToPath(new URL("..", import.meta.url));
const crateManifestPath = join(root, "crates/kaya-pty-host/Cargo.toml");
const workspaceManifestPath = join(root, "Cargo.toml");

function makeMachoSlice(cpuType, sectionName, payload64) {
  const headerSize = 32;
  const segCmdSize = 72 + 80;
  const dataOffset = headerSize + segCmdSize;
  const buf = Buffer.alloc(dataOffset + payload64.length);
  // mach_header_64 (little endian): magic, cputype, cpusubtype, filetype(MH_EXECUTE=2), ncmds=1, sizeofcmds
  buf.writeUInt32LE(0xfeedfacf, 0);
  buf.writeUInt32LE(cpuType, 4);
  buf.writeUInt32LE(0, 8);
  buf.writeUInt32LE(2, 12);
  buf.writeUInt32LE(1, 16);
  buf.writeUInt32LE(segCmdSize, 20);
  // LC_SEGMENT_64 (0x19)
  const cmd = 32;
  buf.writeUInt32LE(0x19, cmd);
  buf.writeUInt32LE(segCmdSize, cmd + 4);
  buf.write("__TEXT", cmd + 8, "latin1");
  buf.writeBigUInt64LE(BigInt(0), cmd + 40); // fileoff
  buf.writeBigUInt64LE(BigInt(buf.length), cmd + 48); // filesize
  buf.writeUInt32LE(1, cmd + 64); // nsects
  // section_64
  const sect = cmd + 72;
  buf.write(sectionName, sect, "latin1");
  buf.write("__TEXT", sect + 16, "latin1");
  buf.writeBigUInt64LE(BigInt(payload64.length), sect + 40);
  buf.writeUInt32LE(dataOffset, sect + 48);
  buf.write(payload64, dataOffset, "latin1");
  return buf;
}

function makeUniversalMacho(arm64Slice, x64Slice) {
  const headerSize = 8 + 2 * 20;
  const off1 = headerSize;
  const off2 = off1 + arm64Slice.length;
  const buf = Buffer.alloc(off2 + x64Slice.length);
  buf.writeUInt32BE(0xcafebabe, 0);
  buf.writeUInt32BE(2, 4);
  buf.writeUInt32BE(0x0100000c, 8);
  buf.writeUInt32BE(off1, 16);
  buf.writeUInt32BE(arm64Slice.length, 20);
  buf.writeUInt32BE(0x01000007, 28);
  buf.writeUInt32BE(off2, 36);
  buf.writeUInt32BE(x64Slice.length, 40);
  arm64Slice.copy(buf, off1);
  x64Slice.copy(buf, off2);
  return buf;
}

test("ptyHostCrateVersion 从真实 crate + workspace manifest 解析纯数字点分版本", () => {
  const version = ptyHostCrateVersion(
    readFileSync(crateManifestPath, "utf8"),
    readFileSync(workspaceManifestPath, "utf8"),
  );
  assert.match(version, /^\d+\.\d+\.\d+$/);
});

test("ptyHostCrateVersion 支持显式版本、workspace 继承，并拒绝 pre-release 与缺失", () => {
  assert.equal(
    ptyHostCrateVersion('[package]\nname = "kaya-pty-host"\nversion = "2.3.4" # comment\n'),
    "2.3.4",
  );
  assert.equal(
    ptyHostCrateVersion(
      '[package]\nname = "kaya-pty-host"\nversion.workspace = true\n',
      '[workspace.package]\nversion = "1.5.0"\n',
    ),
    "1.5.0",
  );
  assert.throws(
    () => ptyHostCrateVersion('[package]\nversion = "1.0.0-rc.1"\n'),
    /pty_host_crate_version_unsupported/,
  );
  assert.throws(
    () => ptyHostCrateVersion('[package]\nversion.workspace = true\n', ""),
    /pty_host_crate_version_unavailable/,
  );
});

test("ptyHostManifest 生成 schema_version=1 清单且以换行结尾", () => {
  const sha = "a".repeat(64);
  const text = ptyHostManifest({ version: "1.2.0", sha256: sha });
  assert.ok(text.endsWith("\n"));
  assert.deepEqual(JSON.parse(text), {
    schema_version: 1,
    version: "1.2.0",
    binary: "kaya-pty-host",
    sha256: sha,
  });
});

test("非 macOS 目标普通构建安全跳过，显式 release/universal/developer-id 参数 fail-closed", () => {
  assert.equal(isMacOsPtyHostTarget({ platform: "win32", target: "" }), false);
  assert.equal(isMacOsPtyHostTarget({ platform: "linux", target: "" }), false);
  assert.equal(isMacOsPtyHostTarget({ platform: "darwin", target: "x86_64-pc-windows-msvc" }), false);
  assert.equal(isMacOsPtyHostTarget({ platform: "darwin", target: "aarch64-apple-darwin" }), true);

  assert.equal(
    buildPtyHost({ platform: "win32", argv: ["node", "build-pty-host.mjs", "--debug"], env: {} }),
    null,
  );
  assert.throws(
    () => buildPtyHost({ platform: "linux", argv: ["node", "build-pty-host.mjs", "--universal"], env: {} }),
    /pty_host_macos_required/,
  );
  assert.throws(
    () => buildPtyHost({ platform: "win32", argv: ["node", "build-pty-host.mjs"], unsignedRelease: true, env: {} }),
    /pty_host_macos_required/,
  );
  assert.throws(
    () => buildPtyHost({ platform: "linux", argv: ["node", "build-pty-host.mjs", "--require-developer-id"], env: {} }),
    /pty_host_macos_required/,
  );
});

test("macOS buildPtyHost 总是先 unlink 分配新 inode（不覆写符号链接目标）、支持 debug stamp 复用与 unsigned universal", (t) => {
  const tmp = mkdtempSync(join(tmpdir(), "pty-host-darwin-build-"));
  t.after(() => rmSync(tmp, { recursive: true, force: true }));

  const targetDir = join(tmp, "target");
  const debugBin = join(targetDir, "debug", "kaya-pty-host");
  const outDir = join(tmp, "resources", "pty-host");
  const stagedBin = join(outDir, "kaya-pty-host");
  mkdirSync(join(targetDir, "debug"), { recursive: true });
  mkdirSync(outDir, { recursive: true });

  // 1. Existing regular file at stagedBin: rebuild must allocate a fresh inode.
  //    Pin the old vnode via hardlink (simulating a running daemon holding the
  //    executable open) so Linux ext4 cannot immediately recycle the freed inode
  //    number after unlink(), and verify old vnode contents remain intact.
  writeFileSync(stagedBin, "old-running-daemon-vnode");
  const pinnedOldBin = join(tmp, "pinned-running-daemon-vnode");
  linkSync(stagedBin, pinnedOldBin);
  const oldIno = statSync(pinnedOldBin).ino;
  writeFileSync(debugBin, "new-debug-binary-v1");

  const calls = [];
  const mockRun = (cmd, args) => {
    calls.push([cmd, ...args]);
    if (cmd === "rustc") return { status: 0, stdout: "rustc 1.96.0 (test)\n" };
    if (cmd === "cargo" || cmd.endsWith("rustup")) return { status: 0 };
    if (cmd === "codesign") return { status: 0, stdout: "", stderr: "" };
    if (cmd === "lipo" && args[0] === "-create") {
      const outIdx = args.indexOf("-output");
      writeFileSync(args[outIdx + 1], "combined-universal-binary");
      return { status: 0 };
    }
    return { status: 0, stdout: "", stderr: "" };
  };

  const env = { CARGO_TARGET_DIR: targetDir, CARGO_HOME: join(tmp, "no-cargo-home") };
  const sha1 = buildPtyHost({
    repoRoot: root,
    output: outDir,
    argv: ["node", "build-pty-host.mjs", "--debug"],
    env,
    platform: "darwin",
    run: mockRun,
  });
  assert.match(sha1, /^[a-f0-9]{64}$/);
  assert.notEqual(statSync(stagedBin).ino, oldIno, "重建必须分配新 inode，不能就地截断运行中 vnode");
  assert.equal(readFileSync(pinnedOldBin, "utf8"), "old-running-daemon-vnode", "旧运行中 vnode 内容不得被覆写");
  assert.equal(readFileSync(stagedBin, "utf8"), "new-debug-binary-v1");

  // 2. Unchanged debug binary reuses stamp and skips codesign --force re-signing
  calls.length = 0;
  const reuseRes = buildPtyHost({
    repoRoot: root,
    output: outDir,
    argv: ["node", "build-pty-host.mjs", "--debug"],
    env,
    platform: "darwin",
    run: mockRun,
  });
  assert.equal(reuseRes, null);
  assert.equal(calls.some(([c, ...a]) => c === "codesign" && a.includes("--force")), false);

  // 3. Pre-existing symlink at stagedBin must be unlinked without modifying symlink target
  const victim = join(tmp, "victim.txt");
  writeFileSync(victim, "untouched-target");
  rmSync(stagedBin, { force: true });
  symlinkSync(victim, stagedBin);
  writeFileSync(debugBin, "new-debug-binary-v2");
  const sha2 = buildPtyHost({
    repoRoot: root,
    output: outDir,
    argv: ["node", "build-pty-host.mjs", "--debug"],
    env,
    platform: "darwin",
    run: mockRun,
  });
  assert.match(sha2, /^[a-f0-9]{64}$/);
  assert.equal(readFileSync(victim, "utf8"), "untouched-target");

  // 4. Signing failure cleans up stagedBinary
  writeFileSync(debugBin, "new-debug-binary-v3");
  assert.throws(
    () => buildPtyHost({
      repoRoot: root,
      output: outDir,
      argv: ["node", "build-pty-host.mjs", "--debug"],
      env,
      platform: "darwin",
      run: (cmd, args) => (cmd === "codesign" && args.includes("--force") ? { status: 1 } : mockRun(cmd, args)),
    }),
    /observer_codesign_failed/,
  );
  assert.equal(existsSync(stagedBin), false, "签名失败时不得遗留未签名二进制");

  // 5. unsignedRelease: true invokes lipo -create and writes no manifest.json
  const unsignedOut = join(tmp, "unsigned-out");
  for (const triple of ["aarch64-apple-darwin", "x86_64-apple-darwin"]) {
    const dir = join(targetDir, triple, "release");
    mkdirSync(dir, { recursive: true });
    writeFileSync(join(dir, "kaya-pty-host"), `slice-${triple}`);
  }
  calls.length = 0;
  const unsignedRes = buildPtyHost({
    repoRoot: root,
    output: unsignedOut,
    unsignedRelease: true,
    argv: ["node", "build-pty-host.mjs"],
    env,
    platform: "darwin",
    run: mockRun,
  });
  assert.equal(unsignedRes, null);
  assert.equal(calls.some(([c, ...a]) => c === "lipo" && a[0] === "-create"), true);
  assert.equal(existsSync(join(unsignedOut, "kaya-pty-host")), true);
  assert.equal(existsSync(join(unsignedOut, "manifest.json")), false);
});

test("signReleasePtyHost 与 verifyPtyHostBundle 校对无符号哈希、架构、__kaya_pty 节与 Developer ID 签名", (t) => {
  const tmp = mkdtempSync(join(tmpdir(), "pty-host-bundle-"));
  t.after(() => rmSync(tmp, { recursive: true, force: true }));

  const unsignedPath = join(tmp, "unsigned-pty-host");
  writeFileSync(unsignedPath, "fake-universal-pty-host-bytes");
  const unsignedSha = createHash("sha256").update("fake-universal-pty-host-bytes").digest("hex");
  const outDir = join(tmp, "signed-out");
  const team = "ABCDE12345";
  const goodDetails = [
    `Authority=Developer ID Application: Example Corp (${team})`,
    "Timestamp=2026-12-25 00:00:00 +0000",
    "CodeDirectory v=20500 size=100 flags=0x10000(runtime)",
    `TeamIdentifier=${team}`,
  ].join("\n");

  const fakeRun = (cmd, args) => {
    if (cmd === "lipo" && args[0] === "-archs") return { status: 0, stdout: "arm64 x86_64\n" };
    if (cmd === "codesign" && args[0] === "-dv") return { status: 0, stdout: "", stderr: goodDetails };
    if (cmd === "codesign") return { status: 0, stdout: "", stderr: "" };
    return { status: 1, stdout: "", stderr: "unexpected" };
  };

  // Mismatched unsigned hash fails closed
  assert.throws(
    () => signReleasePtyHost({
      repoRoot: root,
      source: unsignedPath,
      output: outDir,
      expectedSha256: "0".repeat(64),
      env: { APPLE_SIGNING_IDENTITY: `Developer ID Application: Example Corp (${team})` },
      run: fakeRun,
    }),
    /pty_host_unsigned_hash_mismatch/,
  );

  // Symlink source rejected fail-closed
  const symSrc = join(tmp, "sym-src");
  symlinkSync(unsignedPath, symSrc);
  assert.throws(
    () => signReleasePtyHost({
      repoRoot: root,
      source: symSrc,
      output: outDir,
      expectedSha256: unsignedSha,
      env: { APPLE_SIGNING_IDENTITY: `Developer ID Application: Example Corp (${team})` },
      run: fakeRun,
    }),
  );

  const signedSha = signReleasePtyHost({
    repoRoot: root,
    source: unsignedPath,
    output: outDir,
    expectedSha256: unsignedSha,
    env: { APPLE_SIGNING_IDENTITY: `Developer ID Application: Example Corp (${team})` },
    run: fakeRun,
  });
  assert.equal(signedSha, unsignedSha);

  // Construct synthetic .app bundle with universal Mach-O embedding __TEXT,__kaya_pty
  const appRoot = join(tmp, "Kaya.app");
  const macosDir = join(appRoot, "Contents", "MacOS");
  const ptyHostRes = join(appRoot, "Contents", "Resources", "pty-host");
  mkdirSync(macosDir, { recursive: true });
  mkdirSync(ptyHostRes, { recursive: true });
  writeFileSync(
    join(appRoot, "Contents", "Info.plist"),
    "<plist><dict><key>CFBundleExecutable</key><string>kaya</string></dict></plist>",
  );
  writeFileSync(join(ptyHostRes, "kaya-pty-host"), readFileSync(join(outDir, "kaya-pty-host")));
  writeFileSync(join(ptyHostRes, "manifest.json"), readFileSync(join(outDir, "manifest.json")));

  const arm64 = makeMachoSlice(0x0100000c, "__kaya_pty", signedSha);
  const x64 = makeMachoSlice(0x01000007, "__kaya_pty", signedSha);
  writeFileSync(join(macosDir, "kaya"), makeUniversalMacho(arm64, x64));

  const verifiedSha = verifyPtyHostBundle({
    appRoot,
    repoRoot: root,
    expectedTeam: team,
    expectedSha256: signedSha,
    requireUniversalApp: true,
    run: fakeRun,
  });
  assert.equal(verifiedSha, signedSha);

  // Tampering __kaya_pty digest in one slice fails closed
  const badX64 = makeMachoSlice(0x01000007, "__kaya_pty", "f".repeat(64));
  writeFileSync(join(macosDir, "kaya"), makeUniversalMacho(arm64, badX64));
  assert.throws(
    () => verifyPtyHostBundle({
      appRoot,
      repoRoot: root,
      expectedTeam: team,
      requireUniversalApp: true,
      run: fakeRun,
    }),
    /pty_host_compiled_hash_mismatch/,
  );

  // Thin single-arch app fails when requireUniversalApp is true
  writeFileSync(join(macosDir, "kaya"), arm64);
  assert.throws(
    () => verifyPtyHostBundle({
      appRoot,
      repoRoot: root,
      expectedTeam: team,
      requireUniversalApp: true,
      run: fakeRun,
    }),
    /pty_host_universal_app_required/,
  );

  // Tampering bundled kaya-pty-host binary fails closed
  writeFileSync(join(macosDir, "kaya"), makeUniversalMacho(arm64, x64));
  writeFileSync(join(ptyHostRes, "kaya-pty-host"), "tampered-bytes");
  assert.throws(
    () => verifyPtyHostBundle({
      appRoot,
      repoRoot: root,
      expectedTeam: team,
      requireUniversalApp: true,
      run: fakeRun,
    }),
    /pty_host_bundled_hash_mismatch/,
  );
});
