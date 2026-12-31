// Round-126: wire-shape tripwires for the app_log Tauri wrappers.
//
// Like history-wrappers.test.ts (round-111), this locks:
//   1. Command name (snake_case on the Rust side).
//   2. `{ args: { ... } }` envelope shape (per CLAUDE.md
//      "Tauri command call shape").
//   3. snake_case field names matching the Rust `AppLogAppendArgs` /
//      `AppLogRotateArgs` structs in `src-tauri/src/app_log_tauri.rs`.
//
// Breaking any of the three silently fails to deserialize on the
// Rust side and the user-facing error is "undefined" / silent
// failure. The `chat_args_rejects_camel_case_payload` cargo
// tripwire is the canonical precedent for this pattern.

import { describe, it, expect } from "vitest";
import { invokeMock } from "../../test/setup";
import { appendAppLog, rotateAppLog } from "../tauri";

describe("app_log wrappers — wire shape", () => {
  it("appendAppLog uses { args: { tag, level, payload } } snake_case", async () => {
    invokeMock.mockResolvedValueOnce("/Users/example/.kaya/logs/app-2026-07-18.jsonl");
    const path = await appendAppLog("cursor", "info", {
      stage: "A",
      activeClass: "x",
    });
    expect(invokeMock).toHaveBeenCalledWith("app_log_append", {
      args: {
        tag: "cursor",
        level: "info",
        payload: { stage: "A", activeClass: "x" },
      },
    });
    expect(path).toBe("/Users/example/.kaya/logs/app-2026-07-18.jsonl");
  });

  it("appendAppLog accepts warn / error / debug levels", async () => {
    invokeMock.mockResolvedValueOnce("/x");
    await appendAppLog("boot-race", "warn", { tabId: "t1" });
    expect(invokeMock).toHaveBeenLastCalledWith("app_log_append", {
      args: { tag: "boot-race", level: "warn", payload: { tabId: "t1" } },
    });

    invokeMock.mockResolvedValueOnce("/x");
    await appendAppLog("resize-pty", "error", { err: "EINVAL" });
    expect(invokeMock).toHaveBeenLastCalledWith("app_log_append", {
      args: { tag: "resize-pty", level: "error", payload: { err: "EINVAL" } },
    });

    invokeMock.mockResolvedValueOnce("/x");
    await appendAppLog("im-state", "debug", { state: "composing" });
    expect(invokeMock).toHaveBeenLastCalledWith("app_log_append", {
      args: {
        tag: "im-state",
        level: "debug",
        payload: { state: "composing" },
      },
    });
  });

  it("rotateAppLog uses { args: { keep_days } } snake_case + returns count", async () => {
    invokeMock.mockResolvedValueOnce(2);
    const removed = await rotateAppLog(7);
    expect(invokeMock).toHaveBeenCalledWith("app_log_rotate", {
      args: { keep_days: 7 },
    });
    expect(removed).toBe(2);
  });

  it("rotateAppLog accepts keep_days = 0 (disable rotation)", async () => {
    invokeMock.mockResolvedValueOnce(0);
    const removed = await rotateAppLog(0);
    expect(invokeMock).toHaveBeenCalledWith("app_log_rotate", {
      args: { keep_days: 0 },
    });
    expect(removed).toBe(0);
  });
});