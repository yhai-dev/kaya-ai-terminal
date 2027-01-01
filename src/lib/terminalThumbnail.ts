import type { Terminal } from "@xterm/xterm";

// 只读当前视口。隐藏的 xterm 也会解析数据，但不保证触发渲染事件、保留 WebGL。
type Source = { sessionId: string; term: Terminal };
const sources = new Map<string, Source>();
const observers = new Map<string, Set<() => void>>();

export function registerViewport(paneId: string, sessionId: string, term: Terminal) {
  const source = { sessionId, term };
  sources.set(paneId, source);
  observers.get(paneId)?.forEach(refresh => refresh());
  return () => {
    if (sources.get(paneId) !== source) return;
    sources.delete(paneId);
    observers.get(paneId)?.forEach(refresh => refresh());
  };
}

const ansi = [
  "#1a1f25", "#ff5d5d", "#2ecc71", "#f8b400", "#5eb1ff", "#c792ea", "#82d4ff", "#e6e9ee",
  "#6b7480", "#ff8585", "#5fd99c", "#ffc824", "#85c4ff", "#d8b4f0", "#a8e1ff", "#ffffff",
];
const hex = (rgb: number) => "#" + rgb.toString(16).padStart(6, "0");
const cube = (n: number) => n === 0 ? 0 : 55 + 40 * n;
for (let i = 0; i < 216; i++) {
  ansi.push(hex((cube(Math.floor(i / 36)) << 16) | (cube(Math.floor(i / 6) % 6) << 8) | cube(i % 6)));
}
for (let i = 0; i < 24; i++) ansi.push(hex((8 + i * 10) * 0x010101));

export function paintViewport(
  canvas: HTMLCanvasElement,
  term: Terminal,
  options?: { allowSynchronized?: boolean },
) {
  if (!options?.allowSynchronized && term.modes.synchronizedOutputMode) return;
  const ctx = canvas.getContext("2d", { alpha: false });
  if (!ctx) return;
  const { cols, rows } = term;
  const width = cols * 10, height = rows * 20;
  const scale = Math.min(1, 960 / width, 600 / height);
  if (canvas.width !== Math.ceil(width * scale)) canvas.width = Math.ceil(width * scale);
  if (canvas.height !== Math.ceil(height * scale)) canvas.height = Math.ceil(height * scale);
  ctx.setTransform(scale, 0, 0, scale, 0, 0);
  // Match var(--bg-terminal) (#0e1012) on .overview-panes so object-fit: contain letterboxing has no two-tone seam.
  const background = "#0e1012", foreground = "#e6e9ee";
  ctx.fillStyle = background;
  ctx.fillRect(0, 0, width, height);
  const buffer = term.buffer.active;
  const cell = buffer.getNullCell();
  const cursorRow = term.modes.showCursor ? buffer.baseY + buffer.cursorY : -1;
  for (let row = 0; row < rows; row++) {
    const lineIndex = buffer.viewportY + row;
    const line = buffer.getLine(lineIndex);
    if (!line) continue;
    for (let col = 0; col < cols; col++) {
      if (!line.getCell(col, cell) || cell.getWidth() === 0) continue;
      const cursor = lineIndex === cursorRow && col === buffer.cursorX;
      const chars = cell.isInvisible() ? "" : cell.getChars();
      if (!cursor && !chars && cell.isAttributeDefault()) continue;
      let fg = cell.isFgDefault() ? foreground : cell.isFgRGB() ? hex(cell.getFgColor()) : ansi[cell.getFgColor()];
      let bg = cell.isBgDefault() ? background : cell.isBgRGB() ? hex(cell.getBgColor()) : ansi[cell.getBgColor()];
      if (cell.isInverse()) [bg, fg] = [fg, bg];
      const x = col * 10, y = row * 20, span = cell.getWidth() * 10;
      if (cursor || bg !== background) {
        ctx.fillStyle = cursor ? "#f8b400" : bg;
        ctx.fillRect(x, y, span, 20);
      }
      if (cell.isInvisible()) continue;
      ctx.fillStyle = cursor ? background : fg;
      ctx.globalAlpha = cell.isDim() ? 0.6 : 1;
      if (chars && chars !== " ") {
        ctx.font = (cell.isItalic() ? "italic " : "") + (cell.isBold() ? "bold " : "") + "16px Menlo, Consolas, monospace";
        ctx.fillText(chars, x, y + 16, span);
      }
      if (cell.isUnderline()) ctx.fillRect(x, y + 18, span, 1);
      if (cell.isStrikethrough()) ctx.fillRect(x, y + 10, span, 1);
      ctx.globalAlpha = 1;
    }
  }
}

