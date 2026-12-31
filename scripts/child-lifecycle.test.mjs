import test from "node:test";
import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { runChild } from "./child-lifecycle.mjs";

test("POSIX 超时升级到整组 SIGKILL，重复信号监听持续保留", async () => {
  const child = new EventEmitter();
  child.pid = 12345;
  const target = new EventEmitter();
  const calls = [];
  const running = runChild("fake", [], {
    platform: "darwin", groupRole: "owner", signalTarget: target, graceMs: 10,
    spawn: (_cmd, _args, opts) => { assert.equal(opts.detached, true); return child; },
    kill: (pid, signal) => { calls.push([pid, signal]); if (signal === "SIGKILL") queueMicrotask(() => child.emit("exit", 1)); },
  });
  target.emit("SIGTERM");
  assert.equal(target.listenerCount("SIGTERM"), 1);
  assert.equal(await running, 1);
  assert.deepEqual(calls.slice(0, 2), [[-12345, "SIGTERM"], [-12345, "SIGKILL"]]);
  assert.equal(target.listenerCount("SIGTERM"), 0);
});

test("Windows 原生 argv 不变，终止调用 taskkill 整树", async () => {
  const child = new EventEmitter(); child.pid = 123;
  const target = new EventEmitter();
  let killed = false;
  const args = ["a b", "&", "%PATH%"];
  const running = runChild("cargo.exe", args, {
    platform: "win32", groupRole:"owner", signalTarget: target,
    spawn: (_cmd, actual, opts) => { assert.deepEqual(actual, args); assert.equal(opts.shell, false); return child; },
    spawnTaskkill: (cmd, actual, opts) => {
      assert.equal(cmd, "taskkill.exe"); assert.deepEqual(actual, ["/PID", "123", "/T", "/F"]);
      assert.equal(opts.shell, false); killed = true; const killer = new EventEmitter(); queueMicrotask(() => { child.emit("exit", 1); killer.emit("exit", 0); }); return killer;
    },
  });
  target.emit("SIGINT");
  await running;
  assert.equal(killed, true);
});

test("Windows cmd 参数明确引用并拒绝展开字符", async () => {
  await assert.rejects(runChild("npm", ["%PATH%"], {platform: "win32"}), /不支持 shell 展开字符/);
  const child = new EventEmitter();
  const running = runChild("npm", ["run", "space name"], {platform: "win32", spawn: (cmd, args, opts) => {
    assert.equal(cmd, "npm.cmd"); assert.deepEqual(args, ['"run"', '"space name"']); assert.equal(opts.shell, true);
    queueMicrotask(() => child.emit("exit", 0)); return child;
  }});
  assert.equal(await running, 0);
});

test("失权 abort 清理 child 并返回失败", async () => {
  const controller = new AbortController();
  const child = new EventEmitter();
  child.kill = () => { queueMicrotask(() => child.emit("exit", 0)); };
  const running = runChild("fake", [], {spawn: () => child, signal: controller.signal});
  controller.abort(new Error("lost"));
  await assert.rejects(running, /lost/);
});

test("Windows child 先退出仍等待 taskkill 完成并拒绝晚到错误", async () => {
  const child = new EventEmitter(); child.pid = 123;
  const killer = new EventEmitter();
  const target = new EventEmitter();
  let settled = false, kills = 0;
  const running = runChild("fake.exe", [], {
    platform: "win32", groupRole:"owner", signalTarget: target, cleanupTimeoutMs: 100,
    spawn: () => child, spawnTaskkill: () => { kills++; return killer; },
  });
  const checked = assert.rejects(running, /late cleanup/).then(() => { settled = true; });
  target.emit("SIGTERM");
  child.emit("exit", 0);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(settled, false);
  target.emit("SIGINT");
  assert.equal(kills, 1, "重复信号复用在途清理");
  killer.emit("error", new Error("late cleanup"));
  await checked;
});

test("Windows taskkill 非零与超时均明确失败", async () => {
  for (const mode of ["nonzero", "timeout"]) {
    const child = new EventEmitter(); child.pid = 123;
    const target = new EventEmitter();
    const running = runChild("fake.exe", [], {
      platform: "win32", groupRole:"owner", signalTarget: target, cleanupTimeoutMs: 10,
      spawn: () => child, spawnTaskkill: () => {
        const killer = new EventEmitter();
        killer.kill = () => {};
        if (mode === "nonzero") queueMicrotask(() => killer.emit("exit", 1));
        return killer;
      },
    });
    const checked = assert.rejects(running, /taskkill/);
    target.emit("SIGTERM");
    await checked;
  }
});

