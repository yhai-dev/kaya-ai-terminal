import { beforeEach, describe, expect, it } from "vitest";
import { invokeMock } from "../../test/setup";
import { coordinationCutoverReconcile } from "../coordination";

describe("legacy manual reconciliation wire", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    invokeMock.mockResolvedValue({ snapshot: { authority: "migrating", writer_epoch: 4, tombstone: true } });
  });

  it("binds explicit local confirmation to the exact cutover epoch and work revision", async () => {
    const args = { expected_writer_epoch: 4, work_item_id: "wi_migration", expected_work_revision: 2, evidence_summary: "已逐项核对原执行及全部子进程均已结束", confirmed_execution_ended: true };
    await coordinationCutoverReconcile(args);
    expect(invokeMock).toHaveBeenCalledWith("coordination_cutover_reconcile", { args });
  });
});
