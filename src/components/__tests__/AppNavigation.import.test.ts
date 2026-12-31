import { expect, it, vi } from "vitest";

vi.mock("../../lib/peerSync", () => {
  throw new Error("Draft hooks must not initialize peer synchronization");
});

it("loading navigation and draft hooks does not initialize peer synchronization", async () => {
  const navigation = await import("../AppNavigation");
  expect(typeof navigation.useScopedDraft).toBe("function");
});
