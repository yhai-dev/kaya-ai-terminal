/**
 * Regression lock for the vendored xterm patch `scripts/patch-xterm.mjs`
 * (xtermjs/xterm.js#6063, present in the pinned 6.1.0-beta.300).
 *
 * Bug: `Buffer.resize`'s row-grow path can leave viewport rows with NO live
 * `BufferLine` when rows grow while `ybase > 0` and the buffer's logical
 * `lines.length` has dropped below `ybase + rows` (a state masked by stale
 * `CircularList` backing slots). The user-visible symptom in yunhou-terminal: // guard-rail-allow: yunhou-terminal
 * close a pane → the remaining pane grows (rows increase) → scrolling the
 * scrollback shows garbled/blank/repeated rows.
 *
 * The patch restores the invariant `lines.length >= ybase + rows` after the
 * resize loops by pushing blank lines. This test pins that contract so a
 * future xterm bump that drops the patch fails loudly.
 */
import { Terminal } from "@xterm/headless";
import { describe, expect, it } from "vitest";

const write = (term: Terminal, data: string): Promise<void> =>
  new Promise((resolve) => term.write(data, resolve));

/** Number of viewport rows not backed by a live BufferLine. */
function countMissingViewportRows(term: Terminal): number {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const core = (term as unknown as { _core: any })._core;
  const lines = core.buffer.lines;
  let missing = 0;
  for (let row = 0; row < term.rows; row++) {
    if (!lines.get(row)) missing++;
  }
  return missing;
}

function invariantOk(term: Terminal): boolean {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const core = (term as unknown as { _core: any })._core;
  const lines = core.buffer.lines;
  return lines.length >= core.buffer.ybase + term.rows;
}

