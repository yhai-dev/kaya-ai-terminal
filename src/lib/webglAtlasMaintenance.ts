// src/lib/webglAtlasMaintenance.ts
//
// round-143: WebGL 共享 texture atlas 乱码的应用层 workaround。
//
// 根因(上游已确认,xtermjs/xterm.js#6038):
//   配置相同的多个 xterm 实例共享一张 WebGL TextureAtlas
//   (CharAtlasCache)。yunhou 是多 tab 架构,每个 tab 一个 xterm,
//   所以所有 tab 共享同一张 atlas。atlas 发生 page merge 时,失效
//   信号是 consume-once 的 —— 只有第一个渲染的终端重建顶点模型,
//   其余 tab 继续用过期的纹理页坐标画,画成乱码。buffer 内容本身
//   完好,所以用户一选中(选区改变 cell 前景色 → 字形缓存 key 变 →
//   缓存 miss → 重新光栅化)文字就变清晰。
//   第二个故障模式:glyph churn 超过 maxAtlasPages 时 atlas 溢出,
//   render loop 抛 TypeError: ... reading 'version' 并逐帧冻结。
//
// 上游修复(#6042 共享 atlas stale / #6043 溢出容量 / #6055 清 atlas
// 的跨终端协调)2026-07 已全部合并。v1.2.4 起依赖升级到
// @xterm/addon-webgl@0.20.0-beta.297 + @xterm/xterm@6.1.0-beta.300
// (VS Code 生产同线, 三包精确 pin), 根治上述两个故障模式。
// 本模块**暂留作灰度兜底**:beta 通道仍在高频迭代(addon-webgl
// 通道 08-09 单日连发 beta.292~297, xterm 侧到 beta.300), 且上游
// 仍有 open 的渲染缺陷(#6046 3J 后 viewport 钉顶 / #6015
// webgl↔dom 切换 grid reflow)—— 清扫与溢出降级在这些场景仍有
// 价值。待 0.20.0 stable 发布、灰度验证稳定后再删除本模块
// (Terminal.tsx 1324 行的删除注记同步清理)。
//
// workaround 策略:
//   1. tab 切换可见时 + 每 30 分钟兜底:对所有存活终端
//      clearTextureAtlas() + refresh(0, rows-1)。
//      必须全终端一起做 —— #6014:atlas 是共享的,只清一个终端,
//      其他终端的模型不会重建,反而把乱码扩散过去。
//      clearTextureAtlas 只清字形纹理缓存并触发重绘,不动 buffer /
//      屏幕内容 / scrollback,用户最多感到一次几十 ms 的重绘。
//   2. 溢出冻结检测:window error 匹配 'version' 读取签名时,dispose
//      所有 webgl addon —— xterm 自动回落 DOM renderer(round-139
//      既有降级路径),渲染恢复,只是回到 DOM 的性能水平。
import type { Terminal as XTerm } from "@xterm/xterm";
import type { WebglAddon } from "@xterm/addon-webgl";
import { appendAppLog } from "./tauri";

/** 兜底清扫间隔:30 分钟。主触发点是 tab 可见切换(见 Terminal.tsx)。 */
export const ATLAS_SWEEP_INTERVAL_MS = 30 * 60 * 1000;

/**
 * 审查修复 Task 5(性能):tab-visible 触发的 trailing 防抖窗口。
 * 快速连切 tab 时每次切换都重置计时器,只在最后一次切换后扫一次
 * (清扫是全终端操作,连切 N 次扫 N 次纯属浪费;200ms 内用户还在
 * 切换途中,扫早了也白扫)。
 */
export const ATLAS_SWEEP_DEBOUNCE_MS = 200;

// atlas 页溢出冻结的错误签名(#6038 failure mode 2):
// GlyphRenderer 的纹理数组按 maxAtlasPages 分配,atlas 页数超过上限后
// 下一次 render 读到 undefined 纹理项。必须匹配完整签名,避免误伤
// 其他 "reading 'xxx'" 错误导致不必要的 DOM 降级。
const OVERFLOW_FREEZE_RE =
  /Cannot read propert(?:y|ies) of undefined \(reading 'version'\)/;

interface LiveEntry {
  term: XTerm;
  addon: WebglAddon;
}

const live = new Set<LiveEntry>();

