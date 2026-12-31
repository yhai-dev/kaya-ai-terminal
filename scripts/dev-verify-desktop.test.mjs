// Task 4 review round 1: dev-verify-desktop 的有界 stderr 环缓冲区契约测试。
import { test } from "node:test";
import assert from "node:assert/strict";
import { StderrRing, activateDesktopForTest, isolatedVerificationEnv, verificationViteConfig } from "./dev-verify-desktop.mjs";

test("isolated desktop 只继承构建白名单，所有凭据环境变量与未知变量零传递", () => {
  const result=isolatedVerificationEnv(
    {PATH:'/bin',USER:'user',LANG:'en_US.UTF-8',OPENAI_API_KEY:'secret',MAGIC_TOKEN:'secret',OTHER:'secret'},
    {HOME:'/isolated',CARGO_HOME:'/cargo',KAYA_VERIFY_MANIFEST:'/isolated/manifest',CLAUDE_CONFIG_DIR:'/isolated/claude',TAURI_WEBDRIVER_PORT:'12345',UNEXPECTED_PASSWORD:'secret'},
    '/real-home',
  );
  assert.deepEqual(result,{PATH:'/bin',USER:'user',LANG:'en_US.UTF-8',HOME:'/isolated',CARGO_HOME:'/cargo',KAYA_VERIFY_MANIFEST:'/isolated/manifest',CLAUDE_CONFIG_DIR:'/isolated/claude',TAURI_WEBDRIVER_PORT:'12345',RUSTUP_HOME:'/real-home/.rustup'});
});

test("Kimi 问答写入开关只从已校验 profile 传给隔离桌面", () => {
  const flag='KAYA_G2_KIMI_WAIT_CHALLENGE';
  assert.equal(isolatedVerificationEnv({[flag]:'1'}, {}, '/real-home')[flag],undefined);
  assert.equal(isolatedVerificationEnv({}, {[flag]:'0'}, '/real-home')[flag],undefined);
  assert.equal(isolatedVerificationEnv({}, {[flag]:'1'}, '/real-home')[flag],'1');
});

test("验收 Vite 不向浏览器暴露调用者的 VITE 凭据", async () => {
  const old=process.env.VITE_TEST_SECRET;
  process.env.VITE_TEST_SECRET='synthetic-private-value';
  const {createServer}=await import('vite');
  const server=await createServer({...verificationViteConfig(),configFile:false,plugins:[{name:'test-env',resolveId:(id)=>id==='/test-env'?'\0test-env':null,load:(id)=>id==='\0test-env'?'export const env=import.meta.env.VITE_YUNHOU_ENV; export const region=import.meta.env.VITE_YUNHOU_REGION;':null}],server:{host:'127.0.0.1',port:0}});
  try {
    await server.listen();
    const port=server.httpServer.address().port;
    const body=await (await fetch(`http://127.0.0.1:${port}/@vite/env`)).text();
    assert.doesNotMatch(body,/synthetic-private-value|VITE_TEST_SECRET/);
    const module=await (await fetch(`http://127.0.0.1:${port}/test-env`)).text();
    assert.match(module,/"staging"/);
    assert.match(module,/"cn"/);
  } finally {
    await server.close();
    if (old===undefined) delete process.env.VITE_TEST_SECRET; else process.env.VITE_TEST_SECRET=old;
  }
});

test("desktop activation finds the real app PID in the CLI's descendant tree", async () => {
  // 应用进程是 CLI 的**孙进程**(node → cargo → kaya):只查直接子进程永远
  // 找不到 → 窗口没被激活 → 后台 WKWebView 不建 PTY(实测:新 tab 的
  // sessionId 永远为空)。同时**不得**激活进程树之外的同名应用
  //(用户自己装的那个 kaya)。
  const calls = [];
  const exec = async (command, args) => {
    calls.push([command, args]);
    if (command === "/bin/ps") {
      return {
        stdout: [
          "  424    1 node /path/to/tauri.js",
          "  500  424 cargo run --no-default-features",
          " 4242  500 /path/to/debug/kaya",
          " 9999    1 /Applications/kaya.app/Contents/MacOS/kaya",
        ].join("\n"),
      };
    }
    return { stdout: "" };
  };
  assert.equal(
    await activateDesktopForTest(424, exec, { appPath: "/path/to/debug/kaya" }),
    4242,
  );
  // 必须带 -A:不带时 ps 只列当前会话的进程,后台验收 run 的应用进程不可见
  // (独立审查:激活永远失败 → 窗口不在前台 → 新 tab 不建 PTY)。
  assert.deepEqual(calls[0], ["/bin/ps", ["-A", "-o", "pid=,ppid=,command="]]);
  assert.deepEqual(calls.at(-1), [
    "/usr/bin/osascript",
    ["-e", 'tell application "System Events" to set frontmost of first process whose unix id is 4242 to true'],
  ]);
});