test("正常 launcher 早退后仍清理自建后代", async () => {
  if (process.platform === "win32") return;
  const { mkdtemp, readFile, rm } = await import("node:fs/promises");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const dir = await mkdtemp(join(tmpdir(), "kaya-child-tree-"));
  const pidFile = join(dir, "pid");
  let pid;
  try {
    const code = await runChild(process.execPath, ["-e", `
      const {spawn} = require("node:child_process");
      const child = spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"], {stdio:"ignore"});
      require("node:fs").writeFileSync(process.argv[1], String(child.pid));
      child.unref();
    `, pidFile], { groupRole: "owner", cleanupTimeoutMs: 2000 });
    pid = Number(await readFile(pidFile, "utf8"));
    assert.equal(code, 0);
    let alive = true;
    for (let i = 0; i < 100; i++) {
      try { process.kill(pid, 0); }
      catch (error) { if (error.code === "ESRCH") { alive = false; break; } throw error; }
      await new Promise(resolve => setTimeout(resolve, 10));
    }
    assert.equal(alive, false, "runChild 成功后后代仍活着");
  } finally {
    if (pid) { try { process.kill(pid, "SIGKILL"); } catch {} }
    await rm(dir, {recursive:true, force:true});
  }
});

test("member 继承组且只报告直接目标，由 owner 最终清理", async () => {
  const child = new EventEmitter(); child.pid = 123;
  const calls = [];
  const running = runChild("fake", [], {
    platform:"darwin", parentEnv:{KAYA_TEST_PROCESS_GROUP:"1"},
    spawn: (_cmd, _args, opts) => { assert.equal(opts.detached, false); return child; },
    kill: (...args) => calls.push(args),
  });
  child.emit("exit", 0);
  assert.equal(await running, 0);
  assert.deepEqual(calls, []);
});

test("真实嵌套 member 的遗留后代由 owner 收尾", async () => {
  if (process.platform === "win32") return;
  const { mkdtemp, readFile, rm } = await import("node:fs/promises");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const dir = await mkdtemp(join(tmpdir(), "kaya-nested-tree-"));
  const pidFile = join(dir, "pid");
  let pid;
  try {
    const nestedProgram = `
      import {runChild} from ${JSON.stringify(new URL("./child-lifecycle.mjs", import.meta.url).href)};
      await runChild(process.execPath, ["-e", ${JSON.stringify('const {spawn}=require("node:child_process");const c=spawn(process.execPath,["-e","setInterval(()=>{},1000)"],{stdio:"ignore"});require("node:fs").writeFileSync(process.argv[1],String(c.pid));c.unref();')}, ${JSON.stringify(pidFile)}]);
    `;
    assert.equal(await runChild(process.execPath, ["--input-type=module", "-e", nestedProgram], {groupRole:"owner"}), 0);
    pid = Number(await readFile(pidFile, "utf8"));
    assert.throws(() => process.kill(pid, 0), {code:"ESRCH"});
  } finally {
    if (pid) { try { process.kill(pid, "SIGKILL"); } catch {} }
    await rm(dir, {recursive:true, force:true});
  }
});

test("beforeStart 失败时 payload 不会执行", async () => {
  const { mkdtemp, access, rm } = await import("node:fs/promises");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const dir = await mkdtemp(join(tmpdir(), "kaya-before-start-"));
  const sentinel = join(dir, "started");
  try {
    await assert.rejects(runChild(process.execPath, ["-e", 'require("node:fs").writeFileSync(process.argv[1],"bad")', sentinel], {
      groupRole:"owner", beforeStart: () => { throw new Error("registration failed"); },
    }), /registration failed/);
    await assert.rejects(access(sentinel), {code:"ENOENT"});
  } finally { await rm(dir, {recursive:true, force:true}); }
});

