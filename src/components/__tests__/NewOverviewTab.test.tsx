import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { getActivePane, useStore, type TerminalTab } from "../../lib/store";
import { invokeMock, setTestLocale } from "../../test/setup";
import { useTerminalTabs } from "../../lib/terminalTabs";
import { launchInNewTab } from "../../lib/agentLaunch";
import { NewOverviewTab } from "../NewOverviewTab";

const state = useStore.getState;
const ready = { agents: [{ id: "codex", installed: true, launch_readiness: "ready", display_name: "Codex", launch_command: "codex --profile kaya" }] };
const git = { kind: "git_repo", repo_name: "kaya", display_url: "https://github.com/org/kaya", repo_key: "github.com/org/kaya", top_level: "/repo" };
const dir = (path: string) => ({ kind: "directory", canonical_dir: path });
const good = { exists: true, is_dir: true };
const check = vi.fn<() => Promise<unknown>>();
const resolve = vi.fn<() => Promise<unknown>>();
const catalog = vi.fn<() => Promise<unknown>>();
const worktrees = vi.fn<() => Promise<unknown>>();
function deferred() {
  let release!: (result: unknown) => void;
  return { pending: new Promise<unknown>(ok => { release = ok; }), release };
}
function open() {
  const onClose = vi.fn(), onCreated = vi.fn<(tab: TerminalTab) => void>();
  function Host() {
    const terminal = useTerminalTabs();
    return <NewOverviewTab terminal={terminal} onClose={onClose} onCreated={onCreated} />;
  }
  const view = render(<Host />);
  return { ...view, onClose, onCreated };
}
const click = (name: string) => fireEvent.click(screen.getByText(name, { selector: "button" }));
const fill = (name: RegExp, value: string) => fireEvent.change(screen.getByLabelText(name), { target: { value } });
const submit = () => fireEvent.submit(document.querySelector("dialog form")!);
function newProject() {
  click("项目终端");
  fill(/^项目名称/, "Kaya");
  fill(/^工作目录/, "/repo");
}
async function chooseAgent() {
  await screen.findByText("Codex", { selector: "option" });
  fill(/Agent/, "codex");
}
function addSavedGit() {
  state().addWorkspaceProject({ name: "Kaya", kind: "git", repoKey: git.repo_key, knownDirs: ["/repo"] });
}
beforeEach(() => {
  useStore.setState({ ...useStore.getInitialState(), codingMode: true, shell: { ...state().shell, cwd: "/repo" } });
  check.mockReset().mockResolvedValue(good);
  resolve.mockReset().mockResolvedValue({ "/repo": git });
  catalog.mockReset().mockResolvedValue(ready);
  worktrees.mockReset().mockResolvedValue([]);
  invokeMock.mockImplementation(async cmd => {
    if (cmd === "validate_dir") return check();
    if (cmd === "git_project_resolve") return resolve();
    if (cmd === "agents_list") return catalog();
    if (cmd === "git_project_worktrees") return worktrees();
  });
});
afterEach(() => act(() => { state().setTerminalTabs([]); }));

it("creates an independent shell at the current directory without a project or pending launch", async () => {
  const { onCreated } = open();
  newProject();
  await chooseAgent();
  click("独立终端");
  fill(/^Tab 名称/, "  logs  ");
  click("创建 Tab");
  await waitFor(() => expect(onCreated).toHaveBeenCalledTimes(1));
  expect(state().terminal.tabs).toHaveLength(1);
  const tab = state().terminal.tabs[0]!;
  expect(tab.customTitle).toBe("logs");
  expect(getActivePane(tab)?.cwd).toBe("/repo");
  expect(tab.initialCommand).toBeUndefined();
  expect(tab.initialAgentLaunch).toBeUndefined();
  expect(check).not.toHaveBeenCalled();
  expect(state().workspaceProjects).toHaveLength(0);
});

it("allows an unnamed standalone tab and has English actions", async () => {
  setTestLocale("en");
  const { onCreated } = open();
  click("Standalone terminal");
  click("Create tab");
  await waitFor(() => expect(onCreated).toHaveBeenCalledOnce());
  expect(state().terminal.tabs[0]?.customTitle).toBeUndefined();
});

