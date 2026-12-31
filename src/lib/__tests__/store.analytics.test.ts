import { describe, it, expect } from "vitest";
import { useStore } from "../store";

// migrate 调用模式照 store.panes.test.ts:143-148
const migrate = (state: unknown, version: number) =>
  (
    useStore as unknown as {
      persist: { getOptions: () => { migrate: (s: unknown, v: number) => unknown } };
    }
  ).persist.getOptions().migrate(state, version) as { analyticsEnabled?: boolean };

describe("store v42 analyticsEnabled", () => {
  it("v41 payload 缺 analyticsEnabled → 默认 true(路线 A 默认开)", () => {
    const migrated = migrate({ terminal: { tabs: [], activeTabId: "" } }, 41);
    expect(migrated.analyticsEnabled).toBe(true);
  });

  it("v41 payload 显式 false → 保留 false(用户关过)", () => {
    const migrated = migrate({ analyticsEnabled: false }, 41);
    expect(migrated.analyticsEnabled).toBe(false);
  });

  it("create 初始值为 true 且 setter 可用", () => {
    expect(useStore.getState().analyticsEnabled).toBe(true);
    useStore.getState().setAnalyticsEnabled(false);
    expect(useStore.getState().analyticsEnabled).toBe(false);
    useStore.getState().setAnalyticsEnabled(true);
  });
});
