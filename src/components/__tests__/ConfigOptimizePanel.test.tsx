// 设置页「配置优化」统一清单(ConfigOptimizePanel)的跨 agent 状态隔离。
//
// 2026-10-22 review F4-1:面板的组件态(内置推荐勾选 / 两路失败留痕 /
// busy)在**换 agent**时必须复位 —— 宿主(AgentDetail)是「同实例换 prop」
// 渲染(无 key),面板实例会跨 agent 复用。此前只重置 selected /
// aiApplyFailed,漏掉 builtinChecked / builtinApplyFailed / busy:
//   - A 上取消勾选「内置推荐」→ 切到 B,B 的复选框仍未勾选
//     (「应用所选(N)」的 N 不含内置项,用户以为会应用却被静默跳过);
//   - A 的「内置推荐未应用」红字挂在 B 上;
//   - A 的 apply 在途时 B 的按钮被 busy 一直禁用。
//
// 本文件直接驱动面板(同实例换 agentId prop),锁住组件级契约;宿主侧
// 另有一道闸(SettingsAgents 给面板加 key={agent.id},换 agent 整棵重挂)。
import { describe, it, expect, vi } from "vitest";
import { render, fireEvent, waitFor } from "@testing-library/react";
import { ConfigOptimizePanel } from "../ConfigOptimizePanel";
import * as configOptimize from "../../lib/configOptimize";
import { toastErrorMock } from "../../test/setup";
import type { Message } from "../../lib/store";
import type { TuneStatus } from "../../lib/agents";

/** 内置推荐现状:两项缺失(可勾选组级「应用内置推荐」)。 */
const TUNE: TuneStatus = {
  agent_id: "claude-code",
  overall: "none",
  items: [
    { key: "statusline", status: "missing", detail: null },
    { key: "hooks", status: "missing", detail: null },
  ],
};

/** 该 agent 的 pending 提案消息(proposalId 故意与别的 agent 相同 ——
 *  复位不能靠 proposalId 变化蒙对,必须真的认 agentId)。 */
function proposalMsg(agentId: string): Message {
  return {
    id: `m_${agentId}`,
    role: "assistant",
    content: "",
    configOptimizeProposal: {
      proposalId: "p_same_for_both",
      conversationId: "conv_1",
      agentId,
      path: "/home/u/.claude/settings.json",
      status: "pending",
      origin: "settings",
      items: [
        {
          keyPath: "model",
          current: "sonnet",
          proposed: "opus",
          grade: "doc",
          reason: "官方推荐",
          sourceKind: "doc",
          sourceRef: "docs/agents/claude-code/config.md",
          group: "actionable",
          rejectReason: null,
        },
      ],
    },
  } as unknown as Message;
}

it("does not show a built-in recommendation when the agent has no built-in items", () => {
  const view = render(
    <ConfigOptimizePanel
      agentId="kimi-code"
      proposalMsg={null}
      tune={{ agent_id: "kimi-code", overall: "none", items: [] }}
      tuneBusy={null}
      onApplyTune={async () => true}
      onSyncModels={async () => {}}
      onRevertTune={async () => {}}
    />,
  );
  expect(view.queryByTestId("agent-tune-kimi-code")).toBeNull();
  expect(view.queryByTestId("config-optimize-panel-apply-kimi-code")).toBeNull();
});

