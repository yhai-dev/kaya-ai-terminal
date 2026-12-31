// Round-111: wire-shape tripwires for the 6 new history Tauri wrappers.
// All wrappers must use { args: { ... } } with snake_case field names —
// per CLAUDE.md "Touching the wire format" + the chat_args_rejects_camel_case_payload
// cargo test convention. Breaking the wire shape silently fails to deserialize
// on the Rust side and the user-facing error is "undefined" / silent failure.
import { describe, it, expect } from "vitest";
import { invokeMock } from "../../test/setup";
import {
  readHistory,
  writeHistory,
  copyGlobalHistoryToTab,
  appendTabHistoryToGlobal,
  deleteHistory,
  pruneHistoryOrphans,
  setTabCwd,
} from "../tauri";

describe("history wrappers — wire shape", () => {
  it("readHistory uses { args: { tab_id } } snake_case", async () => {
    await readHistory("tab-1");
    expect(invokeMock).toHaveBeenCalledWith("read_history", {
      args: { tab_id: "tab-1" },
    });
  });

  it("writeHistory uses { args: { tab_id, content } } snake_case", async () => {
    await writeHistory("tab-2", ": 1:0;ls\n");
    expect(invokeMock).toHaveBeenCalledWith("write_history", {
      args: { tab_id: "tab-2", content: ": 1:0;ls\n" },
    });
  });

  it("copyGlobalHistoryToTab uses snake_case tab_id", async () => {
    await copyGlobalHistoryToTab("tab-3");
    expect(invokeMock).toHaveBeenCalledWith("copy_global_to_tab", {
      args: { tab_id: "tab-3" },
    });
  });

  it("appendTabHistoryToGlobal uses snake_case tab_id", async () => {
    await appendTabHistoryToGlobal("tab-4");
    expect(invokeMock).toHaveBeenCalledWith("append_history_to_global", {
      args: { tab_id: "tab-4" },
    });
  });

  it("deleteHistory uses snake_case tab_id", async () => {
    await deleteHistory("tab-5");
    expect(invokeMock).toHaveBeenCalledWith("delete_history", {
      args: { tab_id: "tab-5" },
    });
  });

  // Round-113: boot-time orphan cleanup. Same { args: { ... } } +
  // snake_case convention as the other 6 wrappers.
  it("pruneHistoryOrphans uses { args: { keep_tab_ids, preserve_tab_ids } } snake_case + returns count", async () => {
    // Round-120 self-review F1 fix added `preserve_tab_ids` to the
    // wire shape so the JS side can keep HISTFILEs whose merge
    // failed during closeTab. Default to an empty array when the
    // caller omits the second arg (back-compat — pre-F1 callers
    // that don't track failed merges don't need to send anything).
    invokeMock.mockResolvedValueOnce(3);
    const result = await pruneHistoryOrphans(["tab-1", "tab-2"]);
    expect(invokeMock).toHaveBeenCalledWith("prune_history_orphans", {
      args: { keep_tab_ids: ["tab-1", "tab-2"], preserve_tab_ids: [] },
    });
    expect(result).toBe(3);
  });

  it("pruneHistoryOrphans forwards preserve_tab_ids when supplied (round-120 F1)", async () => {
    invokeMock.mockResolvedValueOnce(1);
    const result = await pruneHistoryOrphans(
      ["tab-keep"],
      ["tab-merge-failed-1", "tab-merge-failed-2"],
    );
    expect(invokeMock).toHaveBeenCalledWith("prune_history_orphans", {
      args: {
        keep_tab_ids: ["tab-keep"],
        preserve_tab_ids: ["tab-merge-failed-1", "tab-merge-failed-2"],
      },
    });
    expect(result).toBe(1);
  });

  it("pruneHistoryOrphans accepts empty keep list (deletes everything on disk)", async () => {
    invokeMock.mockResolvedValueOnce(0);
    const result = await pruneHistoryOrphans([]);
    expect(invokeMock).toHaveBeenCalledWith("prune_history_orphans", {
      args: { keep_tab_ids: [], preserve_tab_ids: [] },
    });
    expect(result).toBe(0);
  });

  it("setTabCwd sends cwd and tab_id in args (2026-08-09: tab_id returns for terminal_read cwd recording)", async () => {
    invokeMock.mockResolvedValueOnce({
      cwd: "/home",
      fell_back: true,
      original_cwd: "/deleted",
    });
    const result = await setTabCwd("/deleted", "tab-1");
    expect(invokeMock).toHaveBeenCalledWith("set_tab_cwd", {
      args: { cwd: "/deleted", tab_id: "tab-1" },
    });
    expect(result.fell_back).toBe(true);
  });

  it("setTabCwd omits tab_id when not given", async () => {
    invokeMock.mockResolvedValueOnce({ cwd: "/x", fell_back: false, original_cwd: "/x" });
    await setTabCwd("/x");
    expect(invokeMock).toHaveBeenCalledWith("set_tab_cwd", {
      args: { cwd: "/x" },
    });
  });

  // 2026-10-04(P2-①):OSC 7 host 上 wire(snake_case 可选字段);
  // 不传时键不存在(老调用方 / Rust None = 不校验)。
  it("setTabCwd passes osc7 host when given, omits it otherwise", async () => {
    invokeMock.mockResolvedValue({ cwd: "/x", fell_back: false, original_cwd: "/x" });
    await setTabCwd("/x", "tab-1", "Jacks-Mac");
    expect(invokeMock).toHaveBeenCalledWith("set_tab_cwd", {
      args: { cwd: "/x", tab_id: "tab-1", host: "Jacks-Mac" },
    });
    await setTabCwd("/y");
    expect(invokeMock).toHaveBeenLastCalledWith("set_tab_cwd", {
      args: { cwd: "/y" },
    });
  });

  // Round-111 review C14 (removed): the pre-review
  // `rejects camelCase tabId` test only compared two literal objects
  // with `not.toEqual`, which passes for any unrelated objects —
  // did not exercise the wire shape. The 6 toHaveBeenCalledWith tests
  // above each lock their own snake_case schema; no decorative
  // tripwire placeholder is needed.
});
