import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createTerminalResizeCoordinator, normalizeTerminalSize } from "../terminalResize";

const A = { cols: 45, rows: 41 };
const B = { cols: 43, rows: 30 };
function deferred() {
  let resolve!: () => void;
  let reject!: () => void;
  const promise = new Promise<void>((yes, no) => { resolve = yes; reject = () => no(new Error("IPC")); });
  return { promise, resolve, reject };
}
function setup(send = vi.fn(async (_sid: string, _size: typeof A) => {})) {
  let visible = true;
  const apply = vi.fn();
  const diagnostics = vi.fn();
  const coordinator = createTerminalResizeCoordinator({ apply, send, canCommit: () => visible, onDiagnostic: diagnostics });
  coordinator.bindSession("s1");
  return { coordinator, apply, send, diagnostics, hide: () => { visible = false; }, show: () => { visible = true; } };
}
beforeEach(() => vi.useFakeTimers());
afterEach(() => vi.useRealTimers());

describe("terminal resize coordination", () => {
  it("normalizes both sides identically and rejects unavailable geometry", () => {
    expect(normalizeTerminalSize({ cols: 2.9, rows: 1.2 })).toEqual({ cols: 10, rows: 5 });
    expect(normalizeTerminalSize({ cols: 0, rows: 20 })).toBeNull();
    expect(normalizeTerminalSize({ cols: NaN, rows: 20 })).toBeNull();
  });
  it("does not resize xterm for an intermediate target that returns to the confirmed size", async () => {
    const h = setup(); h.coordinator.request(A); await vi.advanceTimersByTimeAsync(0);
    h.coordinator.request(B);
    expect(h.apply.mock.calls).toEqual([[A]]);
    h.coordinator.request(A); await vi.advanceTimersByTimeAsync(500);
    expect(h.apply.mock.calls).toEqual([[A]]);
    expect(h.send.mock.calls).toEqual([["s1", A]]);
  });
  it("commits only the final settled size on both sides", async () => {
    const h = setup(); h.coordinator.request(A); await vi.advanceTimersByTimeAsync(0);
    h.coordinator.request(B); await vi.advanceTimersByTimeAsync(50);
    h.coordinator.request({ cols: 60, rows: 35 }); await vi.advanceTimersByTimeAsync(250);
    expect(h.apply.mock.calls).toEqual([[A], [{ cols: 60, rows: 35 }]]);
    expect(h.send.mock.calls).toEqual([["s1", A], ["s1", { cols: 60, rows: 35 }]]);
  });
  it("serializes in-flight changes, including a reversal to the old confirmed size", async () => {
    const pending = deferred();
    const send = vi.fn(async (_sid: string, _size: typeof A) => {});
    const h = setup(send); h.coordinator.request(A); await vi.advanceTimersByTimeAsync(0);
    send.mockImplementationOnce(() => pending.promise);
    h.coordinator.request(B); await vi.advanceTimersByTimeAsync(250);
    h.coordinator.request(A); await vi.advanceTimersByTimeAsync(500);
    expect(send).toHaveBeenCalledTimes(2);
    pending.resolve(); await vi.advanceTimersByTimeAsync(300);
    expect(send.mock.calls).toEqual([["s1", A], ["s1", B], ["s1", A]]);
    expect(h.apply.mock.calls.at(-1)).toEqual([A]);
  });
  it("does not treat failure as acknowledgement and retries finitely", async () => {
    const send = vi.fn(async (_sid: string, _size: typeof A): Promise<void> => { throw new Error("IPC"); });
    const h = setup(send); h.coordinator.request(A); await vi.advanceTimersByTimeAsync(2000);
    expect(send).toHaveBeenCalledTimes(4);
    await vi.advanceTimersByTimeAsync(5000); expect(send).toHaveBeenCalledTimes(4);
    send.mockResolvedValue(undefined); h.coordinator.request(A); await vi.advanceTimersByTimeAsync(300);
    expect(send).toHaveBeenCalledTimes(5);
  });
  it("reconciles a reversed target after an uncertain failed resize", async () => {
    const pending = deferred(); const h = setup();
    h.coordinator.request(A); await vi.advanceTimersByTimeAsync(0);
    h.send.mockImplementationOnce(() => pending.promise);
    h.coordinator.request(B); await vi.advanceTimersByTimeAsync(250);
    h.coordinator.request(A); pending.reject(); await vi.advanceTimersByTimeAsync(500);
    expect(h.send.mock.calls.at(-1)).toEqual(["s1", A]);
    expect(h.apply.mock.calls.at(-1)).toEqual([A]);
  });
  it("retries an apply failure without sending an unapplied size", async () => {
    const apply = vi.fn().mockImplementationOnce(() => { throw new Error("layout"); });
    const send = vi.fn(async () => {});
    const coordinator = createTerminalResizeCoordinator({ apply, send, canCommit: () => true });
    coordinator.bindSession("s1");
    coordinator.request(A);
    expect(send).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(100);
    expect(apply).toHaveBeenCalledTimes(2);
    expect(send.mock.calls).toEqual([["s1", A]]);
  });
  it("does not let an outgoing success acknowledge the replacement session", async () => {
    const old = deferred(); const current = deferred();
    const h = setup();
    h.send.mockImplementationOnce(() => old.promise).mockImplementationOnce(() => current.promise);
    h.coordinator.request(A);
    h.coordinator.bindSession("s2"); h.coordinator.request(A);
    old.resolve(); await vi.advanceTimersByTimeAsync(0);
    h.coordinator.request(B); await vi.advanceTimersByTimeAsync(500);
    expect(h.send.mock.calls).toEqual([["s1", A], ["s2", A]]);
    current.resolve(); await vi.advanceTimersByTimeAsync(300);
    expect(h.send.mock.calls.at(-1)).toEqual(["s2", B]);
  });
  it("ignores old-session completion and never retries the outgoing session", async () => {
    const pending = deferred(); const h = setup(); h.send.mockImplementationOnce(() => pending.promise);
    h.coordinator.request(A); h.coordinator.bindSession("s2"); h.coordinator.request(B);
    pending.reject(); await vi.advanceTimersByTimeAsync(2000);
    expect(h.send.mock.calls).toEqual([["s1", A], ["s2", B]]);
    h.coordinator.request(B); await vi.advanceTimersByTimeAsync(500);
    expect(h.send).toHaveBeenCalledTimes(2);
  });
  it("retains hidden targets until a visible measurement wakes them", async () => {
    const h = setup(); h.hide(); h.coordinator.request(A); await vi.advanceTimersByTimeAsync(500);
    expect(h.apply).not.toHaveBeenCalled(); expect(h.send).not.toHaveBeenCalled();
    h.show(); h.coordinator.request(A); await vi.advanceTimersByTimeAsync(0);
    expect(h.send.mock.calls).toEqual([["s1", A]]);
  });
  it("dispose cancels pending changes", async () => {
    const h = setup(); h.coordinator.request(A); await vi.advanceTimersByTimeAsync(0);
    h.coordinator.request(B); h.coordinator.dispose(); await vi.advanceTimersByTimeAsync(2000);
    expect(h.send).toHaveBeenCalledTimes(1);
  });
  it.each(["resolve", "reject"] as const)("dispose ignores late %s", async (completion) => {
    const pending = deferred();
    const h = setup(); h.send.mockImplementationOnce(() => pending.promise);
    h.coordinator.request(A);
    h.coordinator.request(B);
    h.coordinator.dispose();
    const diagnosticsBefore = h.diagnostics.mock.calls.length;
    pending[completion](); await vi.advanceTimersByTimeAsync(2000);
    expect(h.send.mock.calls).toEqual([["s1", A]]);
    expect(h.apply.mock.calls).toEqual([[A]]);
    expect(h.diagnostics).toHaveBeenCalledTimes(diagnosticsBefore);
  });
  it("diagnostics cannot stop resize delivery", async () => {
    const send = vi.fn(async () => {});
    const c = createTerminalResizeCoordinator({ apply: () => {}, send, canCommit: () => true, onDiagnostic: () => { throw new Error("log"); } });
    c.bindSession("s"); c.request(A); await vi.advanceTimersByTimeAsync(0);
    expect(send).toHaveBeenCalledOnce();
  });
});