describe("ConfigOptimizePanel — 跨 agent 状态隔离(review F4-1)", () => {
  it("换 agent:内置推荐勾选回默认、无上一 agent 的失败痕迹、按钮不被 busy 禁用", async () => {
    // 内置路失败 → 面板在卡上留「内置推荐未应用」痕迹。
    const onApplyTune = vi.fn().mockResolvedValue(false);
    const onRevertTune = vi.fn().mockResolvedValue(undefined);
    const view = render(
      <ConfigOptimizePanel
        agentId="claude-code"
        proposalMsg={proposalMsg("claude-code")}
        tune={TUNE}
        tuneBusy={null}
        onApplyTune={onApplyTune}
        onSyncModels={async () => {}}
        onRevertTune={onRevertTune}
      />,
    );

    // A:内置推荐默认勾选 → 应用 → 内置路失败 → 卡上留痕。
    const checkA = view.getByTestId(
      "agent-tune-builtin-check-claude-code",
    ) as HTMLInputElement;
    expect(checkA.checked).toBe(true);
    fireEvent.click(view.getByTestId("config-optimize-panel-apply-claude-code"));
    await waitFor(() =>
      expect(
        view.getByTestId("config-optimize-panel-builtin-failed-claude-code"),
      ).toBeTruthy(),
    );

    // A:取消勾选「内置推荐」。
    fireEvent.click(checkA);
    expect(checkA.checked).toBe(false);

    // 换 agent(同实例换 prop —— 宿主是「同实例换 prop」形态)。
    view.rerender(
      <ConfigOptimizePanel
        agentId="opencode"
        proposalMsg={proposalMsg("opencode")}
        tune={TUNE}
        tuneBusy={null}
        onApplyTune={onApplyTune}
        onSyncModels={async () => {}}
        onRevertTune={onRevertTune}
      />,
    );

    // B:内置推荐复选框回到默认勾选(不受 A 的取消勾选影响)。
    const checkB = view.getByTestId(
      "agent-tune-builtin-check-opencode",
    ) as HTMLInputElement;
    expect(checkB.checked).toBe(true);
    // B:没有 A 的失败痕迹。
    expect(
      view.queryByTestId("config-optimize-panel-builtin-failed-opencode"),
    ).toBeNull();
    expect(
      view.queryByTestId("config-optimize-panel-builtin-failed-claude-code"),
    ).toBeNull();
    // B:按钮可用(不被 A 的在途 apply 的 busy 禁用)。
    const applyBtn = view.getByTestId(
      "config-optimize-panel-apply-opencode",
    ) as HTMLButtonElement;
    expect(applyBtn.disabled).toBe(false);
  });
});

// 同一文件的两类写入必须把 AI 备份留在最后,使刚应用的提案仍能撤销。
it.each([true, false])("内置先于 AI 应用,内置结果 %s 不阻断 AI", async (builtinOk) => {
  const order: string[] = [];
  const apply = vi.spyOn(configOptimize, "applyConfigOptimize").mockImplementation(async () => {
    order.push("ai");
  });
  try {
    const view = render(<ConfigOptimizePanel agentId="claude-code"
      proposalMsg={proposalMsg("claude-code")} tune={TUNE} tuneBusy={null}
      onApplyTune={async () => { order.push("builtin"); return builtinOk; }}
      onSyncModels={async () => { order.push("sync"); }}
      onRevertTune={async () => {}} />);
    fireEvent.click(view.getByTestId("config-optimize-panel-check-model-claude-code"));
    fireEvent.click(view.getByTestId("config-optimize-panel-apply-claude-code"));
    await waitFor(() => expect(order).toEqual(["builtin", "sync", "ai"]));
    expect(apply).toHaveBeenCalledWith("m_claude-code", ["model"]);
    expect(!!view.queryByTestId("config-optimize-panel-builtin-failed-claude-code")).toBe(!builtinOk);
  } finally { apply.mockRestore(); }
});

it("AI-only 同步失败不应用提案，后续成功清除独立失败痕迹", async () => {
  const apply = vi.spyOn(configOptimize, "applyConfigOptimize").mockResolvedValue(undefined);
  const onSyncModels = vi.fn()
    .mockRejectedValueOnce(new Error("sync failed"))
    .mockResolvedValueOnce(undefined);
  try {
    const view = render(<ConfigOptimizePanel agentId="claude-code"
      proposalMsg={proposalMsg("claude-code")} tune={TUNE} tuneBusy={null}
      onApplyTune={async () => true} onSyncModels={onSyncModels} onRevertTune={async () => {}} />);
    fireEvent.click(view.getByTestId("agent-tune-builtin-check-claude-code"));
    fireEvent.click(view.getByTestId("config-optimize-panel-check-model-claude-code"));
    const applyButton = view.getByTestId("config-optimize-panel-apply-claude-code");

    fireEvent.click(applyButton);
    await waitFor(() =>
      expect(view.getByTestId("config-optimize-panel-sync-failed-claude-code")).toBeTruthy(),
    );
    expect(view.queryByTestId("config-optimize-panel-builtin-failed-claude-code")).toBeNull();
    expect(apply).not.toHaveBeenCalled();
    expect(toastErrorMock.mock.calls.at(-1)?.[0]).toContain("模型配置同步失败");

    fireEvent.click(applyButton);
    await waitFor(() => expect(onSyncModels).toHaveBeenCalledTimes(2));
    await waitFor(() =>
      expect(view.queryByTestId("config-optimize-panel-sync-failed-claude-code")).toBeNull(),
    );
    expect(apply).toHaveBeenCalledTimes(1);
  } finally { apply.mockRestore(); }
});

