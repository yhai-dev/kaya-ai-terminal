// scripts/build-agent-observer.test.mjs
//
// 台账 M（2026-11-13 #168 本次复审）：observer helper 的 manifest
// `version` 曾经硬编码 `0.1.0`，与 `crates/kaya-agent-observer/Cargo.toml`
// 无对账，后续升版容易漏改。现在版本唯一来源是 crate manifest：本文件
// 锁定解析口径、manifest 取值和「脚本里不得再出现硬编码版本」。
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  canReuseDebugObserverArtifact,
  observerCrateVersion,
  observerManifest,
  resolveObserverRustup,
} from "./build-agent-observer.mjs";

const root = fileURLToPath(new URL("..", import.meta.url));
const scriptPath = join(dirname(fileURLToPath(import.meta.url)), "build-agent-observer.mjs");
const crateManifestPath = join(root, "crates/kaya-agent-observer/Cargo.toml");

test("manifest 版本来自 crate 的 [package] version", () => {
  const real = observerCrateVersion(readFileSync(crateManifestPath, "utf8"));
  // 独立口径（不改用被测函数）复核：只在 [package] 段里找裸 version。
  const toml = readFileSync(crateManifestPath, "utf8");
  const packageBlock = toml.slice(toml.indexOf("[package]"), toml.indexOf("[dependencies]"));
  const independent = /^\s*version\s*=\s*"([^"]+)"/m.exec(packageBlock)[1];
  assert.equal(real, independent, "manifest 版本必须与 crate manifest 逐字一致");
  assert.match(real, /^\d+\.\d+\.\d+/, "crate 版本应为数字点分形态（build.rs 只放行该类字符）");
});

test("解析只认 [package] 段,不吃依赖或 workspace 继承里的 version", () => {
  const dependencyOnly = [
    "[package]",
    'name = "kaya-agent-observer"',
    "edition.workspace = true",
    "",
    "[dependencies]",
    'serde = { version = "1.0.0" }',
    "",
  ].join("\n");
  assert.throws(() => observerCrateVersion(dependencyOnly), /observer_crate_version_unavailable/);

  const inherited = [
    "[package]",
    'name = "kaya-agent-observer"',
    "version.workspace = true",
    "",
    "[dependencies]",
    'serde = "1.0.0"',
    "",
  ].join("\n");
  assert.throws(() => observerCrateVersion(inherited), /observer_crate_version_unavailable/);

  const withDeps = [
    "[package]",
    'name = "kaya-agent-observer"',
    'version = "9.8.7" # bump 时同步 manifest',
    "",
    "[dependencies]",
    'serde = { version = "1.0.0" }',
    "",
  ].join("\r\n");
  assert.equal(observerCrateVersion(withDeps), "9.8.7", "行尾注释与 CRLF 不应影响取值");
});

test("build.rs 不会接受的版本形态在构建期直接拒绝", () => {
  // src-tauri/build.rs 只放行数字与 '.';pre-release / build metadata 会让
  // KAYA_OBSERVER_VERSION 静默缺席(helper_artifact() 返回 None),观测能力
  // 在没有构建错误的情况下关闭,所以在写 manifest 前拒绝。
  for (const version of ["0.2.0-beta.1", "1.0.0+build", "dev"]) {
    const toml = [
      "[package]",
      'name = "kaya-agent-observer"',
      `version = "${version}"`,
      "",
      "[dependencies]",
      'sha2 = "0.10"',
      "",
    ].join("\n");
    assert.throws(
      () => observerCrateVersion(toml),
      /observer_crate_version_unsupported/,
      `${version} 必须在构建期被拒绝`,
    );
  }
});

test("manifest 携带 crate 版本、schema 版本与哈希", () => {
  const version = observerCrateVersion(readFileSync(crateManifestPath, "utf8"));
  const text = observerManifest({
    version,
    binary: "kaya-agent-observer",
    sha256: "a".repeat(64),
  });
  assert.ok(text.endsWith("\n"), "manifest 以换行结尾（沿用既有文件形状）");
  assert.deepEqual(JSON.parse(text), {
    schema_version: 1,
    version,
    binary: "kaya-agent-observer",
    sha256: "a".repeat(64),
  });
});

