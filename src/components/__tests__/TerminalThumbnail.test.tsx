import { render } from "@testing-library/react";
import { Terminal } from "@xterm/headless";
import type { Terminal as XTerm } from "@xterm/xterm";
import { expect, it, vi } from "vitest";
import type { TerminalPane } from "../../lib/store";
import { registerViewport } from "../../lib/terminalThumbnail";
import { TerminalThumbnail } from "../TerminalThumbnail";

it("matches the live pane/session only and releases its screen on reconnect, death and unmount", async () => {
  const pane: TerminalPane = {
    id: "a", sessionId: "s", title: "", cwd: "", createdAt: 1, hasForeground: false, status: "alive",
  };
  vi.stubGlobal("IntersectionObserver", undefined);
  const ctx = { fillRect: vi.fn(), fillText: vi.fn(), setTransform: vi.fn() };
  vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(ctx as unknown as CanvasRenderingContext2D);
  const term = new Terminal({ allowProposedApi: true, cols: 199, rows: 55 });
  await new Promise<void>(done => term.write("a", done));
  const unregister = registerViewport("a", "s", term as unknown as XTerm);
  try {
    const { container, rerender, unmount } = render(<TerminalThumbnail pane={pane} />);
    const canvas = container.querySelector("canvas")!;
    expect(ctx.fillText).toHaveBeenCalledTimes(1);
    expect(canvas.width).toBe(960);
    expect(canvas.height).toBeLessThanOrEqual(600);
    rerender(<TerminalThumbnail pane={{ ...pane, sessionId: "new" }} />);
    expect(canvas.width).toBe(0);
    for (const status of ["dead", "pending"] as const) {
      rerender(<TerminalThumbnail pane={{ ...pane, status }} />);
      expect(ctx.fillText).toHaveBeenCalledTimes(1);
    }
    rerender(<TerminalThumbnail pane={{...pane,sessionId:""}} />);
    expect(ctx.fillText).toHaveBeenCalledTimes(1);
    rerender(<TerminalThumbnail pane={pane} />);
    expect(ctx.fillText).toHaveBeenCalledTimes(2);
    unmount();
    expect(canvas.width).toBe(0);
  } finally {
    unregister();
    term.dispose();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  }
});
