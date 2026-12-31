/**
 * round-144 (2026-08-05): scrollback 保护 —— `createScrollbackEraseFilter`
 * 剥离 PTY 输出中的 ED 3 序列(CSI 3 J / CSI ? 3 J,"erase saved lines")。
 *
 * 背景: kimi code / Claude Code 这类 normal-buffer TUI 在收到 SIGWINCH
 * (kaya resize 触发)时重绘整屏, 会先发 `ESC[2J ESC[3J ESC[H`。xterm 6.0
 * 的 `3J` 在正常 buffer 里无条件 trimStart 整个 scrollback(ybase→0,
 * ydisp→0)→ 用户全部滚动历史瞬间消失、滚动条回到初始位置。
 *
 * 本文件只测剥离逻辑本身(纯函数); 集成场景见
 * tests/e2e/terminal-scrollback-protection.spec.ts。
 */
import { describe, it, expect } from "vitest";
import { createScrollbackEraseFilter } from "../terminalTabs";
import { stubHostPlatformEach } from "../../test/stubHostPlatform";

// 2026-10-10:filter 新增 Windows 平台分支(ED3 一律放行)后,既有用例
// 锁定的是 macOS 语义 —— 根级 stub 成 darwin,使本文件与宿主机解耦
// (CI test-ts 跑 ubuntu;Windows 开发机本地跑也不会因平台分支假失败)。
// 嵌套的 Windows describe 用 stubHostPlatformEach("win32") 覆盖本 stub。
stubHostPlatformEach("darwin");

const enc = (s: string): Uint8Array => new TextEncoder().encode(s);
const dec = (u: Uint8Array): string => new TextDecoder().decode(u);

/**
 * 2026-09-11: 裸 ED3 被剥离时补的可视区清屏序列。
 * 背景(Windows `clear` 不生效): Power Shell `Clear-Host` 在 ConPTY 下
 * 可能只发 ED3 / 可视区清除不完整, kaya 丢掉 ED3 后可视区残留旧内容。
 * 此前无 ED2 时补 `ESC[2J ESC[H` 保证可视区清空(macOS `clear` 自带
 * ED2,不再冗余补,见 2026-09-11 review)。scrollback 保护语义不变 ——
 * ED3 本身仍不转发。
 */
const CLEAR = "\x1b[2J\x1b[H";

/** 写一批输入, 返回过滤后的完整输出(含 flush 尾)。 */
function runFilter(inputs: string[]): string {
  const f = createScrollbackEraseFilter();
  let out = "";
  for (const chunk of inputs) {
    out += dec(f(enc(chunk)));
  }
  out += dec(f.flush());
  return out;
}

describe("createScrollbackEraseFilter (round-144)", () => {
  it("strips a complete ESC[3J mid-stream, preserving surrounding bytes", () => {
    expect(runFilter(["hello\x1b[3Jworld"])).toBe("hello" + CLEAR + "world");
  });

  it("strips multiple ESC[3J sequences", () => {
    expect(runFilter(["a\x1b[3Jb\x1b[3Jc"])).toBe("a" + CLEAR + "b" + CLEAR + "c");
  });

  it("strips the selective variant ESC[?3J", () => {
    expect(runFilter(["a\x1b[?3Jb"])).toBe("a" + CLEAR + "b");
  });

  it("handles ESC[3J split across two writer calls (ESC[3 | J)", () => {
    expect(runFilter(["x\x1b[3", "J y"])).toBe("x" + CLEAR + " y");
  });

  it("handles ESC[?3J split across two writer calls (ESC[?3 | J)", () => {
    expect(runFilter(["x\x1b[?3", "J y"])).toBe("x" + CLEAR + " y");
  });

  it("handles a sequence split across three calls byte-by-byte", () => {
    expect(runFilter(["x\x1b", "[", "3", "J", "y"])).toBe("x" + CLEAR + "y");
  });

  it("does not strip ESC[2J (erase display) — that's the visible-area clear", () => {
    expect(runFilter(["a\x1b[2Jb"])).toBe("a\x1b[2Jb");
  });

  it("does not strip other CSI sequences with J-like finals (SGR ESC[3m)", () => {
    expect(runFilter(["a\x1b[3mb"])).toBe("a\x1b[3mb");
  });

  it("does not strip text that merely contains the letters ESC[3J", () => {
    expect(runFilter(["now press ESC[3J key"])).toBe("now press ESC[3J key");
  });

  it("does not corrupt a multi-byte UTF-8 char split across calls", () => {
    const f = createScrollbackEraseFilter();
    // '╭' is 0xE2 0x95 0xAD in UTF-8; feed it split across calls.
    const a = f(new Uint8Array([0x68, 0x69, 0xe2])); // "hi" + first byte
    const b = f(new Uint8Array([0x95, 0xad, 0x21])); // rest + "!"
    const joined = new Uint8Array([...a, ...b]);
    expect(dec(joined)).toBe("hi╭!");
  });

  it("flush semantics: tail bytes surface on the next call, and plain text is not held back", () => {
    const f = createScrollbackEraseFilter();
    const first = dec(f(enc("hello world")));
    // 无 ESC 结尾 → 全部即时输出(不得滞留普通文本)
    expect(first).toBe("hello world");
    const second = dec(f(enc("!")));
    expect(second).toBe("!");
  });

  it("an incomplete sequence is withheld until it resolves or the stream continues", () => {
    const f = createScrollbackEraseFilter();
    // 结尾是 ESC[3 前缀 → 滞留, 不输出
    expect(dec(f(enc("a\x1b[3")))).toBe("a");
    // 下一批补上 J → 合并为完整 3J → 剥离
    expect(dec(f(enc("Jb")))).toBe(CLEAR + "b");
  });
});

