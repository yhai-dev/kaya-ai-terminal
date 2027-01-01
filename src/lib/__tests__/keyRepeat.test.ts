// src/lib/__tests__/keyRepeat.test.ts — KeyRepeatManager 单元测试
//
// 背景:WKWebView (Tauri 2 / macOS) 不把 OS-level key repeat frames 转发
// 到 page(长按 j 只落地第一个 keydown,见 commit 012487e / caf94ef 的
// 调查记录,同类问题:MicrosoftEdge/WebView2Feedback#4810)。
// KeyRepeatManager 在 JS 层合成 macOS 硬件 repeat 节奏:
// 500ms 初始延迟 + 33ms tick(30Hz),keyup / blur / compositionstart 停止。

import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { KeyRepeatManager, createKeyRepeatManager } from "../keyRepeat";

// 平台形态 stub(idiom 同 platform.test.ts):detectOsFlavor 优先读
// process.platform,每次调用现查,stub 即生效。
const origPlatform = Object.getOwnPropertyDescriptor(process, "platform")!;
function stubPlatform(value: string) {
  Object.defineProperty(process, "platform", { value, configurable: true });
}

describe("KeyRepeatManager", () => {
  let writes: string[];
  let manager: KeyRepeatManager;

  beforeEach(() => {
    vi.useFakeTimers();
    writes = [];
    manager = new KeyRepeatManager({ write: (k) => writes.push(k) });
  });

  afterEach(() => {
    manager.stopAll();
    vi.useRealTimers();
  });

  it("单点(500ms 内松开)→ 0 个幽灵字符", () => {
    manager.start("j");
    vi.advanceTimersByTime(499);
    manager.stop("j");
    vi.advanceTimersByTime(2000);
    expect(writes).toEqual([]);
  });

  it("长按 → 500ms 首次补写,之后 33ms 节奏连写", () => {
    manager.start("j");
    vi.advanceTimersByTime(499);
    expect(writes).toEqual([]); // 初始延迟未到,不写
    vi.advanceTimersByTime(1); // T=500ms:initial
    expect(writes).toEqual(["j"]);
    vi.advanceTimersByTime(33); // T=533ms:第一次 interval tick
    expect(writes).toEqual(["j", "j"]);
    vi.advanceTimersByTime(99); // 再 3 tick
    expect(writes).toEqual(["j", "j", "j", "j", "j"]);
  });

  it("keyup(stop)在 interval 启动后 → 立即停止后续写入", () => {
    manager.start("j");
    vi.advanceTimersByTime(500 + 66); // initial + 2 tick
    expect(writes).toHaveLength(3);
    manager.stop("j");
    vi.advanceTimersByTime(1000);
    expect(writes).toHaveLength(3);
  });

  it("stopAll 清掉所有 held 键", () => {
    manager.start("j");
    manager.start("k"); // start 新键会停掉旧键(见下面的 OS 语义测试)
    expect(manager.heldCount).toBe(1);
    manager.stopAll();
    expect(manager.heldCount).toBe(0);
    vi.advanceTimersByTime(2000);
    expect(writes).toEqual([]);
  });

  it("同一个键重复 start 是幂等的(不起双 timer)", () => {
    manager.start("j");
    manager.start("j");
    vi.advanceTimersByTime(500 + 33);
    expect(writes).toEqual(["j", "j"]); // 而不是 4 个
    expect(manager.heldCount).toBe(1);
  });

  it("按新键停掉旧键的 repeat(OS 只 repeat 最后按下的键)", () => {
    manager.start("j");
    vi.advanceTimersByTime(300);
    manager.start("k"); // j 还没松就按了 k
    expect(manager.isHeld("j")).toBe(false);
    expect(manager.isHeld("k")).toBe(true);
    vi.advanceTimersByTime(500 + 66);
    expect(writes).toEqual(["k", "k", "k"]); // 只有 k 在 repeat
  });

  it("isHeld 反映 held 状态", () => {
    expect(manager.isHeld("j")).toBe(false);
    manager.start("j");
    expect(manager.isHeld("j")).toBe(true);
    manager.stop("j");
    expect(manager.isHeld("j")).toBe(false);
  });

  it("stop 未 held 的键是 no-op", () => {
    expect(() => manager.stop("x")).not.toThrow();
  });

  it("Shift 先松:keyup 的 e.key 变小写也能停掉 repeat(CHANGE 打 A runaway bug)", () => {
    // 真机 bug(2026-08-13 用户报告):输入 CHANGE 时 Shift+A 的 keydown
    // e.key === "A" 启动 repeat;用户先松 Shift 再松 A,keyup 的
    // e.key === "a",stop("a") 匹配不上 → interval 永不停,30Hz 写 "A"。
    // 修复:用 e.code(物理键码,不受 Shift 影响)做 held 标识。
    manager.start("A", "KeyA");
    vi.advanceTimersByTime(500 + 33); // initial + 1 tick,repeat 已开始
    expect(writes).toEqual(["A", "A"]);
    manager.stop("a", "KeyA"); // Shift 已松,keyup e.key 是小写
    expect(manager.heldCount).toBe(0);
    vi.advanceTimersByTime(2000);
    expect(writes).toEqual(["A", "A"]); // 不再追加
  });

  it("Shift+数字键:e.key 从符号变回数字也能停(!→ 1)", () => {
    // 同族 case:keydown 时 e.key === "!",keyup 时 Shift 已松 e.key === "1"。
    // toLowerCase 类的大小写归一化修不了这种,只有 e.code 标识能修。
    manager.start("!", "Digit1");
    vi.advanceTimersByTime(500 + 33);
    expect(writes).toEqual(["!", "!"]);
    manager.stop("1", "Digit1");
    expect(manager.heldCount).toBe(0);
    vi.advanceTimersByTime(2000);
    expect(writes).toEqual(["!", "!"]);
  });

  it("不传 code 时退化为 e.key 标识(向后兼容)", () => {
    manager.start("j");
    vi.advanceTimersByTime(500);
    manager.stop("j");
    expect(manager.heldCount).toBe(0);
  });

  it("keyup 无 e.code(虚拟键盘/IME 路径)时 miss 兜底 stopAll,不 runaway", () => {
    // e.code 恒为空的场景(虚拟键盘等):start 以 key 为标识("A"),
    // 先松 Shift 后 keyup 的 key 是 "a" → 主匹配 miss;stop 的空 code
    // 兜底必须全清,否则老 bug 原样复活(review round 补强)。
    manager.start("A"); // 虚拟键盘:keydown 也没有 e.code
    vi.advanceTimersByTime(500 + 33);
    expect(writes).toEqual(["A", "A"]);
    manager.stop("a"); // 先松 Shift,keyup 的 key 变小写
    expect(manager.heldCount).toBe(0);
    vi.advanceTimersByTime(2000);
    expect(writes).toEqual(["A", "A"]);
  });

  it("支持自定义节奏(测试 / 未来对齐系统设置)", () => {
    const fast = new KeyRepeatManager({
      write: (k) => writes.push(k),
      initialDelayMs: 100,
      tickMs: 10,
    });
    fast.start("h");
    vi.advanceTimersByTime(100 + 30);
    expect(writes).toEqual(["h", "h", "h", "h"]);
    fast.stopAll();
  });

  it("write 回调内同步调用 stopAll 不得泄漏 setInterval(重入竞态回归)", () => {
    const selfStopping = new KeyRepeatManager({
      write: (k) => {
        writes.push(k);
        selfStopping.stopAll();
      },
    });
    selfStopping.start("r", "KeyR");
    vi.advanceTimersByTime(500); // initial tick 触发并在 write 内 stopAll
    expect(writes).toEqual(["r"]);
    expect(selfStopping.heldCount).toBe(0);
    expect(vi.getTimerCount()).toBe(0); // 不得泄漏残留 setInterval
    vi.advanceTimersByTime(2000); // 不得有泄漏的 interval 持续写入
    expect(writes).toEqual(["r"]);
    expect(selfStopping.heldCount).toBe(0);
  });

  it("不对称缺失 e.code(start 无 code、stop 带 code)仍能停止 repeat", () => {
    manager.start("r", "");
    vi.advanceTimersByTime(500 + 33);
    expect(writes).toEqual(["r", "r"]);
    manager.stop("r", "KeyR");
    expect(manager.heldCount).toBe(0);
    vi.advanceTimersByTime(2000);
    expect(writes).toEqual(["r", "r"]);
  });
});

