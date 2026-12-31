import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it } from "vitest";
import { AppNavigationContext, useAppNavigationController } from "../AppNavigation";
import { Settings } from "../Settings";
import { UnsavedChangesDialog } from "../UnsavedChangesDialog";
import { AgentsSidebar } from "../AgentsSidebar";
import { __resetAgentsCacheForTests } from "../SettingsAgents";
import { __resetAgentTaskStateForTests } from "../../lib/agentTaskState";
import { resolveDraftLeave } from "../../lib/navigationDrafts";
import { useStore } from "../../lib/store";
import { invokeMock, setTestLocale } from "../../test/setup";
import type { AppLocation, NavigationOrigin } from "../../lib/appNavigation";
import type { AgentInfo } from "../../lib/agents";
import type { ModelProvider } from "../../lib/modelLibrary";
import { __resetRunningAgentsForTests, applyInteractionEvent, getRunningAgent, removeRunningAgent } from "../../lib/runningAgents";
import { __resetPeerSyncForTests, __seedPeerDeviceForTest } from "../../lib/peerSync";

const agent: AgentInfo = {
  id: "claude-code", display_name: "Claude Code", homepage: null, installed: true,
  version: "1.0", install_methods: [], can_uninstall: true, can_update: true,
  detect_command: "claude", extra_commands: [], aliases: [], launch_command: "claude",
  resume_command: "claude --continue", bin_path: "/synthetic/claude",
  runtime_visible: true, repair_available: false,
};
const providers: ModelProvider[] = ["chat-provider", "agent-provider"].map((id) => ({
  id, name: id, chat: null, anthropic: { base_url: "https://example.test/anthropic" },
  openai: { base_url: "https://example.test/v1", wire: "both" },
  models: [{ id: `${id}-model` }, { id: "second-model" }],
}));
const modelTarget: AppLocation = {
  kind: "settings", page: "models", providerId: "agent-provider", modelId: "second-model",
};

function Harness({ initial, origin }: { initial: AppLocation; origin?: NavigationOrigin }) {
  const nav = useAppNavigationController();
  return <AppNavigationContext.Provider value={nav}>
    <button onClick={() => void nav.navigate({ ...initial }, origin)}>Open</button>
    <button onClick={() => void nav.navigate({ ...modelTarget })}>Target</button>
    <button onClick={() => void nav.back()}>Back</button>
    <div data-testid="location">{JSON.stringify(nav.location)}</div>
    <div data-testid="returned-origin">{JSON.stringify(nav.returnOrigin)}</div>
    <AgentsSidebar overlayMode={false} />
    {nav.notice && <p role="status">{nav.notice}</p>}
    {nav.location.kind === "settings" && <Settings location={nav.location} />}
    <UnsavedChangesDialog />
  </AppNavigationContext.Provider>;
}

beforeEach(() => {
  resolveDraftLeave("continue");
  setTestLocale("en");
  __resetAgentsCacheForTests();
  __resetAgentTaskStateForTests();
  __resetRunningAgentsForTests();
  __resetPeerSyncForTests();
  useStore.setState(useStore.getInitialState());
  useStore.setState({ modelLibraryProviders: providers, activeModelId: "chat-provider:chat-provider-model" });
  invokeMock.mockReset();
  invokeMock.mockImplementation(async (cmd, args) => {
    if (cmd === "agents_list") return { agents: [agent], warnings: [] };
    if (cmd === "model_library_list") return providers;
    if (cmd === "model_library_editor_get") {
      const provider = useStore.getState().modelLibraryProviders.find((p) => p.id === (args as { providerId: string }).providerId);
      if (!provider) throw "model_provider_edit_conflict";
      return { provider, revision: "legacy-v2", excluded_model_ids: [] };
    }
    if (cmd === "model_library_overview") return {
      bindings: { "claude-code": { provider_id: "agent-provider", model_id: "second-model", via_gateway: true } },
      key_present: { "agent-provider": true, "chat-provider": true },
    };
    if (cmd === "secret_get") return null;
    if (cmd === "agents_model_config_get") return {
      supported: true, base_url: "https://example.test/v1", model: "chat-provider-model",
      has_api_key: true, config_path: "/synthetic/config", entry_id: "chat-provider",
      model_id: "chat-provider-model", entry_key_present: true, form: "gateway",
      via_gateway: true, drift_conflict: false,
    };
    if (cmd === "agents_tune_get") return { agent_id: agent.id, overall: "none", items: [] };
    return undefined;
  });
});

function seedLocal() {
  useStore.setState({ codingMode: true, agentsSidebarOpen: true });
  useStore.getState().setTerminalTabs([{
    id: "tab_p1", layout: { kind: "leaf", paneId: "p1" },
    panes: { p1: { id: "p1", sessionId: "s1", title: "p1", cwd: "~", hasForeground: false, status: "alive", createdAt: 1 } },
    activePaneId: "p1", createdAt: 1,
  }]);
  applyInteractionEvent({ kind: "busy", tab_id: "p1", agent_id: agent.id, excerpt: "", options: [] });
  return {
    location: { kind: "workspace" }, focusId: "source-agent",
    agent: { kind: "local", paneId: "p1", sessionId: "s1", agentId: agent.id, instanceSeq: getRunningAgent("p1")!.seq },
  } satisfies NavigationOrigin;
}

