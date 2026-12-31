#!/usr/bin/env node

import { runChild } from "./child-lifecycle.mjs";
import { existsSync, mkdirSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
  ensureInteractiveLoginKeychain, interactiveProfile, runProfile, tauriOverride,
} from "./dev-profiles.mjs";
import { resolveLocalDevCodesignEnv } from "./macos-dev-codesign.mjs";
import { startE2EServer } from "./playwright-with-port.mjs";

// 交互 profile 的隔离网关 config.json 初始化(flag: "wx" 不覆盖语义)。
// run 模式的 { enabled: true, port: 0 } 由 Task 4 supervisor 写(见
// Task 3 端口时序),这里只服务交互入口。
export function ensureInteractiveGatewayConfig(profile) {
  const gatewayDir = join(profile.home, ".kaya", "gateway");
  const configPath = join(gatewayDir, "config.json");
  mkdirSync(gatewayDir, { recursive: true, mode: 0o700 });
  try {
    writeFileSync(
      configPath,
      `${JSON.stringify({ enabled: false, port: 0 }, null, 2)}\n`,
      { flag: "wx", mode: 0o600 },
    );
  } catch (error) {
    if (error.code !== "EEXIST") throw error;
  }
}

/**
 * 交互 profile 的本地准备(不打开任何 listener)。
 *
 * **顺序是语义**:keychain provisioning 必须**先于** gateway config ——
 * 全新 profile 缺 macOS 默认 login keychain 时启动必须在前台给出明确错误,
 * 而失败路径不能先留下 `.kaya/gateway/config.json` 这类配置残留。
 *
 * 平台可注入(`platform` / `realHome`),让 Linux CI 也能跑这条组合的
 * 单测(启动器本体只能在 macOS 上端到端跑)。生产调用不带参数,行为与
 * 真实平台逐字一致。
 */
export function provisionInteractiveProfile(profile, {
  platform = process.platform,
  realHome = homedir(),
  warn = (message) => console.warn(`[kaya-dev] ${message}`),
} = {}) {
  const keychain = ensureInteractiveLoginKeychain(profile, { platform, realHome });
  // 悬空链接按不覆盖约定原样保留,但必须提示:否则「保存凭据仍报通用
  // 错误」的原始症状会继续模糊。
  if (keychain.warning) warn(keychain.warning);
  ensureInteractiveGatewayConfig(profile);
  return { keychain };
}

export function prependRust1960Path(env, realHome = homedir()) {
  const triple = process.platform === "darwin"
    ? (process.arch === "x64" ? "x86_64-apple-darwin" : "aarch64-apple-darwin")
    : null;
  if (!triple) return { ...env };
  const rustupHome = env.RUSTUP_HOME || join(realHome, ".rustup");
  const binDir = join(rustupHome, "toolchains", `1.96.0-${triple}`, "bin");
  if (!existsSync(join(binDir, "cargo")) || !existsSync(join(binDir, "rustc"))) {
    return { ...env };
  }
  return {
    ...env,
    PATH: `${binDir}:${env.PATH || ""}`,
    RUSTUP_TOOLCHAIN: "1.96.0",
  };
}

// isolated dev 固定挂载 src-tauri/tauri.dev.conf.json（com.kaya.dev.<id> →
// cn + staging）。startE2EServer 为隔离 E2E 禁用了 envDir，不会加载
// .env.development；这里显式 define 两个公开部署常量，与 Rust identifier
// 判定保持硬对齐，同时不开放 .env.local 注入。
export function isolatedDevServerOptions(projectRoot) {
  return {
    root: projectRoot,
    define: {
      "import.meta.env.VITE_YUNHOU_ENV": JSON.stringify("staging"),
      "import.meta.env.VITE_YUNHOU_REGION": JSON.stringify("cn"),
    },
  };
}

async function main() {
  const projectRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
  const runMode = process.argv.includes("--run");
  const realHome = homedir();
  const profile = runMode
    ? runProfile(realHome, projectRoot)
    : interactiveProfile(realHome, projectRoot);
  // 本地目录准备失败时尚未打开 listener,命令可直接报错退出。
  if (!runMode) {
    // keychain provisioning 先于 gateway config:源缺失时零配置残留。
    provisionInteractiveProfile(profile);
  } else mkdirSync(profile.home, { recursive: true, mode: 0o700 });
  // isolated 模式禁用 Tauri 的 beforeDevCommand,因此在打开服务前构建 helper。
  // helper 构建不运行应用、不读取 Agent 配置;Cargo 仍使用宿主工具链位置。
  const baseEnv = prependRust1960Path(process.env, realHome);
  const observerBuild = await runChild(process.execPath, [
    fileURLToPath(new URL("./build-agent-observer.mjs", import.meta.url)), "--debug",
  ], { spawnOptions: { cwd: projectRoot, env: { ...baseEnv, CARGO_TARGET_DIR: profile.targetDir }, stdio: "inherit" } });
  if (observerBuild !== 0) { process.exitCode = observerBuild; return; }
  const ptyHostBuild = await runChild(process.execPath, [
    fileURLToPath(new URL("./build-pty-host.mjs", import.meta.url)), "--debug",
  ], { spawnOptions: { cwd: projectRoot, env: { ...baseEnv, CARGO_TARGET_DIR: profile.targetDir }, stdio: "inherit" } });
  if (ptyHostBuild !== 0) { process.exitCode = ptyHostBuild; return; }
  const server = await startE2EServer(isolatedDevServerOptions(projectRoot));
  const override = tauriOverride(profile, server.origin);
  const devCodesign = !runMode ? resolveLocalDevCodesignEnv({ realHome, env: baseEnv }) : {};
  const env = { ...baseEnv, ...profile.env, ...devCodesign };
  console.log(`[kaya-dev] profile：${profile.id}${runMode ? `（run ${profile.checkoutId}）` : ""}`);
  console.log(`[kaya-dev] dev URL：${server.origin}`);
  console.log(`[kaya-dev] 独立 HOME：${profile.home}`);
  console.log(`[kaya-dev] Cargo target：${profile.targetDir}`);
  console.log(`[kaya-dev] 网关端口由操作系统分配；Keychain 使用 dev profile 独立命名空间；codesign=${devCodesign.KAYA_DEV_CODESIGN_IDENTITY ? "Kaya Local Dev" : "adhoc"}`);

  try {
    process.exitCode = await runChild(process.execPath, [
      fileURLToPath(new URL("../node_modules/@tauri-apps/cli/tauri.js", import.meta.url)),
      "dev", "--config", "src-tauri/tauri.dev.conf.json",
      "--config", JSON.stringify(override),
    ], { spawnOptions: { cwd: projectRoot, env, stdio: "inherit" }, onStop: () => server.close() });
  } finally {
    await server.close();
  }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  await main().catch((error) => {
    console.error(`[kaya-dev] ${error.message}`);
    process.exitCode = 1;
  });
}
