import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { mkdtemp, readFile, realpath, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { e2eChildEnv, runPlaywright, startE2EServer } from "./playwright-with-port.mjs";

test("startE2EServer 用 Node server listen(0) 持有端口并挂载 Vite middleware", async () => {
  let config;
  let listens = 0;
  let httpCloses = 0;
  let viteCloses = 0;
  const httpServer = {
    address: () => ({ port: 41234 }),
    on() {},
    once() {},
    listen(port, host, callback) {
      assert.equal(port, 0);
      assert.equal(host, "127.0.0.1");
      listens += 1;
      callback();
    },
    close(callback) {
      httpCloses += 1;
      callback();
    },
  };
  const server = await startE2EServer({
    createHttpServer: () => httpServer,
    async createServer(value) {
      config = value;
      return {
        middlewares() {},
        async close() { viteCloses += 1; },
      };
    },
  });
  assert.equal(config.envDir, false);
  assert.equal(config.server.middlewareMode.server, httpServer);
  assert.equal(config.server.hmr.server, httpServer);
  assert.equal(server.port, 41234);
  assert.equal(server.origin, "http://127.0.0.1:41234");
  assert.equal(listens, 1);
  await server.close();
  assert.equal(viteCloses, 1);
  assert.equal(httpCloses, 1);
});

async function runWithFakeServer(t, exitCode) {
  const dir = await mkdtemp(join(tmpdir(), "kaya-playwright-port-"));
  const cli = join(dir, "cli.mjs");
  const output = join(dir, "result.json");
  await writeFile(
    cli,
    `import { writeFileSync } from "node:fs";
writeFileSync(${JSON.stringify(output)}, JSON.stringify({
  port: process.env.PLAYWRIGHT_E2E_PORT,
  ready: process.env.PLAYWRIGHT_E2E_SERVER_READY,
  args: process.argv.slice(2),
}));
process.exitCode = ${exitCode};
`,
  );
  let closes = 0;
  const code = await runPlaywright(["tests/e2e/chat.spec.ts", "--workers=1"], {
    cliPath: cli,
    env: { ...process.env, PLAYWRIGHT_E2E_PORT: "should-be-replaced" },
    async startServer() {
      return {
        port: 41234,
        origin: "http://127.0.0.1:41234",
        async close() { closes += 1; },
      };
    },
  });
  const result = JSON.parse(await readFile(output, "utf8"));
  assert.equal(result.port, "41234");
  assert.equal(result.ready, "1");
  assert.deepEqual(result.args, ["test", "tests/e2e/chat.spec.ts", "--workers=1"]);
  assert.equal(closes, 1);
  return code;
}

test("runPlaywright 注入 server 端口与 ready 标记并正常退出", async () => {
  assert.equal(await runWithFakeServer(null, 0), 0);
});

test("runPlaywright 传播非零退出码且仍关闭 server", async () => {
  assert.equal(await runWithFakeServer(null, 7), 7);
});

test("Vite 关闭失败时仍释放 HTTP listener", async () => {
  let httpCloses = 0;
  const httpServer = {
    address: () => ({ port: 41234 }),
    on() {},
    once() {},
    listen(_port, _host, callback) { callback(); },
    close(callback) {
      httpCloses += 1;
      callback();
    },
  };
  const server = await startE2EServer({
    createHttpServer: () => httpServer,
    async createServer() {
      return {
        middlewares() {},
        async close() { throw new Error("vite close failed"); },
      };
    },
  });
  await assert.rejects(server.close(), /vite close failed/);
  assert.equal(httpCloses, 1);
});

test("SIGINT/SIGTERM 转发给 Playwright，退出后移除监听并关闭 server", async () => {
  const dir = await mkdtemp(join(tmpdir(), "kaya-playwright-signal-"));
  const cli = join(dir, "cli.mjs");
  await writeFile(cli, "process.exit(0);\n");
  const child = new EventEmitter();
  const signals = new EventEmitter();
  const forwarded = [];
  child.kill = (signal) => {
    forwarded.push(signal);
    return true;
  };
  let closes = 0;
  let markSpawned;
  const spawned = new Promise((resolve) => { markSpawned = resolve; });
  const running = runPlaywright([], {
    cliPath: cli,
    spawn: () => {
      markSpawned();
      return child;
    },
    signalTarget: signals,
    async startServer() {
      return {
        port: 41234,
        origin: "http://127.0.0.1:41234",
        async close() { closes += 1; },
      };
    },
  });
  // 就绪由「子进程已 spawn」这个事实决定：信号监听器在 spawn 之后同步注册，
  // 不用固定墙钟等待去赌它已经就位。
  await spawned;
  assert.equal(signals.listenerCount("SIGINT"), 1);
  assert.equal(signals.listenerCount("SIGTERM"), 1);
  signals.emit("SIGINT");
  signals.emit("SIGTERM");
  assert.deepEqual(forwarded, ["SIGINT", "SIGKILL"]);
  child.emit("exit", 130);
  assert.equal(await running, 130);
  assert.equal(signals.listenerCount("SIGINT"), 0);
  assert.equal(signals.listenerCount("SIGTERM"), 0);
  assert.equal(closes, 1);
});

test("startE2EServer 禁用 envDir 后不从临时目录加载 .env 与 .env.local", async (t) => {
  const dir = await mkdtemp(join(tmpdir(), "kaya-e2e-envdir-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  await writeFile(join(dir, ".env"), "VITE_DUMMY_E2E_DOTENV=from-dotenv\n");
  await writeFile(join(dir, ".env.local"), "VITE_DUMMY_E2E_LOCAL=from-local\n");
  let resolvedEnv;
  const { createServer } = await import("vite");
  const server = await startE2EServer({
    root: dir,
    configFile: false,
    async createServer(cfg) {
      assert.equal(cfg.envDir, false);
      const vite = await createServer(cfg);
      resolvedEnv = vite.config.env;
      return vite;
    },
  });
  await server.close();
  assert.equal(resolvedEnv.VITE_DUMMY_E2E_DOTENV, undefined);
  assert.equal(resolvedEnv.VITE_DUMMY_E2E_LOCAL, undefined);
});

test("startE2EServer 支持显式 define 透传，同时仍禁用 envDir 不加载 .env / .env.local", async (t) => {
  // macOS tmpdir() 为 /var/... symlink；realpath 确保 Vite 按 root 变换模块而非原样静态吐出
  const dir = await realpath(await mkdtemp(join(tmpdir(), "kaya-e2e-define-")));
  t.after(() => rm(dir, { recursive: true, force: true }));
  await writeFile(join(dir, ".env"), "VITE_DUMMY_E2E_DOTENV=from-dotenv\n");
  await writeFile(
    join(dir, ".env.local"),
    "VITE_YUNHOU_ENV=prod\nVITE_DUMMY_E2E_LOCAL=from-local\n",
  );
  await writeFile(
    join(dir, "check.js"),
    [
      "export const env = import.meta.env.VITE_YUNHOU_ENV;",
      "export const local = import.meta.env.VITE_DUMMY_E2E_LOCAL;",
      "export const dotenv = import.meta.env.VITE_DUMMY_E2E_DOTENV;",
      "",
    ].join("\n"),
  );
  const server = await startE2EServer({
    root: dir,
    configFile: false,
    define: {
      "import.meta.env.VITE_YUNHOU_ENV": JSON.stringify("staging"),
    },
  });
  let body;
  try {
    const res = await fetch(`${server.origin}/check.js`);
    assert.equal(res.status, 200);
    body = await res.text();
  } finally {
    await server.close();
  }
  assert.match(body, /"VITE_YUNHOU_ENV":\s*"staging"/);
  assert.doesNotMatch(body, /"prod"|from-local|from-dotenv/);
});

test("e2eChildEnv 与 runPlaywright 在 mock/未设模式隔离假凭据并保留 e2e 开关，live 模式保留显式入口", async (t) => {
  const dir = await mkdtemp(join(tmpdir(), "kaya-e2e-child-env-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const cli = join(dir, "cli.mjs");
  const output = join(dir, "env.json");
  const blockedKeys = [
    "DEEPSEEK_API_KEY",
    "TAVILY_API_KEY",
    "OPENAI_API_KEY",
    "GH_TOKEN",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NODE_OPTIONS",
    "KAYA_LIVE_AGENT_TESTS",
    "CUSTOM_SECRET_INPUT",
  ];
  await writeFile(
    cli,
    `import { writeFileSync } from "node:fs";
writeFileSync(${JSON.stringify(output)}, JSON.stringify(process.env));
process.exitCode = 0;
`,
  );

  const sharedInput = {
    PATH: process.env.PATH,
    HOME: dir,
    YH_E2E_CPU_THROTTLE: "4",
    YH_E2E_COVERAGE: "1",
    ...Object.fromEntries(blockedKeys.map((k) => [k, `dummy-${k}`])),
  };

  for (const mode of [undefined, "mock"]) {
    const input = mode === undefined ? sharedInput : { ...sharedInput, TEST_MODE: mode };
    const unit = e2eChildEnv(input, 41234);
    assert.equal(unit.TEST_MODE, "mock");
    assert.equal(unit.CARGO_NET_OFFLINE, "true");
    assert.equal(unit.YH_E2E_CPU_THROTTLE, "4");
    assert.equal(unit.YH_E2E_COVERAGE, "1");
    for (const key of blockedKeys) assert.ok(!(key in unit), key);

    const code = await runPlaywright(["tests/e2e/about.spec.ts"], {
      cliPath: cli,
      env: input,
      async startServer() {
        return { port: 41235, origin: "http://127.0.0.1:41235", async close() {} };
      },
    });
    assert.equal(code, 0);
    const childEnv = JSON.parse(await readFile(output, "utf8"));
    assert.equal(childEnv.TEST_MODE, "mock");
    assert.equal(childEnv.CARGO_NET_OFFLINE, "true");
    assert.equal(childEnv.YH_E2E_CPU_THROTTLE, "4");
    assert.equal(childEnv.YH_E2E_COVERAGE, "1");
    assert.equal(childEnv.PLAYWRIGHT_E2E_PORT, "41235");
    assert.equal(childEnv.PLAYWRIGHT_E2E_SERVER_READY, "1");
    for (const key of blockedKeys) assert.ok(!(key in childEnv), key);
  }

  const liveInput = { ...sharedInput, TEST_MODE: "live" };
  const liveUnit = e2eChildEnv(liveInput, 41236);
  assert.equal(liveUnit.TEST_MODE, "live");
  assert.equal(liveUnit.DEEPSEEK_API_KEY, "dummy-DEEPSEEK_API_KEY");

  const liveCode = await runPlaywright(["tests/e2e/chat-live.spec.ts"], {
    cliPath: cli,
    env: liveInput,
    async startServer() {
      return { port: 41237, origin: "http://127.0.0.1:41237", async close() {} };
    },
  });
  assert.equal(liveCode, 0);
  const liveChildEnv = JSON.parse(await readFile(output, "utf8"));
  assert.equal(liveChildEnv.TEST_MODE, "live");
  assert.equal(liveChildEnv.DEEPSEEK_API_KEY, "dummy-DEEPSEEK_API_KEY");
  assert.equal(liveChildEnv.YH_E2E_COVERAGE, "1");
  assert.equal(liveChildEnv.PLAYWRIGHT_E2E_PORT, "41237");
});
