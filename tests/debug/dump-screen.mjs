// 从 PTY 捕获 log(原始字节流)还原最终屏幕文本(2026-08-21,配
// tests/debug/capture-pty.py 使用):给 catalog interaction_patterns /
// idle_patterns 做实测帧时,取「尾部 ~15 行」即 watcher 实际看到的形态。
// 与 replay-reasonix-frame.mjs 的区别:那个逐 sync 帧采样 spinner 行调
// 渲染 bug;这个只 dump 最终画面,供抄进 OPENCODE_*_REAL 风格常量。
// 用法: node tests/debug/dump-screen.mjs <log文件> [cols] [rows] [tail行数]
// (从项目根目录跑,依赖 node_modules 里的 @xterm/headless)
import pkg from "@xterm/headless";
const { Terminal } = pkg;
import fs from "node:fs";

const logPath = process.argv[2];
const COLS = Number(process.argv[3] ?? 120);
const ROWS = Number(process.argv[4] ?? 40);
const TAIL = Number(process.argv[5] ?? 20);
const data = fs.readFileSync(logPath);

const term = new Terminal({ cols: COLS, rows: ROWS, scrollback: 200, allowProposedApi: true });
await new Promise((res) => term.write(data, res));

const buf = term.buffer.active;
const lines = [];
for (let y = 0; y < term.rows; y++) {
  // translateToString(true) 只裁 null cell;app 写出的尾部空格仍在,
  // 抄常量前再 strip 一下,与 vt100 快照产物的形态对齐。
  lines.push((buf.getLine(y)?.translateToString(true) ?? "").replace(/\s+$/, ""));
}
console.log("=== final screen (active buffer) ===");
console.log(lines.join("\n"));
console.log("=== last " + TAIL + " lines (watcher 尾部形态) ===");
console.log(lines.slice(-TAIL).join("\n"));
console.log("=== last " + TAIL + " lines as JSON(直接可抄进 Rust &str) ===");
console.log(JSON.stringify(lines.slice(-TAIL).join("\n")));
