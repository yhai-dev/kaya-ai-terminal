// 2026-10-11(v3.0.9):pty 写入失败节流日志。
// 背景:writeToShell 失败(如 session_disconnected)此前被
// Terminal.tsx 的 `.catch(() => {})` 静默吞掉 —— 用户报告
// 「敲什么都没反应」时现场零痕迹。现在按 pane 节流落 warn 级
// app_log;payload 只含 metadata(pane_id / chars / error),
// 绝不记击键内容(同 writeToPty input-diag 的隐私契约)。
import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { invokeMock } from "../../test/setup";
import {
  getWriteFailureThrottleState,
  isWriteDomainBusy,
  noteWriteToShellFailure,
  noteWriteToShellSettled,
  notifyWriteDomainBusy,
  writeDomainBusyMessageKey,
  writeDomainBusyRecovery,
  WRITE_DOMAIN_BUSY_CODE,
  WRITE_FAILURE_LOG_INTERVAL_MS,
  WRITE_SETTLED_TAG,
  __resetWriteFailureLogForTests,
} from "../writeFailureLog";
import {
  WRITE_DOMAIN_BUSY_ISOLATED_CODE,
  WRITE_DOMAIN_BUSY_RETRY_CODE,
} from "../userInputDelivery";
import { subscribeToasts, clearAllToasts } from "../toast";

describe("writeFailureLog", () => {
  beforeEach(() => {
    __resetWriteFailureLogForTests();
    clearAllToasts();
  });

  it("logs first failure per pane with metadata only", () => {
    noteWriteToShellFailure("pane-1", 3, new Error("session_disconnected"));
    expect(invokeMock).toHaveBeenCalledWith("app_log_append", {
      args: {
        tag: "pty-write-failed",
        level: "warn",
        payload: {
          pane_id: "pane-1",
          chars: 3,
          error: "Error: session_disconnected",
        },
      },
    });
  });

  it("throttles repeat failures within the interval, logs again after", () => {
    let t = 1_000_000;
    __resetWriteFailureLogForTests(() => t);
    noteWriteToShellFailure("pane-1", 1, "session_disconnected");
    noteWriteToShellFailure("pane-1", 1, "session_disconnected");
    expect(invokeMock).toHaveBeenCalledTimes(1);
    t += 61_000;
    noteWriteToShellFailure("pane-1", 1, "session_disconnected");
    expect(invokeMock).toHaveBeenCalledTimes(2);
  });

  it("throttles per pane independently", () => {
    noteWriteToShellFailure("pane-1", 1, "x");
    noteWriteToShellFailure("pane-2", 1, "x");
    expect(invokeMock).toHaveBeenCalledTimes(2);
  });

  it("exposes active 60s throttle window state per pane without extra log writes", () => {
    let t = 1_000_000;
    __resetWriteFailureLogForTests(() => t);
    expect(WRITE_FAILURE_LOG_INTERVAL_MS).toBe(60_000);
    expect(getWriteFailureThrottleState("pane-1")).toEqual({
      throttled: false,
      windowMs: 60_000,
      remainingMs: 0,
      lastLoggedAt: null,
    });

    noteWriteToShellFailure("pane-1", 2, "session_disconnected");
    expect(getWriteFailureThrottleState("pane-1")).toEqual({
      throttled: true,
      windowMs: 60_000,
      remainingMs: 60_000,
      lastLoggedAt: 1_000_000,
    });

    t += 25_000;
    noteWriteToShellFailure("pane-1", 1, "session_disconnected");
    expect(invokeMock).toHaveBeenCalledTimes(1);
    expect(getWriteFailureThrottleState("pane-1")).toEqual({
      throttled: true,
      windowMs: 60_000,
      remainingMs: 35_000,
      lastLoggedAt: 1_000_000,
    });
    expect(getWriteFailureThrottleState("pane-2").throttled).toBe(false);

    t += 35_000;
    expect(getWriteFailureThrottleState("pane-1")).toEqual({
      throttled: false,
      windowMs: 60_000,
      remainingMs: 0,
      lastLoggedAt: 1_000_000,
    });
  });
});

