// tests/e2e/helpers/charWidth.ts
//
// Windows 移植 Phase 4(2026-08-24):xterm fontFamily 链按平台命中不同
// 字体 —— macOS 命中 SF Mono(≈0.602em,fontSize 12.5 时 ≈7.53px),
// Windows 命中 Cascadia Mono(≈0.588em,≈7.35px)。spec 里硬编码
// macOS 字宽必挂,因此 cols 换算一律页面内实测。
//
// 探针口径(2026-08-24 重写,修 e2e-windows cols 系统性偏差):
//   xterm 6.1 的 CharSizeService 用 canvas 2d `measureText("W")` 量字宽
//   (node_modules/@xterm/xterm/src/browser/services/CharSizeService.ts
//   ::TextMetricsMeasureStrategy),font 取自 XTerm options.fontFamily /
//   options.fontSize。探针必须复刻这条链路:
//   - 此前探针读 `.xterm` 元素的 computed fontFamily —— 但 xterm **从不**
//     把 options.fontFamily 写到 .xterm 元素上(grep xterm.js:
//     style.fontFamily 只写到 composition-view / char-measure-element),
//     computed 值是从 body 继承的 UI 字体栈。macOS 上 SF Pro 数字宽
//     (≈7.84px)侥幸落在 ±5 容差边界内没暴露;Windows 上解析成 Arial
//     ("0" ≈0.556em ≈6.95px),而 xterm 实际命中 Cascadia Mono
//     (≈7.35px),expectedCols 系统性偏大 ~12(实证:1411px pane,
//     探针预期 202/203,xterm 实际 190)。
//   - 测量方式同步从 DOM span getBoundingClientRect 改为 canvas
//     measureText("W"),与 xterm 的测量入口逐字节一致(Windows 字体
//     hinting 下两种测量可能发散,复刻同一入口才能消掉这类残差)。

import type { Page } from "@playwright/test";

// XTerm options.fontFamily 的拷贝 —— source of truth 在
// src/components/Terminal.tsx 的 `new XTerm({ fontFamily: ... })`
// (2026-07-01 链)。**两侧手动同步**:改任一边记得检查另一边
// (.xterm 元素上没有这个字体,无法页面内反查,只能复制字面量)。
const XTERM_FONT_FAMILY =
  'ui-monospace, SFMono-Regular, "SF Mono", Menlo, "Cascadia Mono", Consolas, "Apple Color Emoji", "Segoe UI Emoji", "Noto Color Emoji", monospace';

// FitAddon.proposeDimensions 在 scrollback>0 时恒为滚动条预留 14px
// (node_modules/@xterm/addon-fit/lib/addon-fit.js:
// `scrollback === 0 ? 0 : overviewRuler?.width || 14`),与平台无关
// (macOS overlay 滚动条不占位也照减)。app 的 .xterm 元素无 padding,
// 故 cols = floor((paneWidth - 14) / charWidth)。
export const XTERM_FIT_HRESERVE_PX = 14;

/**
 * 页面内实测终端单字符宽度(px),复刻 xterm CharSizeService 的
 * canvas measureText("W") 口径。
 * 前置:终端已 mount(.xterm 存在);fontSize 变化后需重新测量。
 */
export async function measureCharWidth(page: Page): Promise<number> {
  return page.evaluate((fontFamily) => {
    const store = (window as unknown as Record<string, unknown>)
      .__zustandStore__ as { getState: () => { fontSize: number } } | undefined;
    const fontSize = store?.getState().fontSize ?? 12.5;
    // 与 xterm TextMetricsMeasureStrategy 同入口:canvas 2d,
    // ctx.font = `${fontSize}px ${fontFamily}`,量单个 "W"。
    // (xterm 用 OffscreenCanvas,普通 canvas 的 2d 测量在同一浏览器
    // 内数值一致,这里用普通 canvas 兼容所有 runner。)
    const ctx = document.createElement("canvas").getContext("2d");
    if (!ctx) return 0;
    ctx.font = `${fontSize}px ${fontFamily}`;
    return ctx.measureText("W").width;
  }, XTERM_FONT_FAMILY);
}
