// src/lib/__tests__/webglAtlasMaintenance.test.ts
//
// round-143: WebGL 共享 atlas 乱码 workaround 的单测。
// 根因:xtermjs/xterm.js#6038 —— 多终端共享一张 TextureAtlas,page merge
// 的失效信号是 consume-once,只有一个终端重建模型,其余 tab 拿着过期
// 纹理页坐标画成乱码(buffer 完好,强制重绘即恢复)。修复(#6042/#6043/
// #6055)已随 v1.2.4 升级到 0.20.0-beta.297 + 6.1.0-beta.300 根治;本
// 模块暂留作灰度兜底(beta 通道仍在迭代):全终端 clearTextureAtlas +
// refresh,tab 可见时触发 + 30 分钟兜底 + 溢出冻结检测降级 DOM。
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../tauri", () => ({
  appendAppLog: vi.fn(() => Promise.resolve()),
}));

import { appendAppLog } from "../tauri";
import type { Terminal as XTerm } from "@xterm/xterm";
import type { WebglAddon } from "@xterm/addon-webgl";
import {
  registerWebglTerminal,
  clearSharedTextureAtlases,
  scheduleSharedAtlasSweep,
  ATLAS_SWEEP_INTERVAL_MS,
  ATLAS_SWEEP_DEBOUNCE_MS,
  __resetAtlasMaintenanceForTests,
} from "../webglAtlasMaintenance";

function fakeEntry(rows = 24) {
  const term = { rows, refresh: vi.fn() } as unknown as XTerm;
  const addon = {
    clearTextureAtlas: vi.fn(),
    dispose: vi.fn(),
  } as unknown as WebglAddon;
  return { term, addon };
}

function fireWindowError(message: string): void {
  window.dispatchEvent(new ErrorEvent("error", { message }));
}