// 2026-10-30(review I2):「写域被占」这一拍按键**未送达** —— 此前
// 只落 app_log,用户看到的是「敲了键完全没反应」(与终端卡死无法区分)。
describe("writeFailureLog · 写域被占的可见提示", () => {
  beforeEach(() => {
    __resetWriteFailureLogForTests();
    clearAllToasts();
  });

  it("按稳定错误码前缀识别写域被占,其它失败不误判", () => {
    expect(
      isWriteDomainBusy("write_domain_busy:终端正忙(其它写操作在途),请稍后重试"),
    ).toBe(true);
    expect(isWriteDomainBusy(new Error("write_domain_busy:终端正忙"))).toBe(true);
    expect(isWriteDomainBusy("session_disconnected")).toBe(false);
    expect(isWriteDomainBusy("write stdin failed: broken pipe")).toBe(false);
    // Channel可只回完整码；相近的其他错误名仍不能误判。
    expect(isWriteDomainBusy("write_domain_busy_other")).toBe(false);
  });

  it("写域被占时给出可见提示(同文案去重,持续失败时提示留在屏上)", () => {
    const seen: Array<{ kind: string; text: string }> = [];
    const unsubscribe = subscribeToasts((list) => {
      seen.length = 0;
      list.forEach((t) => seen.push({ kind: t.kind, text: t.text }));
    });
    try {
      notifyWriteDomainBusy("终端正忙");
      expect(seen).toEqual([{ kind: "warning", text: "终端正忙" }]);
      // 连续失败:同 kind + 同文案 → 同一条 toast,不刷屏。
      notifyWriteDomainBusy("终端正忙");
      expect(seen).toHaveLength(1);
    } finally {
      unsubscribe();
    }
  });

  // 跨语言 tripwire:稳定错误码两侧必须同字面量 —— 前端按它区分
  // 「写域被占」与「PTY 断了」,漂移会让可见提示失效(退化成静默丢弃)。
  it("稳定错误码与 Rust 侧常量同字面量", () => {
    const rust = readFileSync(
      resolve(__dirname, "../../../src-tauri/src/pty_tauri.rs"),
      "utf8",
    );
    expect(rust).toContain(`"${WRITE_DOMAIN_BUSY_CODE}"`);
  });
});

it("recognizes fixed Channel busy code without a human-text suffix", () => {
  expect(isWriteDomainBusy("write_domain_busy")).toBe(true);
  expect(isWriteDomainBusy("write_domain_busyness")).toBe(false);
});

