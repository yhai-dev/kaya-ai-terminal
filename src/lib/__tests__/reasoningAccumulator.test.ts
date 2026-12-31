import { describe, expect, it } from "vitest";
import { ReasoningAccumulator } from "../reasoningAccumulator";

describe("ReasoningAccumulator", () => {
  it("keeps reasoning chunks grouped by message and joins only when flushed", () => {
    const acc = new ReasoningAccumulator();

    acc.append("mid-a", "alpha");
    acc.append("mid-a", " alpha2");
    acc.append("mid-b", "beta");

    expect(acc.size).toBe(2);
    expect(acc.flush()).toBe("alpha alpha2\nbeta");
  });

  it("ignores empty deltas and omits empty flush output", () => {
    const acc = new ReasoningAccumulator();

    acc.append("mid-a", "");

    expect(acc.size).toBe(0);
    expect(acc.flush()).toBeUndefined();
  });

  it("can be cleared and reused for a later turn", () => {
    const acc = new ReasoningAccumulator();

    acc.append("mid-a", "old turn");
    acc.clear();
    acc.append("mid-b", "new turn");

    expect(acc.size).toBe(1);
    expect(acc.flush()).toBe("new turn");
  });

  // round-114 REV-7: cap at MAX_MESSAGE_IDS, drop oldest (FIFO) on overflow
  it("caps the messageId map at MAX_MESSAGE_IDS and drops the earliest entry on overflow", () => {
    const acc = new ReasoningAccumulator();
    const MAX = 1024;
    // Fill to exactly the cap — every entry should be retained.
    for (let i = 0; i < MAX; i++) {
      acc.append(`mid-${i}`, `chunk-${i}`);
    }
    expect(acc.size).toBe(MAX);

    // One more insertion should drop the earliest (mid-0) and bump
    // mid-0's slot to mid-MAX. mid-MAX-1 should still be present.
    acc.append(`mid-${MAX}`, `chunk-${MAX}`);
    expect(acc.size).toBe(MAX);

    // Probe via size + targeted re-append rather than string-match on
    // the full flush (1024-line output is unreadable in test diffs).
    // The newly-inserted mid-MAX must still be there.
    acc.append(`mid-${MAX}`, "extra-tail");
    expect(acc.size).toBe(MAX); // still capped
    // After flushing once, mid-0 is gone but mid-MAX (with "extra-tail")
    // survives — re-append to mid-0 should be a no-op for size (and
    // mid-0 was evicted, so it'll be re-inserted as a new key, evicting
    // the now-oldest mid-1).
    expect(acc.flush() ?? "").not.toContain("chunk-0");
  });

  it("does not evict on append to an existing key once the cap is reached", () => {
    const acc = new ReasoningAccumulator();
    const MAX = 1024;
    for (let i = 0; i < MAX; i++) {
      acc.append(`mid-${i}`, `chunk-${i}`);
    }
    // Re-append to mid-0 — should NOT trigger eviction (we only
    // evict when inserting a NEW key past the cap; existing-key
    // appends just push more chunks onto the same entry). Map
    // size stays at MAX and mid-0 still exists.
    acc.append("mid-0", "more-0");
    expect(acc.size).toBe(MAX);
    // mid-0's chunks array now contains both "chunk-0" and "more-0";
    // the flush() join is "" (empty string per existing behavior),
    // so the joined text for mid-0 is "chunk-0more-0".
    expect(acc.flush() ?? "").toContain("chunk-0more-0");
  });
});
