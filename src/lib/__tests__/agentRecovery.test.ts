import { beforeEach, afterEach, describe, expect, it } from "vitest";
import { waitFor } from "@testing-library/react";
import { invokeMock } from "../../test/setup";
import { resumeLastAgent } from "../agentRecovery";
import type { AgentInfo } from "../agents";
import {
  __resetConfirmDialogForTests,
  getCurrentConfirm,
  resolveConfirm,
} from "../confirmDialog";
import {
  applyInteractionEvent,
  __resetRunningAgentsForTests,
} from "../runningAgents";
import { useStore, type TerminalPane, type TerminalTab } from "../store";

const PANE_ID = "pane-1";

type SentWrite = {
  args: { session_id: string; data: string; input_sequence: string; manual_cancel?: boolean };
  completion: { onmessage: (value: unknown) => void };
};

function makeAgent(over: Partial<AgentInfo> = {}): AgentInfo {
  return {
    id: "codex",
    display_name: "Codex",
    homepage: null,
    installed: true,
    version: "1.0.0",
    install_methods: [],
    can_uninstall: true,
    can_update: true,
    detect_command: "codex",
    extra_commands: [],
    aliases: [],
    launch_command: "codex --profile kaya",
    resume_command: "codex --profile kaya resume --last",
    bin_path: "/bin/codex",
    runtime_visible: true,
    repair_available: false,
    ...over,
  };
}

function makeTab(over: Partial<TerminalPane> = {}): TerminalTab {
  return {
    id: "tab-1",
    layout: { kind: "leaf", paneId: PANE_ID },
    panes: {
      [PANE_ID]: {
        id: PANE_ID,
        sessionId: "session-1",
        title: "shell",
        cwd: "/work/project",
        hasForeground: false,
        status: "alive",
        createdAt: 1,
        lastAgentId: "codex",
        ...over,
      },
    },
    activePaneId: PANE_ID,
    createdAt: 1,
  };
}

function mutatePane(patch: Partial<TerminalPane>): void {
  const state = useStore.getState();
  state.setTerminalTabs(state.terminal.tabs.map((tab) => ({
    ...tab,
    panes: {
      ...tab.panes,
      [PANE_ID]: { ...tab.panes[PANE_ID]!, ...patch },
    },
  })));
}

function replyToWrite(sent: SentWrite, code = "written"): void {
  sent.completion.onmessage({ code, high_water: sent.args.input_sequence });
}

function writeCalls(): SentWrite[] {
  return invokeMock.mock.calls
    .filter(([command]) => command === "write_to_shell")
    .map(([, payload]) => payload as SentWrite);
}

