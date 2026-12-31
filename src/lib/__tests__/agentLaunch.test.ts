import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { invokeMock } from "../../test/setup";
import { useStore, type TerminalTab } from "../store";
import { claimInitialAgentLaunch, deliverInitialAgentLaunch, launchInNewTab, type AgentLaunchTabOptions } from "../agentLaunch";

beforeEach(() => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "performance"] });
  useStore.setState(useStore.getInitialState());
});
afterEach(async () => {
  useStore.getState().setTerminalTabs([]);
  await vi.advanceTimersByTimeAsync(61_000);
  vi.useRealTimers();
});

describe("catalog launch preflight", () => {
  it("only aborts preflight, never a replacement reservation or a committed launch", async () => {
    const old = new AbortController(), next = new AbortController();
    const { create } = fixtures();
    let settle!: (v: unknown) => void;
    invokeMock.mockReturnValueOnce(new Promise(resolve => { settle = resolve; }));
    const pending = launchInNewTab("codex", create, undefined, old.signal);
    old.abort();
    expect(await launchInNewTab("codex", create, undefined, old.signal)).toEqual({ state: "cancelled" });
    expect(await launchInNewTab("codex", create, undefined, next.signal)).toMatchObject({ state: "queued" });
    next.abort();
    expect(await launchInNewTab("codex", create)).toEqual({ state: "cancelled" });
    settle({ agents: [{ id: "codex", installed: true, launch_readiness: "ready", launch_command: "codex" }] });
    expect(await pending).toEqual({ state: "cancelled" });
    expect(await launchInNewTab("codex", create)).toEqual({ state: "cancelled" });
    expect(create).toHaveBeenCalledTimes(1);
  });

  it("ignores runtime visibility when the actual command is not on PATH", async () => {
    invokeMock.mockResolvedValue({ agents: [{ id: "codex", installed: true, runtime_visible: true,
      launch_readiness: "not_on_runtime_path", launch_command: "cx --profile kaya" }] });
    const create = vi.fn<() => Promise<TerminalTab>>();
    expect(await launchInNewTab("codex", create)).toEqual({ state: "unavailable", reason: "not_on_runtime_path" });
    expect(create).not.toHaveBeenCalled();
  });

  it("reserves before asynchronous detection and queues only a fresh catalog command", async () => {
    let finish!: (value: unknown) => void;
    invokeMock.mockImplementation((cmd) => cmd === "agents_list"
      ? new Promise((resolve) => { finish = resolve; }) : Promise.resolve(undefined));
    const create = vi.fn(async () => ({ id: "t", activePaneId: "p" }) as TerminalTab);
    const first = launchInNewTab("codex", create, "/fixture");
    expect(await launchInNewTab("codex", create)).toEqual({ state: "cancelled" });
    finish({ agents: [{ id: "codex", installed: true, launch_readiness: "ready", launch_command: "cx --profile kaya" }] });
    expect(await first).toEqual({ state: "queued", tabId: "t", paneId: "p" });
    expect(create).toHaveBeenCalledTimes(1);
    expect(create).toHaveBeenCalledWith({ cwd: "/fixture", initialAgentLaunch: {
      agentId: "codex", attemptId: expect.any(String), command: "cx --profile kaya",
    } });
  });
});

function fixtures(observations: (args: Record<string, string>) => unknown = () => ({ state: "unknown" })) {
  const defaultInvoke = invokeMock.getMockImplementation();
  let n = 0;
  invokeMock.mockImplementation(async (cmd, args) => {
    if (cmd === "agents_list") return { agents: [{ id: "codex", installed: true, launch_readiness: "ready", launch_command: "codex --profile kaya" }] };
    if (cmd === "agent_launch_observation") return observations(args as Record<string, string>);
    return defaultInvoke?.(cmd, args);
  });
  const create = vi.fn(async (options: AgentLaunchTabOptions) => {
    const paneId = `p${++n}`;
    const tab = {
      id: `t${n}`, activePaneId: paneId, initialAgentLaunch: options.initialAgentLaunch,
      panes: { [paneId]: { id: paneId, sessionId: "", status: "pending" } },
    } as TerminalTab;
    const store = useStore.getState();
    store.setTerminalTabs([...store.terminal.tabs, tab]);
    return tab;
  });
  const attach = (tabId: string, paneId: string, sessionId: string) => {
    const store = useStore.getState();
    store.setTerminalTabs(store.terminal.tabs.map((tab) => tab.id !== tabId ? tab : {
      ...tab, panes: { ...tab.panes, [paneId]: { ...tab.panes[paneId], sessionId, status: "alive" } },
    }));
  };
  return { create, attach };
}

