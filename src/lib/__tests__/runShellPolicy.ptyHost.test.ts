import { describe, expect, it } from "vitest";
import { checkRunShellPolicy, type OsFlavor, type PolicyContext } from "../runShellPolicy";

const context = (osFlavor: OsFlavor, restricted: boolean): PolicyContext => ({
  home: osFlavor === "windows" ? "C:/Users/test" : "/Users/test",
  trustedRoot: osFlavor === "windows" ? "C:/Users/test/.kaya" : "/Users/test/.kaya",
  cwd: osFlavor === "windows" ? "C:/Users/test/.kaya" : "/Users/test/.kaya",
  osFlavor,
  restrictSensitiveReads: restricted,
});

describe("runShellPolicy: ~/.kaya-host/pty-host/ 控制面与令牌禁区", () => {
  for (const flavor of ["macos", "linux", "windows"] as const) {
    for (const restricted of [false, true] as const) {
      it(`${flavor} (restricted=${restricted}): 拒绝读写 ~/.kaya-host/pty-host/`, () => {
        const reader = flavor === "windows" ? "Get-Content" : "cat";
        for (const cmd of [
          `${reader} ~/.kaya-host/pty-host/registry.json`,
          `${reader} ~/.kaya-host/pty-host/token-h1.key`,
          "grep -r token ~/.kaya-host/pty-host",
          "rm -rf ~/.kaya-host/pty-host",
          "echo hi > ~/.kaya-host/pty-host/registry.json",
        ]) {
          const decision = checkRunShellPolicy(cmd, context(flavor, restricted));
          expect(decision.allowed, cmd).toBe(false);
        }
      });
    }
  }
});
