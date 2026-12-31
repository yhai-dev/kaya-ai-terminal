import { useTranslation } from "react-i18next";
import { useStore } from "../lib/store";
import { channelSetMirror, channelStartErrorText, startChannelFromStore } from "../lib/channelClient";
import { refreshChannelStatusOnce } from "../lib/channelStatus";
import { showToast } from "../lib/toast";
import { MirrorIcon } from "./icons";
import { NewSessionButton } from "./NewSessionButton";
import { useAuth } from "../lib/auth";
import { ChatWorkspacePicker } from "./ChatWorkspacePicker";
import { StatusPill } from "./StatusPill";
import { useChatAccessLocked } from "./ChatAuthGate";

// 2026-11-16:移除与顶栏三态 / ⌘⇧F 语义重叠的聚焦按钮,头部只留会话级动作。
export function ChatSessionActions() {
  const { t } = useTranslation();
  const loggedIn = useAuth((s) => !!s.snapshot);
  // A5:Chat 顶栏是 <Chat /> 的外部兄弟,不在其 inert 守卫内 —— 工作区切换
  // 与新会话按钮必须走同一锁定判定(IM 镜像开关与状态保持独立可用)。
  const chatLocked = useChatAccessLocked();
  const busy = useStore((s) => s.llmStreaming || s.compactInProgress);
  const enabled = useStore((s) => s.channelMirrorEnabled);
  const setEnabled = useStore((s) => s.setChannelMirrorEnabled);
  const status = useStore((s) => s.channelStatus);
  const kind = useStore((s) => s.channelKind);
  const blocked = !status?.running || !status.mirror_target;
  const effectiveKind = status?.running && status.kind ? status.kind : kind;
  const platform = t(effectiveKind === "feishu" ? "settings:channel.platformFeishu"
    : effectiveKind === "slack" ? "settings:channel.platformSlack" : "settings:channel.platformWecom");
  const title = blocked
    ? !status?.running ? t("mirrorToImNeedsChannel", { platform }) : t("mirrorToImNeedsBinding", { platform })
    : t("mirrorToIm", { platform });
  const mirror = () => {
    if (blocked) {
      if (!status?.running) {
        showToast("info", t("settings:channel.mirrorStartTryingToast"));
        startChannelFromStore().then((started) => {
          if (started) void refreshChannelStatusOnce();
          else showToast("warning", t("settings:channel.startNotConfigured"));
        }).catch((error) => showToast("error", channelStartErrorText(error)));
      } else {
        showToast("info", t("settings:channel.mirrorNoTargetHint", { platform }));
      }
      return;
    }
    const next = !enabled;
    setEnabled(next);
    channelSetMirror(next).catch((error) => {
      if (useStore.getState().channelMirrorEnabled === next) setEnabled(!next);
      showToast("error", t("settings:channel.mirrorSetFailed", { error: String(error) }));
    });
  };
  return <div className="chat-session-actions" data-testid="chat-session-actions">
    <span className="chat-session-title">{t("chat:workspace.chat")}</span>
    {loggedIn && <ChatWorkspacePicker disabled={busy || chatLocked} />}
    <StatusPill />
    <div className="chat-session-buttons">
      <NewSessionButton disabled={chatLocked} />
      <button type="button" className={`ghost-btn mirror-toggle${enabled ? " mirror-toggle--active" : ""}${blocked ? " mirror-toggle--disabled" : ""}`}
        onClick={mirror} title={title} aria-label={title} aria-pressed={enabled} aria-disabled={blocked}
        data-testid="mirror-toggle"><MirrorIcon /></button>
    </div>
  </div>;
}
