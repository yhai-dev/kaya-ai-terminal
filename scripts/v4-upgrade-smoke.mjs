#!/usr/bin/env node
// Kaya v4.0.0 隔离 --ephemeral 升级冒烟脚本：
// 模拟从 v3.4.0-beta.1（无 migrations.json 的旧 gateway/config.json、
// Zustand persist v67）原地升级到 v4.0.0：
// 1) Gateway 自动迁移至 migrations.version=3, app_enabled=true, enabled=false 保留, scrub_level_decoupled=true, gateway_get_status().running === true
// 2) Zustand persist v67 -> v72 迁移，移除旧运行时开关、记忆偏好与 peerHostRequests
// 3) 读取系统 Codex 的记忆状态时不返回摘要或开关
// 运行使用 secrets_backend="in_memory"，零 macOS 钥匙串弹窗，结束自动清理 ephemeral run_root。

import assert from "node:assert/strict";
import { chmodSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createPage } from "../tests/live/webdriver-page.mjs";
import { loginViaPasteToken } from "../tests/live/scenarios/boot.mjs";
import { runChild } from "./child-lifecycle.mjs";
import { assertRunRootIsolated, runProfile, writeRuntimeManifest } from "./dev-profiles.mjs";
import { startDesktopRun } from "./dev-verify-desktop.mjs";
import { prependRust1960Path } from "./tauri-dev-isolated.mjs";
import { resolveLiveInstallRoots } from "./v4-live-fixtures.mjs";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

async function waitForCondition(fn, { timeoutMs = 15_000, intervalMs = 200, label = "condition" } = {}) {
  const deadline = Date.now() + timeoutMs;
  let lastError = null;
  while (Date.now() < deadline) {
    try {
      const value = await fn();
      if (value) return value;
    } catch (err) {
      lastError = err;
    }
    await new Promise((r) => setTimeout(r, intervalMs));
  }
  throw new Error(`upgrade_smoke_timeout:${label}${lastError ? ` (${lastError.message})` : ""}`);
}

async function invokeTauri(page, command, args = {}) {
  const res = await page.browser.executeAsync((cmd, payload, done) => {
    try {
      const invoke = window.__TAURI_INTERNALS__?.invoke;
      if (typeof invoke !== "function") {
        done({ ok: false, error: "tauri_internals_invoke_missing" });
        return;
      }
      Promise.resolve(invoke(cmd, payload)).then(
        (value) => done({ ok: true, value }),
        (err) => done({ ok: false, error: err?.message || String(err) }),
      );
    } catch (err) {
      done({ ok: false, error: err?.message || String(err) });
    }
  }, command, args);
  if (!res?.ok) {
    throw new Error(`tauri_invoke_failed:${command}:${res?.error || "unknown"}`);
  }
  return res.value;
}

