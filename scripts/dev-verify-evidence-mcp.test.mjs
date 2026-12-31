// Task 4 集成:只读 evidence stdio MCP 的真实 client/server 契约测试。
// client 真正发 initialize / tools/list / tools/call;连接文件与证据全部在
// tempdir,子进程 HOME 指向 tempdir,不触碰真实 HOME / 正式版。
import { test } from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, statSync, writeFileSync, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";

const SERVER = fileURLToPath(new URL("./dev-verify-evidence-mcp.mjs", import.meta.url));
const RUN_ID = "abc123def456";
const CHECKOUT = "654321fedcba";
const TOKEN = "A".repeat(24); // 18-byte base64url 形态;绝不许出现在任何输出里。

function fixture() {
  const home = mkdtempSync(join(tmpdir(), "kaya-evidence-mcp-home-"));
  const runRoot = join(home, "evidence");
  const runDir = join(runRoot, RUN_ID);
  mkdirSync(join(runDir, "evidence"), { recursive: true, mode: 0o700 });
  writeFileSync(
    join(runDir, "trace.jsonl"),
    [
      JSON.stringify({ action_seq: 1, run_id: RUN_ID, scenario_id: "webdriver-smoke", revision: 1, route: "create_session", started_ms: 1, duration_ms: 1, outcome: "ok" }),
      JSON.stringify({ action_seq: 2, run_id: RUN_ID, scenario_id: "webdriver-smoke", revision: 1, route: "element_click", started_ms: 2, duration_ms: 1, outcome: "ok", testid: "settings-btn" }),
    ].join("\n") + "\n",
    { mode: 0o600 },
  );
  writeFileSync(
    join(runDir, "app_log.jsonl"),
    [
      JSON.stringify({ ts: "2026-11-10T09:30:00.123456789+08:00", tag: "verify_action", level: "info", payload: { event: "ui_action", verify: { run_id: RUN_ID, scenario_id: "webdriver-smoke", revision: 1, action_seq: 2 } } }),
      JSON.stringify({ ts: "2026-11-10T09:30:01+08:00", tag: "other", level: "info", payload: { secret: "SECRET-PAYLOAD" } }),
    ].join("\n") + "\n",
    { mode: 0o600 },
  );
  writeFileSync(join(runDir, "evidence", "webdriver-smoke.json"), JSON.stringify({ result: "proven", counts: { actions: 2 } }) + "\n", { mode: 0o600 });
  const reportRoot = join(home, "reports", CHECKOUT);
  mkdirSync(reportRoot, { recursive: true, mode: 0o700 });
  writeFileSync(join(reportRoot, `${RUN_ID}.json`), JSON.stringify({ run: { run_id: RUN_ID, result: "proven" } }) + "\n", { mode: 0o600 });
  const connection = join(home, "connection.json");
  writeFileSync(connection, JSON.stringify({
    format_version: 1, run_id: RUN_ID, checkout_id: CHECKOUT,
    proxy: { port: 1, token: TOKEN },
    report: join(reportRoot, `${RUN_ID}.json`),
    run_root: runRoot,
  }), { mode: 0o600 });
  return { home, connection, runRoot, reportRoot };
}

function childEnv(home, connection) {
  const env = { ...process.env, HOME: home, USERPROFILE: home, KAYA_VERIFY_MCP_CONNECTION: connection };
  delete env.TAURI_APP_PATH;
  return env;
}

async function withServer(t, home, connection, fn) {
  const transport = new StdioClientTransport({ command: process.execPath, args: [SERVER], env: childEnv(home, connection) });
  const client = new Client({ name: "kaya-evidence-test", version: "0.0.0" });
  await client.connect(transport);
  t.after(() => client.close().catch(() => {}));
  await fn(client);
}

test("initialize/tools/list 恰好五个只读工具", async (t) => {
  const fx = fixture();
  await withServer(t, fx.home, fx.connection, async (client) => {
    const tools = await client.listTools();
    assert.deepEqual(tools.tools.map((x) => x.name).sort(), [
      "get_report", "get_scenario_evidence", "get_trace", "list_runs", "read_backend_log",
    ]);
  });
});

test("五个操作全通:固定投影、分页参数、敏感 payload 与 token 零透出", async (t) => {
  const fx = fixture();
  await withServer(t, fx.home, fx.connection, async (client) => {
    const runs = await client.callTool({ name: "list_runs", arguments: {} });
    assert.equal(runs.isError, undefined);
    assert.deepEqual(runs.structuredContent.entries.map((e) => e.run_id), [RUN_ID]);

    const trace = await client.callTool({ name: "get_trace", arguments: { run_id: RUN_ID, limit: 10 } });
    assert.equal(trace.structuredContent.entries.length, 2);
    assert.equal(trace.structuredContent.entries[1].testid, "settings-btn");

    const bySeq = await client.callTool({ name: "read_backend_log", arguments: { run_id: RUN_ID, action_seq: 2 } });
    const ok = bySeq.structuredContent.entries.filter((e) => !e.degraded);
    assert.equal(ok.length, 1);
    assert.equal(ok[0].tag, "verify_action");
    assert.deepEqual(ok[0].verify, { run_id: RUN_ID, scenario_id: "webdriver-smoke", revision: 1, action_seq: 2 });

    const scen = await client.callTool({ name: "get_scenario_evidence", arguments: { run_id: RUN_ID, scenario_id: "webdriver-smoke" } });
    assert.equal(scen.structuredContent.entry.result, "proven");

    const report = await client.callTool({ name: "get_report", arguments: { run_id: RUN_ID } });
    assert.equal(report.structuredContent.entry.run.result, "proven");

    // 全量输出扫描:token / 敏感 payload 绝不透出。
    const all = JSON.stringify([runs, trace, bySeq, scen, report].map((r) => r.structuredContent));
    assert.ok(!all.includes(TOKEN), "token 零透出");
    assert.ok(!all.includes("SECRET-PAYLOAD"), "app_log payload 零透出");
  });
});

