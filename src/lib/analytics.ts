/**
 * 使用情况统计心跳引擎(2026-09-04,spec: docs/superpowers/specs/2026-09-04-usage-analytics-design.md)
 *
 * 隐私路线 A:登录用户默认开启,Settings → 账户 可关。每拍只带
 * active_seconds / platform / app_version / local_date / occurred_at /
 * client_event_id,不含任何 PII 与会话内容;身份由 Rust 侧 JWT 承载。
 * 未登录(snapshot=null)永不启动。
 *
 * 结构照 initSchedules()(schedules.ts):installed 幂等 + init 代际 +
 * waitAuthSettled + cleanup 返回 stop。
 */
import { useAuth } from "./auth";
import { isMacPlatform, isWindowsHost } from "./platform";
import { useStore } from "./store";
import { usageReportBeats, type UsageBeat } from "./tauri";

const TICK_MS = 5 * 60_000;
/** 每拍 active_seconds 封顶 = tick 间隔(秒):睡眠/挂起空洞不计时长。 */
const ACTIVE_CAP_S = TICK_MS / 1000;
const BUFFER_CAP = 200;
const BATCH_MAX = 100;
const AUTH_SETTLE_TIMEOUT_MS = 10_000;

let installed = false;
let initGeneration = 0;
let timer: ReturnType<typeof setInterval> | null = null;
let lastTickAt = 0;
let buffer: UsageBeat[] = [];
let inflightFlush: Promise<void> | null = null;
let unsubStore: (() => void) | null = null;
let unsubAuth: (() => void) | null = null;

function localDate(d: Date): string {
  const m = String(d.getMonth() + 1).padStart(2, "0");
  const day = String(d.getDate()).padStart(2, "0");
  return `${d.getFullYear()}-${m}-${day}`;
}

function currentPlatform(): string {
  if (isWindowsHost()) return "windows";
  if (isMacPlatform()) return "macos";
  return "linux";
}

function makeBeat(activeSeconds: number): UsageBeat {
  const now = new Date();
  return {
    client_event_id: crypto.randomUUID(),
    occurred_at: now.toISOString(),
    local_date: localDate(now),
    active_seconds: Math.min(Math.max(activeSeconds, 0), ACTIVE_CAP_S),
    platform: currentPlatform(),
    app_version: useStore.getState().appInfo?.version ?? "unknown",
  };
}

function enqueue(beat: UsageBeat): void {
  buffer.push(beat);
  if (buffer.length > BUFFER_CAP) buffer = buffer.slice(-BUFFER_CAP);
}

/** flush 成功才出队;失败整批留缓冲,下拍一起补发(服务端幂等)。
 *  在途时返回同一个 promise(review 修复:退出补发可等待在途批)。 */
async function flush(): Promise<void> {
  if (inflightFlush) return inflightFlush;
  if (buffer.length === 0) return;
  const p = (async () => {
    try {
      const batch = buffer.slice(0, BATCH_MAX);
      await usageReportBeats(batch);
      buffer = buffer.slice(batch.length);
    } catch {
      // 网络/鉴权失败:静默留下次 —— 统计不打扰用户,不打 toast。
    }
  })();
  inflightFlush = p;
  try {
    await p;
  } finally {
    inflightFlush = null;
  }
}

function tick(): void {
  const now = Date.now();
  const active = Math.round((now - lastTickAt) / 1000);
  lastTickAt = now;
  enqueue(makeBeat(active));
  void flush();
}

function start(): void {
  if (timer) return;
  lastTickAt = Date.now();
  // boot beat:active 0 —— 「打开即活跃」进 DAU,不依赖首个 5min tick。
  enqueue(makeBeat(0));
  void flush();
  timer = setInterval(tick, TICK_MS);
}

function stop(): void {
  if (timer) clearInterval(timer);
  timer = null;
  buffer = [];
}

/** 启动条件:已登录 + 开关开。两个 store 任一变化都过这里收敛。 */
function update(): void {
  const loggedIn = useAuth.getState().snapshot !== null;
  const enabled = useStore.getState().analyticsEnabled;
  if (loggedIn && enabled) start();
  else stop();
}

function waitAuthSettled(): Promise<void> {
  return new Promise((resolve) => {
    const finish = () => {
      clearTimeout(timerHandle);
      unsub();
      resolve();
    };
    const timerHandle = setTimeout(finish, AUTH_SETTLE_TIMEOUT_MS);
    const unsub = useAuth.subscribe((s) => {
      if (s.settled) finish();
    });
    if (useAuth.getState().settled) finish();
  });
}

/** boot 挂载(幂等):等 auth settled 后按「登录 + 开关」状态启动。
 *  返回停止函数(App cleanup / 测试用)。 */
export function initAnalytics(): () => void {
  if (installed) return () => {};
  installed = true;
  const gen = ++initGeneration;
  void waitAuthSettled().then(() => {
    if (!installed || gen !== initGeneration) return;
    update();
    unsubStore = useStore.subscribe(update);
    unsubAuth = useAuth.subscribe(update);
  });
  return () => {
    installed = false;
    stop();
    unsubStore?.();
    unsubAuth?.();
    unsubStore = null;
    unsubAuth = null;
  };
}

/** 退出前尽力补发(drainBeforeClose 调用,遵循其 allSettled + 硬上限语义)。
 *  先等在途 flush 再补最后一轮:退出瞬间正有一拍在发时,等在途完成后再
 *  发一次,把等待期间新入队的拍也带走(成功才出队,失败仍静默放弃)。 */
export async function flushAnalyticsOnExit(): Promise<void> {
  if (inflightFlush) await inflightFlush;
  await flush();
}
