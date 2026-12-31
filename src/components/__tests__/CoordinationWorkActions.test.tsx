import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { invokeMock } from "../../test/setup";
import { CoordinationWorkActions } from "../CoordinationWorkActions";
import type { WorkItemView } from "../../lib/coordinationTypes";
const item = { work_item_id: "wi_1", mode: "managed", lifecycle: "open", revision: 3, mandate: { revision: 2, status: "active", project_scope: ["prj_1"], action_scope: ["dispatch"] } } as WorkItemView;
describe("local work actions", () => {
  beforeEach(() => { invokeMock.mockReset(); invokeMock.mockImplementation(async (command) => command === "coordination_work_refs_get" ? { artifacts: [], evidence_refs: [] } : {}); });
  it("缺少原生后代终止证明时明确禁用已派发工作的完成操作", async () => {
    const active = { ...item, assignment: {
      assignment_id: "as_active", state: "running", revision: 1,
      agent_instance: { device_id: "dev_a", pane_id: "pane_a", agent_id: "claude-code", generation: "42:100", native_session_id: null },
      mode: "dispatched", attempt: 1, recovery_of: null, claim_id: "clm_a", latest_report: null,
      started_at: "2026-11-03T00:00:00Z", ended_at: null, end_reason: null,
    } } as WorkItemView;
    render(<CoordinationWorkActions item={active} onChanged={vi.fn(async () => {})} />);
    await screen.findByText(/全部后代终止证明尚未支持|Windows 当前无法核实整个进程树退出/);
    await act(async () => { await Promise.resolve(); });
    fireEvent.change(screen.getByLabelText("已核验的证据摘要"), { target: { value: "已经人工检查" } });
    fireEvent.click(screen.getByLabelText("我已核验本任务结束，后台子任务均已收口"));
    expect(screen.getByRole("button", { name: "确认验收并结束工作" })).toBeDisabled();
  });
  it("requires explicit verified completion and sends exact work/mandate revisions", async () => {
    render(<CoordinationWorkActions item={item} onChanged={vi.fn(async () => {})} />);
    expect(screen.getByRole("button", { name: "确认验收并结束工作" })).toBeDisabled();
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("coordination_work_refs_get", { args: { work_item_id: "wi_1" } }));
    fireEvent.change(screen.getByLabelText("已核验的证据摘要"), { target: { value: "已检查测试报告并确认任务结束" } });
    fireEvent.click(screen.getByLabelText("我已核验本任务结束，后台子任务均已收口"));
    fireEvent.click(screen.getByRole("button", { name: "确认验收并结束工作" }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("coordination_work_confirm_complete", { args: { work_item_id: "wi_1", expected_work_revision: 3, expected_mandate_revision: 2, evidence_summary: "已检查测试报告并确认任务结束", artifact_refs: [], evidence_refs: [] } }));
  });
  it("stop is a scoped local action and does not invoke chat", async () => {
    render(<CoordinationWorkActions item={item} onChanged={vi.fn(async () => {})} />);
    fireEvent.click(screen.getByRole("button", { name: "停止此工作" }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("coordination_work_stop", { args: { work_item_id: "wi_1", expected_work_revision: 3, expected_mandate_revision: 2 } }));
    expect(invokeMock.mock.calls.every(([command]) => command === "coordination_work_refs_get" || command === "coordination_work_stop")).toBe(true);
  });
  it("卸载重开恢复本工作持久产物与证据，验收提交全部登记引用", async () => {
    const artifact = { artifact_id: "art_saved", kind: "file_set", logical_name: "测试报告", revision: 1, content_hash: "a".repeat(64) };
    invokeMock.mockImplementation(async (command) => command === "coordination_work_refs_get" ? { artifacts: [artifact], evidence_refs: ["ev_saved"] } : {});
    const first = render(<CoordinationWorkActions item={item} onChanged={vi.fn(async () => {})} />);
    first.unmount();
    render(<CoordinationWorkActions item={item} onChanged={vi.fn(async () => {})} />);
    await screen.findByText("测试报告 · art_saved");
    expect(screen.getByText("ev_saved")).toBeInTheDocument();
    fireEvent.change(screen.getByLabelText("已核验的证据摘要"), { target: { value: "核验已登记报告" } });
    fireEvent.click(screen.getByLabelText("我已核验本任务结束，后台子任务均已收口"));
    fireEvent.click(screen.getByRole("button", { name: "确认验收并结束工作" }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("coordination_work_confirm_complete", { args: { work_item_id: "wi_1", expected_work_revision: 3, expected_mandate_revision: 2, evidence_summary: "核验已登记报告", artifact_refs: [artifact], evidence_refs: ["ev_saved"] } }));
  });

});
