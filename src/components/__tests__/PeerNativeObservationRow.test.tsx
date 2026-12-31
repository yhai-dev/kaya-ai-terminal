import { beforeEach, expect, it } from "vitest";
import { render, screen } from "@testing-library/react";
import { PeerNativeObservationRow } from "../PeerNativeObservationRow";
import {
  clearPeerNativeObservations,
  updatePeerNativeObservation,
  updatePeerStateProjection,
} from "../../lib/peerNativeObservationStore";

/** 窄投影 fixture:无 pending / 运行信号,能力证据降级是主状态唯一来源。 */
const baseState = {
  activity: "unknown", turn: "unknown",
  pending_permission_count: 0, pending_input_count: 0,
  pending_permission_state: "unknown", pending_input_state: "unknown",
  pending_conflict: false,
  background_count: 0, background_completeness: "unknown", background_health: "unknown",
  channel_screen: "unknown", channel_native_hook: "unknown",
  activity_source: null, activity_confidence: null, activity_health: "unknown",
  activity_conflict: false, activity_observed_at_ms: null,
};

beforeEach(clearPeerNativeObservations);

it("degraded capability evidence drives the shared main state", () => {
  updatePeerStateProjection("dev-a", "pane-1", "codex", "1:1", 1, {
    ...baseState,
    capability_evidence: {
      turn_end: { state: "degraded", last_observed_at_ms: 5, reason_code: "invalid_payload" },
    },
  });
  render(<PeerNativeObservationRow paneId="remote:dev-a:pane-1" agentId="codex" generation="1:1" />);
  expect(screen.getByTestId("peer-main-state-remote:dev-a:pane-1").textContent).toBe("部分能力降级");
});

it("old peers without state projection fall back to the native summary main state", () => {
  updatePeerNativeObservation("dev-a", "pane-1", "codex", "1:1", 1, {
    activity: "running", last_turn_observation: "unknown", observation_health: "observed",
    pending_permission_count: 0, pending_input_count: 0, background_count: 0,
    background_completeness: "unknown", observed_at_ms: 10,
  });
  render(<PeerNativeObservationRow paneId="remote:dev-a:pane-1" agentId="codex" generation="1:1" />);
  expect(screen.getByTestId("peer-main-state-remote:dev-a:pane-1").textContent).toBe("运行中 · Agent 报告");
});

it("no summary at all renders nothing (unknown is never shown as idle)", () => {
  const { container } = render(<PeerNativeObservationRow paneId="remote:dev-a:pane-1" agentId="codex" generation="1:1" />);
  expect(container.textContent).toBe("");
});
it("input-only wait is a distinct waiting_input state", () => {
  updatePeerStateProjection("dev-a", "pane-1", "codex", "1:1", 1, {
    ...baseState, activity: "waiting_input", pending_input_state: "reported_pending", pending_input_count: 1,
  });
  render(<PeerNativeObservationRow paneId="remote:dev-a:pane-1" agentId="codex" generation="1:1" />);
  expect(screen.getByTestId("peer-main-state-remote:dev-a:pane-1").textContent).toBe("等待输入 · Agent 报告或屏幕确认");
});

it("permission keeps priority over input in the peer projection", () => {
  updatePeerStateProjection("dev-a", "pane-1", "codex", "1:1", 1, {
    ...baseState,
    pending_permission_state: "reported_pending", pending_permission_count: 1,
    pending_input_state: "reported_pending", pending_input_count: 1,
  });
  render(<PeerNativeObservationRow paneId="remote:dev-a:pane-1" agentId="codex" generation="1:1" />);
  expect(screen.getByTestId("peer-main-state-remote:dev-a:pane-1").textContent).toBe("权限请求 · Agent 报告，待确认");
});

it("stop candidate never reads as finished", () => {
  updatePeerStateProjection("dev-a", "pane-1", "codex", "1:1", 1, {
    ...baseState, turn: "stop_candidate",
  });
  render(<PeerNativeObservationRow paneId="remote:dev-a:pane-1" agentId="codex" generation="1:1" />);
  const row = screen.getByTestId("peer-main-state-remote:dev-a:pane-1");
  expect(row.textContent).toBe("收尾信号 · Agent 报告");
  expect(row.textContent).not.toContain("已收尾");
});

it.each([
  ["interrupted_reported", "Agent 报告回合中断"],
  ["failed_reported", "Agent 报告回合失败"],
] as const)("peer projection keeps %s visible as detail", (turn, copy) => {
  updatePeerStateProjection("dev-a", "pane-1", "codex", "1:1", 1, {
    ...baseState, turn,
  });
  render(<PeerNativeObservationRow paneId="remote:dev-a:pane-1" agentId="codex" generation="1:1" />);
  expect(screen.getByTestId("peer-main-state-remote:dev-a:pane-1").textContent).toBe("状态未知");
  expect(screen.getByTestId("peer-outcome-remote:dev-a:pane-1").textContent).toBe(copy);
});

it("stale peer native permission count is not a live request", () => {
  updatePeerNativeObservation("dev-a", "pane-1", "codex", "1:1", 1, {
    activity: "unknown", last_turn_observation: "unknown", observation_health: "stale",
    pending_permission_count: 1, pending_input_count: 0, background_count: 0,
    background_completeness: "unknown", observed_at_ms: 10,
  });
  render(<PeerNativeObservationRow paneId="remote:dev-a:pane-1" agentId="codex" generation="1:1" />);
  expect(screen.getByTestId("peer-main-state-remote:dev-a:pane-1").textContent).toBe("状态未知");
});
