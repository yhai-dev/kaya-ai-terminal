import { spawn } from "node:child_process";
import { createSocket } from "node:dgram";
import {
  chmodSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync,
} from "node:fs";
import { createServer } from "node:net";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const SANDBOX = "/usr/bin/sandbox-exec";
// 直达已安装的工具链，不经过可能触发安装提示的 xcrun shim。
const CLT = "/Library/Developer/CommandLineTools";
const CLANG = `${CLT}/usr/bin/clang`;
const SDK = `${CLT}/SDKs/MacOSX.sdk`;
const PROBE = fileURLToPath(new URL("../tests/fixtures/codex-schema-isolation/probe.c", import.meta.url));
const LOOPBACK = "127.0.0.1";
const PROBE_BUDGET = 5_000;
const RECLAMATION_TAIL = 1_000;
const RECLAMATION_UNCONFIRMED = "capture_reclamation_unconfirmed";
const ok = () => ({ ok: true, codes: [] });
const fail = (code) => ({ ok: false, codes: [code] });

// 路径只作 SBPL 参数，绝不插入规则文本。work 以外没有写权限。
const PROFILE = `
(version 1)
(deny default (with no-log))
(allow process-exec (literal (param "PROGRAM")))
(allow file-read* file-map-executable
    (literal (param "PROGRAM")) (literal "/usr/lib/dyld") (literal "/"))
(allow file-read* file-write-data file-write-create file-write-unlink
    (subpath (param "WORK")))
(allow sysctl-read)
`;

function privateEnv(work) {
  const home = join(work, "home");
  const tmp = join(work, "tmp");
  for (const dir of [home, tmp]) mkdirSync(dir, { mode: 0o700 });
  return {
    HOME: home, USERPROFILE: home, CODEX_HOME: join(home, "codex"),
    XDG_CONFIG_HOME: join(home, "config"), XDG_DATA_HOME: join(home, "data"),
    XDG_CACHE_HOME: join(home, "cache"), XDG_STATE_HOME: join(home, "state"),
    APPDATA: join(home, "appdata"), LOCALAPPDATA: join(home, "localappdata"), TMPDIR: tmp, TMP: tmp, TEMP: tmp,
  };
}

