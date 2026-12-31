// 2026-11-12 图片可视解码门控(Task 7 fix round 1,双向语义):
// 每图**恒定一个** IntersectionObserver;enter 挂 <img>/decode,exit 卸载
// <img> 恢复同尺寸轻量占位 —— 解码膨胀(RGBA)有界于可视集,32 MiB 源
// 预算不再被「全部看过一遍」的解码内存绕过。
//
// 口径(fix round 1 改判):
// - observer 生命周期 = 组件挂载期,首次相交**不**自断开;enter/exit
//   双向回调,反复进出不增加 observer/节点(每图恒 1 个)。
// - unmount/dispose 恰好 disconnect 一次(幂等);dispose 后回调不再送达。
// - 无 IntersectionObserver 的环境(旧 WebView / jsdom)= 确定性测试
//   兜底:回调一次 visible=true,不创建 observer,dispose no-op。
// - activeObservers 是纯内存账目计数,供测试断言「挂载中每图一个、
//   unmount 归零」;「不累积」的断言是**计数恒定**,不是必须归零。
//
// RED:当前实现(2026-11-12 首版)是单向门控 —— 首次相交即自断开且
// 永不回调 exit;本文件的 exit 卸载 / 计数恒定 / dispose 后静默等
// 断言对首版全红。

import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import {
  observeImageVisibility,
  imageObserverCountForTests,
  __resetImageObserverCountForTests,
} from "../imageVisibility";

type IOCallback = (entries: { isIntersecting: boolean }[]) => void;

/** 可控 IntersectionObserver stub:记录实例,由测试手动触发 enter/exit。 */
class StubIO {
  static instances: StubIO[] = [];
  callback: IOCallback;
  observed: Element[] = [];
  disconnectCount = 0;

  constructor(cb: IOCallback) {
    this.callback = cb;
    StubIO.instances.push(this);
  }

  observe(el: Element) {
    this.observed.push(el);
  }

  unobserve() {}

  disconnect() {
    this.disconnectCount += 1;
  }

  /** 测试驱动:触发一次可见性回调。 */
  fire(isIntersecting: boolean) {
    this.callback([{ isIntersecting }]);
  }

  fireIntersecting() {
    this.fire(true);
  }
}

beforeEach(() => {
  StubIO.instances = [];
  (globalThis as Record<string, unknown>).IntersectionObserver = StubIO;
});

afterEach(() => {
  delete (globalThis as Record<string, unknown>).IntersectionObserver;
  // 用例异常退出时组件不会 unmount → dispose 不发生,计数会跨用例泄漏
  // (2026-11-15)。afterEach 兜底清零,生产语义不变。
  __resetImageObserverCountForTests();
});

describe("imageVisibility — 双向可视门控(2026-11-12 fix round 1)", () => {
  it("兜底:无 IntersectionObserver 时回调一次 visible=true,不创建 observer", () => {
    delete (globalThis as Record<string, unknown>).IntersectionObserver;
    const onVisibility = vi.fn();
    const el = document.createElement("div");
    const dispose = observeImageVisibility(el, onVisibility);
    expect(onVisibility).toHaveBeenCalledTimes(1);
    expect(onVisibility).toHaveBeenCalledWith(true);
    expect(imageObserverCountForTests()).toBe(0);
    dispose(); // no-op,不报错、计数不变
    expect(imageObserverCountForTests()).toBe(0);
  });

  it("未相交前零回调;enter → true 回调且 observer 存活(不自断开)", () => {
    const onVisibility = vi.fn();
    const el = document.createElement("div");
    const dispose = observeImageVisibility(el, onVisibility);
    expect(StubIO.instances).toHaveLength(1);
    expect(StubIO.instances[0]!.observed[0]).toBe(el);
    expect(onVisibility).not.toHaveBeenCalled();
    StubIO.instances[0]!.fire(true);
    expect(onVisibility).toHaveBeenCalledTimes(1);
    expect(onVisibility).toHaveBeenLastCalledWith(true);
    // 双向门控:enter 后 observer 仍存活(计数 1),不自断开
    expect(StubIO.instances[0]!.disconnectCount).toBe(0);
    expect(imageObserverCountForTests()).toBe(1);
    dispose();
  });

  it("exit → false 回调;反复 enter/exit 多轮计数恒定 1", () => {
    const onVisibility = vi.fn();
    const el = document.createElement("div");
    const dispose = observeImageVisibility(el, onVisibility);
    const io = StubIO.instances[0]!;
    io.fire(true);
    io.fire(false);
    expect(onVisibility).toHaveBeenLastCalledWith(false);
    expect(onVisibility.mock.calls.map((c) => c[0])).toEqual([true, false]);
    // 多轮进出:回调逐轮送达,observer 数量恒定
    io.fire(true);
    io.fire(false);
    io.fire(true);
    io.fire(false);
    expect(onVisibility).toHaveBeenCalledTimes(6);
    expect(StubIO.instances).toHaveLength(1);
    expect(imageObserverCountForTests()).toBe(1);
    dispose();
    expect(imageObserverCountForTests()).toBe(0);
  });

  it("多图各自恒定一个 observer:两图 enter/exit 后计数恒 2", () => {
    const els = Array.from({ length: 2 }, () => document.createElement("div"));
    const disposes = els.map((el) => observeImageVisibility(el, () => {}));
    expect(imageObserverCountForTests()).toBe(2);
    for (const io of StubIO.instances) {
      io.fire(true);
      io.fire(false);
      io.fire(true);
    }
    expect(StubIO.instances).toHaveLength(2);
    expect(imageObserverCountForTests()).toBe(2);
    disposes.forEach((d) => d());
    expect(imageObserverCountForTests()).toBe(0);
  });

  it("dispose:恰好 disconnect 一次、计数归零;重复调用幂等不为负", () => {
    const onVisibility = vi.fn();
    const el = document.createElement("div");
    const dispose = observeImageVisibility(el, onVisibility);
    StubIO.instances[0]!.fire(true);
    dispose();
    dispose(); // 幂等
    expect(StubIO.instances[0]!.disconnectCount).toBe(1);
    expect(imageObserverCountForTests()).toBe(0);
  });

  it("dispose 后回调不再送达(迟到的 IO 事件静默丢弃)", () => {
    const onVisibility = vi.fn();
    const el = document.createElement("div");
    const dispose = observeImageVisibility(el, onVisibility);
    StubIO.instances[0]!.fire(true);
    dispose();
    StubIO.instances[0]!.fire(false); // 迟到事件
    expect(onVisibility).toHaveBeenCalledTimes(1); // 只有 enter 那一次
    expect(imageObserverCountForTests()).toBe(0);
  });

  it("test-only reset 清掉异常退出泄漏的存活计数(生产语义不变)", () => {
    // 模拟用例在 dispose 之前抛错:observer 仍在,计数不会自然归零。
    observeImageVisibility(document.createElement("div"), () => {});
    observeImageVisibility(document.createElement("div"), () => {});
    expect(imageObserverCountForTests()).toBe(2);
    __resetImageObserverCountForTests();
    expect(imageObserverCountForTests()).toBe(0);
  });
});