test("taskkill 成功但 supervisor 未退出仍失败", async () => {
  const child = new EventEmitter(); child.pid = 123; child.rootExited = false;
  let abandoned = false;
  child.abandon = () => { abandoned = true; };
  const running = runChild("fake", [], {
    platform:"win32", groupRole:"owner", cleanupTimeoutMs:10,
    spawn: () => child,
    spawnTaskkill: () => {
      const killer = new EventEmitter();
      queueMicrotask(() => killer.emit("exit", 0));
      return killer;
    },
  });
  child.emit("exit",0);
  await assert.rejects(running,/supervisor 退出超时/);
  assert.equal(abandoned,true);
});

test("真实 nested member 中止后 owner 清理整组", async () => {
  if (process.platform === "win32") return;
  const {mkdtemp,readFile,rm} = await import("node:fs/promises");
  const {tmpdir} = await import("node:os");
  const {join} = await import("node:path");
  const dir = await mkdtemp(join(tmpdir(),"kaya-abort-tree-"));
  const ready = join(dir,"pid");
  const signals = new EventEmitter();
  let pid;
  const payload = 'require("node:fs").writeFileSync(process.argv[1],String(process.pid));setInterval(()=>{},1000)';
  const program = `
    import {runChild} from ${JSON.stringify(new URL("./child-lifecycle.mjs",import.meta.url).href)};
    await runChild(process.execPath,["-e",${JSON.stringify(payload)},${JSON.stringify(ready)}]);
  `;
  const running = runChild(process.execPath,["--input-type=module","-e",program],{groupRole:"owner",signalTarget:signals});
  try {
    for(let i=0;i<500;i++) {
      try {pid=Number(await readFile(ready,"utf8"));break;}
      catch(error) {if(error.code!=="ENOENT")throw error;}
      await new Promise(resolve=>setTimeout(resolve,10));
    }
    assert.ok(pid);
    signals.emit("SIGTERM");
    await running;
    assert.throws(()=>process.kill(pid,0),{code:"ESRCH"});
  } finally {
    signals.emit("SIGTERM");
    await running.catch(()=>{});
    if(pid){try{process.kill(pid,"SIGKILL");}catch{}}
    await rm(dir,{recursive:true,force:true});
  }
});

test("ready 移交期间取消不启动迟到 payload", async () => {
  const {mkdtemp,access,rm} = await import("node:fs/promises");
  const {tmpdir} = await import("node:os");
  const {join} = await import("node:path");
  const dir = await mkdtemp(join(tmpdir(),"kaya-cancel-start-"));
  const sentinel = join(dir,"started");
  const signals = new EventEmitter();
  let ready, release;
  const reached = new Promise(resolve=>{ready=resolve;});
  const gate = new Promise(resolve=>{release=resolve;});
  const running = runChild(process.execPath,["-e",'require("node:fs").writeFileSync(process.argv[1],"bad")',sentinel],{
    groupRole:"owner", signalTarget:signals, graceMs:10,
    beforeStart:async()=>{ready();await gate;},
  });
  try {
    await reached;
    signals.emit("SIGTERM");
    release();
    await running;
    await assert.rejects(access(sentinel),{code:"ENOENT"});
  } finally {release();await running.catch(()=>{});await rm(dir,{recursive:true,force:true});}
});

test("取消等待已开始的 beforeStart 完成并收敛 listener", { skip: process.platform === "win32" }, async () => {
  let started, release, cleaned;
  const reached = new Promise(resolve => { started = resolve; });
  const gate = new Promise(resolve => { release = resolve; });
  const cleanupReached = new Promise(resolve => { cleaned = resolve; });
  const signals = new EventEmitter();
  let kills = 0, settled = false, handoffDone = false;
  const running = runChild(process.execPath, ["-e", 'throw Error("must not start")'], {
    groupRole:"owner", signalTarget:signals, graceMs:10,
    beforeStart:async () => { started(); await gate; handoffDone = true; },
    kill:(pid, signal) => {
      try { process.kill(pid, signal); } catch(error) { if(error.code !== "ESRCH") throw error; }
      if(signal === "SIGKILL" && ++kills === 2) cleaned();
    },
  });
  const observed = running.finally(() => { settled = true; });
  try {
    await reached;
    signals.emit("SIGTERM");
    await cleanupReached;
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(settled, false, "beforeStart 未完成不能返回");
    release();
    await observed;
    assert.equal(handoffDone,true);
    assert.equal(signals.listenerCount("SIGINT"),0);
    assert.equal(signals.listenerCount("SIGTERM"),0);
  } finally {release();await observed.catch(()=>{});}
});