const CAP = 64;

function ringOf(parts, cap = CAP) {
  const r = new StderrRing({ cap });
  for (const p of parts) r.append(Buffer.from(p));
  return r;
}

test("cap:超限丢最旧字节,尾部(最新输出)完整保留", () => {
  const r = ringOf(["a".repeat(40), "b".repeat(40)], CAP); // 80 > 64
  const text = r.window().toString("utf8");
  // 尾部必须完整等于最后写入的内容。
  assert.ok(text.endsWith("b".repeat(40)), "最新 chunk 必须完整保留");
  // 有截断标记 + 保留体 ≤ cap。
  assert.match(text, /<<<kaya-verify stderr truncated: \d+ bytes dropped>>>/);
  assert.ok(r.window().length <= CAP + 64, "窗口总量有界(体 ≤ cap + 单行标记)");
  assert.ok(r.droppedBytes() === 16, "恰好丢弃 16 字节(80-64)");
});

test("ordering:保留体是完整流的真后缀(除标记行外)", () => {
  const parts = ["11111", "22222", "33333", "44444", "55555"];
  const full = parts.join("");
  const r = ringOf(parts, 12); // 保留最后 12 字节
  const body = r.window().toString("utf8").split("\n").pop(); // 标记行后即是保留体
  assert.ok(full.endsWith(body), "保留体必须是完整流的后缀");
  assert.equal(body, full.slice(full.length - 12));
});

test("truncation marker:未超限不出现,超限恰好一次且计数正确", () => {
  const small = ringOf(["short"], CAP);
  assert.ok(!small.window().toString("utf8").includes("truncated"), "未超限无标记");
  const r = new StderrRing({ cap: 10 });
  for (let i = 0; i < 5; i++) r.append(Buffer.from(`0123456789`)); // 5×10 = 50 字节
  const text = r.window().toString("utf8");
  assert.equal((text.match(/truncated:/g) ?? []).length, 1, "标记恰好一行");
  assert.equal(r.droppedBytes(), 40);
  assert.equal(text, `<<<kaya-verify stderr truncated: 40 bytes dropped>>>\n` + "0123456789");
});

test("window(startOffset):保留区内切片与全流语义一致,区外取尽保留数据", () => {
  const parts = ["aaaa", "bbbb", "cccc", "dddd"];
  const full = parts.join(""); // 16 字节
  const r = ringOf(parts, 10); // dropped=6,保留 "bbbcccdddd"
  // 窗口起点在保留区内:等价于全流从该 offset 起的后缀(在保留范围内)。
  assert.equal(r.window(8).toString("utf8"), full.slice(8));
  // 窗口起点在已丢区:如实从保留起点开始(带标记),不伪造缺口内容。
  const fromLost = r.window(2).toString("utf8");
  assert.ok(fromLost.includes("truncated: 6 bytes dropped"));
  assert.ok(fromLost.endsWith(full.slice(6)));
});

test("[kaya-verify] event= 行截断后仍逐字保留;标记不冒充 event 行", () => {
  const lines = [
    "[kaya-verify] event=runtime_open_sequence",
    "x".repeat(30),
    "[kaya-verify] event=picker_opened",
    "y".repeat(30),
    "[kaya-verify] event=runtime_open_sequence",
  ];
  const r = new StderrRing({ cap: 90 });
  for (const l of lines) r.append(Buffer.from(l + "\n"));
  const text = r.window().toString("utf8");
  const eventLines = text.split("\n").filter((l) => /^\[kaya-verify\] event=[a-z_]+$/.test(l));
  // 最新的 event 行必须在;最旧的已超出 cap 被丢(可接受 —— 事件行属于
  // 场景窗口,Task 5 的窗口切片从场景 start 前的 offset 起,不会被
  // 构建期旧日志挤掉)。
  assert.ok(eventLines.includes("[kaya-verify] event=runtime_open_sequence"));
  // 截断标记不得以 [kaya-verify] 行形出现(parseVerifyEvents 只认
  // event= 行,标记行进 rejected 会污染计数)。
  for (const l of text.split("\n")) {
    assert.ok(!/^\[kaya-verify\] /.test(l) || /^[a-z_]+$/.test(l.split("event=")[1] ?? ""), `marker must not look like an event line: ${l}`);
  }
});

