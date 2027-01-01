import { Terminal } from "@xterm/headless";
import type { Terminal as BrowserTerminal } from "@xterm/xterm";
import { afterEach, describe, expect, it, vi } from "vitest";
import { bindThumbnail, paintViewport, registerViewport } from "../terminalThumbnail";

function surface() {
  const canvas = document.createElement("canvas");
  const ctx = {
    fillStyle: "", fillText: vi.fn(), fillRect: vi.fn(), setTransform: vi.fn(),
    canvas, globalAlpha: 1, font: "",
  };
  vi.spyOn(canvas, "getContext").mockReturnValue(ctx as unknown as CanvasRenderingContext2D);
  return { canvas, ctx };
}

const write = (term: Terminal, text: string) => new Promise<void>(done => term.write(text, done));
const browser = (term: Terminal) => term as unknown as BrowserTerminal;
const terminal = () => new Terminal({ cols: 18, rows: 3, allowProposedApi: true });

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("terminal thumbnails", () => {
  it("uses the scrolled viewport and active alternate buffer without changing the PTY grid", async () => {
    const term = terminal();
    const { canvas, ctx } = surface();
    await write(term, "a\r\nb\r\nc\r\nd");
    term.scrollToTop();
    const text = () => ctx.fillText.mock.calls.map(([ch]) => ch).join("");
    paintViewport(canvas, browser(term));
    expect(text()).toBe("abc");
    expect(ctx.fillRect).toHaveBeenCalledWith(0, 0, 180, 60);
    expect(ctx.fillStyle).toBe("#e6e9ee");
    const firstFillColors: string[] = [];
    ctx.fillRect.mockImplementation(() => { firstFillColors.push(ctx.fillStyle); });
    paintViewport(canvas, browser(term));
    expect(firstFillColors[0]).toBe("#0e1012");
    expect(term.buffer.active.viewportY).toBe(0);
    await write(term, "\x1b[?1049h\x1b[H\x1b[2Jxyz");
    ctx.fillText.mockClear();
    paintViewport(canvas, browser(term));
    expect(text()).toBe("xyz");
    expect([term.cols, term.rows]).toEqual([18, 3]);
    term.dispose();
  });

  it("renders ANSI palette, RGB, inverse, wide and decorated glyphs but not concealed text", async () => {
    const term = terminal();
    const { canvas, ctx } = surface();
    const painted = new Map<string, [string,number,number]>();
    ctx.fillText.mockImplementation((ch,x,_y,width) => painted.set(ch,[ctx.fillStyle,x,width]));
    await write(term, "\x1b[?25l\x1b[31;1;3;4;9m界\x1b[0;38;5;46mA\x1b[38;2;4;8;16mB\x1b[38;5;232mC\x1b[7;44mD\x1b[8msecret");
    paintViewport(canvas, browser(term));
    expect([...painted.keys()]).toEqual(["界","A","B","C","D"]);
    expect(painted.get("界")![2]).toBe(2 * painted.get("A")![2]);
    expect(painted.get("A")![1]).toBe(painted.get("界")![2]);
    expect(painted.get("A")![0]).toBe("#00ff00");
    expect(painted.get("B")![0]).toBe("#040810");
    expect(painted.get("C")![0]).toBe("#080808");
    expect(painted.get("D")![0]).toBe("#5eb1ff");
    expect(ctx.fillRect.mock.calls.length).toBeGreaterThan(2);
    term.dispose();
  });

  it("does not draw a half-finished synchronized frame by default, allows explicit recovery override, and tolerates missing canvas context", async () => {
    const term = terminal();
    const { canvas, ctx } = surface();
    await write(term, "\x1b[?2026hZ");
    paintViewport(canvas, browser(term));
    expect(ctx.fillText).not.toHaveBeenCalled();
    paintViewport(canvas, browser(term), { allowSynchronized: true });
    expect(ctx.fillText).toHaveBeenCalledTimes(1);
    ctx.fillText.mockClear();
    await write(term, "\x1b[?2026l");
    paintViewport(canvas, browser(term));
    expect(ctx.fillText).toHaveBeenCalledTimes(1);
    vi.mocked(canvas.getContext).mockReturnValue(null);
    expect(() => paintViewport(canvas, browser(term))).not.toThrow();
    term.dispose();
  });

  it("only connects a live, visible matching generation, coalesces updates and tears down stale callbacks", async () => {
    const term = terminal();
    await write(term, "A");
    vi.useFakeTimers();
    const { canvas, ctx } = surface();
    let observe!: (entries: Partial<IntersectionObserverEntry>[]) => void;
    const disconnect = vi.fn();
    vi.stubGlobal("IntersectionObserver", class {
      constructor(cb: typeof observe) { observe = cb; }
      observe() {}
      disconnect = disconnect;
    });
    let dirty!: () => void;
    const dispose = vi.fn();
    const source = Object.create(term);
    Object.defineProperty(source,"onWriteParsed",{value: (cb: () => void) => {dirty = cb;return { dispose }}});
    const stop = bindThumbnail(canvas, "a", "s");
    const closeWrong = registerViewport("a", "other", source);
    observe([{ isIntersecting:true }]);
    expect(ctx.fillText).not.toHaveBeenCalled();
    const close = registerViewport("a","s",source);
    expect(ctx.fillText).toHaveBeenCalledTimes(1);
    expect(canvas.dataset.active).toBeUndefined();
    closeWrong();
    dirty();dirty();dirty();
    expect(ctx.fillText).toHaveBeenCalledTimes(1);
    vi.advanceTimersByTime(210);
    expect(ctx.fillText).toHaveBeenCalledTimes(2);
    expect(canvas.dataset.active).toBe("true");
    vi.advanceTimersByTime(1600);
    expect(canvas.dataset.active).toBeUndefined();
    const stale = dirty;
    dirty();
    observe([{ isIntersecting:false }]);
    expect(dispose).toHaveBeenCalledTimes(1);
    expect(canvas.width).toBe(0);
    stale();
    vi.advanceTimersByTime(500);
    expect(ctx.fillText).toHaveBeenCalledTimes(2);
    observe([{ isIntersecting:true }]);
    expect(ctx.fillText).toHaveBeenCalledTimes(3);
    const hidden = vi.spyOn(document,"hidden","get").mockReturnValue(true);
    document.dispatchEvent(new Event("visibilitychange"));
    expect(canvas.width).toBe(0);
    hidden.mockReturnValue(false);
    document.dispatchEvent(new Event("visibilitychange"));
    expect(ctx.fillText).toHaveBeenCalledTimes(4);
    const replacement = registerViewport("a","s",source);
    close();
    expect(canvas.width).toBeGreaterThan(0);
    replacement();
    expect(canvas.width).toBe(0);
    stop();
    expect(disconnect).toHaveBeenCalledOnce();
    observe([{isIntersecting:true}]);
    const cleanup = registerViewport("a","s",source);
    expect(canvas.width).toBe(0);
    cleanup();
    term.dispose();
  });
});

