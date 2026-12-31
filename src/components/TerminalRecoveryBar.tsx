import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import { useTranslation } from "react-i18next";
import { resumableAgentFromCatalog, resumeLastAgent } from "../lib/agentRecovery";
import { isTerminalOnlyAgent } from "../lib/antigravity";
import { shellInputIdle } from "../lib/tauri";
import { getCachedAgents, refreshAgentsCache } from "../lib/agentsCache";
import {
  getRunningAgent,
  runningAgentsVersion,
  subscribeRunningAgents,
} from "../lib/runningAgents";
import { findPaneById, useStore, type TerminalPane } from "../lib/store";

interface TerminalRecoveryBarProps {
  paneId: string;
  historyState: "loading" | "ready" | "degraded";
  hasHistory: boolean;
}

type ResumePhase = "idle" | "checking" | "waiting" | "failed" | "quarantined" | "unconfirmed";

// 与新标签启动的前台确认窗口一致。
const RESUME_OBSERVE_MS = 20_000;
const IDLE_PROBE_DEBOUNCE_MS = 200;
const IDLE_PROBE_RETRY_DELAYS_MS = [500, 1_000, 2_000, 2_000] as const;

function resumeKey(paneId: string, pane: TerminalPane | undefined): string {
  const agentId = pane?.lastAgentId ?? "";
  const directory = isTerminalOnlyAgent(agentId) ? `\0${pane?.cwd ?? ""}` : "";
  return `${paneId}\0${pane?.sessionId ?? ""}\0${agentId}${directory}`;
}

/**
 * 静态历史提示是**瞬态**的(2026-11-11):交接完成后显示一次,约 6 秒后
 * 自动消失。旧行为是 `historyState=ready && hasHistory` 之后永久显示 ——
 * 恢复栏常驻在终端顶部,像一条贴纸。
 */
const STATIC_HISTORY_NOTICE_MS = 6_000;

