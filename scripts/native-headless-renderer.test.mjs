#!/usr/bin/env node
/**
 * `native_headless.mjs` 的**渲染器契约**测试(2026-11-06,Task 8)。
 *
 * 背景:隔离真机基座(OpenCode `/models` 对话框的样式焦点证据)用
 * `src-tauri/src/agent_runtime/native_headless.mjs` 把 PTY 字节渲染成
 * 「正文 + 逐格背景」。这个脚本此前**只在 Rust 腿的 Python 用例里**被
 * 间接覆盖 —— CI 的 Rust 腿不装 npm 依赖,所以那层覆盖在 CI 上是
 * 跳过的,渲染器回归只能靠本机发现。
 *
 * Task 2 的裁定:不给 Rust CI 腿加 `npm ci`(会把 CI 成本乘一遍),改为把
 * 渲染器契约接进**已有的 JS 门禁**(`npm test` → `test:scripts` →
 * CI 的 `test-ts` 腿,那里本来就跑 `npm ci`)。所以这里的用例在
 * `test-ts` 腿里**真正执行**渲染器。
 *
 * 无 `node_modules` 的环境(裸 Rust 腿 / 未跑过 `npm ci` 的检出)显式
 * 跳过 —— 跳过原因写在用例名里,不会静默变成「通过」。
 *
 * 契约要点(与 `native_harness.py::render_frame` 的用法一一对应):
 * - stdout 是一个 JSON 对象 `{text, styles}`;
 * - `text` 是**逐屏幕行**的正文(行号与屏幕行号一一对应),尾部换行裁掉;
 * - `styles` 是**逐格**区间 `{row, start, end, text, bg}`:`row` 是屏幕
 *   行号,`start`/`end` 是**终端格**列区间(宽字符占两格),`bg` 是背景色
 *   索引;
 * - **默认背景不产生区间** —— 焦点证据靠「显式背景」区分,默认背景的
 *   格子若也进区间,焦点行就不唯一了;
 * - 输入非法时进程必须**非零退出**(harness 把它当渲染失败,不静默接受
 *   空帧)。
 */
import test from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const renderer = resolve(repoRoot, "src-tauri/src/agent_runtime/native_headless.mjs");
const headlessBundle = resolve(
  repoRoot,
  "node_modules/@xterm/headless/lib-headless/xterm-headless.mjs",
);

// 渲染器只依赖仓库**已声明**的 `@xterm/headless`;缺依赖时显式跳过
// (裸 Rust CI 腿就是这个形态),不静默通过。
const rendererReady = existsSync(headlessBundle);
const skipReason = rendererReady
  ? false
  : "@xterm/headless 未安装(无 node_modules)—— 渲染器契约由 CI 的 test-ts 腿(npm ci 后)执行";

/** 跑一次渲染器,返回 `{status, stdout, stderr}`。 */
function render(payload) {
  const result = spawnSync(process.execPath, [renderer], {
    input: JSON.stringify(payload),
    encoding: "utf8",
    // 只留 PATH:与 `native_harness.py::_renderer_env` 同款 —— 渲染器
    // 不得依赖 NODE_OPTIONS / 代理 / 凭据。
    env: { PATH: process.env.PATH ?? "" },
  });
  return { status: result.status, stdout: result.stdout ?? "", stderr: result.stderr ?? "" };
}

/** 跑一次渲染器并解析 JSON(契约成立时)。 */
function renderJson(payload) {
  const result = render(payload);
  assert.equal(result.status, 0, `renderer failed: ${result.stderr}`);
  return JSON.parse(result.stdout);
}

/** 把字节包成 base64 的 ANSI 载荷。 */
function payload(bytes, rows = 6, cols = 40) {
  return { rows, cols, base64: Buffer.from(bytes).toString("base64") };
}

test("渲染器输出 {text, styles} 契约,正文逐屏幕行且尾部换行裁掉", { skip: skipReason }, () => {
  const frame = renderJson(payload("focused\r\nplain\r\n"));
  assert.equal(typeof frame.text, "string");
  assert.ok(Array.isArray(frame.styles), "styles 必须是数组");
  assert.equal(frame.text, "focused\nplain", "正文逐屏幕行,尾部空行裁掉");
  assert.deepEqual(frame.styles, [], "默认背景不产生样式区间");
});

test("显式背景产生逐格区间,列号按终端格计", { skip: skipReason }, () => {
  const frame = renderJson(payload("\u001b[41mfocused\u001b[0m\r\nplain"));
  assert.equal(frame.text, "focused\nplain");
  assert.equal(frame.styles.length, 7, "七个字符各一个区间");
  for (const span of frame.styles) {
    assert.equal(span.row, 0, "区间落在屏幕第 0 行");
    assert.equal(typeof span.bg, "number");
  }
  // 列区间按**终端格**:逐格递增,不重叠。
  frame.styles.forEach((span, index) => {
    assert.equal(span.start, index);
    assert.equal(span.end, index + 1);
  });
  assert.equal(frame.styles.map((span) => span.text).join(""), "focused");
  // 背景色索引:ANSI 41 = 红色 = 索引 1。
  assert.equal(frame.styles[0].bg, 1);
});

test("宽字符占两个终端格", { skip: skipReason }, () => {
  const frame = renderJson(payload("\u001b[42m中文\u001b[0m", 2, 10));
  assert.equal(frame.text, "中文");
  assert.equal(frame.styles.length, 2, "两个宽字符各一个区间");
  assert.deepEqual(
    frame.styles.map((span) => [span.start, span.end]),
    [
      [0, 2],
      [2, 4],
    ],
    "宽字符的列区间跨两格",
  );
});

test("多行画面的行号映射到屏幕行", { skip: skipReason }, () => {
  const frame = renderJson(payload("plain\r\n\u001b[42mfocus\u001b[0m\r\nplain2", 6, 40));
  assert.equal(frame.text, "plain\nfocus\nplain2");
  const rows = [...new Set(frame.styles.map((span) => span.row))];
  assert.deepEqual(rows, [1], "只有第二行带显式背景");
});

test("非法输入必须非零退出(harness 把它当渲染失败)", { skip: skipReason }, () => {
  const result = spawnSync(process.execPath, [renderer], {
    input: "not-json",
    encoding: "utf8",
    env: { PATH: process.env.PATH ?? "" },
  });
  assert.notEqual(result.status, 0, "非法输入不得静默成功");
});

test("normal buffer returns the current screen after scrolling", { skip: skipReason }, () => {
  const frame = renderJson(payload("a\r\nb\r\nc", 2, 10));
  assert.equal(frame.text, "b\nc");
});

test("scrolled styles keep screen-relative row coordinates", { skip: skipReason }, () => {
  const frame = renderJson(payload("\u001b[41ma\u001b[0m\r\nb\r\n\u001b[42mc\u001b[0m", 2, 10));
  assert.deepEqual(frame.styles.map(({ row, text, bg }) => ({ row, text, bg })), [
    { row: 1, text: "c", bg: 2 },
  ]);
});

test("alternate buffer and restored normal buffer use their own screen origin", { skip: skipReason }, () => {
  const normal = "a\r\nb\r\nc";
  const alternate = "\u001b[?1049h\u001b[Halt";
  assert.equal(renderJson(payload(normal + alternate, 2, 10)).text, "alt");
  assert.equal(renderJson(payload(normal + alternate + "\u001b[?1049l", 2, 10)).text, "b\nc");
});
