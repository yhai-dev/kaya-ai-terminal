// Settings「跨机协同」面板（单脑 + 远程节点 v2）。
//
// 结构对齐 SettingsRemote 先例：settings-section 容器 + form-row 行 +
// 面板随 tab 切换卸载，无全局轮询。
//
// 数据源：
// - 准入配置：peer_access_get / peer_access_set（宿主独立管理 peers.json v2）。
//   总开关 enabled 开启即自动拉起底层 RelayChannel，不再要求去「远程访问」页另开开关。
// - 通道状态：remote_status（读 peer_enabled / connected / status / last_error）
//   并监听 remote:status 实时事件。
// - 设备列表：初始值取 listPeerDevices() 避免异步 peerList() 覆盖实时增量，
//   并与 config.devices 并集呈现离线但已配置授权的设备。
// - 本机 Agent 圈定：数据源为本机 Agent 目录（getCachedAgents / refreshAgentsCache）
//   过滤掉 antigravity-cli，彻底消除把对端 Agent 清单当成本机圈定的错误。

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { useTranslation } from "react-i18next";
import { useAuth } from "../lib/auth";
import type { AgentInfo } from "../lib/agents";
import { getCachedAgents, refreshAgentsCache } from "../lib/agentsCache";
import { isTerminalOnlyAgent } from "../lib/antigravity";
import {
  peerAccessGet,
  peerAccessSet,
  peerList,
  type PeerAccessConfigV2,
  type PeerAccessMode,
  type PeerInfoV2,
} from "../lib/peer";
import { peerDeviceDisplayName } from "../lib/peerDeviceName";
import { listPeerDevices, subscribePeerDevices } from "../lib/peerSync";
import { remoteStatus, type RemoteStatus } from "../lib/remote";
import { showToast } from "../lib/toast";

const ACCESS_MODES: readonly PeerAccessMode[] = ["off", "observe", "control"];

function channelStateText(
  t: (key: string, opts?: Record<string, unknown>) => string,
  status: RemoteStatus | null,
): { text: string; pillClass: string } {
  if (!status) {
    return { text: t("peer.channelDisconnected"), pillClass: "status-pill--err" };
  }
  const s = status.status ?? status.transport;
  if (status.connected || s === "online") {
    return { text: t("peer.channelConnected"), pillClass: "status-pill--idle" };
  }
  if (s === "connecting") {
    return { text: t("peer.channelConnecting"), pillClass: "status-pill--busy" };
  }
  if (s === "offline") {
    return { text: t("peer.channelOffline"), pillClass: "status-pill--warn" };
  }
  if (s === "auth_failed") {
    return { text: t("peer.channelAuthFailed"), pillClass: "status-pill--err" };
  }
  return { text: t("peer.channelDisconnected"), pillClass: "status-pill--err" };
}

function modeHintKey(mode: PeerAccessMode): string {
  switch (mode) {
    case "observe":
      return "peer.modeObserveHint";
    case "control":
      return "peer.modeControlHint";
    default:
      return "peer.modeOffHint";
  }
}

/** 计算切换指定 Agent 后的允许清单；禁止取消最后一个合法 Agent 以防退化为 []（全放行）。 */
export function resolveToggledPeerAgents(
  currentAgents: readonly string[],
  agentId: string,
  checked: boolean,
): { ok: true; agents: string[] } | { ok: false; reason: "terminal_only" | "last_agent" } {
  if (isTerminalOnlyAgent(agentId)) return { ok: false, reason: "terminal_only" };
  const baseAgents = currentAgents.filter((id) => !isTerminalOnlyAgent(id));
  if (!checked) {
    const nextAgents = baseAgents.filter((id) => id !== agentId);
    if (nextAgents.length === 0) return { ok: false, reason: "last_agent" };
    return { ok: true, agents: nextAgents };
  }
  const agents = baseAgents.includes(agentId)
    ? baseAgents
    : [...baseAgents, agentId];
  return { ok: true, agents };
}

