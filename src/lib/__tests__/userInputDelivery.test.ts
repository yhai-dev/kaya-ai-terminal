import { beforeEach, describe, expect, it, vi } from "vitest";
import { invokeMock } from "../../test/setup";
import { writeTerminalReply, writeToShell } from "../tauri";
import {
  WRITE_DOMAIN_BUSY_ISOLATED_CODE,
  WRITE_DOMAIN_BUSY_RETRY_CODE,
} from "../userInputDelivery";
import { WRITE_DOMAIN_BUSY_CODE, isWriteDomainBusy } from "../writeFailureLog";

type Sent = { args: { session_id: string; data: string; input_sequence: string; manual_cancel?: boolean }; completion: { onmessage: (value: unknown) => void } };
const sent = (): Sent => invokeMock.mock.calls.at(-1)![1] as Sent;
function reply(call: Sent, code = "written", high = call.args.input_sequence, quarantine?: boolean) {
  call.completion.onmessage({ code, high_water: high, ...(quarantine === undefined ? {} : { quarantine }) });
}

beforeEach(() => { sessionStorage.clear(); invokeMock.mockResolvedValue(undefined); });
describe("user input accepted vs actually delivered", () => {
  it("binds an AGY query reply to the regular FIFO, retaining the original identity", async () => {
    const query = { generation: "11:22", query_id: "4" };
    const terminalReply = writeTerminalReply("agy-owner", "\x1b]7501;?\x1b\\", query);
    const pending = sent();
    expect(pending.args).toMatchObject({
      session_id: "agy-owner",
      data: "\x1b]7501;?\x1b\\",
      input_sequence: "0",
      terminal_report: true,
      input_source: "xterm_reply",
      agy_query: query,
    });
    const manual = writeToShell("agy-owner", "a");
    expect(sent().args.input_sequence).toBe("1");
    reply(sent());
    reply(pending);
    await Promise.all([terminalReply, manual]);
  });
  it("registers sequence before await and only resolves after actual completion", async () => {
    let done = false;
    const first = writeToShell("order", "a").then(() => { done = true; });
    const a = sent();
    const second = writeToShell("order", "b");
    const b = sent();
    await Promise.resolve(); await Promise.resolve();
    expect(done).toBe(false);
    expect(a.args.input_sequence).toBe("0");
    expect(b.args.input_sequence).toBe("1");
    reply(b); reply(a); await Promise.all([first, second]);
    reply(a, "write_domain_busy"); // duplicate cannot settle again
    expect(done).toBe(true);
  });
  it("accepts early completion and rejects failed admission/late reply exactly once", async () => {
    invokeMock.mockImplementationOnce(async (_cmd, args) => { reply(args as Sent); });
    await writeToShell("early", "x");
    invokeMock.mockRejectedValueOnce("session_disconnected");
    const failed = writeToShell("closed", "x");
    const call = sent();
    await expect(failed).rejects.toBe("session_disconnected");
    reply(call); // inert after failure
  });
  it("persists only metadata before invoke and survives reload with same PTY", async () => {
    const first = writeToShell("reload", "private-input"); const a = sent();
    expect(sessionStorage.getItem("kaya.pty.input-sequences.v1")).not.toContain("private-input");
    reply(a); await first;
    vi.resetModules();
    const fresh = await import("../tauri");
    const next = fresh.writeToShell("reload", "b");
    expect(sent().args.input_sequence).toBe("1"); reply(sent()); await next;
  });
  it("uses backend high-water only for explicit cancel after metadata loss", async () => {
    const first = writeToShell("lost", "a"); const old = sent();
    reply(old, "write_domain_busy", "9007199254740993");
    await expect(first).rejects.toContain("write_domain_busy");
    const ordinary = writeToShell("lost", "\r"); const next = sent();
    expect(BigInt(next.args.input_sequence)).toBeLessThan(9007199254740993n);
    reply(next, "write_domain_busy", "9007199254740993"); await expect(ordinary).rejects.toContain("write_domain_busy");
    const cancel = writeToShell("lost", "\x03", true); const recovered = sent();
    expect(recovered.args.input_sequence).toBe("9007199254740994"); reply(recovered); await cancel;
  });
  it("rejects absent completion at 50s and ignores later callback", async () => {
    vi.useFakeTimers();
    try {
      const pending = writeToShell("timeout", "x"); const call = sent();
      const rejected = expect(pending).rejects.toContain("write_domain_busy");
      await vi.advanceTimersByTimeAsync(50000); await rejected; reply(call);
    } finally { vi.useRealTimers(); }
  });
  it("uses the actual SDK indexed Channel wire and bounds metadata without input content", async () => {
    const internal = (window as unknown as { __TAURI_INTERNALS__: { transformCallback: (fn: (data: unknown) => void) => number } }).__TAURI_INTERNALS__;
    const captured: Array<(data: unknown) => void> = [];
    const original = internal.transformCallback;
    vi.spyOn(internal, "transformCallback").mockImplementation((fn) => { captured.push(fn); return original(fn); });
    for (let i = 0; i < 140; i++) {
      const done = writeToShell(`bounded-${i}`, "secret-never-stored");
      const call = sent() as Sent & { completion: { toJSON(): string } };
      expect(call.completion.toJSON()).toMatch(/^__CHANNEL__:[0-9]+$/);
      captured.at(-1)!({ index: 0, message: { code: "written", high_water: call.args.input_sequence } });
      captured.at(-1)!({ index: 1, end: true });
      await done;
    }
    const saved = sessionStorage.getItem("kaya.pty.input-sequences.v1")!;
    expect(JSON.parse(saved)).toHaveLength(128);
    expect(saved).not.toContain("secret-never-stored");
  });
  it("storage failure remains recoverable through an explicit cancel hint", async () => {
    vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => { throw new Error("denied"); });
    const input = writeToShell("storage-denied", "x");
    reply(sent(), "write_domain_busy", "500");
    await expect(input).rejects.toContain("write_domain_busy");
    const cancel = writeToShell("storage-denied", "\x03", true);
    expect(sent().args.input_sequence).toBe("501"); reply(sent()); await cancel;
  });

  // 2026-11-16(#187):同一条 busy code 的两种恢复路径由回包里的可选
  // quarantine 位区分。缺这一位(旧后端)= 既有裸码,前端保留保守文案;
  // 码本身不变,拒绝仍是字符串(isWriteDomainBusy 的前缀匹配照旧)。
  it("maps the optional quarantine flag to the two recovery paths", async () => {
    const clean = writeToShell("clean", "x");
    reply(sent(), "write_domain_busy", sent().args.input_sequence, false);
    const cleanError = await clean.then(() => null, (e: unknown) => e);
    expect(cleanError).toBe(WRITE_DOMAIN_BUSY_RETRY_CODE);
    expect(isWriteDomainBusy(cleanError)).toBe(true);

    const isolated = writeToShell("isolated", "x");
    reply(sent(), "write_domain_busy", sent().args.input_sequence, true);
    const isolatedError = await isolated.then(() => null, (e: unknown) => e);
    expect(isolatedError).toBe(WRITE_DOMAIN_BUSY_ISOLATED_CODE);
    expect(isWriteDomainBusy(isolatedError)).toBe(true);

    // 旧后端没有该字段:仍是裸码(保守文案),不猜恢复路径。
    const legacy = writeToShell("legacy", "x");
    reply(sent(), "write_domain_busy");
    await expect(legacy).rejects.toBe(WRITE_DOMAIN_BUSY_CODE);
  });

});