// Return an actual channel receipt only after the call's IDs and payload have
// been recorded by the tauri test setup.
async function settleWrite() {
  await vi.advanceTimersByTimeAsync(0);
}

it("an observed attempt cannot release a later reservation for the same agent", async () => {
  const { create, attach } = fixtures(() => ({ state: "observed", generation: "10:1" }));
  await launchInNewTab("codex", create);
  const first = claimInitialAgentLaunch("t1", "p1")!;
  attach("t1", "p1", "s1");
  void deliverInitialAgentLaunch(first, "p1", "s1");
  await settleWrite();
  expect(await launchInNewTab("codex", create)).toMatchObject({ state: "queued", paneId: "p2" });
  await vi.advanceTimersByTimeAsync(20_001);
  expect(await launchInNewTab("codex", create)).toEqual({ state: "cancelled" });
});

it("accepts an exact early exit receipt and rejects a different generation after observing", async () => {
  let proof = { state: "exited", generation: "10:1" };
  const { create, attach } = fixtures(() => proof);
  await launchInNewTab("codex", create);
  const first = claimInitialAgentLaunch("t1", "p1")!;
  attach("t1", "p1", "s1");
  await deliverInitialAgentLaunch(first, "p1", "s1");
  await settleWrite();
  expect(invokeMock).toHaveBeenCalledWith("app_log_append", { args: expect.objectContaining({ payload: expect.objectContaining({ phase: "exited", attempt_id: first.attemptId }) }) });

  proof = { state: "observed", generation: "20:1" };
  await launchInNewTab("codex", create);
  const second = claimInitialAgentLaunch("t2", "p2")!;
  attach("t2", "p2", "s2");
  await deliverInitialAgentLaunch(second, "p2", "s2");
  await settleWrite();
  proof = { state: "exited", generation: "20:2" };
  await vi.advanceTimersByTimeAsync(1_000);
  expect(invokeMock).not.toHaveBeenCalledWith("app_log_append", { args: expect.objectContaining({ payload: expect.objectContaining({ phase: "exited", attempt_id: second.attemptId }) }) });
});

it("never sends an attempt to a different pane and ignores a late reply after reconnect", async () => {
  let respond!: (value: unknown) => void;
  const { create, attach } = fixtures(() => new Promise((resolve) => { respond = resolve; }));
  await launchInNewTab("codex", create);
  expect(claimInitialAgentLaunch("t1", "other")).toBeUndefined();
  const launch = claimInitialAgentLaunch("t1", "p1")!;
  attach("t1", "p1", "s1");
  await deliverInitialAgentLaunch(launch, "other", "s1");
  expect(invokeMock.mock.calls.some(([cmd]) => cmd === "write_to_shell")).toBe(false);
  void deliverInitialAgentLaunch(launch, "p1", "s1");
  await settleWrite();
  expect(invokeMock).toHaveBeenCalledWith("agent_launch_observation", {
    paneId: "p1", sessionId: "s1", agentId: "codex", attemptId: launch.attemptId,
  });
  attach("t1", "p1", "s2");
  respond({ state: "observed", generation: "10:1" });
  await settleWrite();
  expect(claimInitialAgentLaunch("t1", "p1")).toBeUndefined();
  expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "write_to_shell")).toHaveLength(1);
  expect(invokeMock.mock.calls.some(([cmd, args]) => cmd === "app_log_append" &&
    (args as { args: { payload: { phase: string } } }).args.payload.phase === "observed")).toBe(false);
});
