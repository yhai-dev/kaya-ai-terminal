import {
  forwardRef,
  useCallback,
  useEffect,
  useImperativeHandle,
  useRef,
  useState,
} from "react";
import { useTranslation } from "react-i18next";
import { toast } from "../lib/toast";
import { openExternalUrl } from "../lib/tauri";
import { useStore } from "../lib/store";
import type { ScrubLevel } from "../lib/scrubber";
import { useOptionalAppNavigation, useScopedDraft } from "./AppNavigation";
import {
  gatewayGetStatus,
  gatewaySetFlags,
  gatewaySetScrubLevel,
  gatewayTokenMapGet,
  gatewayTokenMapSet,
  validateTokenMapEntries,
  type GatewayScrubLevel,
  type GatewayStatus,
  type TokenMapEntry,
} from "../lib/gateway";
/** Rust 侧 owner 互斥错误的 sentinel 前缀(gateway_tauri.rs ensure_not_blocked)。 */
const OWNER_BLOCKED_PREFIX = "gateway_owner_blocked:";

const PRIVACY_DOC_URL =
  "https://github.com/yhai-dev/kaya-ai-terminal/blob/main/docs/PRIVACY.md";

/** 从错误串里提取 owner-blocked 的占用方 variant;非该错误返回 null。 */
function ownerBlockedVariant(e: unknown): string | null {
  const s = String(e);
  const i = s.indexOf(OWNER_BLOCKED_PREFIX);
  if (i < 0) return null;
  return s.slice(i + OWNER_BLOCKED_PREFIX.length).trim() || "unknown";
}

export interface SettingsOutputProtectionHandle {
  isDirty: () => boolean;
  save: () => Promise<boolean>;
}