/**
 * round-145 (2026-08-06): redraw-aware ED 3 —— 同步帧(?2026h…?2026l)内、
 * 且本帧已见 `ESC[2J` 的 `3J` 是 TUI 全量重绘的 replace 语义, 必须**放行**
 * (重印随即重建 scrollback); 否则 round-144 的无条件剥离会把每次 SIGWINCH
 * 重绘退化成"整段 transcript 追加到 scrollback 末尾"(实测单 session 27 次
 * 全量重印, 磁盘 log 冲 10MB cap, xterm scrollback 被重复副本占满)。
 */
describe("createScrollbackEraseFilter redraw-aware (round-145)", () => {
  const SYNC_BEGIN = "\x1b[?2026h";
  const SYNC_END = "\x1b[?2026l";

  it("passes ESC[3J through inside a sync frame after ESC[2J (kimi redraw triplet)", () => {
    const redraw =
      SYNC_BEGIN + "\x1b[2J\x1b[H\x1b[3J" + "FULL-REPRINT" + SYNC_END;
    expect(runFilter(["before\r\n", redraw, "after"])).toBe(
      "before\r\n" + redraw + "after",
    );
  });

  it("passes the redraw triplet through even when split across writer calls", () => {
    const chunks = [
      SYNC_BEGIN + "\x1b[2",
      "J\x1b[H\x1b",
      "[3",
      "JREPRINT" + SYNC_END,
    ];
    expect(runFilter(chunks)).toBe(chunks.join(""));
  });

  it("handles the sync-begin sequence itself split across calls", () => {
    const chunks = ["\x1b[?202", "6h\x1b[2J\x1b[3J", "X" + SYNC_END];
    expect(runFilter(chunks)).toBe(chunks.join(""));
  });

  it("strips ESC[3J inside a sync frame when no ESC[2J preceded it in the same frame", () => {
    expect(runFilter([SYNC_BEGIN + "a\x1b[3Jb" + SYNC_END])).toBe(
      SYNC_BEGIN + "a" + CLEAR + "b" + SYNC_END,
    );
  });

  it("strips ESC[3J when ESC[2J arrived before the sync frame (gate is per-frame)", () => {
    expect(runFilter(["\x1b[2J" + SYNC_BEGIN + "a\x1b[3Jb" + SYNC_END])).toBe(
      "\x1b[2J" + SYNC_BEGIN + "a" + CLEAR + "b" + SYNC_END,
    );
  });

  it("strips ESC[3J again after the sync frame closes", () => {
    const redraw = SYNC_BEGIN + "\x1b[2J\x1b[3J" + SYNC_END;
    expect(runFilter([redraw + "x\x1b[3Jy"])).toBe(redraw + "x" + CLEAR + "y");
  });

  it("keeps stripping the bare shell `clear` pattern (ESC[H ESC[2J ESC[3J, no sync frame)", () => {
    // 2026-09-11 review:macOS/ncurses clear 自带 ED2,3J 剥离后**不再**补
    // ED3_VIEWPORT_CLEAR —— 否则每条 clear 多滚一屏空白进 scrollback。
    expect(runFilter(["a\x1b[H\x1b[2J\x1b[3Jb"])).toBe("a\x1b[H\x1b[2Jb");
  });

  it("replaces a bare ED3 with a viewport clear when no ED2 preceded it (Windows Clear-Host)", () => {
    // Windows ConPTY 只发 ED3 时必须补 ED2,否则 clear 看起来无效。
    expect(runFilter(["a\x1b[3Jb"])).toBe("a" + CLEAR + "b");
    expect(runFilter(["a\x1b[?3Jb"])).toBe("a" + CLEAR + "b");
  });

  it("passes through repeated redraw frames (each redraw replaces, none accumulate)", () => {
    const frame = (n: number) =>
      SYNC_BEGIN + `\x1b[2J\x1b[H\x1b[3JREPRINT-${n}` + SYNC_END;
    const input = [frame(1), frame(2), frame(3)];
    expect(runFilter(input)).toBe(input.join(""));
  });

  it("consumes the redraw credit: a second ESC[3J in the same frame is stripped", () => {
    const input = SYNC_BEGIN + "\x1b[2J\x1b[3J" + "x\x1b[3Jy" + SYNC_END;
    const expected = SYNC_BEGIN + "\x1b[2J\x1b[3J" + "x" + CLEAR + "y" + SYNC_END;
    expect(runFilter([input])).toBe(expected);
  });

  it("re-arms on a fresh in-frame ESC[2J after the credit was consumed", () => {
    const input =
      SYNC_BEGIN + "\x1b[2J\x1b[3J" + "x" + "\x1b[2J\x1b[3J" + SYNC_END;
    expect(runFilter([input])).toBe(input);
  });

  it("passes the selective variant ESC[?3J through inside a redraw frame (policy: same as 3J)", () => {
    const input = SYNC_BEGIN + "\x1b[2J\x1b[?3J" + SYNC_END;
    expect(runFilter([input])).toBe(input);
  });

  it("nested sync begin resets the credit (spec-invalid nesting → safe direction: strip)", () => {
    const input = SYNC_BEGIN + "\x1b[2J" + SYNC_BEGIN + "\x1b[3J" + SYNC_END;
    const expected = SYNC_BEGIN + "\x1b[2J" + SYNC_BEGIN + CLEAR + SYNC_END;
    expect(runFilter([input])).toBe(expected);
  });

  it("reset() closes a leaked unclosed frame: bare clear strips 3J again afterwards", () => {
    const f = createScrollbackEraseFilter();
    // TUI 崩溃在帧中: ?2026h + 2J 后没有 ?2026l —— inSyncFrame 泄漏。
    expect(dec(f(enc(SYNC_BEGIN + "\x1b[2Jpartial")))).toBe(
      SYNC_BEGIN + "\x1b[2Jpartial",
    );
    // 泄漏期间裸 clear 的 3J 会被误放行(review round-1 Important #1 的
    // 残余 live 风险, 字节级不可区分, 刻意接受)。
    expect(dec(f(enc("\x1b[H\x1b[2J\x1b[3J")))).toBe("\x1b[H\x1b[2J\x1b[3J");
    // replay→live 边界 reset 后: 裸 clear 的 3J 恢复剥离(clear 自带 2J,
    // 故不再补 ED3_VIEWPORT_CLEAR)。
    f.reset();
    expect(dec(f(enc("\x1b[H\x1b[2J\x1b[3J")))).toBe("\x1b[H\x1b[2J");
  });

  it("does not corrupt ESC[?25h (DECTCEM cursor show) split across calls — held then re-emitted", () => {
    const f = createScrollbackEraseFilter();
    // `\x1b[?2` 是 ?2026h/?2026l 的真前缀 → 滞留一批; 下一批补 `5h`
    // 后判定为 DECTCEM(非跟踪序列), 原样吐出。
    const a = dec(f(enc("prompt$ \x1b[?2")));
    const b = dec(f(enc("5h rest")));
    expect(a).toBe("prompt$ ");
    expect(b).toBe("\x1b[?25h rest");
  });

  it("macOS 锚点(2026-10-10 Windows 分支对照):帧外 ED2…ED3 的 3J 仍剥离", () => {
    // 与 Windows 分支同输入对照:darwin 下无 ?2026h 帧的 ED2+ED3 走旧
    // 语义 —— 3J 剥离;2J 与 3J 之间的 ESC[H 复位 viewportCleared,
    // 故补一段可视区清屏。
    expect(runFilter(["a\x1b[2J\x1b[H\x1b[3Jb"])).toBe(
      "a\x1b[2J\x1b[H" + CLEAR + "b",
    );
  });
});

