import assert from "node:assert/strict";
import { existsSync, readFileSync, readdirSync } from "node:fs";
import test from "node:test";

const read = (path) => readFileSync(new URL("../" + path, import.meta.url), "utf8");

test("所有区域、开发与发布配置只打包 Agent 观察助手与 PTY 宿主", () => {
  const resources = {
    "resources/agent-observation/": "agent-observation/",
    "resources/pty-host/": "pty-host/",
  };
  const configs = readdirSync(new URL("../src-tauri", import.meta.url)).filter(name => /^tauri.*\.conf\.json$/.test(name));
  assert.ok(configs.includes("tauri.conf.json"));
  for (const name of configs) {
    const config = JSON.parse(read("src-tauri/" + name));
    assert.equal(config.bundle?.externalBin, undefined, name);
    if (config.bundle?.resources || name === "tauri.conf.json") {
      assert.deepEqual(config.bundle.resources, resources, name);
    }
    for (const key of ["beforeDevCommand", "beforeBuildCommand"]) {
      assert.match(
        config.build[key],
        /^node scripts\/build-agent-observer\.mjs(?: --debug)? && node scripts\/build-pty-host\.mjs(?: --debug)? && npm run (?:dev|build)(?:[:\w-]*)$/,
        name,
      );
    }
  }
});

test("构建、开发、真机验证和 CI 均不拉取或暂存 Codex 源码与私有产物", () => {
  const workflows = readdirSync(new URL("../.github/workflows", import.meta.url))
    .filter((name) => /\.ya?ml$/.test(name))
    .sort()
    .map((name) => `.github/workflows/${name}`);
  assert.ok(workflows.includes(".github/workflows/ci.yml"));
  for (const path of [
    "Cargo.toml", "Cargo.lock", "crates/kaya-core/Cargo.toml", "src-tauri/Cargo.toml", "src-tauri/build.rs", "package.json", "package-lock.json",
    "scripts/tauri-dev-isolated.mjs", "scripts/v4-live-verify.mjs", "scripts/v4-peer-live-verify.mjs",
    "scripts/v4-live-scenarios.mjs", "scripts/v4-upgrade-smoke.mjs",
    ...workflows,
  ]) {
    assert.doesNotMatch(read(path), /github\.com\/openai\/codex\b|(?:stage|build)-codex-sidecar|codex-memory-worker|codex-(?:core|rs|memories-write|app-server-protocol)|KAYA_REQUIRE_BUNDLED_CODEX|KAYA_CODEX_\w+_BUNDLED_SHA256/i, path);
  }
  for (const path of [
    "crates/kaya-codex-memory-worker/Cargo.toml",
    "tests/fixtures/codex-memory-qualification/Cargo.toml",
    "tests/fixtures/codex-app-server/private-v0.169.0/upstream-main.patch",
    "scripts/build-codex-sidecars.mjs",
  ]) {
    assert.equal(existsSync(new URL("../" + path, import.meta.url)), false, path);
  }
});
