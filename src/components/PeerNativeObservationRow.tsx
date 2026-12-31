import { useSyncExternalStore } from "react";
import { useTranslation } from "react-i18next";
import { parseRemotePaneId } from "../lib/runningAgents";
import { peerNativeObservationFor, peerNativeObservationVersion, peerStateProjectionFor, subscribePeerNativeObservation } from "../lib/peerNativeObservationStore";
import { mainStatusForPeer, outcomeForTurn } from "../lib/agentMainStatus";

/** 远端摘要只显示，自动操作暂停的解除必须在执行设备本机完成。
 *  主状态与本机卡片同源（共享 mainStatusForPeer）：schema=1 屏幕投影
 *  优先，缺投影才回退旧 native 摘要，绝不并列两个「当前状态」。 */
export function PeerNativeObservationRow({ paneId, agentId, generation }: { paneId: string; agentId: string; generation?: string }) {
  const { t } = useTranslation("settings");
  useSyncExternalStore(subscribePeerNativeObservation, peerNativeObservationVersion);
  const origin = parseRemotePaneId(paneId);
  if (!origin) return null;
  const state = peerStateProjectionFor(origin.deviceId, origin.tabId, agentId, generation);
  const native = peerNativeObservationFor(origin.deviceId, origin.tabId, agentId, generation);
  const status = mainStatusForPeer(state, native);
  if (!status) return null;
  // 中断 / 失败 / 收尾候选在投影模式下也必须可见；只作详情，不新增主状态。
  const outcome = state
    ? outcomeForTurn(state.turn, status.state)
    : native && native.last_turn_observation !== "unknown" ? native.last_turn_observation : undefined;
  return <div className="agents-card-excerpt" data-testid={`peer-native-observation-${paneId}`}>
    <span data-testid={`peer-main-state-${paneId}`}>{t(`agents.observation.mainState.${status.state}`)}</span>
    {outcome && <p data-testid={`peer-outcome-${paneId}`}>{t(`agents.observation.outcome.${outcome}`)}</p>}
  </div>;
}
