// round-141 复现实验 v3:先按 cols1 重放前一半,再 resize 到 cols2 继续
// 重放(字节流仍是 cols1 时代的布局)—— 模拟 "xterm 已 resize 但 PTY
// winsize 没跟上" 的错位窗口,观察是否出现 2425 式重叠 / 丢字。
// 用法: node tests/debug/replay-resize-mismatch.mjs <log> <cols1> <cols2> [resizeAtFrame]
import pkg from "@xterm/headless";
const { Terminal } = pkg;
import fs from "node:fs";

const logPath = process.argv[2];
const COLS1 = Number(process.argv[3] ?? 121);
const COLS2 = Number(process.argv[4] ?? 118);
const RESIZE_AT = Number(process.argv[5] ?? 650);
const data = fs.readFileSync(logPath);

const ROWS = 50;
const term = new Terminal({ cols: COLS1, rows: ROWS, scrollback: 0, allowProposedApi: true });

const L = Buffer.from("\x1b[?2026l");
function dumpLine(row) {
  return term.buffer.active.getLine(row)?.translateToString(true) ?? "";
}
function findRow(needle) {
  for (let y = 0; y < ROWS; y++) {
    const s = dumpLine(y);
    if (s.includes(needle)) return { y, s };
  }
  return null;
}
async function write(buf) {
  await new Promise((res) => term.write(buf, res));
}

let pos = 0;
let frameNo = 0;
let resized = false;
let printed = 0;
while (pos < data.length && printed < 25) {
  const l = data.indexOf(L, pos);
  const end = l === -1 ? data.length : l + L.length;
  await write(data.subarray(pos, end));
  frameNo++;
  if (!resized && frameNo >= RESIZE_AT) {
    resized = true;
    term.resize(COLS2, ROWS); // xterm 侧 resize,字节流仍按 COLS1 布局
    console.log(`--- frame ${frameNo}: xterm resized ${COLS1} -> ${COLS2}, byte stream unchanged ---`);
  }
  if (resized) {
    const spin = findRow("考中") ?? findRow("思考中");
    if (spin) {
      console.log(`frame ${frameNo}: row=${spin.y} |${spin.s}|`);
      printed++;
    }
  }
  pos = end;
}