describe("xterm Buffer.resize invariant (vendored #6063 patch)", () => {
  it("growing rows with the masked precondition keeps every viewport row backed by a live line", async () => {
    const term = new Terminal({ cols: 39, rows: 18, scrollback: 100, convertEol: false });
    // Scroll: 22 lines + cursor up 4 → ybase=5, y=13, lines.length=23.
    await write(
      term,
      Array.from({ length: 22 }, (_, i) => `line-${i}\r\n`).join("") + "\x1b[4A",
    );

    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    const core = (term as unknown as { _core: any })._core;
    // Emulate the masked precondition from #6063: the logical length has
    // dropped below ybase + rows (stale CircularList slots mask it until the
    // next resize rebuilds the backing array).
    core.buffer.lines.length = 18;

    term.resize(37, 23); // rows +5 with ybase 5 — the pane-close trigger

    expect(invariantOk(term)).toBe(true);
    expect(countMissingViewportRows(term)).toBe(0);

    // Erase + print on each bottom row must land on a live line.
    for (let row = 18; row <= 22; row++) {
      await write(term, `\x1b[${row + 1};1H\x1b[2Kbottom-${row}`);
      expect(term.buffer.active.getLine(row)).toBeDefined();
    }
    term.dispose();
  });

  it("growing rows from a healthy buffer is a no-op (no extra blank lines pushed)", async () => {
    const term = new Terminal({ cols: 100, rows: 30, scrollback: 2000, scrollOnEraseInDisplay: true });
    let out = "";
    for (let i = 0; i < 50; i++) out += `line-${i}\r\n`;
    await write(term, out);
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    const core = (term as unknown as { _core: any })._core;

    term.resize(100, 48); // grow rows, healthy state

    expect(invariantOk(term)).toBe(true);
    // Healthy grow: the invariant already held, so the patch's while-loop
    // must be a no-op — lines.length must sit exactly at ybase + rows
    // (the recycle path consumes scrollback rather than pushing blanks;
    // any over-push would put lines.length ABOVE ybase + rows).
    expect(core.buffer.lines.length).toBe(core.buffer.ybase + term.rows);
    expect(countMissingViewportRows(term)).toBe(0);
    term.dispose();
  });

  it("shrinking rows while alt buffer is empty shrinks alt.lines.maxLength so alt-screen scroll + grow does not hang", async () => {
    // 复现真实卡死路径：new Terminal() 默认 24 行，分屏/小窗先缩到 22 行，
    // 此时 alt.lines.length === 0；随后 vim 进入 alt screen (?1049h) 滚动、
    // 光标停在 y=8，Cmd+W 关闭同组 pane 后增高到 44 行。
    const term = new Terminal({ scrollback: 5000, scrollOnEraseInDisplay: true, convertEol: false });
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    const core = (term as unknown as { _core: any })._core;
    const alt = core._bufferService.buffers.alt;

    term.resize(46, 10);
    term.resize(91, 20);
    term.resize(91, 22);
    term.resize(50, 22);

    // 关键前置：空 alt buffer 缩容后 maxLength 必须同步缩到 22，而不是留在初始 24。
    expect(alt.lines.maxLength).toBe(22);

    await write(term, "\x1b[?1049h\x1b[22;1H\n\x1b[9;1H");
    expect(alt.lines.length).toBe(22);
    expect(alt.ybase).toBe(0);
    expect(alt.ydisp).toBe(0);

    const origPush = alt.lines.push.bind(alt.lines);
    let pushes = 0;
    alt.lines.push = (line: unknown) => {
      pushes += 1;
      if (pushes > 200) {
        throw new Error(
          `infinite loop in alt Buffer.resize: pushes=${pushes}, len=${alt.lines.length}, maxLen=${alt.lines.maxLength}, ybase=${alt.ybase}`,
        );
      }
      return origPush(line);
    };

    term.resize(50, 44);

    expect(pushes).toBeLessThanOrEqual(44);
    expect(alt.lines.maxLength).toBe(44);
    expect(alt.lines.length).toBe(44);
    expect(alt.ybase).toBe(0);
    expect(alt.ydisp).toBe(0);
    expect(invariantOk(term)).toBe(true);
    expect(countMissingViewportRows(term)).toBe(0);
    term.dispose();
  });

  it("growing rows when alt buffer has stale ybase > 0 terminates instead of infinite-looping in #6063", async () => {
    // 独立验证 #6063 循环上限与 ybase/ydisp 钳位：即使 alt buffer 因其他原因
    // 出现 ybase > 0（与真实故障进程中的 alt={len:24,ybase:2,y:8} 同形），
    // resize 也必须在有限步内收敛并钳回 ybase=0 / ydisp=0。
    const term = new Terminal({ cols: 50, rows: 22, scrollback: 5000, convertEol: false });
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    const core = (term as unknown as { _core: any })._core;
    const alt = core._bufferService.buffers.alt;

    await write(term, "\x1b[?1049h\x1b[9;1H");
    alt.ybase = 2;
    alt.ydisp = 2;
    alt.y = 8;

    const origPush = alt.lines.push.bind(alt.lines);
    let pushes = 0;
    alt.lines.push = (line: unknown) => {
      pushes += 1;
      if (pushes > 200) {
        throw new Error(
          `infinite loop in #6063 while loop (alt): pushes=${pushes}, len=${alt.lines.length}, maxLen=${alt.lines.maxLength}, ybase=${alt.ybase}`,
        );
      }
      return origPush(line);
    };

    term.resize(50, 44);

    expect(pushes).toBeLessThanOrEqual(44);
    expect(alt.ybase).toBe(0);
    expect(alt.ydisp).toBe(0);
    expect(alt.lines.length).toBe(44);
    expect(invariantOk(term)).toBe(true);
    for (let row = 0; row < term.rows; row++) {
      expect(alt.lines.get(alt.ybase + row)).toBeDefined();
    }
    term.dispose();
  });

  it("resizing normal buffer when ybase + newRows exceeds lines.maxLength terminates and clamps ybase/ydisp", async () => {
    // 同理验证 normal buffer：若 ybase 超过 scrollback 导致 ybase + newRows > maxLength，
    // #6063 补丁不得死循环，必须将 ybase 钳到 maxLength - newRows 且 ydisp <= ybase。
    const term = new Terminal({ cols: 40, rows: 10, scrollback: 20, convertEol: false });
    await write(term, Array.from({ length: 35 }, (_, i) => `row-${i}\r\n`).join(""));

    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    const core = (term as unknown as { _core: any })._core;
    const normal = core._bufferService.buffers.normal;
    normal.ybase = 22; // > scrollback (20)
    normal.ydisp = 22;
    normal.y = 2;

    const origPush = normal.lines.push.bind(normal.lines);
    let pushes = 0;
    normal.lines.push = (line: unknown) => {
      pushes += 1;
      if (pushes > 200) {
        throw new Error(
          `infinite loop in #6063 while loop (normal): pushes=${pushes}, len=${normal.lines.length}, maxLen=${normal.lines.maxLength}, ybase=${normal.ybase}`,
        );
      }
      return origPush(line);
    };

    term.resize(40, 20);

    expect(pushes).toBeLessThanOrEqual(40);
    expect(normal.lines.maxLength).toBe(40);
    expect(normal.ybase).toBe(20);
    expect(normal.ydisp).toBeLessThanOrEqual(normal.ybase);
    expect(normal.lines.length).toBe(40);
    expect(invariantOk(term)).toBe(true);
    for (let row = 0; row < term.rows; row++) {
      expect(normal.lines.get(normal.ybase + row)).toBeDefined();
    }
    term.dispose();
  });
});
