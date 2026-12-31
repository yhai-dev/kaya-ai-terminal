import { describe, it, expect, beforeEach } from "vitest";
import { renderHook } from "@testing-library/react";
import { useStore } from "../store";
import { useTerminalTabs } from "../terminalTabs";
import { invokeMock } from "../../test/setup";

type StorePersist = {
  persist: { getOptions: () => { partialize: (s: unknown) => Record<string, unknown> } };
};

beforeEach(() => {
  useStore.setState(useStore.getInitialState());
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
});

describe("createTab initialCommand", () => {
  it("stores initialCommand on the new tab when provided", async () => {
    const { result } = renderHook(() => useTerminalTabs());
    const tab = await result.current.createTab({ initialCommand: "claude" });
    const stored = useStore.getState().terminal.tabs.find((t) => t.id === tab.id);
    expect(stored?.initialCommand).toBe("claude");
    const pane = stored?.panes[stored?.activePaneId ?? ""];
    expect(pane?.status).toBe("pending");
  });

  it("leaves initialCommand undefined for plain tabs", async () => {
    const { result } = renderHook(() => useTerminalTabs());
    const tab = await result.current.createTab();
    const stored = useStore.getState().terminal.tabs.find((t) => t.id === tab.id);
    expect(stored?.initialCommand).toBeUndefined();
  });

  it("partialize never persists initialCommand", async () => {
    const { result } = renderHook(() => useTerminalTabs());
    await result.current.createTab({ initialCommand: "opencode" });
    const partialize = (useStore as unknown as StorePersist).persist.getOptions().partialize;
    const persisted = partialize(useStore.getState()) as {
      terminal: { tabs: Array<Record<string, unknown>> };
    };
    for (const t of persisted.terminal.tabs) {
      expect("initialCommand" in t).toBe(false);
    }
  });
});
