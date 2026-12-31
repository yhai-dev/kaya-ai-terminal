// round-141 分析:重放 log 尾部,打印每个 ?2026l 帧尾的光标位置。
// 验证 "字节流本身是否存在 (0,47) 的帧尾瞬态" —— 如果有,任何
// per-frame paint 都会显示它,必须把整条 tick 链合并成一次 write。
// 用法: node tests/debug/replay-cursor-at-l.mjs <log文件> [tail字节数] [cols]
import pkg from "@xterm/headless";
const { Terminal } = pkg;
import fs from "node:fs";

const logPath = process.argv[2];
const TAIL = Number(process.argv[3] ?? 30000);
const COLS = Number(process.argv[4] ?? 121);
const data = fs.readFileSync(logPath);
const tail = data.subarray(Math.max(0, data.length - TAIL));

const term = new Terminal({ cols: COLS, rows: 50, scrollback: 0, allowProposedApi: true });
const L = Buffer.from("\x1b[?2026l");
const H = Buffer.from("\x1b[?2026h");

async function write(buf) {
  await new Promise((res) => term.write(buf, res));
}

// 从头喂(建立完整状态),在最后 TAIL 窗口内逐帧报告光标
const pre = data.subarray(0, Math.max(0, data.length - TAIL));
await write(pre);

let pos = 0;
let frame = 0;
let open = false;
while (pos < tail.length) {
  const ih = tail.indexOf(H, pos);
  const il = tail.indexOf(L, pos);
  if (ih === -1 && il === -1) {
    await write(tail.subarray(pos));
    break;
  }
  const next = ih !== -1 && (il === -1 || ih < il) ? ih : il;
  const isH = next === ih && (il === -1 || ih < il);
  const end = next + 8;
  await write(tail.subarray(pos, end));
  if (isH) {
    open = true;
  } else {
    frame++;
    const b = term.buffer.active;
    const syncOff = `frame ${frame}: cursor=(${b.cursorX},${b.cursorY})`;
    // 帧尾前 40 字节供参考
    const ctx = tail.subarray(Math.max(0, next - 40), end).toString("utf8")
      .replace(/\x1b/g, "\\e").replace(/\r/g, "\\r").replace(/\n/g, "\\n");
    console.log(`${syncOff}   …${ctx}`);
    open = false;
  }
  pos = end;
}
