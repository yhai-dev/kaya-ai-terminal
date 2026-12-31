import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { LegacyCutoverControls } from "../LegacyCutoverControls";
import { invokeMock } from "../../test/setup";
import { useStore } from "../../lib/store";
import type { CutoverStatus } from "../../lib/coordination";
import { SettingsNavigationHarness } from "../../test/SettingsNavigationHarness";
import { getDraftLeave, resolveDraftLeave } from "../../lib/navigationDrafts";

let status: CutoverStatus;
let imports: unknown[];
let failImport: boolean;
afterEach(() => resolveDraftLeave("continue"));

beforeEach(() => {
  status = {
    snapshot: { authority: "legacy", writer_epoch: 0, tombstone: false },
    direction: null, legacy_gate_version: null, coordination_writes: false,
    reverse_ready: false, reverse_checkpoint: null,
  };
  imports = [];
  failImport = false;
  useStore.setState({ todoList: [], llmStreaming: false });
  invokeMock.mockImplementation(async (cmd, payload) => {
    if (cmd === "coordination_cutover_status") return structuredClone(status);
    if (cmd === "coordination_scheduling_authority") return structuredClone(status.snapshot);
    if (cmd === "coordination_cutover_begin") {
      expect(payload).toEqual({ args: { expected_writer_epoch: 0, legacy_gate_version: "legacy-writer-gate-v1" } });
      status = { ...status, direction: "forward", snapshot: { authority: "migrating", writer_epoch: 1, tombstone: true } };
      return structuredClone(status);
    }
    if (cmd === "coordination_cutover_import") {
      if (failImport) throw new Error("import_failed");
      imports.push(payload);
      return { status: structuredClone(status), records: [], duplicate: false };
    }
    if (cmd === "coordination_cutover_complete") {
      expect(payload).toEqual({ args: { expected_writer_epoch: 1 } });
      status = { ...status, direction: null, snapshot: { authority: "coordination", writer_epoch: 1, tombstone: true } };
      return structuredClone(status);
    }
    if (cmd === "coordination_cutover_abort") {
      status = { ...status, direction: null, snapshot: { authority: "legacy", writer_epoch: 2, tombstone: false } };
      return structuredClone(status);
    }
  });
});