// —— Task 4 集成:WebDriver 端口交接 env 与注入面(scripts/dev-verify-desktop.mjs)——
test("webdriverEnv 只接受 1..65535,env 名钉死 TAURI_WEBDRIVER_PORT", async () => {
  const { WEBDRIVER_ENV_VAR, webdriverEnv } = await import("./dev-verify-desktop.mjs");
  assert.equal(WEBDRIVER_ENV_VAR, "TAURI_WEBDRIVER_PORT");
  assert.deepEqual(webdriverEnv(4445), { TAURI_WEBDRIVER_PORT: "4445" });
  for (const bad of [0, -1, 65536, 1.5, "4445", NaN, null]) {
    assert.throws(() => webdriverEnv(bad), /invalid webdriver port/, String(bad));
  }
});

test("注入面:验收 Vite 实例只注入无依赖 scope 模块,路径不含 secret 形态", async () => {
  const { injectedVerifyModules } = await import("./dev-verify-desktop.mjs");
  const mods = injectedVerifyModules();
  assert.deepEqual(mods, ["/tests/live/scenarios/verify-scope.mjs"]);
  for (const m of mods) assert.ok(!m.includes("token"), "注入模块路径不含 secret 形态");
});

test("启动段不再有「可降级的激活失败」死路径:proxy 只建一次、错误不吞", async () => {
  // 2026-11-14 #185:旧 try/catch 声称「激活失败不中止启动」,但 try 里
  // 只有 scope forwarder + trace proxy(启动期明确不做窗口激活),catch
  // 又把同一段逐字重跑一遍 —— 死路径 + 误导性 `verify_window_activation_
  // failed` 日志。清理后:proxy 只建立一次,失败直接上抛(fail-closed)。
  const source = await (await import("node:fs/promises")).readFile(
    new URL("./dev-verify-desktop.mjs", import.meta.url),
    "utf8",
  );
  assert.equal(
    source.match(/await startTraceProxy\(/g)?.length,
    1,
    "trace proxy 只允许建立一次(不得保留重试副本)",
  );
  assert.equal(
    source.match(/createScopeForwarder\(\{ runId: profile\.id \}\)/g)?.length,
    1,
    "scope forwarder 只允许建立一次",
  );
  assert.ok(
    !source.includes("verify_window_activation_failed: "),
    "启动段不得再用「激活失败」文案吞掉真实启动失败",
  );
});


test("closeHttpServer 在 close 前释放旧长轮询连接", async () => {
  const { createServer, get } = await import("node:http");
  const { closeHttpServer } = await import("./dev-verify-desktop.mjs");
  const server = createServer(() => {});
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const request = get({ host: "127.0.0.1", port: server.address().port, path: "/status" }, () => {});
  request.on("error", () => {});
  await new Promise((resolve) => setTimeout(resolve, 10));
  await closeHttpServer(server);
  request.destroy();
});


test("startup failure closes child, proxy, Vite and the real HTTP listener", async () => {
  const { createServer } = await import("node:http");
  const { cleanupFailedDesktopStart, closeHttpServer } = await import("./dev-verify-desktop.mjs");
  const server = createServer(() => {});
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const port = server.address().port;
  const calls = [];
  await cleanupFailedDesktopStart({
    stopChild: async () => { calls.push("child"); },
    closeProxy: async () => { calls.push("proxy"); },
    closeVite: async () => { calls.push("vite"); },
    closeHttp: () => closeHttpServer(server),
  });
  assert.deepEqual(calls, ["child", "proxy", "vite"]);
  await assert.rejects(fetch(`http://127.0.0.1:${port}/`, { signal: AbortSignal.timeout(500) }));
});

test("startup cleanup attempts every resource even when child stop fails", async () => {
  const { cleanupFailedDesktopStart } = await import("./dev-verify-desktop.mjs");
  const calls = [];
  await assert.rejects(cleanupFailedDesktopStart({
    stopChild: async () => { throw new Error("stop_failed"); },
    closeProxy: async () => { calls.push("proxy"); },
    closeVite: async () => { calls.push("vite"); },
    closeHttp: async () => { calls.push("http"); },
  }), /startup_cleanup_failed/);
  assert.deepEqual(calls, ["proxy", "vite", "http"]);
});


test("real Tauri startup error releases the Vite listener", { timeout: 30_000 }, async () => {
  const { mkdtempSync, mkdirSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join, resolve } = await import("node:path");
  const { runProfile, writeRuntimeManifest, readRuntimeManifest } = await import("./dev-profiles.mjs");
  const { startDesktopRun } = await import("./dev-verify-desktop.mjs");
  const home = mkdtempSync(join(tmpdir(), "kaya-startup-cleanup-"));
  try {
    const profile = runProfile(home, resolve("."));
    mkdirSync(profile.home, { recursive: true, mode: 0o700 });
    writeRuntimeManifest(profile, { ports: { vite: 0, fixture: 0, gateway: 0 } });
    profile.identifier = null;
    await assert.rejects(startDesktopRun(profile, {
      fixtureOrigin: "http://127.0.0.1:45678",
      fixtureApiKey: "synthetic",
      scenarioIds: new Set(["webdriver-smoke"]),
    }), /startup_failed/);
    const manifest = readRuntimeManifest(profile.env.KAYA_VERIFY_MANIFEST);
    await assert.rejects(fetch(`http://127.0.0.1:${manifest.ports.vite}/`, { signal: AbortSignal.timeout(500) }));
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});

// 2026-11-16 minor 台账:启动失败必须可诊断。端口交接窗口内本地端口被
// 别的进程抢走时,应用侧绑定失败的原始报错是 EADDRINUSE / "Address already
// in use";这种情况要落成固定 `startup_failed: port_conflict`,不再
// 混进笼统的 build_failed / app_exited。2026-11-21(台账 241):冲突来源
// 未知(WebDriver / 网关皆可能),不再强指 webdriver;其余错误码不动。
// 这里只喂 stderr 文本,不启动真实 app,也不引入任何重建 / 重试路径
// (fail-closed 语义不变)。
test("startup failure 分类:port_conflict / build_failed 各自固定码", async () => {
  const { desktopStartupFailure } = await import("./dev-verify-desktop.mjs");
  assert.equal(
    desktopStartupFailure("thread 'main' panicked\nError: Address already in use (os error 48)\n"),
    "startup_failed: port_conflict",
  );
  assert.equal(
    desktopStartupFailure("Error: listen EADDRINUSE: address already in use 127.0.0.1:53124"),
    "startup_failed: port_conflict",
  );
  assert.equal(
    desktopStartupFailure("   Compiling kaya v3.3.2\nerror[E0432]: unresolved import `foo`\n"),
    "startup_failed: webdriver build_failed",
  );
  assert.equal(
    desktopStartupFailure('error: could not compile `kaya` (bin "kaya") due to 1 previous error'),
    "startup_failed: webdriver build_failed",
  );
  // 两类同时出现时端口冲突优先:它更接近根因,`error:` 行可能只是冲突的次生输出。
  assert.equal(
    desktopStartupFailure("error: Address already in use"),
    "startup_failed: port_conflict",
  );
  // 认不出的失败不伪造分类,交回既有退出 / 超时收敛。
  assert.equal(desktopStartupFailure("thread 'main' panicked at 'no such device'"), null);
  assert.equal(desktopStartupFailure(""), null);
});

test("G2-4: closeAllVerifyServers 在 proxy.close() 抛错时仍关闭 vite 与 httpServer", async () => {
  const { closeAllVerifyServers } = await import("./dev-verify-desktop.mjs");
  const calls = [];
  await assert.rejects(closeAllVerifyServers({
    closeProxy: async () => { calls.push("proxy"); throw new Error("proxy_close_boom"); },
    closeVite: async () => { calls.push("vite"); },
    closeHttp: async () => { calls.push("http"); },
  }), /proxy_close_boom/);
  assert.deepEqual(calls, ["proxy", "vite", "http"]);

  const multiCalls = [];
  await assert.rejects(closeAllVerifyServers({
    closeProxy: async () => { multiCalls.push("proxy"); throw new Error("err1"); },
    closeVite: async () => { multiCalls.push("vite"); throw new Error("err2"); },
    closeHttp: async () => { multiCalls.push("http"); },
  }), /vite_close_failed/);
  assert.deepEqual(multiCalls, ["proxy", "vite", "http"]);
});

test("G2-R2-1: startDesktopRun 在 /status 轮询期响应 signal 中止并清理监听，正常启动后解绑监听", async () => {
  const { mkdtempSync, mkdirSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join, resolve } = await import("node:path");
  const { runProfile, writeRuntimeManifest, readRuntimeManifest } = await import("./dev-profiles.mjs");
  const { startDesktopRun } = await import("./dev-verify-desktop.mjs");

  const home = mkdtempSync(join(tmpdir(), "kaya-desktop-signal-"));
  const trackSignal = () => {
    const controller = new AbortController();
    let listeners = 0;
    const origAdd = controller.signal.addEventListener.bind(controller.signal);
    const origRem = controller.signal.removeEventListener.bind(controller.signal);
    controller.signal.addEventListener = (...args) => { listeners += 1; return origAdd(...args); };
    controller.signal.removeEventListener = (...args) => { listeners -= 1; return origRem(...args); };
    return { controller, listenerCount: () => listeners };
  };

  try {
    // 1) 已中止的 signal 启动前立即拒绝。
    const preAborted = new AbortController();
    preAborted.abort(new Error("verify_interrupted:SIGINT"));
    const p0 = runProfile(home, resolve("."));
    mkdirSync(p0.home, { recursive: true, mode: 0o700 });
    await assert.rejects(startDesktopRun(p0, { signal: preAborted.signal }), /verify_interrupted:SIGINT/);

    // 2) /status 轮询期间中止：立即中止子进程、清理 Vite 监听并解绑 signal 监听。
    const p1 = runProfile(home, resolve("."));
    mkdirSync(p1.home, { recursive: true, mode: 0o700 });
    writeRuntimeManifest(p1, { ports: { vite: 0, fixture: 0, gateway: 0 } });
    const s1 = trackSignal();
    let childSignal = null;
    const runPromise = startDesktopRun(p1, {
      signal: s1.controller.signal,
      waitForWebDriverImpl: () => new Promise(() => {}),
      runChildImpl: (_cmd, _args, { signal }) => {
        childSignal = signal;
        return new Promise((resolveRun) => {
          if (signal.aborted) resolveRun({ code: null, signal: "SIGTERM" });
          else signal.addEventListener("abort", () => resolveRun({ code: null, signal: "SIGTERM" }), { once: true });
        });
      },
    });
    for (let i = 0; i < 100 && !childSignal; i += 1) {
      await new Promise((r) => setTimeout(r, 10));
    }
    assert.ok(childSignal, "runChildImpl should have started");
    s1.controller.abort(new Error("verify_interrupted:SIGINT"));
    await assert.rejects(runPromise, /verify_interrupted:SIGINT/);
    assert.equal(childSignal.aborted, true);
    assert.equal(s1.listenerCount(), 0);
    const m1 = readRuntimeManifest(p1.env.KAYA_VERIFY_MANIFEST);
    await assert.rejects(fetch(`http://127.0.0.1:${m1.ports.vite}/`, { signal: AbortSignal.timeout(500) }));

    // 3) 正常启动返回后解绑 signal 监听；随后 abort 不会提前杀子进程。
    const p2 = runProfile(home, resolve("."));
    mkdirSync(p2.home, { recursive: true, mode: 0o700 });
    writeRuntimeManifest(p2, { ports: { vite: 0, fixture: 0, gateway: 0 } });
    const s2 = trackSignal();
    let child2Signal = null;
    const desktop = await startDesktopRun(p2, {
      signal: s2.controller.signal,
      waitForWebDriverImpl: async () => true,
      runChildImpl: (_cmd, _args, { signal }) => {
        child2Signal = signal;
        return new Promise((resolveRun) => {
          signal.addEventListener("abort", () => resolveRun({ code: 0, signal: null }), { once: true });
        });
      },
    });
    try {
      assert.equal(s2.listenerCount(), 0);
      s2.controller.abort(new Error("verify_interrupted:SIGTERM"));
      assert.equal(child2Signal.aborted, false);
    } finally {
      await desktop.run.stop().catch(() => {});
      await desktop.closeVite();
    }
    assert.equal(child2Signal.aborted, true);
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});

test("启动前移交失败时将子进程回收未知传给调用者，仍关闭 Vite listener", async () => {
  const { mkdtempSync, mkdirSync, rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join, resolve } = await import("node:path");
  const { runProfile, writeRuntimeManifest, readRuntimeManifest } = await import("./dev-profiles.mjs");
  const { startDesktopRun } = await import("./dev-verify-desktop.mjs");
  const home = mkdtempSync(join(tmpdir(), "kaya-startup-unconfirmed-"));
  try {
    const profile = runProfile(home, resolve("."));
    mkdirSync(profile.home, { recursive: true, mode: 0o700 });
    writeRuntimeManifest(profile, { ports: { vite: 0, fixture: 0, gateway: 0 } });
    await assert.rejects(startDesktopRun(profile, {
      runChildImpl: async () => { throw new Error("fixture_group_cleanup_unconfirmed"); },
      waitForWebDriverImpl: () => new Promise(() => {}),
    }), (error) => error.cleanup_failed === true);
    const { ports } = readRuntimeManifest(profile.env.KAYA_VERIFY_MANIFEST);
    await assert.rejects(fetch(`http://127.0.0.1:${ports.vite}/`, { signal: AbortSignal.timeout(500) }));
  } finally {
    rmSync(home, { recursive: true, force: true });
  }
});