test("脚本不再硬编码 manifest 版本", () => {
  const source = readFileSync(scriptPath, "utf8");
  assert.doesNotMatch(source, /version:\s*['"]\d+\.\d+\.\d+['"]/, "manifest 版本必须取自 crate manifest");
  assert.match(source, /observerCrateVersion\(readFileSync\(/, "构建入口必须读取 crate manifest 版本");
});

test("debug observer 产物与 stamp 一致且验签通过时可幂等复用，任意变化回退重编", (t) => {
  const tmp = mkdtempSync(join(tmpdir(), "observer-debug-reuse-"));
  t.after(() => rmSync(tmp, { recursive: true, force: true }));

  const binary = "kaya-agent-observer";
  const version = "0.1.0";
  const sourcePath = join(tmp, "target", "debug", binary);
  const output = join(tmp, "resources");
  const stagedPath = join(output, binary);
  const manifestPath = join(output, "manifest.json");
  const stampPath = join(tmp, "target", "debug", ".kaya-agent-observer-staged.json");

  mkdirSync(dirname(sourcePath), { recursive: true });
  mkdirSync(output, { recursive: true });
  writeFileSync(sourcePath, "raw-observer-bytes");
  writeFileSync(stagedPath, "signed-observer-bytes");

  const sourceSha256 = createHash("sha256").update("raw-observer-bytes").digest("hex");
  const stagedSha256 = createHash("sha256").update("signed-observer-bytes").digest("hex");
  writeFileSync(manifestPath, observerManifest({ version, binary, sha256: stagedSha256 }));
  writeFileSync(
    stampPath,
    `${JSON.stringify({
      version,
      binary,
      sign_identity: "",
      source_sha256: sourceSha256,
      staged_sha256: stagedSha256,
    })}\n`,
  );

  let codesignArgs = null;
  const okRun = (cmd, args) => {
    codesignArgs = [cmd, ...args];
    return { status: 0 };
  };

  assert.equal(
    canReuseDebugObserverArtifact({
      sourcePath,
      output,
      binary,
      version,
      sign: true,
      signIdentity: "",
      stampPath,
      run: okRun,
    }),
    true,
  );
  assert.deepEqual(codesignArgs, ["codesign", "--verify", "--strict", stagedPath]);

  // codesign verify 失败 → false
  assert.equal(
    canReuseDebugObserverArtifact({
      sourcePath,
      output,
      binary,
      version,
      sign: true,
      signIdentity: "",
      stampPath,
      run: () => ({ status: 1 }),
    }),
    false,
  );

  // version / signIdentity 变更 → false
  assert.equal(
    canReuseDebugObserverArtifact({
      sourcePath,
      output,
      binary,
      version: "0.2.0",
      sign: true,
      signIdentity: "",
      stampPath,
      run: okRun,
    }),
    false,
  );
  assert.equal(
    canReuseDebugObserverArtifact({
      sourcePath,
      output,
      binary,
      version,
      sign: true,
      signIdentity: "Developer ID Application: Example",
      stampPath,
      run: okRun,
    }),
    false,
  );

  // 源二进制或产物被篡改 → false
  writeFileSync(sourcePath, "updated-raw-observer-bytes");
  assert.equal(
    canReuseDebugObserverArtifact({
      sourcePath,
      output,
      binary,
      version,
      sign: false,
      signIdentity: "",
      stampPath,
      run: okRun,
    }),
    false,
  );
  writeFileSync(sourcePath, "raw-observer-bytes");

  writeFileSync(stagedPath, "tampered-signed-bytes");
  assert.equal(
    canReuseDebugObserverArtifact({
      sourcePath,
      output,
      binary,
      version,
      sign: false,
      signIdentity: "",
      stampPath,
      run: okRun,
    }),
    false,
  );
  writeFileSync(stagedPath, "signed-observer-bytes");

  // manifest 不匹配 → false
  writeFileSync(manifestPath, observerManifest({ version, binary, sha256: "b".repeat(64) }));
  assert.equal(
    canReuseDebugObserverArtifact({
      sourcePath,
      output,
      binary,
      version,
      sign: false,
      signIdentity: "",
      stampPath,
      run: okRun,
    }),
    false,
  );

  // stamp 缺失或损坏 → false
  writeFileSync(manifestPath, observerManifest({ version, binary, sha256: stagedSha256 }));
  writeFileSync(stampPath, "{broken json");
  assert.equal(
    canReuseDebugObserverArtifact({
      sourcePath,
      output,
      binary,
      version,
      sign: false,
      signIdentity: "",
      stampPath,
      run: okRun,
    }),
    false,
  );
  rmSync(stampPath, { force: true });
  assert.equal(
    canReuseDebugObserverArtifact({
      sourcePath,
      output,
      binary,
      version,
      sign: false,
      signIdentity: "",
      stampPath,
      run: okRun,
    }),
    false,
  );
});

test("resolveObserverRustup 优先 CARGO_HOME/bin 并回退 PATH 上的 rustup（如 Homebrew）", () => {
  let runCalled = 0;
  const fromCargoHome = resolveObserverRustup({
    env: { CARGO_HOME: "/custom/cargo" },
    platform: "darwin",
    fileExists: (p) => p === "/custom/cargo/bin/rustup",
    run: () => {
      runCalled += 1;
      return { status: 0 };
    },
  });
  assert.equal(fromCargoHome, "/custom/cargo/bin/rustup");
  assert.equal(runCalled, 0);

  const runCalls = [];
  const fromPath = resolveObserverRustup({
    env: { CARGO_HOME: "/nonexistent/cargo", PATH: "/opt/homebrew/bin:/usr/bin" },
    platform: "darwin",
    fileExists: () => false,
    run: (cmd, args, opts) => {
      runCalls.push({ cmd, args, opts });
      return { status: 0, stdout: "rustup 1.28.2\n" };
    },
  });
  assert.equal(fromPath, "rustup");
  assert.equal(runCalls.length, 1);
  assert.equal(runCalls[0].cmd, "rustup");
  assert.deepEqual(runCalls[0].args, ["--version"]);

  assert.equal(
    resolveObserverRustup({
      env: {},
      homeDir: "/tmp/home",
      platform: "darwin",
      fileExists: () => false,
      run: () => ({ status: 1 }),
    }),
    null,
  );
  assert.equal(
    resolveObserverRustup({
      env: {},
      homeDir: "/tmp/home",
      platform: "darwin",
      fileExists: () => false,
      run: () => ({ error: new Error("ENOENT") }),
    }),
    null,
  );

  const winCalls = [];
  const winRustup = resolveObserverRustup({
    env: {},
    homeDir: "C:\\Users\\test",
    platform: "win32",
    fileExists: () => false,
    run: (cmd, args) => {
      winCalls.push({ cmd, args });
      return { status: 0 };
    },
  });
  assert.equal(winRustup, "rustup.exe");
  assert.equal(winCalls[0].cmd, "rustup.exe");
});
