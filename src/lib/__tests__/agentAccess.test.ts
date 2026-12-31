import { afterEach, beforeEach, describe, expect, it } from "vitest";
import i18n from "i18next";
import { invokeMock } from "../../test/setup";
import {
  agentInteractionUnavailableReason,
  answerAgentInteraction,
  canAnswerAgentInteraction,
  readRemoteAgentOutput,
} from "../agentAccess";
import { applyInteractionEvent, getRunningAgent, __resetRunningAgentsForTests } from "../runningAgents";
import { __resetPeerSyncForTests, __seedPeerDeviceForTest } from "../peerSync";

beforeEach(() => {
  invokeMock.mockReset();
  __resetRunningAgentsForTests();
  __resetPeerSyncForTests();
  __seedPeerDeviceForTest({
    device_id: "dev-b",
    device_name: "公司 PC",
    online: true,
    protocol_v: 2,
    incompatible_version: false,
    last_seen_ms: 1,
  });
});

afterEach(async () => {
  await i18n.changeLanguage("zh-CN");
});

function remoteWaiting(accessMode: "observe" | "control" = "control") {
  applyInteractionEvent({
    kind: "waiting", tab_id: "remote:dev-b:t1", agent_id: "kimi-code", excerpt: "运行测试？",
    options: [{ key: "1", label: "允许" }],
  }, { deviceId: "dev-b", deviceName: "公司 PC" }, { generation: "123:456", waitingToken: "waiting-1", accessMode });
}

