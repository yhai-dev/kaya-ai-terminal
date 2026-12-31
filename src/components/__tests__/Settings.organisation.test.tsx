import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { AppNavigationContext, useAppNavigationController } from "../AppNavigation";
import { Settings } from "../Settings";
import { UnsavedChangesDialog } from "../UnsavedChangesDialog";
import { type SettingsPage } from "../../lib/appNavigation";
import { useStore } from "../../lib/store";
import { invokeMock, setTestLocale } from "../../test/setup";
import { reconnectShell } from "../../lib/reconnect";
import { searchSetConfig } from "../../lib/llmClient";
import { resolveDraftLeave } from "../../lib/navigationDrafts";

vi.mock("../../lib/reconnect", () => ({ reconnectShell: vi.fn().mockResolvedValue({ ok: true }) }));
vi.mock("../../lib/llmClient", () => ({
  searchSetConfig: vi.fn().mockResolvedValue(undefined),
  searchTestConnection: vi.fn().mockResolvedValue(undefined),
}));

function Harness({ page }: { page: SettingsPage }) {
  const nav = useAppNavigationController();
  return <AppNavigationContext.Provider value={nav}>
    <button onClick={() => void nav.navigate({ kind: "settings", page })}>Open</button>
    <button onClick={() => void nav.navigate(nav.lastSettings)}>Reopen</button>
    {nav.location.kind === "settings" && <Settings location={nav.location} />}
    <UnsavedChangesDialog />
  </AppNavigationContext.Provider>;
}

async function open(page: SettingsPage) {
  render(<Harness page={page} />);
  await act(async () => fireEvent.click(screen.getByText("Open")));
}

beforeEach(() => {
  resolveDraftLeave("continue");
  setTestLocale("en");
  vi.clearAllMocks();
  invokeMock.mockImplementation(async (cmd) => cmd === "validate_shell_path" ? { ok: true } : undefined);
  vi.mocked(searchSetConfig).mockResolvedValue(undefined);
  useStore.setState({
    shell: { shell: "/bin/zsh", sessionId: "original-session", cwd: "/project" },
    shellAlive: true,
    searchProviders: [],
  });
});