it("内置-only 应用后同步失败仍可直接重试，不重复应用内置推荐", async () => {
  const appliedTune: TuneStatus = {
    ...TUNE,
    overall: "applied",
    items: TUNE.items.map((item) => ({ ...item, status: "applied" })),
  };
  const onApplyTune = vi.fn().mockResolvedValue(true);
  const onSyncModels = vi.fn()
    .mockRejectedValueOnce(new Error("sync failed"))
    .mockResolvedValueOnce(undefined);
  const view = render(<ConfigOptimizePanel agentId="claude-code"
    proposalMsg={null} tune={TUNE} tuneBusy={null}
    onApplyTune={onApplyTune} onSyncModels={onSyncModels} onRevertTune={async () => {}} />);
  fireEvent.click(view.getByTestId("config-optimize-panel-apply-claude-code"));
  await waitFor(() => expect(onSyncModels).toHaveBeenCalledTimes(1));

  view.rerender(<ConfigOptimizePanel agentId="claude-code"
    proposalMsg={null} tune={appliedTune} tuneBusy={null}
    onApplyTune={onApplyTune} onSyncModels={onSyncModels} onRevertTune={async () => {}} />);
  await waitFor(() =>
    expect(view.getByTestId("config-optimize-panel-sync-failed-claude-code")).toBeTruthy(),
  );
  const retry = view.getByTestId("config-optimize-panel-apply-claude-code");
  fireEvent.click(retry);
  await waitFor(() => expect(onSyncModels).toHaveBeenCalledTimes(2));
  await waitFor(() =>
    expect(view.queryByTestId("config-optimize-panel-sync-failed-claude-code")).toBeNull(),
  );
  expect(onApplyTune).toHaveBeenCalledTimes(1);
});

function secondProposal(): Message {
  const msg = proposalMsg("claude-code");
  msg.id = "m_second_proposal";
  msg.configOptimizeProposal!.proposalId = "p_second_proposal";
  return msg;
}

it("换提案不解除上一次 apply 的在途 busy", async () => {
  let release!: () => void;
  const apply = vi.spyOn(configOptimize, "applyConfigOptimize").mockImplementation(
    () => new Promise<void>((resolve) => { release = resolve; }),
  );
  try {
    const view = render(<ConfigOptimizePanel agentId="claude-code"
      proposalMsg={proposalMsg("claude-code")} tune={TUNE} tuneBusy={null}
      onApplyTune={async () => true} onSyncModels={async () => {}} onRevertTune={async () => {}} />);
    fireEvent.click(view.getByTestId("config-optimize-panel-check-model-claude-code"));
    fireEvent.click(view.getByTestId("config-optimize-panel-apply-claude-code"));
    await waitFor(() => expect(apply).toHaveBeenCalledTimes(1));

    view.rerender(<ConfigOptimizePanel agentId="claude-code"
      proposalMsg={secondProposal()} tune={TUNE} tuneBusy={null}
      onApplyTune={async () => true} onSyncModels={async () => {}} onRevertTune={async () => {}} />);
    const button = view.getByTestId("config-optimize-panel-apply-claude-code") as HTMLButtonElement;
    expect(button.disabled).toBe(true);

    release();
    await waitFor(() => expect(button.disabled).toBe(false));
  } finally { apply.mockRestore(); }
});