describe("webglAtlasMaintenance", () => {
  beforeEach(() => {
    __resetAtlasMaintenanceForTests();
    vi.clearAllMocks();
  });
  afterEach(() => {
    __resetAtlasMaintenanceForTests();
    vi.useRealTimers();
  });

  it("clearSharedTextureAtlases clears every registered addon and refreshes every terminal", () => {
    const a = fakeEntry();
    const b = fakeEntry(40);
    registerWebglTerminal(a.term, a.addon);
    registerWebglTerminal(b.term, b.addon);

    clearSharedTextureAtlases("test");

    // #6014: atlas 共享,只清一个会害其他 tab —— 必须每个都 clear + refresh
    expect(a.addon.clearTextureAtlas).toHaveBeenCalledTimes(1);
    expect(b.addon.clearTextureAtlas).toHaveBeenCalledTimes(1);
    expect(a.term.refresh).toHaveBeenCalledWith(0, 23);
    expect(b.term.refresh).toHaveBeenCalledWith(0, 39);
    expect(appendAppLog).toHaveBeenCalledWith(
      "renderer",
      "info",
      expect.objectContaining({ renderer: "atlas-sweep", reason: "test" }),
    );
  });

  it("unregistered terminals are no longer swept", () => {
    const a = fakeEntry();
    const unregister = registerWebglTerminal(a.term, a.addon);
    unregister();

    clearSharedTextureAtlases("test");

    expect(a.addon.clearTextureAtlas).not.toHaveBeenCalled();
    expect(a.term.refresh).not.toHaveBeenCalled();
  });

  it("a throwing entry does not stop the sweep of the others", () => {
    const bad = fakeEntry();
    (bad.term.refresh as ReturnType<typeof vi.fn>).mockImplementation(() => {
      throw new Error("disposed");
    });
    const good = fakeEntry();
    registerWebglTerminal(bad.term, bad.addon);
    registerWebglTerminal(good.term, good.addon);

    clearSharedTextureAtlases("test");

    expect(good.addon.clearTextureAtlas).toHaveBeenCalledTimes(1);
    expect(good.term.refresh).toHaveBeenCalled();
  });

  it("starts a 30-minute fallback sweep on first registration", () => {
    vi.useFakeTimers();
    const a = fakeEntry();
    registerWebglTerminal(a.term, a.addon);

    vi.advanceTimersByTime(ATLAS_SWEEP_INTERVAL_MS);

    expect(a.addon.clearTextureAtlas).toHaveBeenCalledTimes(1);
  });

  it("startMaintenance is idempotent — one interval no matter how many terminals", () => {
    vi.useFakeTimers();
    const a = fakeEntry();
    const b = fakeEntry();
    registerWebglTerminal(a.term, a.addon);
    registerWebglTerminal(b.term, b.addon);

    vi.advanceTimersByTime(ATLAS_SWEEP_INTERVAL_MS);

    // 每个 addon 恰好被清一次 —— 如果装了两个 interval 就会是两次
    expect(a.addon.clearTextureAtlas).toHaveBeenCalledTimes(1);
    expect(b.addon.clearTextureAtlas).toHaveBeenCalledTimes(1);
  });

  it("atlas overflow error signature disposes all webgl addons (fallback to DOM)", () => {
    const a = fakeEntry();
    const b = fakeEntry();
    registerWebglTerminal(a.term, a.addon);
    registerWebglTerminal(b.term, b.addon);

    fireWindowError("Uncaught TypeError: Cannot read properties of undefined (reading 'version')");

    expect(a.addon.dispose).toHaveBeenCalledTimes(1);
    expect(b.addon.dispose).toHaveBeenCalledTimes(1);
    // 降级后注册表清空,后续 sweep 不再碰已 dispose 的 addon
    clearSharedTextureAtlases("after-downgrade");
    expect(a.addon.clearTextureAtlas).not.toHaveBeenCalled();
    expect(appendAppLog).toHaveBeenCalledWith(
      "renderer",
      "warn",
      expect.objectContaining({ renderer: "webgl-overflow-freeze→dom" }),
    );
  });

  it("溢出降级后 interval + window error 监听被拆除 (I3 review)", () => {
    // I3(2026-08-20 review):onWindowError 降级路径原来漏调
    // maintenanceCleanup —— interval 与 error 监听永久挂着、对空注册表
    // 空转。修复对齐「最后一个终端注销后」的 teardown。
    vi.useFakeTimers();
    const removeListenerSpy = vi.spyOn(window, "removeEventListener");
    const clearIntervalSpy = vi.spyOn(window, "clearInterval");
    const a = fakeEntry();
    registerWebglTerminal(a.term, a.addon);

    fireWindowError("Uncaught TypeError: Cannot read properties of undefined (reading 'version')");

    // maintenanceCleanup 已跑:error 监听移除 + interval 清除
    expect(removeListenerSpy).toHaveBeenCalledWith("error", expect.any(Function));
    expect(clearIntervalSpy).toHaveBeenCalled();

    // 降级后重新注册 → startMaintenance 幂等重装(不再泄漏)
    const b = fakeEntry();
    registerWebglTerminal(b.term, b.addon);
    vi.advanceTimersByTime(ATLAS_SWEEP_INTERVAL_MS);
    expect(b.addon.clearTextureAtlas).toHaveBeenCalledTimes(1);
    removeListenerSpy.mockRestore();
    clearIntervalSpy.mockRestore();
  });

  it("unrelated window errors do NOT trigger the DOM downgrade", () => {
    const a = fakeEntry();
    registerWebglTerminal(a.term, a.addon);

    fireWindowError("Uncaught TypeError: Cannot read properties of undefined (reading 'foo')");
    fireWindowError("ResizeObserver loop completed with undelivered notifications.");

    expect(a.addon.dispose).not.toHaveBeenCalled();
  });

  // ─── 审查修复 Task 5(性能):tab-visible 防抖 + 空注册表 teardown ───

  it("scheduleSharedAtlasSweep 防抖:快速连切合并成一次 trailing 清扫", () => {
    vi.useFakeTimers();
    const a = fakeEntry();
    registerWebglTerminal(a.term, a.addon);

    scheduleSharedAtlasSweep("tab-visible");
    vi.advanceTimersByTime(100);
    // 窗口内第二次调用重置计时器 —— 第一次的挂起被取消
    scheduleSharedAtlasSweep("tab-visible");
    vi.advanceTimersByTime(100);
    expect(a.addon.clearTextureAtlas).not.toHaveBeenCalled();
    // 距第二次调用满 200ms → trailing 执行一次
    vi.advanceTimersByTime(ATLAS_SWEEP_DEBOUNCE_MS - 100);
    expect(a.addon.clearTextureAtlas).toHaveBeenCalledTimes(1);
  });

  it("scheduleSharedAtlasSweep 在无存活终端时不调度", () => {
    vi.useFakeTimers();
    scheduleSharedAtlasSweep("tab-visible");
    vi.advanceTimersByTime(ATLAS_SWEEP_DEBOUNCE_MS * 2);
    expect(appendAppLog).not.toHaveBeenCalled();
  });

  it("最后一个终端注销后 interval + window error 监听被拆除", () => {
    vi.useFakeTimers();
    const removeListenerSpy = vi.spyOn(window, "removeEventListener");
    const clearIntervalSpy = vi.spyOn(window, "clearInterval");
    const a = fakeEntry();
    const unregister = registerWebglTerminal(a.term, a.addon);

    unregister();

    expect(removeListenerSpy).toHaveBeenCalledWith("error", expect.any(Function));
    expect(clearIntervalSpy).toHaveBeenCalled();
    removeListenerSpy.mockRestore();
    clearIntervalSpy.mockRestore();
  });

  it("还有存活终端时不拆除(只删自己那条)", () => {
    vi.useFakeTimers();
    const a = fakeEntry();
    const b = fakeEntry();
    const unA = registerWebglTerminal(a.term, a.addon);
    registerWebglTerminal(b.term, b.addon);

    unA();
    vi.advanceTimersByTime(ATLAS_SWEEP_INTERVAL_MS);

    // interval 还在,b 被兜底清扫一次
    expect(b.addon.clearTextureAtlas).toHaveBeenCalledTimes(1);
    expect(a.addon.clearTextureAtlas).not.toHaveBeenCalled();
  });

  it("teardown 后重新注册 → startMaintenance 幂等重装", () => {
    vi.useFakeTimers();
    const a = fakeEntry();
    const unA = registerWebglTerminal(a.term, a.addon);
    unA(); // live 空 → teardown

    const b = fakeEntry();
    registerWebglTerminal(b.term, b.addon);
    vi.advanceTimersByTime(ATLAS_SWEEP_INTERVAL_MS);
    expect(b.addon.clearTextureAtlas).toHaveBeenCalledTimes(1);
  });

  it("teardown 时取消挂起的防抖清扫", () => {
    vi.useFakeTimers();
    const a = fakeEntry();
    const unregister = registerWebglTerminal(a.term, a.addon);
    scheduleSharedAtlasSweep("tab-visible");

    unregister(); // live 空 → teardown + 取消挂起
    vi.advanceTimersByTime(ATLAS_SWEEP_DEBOUNCE_MS * 2);

    expect(a.addon.clearTextureAtlas).not.toHaveBeenCalled();
  });
});
