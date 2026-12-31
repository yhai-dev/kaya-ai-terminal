import { test } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  existsSync, lstatSync, mkdtempSync, readFileSync, readdirSync, readlinkSync, realpathSync, rmSync,
  symlinkSync, writeFileSync, mkdirSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { interactiveProfile, tauriOverride, KEYCHAIN_DANGLING_WARNING } from "./dev-profiles.mjs";
import { startE2EServer } from "./playwright-with-port.mjs";
import {
  ensureInteractiveGatewayConfig, isolatedDevServerOptions, prependRust1960Path,
  provisionInteractiveProfile,
} from "./tauri-dev-isolated.mjs";

function tempHome() {
  return mkdtempSync(join(tmpdir(), "kaya-dev-isolated-test-"));
}

// 只验证 provisioning 和失败退出。临时 HOME 没有工具链，避免 rustup --version
// 隐式安装和 Cargo 拉取依赖，也不继承 runner 上另设的工具链与包缓存目录。
function launcherEnv(home) {
  return {
    ...process.env, HOME: home, USERPROFILE: home,
    RUSTUP_HOME: join(home, ".rustup"), CARGO_HOME: join(home, ".cargo"),
    RUSTUP_AUTO_INSTALL: "0", CARGO_NET_OFFLINE: "true",
  };
}

// 真实用户 login keychain 的替身:只落在 temp HOME 内,不读写系统钥匙串。
const KEYCHAIN_REL = join("Library", "Keychains", "login.keychain-db");
function seedLoginKeychain(home) {
  const source = join(home, KEYCHAIN_REL);
  mkdirSync(dirname(source), { recursive: true });
  writeFileSync(source, "stub-login-keychain");
  return source;
}

const launcher = fileURLToPath(new URL("./tauri-dev-isolated.mjs", import.meta.url));
const repoRoot = fileURLToPath(new URL("../", import.meta.url));

test("隔离 HOME 准备失败时启动器报错退出，不留下监听服务", (t) => {
  const home = tempHome();
  t.after(() => rmSync(home, { recursive: true, force: true }));
  // 同名普通文件使真实 mkdir 确定失败，不能先启动 Vite 后卡在活动 listener。
  writeFileSync(join(home, ".kaya-dev-home"), "blocked");
  const result = spawnSync(process.execPath, [launcher], {
    cwd: repoRoot,
    env: launcherEnv(home),
    encoding: "utf8",
    // 只作为挂死保护；断言的是自然退出码与真实准备失败，不检查耗时。
    timeout: 15_000,
    killSignal: "SIGKILL",
  });
  assert.match(result.stderr, /\[kaya-dev\].*(?:ENOTDIR|EEXIST)/);
  assert.equal(result.error, undefined, "启动器应自然退出，不应由超时终止");
  assert.equal(result.status, 1);
  assert.equal(result.signal, null);
});

test("交互 profile 网关配置初始化一次、之后不覆盖（interactiveProfile 布局）", (t) => {
  const home = tempHome();
  t.after(() => rmSync(home, { recursive: true, force: true }));
  seedLoginKeychain(home); // 让 macOS keychain provisioning 通过;失败点落在其后的 helper 构建
  const profile = interactiveProfile(home, repoRoot);
  const gatewayDir = join(profile.home, ".kaya", "gateway");
  const configPath = join(gatewayDir, "config.json");
  // 让 gateway 初始化之后的步骤快速失败:目标是文件时 helper 构建(以及
  // 任何更早的工具链失败)都会让 launcher 自然非零退出 —— 断言的是
  // 「provisioning 之后的构建阶段失败」,不锁死具体是哪一步先失败(本机
  // 可能是 observer 工具链,CI 可能是别的),也不跑到 Vite / Tauri。
  const blockedTarget = join(home, ".kaya-dev-home", "targets", profile.checkoutId);
  mkdirSync(join(blockedTarget, ".."), { recursive: true });
  writeFileSync(blockedTarget, "blocked");
  const run = () =>
    spawnSync(process.execPath, [launcher], {
      cwd: repoRoot,
      env: launcherEnv(home),
      encoding: "utf8",
      timeout: 120_000,
      killSignal: "SIGKILL",
    });
  // 首次启动:初始化写入 { enabled: false, port: 0 }(0o600, wx 语义)。
  const first = run();
  assert.equal(first.error, undefined, "启动器应自然退出，不应由超时终止");
  assert.notEqual(first.status, 0, "provisioning 之后的构建阶段失败,启动器应非零退出");
  assert.deepEqual(JSON.parse(readFileSync(configPath, "utf8")), { enabled: false, port: 0 });
  // 再次启动:用户改过的内容不得被覆盖。
  const customized = `${readFileSync(configPath, "utf8")}\n用户配置边界\n`;
  writeFileSync(configPath, customized);
  const second = run();
  assert.equal(second.error, undefined, "启动器应自然退出，不应由超时终止");
  assert.notEqual(second.status, 0);
  assert.equal(readFileSync(configPath, "utf8"), customized);
  // 隔离 HOME 下不得出现正式版 ~/.kaya。
  assert.equal(existsSync(join(home, ".kaya")), false);
});