describe("legacy cutover controls", () => {
  it("核验说明离开只能继续或放弃，不以通用保存确认执行结束", async () => {
    status = { ...status, direction: "forward", snapshot: { authority: "migrating", writer_epoch: 1, tombstone: true }, reconciliation_required: [{ work_item_id: "wi_legacy", work_revision: 2, goal_summary: "旧任务" }] };
    render(<SettingsNavigationHarness><LegacyCutoverControls /></SettingsNavigationHarness>);
    fireEvent.change(await screen.findByLabelText("执行核验说明"), { target: { value: "尚未提交的说明" } });
    fireEvent.click(screen.getByText("Leave editor"));
    await waitFor(() => expect(getDraftLeave()?.canSave).toBe(false));
    await act(async () => resolveDraftLeave("discard"));
    expect(await screen.findByText("Destination reached")).toBeInTheDocument();
    expect(invokeMock.mock.calls.filter(([cmd]) => /cutover_(begin|reconcile|complete|import)/.test(cmd))).toEqual([]);
  });
  it("打开设置只读状态，用户点击后才冻结并迁移旧快照", async () => {
    await useStore.getState().addAgentTodo({ title: "联调", brief: "私有正文", target: { agentId: "kimi-code" } });
    render(<LegacyCutoverControls />);
    const start = await screen.findByRole("button", { name: "迁移任务队列" });
    expect(imports).toEqual([]);
    fireEvent.click(start);
    await screen.findByText("已使用实验性协调队列");
    expect(imports).toHaveLength(1);
    expect(JSON.stringify(imports)).not.toContain("私有正文");
    expect(useStore.getState().todoList).toHaveLength(1);
  });

  it("导入失败保持 migrating，重开后可继续同一批次", async () => {
    failImport = true;
    const first = render(<LegacyCutoverControls />);
    fireEvent.click(await screen.findByRole("button", { name: "迁移任务队列" }));
    // begin返回后便会出现disabled的继续按钮；必须等真实import失败收口，
    // 再模拟重开，否则慢crypto时首轮尚未导入就被测试改成成功。
    await screen.findByRole("alert");
    await waitFor(() => expect(screen.getByRole("button", { name: "继续迁移" })).toBeEnabled());
    expect(status.snapshot.authority).toBe("migrating");
    first.unmount();
    failImport = false;
    render(<LegacyCutoverControls />);
    fireEvent.click(await screen.findByRole("button", { name: "继续迁移" }));
    await screen.findByText("已使用实验性协调队列");
    expect(imports).toHaveLength(1);
  });

  it("migrating 可取消；coordination 不提供直接恢复旧写者", async () => {
    status = { ...status, direction: "forward", snapshot: { authority: "migrating", writer_epoch: 1, tombstone: true } };
    const view = render(<LegacyCutoverControls />);
    fireEvent.click(await screen.findByRole("button", { name: "取消迁移" }));
    await screen.findByRole("button", { name: "迁移任务队列" });
    view.unmount();
    status = { ...status, snapshot: { authority: "coordination", writer_epoch: 3, tombstone: true } };
    render(<LegacyCutoverControls />);
    await screen.findByText("已使用实验性协调队列");
    expect(screen.queryByRole("button", { name: "取消迁移" })).toBeNull();
  });

  it("Chat 在飞时不能切换任务写权威", async () => {
    useStore.setState({ llmStreaming: true });
    render(<LegacyCutoverControls />);
    const start = await screen.findByRole("button", { name: "迁移任务队列" });
    expect(start).toBeDisabled();
    await act(async () => { useStore.setState({ llmStreaming: false }); });
    await waitFor(() => expect(start).toBeEnabled());
  });

  it("长旧队列分批导入，所有批次完成后才切换权威", async () => {
    useStore.setState({ todoList: Array.from({ length: 513 }, (_, index) => ({
      id: `todo-${index}`, title: `任务 ${index}`, brief: "正文", target: { agentId: "kimi-code" },
      state: "pending" as const, everDispatched: false, attempts: 0, createdAt: index,
    })) });
    render(<LegacyCutoverControls />);
    fireEvent.click(await screen.findByRole("button", { name: "迁移任务队列" }));
    await screen.findByText("已使用实验性协调队列");
    expect(imports).toHaveLength(2);
    expect((imports[0] as { args: { batch: { records: unknown[] } } }).args.batch.records).toHaveLength(512);
    expect((imports[1] as { args: { batch: { records: unknown[] } } }).args.batch.records).toHaveLength(1);
  });
  it("旧状态读取晚到不覆盖迁移完成的新状态", async () => {
    let resolveOld!: (value: CutoverStatus) => void;
    const old = structuredClone(status);
    invokeMock.mockImplementationOnce(() => new Promise<CutoverStatus>((resolve) => { resolveOld = resolve; }));
    render(<LegacyCutoverControls />);
    fireEvent.click(screen.getByRole("button", { name: "刷新队列状态" }));
    fireEvent.click(await screen.findByRole("button", { name: "迁移任务队列" }));
    await screen.findByText("已使用实验性协调队列");
    await act(async () => { resolveOld(old); });
    expect(screen.queryByRole("button", { name: "迁移任务队列" })).toBeNull();
  });

  it("已有协调写入的未完成迁移只能继续，不能取消", async () => {
    status = { ...status, coordination_writes: true, direction: "forward", snapshot: { authority: "migrating", writer_epoch: 1, tombstone: true } };
    render(<LegacyCutoverControls />);
    expect(await screen.findByRole("button", { name: "继续迁移" })).toBeEnabled();
    expect(screen.queryByRole("button", { name: "取消迁移" })).toBeNull();
  });

  it("可能已投递的迁移记录必须逐条填写核验说明并确认原执行结束", async () => {
    status = { ...status, coordination_writes: true, direction: "forward", snapshot: { authority: "migrating", writer_epoch: 1, tombstone: true }, reconciliation_required: [{ work_item_id: "wi_legacy", work_revision: 2, goal_summary: "旧任务" }] };
    const base = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation(async (command, payload) => {
      if (command === "coordination_cutover_reconcile") {
        expect(payload).toEqual({ args: { expected_writer_epoch: 1, work_item_id: "wi_legacy", expected_work_revision: 2, evidence_summary: "在原设备确认进程与子任务均结束", confirmed_execution_ended: true } });
        status = { ...status, reconciliation_required: [] };
        return structuredClone(status);
      }
      return base(command, payload);
    });
    render(<LegacyCutoverControls />);
    const confirm = await screen.findByRole("button", { name: "确认执行已结束" });
    expect(confirm).toBeDisabled();
    expect(screen.getByRole("button", { name: "继续迁移" })).toBeDisabled();
    fireEvent.change(screen.getByLabelText("执行核验说明"), { target: { value: "在原设备确认进程与子任务均结束" } });
    expect(confirm).toBeDisabled();
    fireEvent.click(screen.getByLabelText("我已核对原执行及全部子进程均已结束"));
    fireEvent.click(confirm);
    await waitFor(() => expect(screen.queryByTestId("legacy-reconciliation")).toBeNull());
    expect(screen.getByRole("button", { name: "继续迁移" })).toBeEnabled();
    expect(invokeMock.mock.calls.some(([command]) => command === "coordination_cutover_complete")).toBe(false);
  });

});