// 2026-11-17(review C1):`input-diag` 在 writeToShell **调用之前**落盘 ——
// 它只证明「按键走到了发送路径」,不证明写完成。保存后输入检查需要 pane
// 精确的**写结算**证据,所以新增 DEV-only 正向诊断:只有 writeToShell 的
// promise **resolve 之后**才记一条 `input-settled`(metadata only)。
describe("writeFailureLog · 写入结算正向诊断(DEV-only)", () => {
  afterEach(() => {
    vi.unstubAllEnvs();
  });

  it("结算成功只记 metadata(pane_id / chars / ok)", () => {
    noteWriteToShellSettled("pane-1", 1);
    expect(invokeMock).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith("app_log_append", {
      args: {
        tag: WRITE_SETTLED_TAG,
        level: "info",
        payload: { pane_id: "pane-1", chars: 1, ok: true },
      },
    });
  });

  it("结算成功可携带 source 与 inputDiagSeq 元数据，仍不含击键正文", () => {
    noteWriteToShellSettled("pane-1", 3, "direct_ui", 42);
    expect(invokeMock).toHaveBeenCalledTimes(1);
    expect(invokeMock).toHaveBeenCalledWith("app_log_append", {
      args: {
        tag: WRITE_SETTLED_TAG,
        level: "info",
        payload: {
          pane_id: "pane-1",
          chars: 3,
          ok: true,
          source: "direct_ui",
          input_diag_seq: 42,
        },
      },
    });
  });

  it("不在 DEV 构建时零写入", () => {
    vi.stubEnv("DEV", false);
    noteWriteToShellSettled("pane-1", 1, "direct_ui", 7);
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("tag 是固定短码(不含正文)", () => {
    expect(WRITE_SETTLED_TAG).toBe("input-settled");
  });
});

// 2026-11-16(#187):同一条 `write_domain_busy` 覆盖两种恢复路径 ——
// 已确认前台换实例的干净拒绝(未隔离,可直接重试)与真正隔离(需要独立
// 人工 Ctrl+C)。Rust 在 Channel 回包里给出可选 `quarantine` 位,wrapper
// 把它映射成稳定后缀;旧后端缺这一位时保持既有保守文案(两种解释都写),
// 错误码与输入隔离行为都不变。
describe("writeFailureLog · 写域忙的两种恢复路径", () => {
  beforeEach(() => {
    __resetWriteFailureLogForTests();
    clearAllToasts();
  });

  it("按 wire 的 quarantine 位给出准确文案键,缺字段保持保守文案", () => {
    // 干净拒绝:可直接重试。
    expect(writeDomainBusyMessageKey(WRITE_DOMAIN_BUSY_RETRY_CODE)).toBe("writeDomainRetry");
    // 真正隔离:必须独立手动 Ctrl+C。
    expect(writeDomainBusyMessageKey(WRITE_DOMAIN_BUSY_ISOLATED_CODE)).toBe("writeDomainQuarantined");
    // 旧后端 / 无判决点(字段缺席):既有混合文案。
    expect(writeDomainBusyMessageKey(WRITE_DOMAIN_BUSY_CODE)).toBe("writeDomainBusy");
    expect(
      writeDomainBusyMessageKey("write_domain_busy:终端正忙(其它写操作在途),请稍后重试"),
    ).toBe("writeDomainBusy");
    // Error 形态与字符串形态同判。
    expect(writeDomainBusyMessageKey(new Error(WRITE_DOMAIN_BUSY_ISOLATED_CODE))).toBe(
      "writeDomainQuarantined",
    );
  });

  it("两种后缀都仍被识别为写域忙,且互不串档", () => {
    for (const text of [WRITE_DOMAIN_BUSY_RETRY_CODE, WRITE_DOMAIN_BUSY_ISOLATED_CODE]) {
      expect(isWriteDomainBusy(text)).toBe(true);
    }
    expect(writeDomainBusyRecovery(WRITE_DOMAIN_BUSY_RETRY_CODE)).toBe("retry");
    expect(writeDomainBusyRecovery(WRITE_DOMAIN_BUSY_ISOLATED_CODE)).toBe("ctrl-c");
    expect(writeDomainBusyRecovery(WRITE_DOMAIN_BUSY_CODE)).toBe("unknown");
  });

  it("非写域忙错误不落进任何恢复路径", () => {
    expect(writeDomainBusyRecovery("session_disconnected")).toBe("unknown");
    expect(writeDomainBusyRecovery(new Error("write stdin failed: broken pipe"))).toBe("unknown");
    expect(writeDomainBusyRecovery("write_domain_busy_other")).toBe("unknown");
  });

  // 单源(tripwire):基础码与两种恢复后缀只在 `writeDomainCodes.ts` 里
  // 声明一次;wire 包装与呈现层各自重复字面量,迟早漂移成两套码。
  it("写域忙错误码只有一个声明处(writeDomainCodes.ts)", () => {
    const source = (file: string): string =>
      readFileSync(resolve(__dirname, `../${file}`), "utf8");
    expect(source("writeDomainCodes.ts")).toContain('"write_domain_busy"');
    for (const file of ["writeFailureLog.ts", "userInputDelivery.ts"]) {
      expect(source(file)).not.toContain('"write_domain_busy"');
    }
  });
});