// 同一屏多次输出只预约一次重绘，空闲零轮询。旧回调无权操作换代后的画布。
function mirror(canvas: HTMLCanvasElement, term: Terminal) {
  let disposed = false;
  let next: number | undefined, idle: number | undefined, recovery: number | undefined;
  function draw() {
    if (disposed || document.hidden) return;
    if (term.modes.synchronizedOutputMode) {
      // xterm 的 DEC 2026 1s 超时只在未暂停的 RenderService 上启动；
      // 隐藏/后台终端（含 TabOverview 新建或未前台过的标签）的渲染器处于暂停态，
      // .zshrc/.bashrc 发出的未闭合 `\e[?2026h` 会让 synchronizedOutputMode 持续为 true。
      // 等待超过 DEC 2026 超时窗（1100ms）后仍处于同步态时强制绘制当前缓冲快照，
      // 既避免正常短同步帧撕裂与空闲轮询，也消除缩略图永久纯黑缺陷。
      recovery ??= window.setTimeout(() => {
        recovery = undefined;
        if (!disposed && !document.hidden) {
          paintViewport(canvas, term, { allowSynchronized: true });
        }
      }, 1100);
      return;
    }
    window.clearTimeout(recovery);
    recovery = undefined;
    paintViewport(canvas, term);
  }
  function changed() {
    if (disposed || next !== undefined) return;
    next = window.setTimeout(() => {
      next = undefined;
      draw();
    }, 180);
  }
  function output() {
    if (disposed) return;
    changed();
    canvas.dataset.active = "true";
    window.clearTimeout(idle);
    idle = window.setTimeout(() => { delete canvas.dataset.active; }, 1200);
  }
  const subscriptions = [
    term.onWriteParsed(output), term.onScroll(changed), term.onResize(changed),
    term.buffer.onBufferChange(changed),
  ];
  draw();
  return () => {
    disposed = true;
    window.clearTimeout(next);
    window.clearTimeout(recovery);
    window.clearTimeout(idle);
    subscriptions.forEach(subscription => subscription.dispose());
    delete canvas.dataset.active;
    canvas.width = 0;
  };
}

export function bindThumbnail(canvas: HTMLCanvasElement, paneId: string, sessionId: string) {
  let visible = typeof IntersectionObserver === "undefined";
  let closed = false;
  let current: Source | undefined;
  let release: (() => void) | undefined;
  function refresh() {
    const source = !closed && visible && !document.hidden ? sources.get(paneId) : undefined;
    const match = source?.sessionId === sessionId && sessionId ? source : undefined;
    if (current === match) return;
    release?.();
    current = match;
    release = match ? mirror(canvas, match.term) : undefined;
  }
  const observer = visible ? undefined : new IntersectionObserver(entries => {
    visible = entries[entries.length - 1].isIntersecting;
    refresh();
  });
  const listeners = observers.get(paneId) ?? new Set();
  observers.set(paneId, listeners);
  listeners.add(refresh);
  document.addEventListener("visibilitychange", refresh);
  observer?.observe(canvas);
  refresh();
  return () => {
    closed = true;
    observer?.disconnect();
    document.removeEventListener("visibilitychange", refresh);
    listeners.delete(refresh);
    if (!listeners.size) observers.delete(paneId);
    refresh();
  };
}
