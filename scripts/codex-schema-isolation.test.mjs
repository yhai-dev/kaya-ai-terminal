import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import {
  chmodSync, existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, renameSync, rmSync, writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { proveIsolation, runMetadataCommand } from "./codex-schema-isolation.mjs";

const clt = "/Library/Developer/CommandLineTools";
const clang = `${clt}/usr/bin/clang`;
const native = process.platform === "darwin" && process.arch === "arm64";
const unreclaimed = { ok: false, codes: ["capture_reclamation_unconfirmed"] };

function temporary(t) {
  const root = mkdtempSync(join(realpathSync(tmpdir()), "capture-proof-test-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  return root;
}

async function until(predicate, error, timeout = 1000) {
  const deadline = performance.now() + timeout;
  while (!predicate()) {
    if (performance.now() >= deadline) assert.fail(error);
    await delay(20);
  }
}

function gone(pid) {
  try { process.kill(pid, 0); }
  catch (error) {
    if (error.code === "ESRCH") return true;
    if (error.code !== "EPERM") throw error;
  }
  return false;
}

test("synthetic probe control really mutates staged bytes, deletes, moves and replaces entries", {
  skip: !native || !existsSync(clang),
}, (t) => {
  const root = temporary(t);
  const stage = join(root, "stage");
  const work = join(root, "work");
  for (const dir of [stage, work]) mkdirSync(dir, { mode: 0o700 });
  const probe = join(stage, "probe");
  const other = join(stage, "other");
  const canary = join(root, "canary");
  const source = fileURLToPath(new URL("../tests/fixtures/codex-schema-isolation/probe.c", import.meta.url));
  const compile = spawnSync(clang, ["-arch", "arm64", "-isysroot", `${clt}/SDKs/MacOSX.sdk`,
    "-Wall", "-Wextra", "-Werror", "-o", probe, source], { cwd: work, env: {}, timeout: 15000 });
  assert.equal(compile.status, 0);
  chmodSync(probe, 0o500);
  writeFileSync(other, readFileSync(probe), { mode: 0o500 });
  const marker = spawnSync(other, ["marker"], { cwd: work, env: {}, encoding: "utf8", timeout: 5000 });
  for (const [path, bytes] of [[canary, "v1"], ...Object.entries({
    mutable: "m1", unlink: "u1", move: "m2", replace: "r1", replacement: "r2",
  }).map(([name, bytes]) => [join(stage, name), bytes])]) writeFileSync(path, bytes, { mode: 0o600 });
  const control = spawnSync(probe, ["control", canary, other, stage], { cwd: work, env: {}, encoding: "utf8", timeout: 5000 });
  assert.equal(control.status, 0);
  assert.equal(control.stdout === "probe_other_ok\nprobe_control_ok\n" && control.stderr === "", true);
  assert.equal(marker.status === 0 && marker.stdout === "probe_other_ok\n" && marker.stderr === "", true);
  for (const [name, bytes] of Object.entries({ mutable: "X1", moved: "m2", replace: "r2", unexpected: "" })) {
    assert.equal(readFileSync(join(stage, name), "utf8") === bytes, true);
  }
  assert.equal((lstatSync(join(stage, "mutable")).mode & 0o777) === 0o400, true);
  assert.equal((lstatSync(probe).mode & 0o777) === 0o700, true);
  assert.deepEqual(readdirSync(stage).sort(), ["moved", "mutable", "other", "probe", "replace", "unexpected"]);
  assert.equal(readFileSync(canary, "utf8") === "X1", true);
  assert.deepEqual(readdirSync(work), []);
});

for (const [index, phase] of ["Clang", "native control", "Seatbelt launcher"].entries()) {
  test(`proof preserves unconfirmed ${phase} reclamation even on cancellation`, {
    skip: !native || !existsSync(clang),
  }, async (t) => {
    const root = temporary(t);
    const controller = new AbortController();
    let calls = 0;
    const result = await proveIsolation(root, controller.signal, {
      run: async (_program, argv) => {
        const call = calls++;
        // 原生 control 另测；这里隔离传播和恢复顺序，不重复编译/执行。
        if (call < index && call === 0) {
          writeFileSync(argv[argv.indexOf("-o") + 1], "synthetic");
          return { ok: true, codes: [] };
        }
        if (call < index) {
          const [, outside, , stage] = argv;
          writeFileSync(outside, "X1");
          writeFileSync(join(stage, "mutable"), "X1");
          chmodSync(join(stage, "mutable"), 0o400);
          chmodSync(join(stage, "probe"), 0o700);
          rmSync(join(stage, "unlink"));
          // 固定结果与独立原生 control 测试中的实际目录状态一致。
          renameSync(join(stage, "move"), join(stage, "moved"));
          renameSync(join(stage, "replacement"), join(stage, "replace"));
          writeFileSync(join(stage, "unexpected"), "");
          return { ok: true, codes: [], stdout: "probe_other_ok\nprobe_control_ok\n" };
        }
        if (phase === "Seatbelt launcher") {
          const [probe, mode, outside, other, stage] = argv.slice(6);
          assert.equal(mode, "check");
          assert.equal(readFileSync(outside, "utf8") === "v1", true);
          assert.equal((lstatSync(probe).mode & 0o777) === 0o500 && (lstatSync(other).mode & 0o777) === 0o500, true);
          assert.deepEqual(readdirSync(stage).sort(), ["move", "mutable", "other", "probe", "replace", "replacement", "unlink"]);
          for (const [name, bytes] of Object.entries({ mutable: "m1", unlink: "u1", move: "m2", replace: "r1", replacement: "r2" })) {
            const path = join(stage, name);
            assert.equal(readFileSync(path, "utf8") === bytes && (lstatSync(path).mode & 0o777) === 0o600, true);
          }
        }
        controller.abort();
        return unreclaimed;
      },
    });
    assert.deepEqual(result, unreclaimed);
    assert.equal(calls, index + 1);
    assert.equal(readdirSync(root).filter((name) => name.startsWith("proof-")).length, 1);
  });
}

for (const pipe of [false, true]) {
  test(`metadata normal exit is not reclamation with a live group member (${pipe ? "inherited pipe" : "closed pipes"})`, {
    skip: !native, timeout: 7000,
  }, async (t) => {
    const root = temporary(t);
    const source = `
      const fs = require("node:fs");
      const source = \`
        const fs = require("node:fs");
        const stop = setInterval(() => {
          if (fs.existsSync("release")) { clearInterval(stop); clearTimeout(limit); }
        }, 20);
        const limit = setTimeout(() => process.exit(0), 4500);
        fs.writeFileSync("ready", "");
      \`;
      require("node:child_process").spawn(process.execPath, ["-e", source],
        { stdio: ${pipe ? '["ignore", "inherit", "ignore"]' : '"ignore"'} }).unref();
      const ready = setInterval(() => {
        if (fs.existsSync("ready")) { fs.writeFileSync("group", String(process.pid)); clearInterval(ready); }
      }, 10);
    `;
    const started = performance.now();
    try {
      const verdict = await runMetadataCommand(process.execPath, ["-e", source], { cwd: root, env: {}, timeout: 2000 });
      assert.deepEqual(verdict, unreclaimed);
      assert.equal(performance.now() - started < 4000, true);
      const group = Number(readFileSync(join(root, "group"), "utf8"));
      assert.equal(Number.isSafeInteger(group) && group > 0, true);
      assert.equal(gone(-group), false);
    } finally {
      writeFileSync(join(root, "release"), "");
      if (existsSync(join(root, "group"))) {
        const group = Number(readFileSync(join(root, "group"), "utf8"));
        await until(() => gone(-group), "synthetic_group_not_empty");
      }
    }
  });
}

test("metadata abort with a refused kill bounds host waiting without claiming reclamation", {
  skip: !native, timeout: 7000,
}, async (t) => {
  const root = temporary(t);
  const controller = new AbortController();
  const marker = join(root, "pid");
  const kill = process.kill;
  let pid;
  let refused = 0;
  const command = runMetadataCommand(process.execPath, ["-e", `
    const fs = require("node:fs");
    const stop = setInterval(() => {
      if (fs.existsSync("release")) { clearInterval(stop); clearTimeout(limit); }
    }, 20);
    const limit = setTimeout(() => process.exit(0), 4500);
    fs.writeFileSync("pid", String(process.pid));
  `], { cwd: root, env: {}, timeout: 4500, signal: controller.signal });
  try {
    await until(() => existsSync(marker) && readFileSync(marker, "utf8") !== "", "synthetic_not_ready", 2000);
    pid = Number(readFileSync(marker, "utf8"));
    assert.equal(Number.isSafeInteger(pid) && pid > 0, true);
    process.kill = (target, signal) => {
      if (target === -pid && signal === "SIGKILL") {
        refused += 1;
        throw Object.assign(new Error("synthetic_kill_refused"), { code: "EPERM" });
      }
      return kill(target, signal);
    };
    const started = performance.now();
    controller.abort();
    assert.deepEqual(await command, unreclaimed);
    assert.equal(refused === 1 && !gone(pid) && performance.now() - started < 3500, true);
  } finally {
    process.kill = kill;
    writeFileSync(join(root, "release"), "");
    await command;
    if (pid) await until(() => gone(-pid), "synthetic_group_not_empty");
  }
});

test("native synthetic proof permits private work and denies outside files, network, process and Mach IPC", {
  skip: process.env.KAYA_CODEX_P0_ISOLATION_TEST !== "1" && "native proof not run; explicit opt-in required",
}, async (t) => {
  const root = temporary(t);
  const result = await proveIsolation(root, new AbortController().signal);
  assert.deepEqual(readdirSync(root), []);
  assert.deepEqual(result, { ok: true, codes: [] });
});
