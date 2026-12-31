import { describe, expect, it } from "vitest";
import { createDefaultReplayer } from "../auditEval";
import { checkRunShellPolicy, type OsFlavor, type PolicyContext } from "../runShellPolicy";

const context = (osFlavor: OsFlavor, restricted: boolean, cwd?: string): PolicyContext => ({
  home: osFlavor === "windows" ? "C:/Users/test" : "/Users/test",
  trustedRoot: osFlavor === "windows" ? "C:/Users/test/.kaya" : "/Users/test/.kaya",
  cwd: cwd ?? (osFlavor === "windows" ? "C:/Users/test/.kaya" : "/Users/test/.kaya"),
  osFlavor,
  restrictSensitiveReads: restricted,
});

describe("敏感内容读取与 Rust policy 同步", () => {
  for (const flavor of ["macos", "linux", "windows"] as const) {
    it(`${flavor}: restricted 拒读完整敏感目录和模型库留底，desktop 保持可读`, () => {
      for (const path of [
        "agents/a.json", "gateway/requests.jsonl", "agent-config-snapshots/a.json",
        "profiles/config.json.kaya-observation.abc.tmp", "profiles/config.json.kaya-observation-owner.json", "profiles/config.json.kaya-config.lock", "agent-observation/automation-scopes.json", "agent-observation/install.pending.bak", "agent-observation.bak/scopes.json", "agent-observ*/scopes.json",
        "codex/memories_v2/memory_summary.md", "codex.bak/sessions/old.jsonl",
      "codex-runtime/domains/d1/work/home/codex/config.toml", "codex-runtime.bak/domains/d1/config.toml", "codex-run*/domains/d1/config.toml", "codex-runtime.*/state.json",
        "memory/a.json", "memory/config.json", "memory/locks/legacy-store.lock",
        "memory/scopes/explicit-global/codex-home/memories/MEMORY.md",
        "audit/a.json", "conversations/a.json", "channels/a.json",
        "coordination/work.sqlite3", "remote/device.json", "debug/a.json", "tmp-images/a.png",
        "model-library.json", "model-library.json.unrestored.bak", "model-library.kaya-tmp",
        "supervision.json", "supervision.json.lock", "supervision.json.tmp", "supervision.json.bak",
        "supervision.json.tmp/nested.json", "supervision.json.*", "supervis*",
        "supervision.lock", "supervision.lock.tmp",
      ]) {
        const command = `${flavor === "windows" ? "Get-Content" : "cat"} ~/.kaya/${path}`;
        expect(checkRunShellPolicy(command, context(flavor, true)), command).toMatchObject({
          allowed: false, stage: "policy", reason: expect.stringContaining("[policy:trusted-read-miss]"),
        });
        expect(checkRunShellPolicy(command, context(flavor, false)).allowed, command).toBe(true);
      }
      // 误伤守卫:相似前缀的非控制面路径在 restricted 模式下仍可读
      for (const safePath of ["codex-runtime-other/x", "supervision-other.json", "supervision-other.lock"]) {
        const command = `${flavor === "windows" ? "Get-Content" : "cat"} ~/.kaya/${safePath}`;
        expect(checkRunShellPolicy(command, context(flavor, true)).allowed, command).toBe(true);
      }
    });
    it(`${flavor}: usage 只允许真实日期的精确事件文件`, () => {
      const reader = flavor === "windows" ? "Get-Content" : "cat";
      for (const file of ["upload.json", "upload-cn.json.tmp", "upload-intl.json", "upload.lock", "*", "events-*.jsonl", "events-2026-02-30.jsonl", "events-2026-11-03.jsonl.bak"]) {
        expect(checkRunShellPolicy(`${reader} ~/.kaya/usage/${file}`, context(flavor, true)).allowed, file).toBe(false);
      }
      expect(checkRunShellPolicy(`${reader} ~/.kaya/usage/events-2026-11-03.jsonl`, context(flavor, true))).toMatchObject({ allowed: true, stage: "trusted_read" });
    });
  }
  it.each([
    "ls | head ~/.kaya/coordination/work.sqlite3",
    "wc -c ~/.kaya/coordination/work.sqlite3",
    "shasum ~/.kaya/coordination/work.sqlite3",
    "grep -r x ~/.kaya/coordination",
    "grep -r x", "ps aux | grep -r x", "rg x", "sort < ~/.kaya/coordination/work.sqlite3",
    "grep -r token ~/.kaya/codex-runtime",
    "grep -r token ~/.kaya/codex-runtime.bak",
    "grep -r token ~/.kaya/codex-run*",
    "rg token ~/.kaya/codex-runtime",
    "find ~/.kaya/codex-runtime -exec cat {} +",
    "sort < ~/.kaya/codex-runtime/domains/d1/work/home/codex/config.toml",
    "wc -c ~/.kaya/codex-runtime/domains/d1/work/home/codex/config.toml",
    "ls | head ~/.kaya/codex-runtime/domains/d1/work/home/codex/config.toml",
    "grep -r anchor ~/.kaya/supervision.json",
    "grep -r anchor ~/.kaya/supervision.json.*",
    "grep -r anchor ~/.kaya/supervis*",
    "rg anchor ~/.kaya/supervision.json.bak",
    "find ~/.kaya/supervision.json -exec cat {} +",
    "sort < ~/.kaya/supervision.json",
    "sort < ~/.kaya/supervision.json.tmp",
    "wc -c ~/.kaya/supervision.json",
    "ls | head ~/.kaya/supervision.json.lock",
  ])("所有读分支均拒绝敏感内容: %s", (command) => {
    expect(checkRunShellPolicy(command, context("macos", true))).toMatchObject({ allowed: false, stage: "policy" });
  });
  it("cwd 位于 codex-runtime 时隐式递归搜索被拒绝，desktop 仍放行", () => {
    expect(
      checkRunShellPolicy("grep -r token", context("macos", true, "/Users/test/.kaya/codex-runtime")),
    ).toMatchObject({ allowed: false, stage: "policy", reason: expect.stringContaining("[policy:trusted-read-miss]") });
    expect(
      checkRunShellPolicy("grep -r token", context("macos", false, "/Users/test/.kaya/codex-runtime")).allowed,
    ).toBe(true);
    expect(
      checkRunShellPolicy("grep -r token", context("macos", true, "/Users/test/.kaya/codex-runtime-other")).allowed,
    ).toBe(true);
  });
  it("denySensitiveRead 拒因包含 codex-runtime 与 supervision.json", () => {
    const res = checkRunShellPolicy("cat ~/.kaya/codex-runtime/domains/d1/config.toml", context("macos", true));
    expect(res.allowed).toBe(false);
    expect(res.reason).toContain("codex-runtime");
    expect(res.reason).toContain("supervision.json");
  });
  it("macOS/Windows 大小写不敏感，Linux 保留目录与控制文件大小写语义", () => {
    for (const target of [
      "Coordination/a",
      "Codex-Runtime/domains/d1/config.toml",
      "CODEX-RUNTIME.bak/domains/d1/config.toml",
      "Codex-Run*/domains/d1/config.toml",
      "Supervision.json",
      "SUPERVISION.JSON.lock",
      "Supervision.json.tmp",
      "Supervision.lock",
      "Supervis*",
    ]) {
      expect(checkRunShellPolicy(`cat ~/.kaya/${target}`, context("macos", true)).allowed, `macos: ${target}`).toBe(false);
      expect(checkRunShellPolicy(`Get-Content ~/.kaya/${target}`, context("windows", true)).allowed, `windows: ${target}`).toBe(false);
      expect(checkRunShellPolicy(`cat ~/.kaya/${target}`, context("linux", true)).allowed, `linux: ${target}`).toBe(true);
    }
    expect(
      checkRunShellPolicy("grep -r token", context("macos", true, "/Users/test/.kaya/Codex-Runtime")).allowed,
    ).toBe(false);
    expect(
      checkRunShellPolicy("grep -r token", context("linux", true, "/Users/test/.kaya/Codex-Runtime")).allowed,
    ).toBe(true);
  });
  it("非敏感文档、用量事件和纯 metadata 仍可回放", () => {
    const replay = createDefaultReplayer(context("macos", true));
    expect(replay.replayRunShell("cat ~/.kaya/coordination/work.sqlite3")).toMatchObject({ decision: "deny", stage: "policy" });
    expect(replay.replayRunShell("cat ~/.kaya/docs/agent.md")).toMatchObject({ decision: "allow", stage: "trusted_read" });
    expect(checkRunShellPolicy("ls ~/.kaya/coordination", context("macos", true)).allowed).toBe(true);
  });
});