/**
 * 2026-10-10: Windows 平台分支 —— ConPTY 吞 ?2026h,ED3 一律放行。
 *
 * 背景:ConPTY 是完整仿真器而非透传管道,inbox conhost 吞掉不识别的
 * 私有序列 `?2026h/l` → round-145 的帧判定在 Windows 上恒失效,重绘
 * triplet 的 3J 全被剥 → Claude Code 全量重绘退化成 append(屏幕重叠
 * 重复)。Windows 上 ED3 一律按完整清屏意图放行;裸 ED3(此前无 ED2)
 * 仍先补一段 ED3_VIEWPORT_CLEAR 再放行(ED3 不清可视区,Clear-Host
 * 只发 ED3 时不补会显得 clear 无效);重绘路径上多补的空白会被紧跟的
 * ED3 trim,无实害。macOS 语义见上方各 describe(darwin stub)。
 */
describe("createScrollbackEraseFilter Windows 平台分支 (2026-10-10)", () => {
  stubHostPlatformEach("win32");

  const SYNC_BEGIN = "\x1b[?2026h";
  const SYNC_END = "\x1b[?2026l";

  it("passes a bare ESC[3J through, prepending a viewport clear (Clear-Host keeps working)", () => {
    // Clear-Host 只发 ED3:补可视区清屏 + 放行 ED3 本体(连 scrollback
    // 一起清 —— 真终端 replace 语义,Windows 上刻意接受的取舍)。
    expect(runFilter(["a\x1b[3Jb"])).toBe("a" + CLEAR + "\x1b[3Jb");
    expect(runFilter(["a\x1b[?3Jb"])).toBe("a" + CLEAR + "\x1b[?3Jb");
  });

  it("passes the ConPTY-swallowed redraw triplet (ED2 … ED3, no ?2026h) through", () => {
    // 帧标记被 conhost 吞掉后,Claude Code 全量重绘到达 kaya 时退化为
    // 裸 `2J H 3J <重印>` —— 旧语义剥 3J → append 重叠;新语义放行。
    // 2J 与 3J 之间的 ESC[H 复位 viewportCleared → 3J 前多补一段可视区
    // 清屏(紧跟的 3J 会把多滚的空白一并 trim,无实害)。
    const redraw = "\x1b[2J\x1b[H\x1b[3J" + "FULL-REPRINT";
    expect(runFilter(["before\r\n", redraw, "after"])).toBe(
      "before\r\n" + "\x1b[2J\x1b[H" + CLEAR + "\x1b[3JFULL-REPRINT" + "after",
    );
  });

  it("passes ED3 directly after ED2 without extra compensation (no bytes between)", () => {
    // ED2 紧邻 ED3 → viewportCleared 仍 true,不重复补清屏(避免每次
    // 重绘多滚一屏空白,同 2026-09-11 review 的判定)。
    expect(runFilter(["a\x1b[2J\x1b[3Jb"])).toBe("a\x1b[2J\x1b[3Jb");
  });

  it("still passes the full ?2026h-wrapped triplet through (passthrough-capable conhost)", () => {
    // 新版 conhost(build 22621+ sync passthrough)帧标记可达:行为与
    // macOS 一致地全放行(补偿段同样因 ESC[H 复位而插入,无实害)。
    const redraw = SYNC_BEGIN + "\x1b[2J\x1b[H\x1b[3J" + "REPRINT" + SYNC_END;
    expect(runFilter([redraw])).toBe(
      SYNC_BEGIN + "\x1b[2J\x1b[H" + CLEAR + "\x1b[3JREPRINT" + SYNC_END,
    );
  });

  it("passes repeated bare ED3s, each triggering its own viewport clear", () => {
    expect(runFilter(["a\x1b[3Jb\x1b[3Jc"])).toBe(
      "a" + CLEAR + "\x1b[3J" + "b" + CLEAR + "\x1b[3J" + "c",
    );
  });

  it("handles a bare ED3 split across writer calls", () => {
    expect(runFilter(["x\x1b[3", "J y"])).toBe("x" + CLEAR + "\x1b[3J y");
  });

  it("reset() does not change Windows pass-through semantics", () => {
    const f = createScrollbackEraseFilter();
    f.reset();
    expect(dec(f(enc("a\x1b[3Jb")))).toBe("a" + CLEAR + "\x1b[3Jb");
  });

  it("reset() clears viewportCleared: first bare ED3 after reset still gets its viewport clear", () => {
    // review round-1(2026-10-10)Important #1:reset 漏清 viewportCleared
    // 时,ED2 残留的 true 会让 reset 后首个裸 ED3 丢掉补偿 —— Clear-Host
    // 在 writer 重注册后第一次调用显得无效,正是本修复要防的症状。
    const f = createScrollbackEraseFilter();
    expect(dec(f(enc("a\x1b[2J")))).toBe("a\x1b[2J");
    f.reset();
    expect(dec(f(enc("\x1b[3Jb")))).toBe(CLEAR + "\x1b[3Jb");
  });
});
