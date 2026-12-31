import { spawn } from "node:child_process";
import { EventEmitter } from "node:events";
import { fileURLToPath } from "node:url";
import { setTimeout as delay } from "node:timers/promises";

export function resolveSpawnCommand(command, platform = process.platform) {
  if (platform === "win32" && /^(npm|npx)$/i.test(command)) command += ".cmd";
  return { command, shell: platform === "win32" && /\.(cmd|bat)$/i.test(command) };
}

// 返回稳定 supervisor 根的 PID；exit 表示目标结束，根会保活到清理完毕。
function spawnOwned(command, args, spawnOptions, {beforeStart, resourceOwner}) {
  const proxy = new EventEmitter();
  let cancelled = false;
  let startPromise = Promise.resolve(null);
  proxy.waitForStart = async () => {
    const error = await startPromise;
    if (error) throw error;
  };
  proxy.cancelStart = () => { cancelled = true; };
  const supervisor = spawn(process.execPath, [
    fileURLToPath(new URL("./child-supervisor.mjs", import.meta.url)),
  ], {...spawnOptions, shell:false, stdio: ["inherit", "inherit", "inherit", "ipc"]});
  proxy.pid = supervisor.pid;
  proxy.rootExited = false;
  proxy.kill = signal => supervisor.kill(signal);
  proxy.abandon = () => {
    if (supervisor.connected) supervisor.disconnect();
    supervisor.unref();
  };
  supervisor.on("error", error => proxy.emit("error", error));
  supervisor.on("exit", (code, signal) => {
    proxy.rootExited = true;
    proxy.emit("exit", code, signal);
  });
  supervisor.on("message", message => {
    if (message.type === "ready") {
      if (cancelled) return;
      // 已开始的 beforeStart 可能在写盘；取消只能禁止 start，不能丢掉写盘屏障。
      startPromise = Promise.resolve().then(() => beforeStart?.(supervisor.pid)).then(() => {
        if (!cancelled && supervisor.connected) supervisor.send({command, args, shell:spawnOptions.shell, resourceOwner});
        return null;
      }).catch(error => error).then(error => {
        if (error) proxy.emit("error", error);
        return error;
      });
    } else if (message.type === "exit") proxy.emit("exit", message.code, message.signal);
    else if (message.type === "error") proxy.emit("error", new Error(message.message));
  });
  return proxy;
}

export function runChild(command, args, options = {}) {
  const platform = options.platform ?? process.platform;
  const parentEnv = options.parentEnv ?? process.env;
  const role = options.groupRole ?? (parentEnv.KAYA_TEST_PROCESS_GROUP ? "member" : "owner");
  const owner = role === "owner";
  const resolved = resolveSpawnCommand(command, platform);
  if (resolved.shell && [resolved.command, ...args].some(value => /[%!^&|<>\r\n"]/.test(value))) {
    return Promise.reject(new Error("Windows cmd 入口不支持 shell 展开字符；请改用原生程序入口"));
  }
  return new Promise((resolve, reject) => {
    const spawnOptions = {
      ...options.spawnOptions, shell:resolved.shell, detached:platform !== "win32" && owner,
    };
    const actualArgs = resolved.shell ? args.map(arg => `"${arg}"`) : args;
    const child = options.spawn
      ? options.spawn(resolved.command, actualArgs, spawnOptions)
      : owner
        ? spawnOwned(resolved.command, actualArgs, spawnOptions, options)
        : spawn(resolved.command, actualArgs, spawnOptions);
    const target = options.signalTarget ?? process;
    const cleanupTimeoutMs = options.cleanupTimeoutMs ?? 5000;
    let timer, deadline, stopping = false, finishing = false, settled = false, cleanupError;
    let closePromise, taskkillPromise;
    const close = () => closePromise ??= Promise.resolve().then(() => options.onStop?.());
    const windowsCleanup = () => taskkillPromise ??= new Promise((done, fail) => {
      let killer;
      try { killer = (options.spawnTaskkill ?? spawn)("taskkill.exe", ["/PID", String(child.pid), "/T", "/F"], {shell:false, stdio:"ignore"}); }
      catch (error) { fail(error); return; }
      const timeout = setTimeout(() => {
        try { killer.kill?.("SIGKILL"); } catch {}
        fail(new Error("taskkill 清理超时"));
      }, cleanupTimeoutMs);
      killer.once("error", error => { clearTimeout(timeout); fail(error); });
      killer.once("exit", code => {
        clearTimeout(timeout);
        if (code === 0) done();
        else fail(new Error(`taskkill 清理失败 (exit ${code})`));
      });
    });
    const kill = async signal => {
      if (platform === "win32" && child.pid && owner) return windowsCleanup();
      try {
        if (child.pid) (options.kill ?? process.kill)(owner ? -child.pid : child.pid, signal);
        else child.kill?.(signal);
      } catch (error) { if (error.code !== "ESRCH") throw error; }
    };
    const clear = () => {
      clearTimeout(timer); clearTimeout(deadline);
      target.removeListener("SIGINT", onInt);
      target.removeListener("SIGTERM", onTerm);
      options.signal?.removeEventListener("abort", onAbort);
    };
    const finish = async (error, code) => {
      if (finishing || settled) return;
      finishing = true;
      child.cancelStart?.();
      clearTimeout(timer);
      try {
        // member 仅报告直接目标结束。整个组的清理和资源归还只能由 owner 完成。
        if (owner) {
          await kill("SIGKILL");
          if (platform === "win32" && child.rootExited === false) {
            const end = Date.now() + cleanupTimeoutMs;
            while (!child.rootExited) {
              if (Date.now() >= end) throw new Error("taskkill 后 supervisor 退出超时");
              await delay(10);
            }
          }
          if (platform !== "win32" && child.pid && !options.kill) {
            const end = Date.now() + cleanupTimeoutMs;
            for (;;) {
              try { process.kill(-child.pid, 0); }
              catch (checkError) { if (checkError.code === "ESRCH") break; if (checkError.code !== "EPERM") throw checkError; }
              if (Date.now() >= end) throw new Error("进程组清理超时");
              await delay(10);
            }
          }
        }
      } catch (failure) { error ??= failure; }
      // 即使清树失败，也不能越过本代启动移交的异步副作用归还资源。
      try { await child.waitForStart?.(); } catch (failure) { error ??= failure; }
      try { await close(); } catch (failure) { error ??= failure; }
      error ??= cleanupError ?? options.signal?.reason;
      settled = true; clear();
      if (error) { child.abandon?.(); reject(error); } else resolve(code ?? 1);
    };
    const stop = signal => {
      child.cancelStart?.();
      void close().catch(error => { cleanupError = error; });
      void kill(stopping ? "SIGKILL" : signal).catch(error => { void finish(error); });
      if (!stopping) {
        stopping = true;
        timer = setTimeout(() => {
          void kill("SIGKILL").catch(error => { void finish(error); });
        }, options.graceMs ?? 5000);
        deadline = setTimeout(() => { void finish(new Error("子进程清理超时")); },
          (options.graceMs ?? 5000) + cleanupTimeoutMs);
      }
    };
    const onInt = () => stop("SIGINT");
    const onTerm = () => stop("SIGTERM");
    const onAbort = () => stop("SIGTERM");
    target.on("SIGINT", onInt);
    target.on("SIGTERM", onTerm);
    options.signal?.addEventListener("abort", onAbort);
    child.once("error", error => { void finish(error); });
    child.once("exit", code => { void finish(null, code); });
    if (options.signal?.aborted) onAbort();
  });
}