describe("contextual settings navigation", () => {
  it("opens default settings from the live instance and returns through the same Agent without binding", async () => {
    seedLocal();
    render(<Harness initial={{ kind: "workspace" }} />);
    fireEvent.click(screen.getByTestId("agents-default-settings-p1"));
    fireEvent.click(await screen.findByTestId("agent-model-settings-claude-code"));
    expect(await screen.findByTestId("settings-profile-name")).toHaveValue("agent-provider");
    await act(async () => fireEvent.click(screen.getByTestId("settings-close")));
    expect(await screen.findByTestId("agent-model-settings-claude-code")).toBeVisible();
    await act(async () => fireEvent.click(screen.getByTestId("settings-close")));
    expect(screen.getByTestId("location")).toHaveTextContent('"workspace"');
    expect(screen.getByTestId("returned-origin")).toHaveTextContent('"sessionId":"s1"');
    expect(useStore.getState().agentTarget).toBeNull();
    expect(invokeMock.mock.calls.filter(([cmd]) => /terminal_write|control_grant|agents_model_bind/.test(cmd))).toEqual([]);
  });

  it("saves the provider before returning to its Agent detail", async () => {
    const base = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "model_library_upsert") return { providers, warnings: [] };
      return base(cmd, args);
    });
    render(<Harness initial={modelTarget} origin={{ location: { kind: "settings", page: "agents", agentId: agent.id } }} />);
    await act(async () => fireEvent.click(screen.getByText("Open")));
    fireEvent.change(screen.getByTestId("settings-profile-name"), { target: { value: "renamed" } });
    fireEvent.click(screen.getByTestId("settings-close"));
    await screen.findByRole("alertdialog");
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Save and continue" })));
    expect(await screen.findByTestId("agent-model-settings-claude-code")).toBeVisible();
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "model_library_upsert")).toHaveLength(1);
  });

  it("blocks a vanished provider from saving while retaining its unsaved draft", async () => {
    render(<Harness initial={modelTarget} />);
    await act(async () => fireEvent.click(screen.getByText("Open")));
    fireEvent.change(screen.getByTestId("settings-profile-name"), { target: { value: "unsaved" } });
    act(() => useStore.setState({ modelLibraryProviders: [providers[0]] }));
    expect(screen.getByTestId("settings-profile-name")).toHaveValue("unsaved");
    expect(screen.getByTestId("settings-detail-save")).toBeDisabled();
    expect(screen.getByTestId("model-editor-reload-required")).toHaveTextContent(/removed elsewhere/i);
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "model_library_upsert")).toEqual([]);
  });

  it("returns a missing Agent target to its list with a notice", async () => {
    render(<Harness initial={{ kind: "settings", page: "agents", agentId: "gone" }} />);
    await act(async () => fireEvent.click(screen.getByText("Open")));
    expect(await screen.findByTestId("agent-card-claude-code")).toBeVisible();
    expect(screen.getByRole("status")).toHaveTextContent(/no longer available/i);
  });

  it.each(["session", "instance", "pane"] as const)("rechecks a changed local %s after the dirty dialog", async (change) => {
    const origin = seedLocal();
    render(<Harness initial={modelTarget} origin={origin} />);
    await act(async () => fireEvent.click(screen.getByText("Open")));
    fireEvent.change(screen.getByTestId("settings-profile-name"), { target: { value: "unsaved" } });
    fireEvent.click(screen.getByTestId("settings-close"));
    await screen.findByRole("alertdialog");
    act(() => {
      if (change === "pane") useStore.getState().setTerminalTabs([]);
      if (change === "session") useStore.getState().setTerminalTabs(useStore.getState().terminal.tabs.map((tab) => ({
        ...tab, panes: { p1: { ...tab.panes.p1, sessionId: "s2" } },
      })));
      if (change === "instance") {
        removeRunningAgent("p1");
        applyInteractionEvent({ kind: "busy", tab_id: "p1", agent_id: agent.id, excerpt: "", options: [] });
      }
    });
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Discard changes" })));
    expect(screen.getByTestId("returned-origin")).not.toHaveTextContent("source-agent");
    expect(screen.getByRole("status")).toHaveTextContent(/no longer available/i);
    expect(useStore.getState().agentTarget).toBeNull();
  });

  it.each(["generation", "offline"] as const)("rejects a remote source whose %s changed", async (change) => {
    const peer = {
      device_id: "dev-b",
      device_name: "Test",
      online: true,
      protocol_v: 2,
      incompatible_version: false,
      last_seen_ms: 1,
    };
    __seedPeerDeviceForTest(peer);
    const event = { kind: "busy" as const, tab_id: "remote:dev-b:p1", agent_id: agent.id, excerpt: "", options: [] };
    const source = { deviceId: "dev-b", deviceName: "Test" };
    applyInteractionEvent(event, source, { generation: "123:456" });
    render(<Harness initial={modelTarget} origin={{
      location: { kind: "workspace" }, focusId: "remote-source",
      agent: { kind: "remote", paneId: event.tab_id, deviceId: "dev-b", agentId: agent.id, generation: "123:456" },
    }} />);
    await act(async () => fireEvent.click(screen.getByText("Open")));
    act(() => {
      if (change === "offline") __seedPeerDeviceForTest({ ...peer, online: false });
      else applyInteractionEvent(event, source, { generation: "124:789" });
    });
    await act(async () => fireEvent.click(screen.getByTestId("settings-close")));
    expect(screen.getByTestId("returned-origin")).not.toHaveTextContent("remote-source");
    expect(screen.getByRole("status")).toHaveTextContent(/no longer available/i);
  });

  it("opens the Agent binding rather than the chat provider or stale status and returns to that detail", async () => {
    render(<Harness initial={{ kind: "settings", page: "agents", agentId: agent.id }} />);
    await act(async () => fireEvent.click(screen.getByText("Open")));
    fireEvent.click(await screen.findByTestId("agent-model-settings-claude-code"));
    expect(await screen.findByTestId("settings-profile-name")).toHaveValue("agent-provider");
    await waitFor(() => expect(document.activeElement).toHaveAttribute("data-model-id", "second-model"));
    await act(async () => fireEvent.click(screen.getByTestId("settings-close")));
    expect(await screen.findByTestId("agent-gateway-model-select-claude-code")).toBeVisible();
    expect(screen.queryByTestId("agent-card-claude-code")).toBeNull();
  });

  it("keeps the provider on failed save-and-return, then discards back to the same Agent", async () => {
    const base = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation(async (cmd, args) => {
      if (cmd === "model_library_upsert") throw new Error("synthetic save failure");
      return base(cmd, args);
    });
    render(<Harness initial={modelTarget} origin={{ location: { kind: "settings", page: "agents", agentId: agent.id } }} />);
    await act(async () => fireEvent.click(screen.getByText("Open")));
    fireEvent.change(screen.getByTestId("settings-profile-name"), { target: { value: "unsaved" } });
    fireEvent.click(screen.getByTestId("settings-close"));
    await screen.findByRole("alertdialog");
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Save and continue" })));
    expect(screen.getByTestId("settings-profile-name")).toHaveValue("unsaved");
    fireEvent.click(screen.getByTestId("settings-close"));
    await screen.findByRole("alertdialog");
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Discard changes" })));
    expect(await screen.findByTestId("agent-gateway-model-select-claude-code")).toBeVisible();
  });

  it("consumes repeated identical links and focuses the requested model without resetting edits", async () => {
    render(<Harness initial={modelTarget} />);
    await act(async () => fireEvent.click(screen.getByText("Open")));
    await waitFor(() => expect(document.activeElement).toHaveAttribute("data-model-id", "second-model"));
    fireEvent.click(screen.getByTestId("settings-profile-item-chat-provider"));
    await waitFor(() => expect(screen.getByTestId("settings-profile-name")).toHaveValue("chat-provider"));
    await act(async () => fireEvent.click(screen.getByText("Target")));
    expect(screen.getByTestId("settings-profile-name")).toHaveValue("agent-provider");
    await waitFor(() => expect(document.activeElement).toHaveAttribute("data-model-id", "second-model"));
  });

  it("shows the model list and a notice for a deleted target, not the builtin editor", async () => {
    render(<Harness initial={{ ...modelTarget, providerId: "deleted" }} />);
    await act(async () => fireEvent.click(screen.getByText("Open")));
    expect(screen.getByTestId("settings-profile-item-agent-provider")).toBeVisible();
    expect(screen.getByRole("status")).toHaveTextContent(/no longer available/i);
    expect(screen.queryByTestId("settings-profile-name")).toBeNull();
    expect(screen.queryByTestId("settings-builtin-thinking")).toBeNull();
  });

  it("returns a vanished source to the workspace without carrying a stale focus or recipient", async () => {
    const origin: NavigationOrigin = {
      location: { kind: "workspace" }, focusId: "old-agent", agent: {
        kind: "local", paneId: "gone", sessionId: "gone", agentId: agent.id, instanceSeq: 4,
      },
    };
    render(<Harness initial={{ kind: "settings", page: "shortcuts" }} origin={origin} />);
    await act(async () => fireEvent.click(screen.getByText("Open")));
    await act(async () => fireEvent.click(screen.getByTestId("settings-close")));
    expect(screen.getByTestId("location")).toHaveTextContent('"workspace"');
    expect(screen.getByRole("status")).toHaveTextContent(/no longer available/i);
    expect(invokeMock.mock.calls.filter(([cmd]) => /terminal_write|control_grant|agents_model_bind/.test(cmd))).toEqual([]);
  });
});
