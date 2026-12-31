import { beforeEach, describe, expect, it, vi } from "vitest";
import { render, screen, fireEvent, within } from "@testing-library/react";
import { act } from "react";
import { TaskPanel } from "../TaskPanel";
import { useStore } from "../../lib/store";
import { resolveConfirm, __resetConfirmDialogForTests } from "../../lib/confirmDialog";

describe("TaskPanel", () => {
  beforeEach(() => {
    useStore.setState({ tasks: [], taskFolders: [], taskPanelOpen: true });
    __resetConfirmDialogForTests();
  });

  it("renders empty state", () => {
    render(<TaskPanel />);
    expect(screen.getByTestId("task-panel-empty")).toBeTruthy();
  });

  it("adds a task on Enter", () => {
    render(<TaskPanel />);
    fireEvent.change(screen.getByTestId("task-panel-add-input"), { target: { value: "写周报" } });
    fireEvent.keyDown(screen.getByTestId("task-panel-add-input"), { key: "Enter" });
    expect(useStore.getState().tasks.map((t) => t.title)).toEqual(["写周报"]);
  });

  it("IME composing Enter does not add a task", () => {
    render(<TaskPanel />);
    fireEvent.change(screen.getByTestId("task-panel-add-input"), { target: { value: "写周报" } });
    // jsdom 的 KeyboardEvent 只读属性( isComposing/keyCode )无法通过
    // fireEvent.keyDown 的 init 直接赋值,用 defineProperty 覆盖为 IME 态。
    const ev = new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true });
    Object.defineProperty(ev, "isComposing", { value: true });
    fireEvent(screen.getByTestId("task-panel-add-input"), ev);
    expect(useStore.getState().tasks).toHaveLength(0);
  });

  it("IME legacy keyCode 229 Enter does not add a task", () => {
    render(<TaskPanel />);
    fireEvent.change(screen.getByTestId("task-panel-add-input"), { target: { value: "写周报" } });
    const ev = new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true });
    Object.defineProperty(ev, "keyCode", { value: 229 });
    fireEvent(screen.getByTestId("task-panel-add-input"), ev);
    expect(useStore.getState().tasks).toHaveLength(0);
  });

  it("toggles and deletes a task", () => {
    useStore.getState().addTasks(["a"]);
    render(<TaskPanel />);
    fireEvent.click(screen.getByTestId("task-toggle"));
    expect(useStore.getState().tasks[0]!.completed).toBe(true);
    fireEvent.click(screen.getByTestId("task-delete"));
    expect(useStore.getState().tasks).toHaveLength(0);
  });

  it("in-progress button toggles the badge; hidden once completed (v36)", () => {
    useStore.getState().addTasks(["a"]);
    render(<TaskPanel />);
    // 未完成时显示 ▶ 按钮;点击后 badge 出现,按钮变 ⏸。
    const btn = screen.getByTestId("task-in-progress");
    expect(btn.textContent).toBe("▶");
    expect(screen.queryByTestId("task-in-progress-badge")).toBeNull();
    act(() => fireEvent.click(btn));
    expect(useStore.getState().tasks[0]!.inProgress).toBe(true);
    expect(screen.getByTestId("task-in-progress").textContent).toBe("⏸");
    expect(screen.getByTestId("task-in-progress-badge")).toBeTruthy();
    // 勾选完成:互斥清掉 inProgress,按钮与 badge 都消失。
    act(() => fireEvent.click(screen.getByTestId("task-toggle")));
    expect(useStore.getState().tasks[0]!.inProgress).toBe(false);
    expect(screen.queryByTestId("task-in-progress")).toBeNull();
    expect(screen.queryByTestId("task-in-progress-badge")).toBeNull();
  });

  it("cancelling in-progress via the button returns to plain pending (v36)", () => {
    useStore.getState().addTasks(["a"]);
    render(<TaskPanel />);
    act(() => fireEvent.click(screen.getByTestId("task-in-progress")));
    act(() => fireEvent.click(screen.getByTestId("task-in-progress")));
    expect(useStore.getState().tasks[0]!.inProgress).toBe(false);
    expect(screen.queryByTestId("task-in-progress-badge")).toBeNull();
  });

  it("Escape cancels edit without committing", () => {
    useStore.getState().addTasks(["a"]);
    render(<TaskPanel />);
    fireEvent.click(screen.getByTestId("task-edit"));
    fireEvent.change(screen.getByTestId("task-edit-input"), { target: { value: "b" } });
    fireEvent.keyDown(screen.getByTestId("task-edit-input"), { key: "Escape" });
    expect(useStore.getState().tasks[0]!.title).toBe("a");
  });

  it("inline edit commits on Enter", () => {
    useStore.getState().addTasks(["a"]);
    render(<TaskPanel />);
    fireEvent.click(screen.getByTestId("task-edit"));
    fireEvent.change(screen.getByTestId("task-edit-input"), { target: { value: "b" } });
    fireEvent.keyDown(screen.getByTestId("task-edit-input"), { key: "Enter" });
    expect(useStore.getState().tasks[0]!.title).toBe("b");
  });

  it("IME composing Enter does not commit inline edit", () => {
    useStore.getState().addTasks(["a"]);
    render(<TaskPanel />);
    fireEvent.click(screen.getByTestId("task-edit"));
    fireEvent.change(screen.getByTestId("task-edit-input"), { target: { value: "b" } });
    const ev = new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true });
    Object.defineProperty(ev, "isComposing", { value: true });
    fireEvent(screen.getByTestId("task-edit-input"), ev);
    expect(useStore.getState().tasks[0]!.title).toBe("a");
  });

  it("empty-title commit is a no-op", () => {
    useStore.getState().addTasks(["a"]);
    render(<TaskPanel />);
    fireEvent.click(screen.getByTestId("task-edit"));
    fireEvent.change(screen.getByTestId("task-edit-input"), { target: { value: "   " } });
    fireEvent.keyDown(screen.getByTestId("task-edit-input"), { key: "Enter" });
    expect(useStore.getState().tasks[0]!.title).toBe("a");
  });

  it("double-click title enters edit", () => {
    useStore.getState().addTasks(["a"]);
    render(<TaskPanel />);
    fireEvent.doubleClick(screen.getByText("a"));
    expect(screen.getByTestId("task-edit-input")).toBeTruthy();
  });

  it("title carries full-text tooltip; editing row gets --editing modifier (2026-08-20)", () => {
    useStore.getState().addTasks(["很长的任务标题"]);
    render(<TaskPanel />);
    const titleSpan = screen.getByText("很长的任务标题");
    // 超 2 行的标题靠 title 属性兜底,span 上始终带完整原文。
    expect(titleSpan.getAttribute("title")).toBe("很长的任务标题");
    const li = titleSpan.closest("li");
    expect(li!.className).not.toContain("task-panel-item--editing");
    fireEvent.click(screen.getByTestId("task-edit"));
    // 编辑态修饰类让操作按钮让位,输入框占满整行(CSS 侧契约)。
    expect(li!.className).toContain("task-panel-item--editing");
  });

  it("Escape closes the panel", () => {
    render(<TaskPanel />);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(useStore.getState().taskPanelOpen).toBe(false);
  });

  it("backdrop click closes the panel", () => {
    render(<TaskPanel />);
    fireEvent.click(screen.getByTestId("task-panel-backdrop"));
    expect(useStore.getState().taskPanelOpen).toBe(false);
  });

  it("creates a folder via the new-folder inline input", () => {
    render(<TaskPanel />);
    fireEvent.click(screen.getByTestId("task-panel-new-folder"));
    fireEvent.change(screen.getByTestId("task-panel-folder-input"), { target: { value: "工作" } });
    fireEvent.keyDown(screen.getByTestId("task-panel-folder-input"), { key: "Enter" });
    expect(useStore.getState().taskFolders.map((f) => f.name)).toEqual(["工作"]);
  });

  it("adds a task into the selected folder", () => {
    useStore.getState().addFolder("工作");
    const folderId = useStore.getState().taskFolders[0]!.id;
    render(<TaskPanel />);
    fireEvent.change(screen.getByTestId("task-panel-folder-select"), { target: { value: folderId } });
    fireEvent.change(screen.getByTestId("task-panel-add-input"), { target: { value: "写周报" } });
    fireEvent.keyDown(screen.getByTestId("task-panel-add-input"), { key: "Enter" });
    expect(useStore.getState().tasks[0]!.folderId).toBe(folderId);
  });

  it("folder select filters the visible groups; new task lands in the filtered folder (2026-08-20)", () => {
    useStore.getState().addFolder("工作");
    const folderId = useStore.getState().taskFolders[0]!.id;
    useStore.getState().addTasks(["组内任务"], folderId);
    useStore.getState().addTasks(["未分组任务"]);
    render(<TaskPanel />);
    const select = () =>
      screen.getByTestId("task-panel-folder-select") as HTMLSelectElement;
    // 默认「全部」:两组都可见。
    expect(select().value).toBe("all");
    expect(screen.getByText("组内任务")).toBeTruthy();
    expect(screen.getByText("未分组任务")).toBeTruthy();
    // 过滤到具体文件夹:未分组任务隐藏。
    fireEvent.change(select(), { target: { value: folderId } });
    expect(screen.getByText("组内任务")).toBeTruthy();
    expect(screen.queryByText("未分组任务")).toBeNull();
    // 该视图下新建任务落进当前文件夹。
    fireEvent.change(screen.getByTestId("task-panel-add-input"), { target: { value: "新任务" } });
    fireEvent.keyDown(screen.getByTestId("task-panel-add-input"), { key: "Enter" });
    expect(useStore.getState().tasks.at(-1)!.folderId).toBe(folderId);
    // 过滤「未分组」:文件夹块整体隐藏。
    fireEvent.change(select(), { target: { value: "" } });
    expect(screen.queryByText("组内任务")).toBeNull();
    expect(screen.getByText("未分组任务")).toBeTruthy();
  });

  it("sorts tasks for display: in-progress first, pending middle, completed last; store order untouched (2026-08-20)", () => {
    useStore.getState().addTasks(["未开始1", "已完成1", "未开始2", "未开始3"]);
    const [t1, t2, t3, t4] = useStore.getState().tasks;
    useStore.getState().toggleTask(t2!.id); // → 已完成
    useStore.getState().toggleTaskInProgress(t3!.id); // → 进行中
    const storeOrder = useStore.getState().tasks.map((t) => t.title);
    const { container } = render(<TaskPanel />);
    const titles = Array.from(
      container.querySelectorAll(".task-panel-item-title"),
    ).map((el) => el.textContent);
    // 进行中(未开始2)> 未开始(未开始1、未开始3 保持原相对顺序)> 已完成。
    expect(t1!.title).toBe("未开始1");
    expect(t4!.title).toBe("未开始3");
    expect(titles).toEqual(["未开始2", "未开始1", "未开始3", "已完成1"]);
    // 展示排序不改 store 顺序。
    expect(useStore.getState().tasks.map((t) => t.title)).toEqual(storeOrder);
  });

  it("filtering to 未分组 targets new tasks to ungrouped; shows empty state when none exist (2026-08-20)", () => {
    useStore.getState().addFolder("工作");
    const folderId = useStore.getState().taskFolders[0]!.id;
    useStore.getState().addTasks(["组内任务"], folderId);
    render(<TaskPanel />);
    const select = () =>
      screen.getByTestId("task-panel-folder-select") as HTMLSelectElement;
    fireEvent.change(select(), { target: { value: "" } });
    // 组内任务被过滤掉、未分组为空 → 空态提示而不是空白面板(review 2026-08-20)。
    expect(screen.getByTestId("task-panel-empty")).toBeTruthy();
    expect(screen.queryByText("组内任务")).toBeNull();
    // 该视图下新建落到未分组,面板随即展示它。
    fireEvent.change(screen.getByTestId("task-panel-add-input"), { target: { value: "新任务" } });
    fireEvent.keyDown(screen.getByTestId("task-panel-add-input"), { key: "Enter" });
    expect(useStore.getState().tasks.at(-1)!.folderId).toBeNull();
    expect(screen.getByText("新任务")).toBeTruthy();
  });

  it("collapses and expands a folder via its header", () => {
    useStore.getState().addFolder("工作");
    const folderId = useStore.getState().taskFolders[0]!.id;
    useStore.getState().addTasks(["写周报"], folderId);
    render(<TaskPanel />);
    expect(screen.getByText("写周报")).toBeTruthy();
    fireEvent.click(screen.getByTestId("task-folder-header"));
    expect(useStore.getState().taskFolders[0]!.collapsed).toBe(true);
    expect(screen.queryByText("写周报")).toBeNull();
    fireEvent.click(screen.getByTestId("task-folder-header"));
    expect(screen.getByText("写周报")).toBeTruthy();
  });

  it("deletes an empty folder without confirmation", () => {
    useStore.getState().addFolder("工作");
    render(<TaskPanel />);
    fireEvent.click(screen.getByTestId("task-folder-delete"));
    expect(useStore.getState().taskFolders).toHaveLength(0);
  });

  it("deleting a folder with tasks asks for confirmation and moves tasks back to ungrouped", async () => {
    useStore.getState().addFolder("工作");
    const folderId = useStore.getState().taskFolders[0]!.id;
    useStore.getState().addTasks(["写周报"], folderId);
    render(<TaskPanel />);
    fireEvent.click(screen.getByTestId("task-folder-delete"));
    // 确认弹窗打开期间,文件夹与任务都还在。
    expect(useStore.getState().taskFolders).toHaveLength(1);
    resolveConfirm(true);
    await vi.waitFor(() => {
      expect(useStore.getState().taskFolders).toHaveLength(0);
    });
    // 不级联:任务移回未分组。
    expect(useStore.getState().tasks[0]!.folderId).toBeNull();
  });

  it("cancelling the folder delete confirmation keeps the folder", async () => {
    useStore.getState().addFolder("工作");
    const folderId = useStore.getState().taskFolders[0]!.id;
    useStore.getState().addTasks(["写周报"], folderId);
    render(<TaskPanel />);
    fireEvent.click(screen.getByTestId("task-folder-delete"));
    resolveConfirm(false);
    await vi.waitFor(() => {
      // 等 onDelete 的 await 链跑完(断言一个可观察的后续状态)。
      expect(useStore.getState().taskFolders[0]!.id).toBe(folderId);
    });
    expect(useStore.getState().tasks[0]!.folderId).toBe(folderId);
  });

  it("moves a task to a folder via the row select", () => {
    useStore.getState().addFolder("工作");
    const folderId = useStore.getState().taskFolders[0]!.id;
    useStore.getState().addTasks(["a"]);
    render(<TaskPanel />);
    fireEvent.change(screen.getByTestId("task-move"), { target: { value: folderId } });
    expect(useStore.getState().tasks[0]!.folderId).toBe(folderId);
  });

  it("deleting the selected folder resets the filter select to 全部; new task lands ungrouped (review 2026-08-19)", () => {
    // 回归:folderFilter 是局部 state,文件夹删除后 select 显示空白
    // 但 state 仍是死 id —— 修复后 select 归位「全部」,新任务
    // folderId 为 null(store 层也拦,双保险)。用两个文件夹,保证
    // 删除后 select 仍然渲染(才是 stale-value 的真正场景)。
    useStore.getState().addFolder("工作");
    useStore.getState().addFolder("生活");
    const folderId = useStore.getState().taskFolders[0]!.id;
    render(<TaskPanel />);
    const select = () =>
      screen.getByTestId("task-panel-folder-select") as HTMLSelectElement;
    fireEvent.change(select(), { target: { value: folderId } });
    expect(select().value).toBe(folderId);
    // 空文件夹删除不需要确认。
    fireEvent.click(screen.getAllByTestId("task-folder-delete")[0]!);
    expect(select().value).toBe("all");
    fireEvent.change(screen.getByTestId("task-panel-add-input"), {
      target: { value: "写周报" },
    });
    fireEvent.keyDown(screen.getByTestId("task-panel-add-input"), {
      key: "Enter",
    });
    expect(useStore.getState().tasks[0]!.folderId).toBeNull();
    // 任务在未分组区可见(修复前会永久消失)。
    expect(screen.getByText("写周报")).toBeTruthy();
  });

  it("renames a folder via the inline edit", () => {
    useStore.getState().addFolder("工作");
    const folderId = useStore.getState().taskFolders[0]!.id;
    render(<TaskPanel />);
    fireEvent.click(screen.getByTestId("task-folder-rename"));
    fireEvent.change(screen.getByTestId("task-folder-rename-input"), { target: { value: "生活" } });
    fireEvent.keyDown(screen.getByTestId("task-folder-rename-input"), { key: "Enter" });
    expect(useStore.getState().taskFolders[0]!.name).toBe("生活");
    expect(useStore.getState().taskFolders[0]!.id).toBe(folderId);
  });

  it("归档按钮把任务移出主列表并进「已归档」section(v46)", () => {
    useStore.getState().addTasks(["活跃任务", "要归档的"]);
    render(<TaskPanel />);
    // 归档其中一个任务。
    fireEvent.click(screen.getAllByTestId("task-archive")[1]!);
    expect(useStore.getState().tasks[1]!.archived).toBe(true);
    // 主列表只剩活跃任务;「已归档」section 出现(默认折叠,标题不可见)。
    expect(screen.getByText("活跃任务")).toBeTruthy();
    expect(screen.queryByText("要归档的")).toBeNull();
    expect(screen.getByTestId("task-archived-section")).toBeTruthy();
    expect(screen.getByTestId("task-archived-count").textContent).toBe("1 项");
    // 展开后归档任务出现在 section 里,操作区只有恢复/删除
    // (勾选/进行中/编辑/分组对不可见的归档任务没有意义)。
    fireEvent.click(screen.getByTestId("task-archived-header"));
    const section = screen.getByTestId("task-archived-section");
    expect(within(section).getByText("要归档的")).toBeTruthy();
    expect(within(section).getByTestId("task-unarchive")).toBeTruthy();
    expect(within(section).getByTestId("task-delete")).toBeTruthy();
    expect(within(section).queryByTestId("task-toggle")).toBeNull();
    expect(within(section).queryByTestId("task-in-progress")).toBeNull();
    expect(within(section).queryByTestId("task-edit")).toBeNull();
    expect(within(section).queryByTestId("task-archive")).toBeNull();
    expect(within(section).queryByTestId("task-move")).toBeNull();
  });

  it("恢复把任务带回主列表,归档 section 随之消失(v46)", () => {
    useStore.getState().addTasks(["a"]);
    const id = useStore.getState().tasks[0]!.id;
    useStore.getState().toggleTaskArchived(id);
    render(<TaskPanel />);
    fireEvent.click(screen.getByTestId("task-archived-header"));
    fireEvent.click(screen.getByTestId("task-unarchive"));
    expect(useStore.getState().tasks[0]!.archived).toBe(false);
    // 空归档 → section 不渲染;任务回到主列表(带勾选框)。
    expect(screen.queryByTestId("task-archived-section")).toBeNull();
    expect(screen.getByText("a")).toBeTruthy();
    expect(screen.getByTestId("task-toggle")).toBeTruthy();
  });

  it("header 计数只算未归档(v46)", () => {
    useStore.getState().addTasks(["a", "b", "c"]);
    useStore.getState().toggleTaskArchived(useStore.getState().tasks[1]!.id);
    render(<TaskPanel />);
    expect(screen.getByTestId("task-panel-count").textContent).toBe("2 项");
    expect(screen.getByTestId("task-archived-count").textContent).toBe("1 项");
  });

  it("「已归档」section 折叠/展开切换(v46)", () => {
    useStore.getState().addTasks(["a"]);
    useStore.getState().toggleTaskArchived(useStore.getState().tasks[0]!.id);
    render(<TaskPanel />);
    // 默认折叠:section 在、任务标题不在。
    expect(screen.getByTestId("task-archived-section")).toBeTruthy();
    expect(screen.queryByText("a")).toBeNull();
    // 展开 → 标题可见;再点 → 重新折叠。
    fireEvent.click(screen.getByTestId("task-archived-header"));
    expect(screen.getByText("a")).toBeTruthy();
    fireEvent.click(screen.getByTestId("task-archived-header"));
    expect(screen.queryByText("a")).toBeNull();
  });

  it("空归档不渲染「已归档」section(v46)", () => {
    useStore.getState().addTasks(["a"]);
    render(<TaskPanel />);
    expect(screen.queryByTestId("task-archived-section")).toBeNull();
  });

  it("文件夹内任务归档后同样移出主列表,组头计数不含归档(v46)", () => {
    useStore.getState().addFolder("工作");
    const folderId = useStore.getState().taskFolders[0]!.id;
    useStore.getState().addTasks(["组内a", "组内b"], folderId);
    useStore.getState().toggleTaskArchived(useStore.getState().tasks[0]!.id);
    render(<TaskPanel />);
    expect(screen.getByTestId("task-folder-count").textContent).toBe("1 项");
    expect(screen.getByText("组内b")).toBeTruthy();
    expect(screen.queryByText("组内a")).toBeNull();
    // 归档任务集中在底部 section,组头计数不受影响(展开 section 可见)。
    fireEvent.click(screen.getByTestId("task-archived-header"));
    expect(screen.getByText("组内a")).toBeTruthy();
  });
});
