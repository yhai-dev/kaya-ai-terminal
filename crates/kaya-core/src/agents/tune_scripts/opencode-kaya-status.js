// kaya-status: managed by kaya, do not edit
// opencode 插件(kaya agent-tune):订阅会话事件,把**元数据**状态写到
// ~/.kaya/agent-state/<agent>-<session>.json。只写 agent_id / session_id /
// event / cwd / ts,绝不写 prompt、消息文本、文件内容。
// 容错契约:任何异常都 catch 住不抛(插件失败不能影响 opencode 主流程)。
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const AGENT_ID = "opencode";
const WATCHED = new Set([
  "session.idle",
  "session.status",
  "permission.asked",
  "session.compacted",
]);

function kayaHome() {
  // 与 Rust watcher(固定 $HOME/.kaya)单点语义一致:刻意不读同名
  // 环境变量 —— 用户环境恰好导出 KAYA_HOME 时状态会写偏,watcher
  // 兜底静默失效(2026-10-15 review round-2,与 sh 脚本同口径)。
  return path.join(os.homedir(), ".kaya");
}

function pickSessionId(props) {
  if (!props || typeof props !== "object") return null;
  const candidates = [
    props.sessionID,
    props.sessionId,
    props.session?.id,
    props.info?.id,
  ];
  for (const c of candidates) {
    if (typeof c === "string" && c) return c;
  }
  return null;
}

function sanitize(name) {
  return name.replace(/[^A-Za-z0-9_-]/g, "_");
}

export default async function kayaStatus({ directory } = {}) {
  return {
    event: async ({ event }) => {
      try {
        if (!event || !WATCHED.has(event.type)) return;
        const sessionId = pickSessionId(event.properties) ?? "unknown";
        const dir = path.join(kayaHome(), "agent-state");
        fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
        const rec = {
          agent_id: AGENT_ID,
          session_id: sessionId,
          event: event.type,
          ts: Math.floor(Date.now() / 1000),
        };
        if (typeof directory === "string" && directory) rec.cwd = directory;
        const stateFile = path.join(dir, `${AGENT_ID}-${sanitize(sessionId)}.json`);
        fs.writeFileSync(stateFile, JSON.stringify(rec), { mode: 0o600 });
        try {
          // mode 只对新建生效;既有 inode 权限较宽时收紧到 0o600 契约。
          fs.chmodSync(stateFile, 0o600);
        } catch {
          // chmod 失败不阻塞(状态已写入)
        }
      } catch {
        // 插件任何异常都不允许影响 opencode 主流程
      }
    },
  };
}