export const SettingsOutputProtection = forwardRef<SettingsOutputProtectionHandle>(
  function SettingsOutputProtection(_props, ref) {
  const { t } = useTranslation("settings");
  const navigation = useOptionalAppNavigation();
  const scrubLevel = useStore((s) => s.scrubLevel);
  const [toolLevel, setToolLevel] = useState(scrubLevel);
  const saveToolLevel = async () => {
    if (toolLevel !== scrubLevel) useStore.getState().setScrubLevel(toolLevel);
    return true;
  };
  useScopedDraft({
    id: "output-protection:tools", label: t("scrubber.title"),
    isDirty: () => toolLevel !== scrubLevel, isSaving: () => false,
    discard: () => setToolLevel(scrubLevel), save: saveToolLevel,
  });
  const [status, setStatus] = useState<GatewayStatus | null>(null);
  // 启停 / flags 的在飞标记(同一把锁:都是写共享 config 的操作)。
  const [busy, setBusy] = useState(false);
  // 令牌表草稿:null = 尚未加载;编辑即 dirty,保存成功 / 失败后重拉回声。
  const [map, setMap] = useState<TokenMapEntry[] | null>(null);
  const [mapDirty, setMapDirty] = useState(false);
  const [mapInvalid, setMapInvalid] = useState(false);
  const [mapSaving, setMapSaving] = useState(false);
  const writeLock = useRef(false);
  const savedMap = useRef<TokenMapEntry[] | null>(null);
  // 2026-10-15 发版 review round-2 F2:令牌表读取失败**不**回落空表 ——
  // 空表可编可存,一次保存会把用户既有令牌表静默清空;失败时编辑器
  // 不渲染,给重试入口(与 refreshStatus 失败「保留上次已知状态」同口径)。
  const [mapLoadFailed, setMapLoadFailed] = useState(false);
  const refreshStatus = useCallback(async () => {
    try {
      setStatus(await gatewayGetStatus());
    } catch {
      // 状态查询失败不打扰用户,面板保留上次已知状态(同 SettingsRemote 口径)
    }
  }, []);

  const loadMap = useCallback(() => {
    gatewayTokenMapGet()
      .then((entries) => {
        setMap(entries);
        savedMap.current = entries;
        setMapLoadFailed(false);
      })
      .catch(() => setMapLoadFailed(true));
  }, []);

  useEffect(() => {
    void refreshStatus();
    loadMap();
  }, [refreshStatus, loadMap]);

  const blocked = status?.blocked_by != null;

  /** 写操作共用的错误出口:owner 冲突走本地化占用提示,其余裸错误上 toast;
   *  两种分支都重拉一次状态(占用事实可能刚发生 / 面板显示可能已过时)。 */
  const handleWriteError = useCallback(
    (e: unknown) => {
      const variant = ownerBlockedVariant(e);
      if (variant !== null) {
        toast.error(t("gateway.ownerBlocked", { variant }));
      } else {
        toast.error(t("gateway.toggleFailed", { error: String(e) }));
      }
      void refreshStatus();
    },
    [t, refreshStatus],
  );

  const onFlag = useCallback(
    async (flag: "strict_unknown", v: boolean) => {
      if (writeLock.current || status === null || blocked) return;
      writeLock.current = true;
      setBusy(true);
      try {
        setStatus(await gatewaySetFlags({ [flag]: v }));
      } catch (e) {
        handleWriteError(e);
      } finally {
        setBusy(false);
        writeLock.current = false;
      }
    },
    [status, blocked, handleWriteError],
  );

  const onSaveMap = useCallback(async () => {
    if (map === null || mapLoadFailed || writeLock.current || status === null || blocked) return false;
    if (!mapDirty) return true;
    const validated = validateTokenMapEntries(map);
    if (validated === null) {
      setMapInvalid(true);
      return false;
    }
    setMapInvalid(false);
    setMapSaving(true);
    writeLock.current = true;
    try {
      await gatewayTokenMapSet(validated);
      setMap(validated);
      savedMap.current = validated;
      setMapDirty(false);
      toast.info(t("gateway.tokenMapSaved"));
      return true;
    } catch (e) {
      const variant = ownerBlockedVariant(e);
      if (variant !== null) {
        toast.error(t("gateway.ownerBlocked", { variant }));
        void refreshStatus();
      } else {
        toast.error(t("gateway.tokenMapSaveFailed", { error: String(e) }));
      }
      return false;
    } finally {
      setMapSaving(false);
      writeLock.current = false;
    }
  }, [map, mapDirty, mapLoadFailed, status, blocked, t, refreshStatus]);

  useImperativeHandle(ref, () => ({ isDirty: () => mapDirty, save: onSaveMap }), [mapDirty, onSaveMap]);
  useScopedDraft({
    id: "output-protection:gateway-map", label: t("gateway.tokenMapTitle"),
    isDirty: () => mapDirty, isSaving: () => writeLock.current,
    discard: () => { setMap(savedMap.current); setMapDirty(false); setMapInvalid(false); },
    save: onSaveMap,
  });

  const statusText =
    status === null
      ? ""
      : blocked
        ? t("gateway.statusBlocked", { variant: status.blocked_by })
        : status.running
          ? t("gateway.statusRunning", { port: status.port })
          : t("gateway.statusStopped");

  return (
    <div className="settings-section" data-testid="settings-output-protection-panel">
      <h3>{t("scrubber.title")}</h3>
      <p className="hint">{t("scrubber.hint")}</p>
      <div className="form-row">
        <select data-testid="settings-scrub-level" aria-label={t("scrubber.title")} value={toolLevel}
          onChange={(event) => setToolLevel(event.target.value as ScrubLevel)}>
          <option value="strict">{t("scrubber.strict")}</option>
          <option value="balanced">{t("scrubber.balanced")}</option>
          <option value="aggressive">{t("scrubber.aggressive")}</option>
        </select>
        <div className="settings-inline-actions">
          <button type="button" className="primary-btn" data-testid="settings-save" disabled={toolLevel === scrubLevel}
            onClick={() => void saveToolLevel()}>{t("save")}</button>
        </div>
      </div>
      <h3>{t("gateway.title")}</h3>
      <button className="ghost-btn" onClick={() => void navigation?.navigate(
        { kind: "tool", page: "gateway-privacy" }, { location: { kind: "settings", page: "output-protection" } })}>
        {t("gatewayPrivacy.title")}
      </button>
      {/* ② 说明文案:流量脱敏 + key 不落配置 + PRIVACY 链接 */}
      <p className="hint">{t("gateway.hint")}</p>
      <p className="hint">
        <button
          type="button"
          className="ghost-btn"
          onClick={() => void openExternalUrl(PRIVACY_DOC_URL)}
          data-testid="settings-gateway-privacy-link"
        >
          {t("gateway.privacyLink")}
        </button>
      </p>

      <p className="hint" data-testid="settings-gateway-status">
        {statusText}
      </p>
      {blocked && (
        <p className="hint" data-testid="settings-gateway-blocked-hint">
          {t("gateway.blockedHint", { variant: status.blocked_by })}
        </p>
      )}

      {/* ③ 脱敏档位(2026-10-22 解耦:网关独立设置,新默认 Minimal(只自动拦截明确 secret);
          用户输入固定 aggressive、工具输出默认 aggressive 且通用页可调,均与此无关。status 是唯一事实源,
          加载失败(status=null)时禁用,不拿猜的值去覆盖真实档位) */}
      <div className="form-row">
        <label>{t("gateway.scrubLevel")}</label>
        <div>
          <select
            data-testid="settings-gateway-scrub-level"
            value={status?.scrub_level ?? "strict"}
            disabled={busy || mapSaving || blocked || status === null}
            onChange={async (e) => {
              const level = e.target.value as GatewayScrubLevel;
              if (writeLock.current || blocked || status === null) return;
              writeLock.current = true;
              setBusy(true);
              try {
                await gatewaySetScrubLevel(level);
                await refreshStatus();
              } catch (err) {
                handleWriteError(err);
              } finally {
                setBusy(false);
                writeLock.current = false;
              }
            }}
          >
            <option value="strict">{t("scrubber.strict")}</option>
            <option value="balanced">{t("scrubber.balanced")}</option>
            <option value="aggressive">{t("scrubber.aggressive")}</option>
          </select>
          <span className="hint hint--sub ml-8">
            {t("gateway.scrubLevelHint")}
          </span>
        </div>
      </div>

      {/* ⑤ 未知路径 strict 开关(§16-E1:不随 ScrubLevel 联动) */}
      <div className="form-row">
        <label className="form-row-checkbox">
          <input
            type="checkbox"
            checked={status?.strict_unknown ?? false}
            disabled={busy || mapSaving || status === null || blocked}
            onChange={(e) => void onFlag("strict_unknown", e.target.checked)}
            data-testid="settings-gateway-strict-unknown"
          />
          {t("gateway.strictUnknown")}
        </label>
        <p className="hint">{t("gateway.strictUnknownHint")}</p>
      </div>

      {/* ⑦ 用户令牌表编辑器(§14.4) */}
      <h3>{t("gateway.tokenMapTitle")}</h3>
      <p className="hint">{t("gateway.tokenMapHint")}</p>
      {mapLoadFailed && (
        <p className="hint" data-testid="settings-token-map-load-failed">
          {t("gateway.tokenMapLoadFailed")}{" "}
          <button type="button" className="ghost-btn" onClick={loadMap}>
            {t("gateway.tokenMapRetry")}
          </button>
        </p>
      )}
      {map !== null && (
        <>
          {map.map((entry, i) => (
            <div className="form-row" key={i}>
              <div className="input-with-btn">
                <input
                  type="text"
                  value={entry.truth}
                  placeholder={t("gateway.tokenMapTruthPlaceholder")}
                  disabled={blocked || mapSaving || busy || status === null}
                  onChange={(e) => {
                    const next = map.slice();
                    next[i] = { ...entry, truth: e.target.value };
                    setMap(next);
                    setMapDirty(true);
                    setMapInvalid(false);
                  }}
                  data-testid={`settings-token-map-truth-${i}`}
                />
                <input
                  type="text"
                  value={entry.token}
                  placeholder={t("gateway.tokenMapTokenPlaceholder")}
                  disabled={blocked || mapSaving || busy || status === null}
                  spellCheck={false}
                  autoComplete="off"
                  onChange={(e) => {
                    const next = map.slice();
                    next[i] = { ...entry, token: e.target.value };
                    setMap(next);
                    setMapDirty(true);
                    setMapInvalid(false);
                  }}
                  data-testid={`settings-token-map-token-${i}`}
                />
                <button
                  type="button"
                  className="ghost-btn"
                  disabled={blocked || mapSaving || busy || status === null}
                  onClick={() => {
                    setMap(map.filter((_, j) => j !== i));
                    setMapDirty(true);
                    setMapInvalid(false);
                  }}
                  data-testid={`settings-token-map-delete-${i}`}
                >
                  {t("gateway.tokenMapDelete")}
                </button>
              </div>
            </div>
          ))}
          <div className="form-row">
            <div>
              <button
                type="button"
                className="ghost-btn"
                disabled={blocked || mapSaving || busy || status === null}
                onClick={() => {
                  setMap([...map, { truth: "", token: "" }]);
                  setMapDirty(true);
                }}
                data-testid="settings-token-map-add"
              >
                {t("gateway.tokenMapAdd")}
              </button>
              <button
                type="button"
                className="ghost-btn ml-8"
                disabled={blocked || mapSaving || busy || status === null || !mapDirty}
                onClick={() => void onSaveMap()}
                data-testid="settings-token-map-save"
              >
                {t("gateway.tokenMapSave")}
              </button>
            </div>
            {mapInvalid && (
              <p className="hint" data-testid="settings-token-map-error">
                {t("gateway.tokenMapInvalid")}
              </p>
            )}
          </div>
        </>
      )}

    </div>
  );
  },
);
