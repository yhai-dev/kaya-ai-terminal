// UpdateDialog —— 系统菜单  →「检查更新…」打开的独立更新弹窗
// (2026-08-09,由 AboutDialog 拆出:关于 = 关于,更新 = 更新;
//  2026-11-26 扩展为 Stable / Beta / Alpha 分通道检查与候选版本防竞态安装)。
//
// 打开即按当前持久化通道自动检查一次(手动动作,绕过 24h 节流)。弹窗内是显式状态机:
//   checking            → spinner + 「正在检查更新…」(等待)
//   has_update          → 新版本号 + 阶段 + 当前版本/通道 + 「下载并安装」(macOS) / 「前往下载」
//   waiting_for_channel → 当前版本高于所选通道最新候选,明确提示「不会自动降级」+ 「前往下载」(无自动安装)
//   up_to_date          → 「已是最新」+ 当前版本/阶段/通道
//   error               → 错误信息 + 「重试」
//
// 手动检查成功仍写 store.updateInfo + 刷新 lastUpdateCheckAt 节流时间戳
// (仅最新一轮 runId 允许发布,切换通道后晚到的旧结果绝不覆盖新通道)。

import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useStore } from "../lib/store";
import {
  UPDATE_CHANNELS,
  type ReleaseStage,
  type UpdateChannel,
} from "../lib/updateChannel";
import { checkAppUpdate, type UpdateCheckResult } from "../lib/updateCheck";
import { openExternalUrl, REGION } from "../lib/tauri";
import { isMacPlatform } from "../lib/platform";
import { drainBeforeClose } from "../lib/terminalTabs";
import {
  installAppUpdate,
  onUpdateDownloadProgress,
  restartApp,
} from "../lib/updaterInstall";
import type { UnlistenFn } from "@tauri-apps/api/event";

const RELEASE_STAGES: readonly ReleaseStage[] = [
  "stable",
  "alpha",
  "beta",
  "rc",
];

function isValidUpdateCheckResult(r: unknown): r is UpdateCheckResult {
  if (!r || typeof r !== "object") return false;
  const v = r as Record<string, unknown>;
  return (
    typeof v.has_update === "boolean" &&
    typeof v.waiting_for_channel === "boolean" &&
    !(v.has_update && v.waiting_for_channel) &&
    typeof v.latest_version === "string" &&
    typeof v.current_version === "string" &&
    typeof v.release_url === "string" &&
    typeof v.channel === "string" &&
    (UPDATE_CHANNELS as readonly string[]).includes(v.channel) &&
    typeof v.current_stage === "string" &&
    (RELEASE_STAGES as readonly string[]).includes(v.current_stage) &&
    typeof v.latest_stage === "string" &&
    (RELEASE_STAGES as readonly string[]).includes(v.latest_stage)
  );
}

type Phase =
  | { kind: "checking" }
  | { kind: "result"; result: UpdateCheckResult }
  | { kind: "error"; error: string };

/**
 * 一键安装状态机(2026-10-01,tauri-plugin-updater,仅 macOS 暴露):
 *   idle        → 「下载并安装」可点
 *   downloading → spinner + 进度(有 total 显示百分比,否则只显示进行中文案)
 *   installed   → 「立即重启」(drainBeforeClose 后 app.restart)
 *   unavailable → 更新源无自动安装包 → 回落「前往下载」
 *   error       → 失败文案 + 可重试 + 「前往下载」兜底
 * 与 Phase(检查)正交:检查框定「有没有」,安装负责「装没装上」。
 * 若通道在检查后前进(`update_changed`),清除 downloading 状态并自动重查。
 */
type InstallPhase =
  | { kind: "idle" }
  | { kind: "downloading"; downloaded: number; total: number | null }
  | { kind: "installed"; version: string }
  | { kind: "unavailable" }
  | { kind: "error"; error: string };

