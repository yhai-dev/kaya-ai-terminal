import { beforeEach, describe, expect, it } from "vitest";
import {
  buildLegacyMigrationBatch,
  LEGACY_MIGRATION_BATCH_STORAGE_KEY,
} from "../legacyMigration";
import { useStore, type AgentTodo } from "../store";

function todo(over: Partial<AgentTodo> = {}): AgentTodo {
  return {
    id: crypto.randomUUID(),
    title: "联调",
    brief: "完成并联调",
    target: { agentId: "kimi-code" },
    state: "pending",
    attempts: 0,
    createdAt: 100,
    ...over,
  };
}

beforeEach(() => {
  localStorage.removeItem(LEGACY_MIGRATION_BATCH_STORAGE_KEY);
  useStore.setState({ todoList: [] });
});

describe("legacy migration batch", () => {
  it("只有明确无执行史的 pending 是 never_dispatched；历史缺省保守为 unknown", async () => {
    const clean = todo({ id: "clean", everDispatched: false });
    const legacy = todo({ id: "legacy" });
    const batch = await buildLegacyMigrationBatch([clean, legacy]);
    expect(batch.records[0]).toMatchObject({
      source_record_id: "clean", delivery: "never_dispatched", project_id: null, mandate: null,
    });
    expect(batch.records[1]).toMatchObject({
      source_record_id: "legacy", delivery: "maybe_delivered", project_id: null, mandate: null,
    });
  });

  it("retry 清 attempts 和派发标记后仍保留执行不确定性", async () => {
    const id = (await useStore.getState().addAgentTodo({
      title: "联调", brief: "b", target: { agentId: "kimi-code" },
    }))!;
    await useStore.getState().markAgentTodoRunning(id, "pane_1");
    await useStore.getState().transitionAgentTodo(id, "failed", "失败");
    await useStore.getState().retryAgentTodo(id);
    const item = useStore.getState().todoList[0]!;
    expect(item).toMatchObject({ attempts: 0, everDispatched: true, state: "pending" });
    const batch = await buildLegacyMigrationBatch([item]);
    expect(batch.records[0]!.delivery).toBe("maybe_delivered");
  });

  it("批次 id 跨调用与顺序复用，内容变化才换 id", async () => {
    const a = todo({ id: "a", everDispatched: false });
    const b = todo({ id: "b", everDispatched: false });
    const first = await buildLegacyMigrationBatch([a, b]);
    const restarted = await buildLegacyMigrationBatch([b, a]);
    expect(restarted.migration_batch_id).toBe(first.migration_batch_id);
    const changed = await buildLegacyMigrationBatch([a, { ...b, title: "新目标" }]);
    expect(changed.migration_batch_id).not.toBe(first.migration_batch_id);
  });

  it("迁移矩阵保留远端、adopted、失败和验收证据，不伪造终止", async () => {
    const remote = todo({
      id: "remote",
      state: "pending",
      attempts: 2,
      everDispatched: true,
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
      remoteLink: { deviceId: "dev-b", linkState: "down", downSince: 20 },
      remoteTaskId: "wire-1",
      dispatchedAt: 10,
    });
    const adopted = todo({ id: "adopted", state: "running", adopted: true, everDispatched: true });
    const sensing = todo({ id: "sensing", state: "failed", failCause: "sensing_failed", failReason: "证据不足" });
    const env = todo({ id: "env", state: "failed", failCause: "env_blocked", failReason: "无凭据" });
    const exited = todo({ id: "exited", state: "failed", failCause: "target_gone", failReason: "进程退出" });
    const plainDone = todo({ id: "plain-done", state: "done", everDispatched: false });
    const acceptedDone = todo({
      id: "accepted-done", state: "done", verdictSummary: "验收通过", completedAt: 200,
    });
    const batch = await buildLegacyMigrationBatch([remote, adopted, sensing, env, exited, plainDone, acceptedDone]);
    const byId = new Map(batch.records.map((record) => [record.source_record_id, record]));
    expect(byId.get("remote")).toMatchObject({
      delivery: "maybe_delivered", remote_link: "down", remote_task_id: "wire-1",
      dispatched_at_ms: 10, attempts: 2, terminal_evidence: null,
    });
    expect(byId.get("adopted")).toMatchObject({ adopted: true, mandate: null });
    expect(byId.get("sensing")).toMatchObject({ state: "sensing_failed", terminal_evidence: null });
    expect(byId.get("env")).toMatchObject({ state: "env_blocked", terminal_evidence: null });
    expect(byId.get("exited")?.terminal_evidence).toBeNull();
    expect(byId.get("plain-done")).toMatchObject({ acceptance: null, terminal_evidence: null });
    expect(byId.get("accepted-done")).toMatchObject({ acceptance: null, terminal_evidence: null });
  });

  it("输出只含脱敏摘要和结构化证据，不带上下文或终端证据正文", async () => {
    const secret = "AKIArnHTZ1ZDgkxjo4i6";
    const item = todo({
      id: "private",
      title: `处理 ${secret}`,
      brief: "验收构建通过",
      context: "私有上下文正文",
      state: "done",
      verdictSummary: `完成 ${secret}`,
      evidence: "终端输出正文",
    });
    const batch = await buildLegacyMigrationBatch([item]);
    const wire = JSON.stringify(batch);
    expect(wire).not.toContain(secret);
    expect(wire).not.toContain("私有上下文正文");
    expect(wire).not.toContain("终端输出正文");
    expect(batch.records[0]!.goal_summary).toContain("[REDACTED:aws-access-key]");
  });

  it("仅使用本地调用方提供的项目、实例与 Mandate 证据", async () => {
    const item = todo({ id: "managed", everDispatched: false });
    const instance = {
      device_id: "dev-a", pane_id: "pane-1", agent_id: "kimi-code",
      generation: "42:1", native_session_id: null,
    };
    const mandate = {
      original_request_hash: "a".repeat(64), scope_evidence_hash: "b".repeat(64),
      action_scope: ["edit" as const], resource_scope: ["src"], policy_version: "v1",
      matched_rules: ["explicit"],
    };
    const batch = await buildLegacyMigrationBatch([item], {
      managed: { project_id: "prj-1", agent_instance: instance, mandate },
    });
    expect(batch.records[0]).toMatchObject({
      project_id: "prj-1", agent_instance: instance, mandate,
    });
  });

  it("旧自报结论与 target_gone 分类不能升级为可信终止或验收证据", async () => {
    const batch = await buildLegacyMigrationBatch([
      todo({ state: "done", verdictSummary: "Agent 自称完成", evidence: "单个 hook" }),
      todo({ state: "failed", failCause: "agent_failed", failReason: "任务失败" }),
      todo({ state: "failed", failCause: "target_gone", failReason: "远端任务丢失，进程状态未知" }),
    ]);
    for (const record of batch.records) {
      expect(record.terminal_evidence).toBeNull();
      expect(record.acceptance).toBeNull();
    }
  });
});
