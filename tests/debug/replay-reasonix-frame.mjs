// round-141 复现实验 v2:从文件头顺序重放 reasonix 完整 PTY 流到 headless
// xterm,在每个 sync 帧边界采样 spinner 行 + 光标位置,复现 "2425"/丢字。
// 用法: node tests/debug/replay-reasonix-frame.mjs <log文件> [cols] [起始offset]
import pkg from "@xterm/headless";
const { Terminal } = pkg;
import fs from "node:fs";

const logPath = process.argv[2];
const COLS = Number(process.argv[3] ?? 121);
const startOffset = Number(process.argv[4] ?? 0);
const data = fs.readFileSync(logPath).subarray(startOffset);

const ROWS = 50;
const term = new Terminal({ cols: COLS, rows: ROWS, scrollback: 0, allowProposedApi: true });

const H = Buffer.from("\x1b[?2026h");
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

// 顺序扫描:遇到 ?2026l(帧尾)就采样一次 spinner 行
let pos = 0;
let frameNo = 0;
let lastSample = null;
const samples = [];
while (pos < data.length) {
  const l = data.indexOf(L, pos);
  const end = l === -1 ? data.length : l + L.length;
  await write(data.subarray(pos, end));
  frameNo++;
  const spin = findRow("考中") ?? findRow("思考中");
  if (spin) {
    const cur = term.buffer.active;
    const sig = `${spin.y}|${spin.s}`;
    if (sig !== lastSample) {
      samples.push({ frameNo, y: spin.y, cx: cur.cursorX, cy: cur.cursorY, text: spin.s });
      lastSample = sig;
    }
  }
  pos = end;
}
console.log(`frames sampled: ${frameNo}, distinct spinner states: ${samples.length}`);
for (const s of samples.slice(-25)) {
  console.log(`frame ${s.frameNo}: row=${s.y} cursor=(${s.cx},${s.cy}) |${s.text}|`);
}