test("read_backend_log 接受 scenario_id 并使用既有行级过滤", async (t) => {
  const fx = fixture();
  await withServer(t, fx.home, fx.connection, async (client) => {
    const result = await client.callTool({ name: "read_backend_log", arguments: { run_id: RUN_ID, scenario_id: "webdriver-smoke" } });
    assert.equal(result.isError, undefined);
    assert.deepEqual(result.structuredContent.entries, []);
  });
});

test("非法参数返回 isError 固定码,不崩 server", async (t) => {
  const fx = fixture();
  await withServer(t, fx.home, fx.connection, async (client) => {
    const bad = await client.callTool({ name: "get_trace", arguments: { run_id: "!!" } });
    assert.equal(bad.isError, true);
    assert.match(String(bad.content?.[0]?.text ?? ""), /invalid_run_id/);
    const unknown = await client.callTool({ name: "delete_everything", arguments: {} });
    assert.equal(unknown.isError, true, "未知工具拒绝");
    const noRun = await client.callTool({ name: "get_trace", arguments: { run_id: "fff456fff456" } });
    assert.equal(noRun.isError, true);
    assert.match(String(noRun.content?.[0]?.text ?? ""), /verify_evidence_not_found/);
  });
});

test("连接文件校验:缺文件 / 坏格式 / 非 0600 → 非零退出,日志不含 token", async (t) => {
  const fx = fixture();
  const run = (connection, { chmod } = {}) => {
    if (chmod) chmodSync(connection, chmod);
    return new Promise((resolvePromise) => {
      const child = spawn(process.execPath, [SERVER], {
        env: childEnv(fx.home, connection), stdio: ["ignore", "pipe", "pipe"],
      });
      let stderr = "";
      child.stderr.on("data", (c) => { stderr += c; });
      child.on("exit", (code) => resolvePromise({ code, stderr }));
      setTimeout(() => child.kill("SIGKILL"), 5000).unref();
    });
  };
  // 缺文件。
  const missing = await run(join(fx.home, "nope.json"));
  assert.notEqual(missing.code, 0);
  // 坏格式。
  const bad = join(fx.home, "bad.json");
  writeFileSync(bad, JSON.stringify({ format_version: 2 }), { mode: 0o600 });
  const badRes = await run(bad);
  assert.notEqual(badRes.code, 0);
  assert.ok(!badRes.stderr.includes(TOKEN));
  // macOS 上非 0600 拒绝。
  if (process.platform === "darwin") {
    const loose = join(fx.home, "loose.json");
    writeFileSync(loose, JSON.stringify({ format_version: 1 }), { mode: 0o644 });
    chmodSync(loose, 0o644);
    const looseRes = await run(loose);
    assert.notEqual(looseRes.code, 0);
  }
});

test("default 连接路径:checkoutIdForPath 派生 active.json(driven by same connection file)", async (t) => {
  const fx = fixture();
  const projectRoot = realpathSync(resolve(fileURLToPath(new URL("..", import.meta.url))));
  const { checkoutIdForPath } = await import("./dev-profiles.mjs");
  const activeDir = join(fx.home, ".kaya-dev-home", "runs", checkoutIdForPath(projectRoot));
  mkdirSync(activeDir, { recursive: true, mode: 0o700 });
  writeFileSync(join(activeDir, "active.json"), readFileSync(fx.connection, "utf8"), { mode: 0o600 });
  const env = { ...process.env, HOME: fx.home, USERPROFILE: fx.home };
  delete env.KAYA_VERIFY_MCP_CONNECTION;
  delete env.TAURI_APP_PATH;
  const transport = new StdioClientTransport({ command: process.execPath, args: [SERVER], env });
  const client = new Client({ name: "kaya-evidence-test", version: "0.0.0" });
  await client.connect(transport);
  t.after(() => client.close().catch(() => {}));
  const trace = await client.callTool({ name: "get_trace", arguments: { run_id: RUN_ID, limit: 1 } });
  assert.equal(trace.isError, undefined);
  assert.equal(trace.structuredContent.entries.length, 1);
  assert.ok(existsSync(join(activeDir, "active.json")));
  assert.equal(statSync(fx.connection).mode & 0o777, 0o600);
});
