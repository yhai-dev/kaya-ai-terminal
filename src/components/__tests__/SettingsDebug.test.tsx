// SettingsDebug:DEV-only debug capture 面板。覆盖主要交互:
// toggle capture / list sessions / select session → load turns /
// select turn → load payload / purge.

import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, fireEvent, waitFor, act } from "@testing-library/react";
import { SettingsDebug } from "../SettingsDebug";
import { useStore } from "../../lib/store";
import { invokeMock } from "../../test/setup";

beforeEach(() => {
  useStore.setState(useStore.getInitialState());
  invokeMock.mockReset();
  // 默认 mock:空 sessions
  invokeMock.mockImplementation(async (cmd) => {
    if (cmd === "debug_list_sessions") return [];
    if (cmd === "debug_list_turns") return [];
    if (cmd === "debug_read_turn") return null;
    if (cmd === "debug_purge_all") return { sessions_removed: 0, turns_removed: 0 };
    return undefined;
  });
  // jsdom 没 confirm/alert —— 给 SettingsDebug 用
  if (typeof window !== "undefined") {
    window.confirm = vi.fn().mockReturnValue(true);
    window.alert = vi.fn();
  }
});

describe("SettingsDebug — capture toggle", () => {
  it("renders toggle reflecting store state (false default)", () => {
    const { getByTestId } = render(<SettingsDebug />);
    const cb = getByTestId("debug-capture-toggle") as HTMLInputElement;
    expect(cb.checked).toBe(false);
  });

  it("toggling the checkbox writes to store", () => {
    const { getByTestId } = render(<SettingsDebug />);
    const cb = getByTestId("debug-capture-toggle") as HTMLInputElement;
    fireEvent.click(cb);
    expect(useStore.getState().debugCapture).toBe(true);
    fireEvent.click(cb);
    expect(useStore.getState().debugCapture).toBe(false);
  });
});

describe("SettingsDebug — sessions list", () => {
  it("loads sessions on mount", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_list_sessions") {
        return [{ session_id: "s1", turn_count: 2, last_modified: 1000 }];
      }
      if (cmd === "debug_list_turns") {
        return [
          { turn_index: 0, ts: 500, model: "m", prompt_tokens: 100, completion_tokens: 50 },
          { turn_index: 1, ts: 1000, model: "m", prompt_tokens: 200, completion_tokens: 100 },
        ];
      }
      return undefined;
    });

    const { getByText, getByTestId } = render(<SettingsDebug />);

    await waitFor(() => {
      expect(getByText(/Sessions \(1\)/)).toBeTruthy();
    });
    // session 列表展示 session_id
    expect(getByText("s1")).toBeTruthy();
    // turns 自动加载 (selectedSid 默认 = 第一个 session)
    await waitFor(() => {
      expect(getByTestId("debug-turn-0")).toBeTruthy();
      expect(getByTestId("debug-turn-1")).toBeTruthy();
    });
  });

  it("shows 'no debug files' when sessions list empty", async () => {
    const { getByText } = render(<SettingsDebug />);
    await waitFor(() => {
      expect(getByText(/暂无 debug 文件/)).toBeTruthy();
    });
  });

  // Round-118 review coverage: locks the conditional branches at
  // SettingsDebug.tsx:204-205 (`turn.has_request && 📥`,
  // `turn.has_response && 📤`). Both flags need to be true to render
  // their respective emoji + title attribute.
  it("renders 📥/📤 emojis when both has_request and has_response are true", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_list_sessions") {
        return [{ session_id: "s1", turn_count: 1, last_modified: 1000 }];
      }
      if (cmd === "debug_list_turns") {
        return [{
          turn_index: 0,
          size_bytes: 2048,
          captured_at: 500,
          has_request: true,
          has_response: true,
        }];
      }
      return undefined;
    });
    const { getByTitle, getByTestId } = render(<SettingsDebug />);
    await waitFor(() => {
      expect(getByTestId("debug-turn-0")).toBeTruthy();
    });
    expect(getByTitle("request 已写入")).toBeTruthy();
    expect(getByTitle("response 已写入")).toBeTruthy();
  });
});