export function SettingsPeer() {
  const { t } = useTranslation("settings");
  const tRef = useRef(t);
  tRef.current = t;
  const [config, setConfig] = useState<PeerAccessConfigV2 | null>(null);
  // 初始值直接取 peerSync 实时缓存，避免异步 peerList() 回写竞态覆盖新到达事件。
  const [devices, setDevices] = useState<PeerInfoV2[]>(() => listPeerDevices());
  const [channelStatus, setChannelStatus] = useState<RemoteStatus | null>(null);
  const [localCatalog, setLocalCatalog] = useState<AgentInfo[]>(() =>
    (getCachedAgents() ?? []).filter((a) => !isTerminalOnlyAgent(a.id)),
  );
  const [catalogLoaded, setCatalogLoaded] = useState<boolean>(
    () => getCachedAgents() !== null,
  );
  const [saving, setSaving] = useState(false);

  const loggedIn = useAuth((s) => s.snapshot !== null);
  const paidBlocked = useAuth((s) => !s.hasPaidAccess());

  const statusVersionRef = useRef(0);
  const mountedRef = useRef(true);

  const refreshChannelStatus = useCallback(async () => {
    const reqVersion = ++statusVersionRef.current;
    try {
      const s = await remoteStatus();
      if (!mountedRef.current || reqVersion !== statusVersionRef.current) return;
      if (s && typeof s === "object") setChannelStatus(s);
    } catch {
      // 查询失败静默保留上一次状态
    }
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    let cancelled = false;
    let liveUpdated = false;

    const unsubDevices = subscribePeerDevices(() => {
      liveUpdated = true;
      setDevices(listPeerDevices());
    });

    void peerAccessGet()
      .then((c) => {
        if (!cancelled && c) setConfig(c);
      })
      .catch((e) => showToast("error", tRef.current("peer.loadFailed", { error: String(e) })));

    void peerList()
      .then((list) => {
        // 若挂在期间 peerSync 已收到实时事件，保留实时缓存而不被旧快照覆盖
        if (!cancelled && !liveUpdated && Array.isArray(list)) {
          setDevices(list);
        }
      })
      .catch((e) => showToast("error", tRef.current("peer.loadFailed", { error: String(e) })));

    void refreshAgentsCache()
      .then((res) => {
        if (cancelled) return;
        if (res?.agents) {
          setLocalCatalog(res.agents.filter((a) => !isTerminalOnlyAgent(a.id)));
        }
        setCatalogLoaded(true);
      })
      .catch(() => {
        if (!cancelled) setCatalogLoaded(true);
      });

    let unlistenRemoteStatus: (() => void) | undefined;
    // 必须先完成 remote:status 事件订阅注册再发起初始 remote_status 查询，
    // 防止监听就绪窗口内的实时状态推送丢失并被旧快照覆盖。
    let listenPromise: Promise<() => void>;
    try {
      listenPromise = Promise.resolve(
        listen<RemoteStatus>("remote:status", (evt) => {
          if (!cancelled && mountedRef.current && evt?.payload) {
            statusVersionRef.current += 1;
            setChannelStatus(evt.payload);
          }
        }),
      );
    } catch (e) {
      listenPromise = Promise.reject(e);
    }
    void listenPromise
      .then((unlisten) => {
        if (cancelled) {
          unlisten();
          return;
        }
        unlistenRemoteStatus = unlisten;
        void refreshChannelStatus();
      })
      .catch(() => {
        // 非 Tauri 测试环境下 listen 可能未注册或拒绝，仍需兜底拉取一次初始状态
        if (!cancelled) void refreshChannelStatus();
      });

    return () => {
      cancelled = true;
      mountedRef.current = false;
      statusVersionRef.current += 1;
      unsubDevices();
      unlistenRemoteStatus?.();
    };
  }, [refreshChannelStatus]);

  // 统一写入口：乐观更新 → peer_access_set；失败 toast + 回滚（不留假状态）。
  const persist = useCallback(
    async (next: PeerAccessConfigV2) => {
      if (!config || saving) return;
      const prev = config;
      setSaving(true);
      setConfig(next);
      try {
        await peerAccessSet(next);
        void refreshChannelStatus();
      } catch (e) {
        setConfig(prev);
        showToast("error", t("peer.saveFailed", { error: String(e) }));
      } finally {
        setSaving(false);
      }
    },
    [config, saving, t, refreshChannelStatus],
  );

  const onToggleEnabled = useCallback(
    (enabled: boolean) => {
      if (!config) return;
      void persist({ ...config, version: 2, enabled });
    },
    [config, persist],
  );

  const onSelectMode = useCallback(
    (device: PeerInfoV2, mode: PeerAccessMode) => {
      if (!config) return;
      const nextDevices = { ...config.devices };
      if (mode === "off") {
        delete nextDevices[device.device_id];
      } else {
        const existing = nextDevices[device.device_id];
        const safeAgents = (existing?.agents ?? []).filter((id) => !isTerminalOnlyAgent(id));
        nextDevices[device.device_id] = {
          device_name: device.device_name,
          mode,
          agents: safeAgents,
        };
      }
      void persist({ ...config, version: 2, devices: nextDevices });
    },
    [config, persist],
  );

  const onSelectScope = useCallback(
    (deviceId: string, scope: "all" | "specific") => {
      if (!config) return;
      const entry = config.devices[deviceId];
      if (!entry || entry.mode === "off") return;
      const currentAgents = entry.agents.filter((id) => !isTerminalOnlyAgent(id));
      if (scope === "all") {
        if (currentAgents.length === 0) return;
        void persist({
          ...config,
          version: 2,
          devices: {
            ...config.devices,
            [deviceId]: { ...entry, agents: [] },
          },
        });
        return;
      }
      if (currentAgents.length > 0) return;
      const allLocalIds = localCatalog
        .map((a) => a.id)
        .filter((id) => !isTerminalOnlyAgent(id));
      if (allLocalIds.length === 0) return;
      void persist({
        ...config,
        version: 2,
        devices: {
          ...config.devices,
          [deviceId]: { ...entry, agents: allLocalIds },
        },
      });
    },
    [config, localCatalog, persist],
  );

  const onToggleAgent = useCallback(
    (deviceId: string, agentId: string, checked: boolean) => {
      if (!config) return;
      const entry = config.devices[deviceId];
      if (!entry || entry.mode === "off") return;
      const res = resolveToggledPeerAgents(entry.agents, agentId, checked);
      if (!res.ok) {
        if (res.reason === "last_agent") {
          showToast("warning", t("peer.agentsLastCannotUncheck"));
        }
        return;
      }
      void persist({
        ...config,
        version: 2,
        devices: {
          ...config.devices,
          [deviceId]: { ...entry, agents: res.agents },
        },
      });
    },
    [config, persist, t],
  );

  const enabled = config?.enabled ?? false;
  const controlsDisabled = config === null || saving;
  const devicesDisabled = controlsDisabled || !enabled;

  const mergedDevices = useMemo<PeerInfoV2[]>(() => {
    const knownIds = new Set(devices.map((d) => d.device_id));
    const configuredOffline: PeerInfoV2[] = Object.entries(config?.devices ?? {})
      .filter(([id]) => !knownIds.has(id))
      .map(([id, policy]) => ({
        device_id: id,
        device_name: policy.device_name,
        online: false,
        protocol_v: null,
        incompatible_version: false,
        last_seen_ms: 0,
      }));
    return [...devices, ...configuredOffline];
  }, [devices, config]);

  const channelPill = channelStateText(t, channelStatus);

  return (
    <div className="settings-section" data-testid="settings-peer-panel">
      <h3>{t("peer.title")}</h3>
      <p className="hint">{t("peer.hint")}</p>

      <div className="form-row" data-testid="settings-peer-channel-status">
        <span className={`status-pill ${channelPill.pillClass}`}>
          {t("peer.channelStatusLabel", { state: channelPill.text })}
        </span>
        {channelStatus?.last_error && (
          <p className="hint" data-testid="settings-peer-channel-error">
            {channelStatus.last_error}
          </p>
        )}
      </div>

      {!loggedIn && (
        <p className="hint" data-testid="settings-peer-login-hint">
          {t("peer.requiresLogin")}
        </p>
      )}
      {loggedIn && paidBlocked && (
        <p className="hint" data-testid="settings-peer-paid-hint">
          {t("peer.requiresSubscription")}
        </p>
      )}

      <div className="form-row">
        <label className="form-row-checkbox">
          <input
            type="checkbox"
            checked={enabled}
            disabled={controlsDisabled}
            onChange={(e) => onToggleEnabled(e.target.checked)}
            data-testid="settings-peer-enabled"
          />
          {t("peer.enabled")}
        </label>
        <p className="hint" data-testid="settings-peer-failclosed">
          {t("peer.failClosedHint")}
        </p>
      </div>

      {config !== null && !enabled && (
        <p className="hint" role="status" data-testid="settings-peer-disabled-banner">
          {t("peer.disabledBanner")}
        </p>
      )}

      <h3>{t("peer.devicesTitle")}</h3>
      <div
        className={`settings-peer-devices${!enabled ? " settings-peer-devices--disabled" : ""}`}
        aria-disabled={!enabled}
        data-testid="settings-peer-device-list"
      >
        {mergedDevices.length === 0 ? (
          <p className="hint" data-testid="settings-peer-empty">
            {t("peer.devicesEmpty")}
          </p>
        ) : (
          mergedDevices.map((d) => {
            const policy = config?.devices[d.device_id];
            const currentMode: PeerAccessMode = policy?.mode ?? "off";
            const incompatible = d.incompatible_version === true;
            const selectedAgents = (policy?.agents ?? []).filter(
              (id) => !isTerminalOnlyAgent(id),
            );
            // 本机非 AGY 协作 Agent 清单与设备已选历史（除 AGY 外）取并集，
            // 确保目录未命中或离线时也能取消勾选已选 Agent。
            const knownAgentIds = new Set(localCatalog.map((a) => a.id));
            const agentChoices: { id: string; displayName: string }[] = [
              ...localCatalog.map((a) => ({ id: a.id, displayName: a.display_name })),
              ...selectedAgents
                .filter((id) => !knownAgentIds.has(id))
                .map((id) => ({ id, displayName: id })),
            ];

            return (
              <div
                key={d.device_id}
                className="settings-peer-device"
                data-testid={`settings-peer-device-${d.device_id}`}
              >
                <div className="form-row">
                  <span
                    className={`status-pill ${d.online ? "status-pill--idle" : "status-pill--err"}`}
                    data-testid={`settings-peer-online-${d.device_id}`}
                  >
                    {d.online ? t("peer.online") : t("peer.offline")}
                  </span>
                  <strong className="ml-8">
                    {peerDeviceDisplayName(d.device_name, d.device_id)}
                  </strong>
                  {incompatible && (
                    <span
                      className="status-pill status-pill--warn ml-8"
                      data-testid={`settings-peer-incompatible-${d.device_id}`}
                    >
                      {t("peer.incompatibleVersion")}
                    </span>
                  )}
                </div>

                <div
                  className="form-row"
                  role="radiogroup"
                  aria-label={t("peer.modeLabel")}
                  data-testid={`settings-peer-modes-${d.device_id}`}
                >
                  {ACCESS_MODES.map((mode) => {
                    const modeDisabled =
                      devicesDisabled || (incompatible && mode !== "off");
                    const labelKey =
                      mode === "off"
                        ? "peer.modeOff"
                        : mode === "observe"
                          ? "peer.modeObserve"
                          : "peer.modeControl";
                    return (
                      <label key={mode} className="form-row-checkbox">
                        <input
                          type="radio"
                          name={`peer-mode-${d.device_id}`}
                          value={mode}
                          checked={currentMode === mode}
                          disabled={modeDisabled}
                          onChange={() => onSelectMode(d, mode)}
                          data-testid={`settings-peer-mode-${d.device_id}-${mode}`}
                        />
                        {t(labelKey)}
                      </label>
                    );
                  })}
                  <p className="hint" data-testid={`settings-peer-mode-hint-${d.device_id}`}>
                    {t(modeHintKey(currentMode))}
                  </p>
                </div>

                {currentMode !== "off" && (() => {
                  const agentScope: "all" | "specific" =
                    selectedAgents.length === 0 ? "all" : "specific";
                  const specificUnavailable =
                    agentScope === "all" && localCatalog.length === 0;
                  return (
                    <div
                      className="form-row"
                      data-testid={`settings-peer-agents-${d.device_id}`}
                    >
                      <p className="hint">{t("peer.agentsLabel")}</p>
                      <div
                        role="radiogroup"
                        aria-label={t("peer.agentsScopeLabel")}
                        data-testid={`settings-peer-scope-${d.device_id}`}
                      >
                        <label className="form-row-checkbox">
                          <input
                            type="radio"
                            name={`peer-scope-${d.device_id}`}
                            value="all"
                            checked={agentScope === "all"}
                            disabled={devicesDisabled || incompatible}
                            onChange={() => onSelectScope(d.device_id, "all")}
                            data-testid={`settings-peer-scope-${d.device_id}-all`}
                          />
                          {t("peer.agentsScopeAll")}
                        </label>
                        <label className="form-row-checkbox">
                          <input
                            type="radio"
                            name={`peer-scope-${d.device_id}`}
                            value="specific"
                            checked={agentScope === "specific"}
                            disabled={
                              devicesDisabled || incompatible || specificUnavailable
                            }
                            onChange={() => onSelectScope(d.device_id, "specific")}
                            data-testid={`settings-peer-scope-${d.device_id}-specific`}
                          />
                          {t("peer.agentsScopeSpecific")}
                        </label>
                      </div>
                      {agentScope === "all" ? (
                        <>
                          <p className="hint">{t("peer.agentsAllHint")}</p>
                          {!catalogLoaded && localCatalog.length === 0 ? (
                            <p className="hint">{t("peer.agentsLoading")}</p>
                          ) : (
                            localCatalog.length === 0 && (
                              <p
                                className="hint"
                                data-testid={`settings-peer-agents-empty-${d.device_id}`}
                              >
                                {t("peer.agentsSpecificEmpty")}
                              </p>
                            )
                          )}
                        </>
                      ) : !catalogLoaded && agentChoices.length === 0 ? (
                        <p className="hint">{t("peer.agentsLoading")}</p>
                      ) : (
                        <>
                          {agentChoices.map((a) => {
                            const isChecked = selectedAgents.includes(a.id);
                            const isLastChecked =
                              isChecked && selectedAgents.length === 1;
                            return (
                              <label key={a.id} className="form-row-checkbox">
                                <input
                                  type="checkbox"
                                  checked={isChecked}
                                  disabled={
                                    devicesDisabled ||
                                    incompatible ||
                                    isLastChecked
                                  }
                                  onChange={(e) =>
                                    onToggleAgent(
                                      d.device_id,
                                      a.id,
                                      e.target.checked,
                                    )
                                  }
                                  data-testid={`settings-peer-agent-${d.device_id}-${a.id}`}
                                />
                                {a.displayName}
                              </label>
                            );
                          })}
                          {selectedAgents.length === 1 && (
                            <p
                              className="hint"
                              data-testid={`settings-peer-agents-last-hint-${d.device_id}`}
                            >
                              {t("peer.agentsLastHint")}
                            </p>
                          )}
                        </>
                      )}
                    </div>
                  );
                })()}
              </div>
            );
          })
        )}
      </div>
    </div>
  );
}
