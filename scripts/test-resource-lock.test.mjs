import assert from "node:assert/strict";
import { EventEmitter, once } from "node:events";
import { mkdir, mkdtemp, readFile, rename, utimes, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import test from "node:test";
import { withTestResource, createTestResourceRunner } from "./test-resource-lock.mjs";
import * as resourceRunner from "./with-test-resource.mjs";

const { runWithTestResource } = resourceRunner;

async function lockRoot() {
  return mkdtemp(join(tmpdir(), "kaya-test-resource-lock-"));
}

// 获取锁的等待预算：只是「拿不到锁就放弃」的上限，正常路径不会消耗它。
// 语义断言（entered / maxActive / 返回值）必须由语义决定成败，因此默认给足
// 预算，避免机器稍慢时先以「等待超时」结束，断言根本没机会执行。
const ACQUIRE_WAIT_TIMEOUT_MS = 5000;

// 期望「拿不到锁」的用例显式用这个短预算：那里的超时本身就是断言
// （同名互斥 / 活 owner 不被回收 / 新建目录不被提前回收），不是被抢跑的副作用。
const EXPECTED_TIMEOUT_WAIT_MS = 60;

// 交错回归里旧获得者必须一直被挡在新 owner 之外，直到自己的预算耗尽。
const LOCKED_OUT_WAIT_TIMEOUT_MS = 1000;

// 多回收者竞争：4 个 contender 排队进入临界区，预算要覆盖排队与放大窗口。
const MULTI_RECLAIMER_WAIT_TIMEOUT_MS = 5000;

function options(root, overrides = {}) {
  return {
    root,
    env: {},
    waitTimeoutMs: ACQUIRE_WAIT_TIMEOUT_MS,
    pollMs: 5,
    heartbeatMs: 10,
    staleMs: 50,
    ...overrides,
  };
}

test("同名锁互斥，释放后可再次获取", async () => {
  const root = await lockRoot();
  let entered = false;
  await withTestResource("frontend-full", async () => {
    entered = true;
    await assert.rejects(
      withTestResource("frontend-full", async () => {}, options(root, {
        waitTimeoutMs: EXPECTED_TIMEOUT_WAIT_MS,
      })),
      /等待.*超时/,
    );
  }, options(root));
  assert.equal(entered, true);
  assert.equal(await withTestResource("frontend-full", async () => 42, options(root)), 42);
});

test("异常退出函数也会清理自有锁", async () => {
  const root = await lockRoot();
  await assert.rejects(
    withTestResource("frontend-full", async () => {
      throw new Error("boom");
    }, options(root)),
    /boom/,
  );
  assert.equal(await withTestResource("frontend-full", async () => "released", options(root)), "released");
});

test("死进程的陈旧锁会被回收", async () => {
  const root = await lockRoot();
  const lockPath = join(root, "frontend-full.lock");
  await mkdir(lockPath, { recursive: true });
  await writeFile(join(lockPath, "owner.json"), JSON.stringify({
    pid: 4194303,
    nonce: "stale",
    updatedAt: 1,
  }));
  assert.equal(await withTestResource("frontend-full", async () => "reclaimed", options(root)), "reclaimed");
});

test("持锁期间其它获取者不能进入", async () => {
  const root = await lockRoot();
  await withTestResource("frontend-full", async () => {
    await assert.rejects(
      withTestResource("frontend-full", async () => {}, options(root, {
        waitTimeoutMs: EXPECTED_TIMEOUT_WAIT_MS,
      })),
      /等待.*超时/,
    );
  }, options(root));
});

test("活进程即使 heartbeat 超时也不会被回收", async () => {
  const root = await lockRoot();
  // 首次安装时就构造旧时间戳，不截断活 owner，避免 heartbeat 读到半份 JSON。
  const runner = createTestResourceRunner({writeFile: (path, raw, opts) => {
    return writeFile(path, JSON.stringify({...JSON.parse(raw), updatedAt: 1}), opts);
  }});
  await runner("frontend-full", async () => {
    await assert.rejects(
      withTestResource("frontend-full", async () => {}, options(root, {
        waitTimeoutMs: EXPECTED_TIMEOUT_WAIT_MS,
      })),
      /等待.*超时/,
    );
  }, options(root, { heartbeatMs: 1_000 }));
});

test("陈旧的空锁目录会被回收", async () => {
  const root = await lockRoot();
  const lockPath = join(root, "frontend-full.lock");
  await mkdir(lockPath, { recursive: true });
  const old = new Date(Date.now() - 10_000);
  await utimes(lockPath, old, old);
  assert.equal(
    await withTestResource("frontend-full", async () => "reclaimed", options(root)),
    "reclaimed",
  );
});

test("新建但尚未写 owner 的锁目录不会被提前回收", async () => {
  const root = await lockRoot();
  await mkdir(join(root, "frontend-full.lock"), { recursive: true });
  await assert.rejects(
    withTestResource("frontend-full", async () => {}, options(root, {
      staleMs: 500,
      waitTimeoutMs: EXPECTED_TIMEOUT_WAIT_MS,
    })),
    /等待.*超时/,
  );
});

test("首次 owner 写入失败会清理锁，不阻塞后续获取", async () => {
  const root = await lockRoot();
  await assert.rejects(
    createTestResourceRunner({ writeFile: async () => { throw new Error("ENOSPC"); } })("frontend-full", async () => {}, options(root)),
    /ENOSPC/,
  );
  assert.equal(
    await withTestResource("frontend-full", async () => "released", options(root)),
    "released",
  );
});

test("多个回收者竞争时仍只有一个持有者进入临界区", async () => {
  const root = await lockRoot();
  const staleOwner = `${JSON.stringify({
    pid: 4194303,
    nonce: "stale",
    updatedAt: 1,
  })}${" ".repeat(8 * 1024 * 1024)}`;
  for (let attempt = 0; attempt < 3; attempt += 1) {
    const name = `resource-${attempt}`;
    const lockPath = join(root, `${name}.lock`);
    await mkdir(lockPath, { recursive: true });
    await writeFile(join(lockPath, "owner.json"), staleOwner);
    let active = 0;
    let maxActive = 0;
    let entered = 0;
    await Promise.all(Array.from({ length: 4 }, () => withTestResource(name, async () => {
      entered += 1;
      active += 1;
      maxActive = Math.max(maxActive, active);
      await delay(20);
      active -= 1;
    }, options(root, { waitTimeoutMs: MULTI_RECLAIMER_WAIT_TIMEOUT_MS }))));
    assert.equal(entered, 4);
    assert.equal(maxActive, 1);
  }
});

test("初始 owner 写入与回收交错时旧获得者不得覆盖新 owner", async () => {
  const root = await lockRoot();
  const name = "frontend-full";
  const lockPath = join(root, `${name}.lock`);
  await mkdir(lockPath, { recursive: true });
  await writeFile(join(lockPath, "owner.json"), JSON.stringify({
    pid: 4194303,
    nonce: "stale",
    updatedAt: 1,
  }));
  let continueFirstWrite;
  const firstWriteBlocked = new Promise((resolve) => { continueFirstWrite = resolve; });
  let markFirstWriteStarted;
  const firstWriteStarted = new Promise((resolve) => { markFirstWriteStarted = resolve; });
  let markSecondEntered;
  const secondEntered = new Promise((resolve) => { markSecondEntered = resolve; });
  let releaseSecond;
  const secondCanExit = new Promise((resolve) => { releaseSecond = resolve; });
  let markFirstEntered;
  const firstEntered = new Promise((resolve) => { markFirstEntered = resolve; });
  let active = 0;
  let maxActive = 0;
  const first = createTestResourceRunner({ writeFile: async (...args) => {
      markFirstWriteStarted();
      await firstWriteBlocked;
      return writeFile(...args);
    } })(name, async () => {
    markFirstEntered();
    active += 1;
    maxActive = Math.max(maxActive, active);
    await delay(20);
    active -= 1;
  }, options(root, {
    waitTimeoutMs: LOCKED_OUT_WAIT_TIMEOUT_MS,
  }));
  await firstWriteStarted;
  const old = new Date(Date.now() - 10_000);
  await utimes(lockPath, old, old);
  const second = withTestResource(name, async () => {
    active += 1;
    maxActive = Math.max(maxActive, active);
    markSecondEntered();
    await secondCanExit;
    active -= 1;
  }, options(root, { waitTimeoutMs: ACQUIRE_WAIT_TIMEOUT_MS }));
  await secondEntered;
  // 放开旧获得者的 owner 写入：它必须一直拿不到锁 —— 新 owner 仍在持有。
  // 判定不靠固定墙钟快照，而是靠两个确定信号：「旧获得者进入了临界区」
  // （回归）与「旧获得者的等待预算耗尽仍未拿到锁」（正确实现）。
  continueFirstWrite();
  const outcome = await Promise.race([
    firstEntered.then(() => "entered"),
    first.then(() => "resolved", () => "rejected"),
  ]);
  releaseSecond();
  await second;
  assert.equal(maxActive, 1);
  assert.equal(outcome, "rejected", "旧获得者在新 owner 持有期间抢到了锁");
  // 交错之后锁仍可正常获取：没有留下打不开的锁状态。
  assert.equal(await withTestResource(name, async () => "acquired", options(root)), "acquired");
});

test("回收陈旧锁时不得删除锁目录内的既有文件（不跨代删除）", async () => {
  const root = await lockRoot();
  const name = "frontend-full";
  const lockPath = join(root, `${name}.lock`);
  const sentinelPath = join(lockPath, "sentinel.txt");
  await mkdir(lockPath, { recursive: true });
  await writeFile(join(lockPath, "owner.json"), JSON.stringify({
    pid: 4194303,
    nonce: "stale",
    updatedAt: 1,
  }));
  await writeFile(sentinelPath, "keep");
  await withTestResource(name, async () => {
    // 接管只应替换 owner 文件，锁目录本身要被复用：目录里不归回收者所有的
    // 内容不得被跨代删除（递归 rm 会把新主人的 owner 一起删掉）。
    assert.equal(await readFile(sentinelPath, "utf8"), "keep");
  }, options(root));
});

test("释放时不得删除别人的 owner 文件", async () => {
  const root = await lockRoot();
  const name = "frontend-full";
  const lockPath = join(root, `${name}.lock`);
  const ownerPath = join(lockPath, "owner.json");
  await assert.rejects(withTestResource(name, async () => {
    // 模拟「我们已经被接管」：锁目录里出现了别人的 owner。
    await writeFile(ownerPath, JSON.stringify({
      pid: process.pid,
      nonce: "someone-else",
      updatedAt: Date.now(),
    }));
  }, options(root)), /测试资源所有权已丢失/);
  const owner = JSON.parse(await readFile(ownerPath, "utf8"));
  assert.equal(owner.nonce, "someone-else");
});

test("heartbeat 更新期间读者始终看到完整 owner JSON", async () => {
  const root = await lockRoot();
  await withTestResource("frontend-full", async () => {
    const ownerPath = join(root, "frontend-full.lock", "owner.json");
    await Promise.all(Array.from({ length: 4 }, async () => {
      for (let index = 0; index < 250; index += 1) {
        const owner = JSON.parse(await readFile(ownerPath, "utf8"));
        assert.equal(owner.pid, process.pid);
        assert.equal(typeof owner.nonce, "string");
        assert.equal(typeof owner.updatedAt, "number");
      }
    }));
  }, options(root, { heartbeatMs: 1 }));
});

test("CI 直接执行且不创建锁目录", async () => {
  const root = await lockRoot();
  const result = await withTestResource("frontend-full", async () => "ci", options(root, {
    env: { CI: "1" },
  }));
  assert.equal(result, "ci");
  await assert.rejects(readFile(join(root, "frontend-full.lock", "owner.json")), /ENOENT/);
});

test("命令包装传播退出码并清理锁", async () => {
  const root = await lockRoot();
  const code = await runWithTestResource(
    ["frontend-full", "--", process.execPath, "-e", "process.exitCode = 7"],
    options(root),
  );
  assert.equal(code, 7);
  assert.equal(await withTestResource("frontend-full", async () => "released", options(root)), "released");
});

test("Windows 使用 npm.cmd 与 shell，其它平台保持原命令", () => {
  assert.deepEqual(resourceRunner.resolveSpawnCommand("npm", "win32"), {
    command: "npm.cmd",
    shell: true,
  });
  assert.deepEqual(resourceRunner.resolveSpawnCommand("npm", "darwin"), {
    command: "npm",
    shell: false,
  });
});

test("命令包装转发真实信号名并在退出后移除监听", async () => {
  const root = await lockRoot();
  const child = new EventEmitter();
  const signals = new EventEmitter();
  const forwarded = [];
  child.kill = (signal) => {
    forwarded.push(signal);
    return true;
  };
  let markSpawned;
  const spawned = new Promise((resolve) => { markSpawned = resolve; });
  const running = runWithTestResource(
    ["frontend-full", "--", process.execPath, "-e", "process.exit(0)"],
    options(root, {
      spawn: () => {
        markSpawned();
        return child;
      },
      signalTarget: signals,
    }),
  );
  // 就绪由「子进程已 spawn」这个事实决定：信号监听器在 spawn 之后同步注册，
  // 不需要用固定墙钟等待去赌它已经就位。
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
});

test("有死 holder 证明时损坏与形状非法 owner 可回收", async () => {
  for (const raw of ["{broken", "", "null", "{}"]) {
    const root = await lockRoot();
    const path = join(root, "frontend-full.lock");
    await mkdir(path);
    await writeFile(join(path, "owner.json"), raw);
    await writeFile(join(path, "holder.json"), JSON.stringify({pid: 4194303, nonce: "dead", updatedAt: 1}));
    const old = new Date(1);
    await utimes(path, old, old);
    await utimes(join(path, "owner.json"), old, old);
    assert.equal(await withTestResource("frontend-full", async () => 42, options(root)), 42);
  }
});

test("非目录锁路径提供固定恢复提示且保留内容", async () => {
  const root = await lockRoot();
  const path = join(root, "frontend-full.lock");
  await writeFile(path, "keep");
  await assert.rejects(withTestResource("frontend-full", () => {}, options(root)), /请手工移走同名文件/);
  assert.equal(await readFile(path, "utf8"), "keep");
});

test("失权中止临界区并拒绝成功结果", async () => {
  const root = await lockRoot();
  await assert.rejects(withTestResource("frontend-full", async (lease) => {
    await writeFile(join(root, "frontend-full.lock", "owner.json"), JSON.stringify({pid: process.pid, nonce: "new", updatedAt: Date.now()}));
    if (!lease.signal.aborted) {
      await assert.rejects(delay(5000, undefined, {signal: lease.signal}), {name: "AbortError"});
    }
    assert.equal(lease.signal.aborted, true);
    return 0;
  }, options(root)), /测试资源所有权已丢失/);
});

test("Windows 原生程序不经过 cmd 重解析", () => {
  assert.equal(resourceRunner.resolveSpawnCommand("cargo.exe", "win32").shell, false);
});

test("活 holder 旁证阻止损坏 owner 重入", async () => {
  const root = await lockRoot();
  const path = join(root, "frontend-full.lock");
  await mkdir(path);
  await writeFile(join(path, "owner.json"), "{bad");
  await writeFile(join(path, "holder.json"), JSON.stringify({pid: process.pid, nonce: "active", updatedAt: 1}));
  await utimes(path, new Date(1), new Date(1));
  let entered = false;
  await assert.rejects(withTestResource("frontend-full", () => { entered = true; }, options(root, {waitTimeoutMs: 60})), /等待.*超时/);
  assert.equal(entered, false);
});

test("legacy 损坏 owner 无旁证必须人工确认恢复", async () => {
  const root = await lockRoot();
  const path = join(root, "frontend-full.lock");
  await mkdir(path);
  await writeFile(join(path, "owner.json"), "{bad");
  await utimes(path, new Date(1), new Date(1));
  await assert.rejects(withTestResource("frontend-full", () => {}, options(root)), /请确认相关进程已退出后手工移走/);
  assert.equal(await readFile(join(path, "owner.json"), "utf8"), "{bad");
});

test("不支持硬链接提供固定提示", async () => {
  const root = await lockRoot();
  await assert.rejects(createTestResourceRunner({link: async () => { throw Object.assign(new Error("internal"), {code: "EPERM"}); }})("frontend-full", () => {}, options(root)), /支持硬链接的本地文件系统/);
});

test("有界回收陈旧 temp，保留近期安装 temp 与未知用户文件", async () => {
  const root = await lockRoot();
  const path = join(root, "frontend-full.lock");
  await mkdir(path);
  const oldTemp = join(path, "owner.json.aaaaaaaa-bbbb.cccccccc-dddd.tmp");
  const recentTemp = join(path, "owner.json.eeeeeeee-ffff.11111111-2222.tmp");
  await writeFile(oldTemp, "old");
  await writeFile(recentTemp, "installing");
  await writeFile(join(path, "notes.txt"), "keep");
  await utimes(oldTemp, new Date(1), new Date(1));
  await utimes(path, new Date(1), new Date(1));
  await withTestResource("frontend-full", () => {}, options(root));
  await assert.rejects(readFile(oldTemp), /ENOENT/);
  assert.equal(await readFile(recentTemp, "utf8"), "installing");
  assert.equal(await readFile(join(path, "notes.txt"), "utf8"), "keep");
});

test("holder 自身坏时失败并保留未知证据", async () => {
  const root = await lockRoot();
  const path = join(root, "frontend-full.lock");
  await mkdir(path);
  await writeFile(join(path, "holder.json"), "{bad");
  await utimes(path, new Date(1), new Date(1));
  await assert.rejects(withTestResource("frontend-full", () => {}, options(root)), /holder 损坏/);
  assert.equal(await readFile(join(path, "holder.json"), "utf8"), "{bad");
});

test("死持有者与崩溃 transition 并发恢复仍保持互斥", async () => {
  const root = await lockRoot();
  const path = join(root, "frontend-full.lock");
  await mkdir(path);
  const dead = JSON.stringify({pid: 4194303, nonce: "dead", updatedAt: 1});
  await writeFile(join(path, "owner.json"), dead);
  await writeFile(join(path, "holder.json"), dead);
  // 旧实现门残留，以及新协议在 choosing/ticket 两阶段退出的残留。
  await mkdir(join(path, "holder-transition"));
  await writeFile(join(path, "transition-4194303-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.choosing"), "");
  await writeFile(join(path, "transition-4194303-ffffffff-bbbb-cccc-dddd-eeeeeeeeeeee.ticket"), "1");
  let active = 0, maxActive = 0, entered = 0;
  await Promise.all(Array.from({length: 4}, () => withTestResource("frontend-full", async () => {
    entered++;
    active++; maxActive = Math.max(active, maxActive);
    await delay(10);
    active--;
  }, options(root, {waitTimeoutMs: MULTI_RECLAIMER_WAIT_TIMEOUT_MS}))));
  assert.equal(maxActive, 1);
  assert.equal(entered, 4);
});

test("活 transition choosing 身份阻止其它 contender 抢入", async () => {
  const root = await lockRoot();
  const path = join(root, "frontend-full.lock");
  await mkdir(path);
  await writeFile(join(path, `transition-${process.pid}-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.choosing`), "");
  await utimes(path, new Date(1), new Date(1));
  await assert.rejects(withTestResource("frontend-full", () => { throw new Error("entered"); }, options(root, {waitTimeoutMs: 60})), /等待.*超时/);
});

test("清理失败保留活 supervisor holder，禁止二次移交", async () => {
  const {spawn} = await import("node:child_process");
  const child = spawn(process.execPath, ["-e", "setInterval(()=>{},1000)"], {stdio:"ignore"});
  const exited = new Promise(resolve => child.once("exit", resolve));
  const root = await lockRoot();
  try {
    await assert.rejects(withTestResource("frontend-full", async lease => {
      await lease.retainUntil(child.pid);
      await assert.rejects(lease.retainUntil(child.pid), /第二次子树移交/);
      throw new Error("cleanup failed");
    }, options(root)), /cleanup failed/);
    const holder = JSON.parse(await readFile(join(root, "frontend-full.lock", "holder.json")));
    assert.equal(holder.pid, child.pid);
    await assert.rejects(withTestResource("frontend-full", () => {}, options(root, {waitTimeoutMs:60})), /等待.*超时/);
  } finally { child.kill("SIGKILL"); await exited; }
  assert.equal(await withTestResource("frontend-full", () => 42, options(root)), 42);
});

test("仅 resource 上下文拒绝重入，普通 dev group 可启动独立资源 owner", async () => {
  const root = await lockRoot();
  await assert.rejects(runWithTestResource(["frontend-full", "--", "fake"], options(root, {
    parentEnv:{KAYA_TEST_PROCESS_GROUP:"123", KAYA_TEST_RESOURCE_OWNER:"123"},
  })), /不支持.*重入/);
  const child = new EventEmitter();
  const result = runWithTestResource(["frontend-full", "--", "fake"], options(root, {
    parentEnv:{KAYA_TEST_PROCESS_GROUP:"123"},
    spawn: (_cmd, _args, opts) => {
      assert.equal(opts.detached, process.platform !== "win32");
      queueMicrotask(() => child.emit("exit", 0)); return child;
    },
  }));
  assert.equal(await result, 0);
});

test("controller 崩溃时 supervisor 自行清树且死旁证可恢复", async () => {
  if (process.platform === "win32") return;
  const {spawn} = await import("node:child_process");
  const {rm} = await import("node:fs/promises");
  const root = await lockRoot();
  const ready = join(root, "ready.json");
  const payload = 'require("node:fs").writeFileSync(process.argv[1], JSON.stringify({pid:process.pid,supervisor:Number(process.env.KAYA_TEST_PROCESS_GROUP)}));setInterval(()=>{},1000)';
  const controller = spawn(process.execPath, ["--input-type=module", "-e", `
    import {runWithTestResource} from ${JSON.stringify(new URL("./with-test-resource.mjs", import.meta.url).href)};
    await runWithTestResource(["frontend-full","--",process.execPath,"-e",${JSON.stringify(payload)},${JSON.stringify(ready)}], {root:${JSON.stringify(root)},env:{}});
  `], {stdio:"ignore"});
  const exited = new Promise(resolve => controller.once("exit", resolve));
  let info;
  try {
    for (let i=0; i<500; i++) {
      try { info=JSON.parse(await readFile(ready,"utf8")); break; }
      catch(error) { if(error.code !== "ENOENT") throw error; }
      await delay(10);
    }
    assert.ok(info, "payload 未启动");
    const holder = JSON.parse(await readFile(join(root,"frontend-full.lock","holder.json"),"utf8"));
    assert.equal(holder.pid, info.supervisor, "payload 启动前已完成移交");
    controller.kill("SIGKILL"); await exited;
    let alive = true;
    for(let i=0; i<500; i++) {
      try { process.kill(info.pid,0); } catch(error) { if(error.code === "ESRCH") {alive=false; break;} throw error; }
      await delay(10);
    }
    assert.equal(alive,false);
    assert.equal(await withTestResource("frontend-full",()=>42, options(root,{staleMs:1})),42);
  } finally {
    controller.kill("SIGKILL"); await exited;
    if(info) { try { process.kill(-info.supervisor,"SIGKILL"); } catch {} }
    await rm(root,{recursive:true,force:true});
  }
});

test("holder 被替换也触发失权", async () => {
  const root = await lockRoot();
  await assert.rejects(withTestResource("frontend-full", async lease => {
    await writeFile(join(root,"frontend-full.lock","holder.json"),JSON.stringify({pid:process.pid,nonce:"foreign",updatedAt:Date.now()}));
    if (!lease.signal.aborted) {
      await assert.rejects(delay(5000, undefined, {signal: lease.signal}), {name: "AbortError"});
    }
    assert.equal(lease.signal.aborted,true);
  },options(root)),/测试资源所有权已丢失/);
});

test("heartbeat 的合法旧 holder 快照跨过子树移交也不误报失权", async () => {
  const {spawn} = await import("node:child_process");
  const child = spawn(process.execPath, ["-e", "setInterval(()=>{},1000)"], {stdio:"ignore"});
  const exited = once(child, "exit");
  const root = await lockRoot();
  const holderPath = join(root, "frontend-full.lock", "holder.json");
  let reached, release;
  const readStarted = new Promise(resolve => { reached = resolve; });
  const resumeRead = new Promise(resolve => { release = resolve; });
  let pauseNextHolderRead = false;
  const runner = createTestResourceRunner({readFile: async (...args) => {
    const raw = await readFile(...args);
    if (args[0] === holderPath && pauseNextHolderRead) {
      pauseNextHolderRead = false;
      reached(JSON.parse(raw));
      await resumeRead;
    }
    return raw;
  }});
  try {
    await runner("frontend-full", async lease => {
      // 初始核验已结束,下一次 holder 读取只能来自 heartbeat。
      pauseNextHolderRead = true;
      const snapshot = await readStarted;
      assert.equal(snapshot.pid, process.pid);
      await lease.retainUntil(child.pid);
      assert.equal(JSON.parse(await readFile(holderPath, "utf8")).pid, child.pid);
      release();
      // 等待旧读取的微任务链落定,不靠固定毫秒数推测交错。
      await new Promise(resolve => setImmediate(resolve));
      assert.equal(lease.lostOwnership, false, "本代移交前的合法读取不能误判为失权");
    }, options(root, {heartbeatMs: 1}));
    assert.equal(JSON.parse(await readFile(holderPath, "utf8")).pid, child.pid);
  } finally {
    release();
    child.kill("SIGKILL");
    await exited;
  }
  assert.equal(await withTestResource("frontend-full", () => 42, options(root)), 42);
});

test("子树移交完成后的旧 PID 或异代 nonce 仍触发失权", async () => {
  const {spawn} = await import("node:child_process");
  const child = spawn(process.execPath, ["-e", "setInterval(()=>{},1000)"], {stdio:"ignore"});
  const exited = once(child, "exit");
  try {
    for (const replacement of ["old-pid", "foreign-nonce"]) {
      const root = await lockRoot();
      const holderPath = join(root, "frontend-full.lock", "holder.json");
      let raw;
      await assert.rejects(withTestResource("frontend-full", async lease => {
        await lease.retainUntil(child.pid);
        const holder = JSON.parse(await readFile(holderPath, "utf8"));
        if (replacement === "old-pid") holder.pid = process.pid;
        else holder.nonce = "foreign";
        raw = JSON.stringify(holder);
        const replacementPath = join(root, "holder-replacement.json");
        await writeFile(replacementPath, raw);
        await rename(replacementPath, holderPath);
      }, options(root)), /测试资源所有权已丢失/);
      assert.equal(await readFile(holderPath, "utf8"), raw, "失权时保留未知 holder 证据");
    }
  } finally {
    child.kill("SIGKILL");
    await exited;
  }
});

test("锁本身等待未被调用方 await 的移交写盘", async () => {
  const {spawn} = await import("node:child_process");
  const child = spawn(process.execPath,["-e","setInterval(()=>{},1000)"],{stdio:"ignore"});
  const exited = new Promise(resolve=>child.once("exit",resolve));
  const root = await lockRoot();
  let reached,release,handoff;
  const started = new Promise(resolve=>{reached=resolve;});
  const gate = new Promise(resolve=>{release=resolve;});
  const runner = createTestResourceRunner({writeFile:async (...args)=>{
    if(JSON.parse(args[1]).pid === child.pid) {reached();await gate;}
    return writeFile(...args);
  }});
  let settled = false;
  const running = runner("frontend-full", lease=>{
    handoff=lease.retainUntil(child.pid); handoff.catch(()=>{});
    return 42;
  },options(root)).finally(()=>{settled=true;});
  try {
    assert.equal(await Promise.race([started.then(()=>"blocked"),running.then(()=>"finished")]),"blocked");
    await new Promise(resolve=>setImmediate(resolve));
    assert.equal(settled,false);
    release();
    assert.equal(await running,42);
    await handoff;
  } finally {
    release();await running.catch(()=>{});await handoff?.catch(()=>{});
    child.kill("SIGKILL");await exited;
  }
  assert.equal(await withTestResource("frontend-full",()=>43,options(root)),43);
});

test("真实 resource 胶水取消写盘后才允许下一代进入", { skip: process.platform === "win32" }, async () => {
  const {execFile} = await import("node:child_process");
  const {promisify} = await import("node:util");
  const {stdout} = await promisify(execFile)(process.execPath,["--input-type=module","-e",`
    import assert from "node:assert/strict";
    import fs from "node:fs";
    import {syncBuiltinESMExports} from "node:module";
    import {EventEmitter} from "node:events";
    import {tmpdir} from "node:os";
    import {join} from "node:path";
    const original=fs.promises.writeFile;
    const root=await fs.promises.mkdtemp(join(tmpdir(),"kaya-handoff-barrier-"));
    let reached,release,cleaned,paused=false,wrote=false;
    const started=new Promise(r=>reached=r), gate=new Promise(r=>release=r), cleanup=new Promise(r=>cleaned=r);
    fs.promises.writeFile=async(...args)=>{
      let data;try{data=JSON.parse(args[1]);}catch{}
      if(!paused&&String(args[0]).startsWith(root)&&data?.pid&&data.pid!==process.pid){
        paused=true;reached();await gate;
        const result=await original(...args);wrote=true;return result;
      }
      return original(...args);
    };
    syncBuiltinESMExports();
    const {runWithTestResource}=await import(${JSON.stringify(new URL("./with-test-resource.mjs",import.meta.url).href)});
    const {withTestResource}=await import(${JSON.stringify(new URL("./test-resource-lock.mjs",import.meta.url).href)});
    const signals=new EventEmitter();
    let firstSettled=false,kills=0,second;
    const first=runWithTestResource(["review","--",process.execPath,"-e",'throw Error("payload must not start")'],{
      root,env:{},signalTarget:signals,graceMs:10,staleMs:1,pollMs:1,
      kill:(pid,signal)=>{
        try{process.kill(pid,signal);}catch(error){if(error.code!=="ESRCH")throw error;}
        if(signal==="SIGKILL"&&++kills===2)cleaned();
      },
    }).finally(()=>firstSettled=true);
    try{
      await started;signals.emit("SIGTERM");await cleanup;
      await new Promise(r=>setImmediate(r));
      let entered=false;
      await assert.rejects(withTestResource("review",()=>{entered=true;},{
        root,env:{},staleMs:1,pollMs:1,waitTimeoutMs:1000,
      }),/等待.*超时/);
      assert.equal(firstSettled,false,"写盘在途时不能归还资源");
      assert.equal(entered,false);
      release();await first;
      second=withTestResource("review",async()=>{
        entered=true;assert.equal(wrote,true);assert.equal(firstSettled,true);
        const path=join(root,"review.lock","holder.json");
        const before=await fs.promises.readFile(path,"utf8");
        await new Promise(r=>setImmediate(r));
        assert.equal(await fs.promises.readFile(path,"utf8"),before);
      },{root,env:{},staleMs:1,pollMs:1,waitTimeoutMs:5000});
      await second;
      assert.equal(entered,true);
      assert.equal(signals.listenerCount("SIGINT"),0);
      assert.equal(signals.listenerCount("SIGTERM"),0);
      console.log("handoff drained; next holder unchanged; listeners cleared");
    }finally{
      release();await first.catch(()=>{});await second?.catch(()=>{});
      fs.promises.writeFile=original;syncBuiltinESMExports();
      await fs.promises.rm(root,{recursive:true,force:true});
    }
  `]);
  assert.match(stdout,/handoff drained; next holder unchanged; listeners cleared/);
});
