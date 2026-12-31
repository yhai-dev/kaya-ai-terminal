import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readlinkSync, realpathSync, renameSync, rmSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import {
  createSandboxWorkspace,
  resolveAgyInstallRoot,
  resolveLiveInstallRoots,
} from "./v4-live-fixtures.mjs";
import {
  V4_SCENARIOS,
  inspectDeepSeekReadiness,
  installTempAgySymlink,
  readPrivacyEventMetadata,
  renderMarkdownReport,
  writeV4Report,
} from "./v4-live-scenarios.mjs";
import { checkoutIdForPath, runProfile } from "./dev-profiles.mjs";
import {
  createControlServer,
  ensurePersistentVerifyLoginKeychain,
  hasVisibleTerminalPanel,
  parseV4Args,
  persistentVerifyRunId,
  requestControl,
} from "./v4-live-verify.mjs";

function makeTempDir(t) {
  const dir = mkdtempSync(join(tmpdir(), "kaya-v4-live-test-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

test("parseV4Args accepts valid subcommands/scenarios and rejects invalid args", () => {
  assert.deepEqual(parseV4Args(["serve"]), { ok: true, command: "serve", keep: false, persistent: true });
  assert.deepEqual(parseV4Args(["serve", "--keep"]), { ok: true, command: "serve", keep: true, persistent: true });
  assert.deepEqual(parseV4Args(["serve", "--persistent"]), { ok: true, command: "serve", keep: false, persistent: true });
  assert.deepEqual(parseV4Args(["serve", "--ephemeral"]), { ok: true, command: "serve", keep: false, persistent: false });
  assert.deepEqual(parseV4Args(["serve", "--ephemeral", "--keep"]), { ok: true, command: "serve", keep: true, persistent: false });
  assert.deepEqual(parseV4Args(["wait-ready"]), { ok: true, command: "wait-ready", timeoutMs: 600_000 });
  assert.deepEqual(parseV4Args(["wait-ready", "--timeout-ms", "1500"]), { ok: true, command: "wait-ready", timeoutMs: 1500 });
  assert.deepEqual(parseV4Args(["status"]), { ok: true, command: "status" });
  assert.deepEqual(parseV4Args(["stop"]), { ok: true, command: "stop" });
  assert.deepEqual(parseV4Args(["run", "preflight"]), { ok: true, command: "run", scenarios: ["preflight"] });
  assert.deepEqual(parseV4Args(["run", "v11", "v12"]), { ok: true, command: "run", scenarios: ["v11", "v12"] });
  assert.deepEqual(parseV4Args(["run", "all"]), { ok: true, command: "run", scenarios: [...V4_SCENARIOS] });
  assert.equal(V4_SCENARIOS.includes("v11"), true);
  assert.equal(V4_SCENARIOS.includes("v12"), true);

  assert.equal(parseV4Args([]).ok, false);
  assert.equal(parseV4Args(["unknown"]).ok, false);
  assert.equal(parseV4Args(["serve", "--bogus"]).ok, false);
  assert.equal(parseV4Args(["wait-ready", "--timeout-ms", "0"]).ok, false);
  assert.equal(parseV4Args(["run"]).ok, false);
  assert.equal(parseV4Args(["run", "v99"]).ok, false);
});

test("createSandboxWorkspace builds project-a + worktree wt2 + project-b + unbound-dir with passing tests", (t) => {
  const root = makeTempDir(t);
  const ws = createSandboxWorkspace(join(root, "workspace"));

  assert.equal(existsSync(join(ws.projectA, ".git")), true);
  assert.equal(existsSync(join(ws.projectAWt2, ".git")), true);
  assert.equal(existsSync(join(ws.projectB, ".git")), true);
  assert.equal(existsSync(join(ws.unboundDir, ".git")), false);

  const commonA = spawnSync("git", ["-C", ws.projectA, "rev-parse", "--path-format=absolute", "--git-common-dir"], { encoding: "utf8" });
  const commonWt2 = spawnSync("git", ["-C", ws.projectAWt2, "rev-parse", "--path-format=absolute", "--git-common-dir"], { encoding: "utf8" });
  assert.equal(commonA.status, 0);
  assert.equal(commonWt2.status, 0);
  assert.equal(realpathSync(commonWt2.stdout.trim()), realpathSync(join(ws.projectA, ".git")));

  const commonB = spawnSync("git", ["-C", ws.projectB, "rev-parse", "--path-format=absolute", "--git-common-dir"], { encoding: "utf8" });
  assert.equal(commonB.status, 0);
  assert.notEqual(realpathSync(commonB.stdout.trim()), realpathSync(commonA.stdout.trim()));

  const testRun = spawnSync("node", ["--test"], { cwd: ws.projectA, encoding: "utf8" });
  assert.equal(testRun.status, 0, testRun.stderr || testRun.stdout);
});

test("resolveAgyInstallRoot & resolveLiveInstallRoots enforce safe root boundaries and deduplicate", async () => {
  const fakeHome = "/Users/fake-home";
  const good = resolveAgyInstallRoot({
    homeDir: fakeHome,
    whichImpl: () => "/Users/fake-home/.local/bin/agy",
    realpathImpl: (p) => p,
  });
  assert.equal(good, "/Users/fake-home/.local/bin");

  for (const unsafeBin of [
    "/agy",
    "/tmp/agy",
    "/private/tmp/agy",
    "/var/tmp/agy",
    "/Users/fake-home/agy",
    "relative/agy",
  ]) {
    assert.equal(
      resolveAgyInstallRoot({
        homeDir: fakeHome,
        whichImpl: () => unsafeBin,
        realpathImpl: (p) => p,
      }),
      null,
      `expected null for ${unsafeBin}`,
    );
  }

  const merged = await resolveLiveInstallRoots({
    resolveBaseRoots: async () => ["/opt/homebrew/bin", "/Users/fake-home/.local/bin"],
    realHome: fakeHome,
    whichImpl: () => "/Users/fake-home/.local/bin/agy",
    realpathImpl: (p) => p,
  });
  assert.deepEqual(merged, ["/opt/homebrew/bin", "/Users/fake-home/.local/bin"]);
});

test("createControlServer authenticates token, serves /status, and serializes /scenario/run", async (t) => {
  const token = randomBytes(18).toString("base64url");
  let stopped = false;
  const server = await createControlServer({
    token,
    getStatus: () => ({ ready: true, run_id: "0123456789ab" }),
    onRunScenario: async (scenario) => ({
      result: { scenario_id: scenario, status: "proven", summary: "ok" },
      report_paths: { jsonPath: "/tmp/r.json", mdPath: "/tmp/r.md" },
    }),
    onStop: async () => {
      stopped = true;
    },
  });
  t.after(async () => {
    await server.close();
  });

  const base = `http://127.0.0.1:${server.port}`;
  const unauth = await fetch(`${base}/status`);
  assert.equal(unauth.status, 401);

  const wrong = await fetch(`${base}/status`, { headers: { "x-kaya-v4-token": "wrong" } });
  assert.equal(wrong.status, 401);

  const okStatus = await fetch(`${base}/status`, { headers: { "x-kaya-v4-token": token } });
  assert.equal(okStatus.status, 200);
  const statusJson = await okStatus.json();
  assert.equal(statusJson.ready, true);
  assert.equal(statusJson.run_id, "0123456789ab");

  const runBad = await fetch(`${base}/scenario/run`, {
    method: "POST",
    headers: { "x-kaya-v4-token": token, "content-type": "application/json" },
    body: JSON.stringify({ scenario: "invalid" }),
  });
  assert.equal(runBad.status, 400);

  const runGood = await fetch(`${base}/scenario/run`, {
    method: "POST",
    headers: { "x-kaya-v4-token": token, "content-type": "application/json" },
    body: JSON.stringify({ scenario: "preflight" }),
  });
  assert.equal(runGood.status, 200);
  const runJson = await runGood.json();
  assert.equal(runJson.result.status, "proven");

  const stopRes = await fetch(`${base}/stop`, {
    method: "POST",
    headers: { "x-kaya-v4-token": token },
  });
  assert.equal(stopRes.status, 200);
  await new Promise((r) => setTimeout(r, 20));
  assert.equal(stopped, true);
});

test("inspectDeepSeekReadiness and writeV4Report omit secrets and produce 0600 reports", (t) => {
  const root = makeTempDir(t);
  const reportDir = join(root, "reports");
  mkdirSync(reportDir, { recursive: true });

  const readiness = inspectDeepSeekReadiness({
    providers: [
      {
        id: "p_12345678",
        name: "DeepSeek",
        preset_id: "deepseek",
        openai: { base_url: "https://api.deepseek.com", wire: "responses", enabled: true },
        models: [{ id: "deepseek-flash" }],
      },
    ],
    overview: { bindings: {}, key_present: { p_12345678: true } },
    gateway: { enabled: true, running: true, port: 41234 },
    activeModelId: "p_12345678:deepseek-flash",
  });
  assert.equal(readiness.ready, true);
  assert.equal(readiness.gateway_port, 41234);

  const report = {
    run_id: "0123456789ab",
    checkout_id: "abcdef012345",
    started_at: "2026-12-07T00:00:00.000Z",
    updated_at: "2026-12-07T00:01:00.000Z",
    overall_status: "proven",
    scenarios: {
      preflight: {
        scenario_id: "preflight",
        status: "proven",
        duration_ms: 42,
        summary: "gateway=127.0.0.1:41234",
        checks: [{ name: "gateway_running", ok: true, detail: "127.0.0.1:41234" }],
        findings: [],
        screenshots: ["/tmp/preflight.png"],
      },
    },
  };
  const { jsonPath, mdPath } = writeV4Report({ reportDir, runId: "0123456789ab", report });
  assert.equal(statSync(jsonPath).mode & 0o777, 0o600);
  assert.equal(statSync(mdPath).mode & 0o777, 0o600);

  const md = readFileSync(mdPath, "utf8");
  assert.equal(md, renderMarkdownReport(report));
  assert.doesNotMatch(md, /sk-|api_key|proxy\.token/i);
  assert.match(md, /Kaya v4\.0\.0/);
});

test("readPrivacyEventMetadata omits original secret and token fields", (t) => {
  const home = makeTempDir(t);
  const gwDir = join(home, ".kaya", "gateway");
  mkdirSync(gwDir, { recursive: true });
  writeFileSync(
    join(gwDir, "privacy-events.jsonl"),
    `${JSON.stringify({
      ts: "2026-12-07T00:00:00.000Z",
      record_type: "tokenize",
      agent: "codex",
      route_entry: "openai",
      category: "api-key",
      action: "tokenized",
      field_path: "/input/0/content",
      original: "sk-MUST-NEVER-BE-EXPOSED",
      token: "[TOKEN:123]",
      occurrences: 1,
      restore_count: 1,
    })}\n`,
  );

  const meta = readPrivacyEventMetadata(home);
  assert.equal(meta.length, 1);
  assert.equal(meta[0].category, "api-key");
  assert.equal("original" in meta[0], false);
  assert.equal("token" in meta[0], false);
  assert.doesNotMatch(JSON.stringify(meta), /sk-MUST-NEVER-BE-EXPOSED|\[TOKEN:123\]/);
});

test("persistentVerifyRunId is deterministic 12-char lowercase hex distinct from checkoutId", () => {
  const idA = persistentVerifyRunId("/tmp/repo-a");
  const idA2 = persistentVerifyRunId("/tmp/repo-a");
  const idB = persistentVerifyRunId("/tmp/repo-b");
  assert.equal(idA, idA2);
  assert.notEqual(idA, idB);
  assert.match(idA, /^[a-z0-9]{12}$/);
  assert.notEqual(idA, checkoutIdForPath("/tmp/repo-a"));
});

test("ensurePersistentVerifyLoginKeychain links missing keychain, preserves existing/dangling, and fails safely", (t) => {
  const realHome = makeTempDir(t);
  const kcDir = join(realHome, "Library", "Keychains");
  const source = join(kcDir, "login.keychain-db");
  const base = runProfile(realHome, "/tmp/repo-a", persistentVerifyRunId("/tmp/repo-a"));
  const persistentProfile = { ...base, persistent: true };

  // Fails cleanly without creating Library dir if real login keychain is missing
  assert.throws(
    () => ensurePersistentVerifyLoginKeychain(persistentProfile, { platform: "darwin", realHome }),
    /default login keychain not found/,
  );
  assert.equal(existsSync(join(persistentProfile.home, "Library")), false);

  // Rejects non-persistent profile before any fs operation
  assert.throws(
    () => ensurePersistentVerifyLoginKeychain({ ...base, persistent: false }, { platform: "darwin", realHome }),
    /requires persistent run profile/,
  );

  // Creates symlink when real login keychain exists
  mkdirSync(kcDir, { recursive: true });
  writeFileSync(source, "real-keychain-data");
  const created = ensurePersistentVerifyLoginKeychain(persistentProfile, { platform: "darwin", realHome });
  const target = join(persistentProfile.home, "Library", "Keychains", "login.keychain-db");
  assert.equal(created.created, true);
  assert.equal(lstatSync(target).isSymbolicLink(), true);
  assert.equal(readlinkSync(target), source);

  // Idempotent on second call
  const second = ensurePersistentVerifyLoginKeychain(persistentProfile, { platform: "darwin", realHome });
  assert.equal(second.created, false);
  assert.equal(second.dangling, undefined);

  // Preserves existing regular file
  const fileBase = runProfile(realHome, "/tmp/repo-file", persistentVerifyRunId("/tmp/repo-file"));
  const fileProfile = { ...fileBase, persistent: true };
  const fileTarget = join(fileProfile.home, "Library", "Keychains", "login.keychain-db");
  mkdirSync(join(fileProfile.home, "Library", "Keychains"), { recursive: true });
  writeFileSync(fileTarget, "custom-keychain");
  const preservedFile = ensurePersistentVerifyLoginKeychain(fileProfile, { platform: "darwin", realHome });
  assert.equal(preservedFile.created, false);
  assert.equal(lstatSync(fileTarget).isSymbolicLink(), false);
  assert.equal(readFileSync(fileTarget, "utf8"), "custom-keychain");

  // Preserves dangling symlink and emits warning
  const danglingBase = runProfile(realHome, "/tmp/repo-dangling", persistentVerifyRunId("/tmp/repo-dangling"));
  const danglingProfile = { ...danglingBase, persistent: true };
  const danglingTarget = join(danglingProfile.home, "Library", "Keychains", "login.keychain-db");
  const gone = join(realHome, "gone.keychain-db");
  mkdirSync(join(danglingProfile.home, "Library", "Keychains"), { recursive: true });
  symlinkSync(gone, danglingTarget);
  const danglingRes = ensurePersistentVerifyLoginKeychain(danglingProfile, { platform: "darwin", realHome });
  assert.equal(danglingRes.created, false);
  assert.equal(danglingRes.dangling, true);
  assert.match(danglingRes.warning, /dangling symlink/);
  assert.equal(readlinkSync(danglingTarget), gone);
});

test("hasVisibleTerminalPanel handles multi-tab hidden earlier tabs and all-hidden cases", async () => {
  const mkUi = (states) => ({
    byTestIdAll: async () => states.map((visible) => ({ visible })),
    visible: async (el) => el.visible === true,
  });

  assert.equal(await hasVisibleTerminalPanel(mkUi([false, false, true])), true);
  assert.equal(await hasVisibleTerminalPanel(mkUi([true])), true);
  assert.equal(await hasVisibleTerminalPanel(mkUi([false, false])), false);
  assert.equal(await hasVisibleTerminalPanel(mkUi([])), false);
});

test("requestControl works via node:http without undici 300s headersTimeout and enforces explicit timeout", async (t) => {
  const token = randomBytes(18).toString("base64url");
  const server = await createControlServer({
    token,
    getStatus: () => ({ ready: true }),
    onRunScenario: async (scenario) => {
      if (scenario === "v4") {
        await new Promise((r) => setTimeout(r, 120));
      }
      return { result: { scenario_id: scenario, status: "proven" } };
    },
    onStop: async () => {},
  });
  t.after(async () => {
    await server.close();
  });

  const session = { control_port: server.port, control_token: token };
  const okRes = await requestControl(session, "POST", "/scenario/run", { scenario: "preflight" }, 2_000);
  assert.equal(okRes.ok, true);
  assert.equal(okRes.result.scenario_id, "preflight");

  await assert.rejects(
    requestControl(session, "POST", "/scenario/run", { scenario: "v4" }, 30),
    /v4_control_timeout:30/,
  );
  await new Promise((r) => setTimeout(r, 130));
});

test("installTempAgySymlink creates/cleans fresh symlink, backs up regular/valid/dangling targets, and restores idempotently", (t) => {
  const root = makeTempDir(t);
  const fixtureA = join(root, "fixture-agy-a");
  const fixtureB = join(root, "fixture-agy-b");
  writeFileSync(fixtureA, "#!/bin/sh\necho a\n");
  writeFileSync(fixtureB, "#!/bin/sh\necho b\n");

  // 1) 原先不存在 ~/.local/bin/agy：创建临时 symlink，restore 后彻底清除且幂等。
  const homeFresh = join(root, "home-fresh");
  mkdirSync(homeFresh, { recursive: true });
  const fresh = installTempAgySymlink(homeFresh, fixtureA);
  assert.equal(fresh.hadExisting, false);
  assert.equal(lstatSync(fresh.agyLink).isSymbolicLink(), true);
  assert.equal(readlinkSync(fresh.agyLink), fixtureA);
  fresh.restore();
  assert.throws(() => lstatSync(fresh.agyLink), { code: "ENOENT" });
  fresh.restore();

  // 2) 原先存在普通文件：备份原文件，即使中途替换过目标，restore 后完整恢复原内容。
  const homeRegular = join(root, "home-regular");
  const regularBinDir = join(homeRegular, ".local", "bin");
  mkdirSync(regularBinDir, { recursive: true });
  const regularLink = join(regularBinDir, "agy");
  writeFileSync(regularLink, "ORIGINAL_REAL_AGY_BINARY");
  const regInstall = installTempAgySymlink(homeRegular, fixtureA);
  assert.equal(regInstall.hadExisting, true);
  assert.equal(lstatSync(regularLink).isSymbolicLink(), true);
  assert.equal(readlinkSync(regularLink), fixtureA);
  // 模拟 v11 中途 renameSync 原子替换 agyLink
  const tmpSwap = join(regularBinDir, "agy.tmp");
  symlinkSync(fixtureB, tmpSwap);
  renameSync(tmpSwap, regularLink);
  assert.equal(readlinkSync(regularLink), fixtureB);
  regInstall.restore();
  assert.equal(lstatSync(regularLink).isSymbolicLink(), false);
  assert.equal(readFileSync(regularLink, "utf8"), "ORIGINAL_REAL_AGY_BINARY");

  // 3) 原先存在有效 symlink 与悬空 symlink：均备份并在 restore 后原样恢复指向目标。
  const homeSymlink = join(root, "home-symlink");
  const symBinDir = join(homeSymlink, ".local", "bin");
  mkdirSync(symBinDir, { recursive: true });
  const origTarget = join(root, "real-installed-agy");
  writeFileSync(origTarget, "REAL_SYMLINK_TARGET");
  const symLink = join(symBinDir, "agy");
  symlinkSync(origTarget, symLink);
  const symInstall = installTempAgySymlink(homeSymlink, fixtureA);
  assert.equal(symInstall.hadExisting, true);
  assert.equal(readlinkSync(symLink), fixtureA);
  symInstall.restore();
  assert.equal(lstatSync(symLink).isSymbolicLink(), true);
  assert.equal(readlinkSync(symLink), origTarget);

  const homeDangling = join(root, "home-dangling");
  const danglingBinDir = join(homeDangling, ".local", "bin");
  mkdirSync(danglingBinDir, { recursive: true });
  const missingTarget = join(root, "missing-agy-target");
  const danglingLink = join(danglingBinDir, "agy");
  symlinkSync(missingTarget, danglingLink);
  const danglingInstall = installTempAgySymlink(homeDangling, fixtureA);
  assert.equal(danglingInstall.hadExisting, true);
  assert.equal(readlinkSync(danglingLink), fixtureA);
  danglingInstall.restore();
  assert.equal(lstatSync(danglingLink).isSymbolicLink(), true);
  assert.equal(readlinkSync(danglingLink), missingTarget);
});

test("记忆验证只在明确标记的临时隔离 profile 中确认清空", async () => {
  const { canPurgeVerificationMemory } = await import("./v4-live-scenarios.mjs");
  for (const persistent of [true, false, undefined]) {
    for (const profilePersistent of [true, false, undefined]) {
      assert.equal(canPurgeVerificationMemory({ persistent, profile: { persistent: profilePersistent } }),
        persistent === false && profilePersistent === false);
    }
  }
});

test("真机脚本与升级检查仅使用系统 Codex 的记忆接口", () => {
  for (const name of ["v4-live-scenarios", "v4-upgrade-smoke"]) {
    const script = readFileSync(new URL("./" + name + ".mjs", import.meta.url), "utf8");
    assert.doesNotMatch(script, /["']memory_(?:service|list|delete|export|purge|migrate)|memory-scope-|memory-worker-|composer-runtime-(?:codex|kaya)/);
    assert.match(script, /codex_shared_memory/);
    assert.doesNotMatch(script, /codex-automatic-memory|codex-memory-stop|memory_toggle_round_trip|memory\.enabled|setPreference\(/);
    if (name === "v4-live-scenarios") {
      assert.match(script, /find\("memory-automatic"\)/);
      assert.match(script, /data-has-thread/);
      assert.match(script, /if \(ephemeral\) \{[^}]*clickVisible\(page\.ui, "codex-memory-confirm"\)/);
    }
  }
});

test("V7 与 V8 真机验收契约对齐桌面内置模型可见性、Limited 适配兼容与 Supervisor 独立拒绝内置模型", async () => {
  const scenariosMod = await import("./v4-live-scenarios.mjs");
  assert.equal(typeof scenariosMod.evaluateV7ModelPickerMenu, "function");
  assert.equal(typeof scenariosMod.evaluateV7LibraryGatewayRouting, "function");
  assert.equal(typeof scenariosMod.evaluateV8BuiltinAndSupervisorGate, "function");

  const dsReadiness = {
    deepseek_providers: [
      { provider_id: "p1", has_key: true, models: ["deepseek-chat", "deepseek-flash"] },
      { provider_id: "p_nokey", has_key: false, models: ["deepseek-chat"] },
    ],
  };

  // V7: 模型切换器须同时展示已激活的目标模型库条目与内置模型分组，绝不可将内置条目自身当作模型库候选
  assert.equal(
    scenariosMod.evaluateV7ModelPickerMenu(
      ["model-item-builtin-follow-default", "model-item-builtin-deepseek-v4", "model-item-p1:deepseek-chat"],
      "p1:deepseek-chat",
      dsReadiness,
    ).ok,
    true,
  );
  assert.equal(
    scenariosMod.evaluateV7ModelPickerMenu(
      ["model-item-builtin", "model-item-p1:deepseek-chat"],
      "p1:deepseek-chat",
      dsReadiness,
    ).ok,
    true,
  );
  // 反例：模型切换未成功仍停留在 builtin 且菜单仅含静态 model-item-builtin 时必须判失败
  const builtinFallbackOnly = scenariosMod.evaluateV7ModelPickerMenu(
    ["model-item-builtin"],
    "builtin",
    dsReadiness,
  );
  assert.equal(builtinFallbackOnly.ok, false);
  assert.equal(builtinFallbackOnly.isLibraryActive, false);
  assert.equal(builtinFallbackOnly.hasActiveLibrary, false);
  assert.equal(
    scenariosMod.evaluateV7ModelPickerMenu(
      ["model-item-builtin-follow-default", "model-item-p1:deepseek-chat"],
      "builtin",
      dsReadiness,
    ).ok,
    false,
  );
  assert.equal(
    scenariosMod.evaluateV7ModelPickerMenu(
      ["model-item-builtin", "model-item-p_nokey:deepseek-chat"],
      "p_nokey:deepseek-chat",
      dsReadiness,
    ).ok,
    false,
  );
  assert.equal(
    scenariosMod.evaluateV7ModelPickerMenu(
      ["model-item-builtin", "model-item-p_other:gpt-4o"],
      "p_other:gpt-4o",
      dsReadiness,
    ).ok,
    false,
  );
  assert.equal(
    scenariosMod.evaluateV7ModelPickerMenu(["model-item-p1:deepseek-chat"], "p1:deepseek-chat", dsReadiness).ok,
    false,
  );
  assert.equal(
    scenariosMod.evaluateV7ModelPickerMenu(["model-item-builtin-follow-default"], "p1:deepseek-chat", dsReadiness).ok,
    false,
  );

  // V7 路由归属核验：仅当菜单确认切换到目标模型库且网关记账的 route_entry 精确匹配该模型库 ID 且 outcome === "completed"、无冲突路由时才通过
  const okMenu = scenariosMod.evaluateV7ModelPickerMenu(
    ["model-item-builtin-follow-default", "model-item-p1:deepseek-chat"],
    "p1:deepseek-chat",
    dsReadiness,
  );
  assert.equal(
    scenariosMod.evaluateV7LibraryGatewayRouting({
      pickerMenu: okMenu,
      activeModelId: "p1:deepseek-chat",
      readiness: dsReadiness,
      routed: { has_error: false, text: "V7_CHAT_OK" },
      requestEvents: [{ agent: "kaya_codex_chat", route_entry: "p1:deepseek-chat", outcome: "completed" }],
    }).ok,
    true,
  );
  // 若网关实际记账落在 builtin:default（或其它路由），即使 agent 为 kaya_codex_chat 也必须拒绝
  assert.equal(
    scenariosMod.evaluateV7LibraryGatewayRouting({
      pickerMenu: okMenu,
      activeModelId: "p1:deepseek-chat",
      readiness: dsReadiness,
      routed: { has_error: false, text: "V7_CHAT_OK" },
      requestEvents: [{ agent: "kaya_codex_chat", route_entry: "builtin:default", outcome: "completed" }],
    }).ok,
    false,
  );
  assert.equal(
    scenariosMod.evaluateV7LibraryGatewayRouting({
      pickerMenu: builtinFallbackOnly,
      activeModelId: "builtin",
      readiness: dsReadiness,
      routed: { has_error: false, text: "V7_CHAT_OK" },
      requestEvents: [{ agent: "kaya_codex_chat", route_entry: "builtin:default", outcome: "completed" }],
    }).ok,
    false,
  );

  // V8: Chat 内置模型须为 Limited + adapter_responses_to_chat + usable_in_codex=true，同时 Supervisor 独立拒绝内置模型
  const validCompat = [
    {
      provider_id: "builtin",
      model_id: "",
      is_builtin: true,
      status: "limited",
      reason_code: "adapter_responses_to_chat",
      usable_in_codex: true,
    },
  ];
  assert.deepEqual(
    scenariosMod.evaluateV8BuiltinAndSupervisorGate({
      compatibility: validCompat,
      builtinSelected: true,
      supervisionExpanded: true,
      supervisionHasForm: false,
      supervisionHasNotice: true,
      supervisorReqDelta: 0,
      restoredLibraryOk: true,
    }),
    { ok: true, chatBuiltinOk: true, supervisorRejectsBuiltin: true, restoredLibraryOk: true },
  );
  // 旧版 builtin_chat_unsupported 或 Supervisor 暴露表单均必须判失败
  assert.equal(
    scenariosMod.evaluateV8BuiltinAndSupervisorGate({
      compatibility: [
        {
          provider_id: "builtin",
          model_id: "",
          is_builtin: true,
          status: "incompatible",
          reason_code: "builtin_chat_unsupported",
          usable_in_codex: false,
        },
      ],
      builtinSelected: true,
      supervisionExpanded: true,
      supervisionHasForm: false,
      supervisionHasNotice: true,
      supervisorReqDelta: 0,
    }).ok,
    false,
  );
  assert.equal(
    scenariosMod.evaluateV8BuiltinAndSupervisorGate({
      compatibility: validCompat,
      builtinSelected: true,
      supervisionExpanded: true,
      supervisionHasForm: true,
      supervisionHasNotice: false,
      supervisorReqDelta: 0,
    }).ok,
    false,
  );
  assert.equal(
    scenariosMod.evaluateV8BuiltinAndSupervisorGate({
      compatibility: validCompat,
      builtinSelected: true,
      supervisionExpanded: true,
      supervisionHasForm: false,
      supervisionHasNotice: true,
      supervisorReqDelta: 1,
    }).ok,
    false,
  );
  assert.equal(
    scenariosMod.evaluateV8BuiltinAndSupervisorGate({
      compatibility: validCompat,
      builtinSelected: true,
      supervisionExpanded: true,
      supervisionHasForm: false,
      supervisionHasNotice: true,
      supervisorReqDelta: 0,
      restoredLibraryOk: false,
    }).ok,
    false,
  );

  const script = readFileSync(new URL("./v4-live-scenarios.mjs", import.meta.url), "utf8");
  assert.doesNotMatch(script, /builtin_chat_unsupported/);
  assert.doesNotMatch(script, /!items\.some\(\(item\)\s*=>\s*item\.dataset\.testid\.startsWith\("model-item-builtin"\)\)/);
});

test("V7 模型切换失败回退、空模型列表、路由结局冲突与全子场景未确认短路回归", async () => {
  const scenariosMod = await import("./v4-live-scenarios.mjs");
  assert.equal(typeof scenariosMod.isConfirmedDeepSeekLibraryModelId, "function");
  assert.equal(typeof scenariosMod.ensureDeepSeekActiveModel, "function");
  assert.equal(typeof scenariosMod.confirmModelSwitchByTestId, "function");
  assert.equal(typeof scenariosMod.runGuardedV7LibrarySend, "function");

  // 1) Y1-A: 供应商模型列表为空时，绝不允许将任意复合 ID 认作已确认模型库条目
  const emptyModelsReadiness = {
    deepseek_providers: [
      { provider_id: "p_empty", has_key: true, models: [] },
    ],
  };
  assert.equal(
    scenariosMod.isConfirmedDeepSeekLibraryModelId("p_empty:deepseek-chat", emptyModelsReadiness),
    false,
  );
  assert.equal(
    scenariosMod.evaluateV7ModelPickerMenu(
      ["model-item-builtin", "model-item-p_empty:deepseek-chat"],
      "p_empty:deepseek-chat",
      emptyModelsReadiness,
    ).ok,
    false,
  );

  // 2) Y1-A: 两个已配置模型之间切换失败（例如原为 p1:deepseek-vision，尝试切 p1:deepseek-flash 失败仍停留在旧模型），必须返回 null 而非旧模型
  const multiModelReadiness = {
    deepseek_providers: [
      { provider_id: "p1", has_key: true, models: ["deepseek-vision", "deepseek-flash"] },
    ],
  };
  const makeMockPage = ({ initialModelId, switchSucceeds, rowExists = true, clickThrows = false }) => {
    let active = initialModelId;
    return {
      readOnly: {
        async activeModelId() {
          return active;
        },
      },
      browser: {
        async keys() {},
        async pause() {},
        $(selector) {
          return { kind: "selector", selector };
        },
      },
      ui: {
        browser: {
          async keys() {},
          async pause() {},
          $(selector) {
            return { kind: "selector", selector };
          },
        },
        async clickTestId() {},
        async visible(el) {
          if (el && el.isModelRow) return rowExists;
          return false;
        },
        byTestId(id) {
          return { kind: "testid", id };
        },
        async waitTestId(id) {
          if (id === "model-switcher-btn") {
            return { isModelRow: false, async click() {} };
          }
          if (!rowExists) return null;
          return {
            isModelRow: true,
            async click() {
              if (clickThrows) throw new Error("click_failed");
              if (switchSucceeds && id.startsWith("model-item-")) {
                active = id.slice("model-item-".length);
              }
            },
          };
        },
        async waitFor(fn) {
          const val = await fn();
          if (!val) throw new Error("timeout");
          return val;
        },
      },
    };
  };

  // 2a) 从 p1:deepseek-vision 切 p1:deepseek-flash 失败（仍停留在 p1:deepseek-vision）-> 必须返回 null，且受控发送次数为 0
  const failedSwitchFromVisionPage = makeMockPage({
    initialModelId: "p1:deepseek-vision",
    switchSucceeds: false,
  });
  const failedSwitchResult = await scenariosMod.ensureDeepSeekActiveModel(
    failedSwitchFromVisionPage,
    multiModelReadiness,
  );
  assert.equal(failedSwitchResult, null);

  let sendCountOnFailedSwitch = 0;
  const guardedFailedSend = await scenariosMod.runGuardedV7LibrarySend(
    failedSwitchResult,
    multiModelReadiness,
    async () => {
      sendCountOnFailedSwitch += 1;
      return { sent: true };
    },
  );
  assert.equal(guardedFailedSend.allowed, false);
  assert.equal(sendCountOnFailedSwitch, 0);

  // 2b) 从 builtin 切 p1:deepseek-flash 失败（菜单项缺失）-> 必须返回 null，受控发送次数为 0
  const failedSwitchFromBuiltinPage = makeMockPage({
    initialModelId: "builtin",
    switchSucceeds: false,
    rowExists: false,
  });
  assert.equal(
    await scenariosMod.ensureDeepSeekActiveModel(failedSwitchFromBuiltinPage, multiModelReadiness),
    null,
  );

  // 2c) 已激活合格非 vision 模型 p1:deepseek-flash 时，允许直接复用；从 vision 切换成功时返回 p1:deepseek-flash
  const alreadyReadyPage = makeMockPage({
    initialModelId: "p1:deepseek-flash",
    switchSucceeds: false,
  });
  assert.equal(
    await scenariosMod.ensureDeepSeekActiveModel(alreadyReadyPage, multiModelReadiness),
    "p1:deepseek-flash",
  );
  const succeededSwitchPage = makeMockPage({
    initialModelId: "p1:deepseek-vision",
    switchSucceeds: true,
  });
  const confirmedFlash = await scenariosMod.ensureDeepSeekActiveModel(
    succeededSwitchPage,
    multiModelReadiness,
  );
  assert.equal(confirmedFlash, "p1:deepseek-flash");

  // 2d) Vision 子场景 confirmModelSwitchByTestId：点击失败或未实际切到目标 visionModelId 时返回 null，零发送
  const failedVisionSwitchPage = makeMockPage({
    initialModelId: "p1:deepseek-flash",
    switchSucceeds: false,
  });
  assert.equal(
    await scenariosMod.confirmModelSwitchByTestId(failedVisionSwitchPage, "p1:deepseek-vision"),
    null,
  );
  const succeededVisionSwitchPage = makeMockPage({
    initialModelId: "p1:deepseek-flash",
    switchSucceeds: true,
  });
  assert.equal(
    await scenariosMod.confirmModelSwitchByTestId(succeededVisionSwitchPage, "p1:deepseek-vision"),
    "p1:deepseek-vision",
  );

  // 3) Y1-B: 网关请求事件结局（outcome）与混合冲突路由负向场景
  const okMenu = scenariosMod.evaluateV7ModelPickerMenu(
    ["model-item-builtin-follow-default", "model-item-p1:deepseek-flash"],
    "p1:deepseek-flash",
    multiModelReadiness,
  );
  assert.equal(okMenu.ok, true);

  // 3a) 目标路由为 upstream_error 而另一路由（builtin:default）completed -> 必须判失败
  assert.equal(
    scenariosMod.evaluateV7LibraryGatewayRouting({
      pickerMenu: okMenu,
      activeModelId: "p1:deepseek-flash",
      readiness: multiModelReadiness,
      routed: { has_error: false, text: "V7_CHAT_OK" },
      requestEvents: [
        { agent: "kaya_codex_chat", route_entry: "p1:deepseek-flash", outcome: "upstream_error", upstream_status: 502 },
        { agent: "kaya_codex_chat", route_entry: "builtin:default", outcome: "completed", upstream_status: 200 },
      ],
    }).ok,
    false,
  );
  // 3b) 仅有目标路由的取消/失败事件（无 completed）-> 必须判失败
  assert.equal(
    scenariosMod.evaluateV7LibraryGatewayRouting({
      pickerMenu: okMenu,
      activeModelId: "p1:deepseek-flash",
      readiness: multiModelReadiness,
      routed: { has_error: false, text: "V7_CHAT_OK" },
      requestEvents: [
        { agent: "kaya_codex_chat", route_entry: "p1:deepseek-flash", outcome: "client_aborted", upstream_status: null },
      ],
    }).ok,
    false,
  );
  // 3c) 同一观察窗口同时存在目标路由与另一路由的 Kaya Chat 事件（混合路由歧义）-> 保守判失败
  assert.equal(
    scenariosMod.evaluateV7LibraryGatewayRouting({
      pickerMenu: okMenu,
      activeModelId: "p1:deepseek-flash",
      readiness: multiModelReadiness,
      routed: { has_error: false, text: "V7_CHAT_OK" },
      requestEvents: [
        { agent: "kaya_codex_chat", route_entry: "p1:deepseek-flash", outcome: "completed", upstream_status: 200 },
        { agent: "kaya_codex_chat", route_entry: "builtin:default", outcome: "completed", upstream_status: 200 },
      ],
    }).ok,
    false,
  );

  // 4) Y1-C: 静态核验 runV7 中 proxy / vision / reload 子场景均消费模型切换确认结果，不再裸调忽略返回值
  const script = readFileSync(new URL("./v4-live-scenarios.mjs", import.meta.url), "utf8");
  assert.doesNotMatch(script, /^\s*await ensureDeepSeekActiveModel\(page,\s*gate\.readiness\);\s*\n\s*const reply = await sendComposerMessage/m);
  assert.doesNotMatch(script, /^\s*await ensureDeepSeekActiveModel\(page,\s*gate\.readiness\);\s*\n\s*const reloadBeforeCounts/m);

  // 2e) confirmModelSwitchByTestId 在目标行点击抛异常（clickThrows: true）时同样返回 null
  const throwingVisionSwitchPage = makeMockPage({
    initialModelId: "p1:deepseek-flash",
    switchSucceeds: true,
    clickThrows: true,
  });
  assert.equal(
    await scenariosMod.confirmModelSwitchByTestId(throwingVisionSwitchPage, "p1:deepseek-vision"),
    null,
  );
});

test("Z1: V7 看图候选筛选基于权威 modelLibraryOverview.key_present 支持非 DeepSeek 视觉供应商并拒绝无凭据候选", async () => {
  const scenariosMod = await import("./v4-live-scenarios.mjs");
  assert.equal(typeof scenariosMod.pickConfirmedLibraryVisionModelId, "function");

  const deepseekOnlyFlashReadiness = {
    deepseek_providers: [
      { provider_id: "p_ds", has_key: true, models: ["deepseek-flash"] },
    ],
  };

  const dsProvider = {
    id: "p_ds",
    name: "DeepSeek",
    preset_id: "deepseek",
    chat: { base_url: "https://api.deepseek.com/v1", reasoning_model: null, thinking: "auto", max_context_messages: null },
    anthropic: null,
    openai: null,
    models: [{ id: "deepseek-flash" }],
  };

  const qwenVisionProvider = {
    id: "p_qwen",
    name: "Qwen Compatible",
    preset_id: null,
    chat: { base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1", reasoning_model: null, thinking: "auto", max_context_messages: null },
    anthropic: null,
    openai: null,
    models: [{ id: "qwen-vision" }],
  };

  // 1) 正向：DeepSeek 已配置但仅有 flash 模型，另一家非 DeepSeek 供应商在 overview.key_present 中已配置凭据且含 vision 模型 -> 命中 p_qwen:qwen-vision
  assert.equal(
    scenariosMod.pickConfirmedLibraryVisionModelId({
      providers: [dsProvider, qwenVisionProvider],
      overview: {
        bindings: {},
        key_present: { p_ds: true, p_qwen: true },
      },
      readiness: deepseekOnlyFlashReadiness,
    }),
    "p_qwen:qwen-vision",
  );

  // 2) 正向：无名称含 vision 的模型时，支持真实 VisionKind 枚举显式声明 vision === "on" 的已配置供应商模型
  const explicitVisionProvider = {
    id: "p_vl",
    name: "Multimodal OpenAI",
    preset_id: null,
    chat: null,
    anthropic: null,
    openai: { base_url: "https://api.example.com/v1" },
    models: [{ id: "qwen-vl-max", vision: "on" }],
  };
  assert.equal(
    scenariosMod.pickConfirmedLibraryVisionModelId({
      providers: [dsProvider, explicitVisionProvider],
      overview: {
        bindings: {},
        key_present: { p_ds: true, p_vl: true },
      },
      readiness: deepseekOnlyFlashReadiness,
    }),
    "p_vl:qwen-vl-max",
  );

  // 2b) 组合回归：名称含 vision 但显式声明 vision === "off" 的模型排在合法视觉候选之前时，必须跳过前者并命中后面的合法视觉候选
  assert.equal(
    scenariosMod.pickConfirmedLibraryVisionModelId({
      providers: [
        dsProvider,
        {
          ...qwenVisionProvider,
          id: "p_mixed",
          models: [
            { id: "text-vision-disabled", vision: "off" },
            { id: "qwen-vision", vision: "auto" },
          ],
        },
      ],
      overview: {
        bindings: {},
        key_present: { p_ds: true, p_mixed: true },
      },
      readiness: deepseekOnlyFlashReadiness,
    }),
    "p_mixed:qwen-vision",
  );
  assert.equal(
    scenariosMod.pickConfirmedLibraryVisionModelId({
      providers: [
        dsProvider,
        {
          ...qwenVisionProvider,
          id: "p_mixed_vl",
          models: [
            { id: "text-vision-disabled", vision: "off" },
            { id: "qwen-vl-plus", vision: "on" },
          ],
        },
      ],
      overview: {
        bindings: {},
        key_present: { p_ds: true, p_mixed_vl: true },
      },
      readiness: deepseekOnlyFlashReadiness,
    }),
    "p_mixed_vl:qwen-vl-plus",
  );

  // 3) 负向：非 DeepSeek 视觉供应商在 overview.key_present 中未配置凭据（false 或缺席），即便对象带伪造字段也必须拒绝
  const unauthedVisionProvider = {
    ...qwenVisionProvider,
    id: "p_unauthed",
    has_api_key: true,
    api_key_configured: true,
  };
  assert.equal(
    scenariosMod.pickConfirmedLibraryVisionModelId({
      providers: [dsProvider, unauthedVisionProvider],
      overview: {
        bindings: {},
        key_present: { p_ds: true, p_unauthed: false },
      },
      readiness: deepseekOnlyFlashReadiness,
    }),
    null,
  );
  assert.equal(
    scenariosMod.pickConfirmedLibraryVisionModelId({
      providers: [dsProvider, unauthedVisionProvider],
      overview: {
        bindings: {},
        key_present: { p_ds: true },
      },
      readiness: deepseekOnlyFlashReadiness,
    }),
    null,
  );

  // 4) 负向与回退边界：overview 缺失时，未经证实的非 DeepSeek 供应商必须拒绝，但已在 readiness 中证实 has_key 的 DeepSeek 视觉模型允许命中
  assert.equal(
    scenariosMod.pickConfirmedLibraryVisionModelId({
      providers: [dsProvider, unauthedVisionProvider],
      overview: null,
      readiness: deepseekOnlyFlashReadiness,
    }),
    null,
  );
  assert.equal(
    scenariosMod.pickConfirmedLibraryVisionModelId({
      providers: [
        {
          ...dsProvider,
          models: [{ id: "deepseek-flash" }, { id: "deepseek-vision" }],
        },
      ],
      overview: null,
      readiness: {
        deepseek_providers: [
          { provider_id: "p_ds", has_key: true, models: ["deepseek-flash", "deepseek-vision"] },
        ],
      },
    }),
    "p_ds:deepseek-vision",
  );

  // 5) 负向：模型停用（enabled: false）、显式不支持看图（真实 VisionKind vision: "off"）、伪造计算层枚举（vision: "yes" 无 vision 名称）、ChatGPT 订阅 preset、停用或缺失 Chat/OpenAI 端点时拒绝
  assert.equal(
    scenariosMod.pickConfirmedLibraryVisionModelId({
      providers: [
        {
          ...qwenVisionProvider,
          id: "p_disabled_model",
          models: [
            { id: "qwen-vision", enabled: false },
            { id: "text-vision-off", vision: "off" },
            { id: "qwen-vl-wrong-enum", vision: "yes" },
          ],
        },
        {
          ...qwenVisionProvider,
          id: "p_chatgpt",
          preset_id: "openai-chatgpt",
          models: [{ id: "gpt-4o-vision", vision: "on" }],
        },
        {
          ...qwenVisionProvider,
          id: "p_no_ep",
          chat: { base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1", enabled: false, reasoning_model: null, thinking: "auto", max_context_messages: null },
          openai: null,
          models: [{ id: "qwen-vision", vision: "on" }],
        },
        {
          id: "p_missing_ep_fields",
          name: "Malformed Provider",
          models: [{ id: "qwen-vision", vision: "on" }],
        },
      ],
      overview: {
        bindings: {},
        key_present: { p_disabled_model: true, p_chatgpt: true, p_no_ep: true, p_missing_ep_fields: true },
      },
      readiness: deepseekOnlyFlashReadiness,
    }),
    null,
  );

  // 6) 源码静态核验：不再读取不存在的 has_api_key / api_key_configured 字段，且 runV7 通过 modelLibraryOverview + pickConfirmedLibraryVisionModelId 选型
  const script = readFileSync(new URL("./v4-live-scenarios.mjs", import.meta.url), "utf8");
  assert.doesNotMatch(script, /\bhas_api_key\b|\bapi_key_configured\b/);
  assert.match(script, /pickConfirmedLibraryVisionModelId\(\{/);
});

test("AA9–AA14: V1/V3/V4/V5/V7/V8/V12 模型切换零发送保护、Verified 徽标精确匹配、Gateway/Models 代理范围互斥隔离、动态辅助模型路由、流式重载回合绑定及闭集红色识图判定", async () => {
  const scenariosMod = await import("./v4-live-scenarios.mjs");

  // AA10: 英文 Unverified 绝不误判为 Verified，data-compat-status 精确枚举优先
  assert.equal(scenariosMod.isModelCompatBadgeVerified({ compatStatus: "verified", compatText: "Verified" }), true);
  assert.equal(scenariosMod.isModelCompatBadgeVerified({ compatStatus: "unverified", compatText: "Unverified" }), false);
  assert.equal(scenariosMod.isModelCompatBadgeVerified({ compatStatus: "limited", compatText: "Verified" }), false);
  assert.equal(scenariosMod.isModelCompatBadgeVerified({ compatStatus: "unsupported", compatText: "Unsupported" }), false);
  assert.equal(scenariosMod.isModelCompatBadgeVerified({ compatStatus: "", compatText: "Unverified" }), false);
  assert.equal(scenariosMod.isModelCompatBadgeVerified({ compatStatus: "", compatText: "已验证" }), true);
  assert.equal(scenariosMod.isModelCompatBadgeVerified({ compatStatus: "", compatText: "未验证" }), false);

  // AA14: 中文「红色」/「红」正向通过，否定回答、多颜色并列及提示词复述全部拒绝
  assert.equal(scenariosMod.isExactRedColorReply("red"), true);
  assert.equal(scenariosMod.isExactRedColorReply("Red."), true);
  assert.equal(scenariosMod.isExactRedColorReply("红色"), true);
  assert.equal(scenariosMod.isExactRedColorReply("「红色」。"), true);
  assert.equal(scenariosMod.isExactRedColorReply("红"), true);
  assert.equal(scenariosMod.isExactRedColorReply("not red"), false);
  assert.equal(scenariosMod.isExactRedColorReply("不是红色"), false);
  assert.equal(scenariosMod.isExactRedColorReply("red, green, or blue"), false);
  assert.equal(scenariosMod.isExactRedColorReply("红或绿"), false);

  // AA12: 仅配置 deepseek-v4.1-flash 或自定义模型名（含 OpenAI Chat 端点 + protocols:["chat"] 覆盖）时动态选中可用 Chat 目标，Responses-only 端点被排除
  const v41OnlyProviders = [
    {
      id: "p_resp_only",
      name: "DeepSeek Responses Only",
      preset_id: "deepseek",
      chat: null,
      openai: { base_url: "https://api.deepseek.com/v1", enabled: true, wire: "responses" },
      models: [{ id: "deepseek-v4.1-flash", enabled: true, protocols: ["openai"] }],
    },
    {
      id: "p_openai_chat_proto",
      name: "DeepSeek OpenAI Chat Proto",
      preset_id: "deepseek",
      chat: null,
      openai: { base_url: "https://api.deepseek.com/v1", enabled: true, wire: "chat" },
      models: [{ id: "deepseek-v4.1-flash", enabled: true, protocols: ["chat"] }],
    },
  ];
  assert.deepEqual(
    scenariosMod.pickConfirmedLibraryChatAuxTarget({
      providers: v41OnlyProviders,
      overview: { key_present: { p_resp_only: true, p_openai_chat_proto: true } },
    }),
    { providerId: "p_openai_chat_proto", modelId: "deepseek-v4.1-flash" },
  );

  // AA12: V7 辅助任务网关事件必须验证 kaya_native_aux、精确 route_entry === <pid>:<mid> 与 completed，同供应商其他模型、builtin 或其他 agent 一律拒绝
  assert.equal(
    scenariosMod.evaluateV7AuxGatewayRouting({
      eventsBeforeCount: 1,
      allEvents: [
        { agent: "kaya_native_aux", route_entry: "p_ds_v41:deepseek-v4.1-flash", outcome: "completed" },
        { agent: "kaya_native_aux", route_entry: "p_ds_v41:deepseek-v4.1-flash", outcome: "completed" },
        { agent: "kaya_native_aux", route_entry: "p_ds_v41:deepseek-v4.1-flash", outcome: "completed" },
      ],
      targetProviderId: "p_ds_v41",
      targetModelId: "deepseek-v4.1-flash",
      extracted: [{ title: "t1" }],
      decided: { answers: [{ id: "q1", answer: "YES" }] },
    }).ok,
    true,
  );
  const wrongSameProvider = scenariosMod.evaluateV7AuxGatewayRouting({
    eventsBeforeCount: 0,
    allEvents: [
      { agent: "kaya_native_aux", route_entry: "p_ds_v41:other-model", outcome: "completed" },
      { agent: "kaya_native_aux", route_entry: "p_ds_v41:other-model", outcome: "completed" },
    ],
    targetProviderId: "p_ds_v41",
    targetModelId: "deepseek-v4.1-flash",
    extracted: [{ title: "t1" }],
    decided: { answers: [{ id: "q1", answer: "YES" }] },
  });
  assert.equal(wrongSameProvider.ok, false);
  assert.equal(wrongSameProvider.matchedCompletedCount, 0);
  assert.equal(wrongSameProvider.conflictingAuxCount, 2);
  assert.equal(
    scenariosMod.evaluateV7AuxGatewayRouting({
      eventsBeforeCount: 0,
      allEvents: [
        { agent: "kaya_codex_chat", route_entry: "p_ds_v41:deepseek-v4.1-flash", outcome: "completed" },
        { agent: "kaya_codex_chat", route_entry: "p_ds_v41:deepseek-v4.1-flash", outcome: "completed" },
      ],
      targetProviderId: "p_ds_v41",
      targetModelId: "deepseek-v4.1-flash",
      extracted: [{ title: "t1" }],
      decided: { answers: [{ id: "q1", answer: "YES" }] },
    }).ok,
    false,
  );

  // AA12: V5 外部网关别名按真实 GatewayCatalogRowWire（openai_responses / enabled / credential_ready）及恢复后同一实时状态快照端口解析
  const realCatalogStatus = {
    running: true,
    port: 19455,
    catalog: [
      { alias: "no-responses-flash", provider_id: "p_ds_v41", model_id: "deepseek-flash", openai_chat: true, openai_responses: false, enabled: true, credential_ready: true },
      { alias: "cred-missing-flash", provider_id: "p_ds_v41", model_id: "deepseek-flash", openai_chat: true, openai_responses: true, enabled: true, credential_ready: false },
      { alias: "disabled-flash", provider_id: "p_ds_v41", model_id: "deepseek-flash", openai_chat: true, openai_responses: true, enabled: false, credential_ready: true },
      { alias: "custom-ds-slug", provider_id: "p_ds_v41", model_id: "deepseek-v4.1-flash", openai_chat: true, openai_responses: true, enabled: true, credential_ready: true },
    ],
  };
  assert.deepEqual(
    scenariosMod.resolveV5LiveGatewayTarget({
      liveGwStatus: realCatalogStatus,
      fallbackPort: 17333,
      readiness: { deepseek_providers: [{ provider_id: "p_ds_v41", has_key: true }] },
    }),
    { port: 19455, externalAlias: "kaya/custom-ds-slug" },
  );
  // AA12 负例：已确认 DeepSeek 供应商全部缺少可用 Responses 切片时，即使其他未授权供应商存在可用路由也必须返回 null（禁止跨供应商外发）
  assert.deepEqual(
    scenariosMod.resolveV5LiveGatewayTarget({
      liveGwStatus: {
        running: true,
        port: 19455,
        catalog: [
          { alias: "ds-chat-only", provider_id: "p_ds_v41", model_id: "deepseek-flash", openai_chat: true, openai_responses: false, enabled: true, credential_ready: true },
          { alias: "other-vendor-resp", provider_id: "p_other_unconfirmed", model_id: "gpt-other", openai_chat: true, openai_responses: true, enabled: true, credential_ready: true },
        ],
      },
      fallbackPort: 17333,
      readiness: { deepseek_providers: [{ provider_id: "p_ds_v41", has_key: true }] },
    }),
    { port: 19455, externalAlias: null },
  );

  // AA11: 真实模型库复合活动 ID (<provider_id>:<model_id>) -> providerId -> 目标主机集合 -> CONNECT 事件归属 -> 双阶段互斥判定 + 恢复失败整体 failed
  const routeFromRealId = scenariosMod.extractLibraryModelRoute("p_ds_v41:deepseek-v4.1-flash");
  assert.deepEqual(routeFromRealId, {
    providerId: "p_ds_v41",
    modelId: "deepseek-v4.1-flash",
    expectedRoute: "p_ds_v41:deepseek-v4.1-flash",
  });
  assert.equal(scenariosMod.extractLibraryModelRoute("builtin:kimi-k2"), null);
  const providersForProxy = [
    {
      id: "p_ds_v41",
      openai: { base_url: "https://api.deepseek.com/v1", enabled: true },
      chat: null,
      anthropic: null,
    },
  ];
  const resolvedHosts = scenariosMod.extractProviderTargetHosts(providersForProxy, routeFromRealId.providerId);
  assert.deepEqual(resolvedHosts, ["api.deepseek.com"]);
  const proxyEventsSample = [
    { seq: 1, kind: "connect", host: "telemetry.unrelated.invalid", port: 443 },
    { seq: 2, kind: "connect", host: "api.deepseek.com", port: 443 },
  ];
  assert.equal(
    scenariosMod.countAttributedProxyHits(proxyEventsSample, 0, resolvedHosts),
    1,
  );
  assert.equal(
    scenariosMod.countAttributedProxyHits(
      [{ seq: 1, kind: "connect", host: "telemetry.unrelated.invalid", port: 443 }],
      0,
      resolvedHosts,
    ),
    0,
  );
  assert.equal(
    scenariosMod.evaluateV7ProxyScopeIsolation({
      modelsProxiedHits: 1,
      gatewayDirectHits: 0,
      gatewayProxiedHits: 1,
      modelsDirectHits: 0,
      modelsAuxOk: true,
      gatewayChatOk: true,
      proxyRestoredOk: true,
      auxExpectedHosts: resolvedHosts,
      chatExpectedHostsA: resolvedHosts,
      chatExpectedHostsB: resolvedHosts,
    }).ok,
    true,
  );
  // 空目标主机集合绝不能因 directHits===0 假阳性通过
  assert.equal(
    scenariosMod.evaluateV7ProxyScopeIsolation({
      modelsProxiedHits: 1,
      gatewayDirectHits: 0,
      gatewayProxiedHits: 1,
      modelsDirectHits: 0,
      modelsAuxOk: true,
      gatewayChatOk: true,
      proxyRestoredOk: true,
      auxExpectedHosts: resolvedHosts,
      chatExpectedHostsA: [],
      chatExpectedHostsB: resolvedHosts,
    }).ok,
    false,
  );
  assert.equal(
    scenariosMod.evaluateV7ProxyScopeIsolation({
      modelsProxiedHits: 1,
      gatewayDirectHits: 0,
      gatewayProxiedHits: 1,
      modelsDirectHits: 0,
      modelsAuxOk: true,
      gatewayChatOk: true,
      proxyRestoredOk: false,
    }).ok,
    false,
  );
  const driftRestore = await scenariosMod.restoreOriginalProxyConfigSafely({
    origProxy: { revision: "rev-1", unavailable: null, needs_apply: false, config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } },
    lastAppliedRevision: "rev-3",
    getProxyConfig: async () => ({ revision: "rev-4", unavailable: null, needs_apply: false, config: { enabled: true, protocol: "http", host: "127.0.0.1", port: 18888, auth_enabled: false, username: "", per_protocol: false, bypass: ["*.internal"], direct_scopes: ["models"] } }),
    setProxyConfig: async () => { throw new Error("must_not_overwrite_same_port_concurrent_edit"); },
  });
  assert.equal(driftRestore.restored, false);
  assert.match(driftRestore.detail, /concurrent_revision_drift/);
  // GET 通过后、SET 持锁提交前发生并发提交（模拟真实 Rust strict_expected_revision=true 拒绝陈旧无认证/关闭写入）：必须保留新配置不被覆盖且返回 restored=false
  let persistedBackendRev = "rev-3";
  let persistedBackendConfig = { enabled: true, protocol: "http", host: "127.0.0.1", port: 18888, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: ["models"] };
  const raceBetweenGetAndSetRestore = await scenariosMod.restoreOriginalProxyConfigSafely({
    origProxy: { revision: "rev-1", unavailable: null, needs_apply: false, config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } },
    lastAppliedRevision: "rev-3",
    getProxyConfig: async () => {
      const snap = { revision: persistedBackendRev, unavailable: null, needs_apply: false, config: { ...persistedBackendConfig } };
      // GET 返回 rev-3 后，另一设置在 SET 持锁前并发提交了 rev-4
      persistedBackendRev = "rev-4";
      persistedBackendConfig = { enabled: true, protocol: "https", host: "corp-proxy.internal", port: 8443, auth_enabled: true, username: "secops", per_protocol: false, bypass: ["localhost"], direct_scopes: [] };
      return snap;
    },
    setProxyConfig: async (payload) => {
      assert.equal(payload.strict_expected_revision, true, "恢复写入必须显式开启 strict_expected_revision");
      assert.equal(payload.expected_revision, "rev-3");
      if (payload.strict_expected_revision && payload.expected_revision !== persistedBackendRev) {
        throw new Error("proxy_revision_mismatch");
      }
      persistedBackendConfig = payload.config;
      persistedBackendRev = "rev-5";
      return { revision: persistedBackendRev, unavailable: null, needs_apply: false, config: persistedBackendConfig };
    },
  });
  assert.equal(raceBetweenGetAndSetRestore.restored, false);
  assert.match(raceBetweenGetAndSetRestore.detail, /set_failed:.*proxy_revision_mismatch/);
  assert.equal(persistedBackendConfig.host, "corp-proxy.internal", "并发提交的新代理配置不得被覆盖");
  // 初始快照空 revision 或 unavailable 字符串错误（Option<String> 真实 DTO）必须直接拒绝
  assert.equal(scenariosMod.isProxySnapshotHealthyAndConfirmable({ revision: "", unavailable: null, needs_apply: false, config: {} }), false);
  assert.equal(scenariosMod.isProxySnapshotHealthyAndConfirmable({ revision: "rev-1", unavailable: "proxy metadata corrupted", needs_apply: false, config: {} }), false);
  assert.equal(scenariosMod.isProxySnapshotHealthyAndConfirmable({ revision: "rev-1", unavailable: null, needs_apply: false, config: {} }), true);
  const badInitialRestore = await scenariosMod.restoreOriginalProxyConfigSafely({
    origProxy: { revision: "", unavailable: "corrupt proxy.json", needs_apply: true, config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } },
    lastAppliedRevision: null,
    getProxyConfig: async () => { throw new Error("must_not_read_when_orig_unconfirmable"); },
    setProxyConfig: async () => { throw new Error("must_not_write_when_orig_unconfirmable"); },
  });
  assert.equal(badInitialRestore.restored, false);
  assert.match(badInitialRestore.detail, /unconfirmable_initial_snapshot/);
  const unavailableStringRestore = await scenariosMod.restoreOriginalProxyConfigSafely({
    origProxy: { revision: "rev-1", unavailable: null, needs_apply: false, config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } },
    lastAppliedRevision: "rev-3",
    getProxyConfig: (function () {
      let calls = 0;
      return async () => {
        calls += 1;
        if (calls === 1) {
          return { revision: "rev-3", needs_apply: false, unavailable: null, config: { enabled: true, protocol: "http", host: "127.0.0.1", port: 18888, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: ["models"] } };
        }
        return { revision: "rev-4", needs_apply: false, unavailable: "proxy client build failed", config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } };
      };
    })(),
    setProxyConfig: async (payload) => {
      assert.equal(payload.strict_expected_revision, true);
      return { revision: "rev-4" };
    },
  });
  assert.equal(unavailableStringRestore.restored, false);
  assert.match(unavailableStringRestore.detail, /post_set_runtime_not_applied.*proxy client build failed/);
  const needsApplyRestore = await scenariosMod.restoreOriginalProxyConfigSafely({
    origProxy: { revision: "rev-1", unavailable: null, needs_apply: false, config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } },
    lastAppliedRevision: "rev-3",
    getProxyConfig: (function () {
      let calls = 0;
      return async () => {
        calls += 1;
        if (calls === 1) {
          return { revision: "rev-3", needs_apply: false, unavailable: null, config: { enabled: true, protocol: "http", host: "127.0.0.1", port: 18888, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: ["models"] } };
        }
        return { revision: "rev-4", needs_apply: true, unavailable: null, config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } };
      };
    })(),
    setProxyConfig: async () => ({ revision: "rev-4" }),
  });
  assert.equal(needsApplyRestore.restored, false);
  assert.match(needsApplyRestore.detail, /post_set_runtime_not_applied/);
  const failedSetRestore = await scenariosMod.restoreOriginalProxyConfigSafely({
    origProxy: { revision: "rev-1", unavailable: null, needs_apply: false, config: { enabled: false, host: "", port: 0, direct_scopes: [] } },
    lastAppliedRevision: "rev-3",
    getProxyConfig: async () => ({ revision: "rev-3", unavailable: null, needs_apply: false, config: { enabled: true, host: "127.0.0.1", port: 18888, direct_scopes: ["models"] } }),
    setProxyConfig: async () => { throw new Error("disk_io_error"); },
  });
  assert.equal(failedSetRestore.restored, false);
  const restoreFailOutcome = scenariosMod.buildV7ProxyRestoreFailureResult(
    [{ name: "proxy_scope_models_loopback_proxy", ok: false, detail: "proxy_restore_failed" }],
    "proxy_restore_failed",
  );
  assert.equal(restoreFailOutcome.status, "failed");
  assert.equal(restoreFailOutcome.ok, false);
  assert.equal(restoreFailOutcome.proxy_policy_unconfirmed, true);
  assert.equal(scenariosMod.computeOverallStatus({ v7: restoreFailOutcome }), "failed");

  // AA11 异常编排闭环 1：Phase A 已切换代理 -> Phase B 业务/版本检查抛错 -> finally 恢复同时失败：
  // runGuardedV7ProxyStage 绝不得向外裸抛异常丢失恢复失败状态，必须返回 proxyRestoredOk=false 供 V7 产出 proxy_policy_unconfirmed=true
  let closedStageProxy = false;
  const stageThrowAndRestoreFail = await scenariosMod.runGuardedV7ProxyStage({
    origProxy: { revision: "rev-0", unavailable: null, needs_apply: false, config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } },
    proxyPort: 19777,
    closeProxyServer: async () => { closedStageProxy = true; },
    getProxyConfig: (function () {
      let step = 0;
      return async () => {
        step += 1;
        if (step === 1) {
          // Phase A pre-set check
          return { revision: "rev-0", unavailable: null, needs_apply: false, config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } };
        }
        // Phase B pre-set check & finally restore both observe external concurrent edit rev-2
        return { revision: "rev-2", unavailable: null, needs_apply: false, config: { enabled: true, protocol: "http", host: "127.0.0.1", port: 19777, auth_enabled: false, username: "", per_protocol: false, bypass: ["*.corp"], direct_scopes: ["models"] } };
      };
    })(),
    setProxyConfig: async (payload) => {
      assert.equal(payload.strict_expected_revision, true);
      if (payload.expected_revision === "rev-0") {
        return { revision: "rev-1", unavailable: null, needs_apply: false, config: payload.config };
      }
      throw new Error("proxy_revision_mismatch");
    },
    runStage: async ({ applyProxyDirectScopes }) => {
      await applyProxyDirectScopes(["gateway"]);
      // Phase B 检测到 rev-2 != rev-1 抛出异常
      await applyProxyDirectScopes(["models"]);
      return { proxyOk: true, proxyDetail: "unreachable" };
    },
  });
  assert.equal(closedStageProxy, true);
  assert.equal(stageThrowAndRestoreFail.proxyOk, false);
  assert.equal(stageThrowAndRestoreFail.proxyRestoredOk, false);
  assert.match(stageThrowAndRestoreFail.proxyDetail, /proxy_stage_exception=proxy_concurrent_revision_drift/);
  assert.match(stageThrowAndRestoreFail.proxyDetail, /proxy_restore_failed=concurrent_revision_drift/);

  // AA11 异常编排闭环 2：首次 SET 在文件重命名后报错（inFlightSetUncertain=true）：
  // 2a) 若磁盘确已落盘为本次测试代理（rev-1），finally 保守按最新严格版本恢复回原始配置并确认成功
  let diskSnap2a = { revision: "rev-0", unavailable: null, needs_apply: false, config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } };
  const uncertainFirstSetCommitted = await scenariosMod.runGuardedV7ProxyStage({
    origProxy: { ...diskSnap2a, config: { ...diskSnap2a.config } },
    proxyPort: 19778,
    getProxyConfig: async () => ({ ...diskSnap2a, config: { ...diskSnap2a.config } }),
    setProxyConfig: async (payload) => {
      assert.equal(payload.strict_expected_revision, true);
      assert.equal(payload.expected_revision, diskSnap2a.revision);
      diskSnap2a = { revision: payload.config.enabled ? "rev-1" : "rev-2", unavailable: null, needs_apply: false, config: { ...payload.config } };
      if (payload.config.enabled) {
        // 模拟磁盘已写入 rev-1 但 IPC / 目录 fsync 报错
        throw new Error("ipc_post_rename_timeout");
      }
      return diskSnap2a;
    },
    runStage: async ({ applyProxyDirectScopes }) => {
      await applyProxyDirectScopes(["gateway"]);
      return { proxyOk: true, proxyDetail: "unreachable" };
    },
  });
  assert.equal(uncertainFirstSetCommitted.proxyOk, false);
  assert.equal(uncertainFirstSetCommitted.proxyRestoredOk, true, "首次 SET 已落盘为本次测试代理时应在 finally 保守恢复回原始快照");
  assert.equal(diskSnap2a.config.enabled, false);

  // 2b) 若首次 SET 报错期间另一外部操作写入了不同代理配置，finally 绝不覆盖并返回 proxyRestoredOk=false
  let firstCall2b = true;
  const uncertainFirstSetExternalEdit = await scenariosMod.runGuardedV7ProxyStage({
    origProxy: { revision: "rev-0", unavailable: null, needs_apply: false, config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } },
    proxyPort: 19779,
    getProxyConfig: async () => {
      if (firstCall2b) {
        firstCall2b = false;
        return { revision: "rev-0", unavailable: null, needs_apply: false, config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } };
      }
      return { revision: "rev-ext", unavailable: null, needs_apply: false, config: { enabled: true, protocol: "https", host: "user-proxy.internal", port: 8443, auth_enabled: true, username: "alice", per_protocol: false, bypass: [], direct_scopes: [] } };
    },
    setProxyConfig: async (payload) => {
      if (payload.config.port === 19779) {
        throw new Error("proxy_revision_mismatch");
      }
      throw new Error("must_not_overwrite_external_proxy");
    },
    runStage: async ({ applyProxyDirectScopes }) => {
      await applyProxyDirectScopes(["gateway"]);
      return { proxyOk: true, proxyDetail: "unreachable" };
    },
  });
  assert.equal(uncertainFirstSetExternalEdit.proxyOk, false);
  assert.equal(uncertainFirstSetExternalEdit.proxyRestoredOk, false);
  assert.match(uncertainFirstSetExternalEdit.proxyDetail, /proxy_restore_failed=concurrent_revision_drift/);

  // AA11-A 残余回归：Rust 明确返回 proxy_revision_mismatch 是确定性拒绝，不得把同端口仅 direct_scopes 变化的外部并发配置认作本次测试代理并覆盖
  let samePortRev = "rev-0";
  let samePortConfig = { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] };
  let samePortSetCalls = 0;
  const samePortExternalEdit = await scenariosMod.runGuardedV7ProxyStage({
    origProxy: { revision: "rev-0", unavailable: null, needs_apply: false, config: { ...samePortConfig } },
    proxyPort: 19780,
    getProxyConfig: async () => ({ revision: samePortRev, unavailable: null, needs_apply: false, config: { ...samePortConfig } }),
    setProxyConfig: async (payload) => {
      samePortSetCalls += 1;
      if (samePortSetCalls === 1) {
        assert.equal(payload.expected_revision, "rev-0");
        samePortRev = "rev-1";
        samePortConfig = { ...payload.config };
        return { revision: samePortRev, unavailable: null, needs_apply: false, config: { ...samePortConfig } };
      }
      assert.equal(payload.expected_revision, "rev-1");
      samePortRev = "rev-2";
      samePortConfig = { ...samePortConfig, direct_scopes: ["models"] };
      throw new Error("tauri_invoke_failed:proxy_config_set:proxy_revision_mismatch");
    },
    runStage: async ({ applyProxyDirectScopes }) => {
      await applyProxyDirectScopes(["gateway"]);
      await applyProxyDirectScopes(["models"]);
      return { proxyOk: true, proxyDetail: "unreachable" };
    },
  });
  assert.equal(samePortSetCalls, 2, "明确 proxy_revision_mismatch 拒绝后 finally 不得再次 SET 覆盖外部并发配置");
  assert.equal(samePortExternalEdit.proxyOk, false);
  assert.equal(samePortExternalEdit.proxyRestoredOk, false);
  assert.match(samePortExternalEdit.proxyDetail, /proxy_restore_failed=concurrent_revision_drift/);
  assert.deepEqual(samePortConfig.direct_scopes, ["models"], "同端口仅 direct_scopes 变化的外部配置必须保持原样");

  // AA11-A 同类路径：不确定 SET 的认领必须比较完整代理配置（direct_scopes、协议、认证、bypass 与三个子端点），任一字段不同都拒绝认领
  const attemptedConfigBase = {
    enabled: true, protocol: "http", host: "127.0.0.1", port: 19781, auth_enabled: false, username: "",
    per_protocol: false, bypass: [], direct_scopes: ["gateway"],
    http: { enabled: false, host: "", port: 8080, auth_enabled: false, username: "" },
    https: { enabled: false, host: "", port: 8080, auth_enabled: false, username: "" },
    socks5: { enabled: false, host: "", port: 8080, auth_enabled: false, username: "" },
  };
  const attemptedConfigMutations = [
    (c) => { c.direct_scopes = ["models"]; },
    (c) => { c.protocol = "https"; },
    (c) => { c.auth_enabled = true; },
    (c) => { c.bypass = ["localhost"]; },
    (c) => { c.http.enabled = true; },
    (c) => { c.https.host = "proxy.example"; },
    (c) => { c.socks5.port = 1080; },
  ];
  for (const mutate of attemptedConfigMutations) {
    const attemptedCandidate = JSON.parse(JSON.stringify(attemptedConfigBase));
    mutate(attemptedCandidate);
    let attemptedMatchSetCalls = 0;
    const attemptedMismatchRestore = await scenariosMod.restoreOriginalProxyConfigSafely({
      origProxy: { revision: "rev-1", unavailable: null, needs_apply: false, config: { ...attemptedConfigBase } },
      lastAppliedRevision: "rev-1",
      uncertainTestProxyConfig: attemptedConfigBase,
      getProxyConfig: async () => ({ revision: "rev-2", unavailable: null, needs_apply: false, config: attemptedCandidate }),
      setProxyConfig: async () => { attemptedMatchSetCalls += 1; throw new Error("must_not_overwrite"); },
    });
    assert.equal(attemptedMismatchRestore.restored, false);
    assert.match(attemptedMismatchRestore.detail, /concurrent_revision_drift/);
    assert.equal(attemptedMatchSetCalls, 0);
  }

  // AA11-B 残余回归：初始快照健康，但首次 SET 前再次读取失败、空 revision 或运行态不可确认，都必须按未确认短路（proxyRestoredOk=false）
  for (const [caseName, readResult] of [
    ["read_throws", null],
    ["empty_revision", { revision: "", unavailable: null, needs_apply: false, config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } }],
    ["needs_apply", { revision: "rev-0", unavailable: null, needs_apply: true, config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } }],
    ["unavailable_string", { revision: "rev-0", unavailable: "proxy client build failed", needs_apply: false, config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } }],
  ]) {
    let preSetReadSetCalls = 0;
    const preSetReadFailure = await scenariosMod.runGuardedV7ProxyStage({
      origProxy: { revision: "rev-0", unavailable: null, needs_apply: false, config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } },
      proxyPort: 19782,
      getProxyConfig: async () => {
        assert.equal(readResult === null ? "read_throws" : caseName, caseName);
        if (readResult === null) throw new Error("proxy_config_get_timeout");
        return readResult;
      },
      setProxyConfig: async () => { preSetReadSetCalls += 1; throw new Error("must_not_set_before_precheck"); },
      runStage: async ({ applyProxyDirectScopes }) => {
        await applyProxyDirectScopes(["gateway"]);
        return { proxyOk: true, proxyDetail: "unreachable" };
      },
    });
    assert.equal(preSetReadSetCalls, 0, `${caseName}: 首次 SET 前读取异常不得发起 SET`);
    assert.equal(preSetReadFailure.proxyOk, false);
    assert.equal(preSetReadFailure.proxyRestoredOk, false, `${caseName}: 读取失败必须按网络策略未确认短路`);
    assert.match(preSetReadFailure.proxyDetail, /proxy_precheck_|proxy_precheck_read_failed/);
  }

  // AA11-A 迟到提交封口：首次 SET 超时且回读仍是原配置，不得 already_matches_original 直接成功；
  // 必须 strict_expected_revision 条件同值提交推进 revision，使仍持旧 revision 的迟到 SET 必然被拒绝
  let delayedRev = "rev-0";
  let delayedConfig = { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] };
  const delayedSetCalls = [];
  const delayedCommitSealed = await scenariosMod.runGuardedV7ProxyStage({
    origProxy: { revision: "rev-0", unavailable: null, needs_apply: false, config: { ...delayedConfig } },
    proxyPort: 19783,
    getProxyConfig: async () => ({ revision: delayedRev, unavailable: null, needs_apply: false, config: { ...delayedConfig } }),
    setProxyConfig: async (payload) => {
      delayedSetCalls.push({ expected: payload.expected_revision, strict: payload.strict_expected_revision, enabled: payload.config.enabled });
      if (delayedSetCalls.length === 1) throw new Error("ipc_timeout_before_commit");
      if (payload.expected_revision !== delayedRev) throw new Error("proxy_revision_mismatch");
      delayedRev = "rev-sealed";
      delayedConfig = { ...payload.config };
      return { revision: delayedRev, unavailable: null, needs_apply: false, config: { ...delayedConfig } };
    },
    runStage: async ({ applyProxyDirectScopes }) => {
      await applyProxyDirectScopes(["gateway"]);
      return { proxyOk: true, proxyDetail: "unreachable" };
    },
  });
  assert.equal(delayedSetCalls.length, 2, "首次 SET 超时且回读原配置时必须追加一次同值封口 SET");
  assert.equal(delayedSetCalls[1].expected, "rev-0");
  assert.equal(delayedSetCalls[1].strict, true);
  assert.equal(delayedSetCalls[1].enabled, false);
  assert.equal(delayedCommitSealed.proxyRestoredOk, true);
  assert.equal(delayedRev, "rev-sealed", "封口提交必须让 revision 前进，迟到 SET 的旧 expected_revision 失效");

  let delayedSealSetCalls = 0;
  const delayedSealFailed = await scenariosMod.runGuardedV7ProxyStage({
    origProxy: { revision: "rev-0", unavailable: null, needs_apply: false, config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } },
    proxyPort: 19784,
    getProxyConfig: async () => ({ revision: "rev-0", unavailable: null, needs_apply: false, config: { enabled: false, protocol: "http", host: "", port: 0, auth_enabled: false, username: "", per_protocol: false, bypass: [], direct_scopes: [] } }),
    setProxyConfig: async () => {
      delayedSealSetCalls += 1;
      if (delayedSealSetCalls === 1) throw new Error("ipc_timeout_before_commit");
      throw new Error("uncertain_seal_io_error");
    },
    runStage: async ({ applyProxyDirectScopes }) => {
      await applyProxyDirectScopes(["gateway"]);
      return { proxyOk: true, proxyDetail: "unreachable" };
    },
  });
  assert.equal(delayedSealSetCalls, 2, "封口失败后不得反复重试");
  assert.equal(delayedSealFailed.proxyRestoredOk, false, "无法完成确定性封口时必须保持网络策略未确认并阻断后续外发");
  assert.match(delayedSealFailed.proxyDetail, /proxy_restore_failed=uncertain_seal_set_failed/);

  // AA11 异常编排闭环 3：初始代理快照不可确认（在 V7 第 1 步任何真实模型请求之前执行）：零请求外发并返回 proxy_policy_unconfirmed=true
  let chatSendCalledOnBadInit = false;
  let precheckReadCalled = false;
  let readOnlyCalledOnBadInit = false;
  const badInitV7Result = await scenariosMod.runV4Scenario("v7", {
    profile: { home: "/nonexistent-v7-bad-init" },
    screenshotDir: null,
    page: {
      readOnly: {
        gatewayStatus: async () => { readOnlyCalledOnBadInit = true; return { running: true, port: 19737, enabled: false }; },
        modelLibraryList: async () => { readOnlyCalledOnBadInit = true; return [{ id: "p_ds", name: "DeepSeek", preset_id: "deepseek", enabled: true, models: [{ id: "deepseek-chat" }], openai: { base_url: "https://api.deepseek.com/v1", enabled: true } }]; },
        modelLibraryOverview: async () => { readOnlyCalledOnBadInit = true; return { key_present: { p_ds: true } }; },
        activeModelId: async () => { readOnlyCalledOnBadInit = true; return "p_ds:deepseek-chat"; },
      },
      browser: {
        executeAsync: async (_fn, cmd) => {
          if (cmd === "proxy_config_get") {
            precheckReadCalled = true;
            return { ok: true, value: { revision: "", unavailable: "corrupt proxy metadata", needs_apply: true, config: { enabled: false } } };
          }
          chatSendCalledOnBadInit = true;
          return { ok: false, error: `unexpected_command:${cmd}` };
        },
      },
      ui: {
        waitFor: async () => { chatSendCalledOnBadInit = true; },
      },
    },
  });
  assert.equal(precheckReadCalled, true);
  assert.equal(readOnlyCalledOnBadInit, false, "代理前置核验必须先于 ensureDeepSeekOrDefer 的模型库桥接读取");
  assert.equal(chatSendCalledOnBadInit, false, "初始代理快照不可确认时必须在第 1 步 Chat 发送前立即短路");
  assert.equal(badInitV7Result.status, "failed");
  assert.equal(badInitV7Result.ok, false);
  assert.equal(badInitV7Result.proxy_policy_unconfirmed, true);
  assert.equal(badInitV7Result.checks.length, 5);
  assert.ok(badInitV7Result.checks.every((c) => c.ok === false && /initial_proxy_unconfirmable/.test(c.detail)));

  // AA13: 流式重载恢复必须由 ticket 精确绑定初始 holder、命中同一身份三元组、成功完成终态（区分错误/取消）且归属消息以 V7_RELOAD_END 结尾
  const ticketObj = {
    conversation_id: "conv_1",
    chat_session_id: "sess_1",
    owner_view_id: "owner_1",
    turn_id: "turn_1",
    process_epoch: "ep_1",
    runtime_turn_id: "rt_1",
  };
  const turnIdObj = {
    process_epoch: "ep_1",
    runtime_turn_id: "rt_1",
    conversation_id: "conv_1",
    turn_id: "turn_1",
    turn_origin: "desktop",
    owner_view_id: "owner_1",
    chat_session_id: "sess_1",
    inline_optimize_attempt_id: null,
  };
  const otherHolder = {
    identity: { ...turnIdObj, conversation_id: "conv_im", turn_id: "turn_im", turn_origin: "im" },
    live: true,
    current_holder: true,
    ui_finished: false,
  };
  const matchedHolder = {
    identity: turnIdObj,
    live: true,
    current_holder: true,
    ui_finished: false,
  };
  assert.equal(scenariosMod.findTicketBoundLiveHolder([otherHolder, matchedHolder], ticketObj), matchedHolder);
  assert.equal(scenariosMod.findTicketBoundLiveHolder([otherHolder], ticketObj), null);

  // 正例 A：裸 V7_RELOAD_END（无尾随标点）同时通过实际等待轮询步骤 checkV7PostReloadPollStep 与最终评估 evaluateV7ReloadRecovery
  const bareMarkerText = "25. Ownership prevents double frees. V7_RELOAD_END";
  const pollStepOk = scenariosMod.checkV7PostReloadPollStep({
    stopping: false,
    snapNow: {
      turns: [{ identity: turnIdObj, live: false, ui_finished: true, ui_succeeded: true, ui_failed: false }],
    },
    targetReloadTurnId: "rt_1",
    targetReloadEpoch: "ep_1",
    targetReloadConv: "conv_1",
    persistedMatch: { content: bareMarkerText, turnIdentity: turnIdObj },
    requiredEndMarker: "V7_RELOAD_END",
  });
  assert.ok(pollStepOk, "actual wait poll predicate must accept bare trailing V7_RELOAD_END");
  assert.equal(pollStepOk.content, bareMarkerText);
  assert.equal(
    scenariosMod.checkV7PostReloadPollStep({
      stopping: false,
      snapNow: {
        turns: [{ identity: turnIdObj, live: false, ui_finished: true, ui_succeeded: true, ui_failed: false }],
      },
      targetReloadTurnId: "rt_1",
      targetReloadEpoch: "ep_1",
      targetReloadConv: "conv_1",
      persistedMatch: { content: "1. Mid V7_RELOAD_END unfinished tail", turnIdentity: turnIdObj },
      requiredEndMarker: "V7_RELOAD_END",
    }),
    null,
  );
  assert.equal(
    scenariosMod.evaluateV7ReloadRecovery({
      streamingStarted: true,
      targetConversationId: "conv_1",
      preSendTicketTurnId: "turn_prev_old",
      preReloadTicket: ticketObj,
      preReloadTurn: matchedHolder,
      postReloadTurn: pollStepOk.foundTurn,
      attributedMessageIdentity: pollStepOk.attributedMsgIdentity,
      preAssistantChars: 20,
      settledText: pollStepOk.content,
      hasErrAfterReload: false,
      hasWarnAfterReload: false,
    }).ok,
    true,
  );
  // 负例 0：ticket 未换代（与发送前旧 ticket turn_id 相同）必须判败
  assert.equal(
    scenariosMod.evaluateV7ReloadRecovery({
      streamingStarted: true,
      targetConversationId: "conv_1",
      preSendTicketTurnId: "turn_1",
      preReloadTicket: ticketObj,
      preReloadTurn: matchedHolder,
      postReloadTurn: { identity: turnIdObj, live: false, ui_finished: true, ui_succeeded: true, ui_failed: false },
      attributedMessageIdentity: turnIdObj,
      preAssistantChars: 20,
      settledText: bareMarkerText,
      hasErrAfterReload: false,
      hasWarnAfterReload: false,
    }).ok,
    false,
  );
  assert.equal(
    scenariosMod.evaluateV7ReloadRecovery({
      streamingStarted: true,
      targetConversationId: "conv_1",
      preReloadTicket: ticketObj,
      preReloadTurn: matchedHolder,
      postReloadTurn: { identity: turnIdObj, live: false, ui_finished: true, ui_succeeded: true, ui_failed: false },
      attributedMessageIdentity: turnIdObj,
      preAssistantChars: 35,
      settledText: "1. Ownership rule one... 25. Final rule V7_RELOAD_END.",
      hasErrAfterReload: false,
      hasWarnAfterReload: false,
    }).ok,
    true,
  );
  // 负例 1：仅满足单一终态条件或取消/错误终态（ui_succeeded === false / live === true）必须判败
  assert.equal(
    scenariosMod.evaluateV7ReloadRecovery({
      streamingStarted: true,
      targetConversationId: "conv_1",
      preReloadTicket: ticketObj,
      preReloadTurn: matchedHolder,
      postReloadTurn: { identity: turnIdObj, live: true, ui_finished: true, ui_succeeded: true, ui_failed: false },
      attributedMessageIdentity: turnIdObj,
      preAssistantChars: 35,
      settledText: "1. Ownership rule one... 25. Final rule V7_RELOAD_END",
      hasErrAfterReload: false,
      hasWarnAfterReload: false,
    }).ok,
    false,
  );
  assert.equal(
    scenariosMod.evaluateV7ReloadRecovery({
      streamingStarted: true,
      targetConversationId: "conv_1",
      preReloadTicket: ticketObj,
      preReloadTurn: matchedHolder,
      postReloadTurn: { identity: turnIdObj, live: false, ui_finished: true, ui_succeeded: false, ui_failed: false },
      attributedMessageIdentity: turnIdObj,
      preAssistantChars: 35,
      settledText: "1. Aborted turn output V7_RELOAD_END",
      hasErrAfterReload: false,
      hasWarnAfterReload: false,
    }).ok,
    false,
  );
  // 负例 2：标记出现在正文中间、末尾仍有未完成残留文本，或归属消息身份不匹配必须判败
  assert.equal(
    scenariosMod.evaluateV7ReloadRecovery({
      streamingStarted: true,
      targetConversationId: "conv_1",
      preReloadTicket: ticketObj,
      preReloadTurn: matchedHolder,
      postReloadTurn: { identity: turnIdObj, live: false, ui_finished: true, ui_succeeded: true, ui_failed: false },
      attributedMessageIdentity: turnIdObj,
      preAssistantChars: 35,
      settledText: "1. Mid-text V7_RELOAD_END followed by stray unfinished trailing words",
      hasErrAfterReload: false,
      hasWarnAfterReload: false,
    }).ok,
    false,
  );
  assert.equal(
    scenariosMod.evaluateV7ReloadRecovery({
      streamingStarted: true,
      targetConversationId: "conv_1",
      preReloadTicket: ticketObj,
      preReloadTurn: matchedHolder,
      postReloadTurn: { identity: turnIdObj, live: false, ui_finished: true, ui_succeeded: true, ui_failed: false },
      attributedMessageIdentity: { ...turnIdObj, runtime_turn_id: "rt_other_msg" },
      preAssistantChars: 35,
      settledText: "1. Ownership rule one... 25. Final rule V7_RELOAD_END",
      hasErrAfterReload: false,
      hasWarnAfterReload: false,
    }).ok,
    false,
  );

  // AA9: 静态扫描确认除 finally 清理 (.catch(() => {})) 外，所有 ensureDeepSeekActiveModel 调用均绑定返回值核验，且不再硬编码 kaya/deepseek-flash
  const script = readFileSync(new URL("./v4-live-scenarios.mjs", import.meta.url), "utf8");
  const unguardedCalls = script
    .split("\n")
    .filter((line) => /^\s*await\s+ensureDeepSeekActiveModel\(/.test(line) && !line.includes(".catch("));
  assert.deepEqual(unguardedCalls, [], "every non-cleanup ensureDeepSeekActiveModel call must capture & verify its return value");
  assert.doesNotMatch(script, /model:\s*"kaya\/deepseek-flash"/);
});
