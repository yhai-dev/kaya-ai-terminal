import { test } from "node:test";
import assert from "node:assert/strict";
import { lstatSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { runProfile, readRuntimeManifest, writeRuntimeManifest } from "./dev-profiles.mjs";
import { requestedKimiFullscreen, prepareKimiFullscreenProfile } from "./g2-kimi-tui-profile.mjs";

const scenarios = ["boot", "gateway", "g2-setup", "g2-wait-probe"];
const withProfile = (run) => {
  const realHome = mkdtempSync(join(tmpdir(), "g2-kimi-"));
  try {
    const profile = runProfile(realHome, "/tmp/g2-kimi-project", "abcdef123456");
    mkdirSync(profile.home, { recursive: true });
    const manifest = readRuntimeManifest(writeRuntimeManifest(profile, { scenarios }));
    run(profile, manifest, realHome);
  } finally {
    rmSync(realHome, { recursive: true, force: true });
  }
};

test("fullscreen 只接受单独问答场景及显式固定值", () => {
  assert.equal(requestedKimiFullscreen(undefined, ["g2-wait-probe"]), false);
  assert.equal(requestedKimiFullscreen("1", ["g2-wait-probe"]), true);
  for (const value of ["", "0", "true", "%"]) {
    assert.throws(() => requestedKimiFullscreen(value, ["g2-wait-probe"]), /kimi_fullscreen_scope/);
  }
  for (const ids of [null, [], ["g2-native-wait-probe"], ["g2-wait-probe", "g2-sample"]]) {
    assert.throws(() => requestedKimiFullscreen("1", ids), /kimi_fullscreen_scope/);
  }
});

test("只写专用隔离 Kimi 配置且用排他创建保留既有文件", () => withProfile((profile, manifest, realHome) => {
  prepareKimiFullscreenProfile(profile, manifest, realHome);
  const path = join(profile.env.KIMI_CODE_HOME, "tui.toml");
  assert.equal(readFileSync(path, "utf8"), 'tui_mode = "fullscreen"\n');
  assert.equal(lstatSync(path).mode & 0o777, 0o600);
  writeFileSync(path, "fixture");
  assert.throws(() => prepareKimiFullscreenProfile(profile, manifest, realHome), /EEXIST/);
  assert.equal(readFileSync(path, "utf8"), "fixture");
}));

test("错误 run、场景或软链路径都保持零配置写入", () => withProfile((profile, manifest, realHome) => {
  assert.throws(() => prepareKimiFullscreenProfile(profile, { ...manifest, run_id: "f".repeat(12) }, realHome), /kimi_fullscreen_scope/);
  assert.throws(() => prepareKimiFullscreenProfile(profile, { ...manifest, scenarios: [...scenarios, "g2-sample"] }, realHome), /kimi_fullscreen_scope/);
  symlinkSync(realHome, profile.env.KIMI_CODE_HOME);
  assert.throws(() => prepareKimiFullscreenProfile(profile, manifest, realHome), /kimi_fullscreen_scope/);
  assert.throws(() => lstatSync(join(realHome, "tui.toml")), /ENOENT/);
}));
test('可逆问答挑战仅随显式隔离 fullscreen 探针启用',async()=>{
  const {requestedKimiWaitChallenge}=await import('./g2-kimi-tui-profile.mjs');
  assert.equal(requestedKimiWaitChallenge(undefined,true),false);
  assert.equal(requestedKimiWaitChallenge('1',true),true);
  assert.throws(()=>requestedKimiWaitChallenge('1',false), /kimi_wait_challenge_scope/);
  assert.throws(()=>requestedKimiWaitChallenge('0',true), /kimi_wait_challenge_scope/);
});