test("Tauri override 禁止重复启动 Vite，identifier 独立但深链沿用已登记 scheme", () => {
  const profile = interactiveProfile(tempHome(), "/repo/worktree-a");
  const override = tauriOverride(profile, "http://127.0.0.1:41234");
  assert.equal(override.identifier, profile.identifier);
  assert.equal(override.build.beforeDevCommand, "");
  assert.equal(override.build.devUrl, "http://127.0.0.1:41234");
  assert.equal(override.plugins, undefined);
});

// 原始故障:交互 isolated profile 的 HOME 缺少 macOS 默认 login keychain,
// vault 读写失败导致模型库保存 API Key 报错。交互入口必须在 provisioning
// 阶段补 symlink;run 入口的凭据后端另行隔离,不得进入这段 provisioning。
test("交互入口补齐 login keychain symlink，run 入口不进入该 provisioning", {
  skip: process.platform !== "darwin",
}, (t) => {
  const home = tempHome();
  t.after(() => rmSync(home, { recursive: true, force: true }));
  const source = seedLoginKeychain(home);
  const profile = interactiveProfile(home, repoRoot);
  // 阻断 cargo target,使启动器在 provisioning 之后自然失败退出,
  // 不跑到 Vite / Tauri。
  const blockedTarget = join(home, ".kaya-dev-home", "targets", profile.checkoutId);
  mkdirSync(dirname(blockedTarget), { recursive: true });
  writeFileSync(blockedTarget, "blocked");
  const runLauncher = (args) =>
    spawnSync(process.execPath, [launcher, ...args], {
      cwd: repoRoot,
      env: launcherEnv(home),
      encoding: "utf8",
      timeout: 120_000,
      killSignal: "SIGKILL",
    });
  const interactive = runLauncher([]);
  assert.equal(interactive.error, undefined, "启动器应自然退出，不应由超时终止");
  assert.notEqual(interactive.status, 0, "provisioning 之后的构建阶段失败,启动器应非零退出");
  const target = join(profile.home, KEYCHAIN_REL);
  assert.equal(existsSync(target), true, "交互 profile 应补齐 login keychain");
  assert.equal(lstatSync(target).isSymbolicLink(), true);
  assert.equal(readlinkSync(target), source);
  // run 路径:同一 temp HOME 下另起一次 --run,不得创建该链接。
  const run = runLauncher(["--run"]);
  assert.equal(run.error, undefined, "启动器应自然退出，不应由超时终止");
  assert.notEqual(run.status, 0);
  const runsDir = join(home, ".kaya-dev-home", "runs", profile.checkoutId);
  const runHomes = readdirSync(runsDir, { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .map((entry) => join(runsDir, entry.name, "home"));
  assert.equal(runHomes.length, 1);
  assert.equal(existsSync(join(runHomes[0], KEYCHAIN_REL)), false);
  assert.equal(existsSync(join(runHomes[0], "Library")), false);
});

// 源 login keychain 缺失时不能静默跳过,也不能把目标链接到不存在的源:
// 启动器必须在打开任何服务前给出清晰错误并退出。
test("macOS 源 login keychain 缺失时启动器明确报错退出", {
  skip: process.platform !== "darwin",
}, (t) => {
  const home = tempHome(); // 不 seed:temp HOME 内没有 macOS 默认 login keychain
  t.after(() => rmSync(home, { recursive: true, force: true }));
  const result = spawnSync(process.execPath, [launcher], {
    cwd: repoRoot,
    env: launcherEnv(home),
    encoding: "utf8",
    timeout: 15_000,
    killSignal: "SIGKILL",
  });
  assert.equal(result.error, undefined, "启动器应自然退出，不应由超时终止");
  assert.equal(result.status, 1);
  assert.match(result.stderr, /\[kaya-dev\].*default login keychain not found/);
  const profile = interactiveProfile(home, repoRoot);
  assert.equal(existsSync(join(profile.home, KEYCHAIN_REL)), false);
  // keychain 校验先于 gateway config(2026-11-14 #185):源缺失必须在
  // 写下任何配置**之前**失败,失败路径零残留。
  assert.equal(existsSync(join(profile.home, ".kaya")), false, "失败路径不得留下 .kaya");
  assert.equal(
    existsSync(join(profile.home, ".kaya", "gateway", "config.json")),
    false,
    "keychain 失败路径不得留下 gateway config",
  );
});

// —— provisioning 步骤的平台无关单测(2026-11-14 #185)——
//
// 上面两条启动器用例只能在 macOS 上跑,Linux CI 发现不了「launcher 漏调
// keychain helper」。provision 步骤因此抽成可注入 platform 的小函数:平台
// 无关的单测 + launcher 源码 tripwire 一起覆盖,真实 macOS 行为由上面两条
// 端到端用例继续锁定。

test("provision:keychain 先于 gateway config,源缺失时零配置残留(darwin)", () => {
  const home = tempHome();
  const profile = interactiveProfile(home, repoRoot); // 无源 keychain
  assert.throws(
    () =>
      provisionInteractiveProfile(profile, {
        platform: "darwin",
        realHome: home,
        warn: () => {},
      }),
    /default login keychain not found/,
  );
  // 顺序证明:gateway config 尚未写。
  assert.equal(existsSync(join(profile.home, ".kaya")), false);
  // 补上源后同一次调用两步都落地。
  seedLoginKeychain(home);
  const result = provisionInteractiveProfile(profile, {
    platform: "darwin",
    realHome: home,
    warn: () => {},
  });
  assert.equal(result.keychain.created, true);
  assert.deepEqual(
    JSON.parse(readFileSync(join(profile.home, ".kaya", "gateway", "config.json"), "utf8")),
    { enabled: false, port: 0 },
  );
});

test("provision:非 macOS 跳过 keychain 但仍初始化 gateway config(平台无关)", () => {
  const home = tempHome();
  const profile = interactiveProfile(home, repoRoot);
  const warnings = [];
  const result = provisionInteractiveProfile(profile, {
    platform: "linux", // Linux CI 也能跑:不读系统钥匙串
    realHome: home,
    warn: (message) => warnings.push(message),
  });
  assert.deepEqual(result.keychain, { created: false, target: null, source: null });
  assert.deepEqual(warnings, []);
  assert.equal(existsSync(join(profile.home, "Library")), false, "非 macOS 不得建 Library");
  assert.deepEqual(
    JSON.parse(readFileSync(join(profile.home, ".kaya", "gateway", "config.json"), "utf8")),
    { enabled: false, port: 0 },
  );
});

test("provision:悬空 keychain 链接走固定 warning;有效链接不告警", () => {
  const home = tempHome();
  seedLoginKeychain(home);
  const profile = interactiveProfile(home, repoRoot);
  const target = join(profile.home, KEYCHAIN_REL);
  mkdirSync(dirname(target), { recursive: true });
  // 悬空:链接指向不存在的路径。
  symlinkSync(join(home, "gone.keychain-db"), target);
  const warnings = [];
  const result = provisionInteractiveProfile(profile, {
    platform: "darwin",
    realHome: home,
    warn: (message) => warnings.push(message),
  });
  assert.equal(result.keychain.dangling, true);
  assert.deepEqual(warnings, [KEYCHAIN_DANGLING_WARNING]);
  // 链接没被改成真实源(绝不覆盖 / 迁移)。
  assert.equal(readlinkSync(target), join(home, "gone.keychain-db"));
  // 有效链接(补齐的正常路径)不产生 warning。
  const healthy = interactiveProfile(home, "/repo/worktree-healthy");
  const healthyWarnings = [];
  const healthyResult = provisionInteractiveProfile(healthy, {
    platform: "darwin",
    realHome: home,
    warn: (message) => healthyWarnings.push(message),
  });
  assert.equal(healthyResult.keychain.created, true);
  assert.equal(healthyResult.keychain.dangling, undefined);
  assert.deepEqual(healthyWarnings, []);
});

test("启动器入口调用 provision 小函数,不再直接调 keychain helper(源码 tripwire)", () => {
  const source = readFileSync(new URL("./tauri-dev-isolated.mjs", import.meta.url), "utf8");
  // 唯一的 keychain 调用点必须在 provisionInteractiveProfile 里(顺序与
  // warning / gateway 组合只有一处),main() 只允许调 provision。
  assert.equal(
    source.match(/ensureInteractiveLoginKeychain\(/g)?.length,
    1,
    "keychain helper 只允许在 provisionInteractiveProfile 内部调用一次",
  );
  assert.match(source, /provisionInteractiveProfile\(profile\)/);
});

test("prependRust1960Path 在存在 1.96.0 工具链时前置 PATH 并设定 RUSTUP_TOOLCHAIN", (t) => {
  const home = tempHome();
  t.after(() => rmSync(home, { recursive: true, force: true }));
  const triple = process.arch === "x64" ? "x86_64-apple-darwin" : "aarch64-apple-darwin";
  const binDir = join(home, ".rustup", "toolchains", `1.96.0-${triple}`, "bin");
  mkdirSync(binDir, { recursive: true });
  writeFileSync(join(binDir, "cargo"), "");
  writeFileSync(join(binDir, "rustc"), "");
  const out = prependRust1960Path({ PATH: "/usr/bin" }, home);
  if (process.platform === "darwin") {
    assert.equal(out.PATH, `${binDir}:/usr/bin`);
    assert.equal(out.RUSTUP_TOOLCHAIN, "1.96.0");
  }
});

test("isolatedDevServerOptions 注入 cn + staging 且不受临时目录 .env.local 影响", async (t) => {
  const opts = isolatedDevServerOptions(repoRoot);
  assert.equal(opts.root, repoRoot);
  assert.equal(opts.define["import.meta.env.VITE_YUNHOU_ENV"], JSON.stringify("staging"));
  assert.equal(opts.define["import.meta.env.VITE_YUNHOU_REGION"], JSON.stringify("cn"));

  // macOS tmpdir() 为 /var/... symlink；realpathSync 确保 Vite 按 root 变换模块
  const dir = realpathSync(tempHome());
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  writeFileSync(
    join(dir, ".env.local"),
    "VITE_YUNHOU_ENV=prod\nVITE_YUNHOU_REGION=intl\nVITE_LEAK=secret\n",
  );
  writeFileSync(
    join(dir, "check.js"),
    [
      "export const env = import.meta.env.VITE_YUNHOU_ENV;",
      "export const region = import.meta.env.VITE_YUNHOU_REGION;",
      "export const leak = import.meta.env.VITE_LEAK;",
      "",
    ].join("\n"),
  );

  const prevEnv = process.env.VITE_YUNHOU_ENV;
  const prevRegion = process.env.VITE_YUNHOU_REGION;
  process.env.VITE_YUNHOU_ENV = "prod";
  process.env.VITE_YUNHOU_REGION = "intl";
  try {
    const server = await startE2EServer({
      ...isolatedDevServerOptions(dir),
      configFile: false,
    });
    let body;
    try {
      const res = await fetch(`${server.origin}/check.js`);
      assert.equal(res.status, 200);
      body = await res.text();
    } finally {
      await server.close();
    }
    assert.match(body, /"VITE_YUNHOU_ENV":\s*"staging"/);
    assert.match(body, /"VITE_YUNHOU_REGION":\s*"cn"/);
    assert.doesNotMatch(body, /"prod"|"intl"|secret/);
  } finally {
    if (prevEnv === undefined) delete process.env.VITE_YUNHOU_ENV;
    else process.env.VITE_YUNHOU_ENV = prevEnv;
    if (prevRegion === undefined) delete process.env.VITE_YUNHOU_REGION;
    else process.env.VITE_YUNHOU_REGION = prevRegion;
  }
});

test("启动器入口通过 isolatedDevServerOptions 显式传递 staging/region 配置（源码 tripwire）", () => {
  const source = readFileSync(new URL("./tauri-dev-isolated.mjs", import.meta.url), "utf8");
  assert.match(source, /startE2EServer\(isolatedDevServerOptions\(projectRoot\)\)/);
});