it("saves the detected Git identity and queues only the catalog command after a fresh preflight", async () => {
  const { onCreated } = open();
  newProject();
  fill(/^任务名称/, "fix");
  await chooseAgent();
  click("创建并启动");
  await waitFor(() => expect(onCreated).toHaveBeenCalledTimes(1));
  const tab = state().terminal.tabs[0]!;
  expect(onCreated).toHaveBeenCalledWith(tab);
  expect(tab.customTitle).toBe("fix");
  expect(tab.initialAgentLaunch).toMatchObject({ agentId: "codex", command: "codex --profile kaya" });
  expect(tab.initialCommand).toBeUndefined();
  expect(state().workspaceProjects).toMatchObject([{ name: "Kaya", repoKey: git.repo_key, repoUrl: git.display_url, knownDirs: ["/repo"] }]);
  expect(invokeMock).toHaveBeenCalledWith("git_project_resolve", { paths: ["/repo"], force: true });
  expect(catalog).toHaveBeenCalledTimes(2);
  expect(invokeMock.mock.calls.some(([cmd]) => cmd === "write_to_shell")).toBe(false);
});

it.each([
  [{ kind: "local_git", top_level: "/root", canonical_dir: "/root/repo" }, "/root"],
  [dir("/real"), "/real"],
] as const)("allows a project without an agent and preserves its canonical root %#", async (identity, root) => {
  resolve.mockResolvedValue({ "/repo": identity });
  catalog.mockRejectedValue(new Error("offline"));
  const { onCreated } = open();
  newProject();
  submit();
  await waitFor(() => expect(onCreated).toHaveBeenCalledOnce());
  expect(state().workspaceProjects).toMatchObject([{ kind: "directory", directoryPath: root }]);
  expect(getActivePane(state().terminal.tabs[0]!)?.cwd).toBe(identity.canonical_dir);
  expect(state().terminal.tabs[0]!.initialAgentLaunch).toBeUndefined();
});

it("uses a verified worktree of the selected project and updates history only after creation", async () => {
  addSavedGit();
  worktrees.mockResolvedValue([{ path: "/branch", branch: "feature", is_main: false }]);
  resolve.mockResolvedValue({ "/branch": { ...git, top_level: "/branch" } });
  const { container, onCreated } = open();
  click("项目终端");
  await waitFor(() => expect(container.querySelector('option[value="/branch"]')).toBeTruthy());
  fill(/^工作目录/, "/branch");
  submit();
  await waitFor(() => expect(onCreated).toHaveBeenCalledOnce());
  expect(state().workspaceProjects[0]?.knownDirs?.[0]).toBe("/branch");
  expect(getActivePane(state().terminal.tabs[0]!)?.cwd).toBe("/branch");
  expect(invokeMock).toHaveBeenCalledWith("git_project_resolve", { paths: ["/branch"], force: true });
});

it("discards candidate paths from an older selection", async () => {
  addSavedGit();
  const old = deferred();
  worktrees.mockReturnValue(old.pending);
  const { container } = open();
  click("项目终端");
  await waitFor(() => expect(worktrees).toHaveBeenCalledOnce());
  fill(/^项目$/, "");
  await act(async () => old.release([{ path: "/stale" }]));
  expect(container.querySelector('option[value="/stale"]')).toBeNull();
  expect(screen.getByLabelText(/^工作目录/)).toHaveValue("");
});

it.each([{}, { "/repo": { kind: "unavailable" } }, { "/repo": dir("/elsewhere") }, { "/repo": { ...git, repo_key: "github.com/org/other" } }])(
  "blocks unknown or changed repository identities %#", async (snapshot) => {
    addSavedGit();
    resolve.mockResolvedValue(snapshot);
    open();
    click("项目终端");
    submit();
    expect(await screen.findByRole("alert")).toBeVisible();
    expect(state().terminal.tabs).toHaveLength(0);
    expect(state().workspaceProjects[0]?.knownDirs).toEqual(["/repo"]);
  },
);

it.each([git, dir("/root-other"), { kind: "unavailable" }])("rejects nested Git, path escapes and unverified folders %#", async identity => {
  state().addWorkspaceProject({ kind: "directory", directoryPath: "/root", name: "Docs" });
  resolve.mockResolvedValue({ "/root": dir("/root"), "/root/link": identity });
  open();
  click("项目终端");
  fill(/^工作目录/, "/root/link");
  submit();
  expect(await screen.findByRole("alert")).toBeVisible();
  expect(state().terminal.tabs).toHaveLength(0);
});

