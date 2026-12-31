// Agent 无关的「真实新 idle 边沿」等待(codex 6N 首验,claude 6P fix
// round 4 复用;Node 侧,零依赖页面上下文)。
//
// 背景:只读原生探测(nativeFieldProbe)的渲染会让 pane 离开 idle;
// 探测方若用投影轮询(waitIdle)等待,会接受**旧** idle 边沿 —— 投影
// 只在 watcher 发新 emit 时迁移,watcher 对「帧变了但仍 idle」不发声,
// 投影因此停在旧 idle 上,而生产空闲闸(watcher_reports_idle 帧闸)已
// 按探测后的新帧判 Busy → 探测撞 agent_runtime_not_idle。已实证形态:
// - codex 6N(controller run d79a0a862b3b):thinking 探测的 /status 块
//   留在屏上,投影仍报旧 idle,3ms 后下一探测撞闸;
// - claude 6P fix round 4(controller run 4d615b56896e,C run
//   d7410298a2ab):idle emit 后 298ms 同 pane 又有渲染 flush,投影
//   waitIdle 立即返回,model 首探测在 flush 后撞闸(dto_error)。
//
// 等待锚点:app_log 里**晚于最后一次 output-flush** 的 interaction_watch
// `emit kind=idle` = watcher 已按当前帧重新签发 Idle 证明(生产
// `watcher_reports_idle` 只认这类证明)—— 与生产空闲闸同源,零墙钟依赖
// (轮询 + 有界超时),零闸放宽。busy 边沿 / 旧于 flush 的 idle 边沿一律
// 不放行;超时 fail-closed(场景记 not_proven,不猜)。
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";

const APP_LOG_NAME_RE = /^app-\d{4}-\d{2}-\d{2}\.jsonl$/;
const PROBE_IDLE_POLL_MS = 100;

export async function waitProbeIdleEdge({
  logsDir,
  paneId,
  signal,
  timeoutMs = 60_000,
  // 只接受**晚于**该行号的 idle 边沿(失败后重试时锚定失败时刻)。
  after = -1,
  listDir = (dir) => readdirSync(dir),
  readLog = (path) => readFileSync(path, "utf8"),
  sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
  now = () => Date.now(),
}) {
  if (typeof logsDir !== "string" || logsDir.length === 0) throw new TypeError("invalid logsDir");
  if (typeof paneId !== "string" || paneId.length === 0) throw new TypeError("invalid paneId");
  const deadline = now() + timeoutMs;
  for (;;) {
    if (signal?.aborted) throw new DOMException("aborted", "AbortError");
    const edge = scanProbeIdleEdge(logsDir, paneId, listDir, readLog);
    // 静止 idle(最后 emit 是 idle 且其后无 flush)= watcher 已按当前帧签发
    // 证明;`after` 锚点用于「失败后必须等一条**新的** idle 边沿」(探测自己
    // 改过帧,旧边沿不能复用)。
    if (edge.lastEmitKind === "idle" && edge.lastEmitIndex > edge.lastFlushIndex
      && edge.lastEmitIndex > after) return;
    // 固定码(台账 248):「60s 内没等到 idle 边沿」与探测本身的失败
    // (写闸 / 区域缺失等)在错误分类上严格分开 —— 这里是前者,场景报告
    // 据此区分,不改变 60s 上限 / 有界轮询 / abort 与重试纪律。
    if (now() >= deadline) throw new Error("verify_probe_idle_edge_timeout");
    await sleep(PROBE_IDLE_POLL_MS);
  }
}

/**
 * 只读扫描:当前日志里最后一条 idle/busy emit 与最后一条 output-flush 的
 * 行号(app_log 全序,跨日文件连续编号)。冻结「此刻已经见过哪些边沿」,
 * 供 {@link waitProbeIdleEdge} 的 `after` 锚点使用。
 */
export function readProbeIdleEdge({
  logsDir,
  paneId,
  listDir = (dir) => readdirSync(dir),
  readLog = (path) => readFileSync(path, "utf8"),
} = {}) {
  if (typeof logsDir !== "string" || logsDir.length === 0) throw new TypeError("invalid logsDir");
  if (typeof paneId !== "string" || paneId.length === 0) throw new TypeError("invalid paneId");
  try {
    return scanProbeIdleEdge(logsDir, paneId, listDir, readLog);
  } catch (error) {
    if (error?.code === "ENOENT") {
      return { lastEmitIndex: -1, lastEmitKind: null, lastFlushIndex: -1 };
    }
    throw error;
  }
}

function scanProbeIdleEdge(logsDir, paneId, listDir, readLog) {
  const files = listDir(logsDir)
    .filter((name) => APP_LOG_NAME_RE.test(name))
    .sort();
  let lastEmitIndex = -1;
  let lastEmitKind = null;
  let lastFlushIndex = -1;
  let index = 0;
  for (const name of files) {
    const content = readLog(join(logsDir, name));
    for (const line of content.split("\n")) {
      if (line.length === 0) continue;
      let parsed;
      try { parsed = JSON.parse(line); } catch { index += 1; continue; }
      const payload = parsed?.payload ?? {};
      if (parsed?.tag === "interaction_watch" && payload.event === "emit" && payload.tab_id === paneId
        && (payload.kind === "idle" || payload.kind === "busy")) {
        lastEmitIndex = index;
        lastEmitKind = payload.kind;
      }
      if (parsed?.tag === "output-flush" && typeof payload.tabId === "string"
        && paneId.startsWith(payload.tabId)) {
        lastFlushIndex = index;
      }
      index += 1;
    }
  }
  return { lastEmitIndex, lastEmitKind, lastFlushIndex };
}