export function UpdateDialog({
  open,
  onClose,
}: {
  open: boolean;
  onClose: () => void;
}) {
  const { t } = useTranslation("settings");
  const updateChannel = useStore((s) => s.updateChannel);
  const setUpdateChannel = useStore((s) => s.setUpdateChannel);
  // runCheck 必须保持引用稳定(useCallback([])):effect deps 是
  // [open, runCheck],若 runCheck 随渲染变化,effect 每渲染重跑,再叠加
  // 下方 !open 分支的 setPhase 就会无限重渲染(测试环境的 useTranslation
  // mock 每次渲染都返回新 t 函数,曾实测触发 4GB OOM)。t 通过 ref 取最新。
  const tRef = useRef(t);
  tRef.current = t;
  const [phase, setPhase] = useState<Phase>({ kind: "checking" });
  const [install, setInstall] = useState<InstallPhase>({ kind: "idle" });
  const [changedNotice, setChangedNotice] = useState<{
    channel: UpdateChannel;
    version: string;
  } | null>(null);
  const openRef = useRef(open);
  openRef.current = open;
  const installUnlistenRef = useRef<UnlistenFn | null>(null);

  // runId 守卫:快速关闭→重开、连点重试或切换通道都会产生并发检查,旧请求
  // 晚到时不得覆盖新请求的界面或 store.updateInfo —— 只有最新 runId 允许发布。
  const runIdRef = useRef(0);
  const installIdRef = useRef(0);

  const runCheck = useCallback(
    async (
      channel: UpdateChannel,
      opts?: { keepChangedNotice?: boolean },
    ) => {
      const runId = ++runIdRef.current;
      if (!opts?.keepChangedNotice) {
        setChangedNotice(null);
      }
      setPhase({ kind: "checking" });
      try {
        const r = await checkAppUpdate(channel);
        if (
          runIdRef.current !== runId ||
          useStore.getState().updateChannel !== channel
        ) {
          return;
        }
        // Rust 契约是 Result struct 或 reject;这里仍对缺字段或通道不匹配
        // 的 payload 做防御:当成错误态展示,而不是在 render 里炸 undefined。
        if (!isValidUpdateCheckResult(r) || r.channel !== channel) {
          setPhase({
            kind: "error",
            error: tRef.current("update.invalidResult"),
          });
          return;
        }
        useStore.getState().setUpdateInfo(r);
        // 手动检查同样刷新节流时间戳 —— 避免刚手动查完,下次启动又自动查一次。
        useStore.getState().setLastUpdateCheckAt(Date.now());
        setPhase({ kind: "result", result: r });
      } catch (e) {
        if (
          runIdRef.current === runId &&
          useStore.getState().updateChannel === channel
        ) {
          // review 修复:Rust 侧 download_url 的 https 校验失败时返回英文技术串
          // ("download_url must use https scheme"),经 update.failed 模板原样
          // 直面用户。识别该串并映射到已有的 invalidResult 文案(与上方缺字段
          // 防御分支同口径:清单数据不可信 → "异常数据,请稍后重试"),其他错误
          // 仍走 update.failed 展示原始错误。
          const msg = String(e);
          setPhase({
            kind: "error",
            error: msg.includes("download_url must use https")
              ? tRef.current("update.invalidResult")
              : msg,
          });
        }
      }
    },
    [],
  );

  // 「下载并安装」:插件按当前通道 + 期望版本复核 → 验签 → 下载(进度事件)→ 原地替换 .app。
  // 组件常驻挂载,关掉弹窗不中断 —— 安装完成后下次手动重启即生效。
  const startInstall = useCallback(
    async (channel: UpdateChannel, expectedVersion: string) => {
      const installId = ++installIdRef.current;
      setChangedNotice(null);
      setInstall({ kind: "downloading", downloaded: 0, total: null });
      installUnlistenRef.current?.();
      installUnlistenRef.current = null;
      let unlisten: UnlistenFn | null = null;
      try {
        // listen 也可能 reject(IPC 层故障)—— 必须在 try 内,失败落错误
        // 态;否则未处理 rejection + 状态永远停在 downloading,用户无自救
        // 路径(2026-10-01 发版 review A-#2)。
        unlisten = await onUpdateDownloadProgress((p) => {
          if (installIdRef.current !== installId) return;
          setInstall((s) =>
            s.kind === "downloading"
              ? { kind: "downloading", downloaded: p.downloaded, total: p.total }
              : s,
          );
        });
        if (installIdRef.current !== installId) {
          return;
        }
        installUnlistenRef.current = unlisten;
        const r = await installAppUpdate(channel, expectedVersion);
        if (installIdRef.current !== installId) {
          return;
        }
        if (r && r.status === "installed" && typeof r.version === "string") {
          setInstall({ kind: "installed", version: r.version });
        } else if (r && r.status === "no_update") {
          setInstall({ kind: "unavailable" });
        } else if (
          r &&
          r.status === "update_changed" &&
          typeof r.latest_version === "string"
        ) {
          // 通道候选在检查后发生变化:清除旧下载态,弹窗仍打开时立即重查最新候选,绝不继续下载旧版本。
          setInstall({ kind: "idle" });
          if (!openRef.current) {
            return;
          }
          const activeChannel = useStore.getState().updateChannel;
          if (activeChannel === channel) {
            setChangedNotice({ channel, version: r.latest_version });
            void runCheck(channel, { keepChangedNotice: true });
          } else {
            void runCheck(activeChannel);
          }
        } else {
          setInstall({
            kind: "error",
            error: tRef.current("update.invalidResult"),
          });
        }
      } catch (e) {
        if (installIdRef.current === installId) {
          setInstall({ kind: "error", error: String(e) });
        }
      } finally {
        unlisten?.();
        if (installUnlistenRef.current === unlisten) {
          installUnlistenRef.current = null;
        }
      }
    },
    [runCheck],
  );

  // 「立即重启」:先 drain(合并 per-tab HISTFILE + flush persist)再
  // app.restart() —— restart 直接退进程,绕过 ExitRequested 合并钩子,
  // 不 drain 会丢未合并的终端历史。invoke 永不 resolve,fire-and-forget。
  const restartNow = useCallback(async () => {
    await drainBeforeClose();
    restartApp();
  }, []);

  const handleChannelChange = useCallback(
    (next: UpdateChannel) => {
      if (install.kind === "downloading" || install.kind === "installed") {
        return;
      }
      if (next === useStore.getState().updateChannel) return;
      setUpdateChannel(next);
      ++installIdRef.current;
      installUnlistenRef.current?.();
      installUnlistenRef.current = null;
      setInstall({ kind: "idle" });
      void runCheck(next);
    },
    [install.kind, runCheck, setUpdateChannel],
  );

  // 每次打开按当前持久化通道自动检查一次;open=false 时重置守卫(并回到
  // checking 态,避免重开瞬间闪上次的旧结果),下次打开再触发。
  const firedRef = useRef(false);
  useEffect(() => {
    if (!open) {
      firedRef.current = false;
      // 关窗后立即使在途检查失效,避免晚到结果在关窗期间写回 phase 导致下次重开闪旧状态。
      ++runIdRef.current;
      setChangedNotice(null);
      // 幂等重置:已在 checking 时返回同一对象,React bail out 不重渲染。
      setPhase((p) => (p.kind === "checking" ? p : { kind: "checking" }));
      setInstall((s) =>
        s.kind === "downloading" || s.kind === "installed"
          ? s
          : { kind: "idle" },
      );
      return;
    }
    if (!firedRef.current) {
      firedRef.current = true;
      void runCheck(useStore.getState().updateChannel);
    }
  }, [open, runCheck]);

  // Escape 关闭弹窗(与 Settings 同守卫:IME 合成中的 Esc 不拦截)。
  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      if (e.isComposing || e.keyCode === 229) return;
      onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, onClose]);

  if (!open) return null;

  const channelLabel = (ch: UpdateChannel) => t(`update.channels.${ch}`);
  const stageLabel = (st: ReleaseStage) => t(`update.stages.${st}`);
  const channelLocked =
    install.kind === "downloading" || install.kind === "installed";
  const showingAvailable =
    phase.kind === "result" && phase.result.has_update;
  // 关窗后重开若处于 downloading / installed(例如离线或仍在重检),
  // 仍需保留进度或「立即重启」入口,避免通道被锁但安装态消失。
  const activeInstallStatus =
    isMacPlatform() && install.kind === "downloading" ? (
      <div className="update-row" data-testid="update-installing">
        <span className="update-spinner" aria-hidden="true" />
        <span>
          {install.total
            ? t("update.installingPercent", {
                percent: Math.min(
                  100,
                  Math.floor((install.downloaded / install.total) * 100),
                ),
              })
            : t("update.installing")}
        </span>
      </div>
    ) : isMacPlatform() && install.kind === "installed" ? (
      <div data-testid="update-installed">
        <p className="update-headline">
          {t("update.installed", { version: install.version })}
        </p>
        <button
          className="ghost-btn"
          data-testid="update-restart"
          onClick={() => void restartNow()}
        >
          {t("update.restartNow")}
        </button>
      </div>
    ) : null;

  return (
    <div className="modal-mask" onClick={onClose}>
      <div className="modal" onClick={(e) => e.stopPropagation()}>
        <div className="modal-header">
          <h2>{t("update.title")}</h2>
          <button
            className="icon-btn"
            onClick={onClose}
            data-testid="update-dialog-close"
          >
            {t("close")}
          </button>
        </div>
        <div className="modal-body">
          <div className="update-status" data-testid="update-dialog">
            <div className="form-row update-channel-row">
              <label htmlFor="update-channel-select">
                {t("update.channelLabel")}
              </label>
              <select
                id="update-channel-select"
                data-testid="update-channel-select"
                value={updateChannel}
                disabled={channelLocked}
                onChange={(e) => {
                  const next = e.target.value as UpdateChannel;
                  if ((UPDATE_CHANNELS as readonly string[]).includes(next)) {
                    handleChannelChange(next);
                  }
                }}
              >
                {UPDATE_CHANNELS.map((ch) => (
                  <option key={ch} value={ch}>
                    {channelLabel(ch)}
                  </option>
                ))}
              </select>
              <p
                className="hint update-channel-risk"
                data-testid="update-channel-risk"
              >
                {t(`update.channelRisk.${updateChannel}`)}
              </p>
            </div>

            {changedNotice && changedNotice.channel === updateChannel && (
              <p className="hint" data-testid="update-changed-notice">
                {t(
                  phase.kind === "checking"
                    ? "update.candidateChanged"
                    : "update.candidateChangedResolved",
                  { version: changedNotice.version },
                )}
              </p>
            )}

            {phase.kind === "checking" && (
              <div className="update-row" data-testid="update-checking">
                <span className="update-spinner" aria-hidden="true" />
                <span>{t("update.checking")}</span>
              </div>
            )}

            {phase.kind === "result" && phase.result.has_update && (
              <div data-testid="update-available">
                <p className="update-headline">
                  {t("update.availableWithStage", {
                    version: phase.result.latest_version,
                    stage: stageLabel(phase.result.latest_stage),
                  })}
                </p>
                <p className="hint" data-testid="update-version-meta">
                  {t("update.currentVersionWithStage", {
                    version: phase.result.current_version,
                    stage: stageLabel(phase.result.current_stage),
                    channel: channelLabel(phase.result.channel),
                  })}
                </p>

                {/* 一键安装(2026-10-01,macOS):下载 + 原地替换 .app,
                    不经 dmg 挂载;Windows 暂只保留浏览器下载路径。 */}
                {activeInstallStatus}

                {isMacPlatform() && install.kind === "error" && (
                  <p className="hint" data-testid="update-install-error">
                    {t("update.installFailed", { error: install.error })}
                  </p>
                )}

                {isMacPlatform() && install.kind === "unavailable" && (
                  <p className="hint" data-testid="update-install-unavailable">
                    {t("update.installUnavailable")}
                  </p>
                )}

                {(install.kind === "idle" ||
                  install.kind === "error" ||
                  install.kind === "unavailable") && (
                  <div className="update-actions">
                    {isMacPlatform() && (
                      <button
                        className="ghost-btn"
                        data-testid="update-install"
                        onClick={() =>
                          void startInstall(
                            phase.result.channel,
                            phase.result.latest_version,
                          )
                        }
                      >
                        {t("update.install")}
                      </button>
                    )}
                    <button
                      className="ghost-btn"
                      data-testid="update-download"
                      onClick={() =>
                        void openExternalUrl(phase.result.release_url)
                      }
                    >
                      {t("update.download")}
                    </button>
                  </div>
                )}
              </div>
            )}

            {phase.kind === "result" &&
              !phase.result.has_update &&
              phase.result.waiting_for_channel && (
                <div data-testid="update-waiting">
                  <p className="update-headline">
                    {t("update.waitingForChannel")}
                  </p>
                  <p className="hint">
                    {t("update.waitingDetail", {
                      current: phase.result.current_version,
                      currentStage: stageLabel(phase.result.current_stage),
                      latest: phase.result.latest_version,
                      latestStage: stageLabel(phase.result.latest_stage),
                      channel: channelLabel(phase.result.channel),
                    })}
                  </p>
                  <div className="update-actions">
                    <button
                      className="ghost-btn"
                      data-testid="update-download"
                      onClick={() =>
                        void openExternalUrl(phase.result.release_url)
                      }
                    >
                      {t("update.download")}
                    </button>
                  </div>
                </div>
              )}

            {phase.kind === "result" &&
              !phase.result.has_update &&
              !phase.result.waiting_for_channel && (
                <div data-testid="update-uptodate">
                  <p className="update-headline">
                    {t("update.upToDate", {
                      version: phase.result.current_version,
                    })}
                  </p>
                  <p className="hint" data-testid="update-version-meta">
                    {t("update.currentVersionWithStage", {
                      version: phase.result.current_version,
                      stage: stageLabel(phase.result.current_stage),
                      channel: channelLabel(phase.result.channel),
                    })}
                  </p>
                </div>
              )}

            {phase.kind === "error" && (
              <div data-testid="update-error">
                <p className="update-headline">
                  {t("update.failed", { error: phase.error })}
                </p>
                <button
                  className="ghost-btn"
                  data-testid="update-retry"
                  onClick={() => void runCheck(updateChannel)}
                >
                  {t("update.retry")}
                </button>
              </div>
            )}

            {!showingAvailable && activeInstallStatus}

            <p className="hint update-privacy">
              {t(REGION === "intl" ? "update.hintIntl" : "update.hint")}
            </p>
          </div>
        </div>
      </div>
    </div>
  );
}
