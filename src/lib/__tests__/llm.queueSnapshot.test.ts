// src/lib/__tests__/llm.queueSnapshot.test.ts
// 2026-09-21 跨 Agent ToDoList(v50 重设计,spec §8):入参从 Todo[] 改
// AgentTodo[];投影口径从「queued/in-flight 全量 + done/failed 近 24h」
// 改为 pending/running/failed 全量(failed 保留供 agent 向用户说明原因);
// seq 为过滤后序号。2026-10-10 四态(感知底座 Task 3):done 是持久状态,
// 由 queueSnapshotItems 过滤不上 wire。
import { describe, expect, it } from "vitest";
import { queueSnapshotItems } from "../llm";
import type { AgentTodo } from "../store";

const item = (over: Partial<AgentTodo>): AgentTodo => ({
  id: "t_1",
  title: "t",
  brief: "b",
  target: { agentId: "kimi-code" },
  state: "pending",
  attempts: 0,
  createdAt: Date.now(),
  ...over,
});

describe("queueSnapshotItems", () => {
  it("带 id 与 target,state 原样透传,seq 按序编号", () => {
    const snap = queueSnapshotItems([
      item({ id: "t_1" }),
      item({ id: "t_2", state: "running", target: { agentId: "codex", paneId: "pane_9" } }),
    ]);
    expect(snap).toHaveLength(2);
    expect(snap[0]).toMatchObject({ seq: 1, id: "t_1", state: "pending", target_agent_id: "kimi-code" });
    expect(snap[1]).toMatchObject({ seq: 2, id: "t_2", state: "running", target_agent_id: "codex", target_pane_id: "pane_9" });
  });

  it("全量投影:pending/running/failed 都上 wire,不过滤", () => {
    const snap = queueSnapshotItems([
      item({ id: "t_1", state: "pending" }),
      item({ id: "t_2", state: "running" }),
      item({ id: "t_3", state: "failed", failReason: "验收未通过:测试红" }),
    ]);
    expect(snap.map((s) => [s.id, s.state])).toEqual([
      ["t_1", "pending"],
      ["t_2", "running"],
      ["t_3", "failed"],
    ]);
    expect(snap.map((s) => s.seq)).toEqual([1, 2, 3]);
  });

  it("未绑定 pane 的远程 Todo 仍携带目标设备身份", () => {
    const [remote, local] = queueSnapshotItems([
      item({ target: { agentId: "codex", deviceId: "device-a" } }),
      item({ id: "local" }),
    ]);
    expect(remote).toHaveProperty("target_device_id", "device-a");
    expect(remote).not.toHaveProperty("target_pane_id");
    expect(local).not.toHaveProperty("target_device_id");
  });

  it("done 不上 wire(2026-10-10 四态):先过滤再编号,seq 对投影子集连续", () => {
    const snap = queueSnapshotItems([
      item({ id: "t_1", state: "pending" }),
      item({ id: "t_2", state: "done", completedAt: 1, verdictSummary: "已验收" }),
      item({ id: "t_3", state: "running" }),
    ]);
    expect(snap.map((s) => [s.seq, s.id, s.state])).toEqual([
      [1, "t_1", "pending"],
      [2, "t_3", "running"],
    ]);
  });

  it("precondition / fail_reason 投影;缺省字段不上 wire", () => {
    const snap = queueSnapshotItems([
      item({ id: "t_1", precondition: "发版完成" }),
      item({ id: "t_2", state: "failed", failReason: "构建失败" }),
      item({ id: "t_3" }),
    ]);
    expect(snap[0]).toMatchObject({ precondition: "发版完成" });
    expect(snap[0]).not.toHaveProperty("fail_reason");
    expect(snap[1]).toMatchObject({ fail_reason: "构建失败" });
    expect(snap[1]).not.toHaveProperty("precondition");
    expect(snap[2]).not.toHaveProperty("precondition");
    expect(snap[2]).not.toHaveProperty("fail_reason");
    expect(snap[2]).not.toHaveProperty("target_pane_id");
  });

  it("reflection 投影(2026-09-25 commander spec §6.3):failed 归因带 {cause,suggestion}、不带 ts;无归因条目不带键", () => {
    const snap = queueSnapshotItems([
      item({
        id: "t_1",
        state: "failed",
        failReason: "测试红",
        reflection: { cause: "agent_blocked", suggestion: "补充上下文再派", ts: 123 },
      }),
      item({ id: "t_2", state: "failed", failReason: "无归因" }),
      item({ id: "t_3" }),
    ]);
    expect(snap[0]).toMatchObject({
      reflection: { cause: "agent_blocked", suggestion: "补充上下文再派" },
    });
    // ts 是前端展示用,不上 wire(与 Rust QueueItemReflection 对齐)。
    expect(snap[0]!.reflection).not.toHaveProperty("ts");
    expect(snap[1]).not.toHaveProperty("reflection");
    expect(snap[2]).not.toHaveProperty("reflection");
  });
});

describe("感知底座快照边界(2026-10-10,spec §7)", () => {
  const mk = (over: Partial<AgentTodo> & { id: string }): AgentTodo => ({
    title: over.id, brief: "b", target: { agentId: "kimi-code" },
    state: "pending", attempts: 0, createdAt: 1, ...over,
  });

  it("done 条目不上 wire;seq 在过滤后重编号", () => {
    const items = queueSnapshotItems([
      mk({ id: "a", state: "pending" }),
      mk({ id: "d", state: "done", completedAt: 1 }),
      mk({ id: "r", state: "running", target: { agentId: "kimi-code", paneId: "p1" } }),
      mk({ id: "f", state: "failed", failReason: "x" }),
    ]);
    expect(items.map((i) => i.id)).toEqual(["a", "r", "f"]);
    expect(items.map((i) => i.seq)).toEqual([1, 2, 3]);
  });

  it("failed 条目附 fail_cause;非 failed / 无 failCause 不带键", () => {
    const items = queueSnapshotItems([
      mk({ id: "f", state: "failed", failReason: "感知不明", failCause: "sensing_failed" }),
      mk({ id: "p" }),
    ]);
    expect(items[0]).toMatchObject({ id: "f", fail_cause: "sensing_failed" });
    expect(items[1]).not.toHaveProperty("fail_cause");
    expect(items[1]).not.toHaveProperty("fail_reason");
  });
});
