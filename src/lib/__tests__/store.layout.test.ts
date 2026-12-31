// store v21 layout fields — defaults + persistence + v20→v21 migration.
// Spec: docs/superpowers/specs/2026-07-06-collapsible-panes-design.md §Persistence.

import { describe, it, expect, beforeEach } from "vitest";
import { useStore } from "../store";

describe("store v21 layout fields", () => {
  beforeEach(() => {
    // Reset to defaults between tests by clearing localStorage
    // and re-importing the store fresh. We use the same trick as
    // store.test.ts: directly mutate the persisted shape via
    // useStore.setState + useStore.persist.clearStorage.
    localStorage.clear();
    useStore.setState({
      viewMode: "split",
      lastActivePane: "chat",
    });
  });

  it("viewMode default is split", () => {
    expect(useStore.getState().viewMode).toBe("split");
  });

  it("lastActivePane default is chat", () => {
    expect(useStore.getState().lastActivePane).toBe("chat");
  });

  it("setViewMode updates state", () => {
    useStore.getState().setViewMode("chat-focused");
    expect(useStore.getState().viewMode).toBe("chat-focused");
    useStore.getState().setViewMode("terminal-focused");
    expect(useStore.getState().viewMode).toBe("terminal-focused");
    useStore.getState().setViewMode("split");
    expect(useStore.getState().viewMode).toBe("split");
  });

  it("setLastActivePane updates state", () => {
    useStore.getState().setLastActivePane("terminal");
    expect(useStore.getState().lastActivePane).toBe("terminal");
    useStore.getState().setLastActivePane("chat");
    expect(useStore.getState().lastActivePane).toBe("chat");
  });

  it("viewMode and lastActivePane are in partialize output", () => {
    // zustand v5: no flush() — verify via partialize directly.
    // Mirror pattern from store.test.ts line 755.
    const partialize = useStore.persist.getOptions().partialize!;
    useStore.getState().setViewMode("terminal-focused");
    useStore.getState().setLastActivePane("terminal");
    const persisted = partialize(useStore.getState()) as Record<string, unknown>;
    expect(persisted.viewMode).toBe("terminal-focused");
    expect(persisted.lastActivePane).toBe("terminal");
  });

  it("v20 → v21 migration uses default viewMode/lastActivePane (migrate fn)", () => {
    // Test the migrate function directly via getOptions — avoids
    // rehydrate() timeout in zustand v5.
    const migrate = (state: unknown) =>
      (useStore as unknown as {
        persist: { getOptions: () => { migrate: (s: unknown, v: number) => unknown } };
      }).persist.getOptions().migrate(state, 20) as { viewMode?: string; lastActivePane?: string; llm?: unknown; chatSessionId?: string };

    const v20State = {
      llm: { model: "deepseek-v4-flash", reasoningModel: "deepseek-v4-flash" },
      shell: { sessionId: null, shell: "/bin/zsh", cwd: "~/.kaya" },
      scrubLevel: "aggressive",
      chatSessionId: "s_abcdef01",
      // Include a message so v14's orphan-drop logic doesn't fire
      // (v21 migrate body is a no-op; other fields pass through as-is).
      messages: [{ id: "m1", role: "user", content: "hello", createdAt: 1 }],
    };
    const migrated = migrate(v20State);
    // Defaults: split / chat (migrate body is a no-op — spread picks up store defaults)
    expect(migrated.viewMode).toBe("split");
    expect(migrated.lastActivePane).toBe("chat");
    // Existing fields preserved
    expect((migrated.llm as Record<string, unknown>).model).toBe("deepseek-v4-flash");
    expect(migrated.chatSessionId).toBe("s_abcdef01");
  });
});