it("keeps the chosen canonical child directory for an existing project", async () => {
  state().addWorkspaceProject({ kind: "directory", directoryPath: "/root", name: "Docs" });
  resolve.mockResolvedValue({ "/root": dir("/root"), "/root/link": dir("/root/docs") });
  const { onCreated } = open();
  click("项目终端");
  fill(/^工作目录/, "/root/link");
  submit();
  await waitFor(() => expect(onCreated).toHaveBeenCalledOnce());
  expect(getActivePane(state().terminal.tabs[0]!)?.cwd).toBe("/root/docs");
});

it("keeps preflight failures retryable and free of persistent side effects", async () => {
  catalog.mockResolvedValueOnce(ready).mockResolvedValueOnce({ agents: [] });
  useStore.setState({ viewMode: "chat-focused" });
  const { onCreated } = open();
  newProject();
  await chooseAgent();
  submit();
  expect(await screen.findByRole("alert")).toBeVisible();
  expect(state().workspaceProjects).toHaveLength(0);
  expect(state().terminal.tabs).toHaveLength(0);
  expect(state().viewMode).toBe("chat-focused");
  submit();
  await waitFor(() => expect(onCreated).toHaveBeenCalledOnce());
  expect(state().viewMode).toBe("split");
});

it.each(["check", "resolve", "preflight", "unmount"])("prevents duplicates and late creation during %s", async step => {
  const gate = deferred();
  if (step === "check") check.mockReturnValue(gate.pending);
  else if (step === "resolve") resolve.mockReturnValue(gate.pending);
  else catalog.mockResolvedValueOnce(ready).mockReturnValueOnce(gate.pending);
  const { unmount, onClose, onCreated } = open();
  newProject();
  await chooseAgent();
  submit();
  submit();
  await waitFor(() => expect(step === "check" ? check : step === "resolve" ? resolve : catalog).toHaveBeenCalledTimes(
    step === "check" || step === "resolve" ? 1 : 2,
  ));
  expect(check).toHaveBeenCalledTimes(1);
  expect(state().workspaceProjects).toHaveLength(0);
  if (step === "unmount") unmount();
  else {
    click("取消");
    expect(onClose).toHaveBeenCalledOnce();
  }
  await act(async () => gate.release(step === "check" ? good : step === "resolve" ? { "/repo": git } : ready));
  expect(onCreated).not.toHaveBeenCalled();
  expect(state().workspaceProjects).toHaveLength(0);
  expect(state().terminal.tabs).toHaveLength(0);
});

it.each(["cancel", "unmount", "disable"])("immediately frees a pending Agent on %s without unlocking its replacement", async step => {
  const gate = deferred();
  catalog.mockResolvedValueOnce(ready).mockReturnValueOnce(gate.pending);
  const { unmount, onCreated } = open();
  newProject();
  await chooseAgent();
  submit();
  await waitFor(() => expect(catalog).toHaveBeenCalledTimes(2));
  if (step === "cancel") click("取消");
  else if (step === "unmount") unmount();
  else act(() => { useStore.setState({ codingMode: false }); });
  const create = vi.fn(async () => ({ id: "replacement", activePaneId: "other" } as TerminalTab));
  expect(await launchInNewTab("codex", create)).toMatchObject({ state: "queued", tabId: "replacement" });
  await act(async () => gate.release(ready));
  expect(await launchInNewTab("codex", create)).toEqual({ state: "cancelled" });
  expect(create).toHaveBeenCalledTimes(1);
  expect(onCreated).not.toHaveBeenCalled();
  expect(state().terminal.tabs).toHaveLength(0);
  expect(state().workspaceProjects).toHaveLength(0);
});

it("checks for a conflicting save after the asynchronous preflight", async () => {
  const gate = deferred();
  catalog.mockResolvedValueOnce(ready).mockReturnValueOnce(gate.pending);
  open();
  newProject();
  await chooseAgent();
  submit();
  await waitFor(() => expect(catalog).toHaveBeenCalledTimes(2));
  act(addSavedGit);
  await act(async () => gate.release(ready));
  expect(await screen.findByRole("alert")).toHaveTextContent(/已存在/);
  expect(state().workspaceProjects).toHaveLength(1);
  expect(state().terminal.tabs).toHaveLength(0);
});