let maintenanceCleanup: (() => void) | null = null;

/** tab-visible 防抖清扫的挂起计时器(null = 无挂起)。 */
let sweepDebounceTimer: number | null = null;

function cancelPendingSweep(): void {
  if (sweepDebounceTimer !== null) {
    window.clearTimeout(sweepDebounceTimer);
    sweepDebounceTimer = null;
  }
}

/**
 * 注册一个跑 WebGL renderer 的终端,返回注销函数(终端 dispose 前调)。
 * 首次注册时启动兜底 interval + 冻结监听(幂等)。
 */
export function registerWebglTerminal(term: XTerm, addon: WebglAddon): () => void {
  const entry: LiveEntry = { term, addon };
  live.add(entry);
  startMaintenance();
  return () => {
    live.delete(entry);
    // 审查修复 Task 5(性能):最后一个终端注销后拆除 interval + error
    // 监听(空注册表下 30 分钟 interval 与 window error 监听纯属空跑),
    // 挂起的防抖清扫一并取消。下次注册时 startMaintenance 幂等重装。
    if (live.size === 0) {
      cancelPendingSweep();
      maintenanceCleanup?.();
    }
  };
}

/**
 * 对所有存活终端清共享 atlas + 全量 refresh。
 * 单条目不抛:某个 term 已 dispose 不影响其余终端。
 */
export function clearSharedTextureAtlases(reason: string): void {
  if (live.size === 0) return;
  let ok = 0;
  let failed = 0;
  for (const { term, addon } of live) {
    try {
      addon.clearTextureAtlas();
      term.refresh(0, term.rows - 1);
      ok += 1;
    } catch {
      failed += 1;
    }
  }
  void appendAppLog("renderer", "info", {
    renderer: "atlas-sweep",
    reason,
    terminals: live.size,
    ok,
    failed,
  }).catch(() => {});
}

/**
 * 防抖版清扫入口(tab 可见切换用,Terminal.tsx 的 isThisTabActive effect)。
 * trailing ATLAS_SWEEP_DEBOUNCE_MS:窗口内再次调用只重置计时器,窗口过后
 * 才执行一次 clearSharedTextureAtlases。同步入口(30 分钟 interval 兜底、
 * 测试)不受影响,依旧直接调 clearSharedTextureAtlases。
 */
export function scheduleSharedAtlasSweep(reason: string): void {
  if (live.size === 0) return;
  cancelPendingSweep();
  sweepDebounceTimer = window.setTimeout(() => {
    sweepDebounceTimer = null;
    clearSharedTextureAtlases(reason);
  }, ATLAS_SWEEP_DEBOUNCE_MS);
}

/** atlas 溢出冻结 → dispose 全部 webgl addon,xterm 回落 DOM renderer。 */
function onWindowError(ev: ErrorEvent): void {
  if (!OVERFLOW_FREEZE_RE.test(ev.message ?? "")) return;
  const count = live.size;
  for (const { addon } of live) {
    try {
      addon.dispose();
    } catch {
      /* 已 dispose 的 addon 忽略 */
    }
  }
  live.clear();
  // I3 (2026-08-20 review):降级后同样拆除 interval + window error 监听
  // (对齐 registerWebglTerminal「最后一个终端注销后」的 teardown 路径)
  // —— 否则 onWindowError 永久挂在 window 上、30 分钟兜底 interval 对
  // 空注册表空转;下次注册时 startMaintenance 幂等重装。
  maintenanceCleanup?.();
  void appendAppLog("renderer", "warn", {
    renderer: "webgl-overflow-freeze→dom",
    terminals: count,
  }).catch(() => {});
}

function startMaintenance(): void {
  if (maintenanceCleanup) return;
  const timer = window.setInterval(() => {
    clearSharedTextureAtlases("interval-30min");
  }, ATLAS_SWEEP_INTERVAL_MS);
  window.addEventListener("error", onWindowError);
  maintenanceCleanup = () => {
    window.clearInterval(timer);
    window.removeEventListener("error", onWindowError);
    maintenanceCleanup = null;
  };
}

/** 测试用:停掉 interval/listener、取消挂起的防抖清扫并清空注册表。 */
export function __resetAtlasMaintenanceForTests(): void {
  cancelPendingSweep();
  maintenanceCleanup?.();
  live.clear();
}
