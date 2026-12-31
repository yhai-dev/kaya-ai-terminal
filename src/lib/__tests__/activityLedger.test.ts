import { beforeEach, describe, expect, it } from "vitest";
import {
  LEDGER_MAX_ENTRIES, __resetActivityLedgerForTests,
  clearPaneLedger, ledgerEntries, recordActivity,
} from "../activityLedger";

describe("activityLedger", () => {
  beforeEach(() => __resetActivityLedgerForTests());

  it("追加并按 pane 隔离;空白 excerpt 不记", () => {
    recordActivity("p1", "busy", "  编译中  ");
    recordActivity("p1", "idle", "done");
    recordActivity("p2", "busy", "other");
    recordActivity("p1", "busy", "   ");
    const e = ledgerEntries("p1");
    expect(e.map((x) => x.excerpt)).toEqual(["编译中", "done"]);
    expect(e[0]!.kind).toBe("busy");
    expect(e[0]!.ts).toBeGreaterThan(0);
    expect(ledgerEntries("p2")).toHaveLength(1);
    expect(ledgerEntries("p3")).toEqual([]);
  });

  it("滚动窗口:超过 LEDGER_MAX_ENTRIES 丢弃最旧", () => {
    for (let i = 0; i < LEDGER_MAX_ENTRIES + 5; i++) {
      recordActivity("p1", "busy", `e${i}`);
    }
    const e = ledgerEntries("p1");
    expect(e).toHaveLength(LEDGER_MAX_ENTRIES);
    expect(e[0]!.excerpt).toBe("e5");
  });

  it("clearPaneLedger 只清指定 pane", () => {
    recordActivity("p1", "busy", "a");
    recordActivity("p2", "busy", "b");
    clearPaneLedger("p1");
    expect(ledgerEntries("p1")).toEqual([]);
    expect(ledgerEntries("p2")).toHaveLength(1);
  });
});
