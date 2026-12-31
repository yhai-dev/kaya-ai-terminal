// 派发到 Kimi 前只预置一次隔离运行的渲染档。该设置不证明 CLI 已采用该档。
import { mkdirSync, realpathSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { nativeSetupProfileSafe } from "./g2-native-setup-scope.mjs";

const WAIT_PROBE = "g2-wait-probe";
const RUN_STAGES = ["boot", "gateway", "g2-setup", WAIT_PROBE];

export function requestedKimiFullscreen(value, requested) {
  if (value === undefined) return false;
  if (value !== "1" || !Array.isArray(requested) || requested.length !== 1 || requested[0] !== WAIT_PROBE) {
    throw new Error("verify_usage_error: kimi_fullscreen_scope");
  }
  return true;
}

export function requestedKimiWaitChallenge(value, fullscreen) {
  if (value === undefined) return false;
  if (value !== '1' || fullscreen !== true) throw new Error('verify_usage_error: kimi_wait_challenge_scope');
  return true;
}

export function prepareKimiFullscreenProfile(profile, manifest, realHome) {
  const stages = manifest?.scenarios;
  if (!Array.isArray(stages) || stages.length !== RUN_STAGES.length
    || !RUN_STAGES.every((name, index) => stages[index] === name)
    || !nativeSetupProfileSafe(profile, manifest, realHome)) {
    throw new Error("verify_isolation_error: kimi_fullscreen_scope");
  }

  const dir = profile.env.KIMI_CODE_HOME;
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  if (realpathSync(dir) !== join(realpathSync(profile.home), ".kimi-code")) {
    throw new Error("verify_isolation_error: kimi_fullscreen_scope");
  }
  writeFileSync(join(dir, "tui.toml"), 'tui_mode = "fullscreen"\n', { flag: "wx", mode: 0o600 });
}