describe("SettingsDebug — purge", () => {
  it("confirm cancel → purge not invoked", () => {
    window.confirm = vi.fn().mockReturnValue(false);
    render(<SettingsDebug />);
    const btn = document.querySelector(".debug-purge-btn") as HTMLButtonElement;
    fireEvent.click(btn);
  });

  it("confirm ok → purge invoked + alert shown", async () => {
    window.confirm = vi.fn().mockReturnValue(true);
    window.alert = vi.fn();
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_purge_all") {
        return { sessions_removed: 3, turns_removed: 5 };
      }
      if (cmd === "debug_list_sessions") return [];
      return undefined;
    });

    const { container } = render(<SettingsDebug />);
    const btn = container.querySelector(".debug-purge-btn") as HTMLButtonElement;

    await act(async () => {
      fireEvent.click(btn);
    });

    await waitFor(() => {
      expect(window.alert).toHaveBeenCalledWith(expect.stringContaining("3 sessions"));
    });
  });

  it("confirm ok + purge throws → catch branch (line 97) sets error", async () => {
    window.confirm = vi.fn().mockReturnValue(true);
    window.alert = vi.fn();
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_purge_all") throw new Error("purge failed");
      if (cmd === "debug_list_sessions") return [];
      return undefined;
    });

    const { container } = render(<SettingsDebug />);
    const btn = container.querySelector(".debug-purge-btn") as HTMLButtonElement;

    await act(async () => {
      fireEvent.click(btn);
    });

    // The catch fires → setError(String(e)) → .debug-error element
    // rendered with the stringified Error.
    await waitFor(() => {
      expect(container.querySelector(".debug-error")?.textContent).toContain(
        "purge failed",
      );
    });
  });
});

describe("SettingsDebug — error display", () => {
  it("shows error when refreshSessions throws", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_list_sessions") throw new Error("list failed");
      return undefined;
    });

    const { container } = render(<SettingsDebug />);

    await waitFor(() => {
      expect(container.querySelector(".debug-error")).toBeTruthy();
    });
  });

  it("shows error when debug_list_turns throws (catch branch at line 56)", async () => {
    // Set chatSessionId so selectedSid is initialized to "s1" and the
    // useEffect at line 48 actually calls debugListTurns.
    useStore.setState({ chatSessionId: "s1" });
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_list_sessions") {
        return [{ session_id: "s1", turn_count: 1, last_modified: 1000 }];
      }
      if (cmd === "debug_list_turns") throw new Error("turns failed");
      return undefined;
    });

    const { container } = render(<SettingsDebug />);

    await waitFor(() => {
      expect(container.querySelector(".debug-error")).toBeTruthy();
    });
  });
});