describe("agentRecovery", () => {
beforeEach(() => {
  useStore.setState(useStore.getInitialState());
  useStore.getState().setTerminalTabs([makeTab()]);
  __resetRunningAgentsForTests();
  __resetConfirmDialogForTests();
  sessionStorage.clear();
  invokeMock.mockImplementation(async (command, payload) => {
    if (command === "shell_input_idle") return true;
    if (command === "agents_list") return { agents: [makeAgent()], warnings: [] };
    if (command === "write_to_shell") replyToWrite(payload as SentWrite);
    return undefined;
  });
});

afterEach(() => {
  __resetConfirmDialogForTests();
});

describe("resumeLastAgent availability", () => {
  it.each([
    { installed: false },
    { runtime_visible: false },
    { runtime_visible: null },
    { resume_command: null },
    { resume_command: " \t" },
  ] as Partial<AgentInfo>[])(
    "rejects an unusable catalog entry without confirmation or writes: %o",
    async (override) => {
      invokeMock.mockImplementation(async (command) => {
        if (command === "agents_list") {
          return { agents: [makeAgent(override)], warnings: [] };
        }
        return undefined;
      });
      await expect(resumeLastAgent(PANE_ID)).resolves.toEqual({
        kind: "rejected",
        reason: "unavailable",
      });
      expect(getCurrentConfirm()).toBeNull();
      expect(writeCalls()).toHaveLength(0);
    },
  );

  it.each([
    { status: "dead" as const },
    { status: "pending" as const },
    { sessionId: "" },
    { lastAgentId: "" },
  ])("rejects an ineligible pane without writes: %o", async (override) => {
    useStore.getState().setTerminalTabs([makeTab(override)]);
    await expect(resumeLastAgent(PANE_ID)).resolves.toEqual({
      kind: "rejected",
      reason: "unavailable",
    });
    expect(writeCalls()).toHaveLength(0);
  });

  it("rejects a missing pane and a pane that already has a local agent", async () => {
    await expect(resumeLastAgent("missing")).resolves.toEqual({
      kind: "rejected",
      reason: "unavailable",
    });
    applyInteractionEvent({
      kind: "agent_appeared",
      tab_id: PANE_ID,
      agent_id: "codex",
      excerpt: "",
      options: [],
    });
    await expect(resumeLastAgent(PANE_ID)).resolves.toEqual({
      kind: "rejected",
      reason: "unavailable",
    });
    expect(writeCalls()).toHaveLength(0);
  });
});

describe("resumeLastAgent confirmation and rechecks", () => {
  it("将确认的 AGY 目录绑定到同一会话的续聊写入", async () => {
    mutatePane({ lastAgentId: "antigravity-cli" });
    invokeMock.mockImplementation(async (command, payload) => {
      if (command === "agents_list") return { agents: [makeAgent({ id: "antigravity-cli", resume_command: "agy -c" })], warnings: [] };
      if (command === "shell_input_idle") return true;
      if (command === "write_to_shell") replyToWrite(payload as SentWrite);
    });
    const pending = resumeLastAgent(PANE_ID);
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    resolveConfirm(true);
    await expect(pending).resolves.toEqual({ kind: "submitted", agentId: "antigravity-cli" });
    expect(writeCalls().map(({ args }) => args)).toEqual([{
      session_id: "session-1",
      data: "agy -c\r",
      input_sequence: expect.any(String),
      require_shell_idle: true,
      agy_resume_cwd: "/work/project",
    }]);
  });

  it("将 AGY 续聊的输入隔离状态交给恢复界面", async () => {
    mutatePane({ lastAgentId: "antigravity-cli" });
    invokeMock.mockImplementation(async (command, payload) => {
      if (command === "agents_list") return { agents: [makeAgent({ id: "antigravity-cli", resume_command: "agy -c" })], warnings: [] };
      if (command === "shell_input_idle") return true;
      if (command === "write_to_shell") {
        (payload as SentWrite).completion.onmessage({ code: "write_domain_busy", high_water: "0", quarantine: true });
      }
    });
    const pending = resumeLastAgent(PANE_ID);
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    resolveConfirm(true);
    await expect(pending).resolves.toEqual({ kind: "rejected", reason: "write-failed", quarantined: true });
  });

  it("确认期间 PATH 换成不可用副本时，AGY 的续聊不发清行键或命令", async () => {
    mutatePane({ lastAgentId: "antigravity-cli" });
    let visible = true;
    invokeMock.mockImplementation(async (command, payload) => {
      if (command === "agents_list") return { agents: [makeAgent({ id: "antigravity-cli",
        runtime_visible: visible, resume_command: "agy -c" })], warnings: [] };
      if (command === "shell_input_idle") return true;
      if (command === "write_to_shell") replyToWrite(payload as SentWrite);
    });
    const pending = resumeLastAgent(PANE_ID);
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    visible = false;
    resolveConfirm(true);
    await expect(pending).resolves.toEqual({ kind: "rejected", reason: "changed" });
    expect(writeCalls()).toHaveLength(0);
  });

  it("AGY 在最后一次异步空闲检查期间切目录，仍然零写入", async () => {
    mutatePane({ lastAgentId: "antigravity-cli" });
    let idleChecks = 0;
    invokeMock.mockImplementation(async (command, payload) => {
      if (command === "agents_list") return { agents: [makeAgent({ id: "antigravity-cli",
        display_name: "Antigravity CLI", resume_command: "agy -c" })], warnings: [] };
      if (command === "shell_input_idle") {
        if (++idleChecks === 3) mutatePane({ cwd: "/changed" });
        return true;
      }
      if (command === "write_to_shell") replyToWrite(payload as SentWrite);
    });
    const pending = resumeLastAgent(PANE_ID);
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    resolveConfirm(true);
    await expect(pending).resolves.toEqual({ kind: "rejected", reason: "changed" });
    expect(writeCalls()).toHaveLength(0);
  });

  it("uses the current cwd in the shell-centered confirmation and cancel writes nothing", async () => {
    const pending = resumeLastAgent(PANE_ID);
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    expect(getCurrentConfirm()).toMatchObject({
      title: "继续最近会话",
      position: "shell-pane-center",
      message: "在 /work/project 继续最近的 Codex 会话？原生恢复可能带回未完成的 goal / cron。启动前不会发送新指令。未提交的终端输入会先按 Ctrl+C 取消，避免与恢复命令拼接。",
    });
    resolveConfirm(false);
    await expect(pending).resolves.toEqual({ kind: "cancelled" });
    expect(writeCalls()).toHaveLength(0);
  });

  it.each([
    { sessionId: "session-2" },
    { cwd: "/work/other" },
    { lastAgentId: "kimi-code" },
  ])("rechecks %o after confirmation and writes nothing", async (override) => {
    const pending = resumeLastAgent(PANE_ID);
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    mutatePane(override);
    resolveConfirm(true);
    await expect(pending).resolves.toEqual({ kind: "rejected", reason: "changed" });
    expect(writeCalls()).toHaveLength(0);
  });

  it("rejects when the agent appears while confirmation is open", async () => {
    const pending = resumeLastAgent(PANE_ID);
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    applyInteractionEvent({
      kind: "agent_appeared",
      tab_id: PANE_ID,
      agent_id: "codex",
      excerpt: "",
      options: [],
    });
    resolveConfirm(true);
    await expect(pending).resolves.toEqual({ kind: "rejected", reason: "changed" });
    expect(writeCalls()).toHaveLength(0);
  });

  it.each([
    { sessionId: "session-2" },
    { cwd: "/work/other" },
    { lastAgentId: "kimi-code" },
  ])("fresh-reads and rejects %o after agentsList resolves", async (override) => {
    let releaseCatalog!: () => void;
    invokeMock.mockImplementation(async (command) => {
      if (command === "shell_input_idle") return true;
      if (command === "agents_list") {
        return new Promise((resolve) => {
          releaseCatalog = () => resolve({ agents: [makeAgent()], warnings: [] });
        });
      }
      return undefined;
    });
    const pending = resumeLastAgent(PANE_ID);
    await waitFor(() => expect(releaseCatalog).toBeDefined());
    mutatePane(override);
    releaseCatalog();
    await expect(pending).resolves.toEqual({ kind: "rejected", reason: "changed" });
    expect(getCurrentConfirm()).toBeNull();
    expect(writeCalls()).toHaveLength(0);
  });

  it("rejects an agent that appears while agentsList is in flight", async () => {
    let releaseCatalog!: () => void;
    invokeMock.mockImplementation(async (command) => {
      if (command === "shell_input_idle") return true;
      if (command === "agents_list") {
        return new Promise((resolve) => {
          releaseCatalog = () => resolve({ agents: [makeAgent()], warnings: [] });
        });
      }
      return undefined;
    });
    const pending = resumeLastAgent(PANE_ID);
    await waitFor(() => expect(releaseCatalog).toBeDefined());
    applyInteractionEvent({
      kind: "agent_appeared",
      tab_id: PANE_ID,
      agent_id: "codex",
      excerpt: "",
      options: [],
    });
    releaseCatalog();
    await expect(pending).resolves.toEqual({ kind: "rejected", reason: "changed" });
    expect(getCurrentConfirm()).toBeNull();
    expect(writeCalls()).toHaveLength(0);
  });
});

describe("resumeLastAgent foreground guards", () => {
  it("rejects a foreground TUI before catalog lookup or confirmation", async () => {
    useStore.getState().setTerminalTabs([
      makeTab({ hasForeground: false, title: "/work/file.ts" }),
    ]);
    invokeMock.mockImplementation(async (command) => command === "shell_input_idle" ? false : undefined);
    await expect(resumeLastAgent(PANE_ID)).resolves.toEqual({
      kind: "rejected",
      reason: "unavailable",
    });
    expect(invokeMock.mock.calls.filter(([command]) => command === "agents_list")).toHaveLength(0);
    expect(getCurrentConfirm()).toBeNull();
    expect(writeCalls()).toHaveLength(0);
  });

  it("rejects a foreground TUI that starts while confirmation is open", async () => {
    const pending = resumeLastAgent(PANE_ID);
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    invokeMock.mockImplementation(async (command, payload) => {
      if (command === "shell_input_idle") return false;
      if (command === "shell_input_idle") return true;
      if (command === "agents_list") return { agents: [makeAgent()], warnings: [] };
      if (command === "write_to_shell") replyToWrite(payload as SentWrite);
      return undefined;
    });
    mutatePane({ hasForeground: false, title: "/work/file.ts" });
    resolveConfirm(true);
    await expect(pending).resolves.toEqual({ kind: "rejected", reason: "changed" });
    expect(writeCalls()).toHaveLength(0);
  });

  it("allows an idle pwsh despite the legacy title heuristic", async () => {
    useStore.getState().setTerminalTabs([
      makeTab({ hasForeground: true, title: "pwsh" }),
    ]);
    const pending = resumeLastAgent(PANE_ID);
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    resolveConfirm(true);
    await expect(pending).resolves.toEqual({ kind: "submitted", agentId: "codex" });
    expect(writeCalls()).toHaveLength(1);
  });
});

describe("resumeLastAgent writes", () => {
  it("writes exactly the catalog resume command and carriage return once", async () => {
    const pending = resumeLastAgent(PANE_ID);
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    resolveConfirm(true);
    await expect(pending).resolves.toEqual({ kind: "submitted", agentId: "codex" });
    expect(writeCalls()).toHaveLength(1);
    expect(writeCalls()[0]!.args).toEqual({
      session_id: "session-1",
      data: "codex --profile kaya resume --last\r",
      input_sequence: expect.any(String),
      require_shell_idle: true,
    });
  });

  it("returns write-failed without automatic retry and permits a manual retry", async () => {
    let failWrite = true;
    invokeMock.mockImplementation(async (command, payload) => {
      if (command === "shell_input_idle") return true;
      if (command === "agents_list") return { agents: [makeAgent()], warnings: [] };
      if (command === "write_to_shell") {
        replyToWrite(payload as SentWrite, failWrite ? "busy" : "written");
      }
      return undefined;
    });
    const first = resumeLastAgent(PANE_ID);
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    resolveConfirm(true);
    await expect(first).resolves.toEqual({ kind: "rejected", reason: "write-failed" });
    expect(writeCalls()).toHaveLength(1);

    failWrite = false;
    const retry = resumeLastAgent(PANE_ID);
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    resolveConfirm(true);
    await expect(retry).resolves.toEqual({ kind: "submitted", agentId: "codex" });
    expect(writeCalls()).toHaveLength(2);
  });

  it("deduplicates concurrent calls so a double click cannot write twice", async () => {
    let sent: SentWrite | undefined;
    invokeMock.mockImplementation(async (command, payload) => {
      if (command === "shell_input_idle") return true;
      if (command === "agents_list") return { agents: [makeAgent()], warnings: [] };
      if (command === "write_to_shell") sent = payload as SentWrite;
      return undefined;
    });
    const first = resumeLastAgent(PANE_ID);
    const second = resumeLastAgent(PANE_ID);
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    resolveConfirm(true);
    await waitFor(() => expect(sent).toBeDefined());
    expect(writeCalls()).toHaveLength(1);
    replyToWrite(sent!);
    await expect(Promise.all([first, second])).resolves.toEqual([
      { kind: "submitted", agentId: "codex" },
      { kind: "submitted", agentId: "codex" },
    ]);
    expect(writeCalls()).toHaveLength(1);
  });

  it("starts an independent resume after session replacement while the old write is pending", async () => {
    invokeMock.mockImplementation(async (command) => {
      if (command === "shell_input_idle") return true;
      if (command === "agents_list") return { agents: [makeAgent()], warnings: [] };
      return undefined;
    });
    const first = resumeLastAgent(PANE_ID);
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    resolveConfirm(true);
    await waitFor(() => expect(writeCalls()).toHaveLength(1));

    mutatePane({ sessionId: "session-2" });
    const second = resumeLastAgent(PANE_ID);
    expect(second).not.toBe(first);
    await waitFor(() => expect(getCurrentConfirm()).not.toBeNull());
    resolveConfirm(true);
    await waitFor(() => expect(writeCalls()).toHaveLength(2));
    expect(writeCalls()[1]!.args.session_id).toBe("session-2");

    replyToWrite(writeCalls()[0]!);
    await expect(first).resolves.toEqual({ kind: "submitted", agentId: "codex" });
    const sameGeneration = resumeLastAgent(PANE_ID);
    expect(sameGeneration).toBe(second);
    expect(invokeMock.mock.calls.filter(([command]) => command === "agents_list")).toHaveLength(2);

    replyToWrite(writeCalls()[1]!);
    await expect(Promise.all([second, sameGeneration])).resolves.toEqual([
      { kind: "submitted", agentId: "codex" },
      { kind: "submitted", agentId: "codex" },
    ]);
    expect(writeCalls()).toHaveLength(2);
  });
});
});