export function TerminalRecoveryBar({
  paneId,
  historyState,
  hasHistory,
}: TerminalRecoveryBarProps) {
  const { t } = useTranslation("terminal");
  useSyncExternalStore(subscribeRunningAgents, runningAgentsVersion);
  const [phase, setPhase] = useState<ResumePhase>("idle");
  const [catalog, setCatalog] = useState(getCachedAgents());
  const inFlightRef = useRef<object | null>(null);
  const pane = useStore((state) => findPaneById(state.terminal.tabs, paneId)?.pane);
  const currentAgentId = pane?.lastAgentId ?? "";
  const directoryResume = isTerminalOnlyAgent(currentAgentId);
  // 2026-11-11:恢复栏出现且**有续聊候选**时刷新 agent 目录。旧行为只在
  // 缓存为空时探一次 —— 缓存可能是 agent 安装前的旧快照,只信缓存就让
  // 「已装但不在旧目录里」的 agent 永远拿不到续聊入口。刷新是只读探测
  // (agents_list),不写 PTY;点击前的 fresh-check 仍在 resumeLastAgent 里
  // (它自己再探一次目录 + 复核 shell 空闲 + 会话未换代),不受这里的缓存影响。
  // 2026-11-15:缓存缺当前 agent id 时**强制**发起新探测 —— 在途单飞可能
  // 是安装完成前发起的旧代际,复用它等于没刷新(见 agentsCache 代际注释)。
  useEffect(() => {
    const cached = getCachedAgents();
    if (!currentAgentId && cached !== null) return;
    const missingCurrent = currentAgentId !== ""
      && !(cached ?? []).some((entry) => entry.id === currentAgentId);
    let current = true;
    refreshAgentsCache(missingCurrent ? { force: true } : undefined)
      .then((result) => {
        if (current && result) setCatalog(result.agents);
      })
      .catch(() => {});
    return () => { current = false; };
    // 依赖只放 currentAgentId:目录刷新本身不改变候选,不能进循环
    // (setCatalog → 新数组 → 再刷)。
  }, [currentAgentId]);
  const paneSessionId = pane?.sessionId ?? "";
  const recoveryKey = resumeKey(paneId, pane);
  const running = getRunningAgent(paneId);
  const lastAgentId = currentAgentId;
  const recovered = running?.agentId === lastAgentId && !running.origin;
  const retryNeedsIdle = phase === "unconfirmed";
  const idleCheckKey = `${recoveryKey}\0${pane?.title ?? ""}\0${pane?.hasForeground ?? false}\0${retryNeedsIdle}`;
  const [idleCheck, setIdleCheck] = useState<{ key: string; idle: boolean }>();
  const shellIdle = idleCheck?.key === idleCheckKey ? idleCheck.idle : false;
  const lastIdleProbeAtRef = useRef(0);
  useEffect(() => {
    lastIdleProbeAtRef.current = 0;
  }, [recoveryKey]);
  useEffect(() => {
    if (!currentAgentId || !paneSessionId || recovered || pane?.status !== "alive") return;
    let current = true;
    let debounceTimer: ReturnType<typeof setTimeout> | undefined;
    let retryTimer: ReturnType<typeof setTimeout> | undefined;
    let retryAttempt = 0;

    const runProbe = () => {
      if (!current) return;
      lastIdleProbeAtRef.current = Date.now();
      void shellInputIdle(paneId, paneSessionId).then((idle) => {
        if (!current) return;
        setIdleCheck({ key: idleCheckKey, idle });
        if (!idle && retryAttempt < IDLE_PROBE_RETRY_DELAYS_MS.length) {
          const retryDelay = IDLE_PROBE_RETRY_DELAYS_MS[retryAttempt]!;
          retryAttempt += 1;
          retryTimer = setTimeout(() => {
            retryTimer = undefined;
            runProbe();
          }, retryDelay);
        }
      });
    };

    const elapsed = lastIdleProbeAtRef.current === 0
      ? IDLE_PROBE_DEBOUNCE_MS
      : Date.now() - lastIdleProbeAtRef.current;
    if (elapsed >= IDLE_PROBE_DEBOUNCE_MS) {
      runProbe();
    } else {
      debounceTimer = setTimeout(() => {
        debounceTimer = undefined;
        runProbe();
      }, IDLE_PROBE_DEBOUNCE_MS - elapsed);
    }

    return () => {
      current = false;
      if (debounceTimer !== undefined) clearTimeout(debounceTimer);
      if (retryTimer !== undefined) clearTimeout(retryTimer);
    };
  }, [paneId, currentAgentId, paneSessionId, pane?.status, recovered, idleCheckKey]);
  const recoveryKeyRef = useRef(recoveryKey);
  recoveryKeyRef.current = recoveryKey;
  useEffect(() => {
    inFlightRef.current = null;
    setPhase("idle");
  }, [recoveryKey]);
  useEffect(() => {
    if (!recovered) return;
    inFlightRef.current = null;
    setPhase("idle");
  }, [recovered]);
  useEffect(() => {
    if (phase !== "waiting" || recovered) return;
    const timer = setTimeout(() => {
      const currentPane = findPaneById(useStore.getState().terminal.tabs, paneId)?.pane;
      if (currentPane?.status !== "alive" || resumeKey(paneId, currentPane) !== recoveryKey
        || getRunningAgent(paneId)?.agentId === currentAgentId) return;
      // 命令已提交，写入前的空闲结果不能用于这一次重试。
      setIdleCheck(undefined);
      setPhase("unconfirmed");
    }, RESUME_OBSERVE_MS);
    return () => clearTimeout(timer);
  }, [phase, recovered, paneId, recoveryKey, currentAgentId]);
  const agent = catalog?.find((entry) => entry.id === lastAgentId);
  const agentName = agent?.display_name ?? lastAgentId;
  const canResume = pane?.status === "alive"
    && Boolean(pane.sessionId)
    && shellIdle
    && resumableAgentFromCatalog(lastAgentId, catalog) !== undefined;

  // 瞬态静态历史提示:每次静态历史交接完成显示一次,约 6 秒后自动消失。
  // 「新一轮交接」的判定(2026-11-15 与 loading 解耦):只要**离开**
  // 「ready + 有历史」这个展示态(degraded / 无历史 / loading),就复位
  // notified 与提示 —— 旧实现只在 loading 时复位,未来若出现不经 loading
  // 的交接(reconnect 直接 ready→ready),提示会永久失去再次亮起的机会。
  // handoffNotifiedRef 仍保证**稳态内普通重渲染不重亮**(提示只由计时器
  // 回落);计时器也只在真正进入该态时重排,普通重渲染不会把倒计时推后。
  const [staticNotice, setStaticNotice] = useState(false);
  const handoffNotifiedRef = useRef(false);
  useEffect(() => {
    if (historyState !== "ready" || !hasHistory) {
      // 不在「已交接 + 有历史」的展示态 —— 允许下一次进入时再提示一次。
      handoffNotifiedRef.current = false;
      setStaticNotice(false);
      return;
    }
    if (handoffNotifiedRef.current) return;
    handoffNotifiedRef.current = true;
    setStaticNotice(true);
    const timer = setTimeout(() => setStaticNotice(false), STATIC_HISTORY_NOTICE_MS);
    return () => clearTimeout(timer);
  }, [historyState, hasHistory]);

  if (historyState === "loading") {
    return <div className="terminal-recovery-bar">{t("recovery.historyLoading")}</div>;
  }
  const showAgentExitCopy = !recovered && Boolean(lastAgentId);
  const showStaticCopy = (recovered || !lastAgentId) && hasHistory && staticNotice;
  const showResumeWaitingCopy = !recovered && phase === "waiting";
  const showResumeFailedCopy = !recovered && (phase === "failed" || phase === "quarantined");
  const showResumeUnconfirmedCopy = !recovered && phase === "unconfirmed";
  const showResumeButton = !recovered && canResume && phase !== "waiting";
  // 没有常驻内容时整条 bar 返回 null —— 不留一条空白条(瞬态提示消失后)。
  // 2026-11-11:降级(historyState="degraded")提示已按用户要求完全移除 ——
  // 降级本身仍由 Terminal 侧记录并走 live fallback,只是不再上屏。
  if (
    !showAgentExitCopy
    && !showStaticCopy
    && !showResumeWaitingCopy
    && !showResumeFailedCopy
    && !showResumeUnconfirmedCopy
    && !showResumeButton
  ) {
    return null;
  }

  const resume = async () => {
    if (inFlightRef.current) return;
    const ticket = {};
    const attemptedKey = recoveryKeyRef.current;
    inFlightRef.current = ticket;
    setPhase("checking");
    try {
      const result = await resumeLastAgent(paneId);
      if (recoveryKeyRef.current !== attemptedKey || inFlightRef.current !== ticket) return;
      if (directoryResume) {
        const currentPane = findPaneById(useStore.getState().terminal.tabs, paneId)?.pane;
        if (currentPane?.status !== "alive" || resumeKey(paneId, currentPane) !== attemptedKey) return;
      }
      if (result.kind === "submitted" && (!directoryResume || result.agentId === currentAgentId)) setPhase("waiting");
      else if (result.kind === "rejected" && result.reason === "write-failed") {
        setPhase(result.quarantined ? "quarantined" : "failed");
      }
      else setPhase("idle");
    } finally {
      if (inFlightRef.current === ticket) inFlightRef.current = null;
    }
  };

  return (
    <div className="terminal-recovery-bar">
      <div className="terminal-recovery-copy">
        {showAgentExitCopy && <div>{t("recovery.agentExited", { agent: agentName })}</div>}
        {showStaticCopy && <div>{t("recovery.staticHistory")}</div>}
        {showResumeWaitingCopy && <div>{t("recovery.resumeWaiting", { agent: agentName })}</div>}
        {showResumeFailedCopy && <div>{t(phase === "quarantined" ? "writeDomainQuarantined" : "recovery.resumeFailed")}</div>}
        {showResumeUnconfirmedCopy && <div role="status">{t("recovery.resumeUnconfirmed", { agent: agentName })}</div>}
      </div>
      {showResumeButton && (
        <button
          type="button"
          data-testid="terminal-resume-agent"
          disabled={phase === "checking"}
          onClick={() => void resume()}
        >
          {t(directoryResume ? "recovery.directoryResume" : "recovery.resumeAction")}
        </button>
      )}
    </div>
  );
}
