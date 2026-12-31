import { expect, it } from "vitest";
import { ResumeGenerations } from "../resumeGenerations";
it("引用释放后回收；旧代号永不与新操作相等", async () => {
  const generations = new ResumeGenerations(() => false);
  const release = generations.retain("tab");
  const old = generations.get("tab");
  generations.advance("tab", "cancelled");
  expect(generations.size).toBe(1);
  expect(old.invalidatedBy).toBe("cancelled");
  release();
  expect(generations.size).toBe(0);
  const nextRelease = generations.retain("tab");
  expect(generations.isCurrent("tab", old)).toBe(false);
  expect(generations.get("tab")).not.toBe(old);
  nextRelease();
});
it("deferred保活；异常释放引用；reset不复活旧操作", async () => {
  let pending = true;
  const generations = new ResumeGenerations(() => pending);
  await expect(generations.track("tab", async () => { throw new Error("fake"); })).rejects.toThrow("fake");
  expect(generations.size).toBe(1);
  const old = generations.get("tab");
  generations.clear();
  expect(generations.isCurrent("tab", old)).toBe(false);
  pending = false;
  await generations.track("tab", async () => undefined);
  expect(generations.size).toBe(0);
});