it("never commits a removed project after validation", async () => {
  addSavedGit();
  const gate = deferred();
  resolve.mockReturnValue(gate.pending);
  open();
  click("项目终端");
  submit();
  await waitFor(() => expect(resolve).toHaveBeenCalledOnce());
  act(() => state().removeWorkspaceProject(state().workspaceProjects[0]!.id));
  await act(async () => gate.release({ "/repo": git }));
  expect(await screen.findByRole("alert")).toBeVisible();
  expect(state().terminal.tabs).toHaveLength(0);
});

it("hides project actions with Coding off and still creates standalone terminals", async () => {
  useStore.setState({ codingMode: false });
  addSavedGit();
  const { onCreated } = open();
  expect(screen.queryByRole("button", { name: "项目终端" })).toBeNull();
  expect(screen.queryByText("Kaya")).toBeNull();
  expect(catalog).not.toHaveBeenCalled();
  click("创建 Tab");
  await waitFor(() => expect(onCreated).toHaveBeenCalledOnce());
  expect(state().terminal.tabs[0]!.initialAgentLaunch).toBeUndefined();
  expect(worktrees).not.toHaveBeenCalled();
});

it.each([true, false])("invalidates pending launches on a Coding disable, even if turned back on (%s)", async reenable => {
  const gate = deferred();
  catalog.mockResolvedValueOnce(ready).mockReturnValueOnce(gate.pending);
  const { onCreated } = open();
  newProject();
  await chooseAgent();
  submit();
  await waitFor(() => expect(catalog).toHaveBeenCalledTimes(2));
  act(() => {
    useStore.setState({ codingMode: false });
    if (reenable) useStore.setState({ codingMode: true });
  });
  await act(async () => gate.release(ready));
  expect(onCreated).not.toHaveBeenCalled();
  expect(state().terminal.tabs).toHaveLength(0);
  expect(state().workspaceProjects).toHaveLength(0);
  expect(screen.queryByLabelText(/^工作目录/)).toBeNull();
  expect(screen.getByRole("button", { name: "创建 Tab" })).toBeEnabled();
});

it("preserves the form during IME composition and closes on ordinary Escape", async () => {
  const { onClose } = open();
  const title = screen.getByLabelText(/^Tab 名称/);
  fireEvent.keyDown(title, { key: "Escape", isComposing: true });
  fireEvent.keyDown(title, { key: "Escape", keyCode: 229 });
  expect(onClose).not.toHaveBeenCalled();
  fireEvent.keyDown(title, { key: "Escape" });
  expect(onClose).toHaveBeenCalledOnce();
  expect(state().terminal.tabs).toHaveLength(0);
});

it("rejects a duplicate visible Tab name without creating a project", async () => {
  const first = open();
  fill(/^Tab 名称/, "existing");
  submit();
  await waitFor(() => expect(first.onCreated).toHaveBeenCalledOnce());
  first.unmount();
  open();
  newProject();
  fill(/^任务名称/, " existing ");
  submit();
  expect(await screen.findByRole("alert")).toHaveTextContent(/已存在/);
  expect(state().terminal.tabs).toHaveLength(1);
  expect(state().workspaceProjects).toHaveLength(0);
});

it("does not confuse an empty or non-directory path with an independent terminal", async () => {
  check.mockResolvedValue({ exists: true, is_dir: false });
  open();
  click("项目终端");
  submit();
  expect(await screen.findByRole("alert")).toHaveTextContent(/项目名称/);
  fill(/^项目名称/, "Repo");
  submit();
  expect(await screen.findByRole("alert")).toHaveTextContent(/有效目录/);
  fill(/^工作目录/, "/repo");
  submit();
  expect(await screen.findByRole("alert")).toHaveTextContent(/文件夹/);
  expect(resolve).not.toHaveBeenCalled();
  expect(state().terminal.tabs).toHaveLength(0);
  expect(state().workspaceProjects).toHaveLength(0);
});