describe("settings organisation and independent save scopes", () => {
  it("opens the requested page immediately and remembers it across reopen", async () => {
    await open("appearance-terminal");
    expect(screen.getByTestId("settings-shell-path")).toBeVisible();
    await act(async () => fireEvent.click(screen.getByTestId("settings-nav-shortcuts")));
    await waitFor(() => expect(screen.getByTestId("settings-nav-shortcuts")).toHaveAttribute("aria-current", "page"));
    // 离开设置面(返回工作区)后重建:lastSettings 仍记住最后访问的页。
    await act(async () => fireEvent.click(screen.getByTestId("settings-close")));
    expect(screen.queryByTestId("settings-nav")).toBeNull();
    await act(async () => fireEvent.click(screen.getByText("Reopen")));
    await waitFor(() => expect(screen.getByTestId("settings-nav-shortcuts")).toHaveAttribute("aria-current", "page"));
  });

  it("searches aliases in either language and restores the complete single navigation", async () => {
    await open("shortcuts");
    const nav = screen.getByTestId("settings-nav");
    expect(nav.querySelectorAll(".settings-nav-group")).toHaveLength(6);
    expect(within(nav).getAllByRole("button")).toHaveLength(17);
    const search = screen.getByRole("searchbox");
    for (const [query, page] of [
      ["代理", "proxy"], ["脱敏", "output-protection"],
      ["默认模型", "agents"], ["记忆", "memory-preferences"],
      ["proxy", "proxy"], ["redaction", "output-protection"],
    ]) {
      fireEvent.change(search, { target: { value: query } });
      expect(screen.getByTestId(`settings-nav-${page}`)).toBeVisible();
    }
    fireEvent.change(search, { target: { value: "nothing-matches-this" } });
    expect(within(nav).queryAllByRole("button")).toHaveLength(0);
    expect(screen.getByTestId("settings-search-empty")).toBeVisible();
    fireEvent.change(search, { target: { value: "" } });
    expect(within(nav).getAllByRole("button")).toHaveLength(17);
  });

  it("keeps the last settings page for the ordinary settings entry", async () => {
    await open("shortcuts");
    await act(async () => fireEvent.click(screen.getByTestId("settings-nav-appearance-terminal")));
    await act(async () => fireEvent.click(screen.getByTestId("settings-close")));
    await act(async () => fireEvent.click(screen.getByText("Reopen")));
    expect(screen.getByTestId("settings-shell-path")).toBeVisible();
  });

  it("saves only the shell path, preserves current session metadata, and reconnects only explicitly", async () => {
    await open("appearance-terminal");
    fireEvent.change(screen.getByTestId("settings-shell-path"), { target: { value: " /bin/bash " } });
    act(() => useStore.getState().setShellConfig({ shell: "/bin/zsh", sessionId: "new-session", cwd: "/new-project" }));
    await act(async () => fireEvent.click(screen.getByTestId("settings-save")));
    expect(useStore.getState().shell).toEqual({ shell: "/bin/bash", sessionId: "new-session", cwd: "/new-project" });
    expect(searchSetConfig).not.toHaveBeenCalled();
    expect(reconnectShell).not.toHaveBeenCalled();
    expect(screen.getByTestId("settings-shell-path")).toBeVisible();
    await act(async () => fireEvent.click(screen.getByTestId("settings-reconnect")));
    expect(reconnectShell).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId("settings-reconnect-msg")).toHaveTextContent("Reconnecting");
  });

  it("retains an invalid shell draft on save-and-leave, with no search writes", async () => {
    invokeMock.mockImplementation(async (cmd) => cmd === "validate_shell_path" ? { ok: false, error: "not_found" } : undefined);
    await open("appearance-terminal");
    fireEvent.change(screen.getByTestId("settings-shell-path"), { target: { value: "/missing" } });
    fireEvent.click(screen.getByTestId("settings-nav-shortcuts"));
    await screen.findByRole("alertdialog");
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Save and continue" })));
    expect(screen.getByTestId("settings-shell-path")).toHaveValue("/missing");
    expect(useStore.getState().shell.shell).toBe("/bin/zsh");
    expect(searchSetConfig).not.toHaveBeenCalled();
    expect(reconnectShell).not.toHaveBeenCalled();
  });

  it("retains search input after a failed keychain write without publishing it to the store", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "secret_set") throw new Error("locked");
      return undefined;
    });
    await open("search");
    fireEvent.change(screen.getByTestId("settings-tavily-api-key"), { target: { value: "synthetic-search-key" } });
    await act(async () => fireEvent.click(screen.getByTestId("settings-save")));
    expect(screen.getByTestId("settings-tavily-api-key")).toHaveValue("synthetic-search-key");
    expect(searchSetConfig).not.toHaveBeenCalled();
    expect(useStore.getState().searchProviders).toEqual([]);
    fireEvent.click(screen.getByTestId("settings-nav-shortcuts"));
    expect(await screen.findByRole("alertdialog")).toBeVisible();
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Discard changes" })));
    await waitFor(() => expect(screen.queryByTestId("settings-tavily-api-key")).toBeNull());
  });

  it("shows the always-on policy without reading memory content", async () => {
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "codex_shared_memory") return {cleanup_pending:false,live:null,read_error:null};
      return undefined;
    });
    await open("memory-preferences");
    expect(await screen.findByTestId("codex-memory-automatic")).toBeVisible();
    expect(screen.queryByTestId("codex-automatic-memory")).toBeNull();
    expect(invokeMock).toHaveBeenCalledWith("codex_shared_memory",{ includeSummary:false });
    expect(invokeMock).not.toHaveBeenCalledWith("codex_shared_memory",{ includeSummary:true });
    expect(invokeMock.mock.calls.filter(([cmd]) => String(cmd).startsWith("memory_"))).toEqual([]);
  });

  it("updates execution controls independently of the model library", async () => {
    await open("execution");
    fireEvent.change(screen.getByTestId("settings-commander-confirm"), { target: { value: "auto" } });
    expect(useStore.getState().commanderConfirmMode).toBe("auto");
    expect(invokeMock.mock.calls.filter(([cmd]) => String(cmd).startsWith("model_library_"))).toEqual([]);
  });
});
