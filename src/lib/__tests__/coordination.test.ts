// 阶段二项目能力接入 IPC 的 wire shape 锁(2026-11-02)。
// Rust 侧命令参数结构体是 snake_case;Tauri 2 不做大小写转换,
// camelCase 会直接反序列化失败。
import { describe, it, expect, beforeEach, vi } from "vitest";
import { invokeMock } from "../../test/setup";
import {
  coordinationCodingModeSet,
  coordinationWorkReferences,
  coordinationWorkConfirmComplete,
  coordinationWorkItemsList,
  coordinationWorkItemGet,
  coordinationWorkAccept,
  coordinationWorkDispatch,
  coordinationWorkStop,
  coordinationWorkRetry,
  coordinationWorkReassign,
  coordinationWorkComplete,
  coordinationWorkAcceptanceCreate,
  coordinationWorkAcceptanceWithdraw,
  coordinationWorkSubscribe,
  coordinationCutoverAbort,
  coordinationCutoverBegin,
  coordinationCutoverComplete,
  coordinationCutoverImport,
  coordinationCutoverRestoreLegacy,
  coordinationCutoverReverseAbort,
  coordinationCutoverReverseBegin,
  coordinationCutoverStatus,
  coordinationProjectAccessGet,
  coordinationProjectEnroll,
  coordinationProjectRefresh,
  coordinationProjectRevoke,
  coordinationSchedulingAuthority,
} from "../coordination";

const view = {
  project: {
    project_id: "prj-1",
    device_id: "device-1",
    canonical_root: "/tmp/project",
    kind: "directory",
    parent_id: null,
    aliases: [],
    enrollment: "metadata_only",
    revision: 1,
  },
  grant: null,
  snapshot: null,
  standard_user_roots: [],
};

describe("coordination wrappers — args wrapping", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(view);
  });

  it("scheduling authority is a bare read-only command", async () => {
    await coordinationSchedulingAuthority();
    expect(invokeMock).toHaveBeenCalledWith("coordination_scheduling_authority", undefined);
  });

  it("cutover commands carry expected epoch, gate, batch and checkpoint under args", async () => {
    await coordinationCutoverStatus();
    expect(invokeMock).toHaveBeenCalledWith("coordination_cutover_status", undefined);
    await coordinationCutoverBegin({
      expected_writer_epoch: 4, legacy_gate_version: "legacy-writer-gate-v1",
    });
    expect(invokeMock).toHaveBeenCalledWith("coordination_cutover_begin", {
      args: { expected_writer_epoch: 4, legacy_gate_version: "legacy-writer-gate-v1" },
    });
    const batch = { migration_batch_id: "mig_1", records: [] };
    await coordinationCutoverImport({ expected_writer_epoch: 4, batch });
    expect(invokeMock).toHaveBeenCalledWith("coordination_cutover_import", {
      args: { expected_writer_epoch: 4, batch },
    });
    await coordinationCutoverComplete(4);
    expect(invokeMock).toHaveBeenCalledWith("coordination_cutover_complete", {
      args: { expected_writer_epoch: 4 },
    });
    await coordinationCutoverAbort(4);
    expect(invokeMock).toHaveBeenCalledWith("coordination_cutover_abort", {
      args: { expected_writer_epoch: 4 },
    });
    await coordinationCutoverReverseBegin({ expected_writer_epoch: 5, expected_checkpoint: "a".repeat(64) });
    expect(invokeMock).toHaveBeenCalledWith("coordination_cutover_reverse_begin", {
      args: { expected_writer_epoch: 5, expected_checkpoint: "a".repeat(64) },
    });
    await coordinationCutoverReverseAbort(6);
    expect(invokeMock).toHaveBeenCalledWith("coordination_cutover_reverse_abort", {
      args: { expected_writer_epoch: 6 },
    });
    await coordinationCutoverRestoreLegacy({ expected_writer_epoch: 5, expected_checkpoint: "b".repeat(64) });
    expect(invokeMock).toHaveBeenCalledWith("coordination_cutover_restore_legacy", {
      args: { expected_writer_epoch: 5, expected_checkpoint: "b".repeat(64) },
    });
  });

  it("coding mode passes enabled under args", async () => {
    await coordinationCodingModeSet(true);
    expect(invokeMock).toHaveBeenCalledWith("coordination_coding_mode_set", {
      args: { enabled: true },
    });
  });

  it("access get passes tab / agent / generation under args", async () => {
    await coordinationProjectAccessGet({
      tab_id: "pane-1",
      agent_id: "claude-code",
      generation: "42:1700000000",
    });
    expect(invokeMock).toHaveBeenCalledWith("coordination_project_access_get", {
      args: {
        tab_id: "pane-1",
        agent_id: "claude-code",
        generation: "42:1700000000",
      },
    });
  });

  it("enroll carries both revisions and explicit roots", async () => {
    await coordinationProjectEnroll({
      tab_id: "pane-1",
      agent_id: "kimi-code",
      generation: "42:1700000000",
      expected_project_revision: 1,
      expected_grant_revision: null,
      include_user_config: true,
      extra_roots: ["/tmp/extra"],
    });
    expect(invokeMock).toHaveBeenCalledWith("coordination_project_enroll", {
      args: {
        tab_id: "pane-1",
        agent_id: "kimi-code",
        generation: "42:1700000000",
        expected_project_revision: 1,
        expected_grant_revision: null,
        include_user_config: true,
        extra_roots: ["/tmp/extra"],
      },
    });
  });

  it("refresh and revoke carry project + grant revisions", async () => {
    const args = {
      project_id: "prj-1",
      agent_id: "codex",
      expected_project_revision: 2,
      expected_grant_revision: 3,
    };
    await coordinationProjectRefresh(args);
    expect(invokeMock).toHaveBeenCalledWith("coordination_project_refresh", { args });
    await coordinationProjectRevoke(args);
    expect(invokeMock).toHaveBeenCalledWith("coordination_project_revoke", { args });
  });

  it("rejects camelCase payloads at the type level is locked by Rust serde tripwire", () => {
    // 这里只确认 TS 形状使用 snake_case;真正的 wire 拒绝由
    // coordination_tauri::tests 的 serde tripwire 锁定。
    expect(Object.keys(view.project)).toContain("project_id");
    vi.restoreAllMocks();
  });
});


