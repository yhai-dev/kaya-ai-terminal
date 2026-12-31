/**
 * Regression lock for the vendored xterm patches `scripts/patch-xterm.mjs`
 * (round-148): both target the "viewport jumps to the TOP of scrollback and
 * stops following output during long TUI sessions (claude code / kimi code)"
 * reports (2026-08-14). Root causes, both verified in the pinned
 * 6.1.0-beta.300 bundles:
 *
 * 1. xtermjs/xterm.js#6046 — `eraseInDisplay` case 3
 *    (`ESC[3J`) trims scrollback and zeroes `ybase`/`ydisp` but leaves
 *    `isUserScrolling` set. kaya's scrollbackErase filter deliberately
 *    passes kimi code's `?2026h … 2J … 3J … ?2026l` full-redraw triplet,
 *    so a user who is scrolled up reading when the triplet lands gets
 *    pinned at the absolute top while the session keeps writing at the
 *    bottom — until they manually scroll back down.
 *    Patch: clear `isUserScrolling` in the ED3 trim so output follows again.
 *
 * 2. Capped-scrollback drift — once `lines.length` hits
 *    `scrollback + rows`, every streamed line recycles the oldest line and
 *    (with `isUserScrolling`) decrements `ydisp` to keep the viewport pinned
 *    on the same content. That drift is intended, but when `ydisp` reaches 0
 *    the viewport clamps at the oldest surviving line, the flag stays set,
 *    and streaming output visibly auto-scrolls the view up to the very top
 *    and sticks there. Long sessions always hit the cap — this is the
 *    "长会话" trigger.
 *    Patch: when the drift lands `ydisp` on 0, clear `isUserScrolling` so
 *    the same `scroll()` call's trailing `isUserScrolling || (ydisp=ybase)`
 *    snaps the viewport back to the (churning) bottom.
 *
 * The DOM builds (xterm.mjs / xterm.js) can't run in the node vitest env;
 * their coverage is the patcher's per-bundle byte-verification + loud-fail,
 * since BufferService/eraseInDisplay are the same source compiled into both
 * headless and DOM builds. These tests pin both contracts so a future xterm
 * bump that drops the patches fails loudly.
 */
import { Terminal } from "@xterm/headless";
import { describe, expect, it } from "vitest";

const write = (term: Terminal, data: string): Promise<void> =>
  new Promise((resolve) => term.write(data, resolve));

const writeLines = (term: Terminal, n: number, tag = "l"): Promise<void> =>
  write(term, Array.from({ length: n }, (_, i) => `${tag}-${i}\r\n`).join(""));

/** Active buffer scroll state via the (proposed-api) internal view. */
function scrollState(term: Terminal): { ydisp: number; ybase: number } {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const buf = (term as unknown as { _core: any })._core.buffer;
  return { ydisp: buf.ydisp, ybase: buf.ybase };
}

describe("xterm scroll-follow (vendored #6046 + cap-drift patches)", () => {
  it("bare ESC[3J while scrolled up: later output follows the bottom instead of pinning at the top (#6046)", async () => {
    const term = new Terminal({ cols: 80, rows: 10, scrollback: 100 });
    await writeLines(term, 60);
    let { ybase } = scrollState(term);
    expect(ybase).toBeGreaterThan(20);

    term.scrollLines(-20); // user scrolled up reading → isUserScrolling = true
    let st = scrollState(term);
    expect(st.ydisp).toBe(st.ybase - 20);
    expect(st.ydisp).toBeGreaterThan(0);

    // shell-style `clear`-alike ED 3: trim ALL scrollback → ybase/ydisp → 0.
    await write(term, "\x1b[3J");
    st = scrollState(term);
    expect(st.ydisp).toBe(0);
    expect(st.ybase).toBe(0);

    // Session keeps writing at the bottom. Unpatched: ydisp stays 0 forever
    // (isUserScrolling leaked true). Patched: viewport follows again.
    await writeLines(term, 5, "after");
    st = scrollState(term);
    expect(st.ydisp).toBe(st.ybase);
    expect(st.ybase).toBe(5);
    term.dispose();
  });

  it("kimi-code full-redraw triplet (?2026h 2J 3J ?2026l) while scrolled up: output follows the bottom after the redraw", async () => {
    // scrollOnEraseInDisplay mirrors the kaya Terminal config
    // (Terminal.tsx): the 2J half of the triplet scrolls the screen into
    // scrollback before the 3J half trims it.
    const term = new Terminal({ cols: 80, rows: 10, scrollback: 100, scrollOnEraseInDisplay: true });
    await writeLines(term, 60);
    term.scrollLines(-20);
    const before = scrollState(term);
    expect(before.ydisp).toBeGreaterThan(0);

    await write(term, "\x1b[?2026h\x1b[2J\x1b[3J\x1b[H\x1b[?2026l");
    const after = scrollState(term);
    expect(after.ybase).toBe(0);
    expect(after.ydisp).toBe(0);

    // Post-redraw streaming must resume following the bottom. The triplet's
    // `\x1b[H` homed the cursor, so write past one screen to actually scroll.
    await writeLines(term, 15, "stream");
    const st = scrollState(term);
    expect(st.ybase).toBeGreaterThan(0);
    expect(st.ydisp).toBe(st.ybase);
    term.dispose();
  });

  it("capped scrollback: drift keeps the viewport pinned on the same content until ydisp reaches 0, then follows the bottom again", async () => {
    // scrollback 30 + rows 10 → CircularList cap 40. 100 lines → capped,
    // ybase pinned at 30, oldest line recycled per new line.
    const term = new Terminal({ cols: 80, rows: 10, scrollback: 30 });
    await writeLines(term, 100);
    const { ybase } = scrollState(term);
    expect(ybase).toBe(30);

    term.scrollLines(-10); // user reading 10 lines up
    expect(scrollState(term).ydisp).toBe(20);

    // 5 more streamed lines: content-pinning drift (intended upstream
    // behavior) walks ydisp down one per recycled line — NOT a jump.
    await writeLines(term, 5, "drift");
    expect(scrollState(term).ydisp).toBe(15);

    // Stream past the top: unpatched ydisp clamps at 0 and sticks (the
    // "auto-scrolls to the very top" report). Patched: once the drift hits
    // 0, isUserScrolling clears and the viewport follows the bottom again.
    await writeLines(term, 20, "burst");
    const st = scrollState(term);
    expect(st.ydisp).toBe(st.ybase);
    expect(st.ybase).toBe(30);
    term.dispose();
  });
});
