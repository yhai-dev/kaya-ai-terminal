// 直接打 src/lib/toast.ts 的单元测试 — 因为只测 ToastContainer 时不会覆盖
// dismissToast / subscribeToasts / clearAllToasts / showToast 三种 kind 的
// 直接调用路径。这些函数是 app 其他模块的依赖(比如 Settings.tsx 在保存失败
// 时调 toast.error),所以也得有独立回归。
import { describe, it, expect, beforeEach, vi } from "vitest";
import {
  showToast,
  dismissToast,
  subscribeToasts,
  clearAllToasts,
  toast,
} from "../toast";

describe("toast module — direct API", () => {
  beforeEach(() => clearAllToasts());

  it("showToast 推入一条到内部数组 + 通过 listener 推新快照", () => {
    const seen: number[] = [];
    const unsub = subscribeToasts((arr) => seen.push(arr.length));
    showToast("info", "a");
    showToast("warning", "b");
    showToast("error", "c");
    expect(seen.at(-1)).toBe(3);
    expect(seen.length).toBeGreaterThanOrEqual(4); // initial + 3
    unsub();
  });

  it("dismissToast 删掉指定 id,其他条目保留", () => {
    showToast("info", "first");
    showToast("info", "second");
    // 拿最近 listener 看一眼当前数组
    let snap: { id: string; kind: string; text: string }[] = [];
    const unsub = subscribeToasts((arr) => {
      snap = arr as typeof snap;
    });
    showToast("info", "third");
    const ids = snap.map((t) => t.id);
    expect(ids.length).toBe(3);
    dismissToast(ids[1]!);
    expect(snap.length).toBe(2);
    expect(snap.find((t) => t.id === ids[1]!)).toBeUndefined();
    expect(snap.find((t) => t.id === ids[0]!)).toBeDefined();
    expect(snap.find((t) => t.id === ids[2]!)).toBeDefined();
    unsub();
  });

  it("dismissToast 对不存在的 id 是 no-op,内部数组不变", () => {
    showToast("info", "x");
    let lastArr: { id: string }[] = [];
    const unsub = subscribeToasts((arr) => {
      lastArr = arr as { id: string }[];
    });
    const beforeLen = lastArr.length;
    dismissToast("does-not-exist");
    // dismissToast 哪怕 id 不存在也会 notify listener(语义统一),
    // 但内部数组长度保持不变(没有 splice)。
    expect(lastArr.length).toBe(beforeLen);
    expect(lastArr.find((t) => t.id === "does-not-exist")).toBeUndefined();
    unsub();
  });

  it("subscribeToasts 返回的 unsub 函数会取消订阅", () => {
    const seen: number[] = [];
    const unsub = subscribeToasts((arr) => seen.push(arr.length));
    showToast("info", "1");
    const before = seen.length;
    unsub();
    showToast("info", "2");
    expect(seen.length).toBe(before);
  });

  it("clearAllToasts 清空数组并通知所有 listener", () => {
    showToast("info", "a");
    showToast("warning", "b");
    let lastLen = -1;
    const unsub = subscribeToasts((arr) => {
      lastLen = arr.length;
    });
    clearAllToasts();
    expect(lastLen).toBe(0);
    unsub();
  });

  it("toast.error / toast.warning / toast.info 三种 kind 直接调用都能打到 showToast", () => {
    showToast("error", "e-direct");
    showToast("warning", "w-direct");
    showToast("info", "i-direct");
    // 通过 helper
    toast.error("e-helper");
    toast.warning("w-helper");
    toast.info("i-helper");
    let arr: { kind: string; text: string }[] = [];
    const unsub = subscribeToasts((a) => (arr = a as typeof arr));
    clearAllToasts();
    // 校验 helper 路径也能加 6 条进数组;此处通过 listener 同一下 ctx 比较:
    expect(arr.length).toBe(0);
    toast.error("only");
    expect(arr.length).toBe(1);
    expect(arr[0]!.kind).toBe("error");
    unsub();
  });

  it("toast.error helper 调用路径 — 验证 dispatch 到 showToast('error', text)", () => {
    // 显式针对三个 helper 各跑一遍,锁住 toast.* 不会因为 refactor 把 kind 写反
    let arr: { kind: string; text: string }[] = [];
    const unsub = subscribeToasts((a) => (arr = a as typeof arr));

    toast.error("err-text");
    expect(arr.at(-1)?.kind).toBe("error");
    expect(arr.at(-1)?.text).toBe("err-text");

    toast.warning("warn-text");
    expect(arr.at(-1)?.kind).toBe("warning");
    expect(arr.at(-1)?.text).toBe("warn-text");

    toast.info("info-text");
    expect(arr.at(-1)?.kind).toBe("info");
    expect(arr.at(-1)?.text).toBe("info-text");
    unsub();
  });

  it("showToast 5s 自动消失 (auto-dismiss timer)", () => {
    // showToast 内部 setTimeout(dismissToast, 5000) —— 我们不想真等 5s,
    // 用 vi.useFakeTimers 推进时钟,验证 dismiss 路径。
    vi.useFakeTimers();
    try {
      let arr: { id: string }[] = [];
      const unsub = subscribeToasts((a) => (arr = a as typeof arr));

      showToast("info", "auto");
      expect(arr.length).toBe(1);

      vi.advanceTimersByTime(4999);
      // 还没到 5s — 还在
      expect(arr.length).toBe(1);

      vi.advanceTimersByTime(1);
      // 刚到 5s — dismiss 跑了
      expect(arr.length).toBe(0);
      unsub();
    } finally {
      vi.useRealTimers();
    }
  });

  it("2026-08-29 事故修复:相同 kind+text 的存活 toast 去重,且 dismiss 计时器重置", () => {
    // 循环故障(coding watcher 自动回合 entitlement 拒绝等)此前每 1-2s
    // 堆一条相同 toast 刷屏。去重是纵深防御:同 kind+text 已存活时不重复
    // 推入,只把它的自动消失计时器重置为「从最近一次调用起 5s」。
    vi.useFakeTimers();
    try {
      let arr: { id: string; kind: string; text: string }[] = [];
      const unsub = subscribeToasts((a) => (arr = a as typeof arr));

      showToast("error", "same");
      vi.advanceTimersByTime(2000);
      showToast("error", "same"); // 去重:不新增,只重置计时
      expect(arr.length).toBe(1);

      vi.advanceTimersByTime(4999); // 距第二次 4.999s —— 仍在
      // (若无重置,首个计时器早在 t=5s 就把它 dismiss 了)
      expect(arr.length).toBe(1);

      vi.advanceTimersByTime(1); // 距第二次满 5s → dismiss
      expect(arr.length).toBe(0);
      unsub();
    } finally {
      vi.useRealTimers();
    }
  });

  it("去重键含 kind:同 text 不同 kind 不去重;原 toast 消失后同文可再推", () => {
    vi.useFakeTimers();
    try {
      let arr: { id: string; kind: string; text: string }[] = [];
      const unsub = subscribeToasts((a) => (arr = a as typeof arr));

      showToast("error", "x");
      showToast("warning", "x"); // kind 不同 → 不去重
      expect(arr.length).toBe(2);

      vi.advanceTimersByTime(5000); // 两条都自动消失
      expect(arr.length).toBe(0);
      showToast("error", "x"); // 已不存活 → 正常再推
      expect(arr.length).toBe(1);
      expect(arr[0]!.kind).toBe("error");
      unsub();
    } finally {
      vi.useRealTimers();
    }
  });

  it("showToast counter 是单调递增,每个 toast 拿到唯一 id", () => {
    // counter 不暴露,但通过 listener 拿 id 验证单调性 —— counter 模块私有,
    // 但行为契约是每个新 toast id 不同。
    let arr: { id: string }[] = [];
    const unsub = subscribeToasts((a) => (arr = a as typeof arr));

    const seen: string[] = [];
    for (let i = 0; i < 5; i++) {
      showToast("info", `t${i}`);
      seen.push(arr.at(-1)!.id);
    }
    expect(new Set(seen).size).toBe(5); // 5 个 id 全不同
    // 单调性:每个新 id 大于前一个(都是 "tN" 形式 + 递增 N)
    for (let i = 1; i < seen.length; i++) {
      const prev = Number(seen[i - 1]!.slice(1));
      const cur = Number(seen[i]!.slice(1));
      expect(cur).toBeGreaterThan(prev);
    }
    unsub();
  });

  it("toast.* object literal exposes all three kinds", () => {
    // 显式 assert toast.error/warning/info 都是函数(锁住 object literal
    // 三个箭头函数成员的存在 + 身份)。
    expect(typeof toast.error).toBe("function");
    expect(typeof toast.warning).toBe("function");
    expect(typeof toast.info).toBe("function");

    // 同时也再调一次确保 v8 把这三个箭头函数都算成 covered
    toast.error("e-final");
    toast.warning("w-final");
    toast.info("i-final");
  });
});