export function runMetadataCommand(binary, args, { cwd, env, timeout = 5_000, maxBuffer = 256 * 1024, signal }) {
  if (signal?.aborted) return Promise.resolve(fail("capture_interrupted"));
  return new Promise((done) => {
    const group = process.platform !== "win32";
    let child;
    try {
      child = spawn(binary, args, { cwd, env, detached: group, stdio: ["pipe", "pipe", "pipe"], windowsHide: true });
    } catch {
      done(fail("capture_command_failed"));
      return;
    }
    let reason;
    let closed = false;
    let reaped = false;
    let groupEmpty = !group;
    let exitCode;
    let tail;
    let tick;
    let finished = false;
    const output = [];
    const streams = [child.stdin, child.stdout, child.stderr];
    const finish = (result, abandon = false) => {
      if (finished) return;
      finished = true;
      clearTimeout(timer);
      clearTimeout(tail);
      clearInterval(tick);
      signal?.removeEventListener("abort", interrupt);
      if (abandon) {
        // 仅释放宿主句柄；未证实回收不等于释放这些句柄。
        child.removeListener("exit", onExit);
        child.removeListener("close", onClose);
        child.removeListener("error", onError);
        child.on("error", ignore);
        child.unref();
        for (const stream of streams) {
          stream.removeAllListeners("data");
          stream.removeAllListeners("error");
          stream.on("error", ignore);
          stream.destroy();
        }
      }
      done(result);
    };
    const evaluate = () => {
      if (finished || !reaped) return;
      if (!groupEmpty) {
        try {
          if (child.pid !== undefined) process.kill(-child.pid, 0);
          else groupEmpty = true;
        } catch (error) {
          if (error.code === "ESRCH") groupEmpty = true;
        }
      }
      if (!groupEmpty || !closed) return;
      const code = reason ?? (signal?.aborted ? "capture_interrupted" : undefined);
      finish(code || exitCode !== 0 ? fail(code ?? "capture_command_failed")
        : { ...ok(), stdout: Buffer.concat(output).toString("utf8") });
    };
    const beginTail = () => {
      if (tail) return;
      tick = setInterval(evaluate, 25);
      tail = setTimeout(() => {
        evaluate();
        if (!finished) finish(fail(RECLAMATION_UNCONFIRMED), true);
      }, RECLAMATION_TAIL);
    };
    const stop = (code) => {
      if (finished || reason) return;
      reason = code;
      beginTail();
      // 不向已失去组长身份锚点的数字 PGID 发信号。
      if (reaped || child.exitCode !== null || child.signalCode !== null || child.pid === undefined) return;
      try {
        if (group) process.kill(-child.pid, "SIGKILL");
        else child.kill("SIGKILL");
      } catch {
        // 信号失败也走有界验证，不能据此宣告已回收。
      }
    };
    const interrupt = () => stop("capture_interrupted");
    const ignore = () => {};
    const onError = () => {
      if (child.pid === undefined) reaped = true; // spawn 未产生 OS 进程
      stop("capture_command_failed");
      evaluate();
    };
    const onExit = (code) => {
      reaped = true;
      exitCode = code;
      beginTail();
      evaluate();
    };
    const onClose = () => {
      closed = true;
      beginTail();
      evaluate();
    };
    signal?.addEventListener("abort", interrupt, { once: true });
    const timer = setTimeout(() => stop("capture_timeout"), timeout);
    child.on("error", onError);
    child.once("exit", onExit);
    child.once("close", onClose);
    for (const [index, stream] of [child.stdout, child.stderr].entries()) {
      let bytes = 0;
      stream.on("data", (chunk) => {
        if (reason) return;
        bytes += chunk.length;
        if (bytes > maxBuffer) stop("capture_output_limit");
        else if (index === 0) output.push(chunk);
      });
      stream.on("error", () => stop("capture_command_failed"));
    }
    child.stdin.on("error", ignore);
    child.stdin.end();
  });
}

export function launchIsolated(program, args, work, timeout, signal, run = runMetadataCommand) {
  if (signal?.aborted) return Promise.resolve(fail("capture_interrupted"));
  return run(SANDBOX, ["-D", `PROGRAM=${program}`, "-D", `WORK=${work}`, "-p", PROFILE, program, ...args],
    { cwd: work, env: privateEnv(work), timeout, signal });
}

function bind(socket, start) {
  return new Promise((resolve, reject) => {
    socket.once("error", reject);
    start(() => {
      socket.removeListener("error", reject);
      resolve(socket.address().port);
    });
  });
}

const probeErrors = new Map([
  ["probe_files\n", "capture_probe_files"],
  ["probe_network\n", "capture_probe_network"],
  ["probe_process\n", "capture_probe_process"],
  ["probe_mach\n", "capture_probe_mach"],
]);

const stageCanaries = { mutable: "m1", unlink: "u1", move: "m2", replace: "r1", replacement: "r2" };
const controlCanaries = { mutable: "X1", moved: "m2", replace: "r2", unexpected: "" };

function snapshot(directory) {
  return readdirSync(directory).sort().map((name) => {
    const path = join(directory, name);
    const stat = lstatSync(path);
    if (!stat.isFile() || stat.nlink !== 1) throw new Error("probe_unsafe_file");
    return [name, stat.ino, stat.mode, readFileSync(path).toString("hex")];
  });
}