it("旧提案的迟到失败不得写到新提案上", async () => {
  let reject!: (error: Error) => void;
  const apply = vi.spyOn(configOptimize, "applyConfigOptimize").mockImplementation(
    () => new Promise<void>((_resolve, rejectPromise) => { reject = rejectPromise; }),
  );
  try {
    const view = render(<ConfigOptimizePanel agentId="claude-code"
      proposalMsg={proposalMsg("claude-code")} tune={TUNE} tuneBusy={null}
      onApplyTune={async () => true} onSyncModels={async () => {}} onRevertTune={async () => {}} />);
    fireEvent.click(view.getByTestId("config-optimize-panel-check-model-claude-code"));
    fireEvent.click(view.getByTestId("config-optimize-panel-apply-claude-code"));
    await waitFor(() => expect(apply).toHaveBeenCalledTimes(1));

    view.rerender(<ConfigOptimizePanel agentId="claude-code"
      proposalMsg={secondProposal()} tune={TUNE} tuneBusy={null}
      onApplyTune={async () => true} onSyncModels={async () => {}} onRevertTune={async () => {}} />);
    reject(new Error("old apply failed"));
    await waitFor(() =>
      expect((view.getByTestId("config-optimize-panel-apply-claude-code") as HTMLButtonElement).disabled).toBe(false),
    );
    expect(view.queryByTestId("config-optimize-panel-ai-failed-claude-code")).toBeNull();
  } finally { apply.mockRestore(); }
});

// 2026-10-24 review R3:旧提案的 apply 失败**不能彻底静默** —— 面板的失败
// 痕迹被「换提案 / 换 agent」的视图闸挡掉,只留 toast 也会被一起挡掉。
// 失败必须有一路无条件可见:① applyConfigOptimize 把失败状态写回**旧
// 提案消息**(卡上留痕);② 面板照弹 toast,并指明是哪一份提案(带路径)。
it("R3:旧提案的 apply 失败 → toast 照弹(不被视图闸吞掉)且指明是哪份提案", async () => {
  let reject!: (error: Error) => void;
  const apply = vi.spyOn(configOptimize, "applyConfigOptimize").mockImplementation(
    () => new Promise<void>((_resolve, rejectPromise) => { reject = rejectPromise; }),
  );
  try {
    const view = render(<ConfigOptimizePanel agentId="claude-code"
      proposalMsg={proposalMsg("claude-code")} tune={TUNE} tuneBusy={null}
      onApplyTune={async () => true} onSyncModels={async () => {}} onRevertTune={async () => {}} />);
    fireEvent.click(view.getByTestId("config-optimize-panel-check-model-claude-code"));
    fireEvent.click(view.getByTestId("config-optimize-panel-apply-claude-code"));
    await waitFor(() => expect(apply).toHaveBeenCalledTimes(1));

    // 视图换到另一份提案(旧 apply 仍在途)—— 失败发生时视图已不是它。
    const moved = secondProposal();
    moved.configOptimizeProposal!.path = "/home/u/.claude/other.json";
    view.rerender(<ConfigOptimizePanel agentId="claude-code"
      proposalMsg={moved} tune={TUNE} tuneBusy={null}
      onApplyTune={async () => true} onSyncModels={async () => {}} onRevertTune={async () => {}} />);
    toastErrorMock.mockClear();
    reject(new Error("config_optimize_not_authorized"));

    // toast 照弹(不被视图闸挡掉),且指明失败的是**旧那份**提案。
    await waitFor(() => expect(toastErrorMock).toHaveBeenCalled());
    const text = toastErrorMock.mock.calls[0][0];
    expect(text).toContain("/home/u/.claude/settings.json");
    expect(text).not.toContain("/home/u/.claude/other.json");
    // 新提案上不留失败痕迹(失败属于旧提案)。
    expect(view.queryByTestId("config-optimize-panel-ai-failed-claude-code")).toBeNull();
  } finally { apply.mockRestore(); }
});

it("同步冲突本地化并可定位重新接入", async () => {
  const view = render(<>
    <button data-testid="agent-gateway-reattach-claude-code">重新接入</button>
    <ConfigOptimizePanel agentId="claude-code" proposalMsg={proposalMsg("claude-code")}
      tune={TUNE} tuneBusy={null} onApplyTune={async () => true}
      onSyncModels={async () => { throw new Error("agent_model_sync_conflict:claude-code"); }} onRevertTune={async () => {}} />
  </>);
  fireEvent.click(view.getByTestId("config-optimize-panel-apply-claude-code"));
  const action = await view.findByTestId("config-optimize-go-gateway-claude-code");
  expect(toastErrorMock.mock.calls.at(-1)?.[0]).toContain("重新接入");
  expect(toastErrorMock.mock.calls.at(-1)?.[0]).not.toContain("drift_conflict");
  fireEvent.click(action);
  expect(document.activeElement).toBe(view.getByTestId("agent-gateway-reattach-claude-code"));
});
