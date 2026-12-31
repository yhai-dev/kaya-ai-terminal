import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { isAbsolute, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import {
  macosVersionsForRelease,
  parseReleaseTag,
  parseReleaseVersion,
  wixVersionForRelease,
} from "./release-channels.mjs";

const execFileAsync = promisify(execFile);
const SCRIPT = fileURLToPath(new URL("./release-channels.mjs", import.meta.url));

async function runCli(args) {
  try {
    const { stdout } = await execFileAsync(process.execPath, [SCRIPT, ...args], { encoding: "utf8" });
    return { status: 0, stdout, stderr: "" };
  } catch (error) {
    return {
      status: error.code ?? 1,
      stdout: `${error.stdout ?? ""}`,
      stderr: `${error.stderr ?? error.message}`,
    };
  }
}

test("推导发布阶段与主通道", () => {
  assert.deepEqual(parseReleaseTag("v3.4.0-alpha.1"), {
    tag: "v3.4.0-alpha.1",
    version: "3.4.0-alpha.1",
    stage: "alpha",
    channel: "alpha",
    prerelease: true,
  });
  assert.equal(parseReleaseTag("v3.4.0-beta.2").channel, "beta");
  assert.equal(parseReleaseTag("v3.4.0-rc.1").channel, "beta");
  assert.equal(parseReleaseTag("v3.4.0").channel, "stable");
});

test("拒绝闭集外版本", () => {
  for (const value of [
    "v3.4.0-alpha.0",
    "v3.4.0-alpha",
    "v3.4.0-preview.1",
    "v03.4.0",
    "v3.4.0-rc.1+build",
    "3.4.0",
    "V3.4.0",
    "v3.4.0-rc.01",
    "v3.4.0-RC.1",
    "v3.4.0-alpha.1.2",
  ]) {
    assert.throws(() => parseReleaseTag(value), /发布版本|release/iu, value);
  }
});

test("版本解析区分阶段、通道与预发布标志", () => {
  assert.deepEqual(parseReleaseVersion("3.4.0"), {
    version: "3.4.0",
    stage: "stable",
    channel: "stable",
    prerelease: false,
  });
  assert.deepEqual(parseReleaseVersion("3.4.0-alpha.10"), {
    version: "3.4.0-alpha.10",
    stage: "alpha",
    channel: "alpha",
    prerelease: true,
  });
  assert.deepEqual(parseReleaseVersion("3.4.0-beta.1"), {
    version: "3.4.0-beta.1",
    stage: "beta",
    channel: "beta",
    prerelease: true,
  });
  assert.deepEqual(parseReleaseVersion("3.4.0-rc.2"), {
    version: "3.4.0-rc.2",
    stage: "rc",
    channel: "beta",
    prerelease: true,
  });
  assert.throws(() => parseReleaseVersion("3.4"), /发布版本|release/iu);
});

test("CLI 将分类结果写入 GITHUB_OUTPUT 文件", async (t) => {
  const dir = await mkdtemp(join(tmpdir(), "kaya-release-channels-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const output = join(dir, "github-output");
  const result = await runCli([
    "--tag", "v3.4.0-rc.1",
    "--package-version", "3.4.0-rc.1",
    "--output", output,
  ]);
  assert.equal(result.status, 0, result.stderr);
  assert.equal(
    await readFile(output, "utf8"),
    "stage=rc\nchannel=beta\nprerelease=true\nwix_version=3.4.0.20001\n",
  );

  const stableOutput = join(dir, "stable-output");
  const stable = await runCli([
    "--tag", "v3.4.0",
    "--package-version", "3.4.0",
    "--output", stableOutput,
  ]);
  assert.equal(stable.status, 0, stable.stderr);
  assert.equal(
    await readFile(stableOutput, "utf8"),
    "stage=stable\nchannel=stable\nprerelease=false\nwix_version=\n",
  );
});

test("wixVersionForRelease 为预发布生成单调纯数字 4 段版本，正式版返回 null", async () => {
  assert.equal(wixVersionForRelease("3.4.0"), null);
  assert.equal(wixVersionForRelease("3.4.0-alpha.1"), "3.4.0.1");
  assert.equal(wixVersionForRelease("3.4.0-alpha.10"), "3.4.0.10");
  assert.equal(wixVersionForRelease("3.4.0-beta.2"), "3.4.0.10002");
  assert.equal(wixVersionForRelease("3.4.0-rc.1"), "3.4.0.20001");

  for (const bad of ["256.0.0-alpha.1", "3.256.0-beta.1", "3.4.65536-rc.1", "3.4.0-rc.10000"]) {
    assert.throws(() => wixVersionForRelease(bad), /上限/, bad);
  }

  const pre = await runCli(["--package-version", "3.4.0-beta.3", "--wix-version-only"]);
  assert.equal(pre.status, 0, pre.stderr);
  assert.equal(pre.stdout, "3.4.0.10003\n");

  const stable = await runCli(["--package-version", "3.4.0", "--wix-version-only"]);
  assert.equal(stable.status, 0, stable.stderr);
  assert.equal(stable.stdout, "");
});

test("CLI 无 --output 时输出 JSON", async () => {
  const result = await runCli(["--tag", "v3.4.0-alpha.2", "--package-version", "3.4.0-alpha.2"]);
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(JSON.parse(result.stdout), {
    tag: "v3.4.0-alpha.2",
    version: "3.4.0-alpha.2",
    stage: "alpha",
    channel: "alpha",
    prerelease: true,
  });
});

test("CLI 在 tag 与 package 版本不一致时非零失败", async (t) => {
  const dir = await mkdtemp(join(tmpdir(), "kaya-release-channels-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const output = join(dir, "github-output");
  const result = await runCli([
    "--tag", "v3.4.0",
    "--package-version", "3.4.0-alpha.1",
    "--output", output,
  ]);
  assert.notEqual(result.status, 0);
  assert.match(`${result.stdout}${result.stderr}`, /不一致/);
  assert.equal(await readFile(output, "utf8").catch(() => ""), "");
});

test("CLI 拒绝闭集外 tag 或 package 版本", async () => {
  for (const [tag, version] of [
    ["v3.4.0", "3.4.0-preview.1"],
    ["v3.4.0-preview.1", "3.4.0"],
    ["v3.4.0", "3.4"],
  ]) {
    const result = await runCli(["--tag", tag, "--package-version", version]);
    assert.notEqual(result.status, 0, `${tag} / ${version}`);
  }
  const missing = await runCli(["--tag", "v3.4.0"]);
  assert.notEqual(missing.status, 0);
});

// Apple 的 CFBundleVersion 比较语义：逐段数值比较，缺省段按 0 处理。
function compareDottedVersions(a, b) {
  const left = a.split(".").map(Number);
  const right = b.split(".").map(Number);
  for (let index = 0; index < Math.max(left.length, right.length); index += 1) {
    const delta = (left[index] ?? 0) - (right[index] ?? 0);
    if (delta !== 0) return Math.sign(delta);
  }
  return 0;
}

// RFC 7396 JSON Merge Patch（与 tauri-cli 的 json_patch::merge 同语义）：
// 对象递归合并，其余类型整体替换。
function mergePatch(target, patch) {
  if (patch === null || typeof patch !== "object" || Array.isArray(patch)) return patch;
  const base = target !== null && typeof target === "object" && !Array.isArray(target) ? { ...target } : {};
  for (const [key, value] of Object.entries(patch)) {
    if (value === null) delete base[key];
    else base[key] = mergePatch(base[key], value);
  }
  return base;
}

function plistStringValue(plistText, key) {
  const match = new RegExp(`<key>${key}</key>\\s*<string>([^<]*)</string>`).exec(plistText);
  assert.ok(match, `plist 缺少 ${key}`);
  return match[1];
}

test("macosVersionsForRelease 为各阶段派生合法 Info.plist 版本", () => {
  assert.deepEqual(macosVersionsForRelease("3.4.0-alpha.1"), {
    bundleShortVersion: "3.4.0",
    bundleVersion: "3.4.1001",
  });
  assert.deepEqual(macosVersionsForRelease("3.4.0-beta.2"), {
    bundleShortVersion: "3.4.0",
    bundleVersion: "3.4.4002",
  });
  assert.deepEqual(macosVersionsForRelease("3.4.0-rc.1"), {
    bundleShortVersion: "3.4.0",
    bundleVersion: "3.4.7001",
  });
  // 正式版 ShortVersion 保持 X.Y.Z 不变；CFBundleVersion 使用编码值，
  // 使同一 X.Y.Z 的 alpha < beta < rc < stable 成立（相邻 patch 之间没有
  // 可用整数区间，stable 必须占据编码块的顶部）。
  assert.deepEqual(macosVersionsForRelease("3.4.0"), {
    bundleShortVersion: "3.4.0",
    bundleVersion: "3.4.9999",
  });
  assert.deepEqual(macosVersionsForRelease("3.4.1-alpha.1"), {
    bundleShortVersion: "3.4.1",
    bundleVersion: "3.4.11001",
  });
});

test("macosVersionsForRelease 在发布闭集全序上唯一且单调", () => {
  const ordered = [
    "3.3.9",
    "3.4.0-alpha.1",
    "3.4.0-alpha.999",
    "3.4.0-beta.1",
    "3.4.0-beta.999",
    "3.4.0-rc.1",
    "3.4.0-rc.999",
    "3.4.0",
    "3.4.1-alpha.1",
    "3.4.1-rc.3",
    "3.4.1",
    "3.5.0-alpha.1",
    "3.5.0",
    "4.0.0-alpha.1",
    "4.0.0",
  ];
  const seen = new Set();
  let previous = null;
  for (const version of ordered) {
    const { bundleShortVersion, bundleVersion } = macosVersionsForRelease(version);
    assert.match(bundleVersion, /^(0|[1-9]\d*)(\.(0|[1-9]\d*)){0,2}$/, version);
    assert.match(bundleShortVersion, /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/, version);
    assert.equal(bundleShortVersion, version.split("-")[0], version);
    assert.ok(!seen.has(bundleVersion), `CFBundleVersion 重复：${bundleVersion}（${version}）`);
    seen.add(bundleVersion);
    if (previous !== null) {
      assert.ok(
        compareDottedVersions(previous, bundleVersion) < 0,
        `${version}：${previous} 必须小于 ${bundleVersion}`,
      );
    }
    previous = bundleVersion;
  }
});

test("macosVersionsForRelease 拒绝闭集外版本与越界预发布序号", () => {
  for (const bad of [
    "3.4",
    "3.4.0-preview.1",
    "3.4.0-alpha.0",
    "3.4.0-alpha.01",
    "3.4.0-rc.1+build",
    "v3.4.0",
  ]) {
    assert.throws(() => macosVersionsForRelease(bad), /发布版本/, bad);
  }
  for (const over of ["3.4.0-alpha.1000", "3.4.0-beta.1000", "3.4.0-rc.1000"]) {
    assert.throws(() => macosVersionsForRelease(over), /上限/, over);
  }
  assert.equal(macosVersionsForRelease("3.4.0-alpha.999").bundleVersion, "3.4.1999");
});

test("CLI --macos-config-dir 生成 plist 覆盖与 --config 合并文件", async (t) => {
  const dir = await mkdtemp(join(tmpdir(), "kaya-macos-version-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const result = await runCli(["--package-version", "3.4.0-rc.1", "--macos-config-dir", dir]);
  assert.equal(result.status, 0, result.stderr);
  const configPath = result.stdout.trim();
  assert.equal(configPath, join(dir, "tauri.macos-version.config.json"));

  const config = JSON.parse(await readFile(configPath, "utf8"));
  assert.deepEqual(Object.keys(config), ["bundle"]);
  assert.equal(config.bundle.macOS.bundleVersion, "3.4.7001");
  const plistPath = config.bundle.macOS.infoPlist;
  assert.ok(isAbsolute(plistPath), `infoPlist 必须是绝对路径：${plistPath}`);

  const plistText = await readFile(plistPath, "utf8");
  assert.equal(plistStringValue(plistText, "CFBundleShortVersionString"), "3.4.0");
  assert.equal(plistStringValue(plistText, "CFBundleVersion"), "3.4.7001");

  // 与 .github/workflows/reusable-macos-release.yml 一致按 base -> config -> intl ->
  // beforeBuildCommand="" 逐层合并，确认版本注入不破坏区域配置与 beforeBuildCommand 关闭。
  const repoFile = (relative) => fileURLToPath(new URL(`../${relative}`, import.meta.url));
  const base = JSON.parse(await readFile(repoFile("src-tauri/tauri.conf.json"), "utf8"));
  const intl = JSON.parse(await readFile(repoFile("src-tauri/tauri.intl.conf.json"), "utf8"));
  let merged = mergePatch(base, config);
  merged = mergePatch(merged, intl);
  merged = mergePatch(merged, { build: { beforeBuildCommand: "" } });
  assert.equal(merged.version, base.version, "应用版本必须保持完整 SemVer");
  assert.equal(merged.productName, "Kaya");
  assert.equal(merged.mainBinaryName, undefined);
  assert.equal(merged.identifier, "com.kaya.intl");
  assert.equal(merged.build.beforeBuildCommand, "");
  assert.equal(merged.build.frontendDist, "../dist");
  assert.equal(merged.bundle.macOS.minimumSystemVersion, "12.0");
  assert.equal(merged.bundle.macOS.dmg.windowSize.width, 600);
  assert.equal(merged.bundle.macOS.bundleVersion, "3.4.7001");
  assert.equal(merged.bundle.macOS.infoPlist, plistPath);
  assert.equal(merged.plugins.updater.endpoints[0], "https://yhai.dev/downloads/kaya/latest.json");

  if (process.platform === "darwin") {
    const short = await execFileAsync("plutil", ["-extract", "CFBundleShortVersionString", "raw", plistPath]);
    assert.equal(short.stdout.trim(), "3.4.0");
    const bundle = await execFileAsync("plutil", ["-extract", "CFBundleVersion", "raw", plistPath]);
    assert.equal(bundle.stdout.trim(), "3.4.7001");
  }
});

test("CLI --macos-config-dir 拒绝缺失目录与非法版本", async () => {
  const missingDir = await runCli(["--package-version", "3.4.0"]);
  assert.notEqual(missingDir.status, 0);
  const dir = await mkdtemp(join(tmpdir(), "kaya-macos-version-"));
  try {
    const bad = await runCli(["--package-version", "3.4.0-preview.1", "--macos-config-dir", dir]);
    assert.notEqual(bad.status, 0);
    assert.match(`${bad.stdout}${bad.stderr}`, /发布版本/);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test("CLI 拒绝互斥模式参数组合", async (t) => {
  const dir = await mkdtemp(join(tmpdir(), "kaya-release-channels-mutex-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const output = join(dir, "github-output");
  const cases = [
    ["--package-version", "3.4.0", "--wix-version-only", "--macos-config-dir", dir],
    ["--package-version", "3.4.0", "--wix-version-only", "--tag", "v3.4.0"],
    ["--package-version", "3.4.0", "--wix-version-only", "--output", output],
    ["--package-version", "3.4.0", "--macos-config-dir", dir, "--tag", "v3.4.0"],
    ["--package-version", "3.4.0", "--macos-config-dir", dir, "--output", output],
  ];
  for (const args of cases) {
    const res = await runCli(args);
    assert.notEqual(res.status, 0, `互斥参数应失败: ${args.join(" ")}`);
    assert.match(`${res.stdout}${res.stderr}`, /不能.*同时使用/);
  }
});