it.each([false, true])("repaints when synchronized output ends silently, initially=%s", async initial => {
  const term = terminal();
  await write(term,"X");
  const { canvas,ctx } = surface();
  let sync = initial;
  let parsed!: () => void;
  const source = Object.create(term);
  Object.defineProperties(source,{
    modes: {get:()=>({synchronizedOutputMode:sync,showCursor:false})},
    onWriteParsed: {value:(cb:()=>void)=>{parsed=cb;return {dispose:vi.fn()}}},
  });
  vi.useFakeTimers();
  vi.stubGlobal("IntersectionObserver",undefined);
  const unregister = registerViewport("a","s",source);
  const unbind = bindThumbnail(canvas,"a","s");
  try {
    if (!initial) {
      expect(ctx.fillText).toHaveBeenCalledOnce();
      ctx.fillText.mockClear();
      sync=true;
      parsed();
    }
    vi.advanceTimersByTime(500);
    expect(ctx.fillText).not.toHaveBeenCalled();
    sync=false;
    vi.advanceTimersByTime(1000);
    expect(ctx.fillText).toHaveBeenCalledOnce();
    vi.advanceTimersByTime(10000);
    expect(ctx.fillText).toHaveBeenCalledOnce();
    sync=true;
    parsed();
    vi.advanceTimersByTime(220);
    unbind();
    sync=false;
    vi.advanceTimersByTime(1500);
    expect(ctx.fillText).toHaveBeenCalledOnce();
  } finally {
    unregister();
    unbind();
    term.dispose();
  }
});

it("paints a paused hidden terminal stuck in synchronized output after the DEC 2026 timeout window without idle polling", async () => {
  const term = terminal();
  await write(term, "LIVE");
  const { canvas, ctx } = surface();
  let parsed!: () => void;
  const source = Object.create(term);
  Object.defineProperties(source, {
    modes: { get: () => ({ synchronizedOutputMode: true, showCursor: false }) },
    onWriteParsed: { value: (cb: () => void) => { parsed = cb; return { dispose: vi.fn() }; } },
  });
  vi.useFakeTimers();
  vi.stubGlobal("IntersectionObserver", undefined);
  const unregister = registerViewport("hidden-pane", "s1", source);
  const unbind = bindThumbnail(canvas, "hidden-pane", "s1");
  try {
    // Within DEC 2026 frame window: must defer to avoid tearing a real synchronized frame.
    vi.advanceTimersByTime(500);
    expect(ctx.fillText).not.toHaveBeenCalled();

    // Past 1100ms recovery window: even with synchronizedOutputMode still true (paused hidden renderer),
    // must paint the viewport snapshot instead of remaining permanently black.
    vi.advanceTimersByTime(700);
    expect(ctx.fillText.mock.calls.map(([ch]) => ch).join("")).toBe("LIVE");
    const drawsAfterFirst = ctx.fillText.mock.calls.length;

    // Idle period: zero polling.
    vi.advanceTimersByTime(10_000);
    expect(ctx.fillText).toHaveBeenCalledTimes(drawsAfterFirst);

    // Subsequent output while still stuck in synchronizedOutputMode schedules one bounded repaint.
    ctx.fillText.mockClear();
    const nextWrite = write(term, "2");
    await vi.advanceTimersByTimeAsync(50);
    await nextWrite;
    parsed();
    vi.advanceTimersByTime(500);
    expect(ctx.fillText).not.toHaveBeenCalled();
    vi.advanceTimersByTime(900);
    expect(ctx.fillText.mock.calls.map(([ch]) => ch).join("")).toBe("LIVE2");
    const drawsAfterSecond = ctx.fillText.mock.calls.length;
    vi.advanceTimersByTime(10_000);
    expect(ctx.fillText).toHaveBeenCalledTimes(drawsAfterSecond);
  } finally {
    unregister();
    unbind();
    term.dispose();
  }
});