async function main() {
  const realHome = homedir();
  const env1960 = prependRust1960Path(process.env, realHome);
  if (env1960.PATH) process.env.PATH = env1960.PATH;
  if (env1960.RUSTUP_TOOLCHAIN) process.env.RUSTUP_TOOLCHAIN = env1960.RUSTUP_TOOLCHAIN;

  const profile = runProfile(realHome, REPO_ROOT);
  assertRunRootIsolated(profile, realHome);

  let desktop = null;
  let page = null;

  try {
    const observerExit = await runChild(
      process.execPath,
      [join(REPO_ROOT, "scripts", "build-agent-observer.mjs"), "--debug"],
      {
        spawnOptions: {
          cwd: REPO_ROOT,
          env: { ...env1960, CARGO_TARGET_DIR: profile.targetDir },
          stdio: "inherit",
        },
      },
    );
    if (observerExit !== 0) {
      throw new Error(`observer_build_failed: exit=${observerExit}`);
    }

    // 1. 预置 v3.4.0-beta.1 磁盘遗留状态（无 migrations.json）
    const kayaHome = join(profile.home, ".kaya");
    const gwDir = join(kayaHome, "gateway");
    mkdirSync(gwDir, { recursive: true, mode: 0o700 });
    const legacyGwPath = join(gwDir, "config.json");
    writeFileSync(
      legacyGwPath,
      `${JSON.stringify({
        enabled: false,
        port: 0,
        tokens: {},
        claude_direct: false,
        strict_unknown: false,
        scrub_level: "aggressive",
      })}\n`,
      { mode: 0o600 },
    );
    chmodSync(legacyGwPath, 0o600);

    const installRoots = await resolveLiveInstallRoots({ realHome, env: env1960 });
    writeRuntimeManifest(profile, {
      secrets_backend: "in_memory",
      sandbox: { install_roots: installRoots },
      scenarios: ["upgrade-smoke"],
    });

    desktop = await startDesktopRun(profile, {
      stderrSink: (chunk) => process.stderr.write(chunk),
    });
    desktop.webdriver.proxy.updateScope({ scenario_id: "upgrade-smoke", revision: 1 });
    page = await createPage({
      port: desktop.webdriver.proxyPort,
      token: desktop.webdriver.token,
    });
    await desktop.webdriver.forwarder.attachSession({
      upstreamPort: desktop.webdriver.port,
      sessionId: page.browser.sessionId,
    });

    await page.ui.waitFor(
      async () => await page.ui.visible(page.ui.byTestId("settings-btn")),
      { timeout: 60_000 },
    );

    // 2. 验证 Gateway v3 迁移与运行态
    const migrationsPath = join(gwDir, "migrations.json");
    const gwMigrations = await waitForCondition(() => {
      if (!existsSync(migrationsPath)) return null;
      return JSON.parse(readFileSync(migrationsPath, "utf8"));
    }, { timeoutMs: 20_000, label: "gateway_migrations" });
    assert.equal(gwMigrations.version, 3, "gateway migrations.json version must equal 3");

    const migratedGwConfig = JSON.parse(readFileSync(legacyGwPath, "utf8"));
    assert.equal(migratedGwConfig.app_enabled, true, "gateway app_enabled must migrate to true");
    assert.equal(migratedGwConfig.enabled, false, "gateway external enabled=false must be preserved");
    assert.equal(migratedGwConfig.scrub_level_decoupled, true, "gateway scrub_level_decoupled must migrate to true");

    const gwStatus = await waitForCondition(async () => {
      const s = await invokeTauri(page, "gateway_get_status", {});
      return s?.running === true ? s : null;
    }, { timeoutMs: 20_000, label: "gateway_get_status_running" });
    assert.equal(gwStatus.running, true);

    // 3. 验证 Zustand persist v67 -> v72 原地升级
    const seededV67 = await page.browser.execute(() => {
      const raw = JSON.parse(localStorage.getItem("kaya") || "{}");
      const baseState = raw?.state && typeof raw.state === "object" ? raw.state : {};
      const legacyState = {
        ...baseState,
        updateChannel: "beta",
        codexRuntimeEnabled: false,
        memoryBootConsolidate: true,
        peerHostRequests: [{ id: "legacy-req-1" }],
      };
      const payload = JSON.stringify({ state: legacyState, version: 67 });
      localStorage.setItem("kaya", payload);
      // App.tsx 在 mount 时注册了 pagehide -> flushPersistedState()；在 reload 前挂一条
      // 晚于它执行的 pagehide listener，避免启动期防抖队列中的 v72 状态在卸载时覆盖 v67 种子。
      window.addEventListener("pagehide", () => {
        localStorage.setItem("kaya", payload);
      }, { once: true });
      return JSON.parse(localStorage.getItem("kaya") || "{}").version;
    });
    assert.equal(seededV67, 67, "v67 seed must be written to localStorage");

    await page.browser.execute(() => {
      setTimeout(() => location.reload(), 50);
    });
    await new Promise((r) => setTimeout(r, 1_500));
    await page.ui.waitFor(
      async () => await page.ui.visible(page.ui.byTestId("settings-btn")),
      { timeout: 60_000 },
    );

    const migratedStore = await waitForCondition(async () => {
      const raw = await page.browser.execute(() => localStorage.getItem("kaya"));
      if (!raw) return null;
      const parsed = JSON.parse(raw);
      return parsed?.version === 72 ? parsed : null;
    }, { timeoutMs: 20_000, label: "zustand_v72_migration" });

    assert.equal(migratedStore.version, 72);
    assert.equal(migratedStore.state.pendingChatThread, null);
    assert.equal("codexRuntimeEnabled" in migratedStore.state, false, "must strip obsolete runtime switch");
    assert.equal("memoryBootConsolidate" in migratedStore.state, false, "must strip obsolete memory preference");
    assert.equal(migratedStore.state.updateChannel, "beta", "v67 -> v72 must preserve updateChannel=beta");
    assert.equal("peerHostRequests" in migratedStore.state, false, "v67 -> v72 must strip peerHostRequests");
    assert.equal(migratedStore.state.peerHostRequests, undefined);

    // 4. 升级后只检查共享记忆的清理状态，不读取摘要或创建会话。
    await loginViaPasteToken({});
    const memory = await invokeTauri(page, "codex_shared_memory", { includeSummary: false });
    assert.equal("enabled" in memory, false);
    assert.equal(memory.cleanup_pending, false);
    assert.equal(memory.live, null);
    assert.equal(memory.read_error, null);

    console.log(
      JSON.stringify(
        {
          ok: true,
          run_id: profile.id,
          secrets_backend: "in_memory",
          gateway: {
            migrations_version: gwMigrations.version,
            app_enabled: migratedGwConfig.app_enabled,
            enabled: migratedGwConfig.enabled,
            scrub_level_decoupled: migratedGwConfig.scrub_level_decoupled,
            running: gwStatus.running,
          },
          store: {
            from_version: 67,
            to_version: migratedStore.version,
            codexRuntimeEnabled_stripped: !("codexRuntimeEnabled" in migratedStore.state),
            memoryBootConsolidate_stripped: !("memoryBootConsolidate" in migratedStore.state),
            updateChannel: migratedStore.state.updateChannel,
            peerHostRequests_stripped: !("peerHostRequests" in migratedStore.state),
          },
          memory: { cleanup_pending: memory.cleanup_pending },
        },
        null,
        2,
      ),
    );
  } finally {
    await page?.close().catch(() => {});
    try {
      desktop?.webdriver?.forwarder?.detachSession();
    } catch {
      // ignore detach error on teardown
    }
    if (desktop) {
      await desktop.run.stop().catch(() => {});
      await desktop.closeVite().catch(() => {});
    }
    rmSync(profile.root, { recursive: true, force: true });
    assert.equal(existsSync(profile.root), false, "ephemeral upgrade-smoke run_root must be removed");
  }
}

await main();
