#!/usr/bin/env node
/**
 * 仅测试使用：把 PTY 字节渲染成「文本帧 + 单元格样式」。
 *
 * 输入：stdin 一个 JSON 对象 {rows, cols, base64}
 * 输出：stdout 一个 JSON 对象 {text, styles}
 *
 * 只依赖仓库已声明的 @xterm/headless，不新增任何依赖。Node 的 ESM 解析器对
 * 裸说明符会落到该包的 CommonJS 产物（具名导出会直接报错），因此这里显式引
 * 它的 ESM 入口；该入口也是仓库 postinstall 补丁脚本同步打补丁的产物。
 *
 * 本脚本只做纯内存渲染：不读文件、不发网络、不落盘，输出仅回到调用方。
 */
import { Terminal } from "@xterm/headless/lib-headless/xterm-headless.mjs";

let input = "";
for await (const chunk of process.stdin) input += chunk;
const request = JSON.parse(input);
const terminal = new Terminal({ cols: request.cols, rows: request.rows, allowProposedApi: true });
const bytes = Buffer.from(request.base64, "base64");
await new Promise((resolve) => terminal.write(bytes, resolve));
const lines = [];
const styles = [];
for (let row = 0; row < terminal.rows; row += 1) {
  const line = terminal.buffer.active.getLine(terminal.buffer.active.baseY + row);
  lines.push(line?.translateToString(true) ?? "");
  let cell = 0;
  while (line && cell < terminal.cols) {
    const item = line.getCell(cell);
    if (!item || item.getWidth() === 0) { cell += 1; continue; }
    const width = Math.max(1, item.getWidth());
    // getBgColorMode() === 0 表示默认背景；其余为 16/256/RGB 显式背景。
    if (item.getBgColorMode() !== 0) {
      styles.push({ row, start: cell, end: cell + width, text: item.getChars(), bg: item.getBgColor() });
    }
    cell += width;
  }
}
process.stdout.write(JSON.stringify({ text: lines.join("\n").replace(/\n+$/, ""), styles }));
terminal.dispose();