// ─── createKeyRepeatManager 平台门控(Windows 移植 Phase 3b)────────────
// WebView2(Chromium)原生转发 key repeat,合成器必须整个不装,
// 否则原生 repeat + 合成 repeat 双写。

describe("createKeyRepeatManager 平台门控", () => {
  let writes: string[];

  beforeEach(() => {
    vi.useFakeTimers();
    writes = [];
  });

  afterEach(() => {
    vi.useRealTimers();
    Object.defineProperty(process, "platform", origPlatform);
  });

  it("macOS → 真实 KeyRepeatManager(合成 repeat 照常工作)", () => {
    stubPlatform("darwin");
    const m = createKeyRepeatManager({ write: (k) => writes.push(k) });
    m.start("j", "KeyJ");
    expect(m.isHeld("j", "KeyJ")).toBe(true);
    vi.advanceTimersByTime(500 + 33);
    expect(writes).toEqual(["j", "j"]);
    m.stopAll();
  });

  it("非 macOS → no-op:不建 timer、不写 PTY、isHeld 恒 false", () => {
    stubPlatform("win32");
    const m = createKeyRepeatManager({ write: (k) => writes.push(k) });
    m.start("j", "KeyJ");
    expect(m.isHeld("j", "KeyJ")).toBe(false);
    expect(m.heldCount).toBe(0);
    // 推进远超 initialDelay + 多个 tick 的时间,仍然零写入
    vi.advanceTimersByTime(5000);
    expect(writes).toEqual([]);
    // stop / stopAll 也是安全 no-op
    expect(() => {
      m.stop("j", "KeyJ");
      m.stopAll();
    }).not.toThrow();
    expect(m.heldCount).toBe(0);
  });
});