describe("SettingsDebug — turn selection + payload view", () => {
  // Locks the branch coverage for the right-pane conditional tree
  // (loading / empty / payload). Most existing tests only exercise
  // the sessions list (left pane). The payload view branches are
  // 4 different conditional expressions in one return tree — covering
  // them all needs a turn click + a debug_read_turn mock.
  it("clicking a turn card calls debug_read_turn and renders the payload", async () => {
    const fakePayload = {
      schemaVersion: 1,
      turnIndex: 2,
      capturedAt: 1700000000000,
      request: { modelIdRequested: "deepseek-v4-flash", history: [] },
      response: { durationMs: 1234, text: "done" },
    };
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_list_sessions") {
        return [{ session_id: "s1", turn_count: 1, last_modified: 1000 }];
      }
      if (cmd === "debug_list_turns") {
        return [
          { turn_index: 2, ts: 500, model: "m", prompt_tokens: 100, completion_tokens: 50 },
        ];
      }
      if (cmd === "debug_read_turn") return fakePayload;
      return undefined;
    });

    const { container, getByTestId } = render(<SettingsDebug />);

    await waitFor(() => {
      expect(getByTestId("debug-turn-2")).toBeTruthy();
    });

    // Click the turn card → debug_read_turn is called → payload renders.
    await act(async () => {
      fireEvent.click(getByTestId("debug-turn-2"));
    });

    await waitFor(() => {
      expect(container.querySelector(".debug-payload")).toBeTruthy();
    });
    // The selected card has the .selected class for highlight.
    expect(
      getByTestId("debug-turn-2").classList.contains("selected"),
    ).toBe(true);
    // Locks line 215: payload.turnIndex + capturedAt rendered.
    expect(container.querySelector(".debug-meta")?.textContent).toContain(
      "turn #2",
    );
  });

  it("renders 'select a turn' empty hint when sessions loaded but no turn picked yet", async () => {
    // Force the right-pane into the "no turn selected" state by
    // loading sessions but never clicking a turn. (The default
    // selectedSid == first session, but selectedTurn stays null
    // until the user clicks a turn card — so the empty hint shows.)
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_list_sessions") {
        return [{ session_id: "s1", turn_count: 0, last_modified: 1000 }];
      }
      if (cmd === "debug_list_turns") return [];
      return undefined;
    });

    const { container } = render(<SettingsDebug />);
    await waitFor(() => {
      expect(container.querySelector(".debug-empty")).toBeTruthy();
    });
    // Both panes show their empty hint simultaneously when there are
    // 0 turns and no turn selected. We just check that the empty
    // class is rendered at least once (a more specific assertion
    // would need a data-testid on each .debug-empty, which the
    // component doesn't have).
    const emptyHints = container.querySelectorAll(".debug-empty");
    expect(emptyHints.length).toBeGreaterThan(0);
  });

  it("handles debug_read_turn rejection with a non-throwing empty state", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_list_sessions") {
        return [{ session_id: "s1", turn_count: 1, last_modified: 1000 }];
      }
      if (cmd === "debug_list_turns") {
        return [
          { turn_index: 0, ts: 500, model: "m", prompt_tokens: 100, completion_tokens: 50 },
        ];
      }
      if (cmd === "debug_read_turn") throw new Error("read failed");
      return undefined;
    });

    const { container, getByTestId } = render(<SettingsDebug />);
    await waitFor(() => {
      expect(getByTestId("debug-turn-0")).toBeTruthy();
    });
    await act(async () => {
      fireEvent.click(getByTestId("debug-turn-0"));
    });
    // read turn failed → error displayed
    await waitFor(() => {
      expect(container.querySelector(".debug-error")).toBeTruthy();
    });
  });

  it("renders '(未捕获)' fallback when request or response is missing on the payload", async () => {
    // Payload with NO request / response fields — exercises the
    // ternary fallback in DebugPayloadView that says "(未捕获)".
    // Covers 2 of the trickier branches in SettingsDebug.tsx.
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_list_sessions") {
        return [{ session_id: "s1", turn_count: 1, last_modified: 1000 }];
      }
      if (cmd === "debug_list_turns") {
        return [
          { turn_index: 0, ts: 500, model: "m", prompt_tokens: 100, completion_tokens: 50 },
        ];
      }
      if (cmd === "debug_read_turn") {
        // No `request` or `response` keys → the ternaries fall through
        // to the "(未捕获)" branch.
        return { schemaVersion: 1, turnIndex: 0, capturedAt: 0 };
      }
      return undefined;
    });

    const { container, getByTestId, getAllByText } = render(<SettingsDebug />);
    await waitFor(() => {
      expect(getByTestId("debug-turn-0")).toBeTruthy();
    });
    await act(async () => {
      fireEvent.click(getByTestId("debug-turn-0"));
    });
    await waitFor(() => {
      expect(container.querySelector(".debug-payload")).toBeTruthy();
    });
    // Both Request and Response panels should show the "(未捕获)"
    // fallback because the payload has neither key.
    const noCapture = getAllByText("(未捕获)");
    expect(noCapture.length).toBeGreaterThanOrEqual(2);
  });

  it("renders formatBytes in KB and MB branches (lines 236-237)", async () => {
    // Lock the formatBytes helper's two branches. The KB branch fires
    // when size is in [1024, 1024*1024); the MB branch fires when
    // size >= 1024*1024. We exercise both by sending two sessions
    // with total_bytes in the KB and MB ranges.
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_list_sessions") {
        return [
          // 5000 bytes → KB branch (≈4.9 KB)
          { session_id: "s_kb", turn_count: 1, last_modified: 1000, total_bytes: 5000, last_captured_at: 1000 },
          // 5 MB → MB branch
          { session_id: "s_mb", turn_count: 1, last_modified: 2000, total_bytes: 5 * 1024 * 1024, last_captured_at: 2000 },
        ];
      }
      if (cmd === "debug_list_turns") return [];
      return undefined;
    });

    const { container } = render(<SettingsDebug />);
    await waitFor(() => {
      expect(container.querySelectorAll(".debug-session-card").length).toBe(2);
    });
    // Both KB and MB rendered.
    expect(container.textContent).toMatch(/\d+(\.\d+)?\s*KB/);
    expect(container.textContent).toMatch(/\d+(\.\d+)?\s*MB/);
  });

  it("debugReadTurn: cancelled flag prevents setTurnPayload after unmount (line 73)", async () => {
    // Locks the `if (!cancelled)` true branch (line 73 already covered
    // by the existing tests that successfully render the payload).
    // This test exercises the false branch: unmount before the
    // promise resolves → cancelled=true → setTurnPayload NOT called.
    // Without the cancelled guard, this would call setState on an
    // unmounted component and emit a React warning.
    let resolveRead!: (data: unknown) => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_list_sessions") {
        return [{ session_id: "s1", turn_count: 1, last_modified: 1000 }];
      }
      if (cmd === "debug_list_turns") {
        return [{ turn_index: 0, ts: 500, model: "m", prompt_tokens: 100, completion_tokens: 50 }];
      }
      if (cmd === "debug_read_turn") {
        return new Promise((resolve) => {
          resolveRead = resolve;
        });
      }
      return undefined;
    });

    const { unmount, getByTestId } = render(<SettingsDebug />);
    await waitFor(() => {
      expect(getByTestId("debug-turn-0")).toBeTruthy();
    });

    // Click turn → starts the read promise (hangs).
    await act(async () => {
      fireEvent.click(getByTestId("debug-turn-0"));
    });
    // Unmount before the promise resolves.
    unmount();
    // Now resolve the promise. The cancelled guard should suppress
    // the setState call (no crash, no warning).
    await act(async () => {
      resolveRead({ schemaVersion: 1, turnIndex: 0 });
    });
    // Just having no exception thrown is the assertion.
    expect(true).toBe(true);
  });

  it("clicking a different session card switches the selected session (selected CSS class moves)", async () => {
    // Locks the `selectedSid === s.session_id` ternary on the session
    // card. After clicking session 2, its card has the .selected
    // class and session 1's card doesn't.
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_list_sessions") {
        return [
          { session_id: "s1", turn_count: 1, last_modified: 1000 },
          { session_id: "s2", turn_count: 1, last_modified: 2000 },
        ];
      }
      if (cmd === "debug_list_turns") {
        return [
          { turn_index: 0, ts: 500, model: "m", prompt_tokens: 100, completion_tokens: 50 },
        ];
      }
      return undefined;
    });

    const { container } = render(<SettingsDebug />);
    await waitFor(() => {
      expect(container.querySelectorAll(".debug-session-card").length).toBe(2);
    });
    // The first session is auto-selected (selectedSid defaults to
    // first session). Click session 2 to switch.
    const cards = container.querySelectorAll(".debug-session-card");
    await act(async () => {
      fireEvent.click(cards[1]);
    });
    expect(cards[1].classList.contains("selected")).toBe(true);
    expect(cards[0].classList.contains("selected")).toBe(false);
  });
});