describe("Agent 接入适配", () => {
  it("本机回答沿用原有 IPC", async () => {
    invokeMock.mockResolvedValue("允许");
    await expect(answerAgentInteraction("local-pane", "1")).resolves.toBe("允许");
    expect(invokeMock).toHaveBeenCalledWith("interaction_answer", { tabId: "local-pane", key: "1" });
  });

  it("远端回答绑定设备、实例代际和当前等待票，仅 accessMode=control 时放行", async () => {
    remoteWaiting("control");
    expect(canAnswerAgentInteraction(getRunningAgent("remote:dev-b:t1")!)).toBe(true);
    invokeMock.mockResolvedValue(undefined);
    await expect(answerAgentInteraction("remote:dev-b:t1", "1")).resolves.toBe("允许");
    expect(invokeMock).toHaveBeenCalledWith("peer_interaction_answer", {
      deviceId: "dev-b",
      paneId: "t1",
      agentId: "kimi-code",
      generation: "123:456",
      waitingToken: "waiting-1",
      key: "1",
    });
    expect(invokeMock).not.toHaveBeenCalledWith("interaction_answer", expect.anything());
  });

  it("仅 observe 模式禁止回答并给出 observeOnly 原因，旧端 / 未知票 / 非当前选项零写入", async () => {
    remoteWaiting("observe");
    const obsAgent = getRunningAgent("remote:dev-b:t1")!;
    expect(canAnswerAgentInteraction(obsAgent)).toBe(false);
    expect(agentInteractionUnavailableReason(obsAgent)).toMatch(/只读/);
    await expect(answerAgentInteraction("remote:dev-b:t1", "1")).rejects.toThrow(/只读/);

    remoteWaiting("control");
    await expect(answerAgentInteraction("remote:dev-b:t1", "2")).rejects.toThrow();
    __seedPeerDeviceForTest({
      device_id: "dev-b",
      device_name: "公司 PC",
      online: true,
      protocol_v: 1,
      incompatible_version: true,
      last_seen_ms: 2,
    });
    expect(agentInteractionUnavailableReason(getRunningAgent("remote:dev-b:t1")!)).toMatch(/升级/);
    await expect(answerAgentInteraction("remote:dev-b:t1", "1")).rejects.toThrow();
    await expect(answerAgentInteraction("remote:dev-b:unknown", "1")).rejects.toThrow();
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("远端输出支持 screen 与 report 读取并解包 text，observe 模式同样可读", async () => {
    remoteWaiting("observe");
    invokeMock.mockResolvedValueOnce({ text: "tests passed", truncated: false });
    await expect(readRemoteAgentOutput("remote:dev-b:t1")).resolves.toBe("tests passed");
    expect(invokeMock).toHaveBeenCalledWith("peer_agent_read", {
      deviceId: "dev-b",
      paneId: "t1",
      agentId: "kimi-code",
      generation: "123:456",
      mode: "screen",
    });

    invokeMock.mockResolvedValueOnce({ text: "rolling report", truncated: false });
    await expect(readRemoteAgentOutput("remote:dev-b:t1", "report")).resolves.toBe("rolling report");
    expect(invokeMock).toHaveBeenCalledWith("peer_agent_read", {
      deviceId: "dev-b",
      paneId: "t1",
      agentId: "kimi-code",
      generation: "123:456",
      mode: "report",
    });
  });

  it("读取期间实例换代时丢弃旧输出", async () => {
    remoteWaiting();
    let finish!: (value: { text: string; truncated: boolean }) => void;
    invokeMock.mockImplementation(
      () => new Promise<{ text: string; truncated: boolean }>((resolve) => { finish = resolve; }),
    );
    const read = readRemoteAgentOutput("remote:dev-b:t1");
    applyInteractionEvent({ kind: "busy", tab_id: "remote:dev-b:t1", agent_id: "kimi-code", excerpt: "new", options: [] },
      { deviceId: "dev-b", deviceName: "公司 PC" }, { generation: "124:789", accessMode: "control" });
    finish({ text: "old screen", truncated: false });
    await expect(read).rejects.toThrow();
  });

  it("远端超时给出未确认提示，且不自动重发应答", async () => {
    remoteWaiting();
    invokeMock.mockRejectedValue("peer_agent_timeout");
    await expect(answerAgentInteraction("remote:dev-b:t1", "1")).rejects.toThrow(/未确认/);
    expect(invokeMock).toHaveBeenCalledTimes(1);
  });

  it("ambiguous 错误码在中英文均提示结果未确认且不盲目重发", async () => {
    remoteWaiting();
    invokeMock.mockRejectedValueOnce("ambiguous");
    await expect(answerAgentInteraction("remote:dev-b:t1", "1")).rejects.toThrow(/未确认.*不要盲目重发/);

    await i18n.changeLanguage("en");
    invokeMock.mockRejectedValueOnce("ambiguous");
    await expect(answerAgentInteraction("remote:dev-b:t1", "1")).rejects.toThrow(/uncertain.*Inspect the target state before resending/i);
    expect(invokeMock).toHaveBeenCalledTimes(2);
  });

  it("远端实例消失/换代时中英文均使用 common:agentsSidebar.remoteGone 且不泄露裸 key", async () => {
    for (const lng of ["zh-CN", "en"] as const) {
      await i18n.changeLanguage(lng);
      const expected = i18n.t("common:agentsSidebar.remoteGone");
      expect(expected).not.toContain("agentsSidebar.remoteGone");

      await expect(answerAgentInteraction("remote:dev-b:missing", "1")).rejects.toThrow(expected);

      remoteWaiting();
      let finish!: (value: { text: string; truncated: boolean }) => void;
      invokeMock.mockImplementationOnce(
        () => new Promise<{ text: string; truncated: boolean }>((resolve) => { finish = resolve; }),
      );
      const read = readRemoteAgentOutput("remote:dev-b:t1");
      applyInteractionEvent(
        { kind: "busy", tab_id: "remote:dev-b:t1", agent_id: "kimi-code", excerpt: "new", options: [] },
        { deviceId: "dev-b", deviceName: "公司 PC" },
        { generation: "125:999", accessMode: "control" },
      );
      finish({ text: "old", truncated: false });
      await expect(read).rejects.toThrow(expected);
      __resetRunningAgentsForTests();
    }
  });

  it("peerAgentRead 与 peerInteractionAnswer 遇到 entitlement: 门禁返回友好文案且不含 entitlement:", async () => {
    remoteWaiting("control");
    invokeMock.mockRejectedValueOnce("entitlement: subscription required (feature=remote, plan=free, status=none)");
    try {
      await readRemoteAgentOutput("remote:dev-b:t1");
      throw new Error("expected rejection");
    } catch (err) {
      const msg = (err as Error).message;
      expect(msg).not.toContain("entitlement:");
      expect(msg).toContain("订阅");
    }

    invokeMock.mockRejectedValueOnce(new Error("entitlement: not logged in"));
    try {
      await answerAgentInteraction("remote:dev-b:t1", "1");
      throw new Error("expected rejection");
    } catch (err) {
      const msg = (err as Error).message;
      expect(msg).not.toContain("entitlement:");
      expect(msg).toContain("登录");
    }
  });
});
