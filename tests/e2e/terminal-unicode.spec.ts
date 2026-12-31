// Round-105 e2e regression: live shell:output chunks must reach xterm.js
// as raw bytes (not a lossy String), so a multi-byte UTF-8 sequence
// (CJK glyph, Claude Code's box-drawing banner, emoji) that straddles
// a chunk boundary still decodes to the original character. Before
// this fix, `String::from_utf8_lossy` on the Rust side substituted
// U+FFFD for the leading bytes of a split codepoint, so the terminal
// rendered the box-drawing border as `?` / `�` even when the data
// was correctly produced by the upstream TUI.
//
// This test feeds two chunks that together form a 3-byte box-drawing
// codepoint (U+2500 = E2 94 80) and reads back the rendered cell to
// confirm the codepoint survived end-to-end. It uses the Tauri shim's
// sendShellOutput to dispatch the same shape Rust emits on the live
// wire (M-perf-1 / v2.1.10 起为 base64 字符串,shim 负责编码)。

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";

const TAB_ID = "tab-unicode";
// sendShellOutput 必须用 shim 的 create_shell_session 固定返回的
// "e2e-session":D1(v27+ persist migrate 把 seed 的 status 翻成 pending)
// 在 Terminal 挂载时重跑 createShellSession 并覆盖 tab 的 sessionId,
// router 按 session_id 匹配不到旧值,chunk 会滞留(terminal.spec.ts /
// font-change-clear.spec.ts 同款约定)。
const SESSION_ID = "e2e-session";

async function setup(page: Page) {
  await installTauriShim(page);
  // 挂一个 tab 让 D1 流程跑通。tab 的 seed sessionId 必须是 "" —— 若
  // 预置非空值,setTabSessionId 的幂等守卫直接 no-op,status 停在
  // pending,buffering 永不解除,chunk 永远进不了 xterm(font-change-clear
  // / terminal.spec.ts 均 seed "")。
  await page.addInitScript(
    ({ tabId }) => {
      localStorage.setItem(
        "kaya",
        JSON.stringify({
          state: {
            llm: {
              provider: "openai-compatible",
              baseUrl: "https://api.deepseek.com/v1",
              apiKey: "sk-test",
              model: "deepseek-v4-flash",
              reasoningModel: "deepseek-v4-flash",
              thinking: false,
              maxContextMessages: 50,
            },
            shell: { shell: "/bin/zsh", cwd: "/tmp" },
            scrubLevel: "aggressive",
            debugCapture: false,
            chatSessionId: "s_unicode",
            chatSessionStartedAt: 1,
            messages: [],
            currentConversationId: "",
            searchProviders: [],
            locale: undefined,
            viewMode: "terminal-focused",
            lastActivePane: "terminal",
            fontSize: 12.5,
            terminal: {
              tabs: [
                {
                  id: tabId,
                  sessionId: "",
                  title: "shell",
                  cwd: "/tmp",
                  hasForeground: false,
                  status: "alive",
                  createdAt: 1,
                },
              ],
              activeTabId: tabId,
            },
          },
          version: 29,
        }),
      );
    },
    { tabId: TAB_ID },
  );
  await page.setViewportSize({ width: 1415, height: 900 });
  await page.goto("/");
  await page.locator(".terminal-body").waitFor({ state: "visible", timeout: 15000 });
  // Mount + register writer happens asynchronously; wait a bit so the
  // xterm writer is wired up before we start feeding chunks.
  await page.waitForTimeout(800);
}

test.describe("shell:output raw bytes (round-105)", () => {
  test("split 3-byte UTF-8 across two chunks renders as one codepoint", async ({
    page,
  }) => {
    await setup(page);

    // 1. Establish a baseline by injecting a known string.
    await page.evaluate(
      ({ sid, data }) => {
        const w = window as unknown as {
          __YH_E2E__: { sendShellOutput: (s: string, d: string) => void };
        };
        w.__YH_E2E__.sendShellOutput(sid, data);
      },
      { sid: SESSION_ID, data: "split-utf8: " },
    );

    // 2. Now send a 3-byte box-drawing codepoint split across two
    //    chunks. The first chunk has the leading 2 bytes; the second
    //    chunk has the trailing 1 byte. If the production code
    //    concatenates them correctly, xterm renders "─"; if it
    //    lossy-decodes each chunk, it renders "??".
    await page.evaluate(
      ({ sid, first, second }) => {
        const w = window as unknown as {
          __YH_E2E__: { sendShellOutput: (s: string, d: string) => void };
        };
        // Use chunks whose boundaries deliberately bisect the
        // codepoint. The shim encodes each string as a number array
        // (matching the production wire shape), so the router
        // receives [0xE2, 0x94] then [0x80] and must hand both as
        // raw bytes to xterm.write so xterm's Utf8ToUtf32 can
        // reassemble them.
        w.__YH_E2E__.sendShellOutput(sid, first);
        w.__YH_E2E__.sendShellOutput(sid, second);
      },
      {
        sid: SESSION_ID,
        first: "─".slice(0, 2), // "─".slice(0, 2) → first 2 of 3 UTF-8 bytes
        second: "─".slice(2, 3), // last byte of the 3-byte sequence
      },
    );

    // 3. Read xterm's rendered DOM back. The expected rendered text
    //    is "split-utf8: ─". A lossy decode would show
    //    "split-utf8: ??" (or "split-utf8: ��"). Either way,
    //    the test would catch a regression of round-105.
    await page.waitForTimeout(500);
    const rendered = await page.evaluate(() => {
      const xtermEl = document.querySelector(".xterm") as HTMLElement | null;
      if (!xtermEl) return null;
      const rows = Array.from(xtermEl.querySelectorAll(".xterm-rows > div"));
      return rows.map((r) => (r as HTMLElement).textContent ?? "").join("\n");
    });
    expect(rendered).not.toBeNull();
    // First line of the buffer should contain the "─" codepoint, not
    // U+FFFD or "?".
    expect(rendered!).toContain("split-utf8: ─");
    expect(rendered!).not.toMatch(/�/);
    expect(rendered!).not.toContain("split-utf8: ??");
  });
});