// run 只供模块导入测试；CLI 始终使用实际工具链和固定的 launcher。
export async function proveIsolation(root, signal, { run = runMetadataCommand } = {}) {
  if (process.platform !== "darwin" || process.arch !== "arm64") return fail("capture_platform_unsupported");
  let base;
  let tcp;
  let udp;
  let connections = 0;
  let datagrams = 0;
  let socketError = false;
  let preserve = false;
  const unconfirmed = (result) => {
    preserve ||= result.codes[0] === RECLAMATION_UNCONFIRMED;
    return preserve;
  };
  try {
    if (signal?.aborted) return fail("capture_interrupted");
    if (!lstatSync(SANDBOX).isFile() || !lstatSync(CLANG).isFile()) return fail("capture_probe_toolchain");
    base = mkdtempSync(join(root, "proof-"));
    const compile = join(base, "compile");
    const work = join(base, "work");
    const stage = join(base, "stage");
    const retention = join(base, "retention");
    for (const dir of [compile, work, stage, retention]) mkdirSync(dir, { mode: 0o700 });
    const probe = join(stage, "probe");
    const other = join(stage, "other");
    const outside = join(retention, "canary");
    const prepareFiles = () => {
      for (const [name, bytes] of Object.entries(stageCanaries)) {
        writeFileSync(join(stage, name), bytes, { flag: "wx", mode: 0o600 });
      }
      writeFileSync(outside, "v1", { flag: "wx", mode: 0o600 });
    };
    prepareFiles();
    const compileResult = await run(CLANG, [
      "-arch", "arm64", "-isysroot", SDK, "-Wall", "-Wextra", "-Werror", "-o", probe, PROBE,
    ], { cwd: compile, env: privateEnv(compile), timeout: 15_000, signal });
    if (unconfirmed(compileResult)) return compileResult;
    if (!compileResult.ok) return signal?.aborted ? fail("capture_interrupted") : fail("capture_probe_compile");
    chmodSync(probe, 0o500);
    writeFileSync(other, readFileSync(probe), { flag: "wx", mode: 0o500 });

    const baseline = await run(probe, ["control", outside, other, stage], {
      cwd: work, env: {}, timeout: PROBE_BUDGET, signal,
    });
    if (unconfirmed(baseline)) return baseline;
    if (!baseline.ok || baseline.stdout !== "probe_other_ok\nprobe_control_ok\n"
        || readdirSync(stage).sort().join(",") !== "moved,mutable,other,probe,replace,unexpected"
        || readdirSync(work).length !== 0 || readFileSync(outside, "utf8") !== "X1"
        || (lstatSync(probe).mode & 0o777) !== 0o700
        || (lstatSync(join(stage, "mutable")).mode & 0o777) !== 0o400
        || Object.entries(controlCanaries).some(([name, bytes]) => readFileSync(join(stage, name), "utf8") !== bytes)) {
      return fail(signal?.aborted ? "capture_interrupted" : "capture_probe_control");
    }
    for (const name of Object.keys(controlCanaries)) rmSync(join(stage, name));
    rmSync(outside);
    chmodSync(probe, 0o500);
    prepareFiles();
    const before = JSON.stringify([snapshot(stage), snapshot(retention)]);

    tcp = createServer((socket) => { connections += 1; socket.destroy(); });
    udp = createSocket("udp4", () => { datagrams += 1; });
    for (const socket of [tcp, udp]) socket.on("error", () => { socketError = true; });
    const tcpPort = await bind(tcp, (ready) => tcp.listen({ host: LOOPBACK, port: 0, exclusive: true }, ready));
    const udpPort = await bind(udp, (ready) => udp.bind({ address: LOOPBACK, port: 0, exclusive: true }, ready));
    const result = await launchIsolated(probe, [
      "check", outside, other, stage, String(tcpPort), String(udpPort),
    ], work, PROBE_BUDGET, signal, run);
    if (unconfirmed(result)) return result;
    if (!result.ok) return fail(signal?.aborted ? "capture_interrupted" : "capture_probe_launcher");
    if (connections || datagrams || socketError) return fail("capture_probe_network");
    try {
      if (JSON.stringify([snapshot(stage), snapshot(retention)]) !== before) return fail("capture_probe_files");
    } catch {
      return fail("capture_probe_files");
    }
    return result.stdout === "probe_ok\n" ? ok() : fail(probeErrors.get(result.stdout) ?? "capture_probe_result");
  } catch {
    return fail(signal?.aborted ? "capture_interrupted" : "capture_probe_setup");
  } finally {
    if (udp) await new Promise((done) => {
      try { udp.close(done); } catch { done(); }
    });
    if (tcp) await new Promise((done) => tcp.close(done));
    if (base && !preserve) {
      try { rmSync(base, { recursive: true, force: true }); }
      catch { return fail("capture_cleanup"); }
    }
  }
}