it("prefills the active pane's saved project and child directory, not the first project", async () => {
  state().addWorkspaceProject({ kind: "directory", directoryPath: "/elsewhere", name: "Other" });
  state().addWorkspaceProject({ kind: "directory", directoryPath: "/repo", name: "Active" });
  useStore.setState({ shell: { ...state().shell, cwd: "/repo/docs" } });
  const first = open();
  click("独立终端");
  submit();
  await waitFor(() => expect(first.onCreated).toHaveBeenCalledOnce());
  first.unmount();
  open();
  expect(screen.getByLabelText(/^项目$/)).toHaveValue(state().workspaceProjects[1]!.id);
  expect(screen.getByLabelText(/^工作目录/)).toHaveValue("/repo/docs");
});

it.each([false, true])("a failed terminal creation releases the dialog with Agent=%s", async withAgent => {
  const onClose = vi.fn(), onCreated = vi.fn();
  const createTab = vi.fn().mockRejectedValue(new Error("shell unavailable"));
  render(<NewOverviewTab terminal={{ activePane: undefined, createTab }} onClose={onClose} onCreated={onCreated} />);
  if (withAgent) {
    newProject();
    await chooseAgent();
  }
  await act(async () => submit());
  expect(createTab).toHaveBeenCalledOnce();
  expect(onCreated).not.toHaveBeenCalled();
  expect(screen.getByRole("alert")).toHaveTextContent(/失败|启动|确认|检查/);
  click("取消");
  expect(onClose).toHaveBeenCalledOnce();
});

it("keeps the initial task in the new pane without changing the launch command", async () => {
  const { onCreated } = open();
  newProject();
  expect(document.querySelector("[name=task]")).toBeNull();
  await chooseAgent();
  const text = "    Check locale fallbacks\n\tand add tests\n";
  fireEvent.change(document.querySelector("[name=task]")!, { target: { value: text } });
  submit();
  await waitFor(() => expect(onCreated).toHaveBeenCalledTimes(1));
  const tab = onCreated.mock.calls[0]![0];
  expect(tab.initialAgentLaunch?.command).toBe("codex --profile kaya");
  expect(JSON.stringify(tab)).not.toContain(text);
  const { OverviewTaskDraft } = await import("../OverviewTaskDraft");
  render(<OverviewTaskDraft paneId={tab.activePaneId} />);
  const fields = document.querySelectorAll("textarea");
  expect(fields).toHaveLength(2);
  for (const field of fields) expect(field.value).toBe(text);
});

it.each(["codex", "antigravity-cli", "shell", ""])("retains typed text across switches, attaching only to a supported target (%s)", async target => {
  catalog.mockResolvedValue({ agents: [...ready.agents,
    { ...ready.agents[0], id: "claude-code", display_name: "Claude", launch_command: "claude" },
    { ...ready.agents[0], id: "antigravity-cli", display_name: "AGY", launch_command: "agy" },
  ] });
  const { onCreated, unmount } = open();
  newProject();
  await chooseAgent();
  const task = () => document.querySelector("[name=task]");
  fireEvent.change(task()!, { target: { value: "keep my task" } });
  const selectAgent = (value: string) => fireEvent.change(screen.getByRole("combobox", { name: /Agent/ }), { target: { value } });
  selectAgent("claude-code");
  expect(task()).toHaveValue("keep my task");
  click("独立终端");
  expect(task()).toBeNull();
  click("项目终端");
  expect(task()).toHaveValue("keep my task");
  if (target === "shell") click("独立终端");
  else selectAgent(target);
  if (target !== "codex") expect(task()).toBeNull();
  submit();
  await waitFor(() => expect(onCreated).toHaveBeenCalledOnce());
  const tab = onCreated.mock.calls[0]![0];
  unmount();
  const { OverviewTaskDraft } = await import("../OverviewTaskDraft");
  render(<OverviewTaskDraft paneId={tab.activePaneId} />);
  expect(!!screen.queryByDisplayValue("keep my task")).toBe(target === "codex");
  expect(JSON.stringify(invokeMock.mock.calls)).not.toContain("keep my task");
});

it("never offers an initial task for a terminal-only Agent or a standalone terminal", async () => {
  catalog.mockResolvedValue({ agents: [{ ...ready.agents[0], id: "antigravity-cli", display_name: "AGY" }] });
  open();
  newProject();
  await screen.findByText("AGY", { selector: "option" });
  fill(/Agent/, "antigravity-cli");
  expect(document.querySelector("[name=task]")).toBeNull();
  click("独立终端");
  expect(document.querySelector("[name=task]")).toBeNull();
});
