// Round-105 regression: shell:output must carry raw bytes, not lossy strings.
//
// xterm.js's parser is byte-oriented and stores split multi-byte sequences
// in its internal `Utf8ToUtf32` interim buffer (see node_modules/@xterm/xterm/
// src/common/input/TextDecoder.ts:139). Feeding it a lossy String that has
// U+FFFD replacing split bytes loses the original code point — the box
// border / prompt arrow xterm will see is a replacement character.
//
// Real PTY reads can split a 3-byte UTF-8 sequence across chunks. The
// router must therefore accept the raw bytes on the shell:output payload
// and pass them through to xterm.write as a Uint8Array. Wire 形态
// (M-perf-1 / v2.1.10 起):Rust base64 编码 → JSON string → 路由层
// atob 解码成 Uint8Array → xterm.write。

import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { useStore } from "../store";
import * as tauriModule from "../tauri";
import { __resetShellOutputListenerForTests } from "../tauri";

function seedTabs() {
  useStore.setState({
    terminal: {
      tabs: [
        {
          id: "t1",
          layout: { kind: "leaf" as const, paneId: "t1" },
          panes: {
            t1: {
              id: "t1",
              sessionId: "s1",
              title: "A",
              cwd: "~",
              hasForeground: false,
              status: "alive" as const,
              createdAt: 1,
            },
          },
          activePaneId: "t1",
          createdAt: 1,
        },
      ],
      activeTabId: "t1",
    },
    setTerminalTabs: (t) =>
      useStore.setState((s) => ({ terminal: { ...s.terminal, tabs: t } })),
    setActiveTabId: (id) =>
      useStore.setState((s) => ({ terminal: { ...s.terminal, activeTabId: id } })),
    setShellAlive: () => {},
    shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
  });
}

describe("shell:output Unicode preservation (round-105)", () => {
  let capturedHandler:
    | ((p: { session_id: string; kind: string; data: string }) => void)
    | null = null;

  async function installCaptureMock() {
    __resetShellOutputListenerForTests();
    const terminalTabs = await import("../terminalTabs");
    terminalTabs.__testResetShellOutputRouterForTests();
    vi.spyOn(tauriModule, "onShellOutput").mockImplementation(
      async (h: (p: { session_id: string; kind: string; data: string }) => void) => {
        capturedHandler = h;
        return () => {};
      },
    );
    await terminalTabs.installShellOutputRouter();
  }

  beforeEach(async () => {
    capturedHandler = null;
    seedTabs();
    // round-139: clear coalescing window state between tests (pending
    // timers + lastFlushAt clock are module state — see terminalTabs.ts
    // OUTPUT_COALESCE_WINDOW_MS).
    const { __resetPendingOutputForTests } = await import("../terminalTabs");
    __resetPendingOutputForTests();
    await installCaptureMock();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("xterm.write receives a Uint8Array when payload.data is a base64 byte string", async () => {
    const { setActiveXtermRef } = await import("../terminalTabs");
    const writes: unknown[] = [];
    setActiveXtermRef("t1", { write: (d) => writes.push(d) });

    // U+2500 BOX DRAWINGS LIGHT HORIZONTAL = E2 94 80
    const split = [0xe2, 0x94]; // first two bytes of a 3-byte sequence
    // M-perf-1(v2.1.10): wire 形态是 base64 字符串(0xE2 0x94 → "4pQ=")。
    capturedHandler!({ session_id: "s1", kind: "stdout", data: "4pQ=" });
    const { __flushPendingOutputForTests } = await import("../terminalTabs");
    __flushPendingOutputForTests(); // round-139: trailing 合帧,断言前同步 flush
    expect(writes).toHaveLength(1);
    const w = writes[0] as unknown;
    expect(w).toBeInstanceOf(Uint8Array);
    expect(Array.from(w as Uint8Array)).toEqual(split);
  });

  it("two consecutive split chunks concatenate to the original UTF-8 codepoint in xterm.write calls", async () => {
    const { setActiveXtermRef } = await import("../terminalTabs");
    const writes: Uint8Array[] = [];
    setActiveXtermRef("t1", { write: (d) => writes.push(d as Uint8Array) });

    // Split a 3-byte box-drawing codepoint across two chunks.
    // M-perf-1(v2.1.10): base64 wire 形态,[0xE2,0x94]→"4pQ="、[0x80]→"gA=="。
    capturedHandler!({ session_id: "s1", kind: "stdout", data: "4pQ=" });
    capturedHandler!({ session_id: "s1", kind: "stdout", data: "gA==" });

    // round-139: the second chunk lands in the 8ms coalescing window —
    // flush it synchronously so both writes are visible below.
    const { __flushPendingOutputForTests } = await import("../terminalTabs");
    __flushPendingOutputForTests();

    // Concatenating the bytes from ALL writes must reconstruct the
    // original E2 94 80 (U+2500) — xterm's internal Utf8ToUtf32 buffer
    // handles the split on its own, but only if we hand it the raw bytes.
    // (round-139: 纯 trailing 合帧把两个 chunk 合并成一次 write,所以
    // 不再按 writes[0]/writes[1] 索引,拼接全部 writes 即可。)
    const merged = new Uint8Array(writes.flatMap((w) => [...w]));
    expect(Array.from(merged)).toEqual([0xe2, 0x94, 0x80]);
  });
});
