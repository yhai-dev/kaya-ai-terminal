import { spawn } from "node:child_process";

// 稳定的树根：目标退出后仍保活，直到 controller 完成树清理。
// controller 消失时自己清树，不能把仍工作的 payload 留在失主锁后。
let started = false, stopping = false;
const emergencyCleanup = () => {
  if (process.platform === "win32") {
    const killer = spawn("taskkill.exe", ["/PID", String(process.pid), "/T", "/F"], {stdio:"ignore"});
    killer.on("error", () => { setTimeout(emergencyCleanup, 1000); }); // 保持活旁证。
    killer.once("exit", (code) => { if (code !== 0) setTimeout(emergencyCleanup, 1000); });
  } else {
    try { process.kill(-process.pid, "SIGKILL"); }
    catch { setTimeout(emergencyCleanup, 1000); }
  }
};
const send = message => {
  if (!process.connected) { emergencyCleanup(); return; }
  try { process.send(message, error => { if (error) emergencyCleanup(); }); }
  catch { emergencyCleanup(); }
};
process.on("SIGINT", () => { stopping = true; });
process.on("SIGTERM", () => { stopping = true; });
process.on("disconnect", emergencyCleanup);
process.once("message", ({command, args, shell, resourceOwner}) => {
  if (started || stopping) return;
  started = true;
  const env = { ...process.env, KAYA_TEST_PROCESS_GROUP: String(process.pid) };
  if (resourceOwner) env.KAYA_TEST_RESOURCE_OWNER = String(process.pid);
  const child = spawn(command, args, {shell, stdio:"inherit", env});
  child.once("error", (error) => send({type:"error", message:error.message}));
  child.once("exit", (code, signal) => send({type:"exit", code, signal}));
});
setInterval(() => {}, 60_000); // 包含 IPC 断开但 Windows 清理失败的持有旁证。
send({type:"ready"});