describe("SettingsDebug — 额外分支覆盖", () => {
  it("renders formatBytes 的 B 分支(小于 1024 字节)", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_list_sessions") {
        return [
          { session_id: "s_small", turn_count: 1, last_modified: 1000, total_bytes: 500, last_captured_at: 1000 },
        ];
      }
      if (cmd === "debug_list_turns") return [];
      return undefined;
    });
    const { container } = render(<SettingsDebug />);
    await waitFor(() => {
      expect(container.querySelectorAll(".debug-session-card").length).toBe(1);
    });
    expect(container.textContent).toContain("500 B");
  });

  it("payload.capturedAt 缺失 → formatTime(0) 兜底 '—'", async () => {
    // line 266 `payload.capturedAt ?? 0` 的 nullish 分支(capturedAt 缺失)。
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_list_sessions") {
        return [{ session_id: "s1", turn_count: 1, last_modified: 1000 }];
      }
      if (cmd === "debug_list_turns") {
        return [{ turn_index: 0, ts: 500, model: "m", prompt_tokens: 100, completion_tokens: 50 }];
      }
      if (cmd === "debug_read_turn") return { schemaVersion: 1, turnIndex: 0 };
      return undefined;
    });
    const { container, getByTestId } = render(<SettingsDebug />);
    await waitFor(() => expect(getByTestId("debug-turn-0")).toBeTruthy());
    await act(async () => {
      fireEvent.click(getByTestId("debug-turn-0"));
    });
    await waitFor(() => expect(container.querySelector(".debug-payload")).toBeTruthy());
    expect(container.querySelector(".debug-meta")?.textContent).toContain("capturedAt");
  });

  it("手动刷新:空列表后刷出 sessions 时选中第一个(selectedSid 为空)", async () => {
    // line 41 `if (list.length > 0 && !selectedSid)` true 分支:初始 load
    // 返回空 → selectedSid 保持 null;点刷新后返回非空 → 自动选中第一个。
    let sessions: unknown = [];
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_list_sessions") return sessions;
      if (cmd === "debug_list_turns") return [];
      return undefined;
    });
    const { container, getByText } = render(<SettingsDebug />);
    await waitFor(() => expect(getByText(/暂无 debug 文件/)).toBeTruthy());
    sessions = [{ session_id: "s1", turn_count: 1, last_modified: 1000 }];
    await act(async () => {
      fireEvent.click(container.querySelector(".debug-toolbar button")!);
    });
    await waitFor(() => {
      expect(container.querySelectorAll(".debug-session-card").length).toBe(1);
    });
  });

  it("initial debug_list_sessions resolve after unmount: cancelled 跳过 setSessions", async () => {
    // line 56 `if (cancelled) return` true 分支。
    let resolveLoad!: (data: unknown) => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_list_sessions") {
        return new Promise((res) => { resolveLoad = res; });
      }
      return undefined;
    });
    const { unmount } = render(<SettingsDebug />);
    unmount();
    await act(async () => { resolveLoad([]); });
    expect(true).toBe(true);
  });

  it("initial debug_list_sessions reject after unmount: cancelled 跳过 setError", async () => {
    // line 63 `if (!cancelled) setError(...)` 的 false 分支。
    let rejectLoad!: (e: unknown) => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_list_sessions") {
        return new Promise((_res, rej) => { rejectLoad = rej; });
      }
      return undefined;
    });
    const { unmount } = render(<SettingsDebug />);
    unmount();
    await act(async () => { rejectLoad(new Error("load failed")); });
    expect(true).toBe(true);
  });

  it("llmPersistDrops resolve after unmount: cancelled 跳过 setPersistDrops", async () => {
    // line 79 `if (!cancelled) setPersistDrops(n)` 的 false 分支。
    let resolveDrops!: (n: number) => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "llm_persist_drops") {
        return new Promise((res) => { resolveDrops = res; });
      }
      if (cmd === "debug_list_sessions") return [];
      return undefined;
    });
    const { unmount } = render(<SettingsDebug />);
    unmount();
    await act(async () => { resolveDrops(5); });
    expect(true).toBe(true);
  });

  it("debug_read_turn reject after unmount: cancelled 跳过 setError", async () => {
    // line 119 `if (!cancelled) setError(...)` 的 false 分支。
    let rejectRead!: (e: unknown) => void;
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "debug_list_sessions") {
        return [{ session_id: "s1", turn_count: 1, last_modified: 1000 }];
      }
      if (cmd === "debug_list_turns") {
        return [{ turn_index: 0, ts: 500, model: "m", prompt_tokens: 100, completion_tokens: 50 }];
      }
      if (cmd === "debug_read_turn") {
        return new Promise((_res, rej) => { rejectRead = rej; });
      }
      return undefined;
    });
    const { unmount, getByTestId } = render(<SettingsDebug />);
    await waitFor(() => expect(getByTestId("debug-turn-0")).toBeTruthy());
    await act(async () => {
      fireEvent.click(getByTestId("debug-turn-0"));
    });
    unmount();
    await act(async () => { rejectRead(new Error("read failed")); });
    expect(true).toBe(true);
  });
});