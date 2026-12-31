import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { ToolsView } from "../ToolsView";
import { AppMenu } from "../AppMenu";
import { AppNavigationContext, useAppNavigationController } from "../AppNavigation";
import { TaskPanel } from "../TaskPanel";
import { SettingsNavigationHarness } from "../../test/SettingsNavigationHarness";
import { getDraftLeave, resolveDraftLeave } from "../../lib/navigationDrafts";
import { useStore } from "../../lib/store";
import { invokeMock } from "../../test/setup";
import type { AppLocation } from "../../lib/appNavigation";

function Harness({ initial = { kind: "workspace" } }: { initial?: AppLocation }) {
  const navigation = useAppNavigationController(initial);
  return <AppNavigationContext.Provider value={navigation}>
    <AppMenu onAction={() => {}} onToggleFocus={() => {}} />
    {navigation.location.kind === "tool" && <ToolsView page={navigation.location.page} />}
  </AppNavigationContext.Provider>;
}
beforeEach(() => {
  useStore.setState({ tasks: [], taskFolders: [], schedules: [], taskPanelOpen: false, modelLibraryProviders: [] });
});
afterEach(() => resolveDraftLeave("continue"));

describe("tools navigation", () => {
  it("一个菜单分管理和记录，八个目标全部可达且只有当前工具挂载", async () => {
    render(<Harness />);
    const targets = [
      ["tasks", "任务清单"], ["schedules", "定时任务"], ["coordination-rules", "协同规则"],
      ["memory", "记忆"], ["usage", "用量"], ["audit", "安全审计"],
      ["gateway-privacy", "网关隐私事件"], ["logs", "应用日志"],
    ];
    for (const [page, label] of targets) {
      fireEvent.click(screen.getByTestId("app-menu-toggle"));
      const menu = screen.getByRole("menu");
      expect(within(menu).getAllByRole("group")).toHaveLength(2);
      expect(within(menu).getAllByRole("group").flatMap((group) => within(group).getAllByRole("menuitem"))).toHaveLength(8);
      fireEvent.click(within(menu).getByRole("menuitem", { name: label }));
      await waitFor(() => expect(screen.getByTestId("tool-content")).toHaveAttribute("data-tool-page", page));
      expect(screen.queryByRole("menu")).toBeNull();
      expect(screen.getAllByTestId("tool-content")).toHaveLength(1);
    }
    expect(invokeMock.mock.calls.some(([cmd]) => /rotate|purge|clear/.test(cmd))).toBe(false);
  });
  it("旧 memory 请求直接进入工具而非设置导航", async () => {
    render(<Harness initial={{ kind: "tool", page: "memory" }} />);
    expect(await screen.findByTestId("settings-memory-panel")).toBeInTheDocument();
    expect(screen.getByRole("navigation", { name: "工具" })).toBeInTheDocument();
    expect(screen.queryByTestId("settings-nav")).toBeNull();
  });
  it.each(["task", "folder"] as const)("page 模式显示 %s 草稿且离页不能代为创建", async (kind) => {
    render(<SettingsNavigationHarness><TaskPanel presentation="page" /></SettingsNavigationHarness>);
    expect(screen.getByTestId("task-panel")).toBeInTheDocument();
    expect(screen.queryByTestId("task-panel-backdrop")).toBeNull();
    expect(screen.queryByTestId("task-panel-close")).toBeNull();
    if (kind === "folder") fireEvent.click(screen.getByTestId("task-panel-new-folder"));
    fireEvent.change(screen.getByTestId(kind === "task" ? "task-panel-add-input" : "task-panel-folder-input"),
      { target: { value: "未提交" } });
    fireEvent.click(screen.getByText("Leave editor"));
    await waitFor(() => expect(getDraftLeave()?.canSave).toBe(false));
    await act(async () => resolveDraftLeave("discard"));
    expect(await screen.findByText("Destination reached")).toBeInTheDocument();
    expect(useStore.getState().tasks).toEqual([]);
    expect(useStore.getState().taskFolders).toEqual([]);
  });
  it.each(["toggle", "escape"])("关闭分组输入 %s 先保护草稿，继续编辑不丢输入", async (action) => {
    render(<SettingsNavigationHarness><TaskPanel presentation="page" /></SettingsNavigationHarness>);
    fireEvent.click(screen.getByTestId("task-panel-new-folder"));
    const input = screen.getByTestId("task-panel-folder-input");
    fireEvent.change(input, { target: { value: "待建分组" } });
    if (action === "toggle") fireEvent.click(screen.getByTestId("task-panel-new-folder"));
    else fireEvent.keyDown(input, { key: "Escape" });
    await waitFor(() => expect(getDraftLeave()?.canSave).toBe(false));
    await act(async () => resolveDraftLeave("continue"));
    expect(screen.getByTestId("task-panel-folder-input")).toHaveValue("待建分组");
    expect(useStore.getState().taskFolders).toEqual([]);
  });
});