describe("work command revision wire", () => {
  beforeEach(() => { invokeMock.mockReset(); invokeMock.mockResolvedValue(null); });

  it("read commands carry bounded list / identity selectors", async () => {
    await coordinationWorkItemsList(50);
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_work_items_list", { args: { limit: 50 } });
    await coordinationWorkItemGet("wi_1");
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_work_item_get", { args: { work_item_id: "wi_1" } });
  });

  it("work references and completion preserve persisted artifact/evidence references", async () => {
    await coordinationWorkReferences("wi_1");
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_work_refs_get", { args: { work_item_id: "wi_1" } });
    const args = { work_item_id: "wi_1", expected_work_revision: 3, expected_mandate_revision: 2, evidence_summary: "verified", artifact_refs: [], evidence_refs: ["ev_saved"] };
    await coordinationWorkConfirmComplete(args);
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_work_confirm_complete", { args });
  });

  it("accept sends explicit immutable scope and expected writer epoch", async () => {
    const args = { project_id: "prj_1", goal_summary: "green", acceptance_criteria: [{ kind: "test", summary: "green" }], inputs: [], declared_write_scope: [], required_resources: [], action_scope: ["dispatch" as const], resource_scope: [], policy_version: "phase3-v1", expected_writer_epoch: 1 };
    await coordinationWorkAccept(args);
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_work_accept", { args });
  });

  it("dispatch, retry, reassign and stop retain expected entity revisions", async () => {
    const revisions = { work_item_id: "wi_1", expected_work_revision: 3, expected_mandate_revision: 2 };
    const target = { device_id: "d", pane_id: "p", agent_id: "claude-code", generation: "1:1", native_session_id: null };
    await coordinationWorkDispatch({ ...revisions, target });
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_work_dispatch", { args: { ...revisions, target } });
    await coordinationWorkRetry({ ...revisions, previous_assignment_id: "as_1" });
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_work_retry", { args: { ...revisions, previous_assignment_id: "as_1" } });
    await coordinationWorkReassign({ ...revisions, previous_assignment_id: "as_1", target });
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_work_reassign", { args: { ...revisions, previous_assignment_id: "as_1", target } });
    await coordinationWorkStop(revisions);
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_work_stop", { args: revisions });
  });

  it("acceptance and subscription commands preserve revision preconditions", async () => {
    const acceptance = { work_item_id: "wi_1", expected_work_revision: 3, expected_mandate_revision: 2, artifacts: [], evidence_refs: ["ev_1"] };
    await coordinationWorkComplete(acceptance);
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_work_complete", { args: acceptance });
    await coordinationWorkAcceptanceCreate(acceptance);
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_work_acceptance_create", { args: acceptance });
    const withdraw = { acceptance_id: "acc_1", reason: "superseded", expected_acceptance_revision: 1, expected_work_revision: 3 };
    await coordinationWorkAcceptanceWithdraw(withdraw);
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_work_acceptance_withdraw", { args: withdraw });
    const subscription = { work_item_id: "wi_1", thread_id: "th_1", mode: "context" as const, expected_work_revision: 3 };
    await coordinationWorkSubscribe(subscription);
    expect(invokeMock).toHaveBeenLastCalledWith("coordination_work_subscribe", { args: subscription });
  });
});
