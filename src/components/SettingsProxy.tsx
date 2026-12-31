// 应用级网络代理设置下钻页(2026-10-29 Task 5)。
//
// 安全契约:
// - 公开配置不含密码;密码只作为 `proxy_config_set` 的一次性入参,
//   成功后立即清空本地 state,绝不写 store/localStorage/日志。
// - 从不调用 secret_get,也不把密码回显到摘要或错误文本里。
// - 关闭代理(enabled=false)时与 Rust validate() 一致,允许保存
//   host 为空 / port 为 0 的不完整草稿。
//
// 交互:General 摘要行 → 本页(SettingsDetailPage);返回由调用方
// 负责把 General 切回主表单。
import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { SettingsDetailPage } from "./SettingsDetailPage";
import { useScopedDraft } from "./AppNavigation";
import { confirmDraftLeave, type ScopedDraft } from "../lib/navigationDrafts";
import {
  getProxyConfig,
  emptyProxyEndpoint,
  isProxyConfigSnapshot,
  parseBypassInput,
  PROXY_PROTOCOLS,
  PROXY_SCOPES,
  proxyConfigLabel,
  saveProxyConfig,
  type AdvancedProxyCredentialUpdate,
  type AdvancedProxyPasswordPresence,
  type AppProxyConfig,
  type ProxyConfigSnapshot,
  type ProxyProtocol,
} from "../lib/proxy";

type LoadState = "loading" | "ready" | "error";

const emptyAdvancedPresence = (): AdvancedProxyPasswordPresence => ({
  http: null,
  https: null,
  socks5: null,
});
const emptyAdvancedPasswords = (): Record<ProxyProtocol, string> => ({
  http: "",
  https: "",
  socks5: "",
});
const emptyAdvancedPorts = (): Record<ProxyProtocol, string> => ({
  http: "8080",
  https: "8080",
  socks5: "8080",
});

export function SettingsProxy({ onBack }: { onBack?: () => void }) {
  const { t } = useTranslation("settings");

  const [loadState, setLoadState] = useState<LoadState>("loading");
  const [loadError, setLoadError] = useState<string | null>(null);
  const [config, setConfig] = useState<AppProxyConfig | null>(null);
  // 从后端加载的磁盘配置快照（是否已应用由 needsApply 区分）,只由 applyLoaded 更新。摘要必须读它而
  // 不是 `config` —— 后者是随输入实时变化的草稿,未保存的 host 不能被
  // 标成「当前」;保存失败后草稿同样不是当前生效状态。
  const [savedConfig, setSavedConfig] = useState<AppProxyConfig | null>(null);
  // port 用字符串承载草稿(允许暂时为空 / 非数字),保存前再校验。
  const [portText, setPortText] = useState("");
  const [bypassText, setBypassText] = useState("");
  const [password, setPassword] = useState("");
  const [clearPassword, setClearPassword] = useState(false);
  // 由后端快照给出「keychain 是否已有密码」；null = 读取失败，按未知
  // 处理（留空保存仍交给 Rust 判定），不能据此误拒用户。
  const [hasStoredPassword, setHasStoredPassword] = useState<
    boolean | null
  >(null);
  const [advancedPorts, setAdvancedPorts] = useState(emptyAdvancedPorts);
  const [advancedPasswords, setAdvancedPasswords] = useState(
    emptyAdvancedPasswords,
  );
  const [advancedClearPasswords, setAdvancedClearPasswords] = useState<
    ProxyProtocol[]
  >([]);
  const [advancedHasPassword, setAdvancedHasPassword] = useState(
    emptyAdvancedPresence,
  );
  // 运行时不可用原因;非空时仍展示可编辑草稿,保存即可修复。
  const [unavailable, setUnavailable] = useState<string | null>(null);
  // 被忽略的非法 legacy 直连例外条数(2026-11-04,#172 复审)。零内容:
  // 只带条数,设置页不回显任何原始条目 / 主机名。
  const [legacyBypassIgnored, setLegacyBypassIgnored] = useState(0);
  const [revision, setRevision] = useState<string | null>(null);
  const [needsApply, setNeedsApply] = useState(false);
  const [reloadSuggested, setReloadSuggested] = useState(false);
  const [saving, setSaving] = useState(false);
  const [formError, setFormError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const savingRef = useRef(false);
  const snapshotRef = useRef<ProxyConfigSnapshot | null>(null);

  const applyLoaded = useCallback((snapshot: ProxyConfigSnapshot) => {
    snapshotRef.current = snapshot;
    const loaded = snapshot.config;
    setConfig(loaded);
    setSavedConfig(loaded);
    setPortText(String(loaded.port));
    setBypassText(loaded.bypass.join(", "));
    setPassword("");
    setClearPassword(false);
    setHasStoredPassword(snapshot.has_password);
    setAdvancedPorts({
      http: String(loaded.http.port),
      https: String(loaded.https.port),
      socks5: String(loaded.socks5.port),
    });
    setAdvancedPasswords(emptyAdvancedPasswords());
    setAdvancedClearPasswords([]);
    setAdvancedHasPassword(snapshot.advanced_has_password);
    setUnavailable(snapshot.unavailable);
    setLegacyBypassIgnored(snapshot.legacy_bypass_ignored ?? 0);
    setRevision(snapshot.revision);
    setNeedsApply(snapshot.needs_apply);
    setReloadSuggested(false);
    setLoadState("ready");
  }, []);

  const load = useCallback(async () => {
    setLoadState("loading");
    setLoadError(null);
    setFormError(null);
    setNotice(null);
    try {
      const loaded = await getProxyConfig();
      // 异常环境(测试 shim / 早期启动)可能拿到非对象;按不可用处理,
      // 不把 undefined 摊到表单 state 里。
      if (!isProxyConfigSnapshot(loaded)) {
        throw new Error("proxy configuration unavailable");
      }
      applyLoaded(loaded);
    } catch (error) {
      setLoadError(String(error));
      setLoadState("error");
    }
  }, [applyLoaded]);

  useEffect(() => {
    void load();
  }, [load]);

  const clearFeedback = () => {
    setFormError(null);
    setNotice(null);
  };

  const update = (patch: Partial<AppProxyConfig>) => {
    if (!config) return;
    clearFeedback();
    setConfig({ ...config, ...patch });
  };

  const updateEndpoint = (
    protocol: ProxyProtocol,
    patch: Partial<AppProxyConfig[ProxyProtocol]>,
  ) => {
    if (!config) return;
    clearFeedback();
    setConfig({
      ...config,
      [protocol]: { ...config[protocol], ...patch },
    });
  };

  const togglePerProtocol = (enabled: boolean) => {
    if (!config) return;
    const next = { ...config, per_protocol: enabled };
    if (enabled && PROXY_PROTOCOLS.every((protocol) => !config[protocol].enabled)) {
      // 只复制当前端点的非秘密草稿；高级密码使用独立钥匙串槽位，需显式填写。
      next[config.protocol] = {
        ...emptyProxyEndpoint(),
        enabled: true,
        host: config.host,
        port: config.port,
        auth_enabled: config.auth_enabled,
        username: config.username,
      };
      setAdvancedPorts((ports) => ({
        ...ports,
        [config.protocol]: portText,
      }));
    }
    clearFeedback();
    setConfig(next);
  };

  const handleSave = async (): Promise<boolean> => {
    if (!config || savingRef.current) return false;
    setFormError(null);
    setNotice(null);

    let draft: AppProxyConfig = { ...config };
    let passwordArg: string | null = null;
    let legacyClearPassword = false;
    let advanced: AdvancedProxyCredentialUpdate | undefined;

    if (config.per_protocol) {
      for (const protocol of PROXY_PROTOCOLS) {
        const endpoint = config[protocol];
        const host = endpoint.host.trim();
        const username = endpoint.username.trim();
        const rawPort = advancedPorts[protocol].trim();
        const port = rawPort === "" ? 0 : Number(rawPort);
        const label = protocol.toUpperCase();
        const active = config.enabled && endpoint.enabled;
        const clear = advancedClearPasswords.includes(protocol);
        const nextPassword = advancedPasswords[protocol];

        if (!Number.isInteger(port) || port < 0 || port > 65535) {
          setFormError(t("proxy.validation.endpointPortRange", { protocol: label }));
          return false;
        }
        if (active && port < 1) {
          setFormError(t("proxy.validation.endpointPortInvalid", { protocol: label }));
          return false;
        }
        if (active && host === "") {
          setFormError(t("proxy.validation.endpointHostRequired", { protocol: label }));
          return false;
        }
        if (active && (host.includes("://") || /[/?#@]/.test(host))) {
          setFormError(t("proxy.validation.endpointHostInvalid", { protocol: label }));
          return false;
        }
        if (active && endpoint.auth_enabled && username === "") {
          setFormError(t("proxy.validation.endpointUsernameRequired", { protocol: label }));
          return false;
        }
        if (active && endpoint.auth_enabled && clear) {
          setFormError(t("proxy.validation.endpointClearWhenAuth", { protocol: label }));
          return false;
        }
        if (
          active &&
          endpoint.auth_enabled &&
          nextPassword === "" &&
          !clear &&
          advancedHasPassword[protocol] === false
        ) {
          setFormError(t("proxy.validation.endpointPasswordRequired", { protocol: label }));
          return false;
        }
        draft[protocol] = { ...endpoint, host, port, username };
      }
      // 至少启用一个端点，保证两类目标都有出口；选择阶段按
      // 专用端点 → SOCKS5 → 另一类端点回退，绝不直连。
      const anyEndpoint =
        config.http.enabled || config.https.enabled || config.socks5.enabled;
      if (config.enabled && !anyEndpoint) {
        setFormError(t("proxy.validation.protocolCoverage"));
        return false;
      }
      advanced = {
        passwords: {
          http: advancedPasswords.http === "" ? null : advancedPasswords.http,
          https: advancedPasswords.https === "" ? null : advancedPasswords.https,
          socks5: advancedPasswords.socks5 === "" ? null : advancedPasswords.socks5,
        },
        clearPasswords: advancedClearPasswords,
      };
    } else {
      const host = config.host.trim();
      const username = config.username.trim();
      const rawPort = portText.trim();
      const port = rawPort === "" ? 0 : Number(rawPort);

      if (!Number.isInteger(port) || port < 0 || port > 65535) {
        setFormError(t("proxy.validation.portRange"));
        return false;
      }
      if (config.enabled && port < 1) {
        setFormError(t("proxy.validation.portInvalid"));
        return false;
      }
      if (config.enabled && host === "") {
        setFormError(t("proxy.validation.hostRequired"));
        return false;
      }
      // 与 Rust AppProxyConfig::validate 同口径:host 不能夹带 URL / 路径 /
      // 查询 / 片段 / user info。
      if (config.enabled && (host.includes("://") || /[/?#@]/.test(host))) {
        setFormError(t("proxy.validation.hostInvalid"));
        return false;
      }
      if (config.enabled && config.auth_enabled && username === "") {
        setFormError(t("proxy.validation.usernameRequired"));
        return false;
      }
      if (config.enabled && config.auth_enabled && clearPassword) {
        setFormError(t("proxy.validation.clearWhenAuth"));
        return false;
      }
      if (
        config.enabled &&
        config.auth_enabled &&
        password === "" &&
        !clearPassword &&
        hasStoredPassword === false
      ) {
        setFormError(t("proxy.validation.passwordRequired"));
        return false;
      }
      draft = { ...draft, host, port, username };
      passwordArg = password === "" ? null : password;
      legacyClearPassword = clearPassword;
    }

    const parsedBypass = parseBypassInput(bypassText);
    if (!parsedBypass.ok) {
      setFormError(
        parsedBypass.error === "blank"
          ? t("proxy.validation.bypassBlank")
          : t("proxy.validation.bypassWildcard"),
      );
      return false;
    }
    draft.bypass = parsedBypass.entries;

    savingRef.current = true;
    setSaving(true);
    try {
      const saved = config.per_protocol
        ? await saveProxyConfig(
            draft,
            passwordArg,
            legacyClearPassword,
            revision,
            advanced,
          )
        : await saveProxyConfig(draft, passwordArg, legacyClearPassword, revision);
      if (!isProxyConfigSnapshot(saved)) {
        throw new Error("proxy configuration unavailable");
      }
      // Set 直接返回同一次保存的完整快照；不再二次 Get，也不推断密码存在性。
      applyLoaded(saved);
      setNotice(t(saved.needs_apply || saved.unavailable ? "proxy.savedNeedsApply" : "proxy.saved"));
      return true;
    } catch (error) {
      // Keep 的密码来源版本变更时保留草稿，让用户重载或显式重填密码。
      const code = error instanceof Error ? error.message : error;
      setFormError(code === "proxy_credential_revision_mismatch"
        ? t("proxy.revisionMismatch")
        : t("proxy.saveFailed", { error: String(error) }));
      setReloadSuggested(true);
      return false;
    } finally {
      savingRef.current = false;
      setSaving(false);
    }
  };

  const scope: ScopedDraft = {
    id: "application-proxy",
    label: t("proxy.title"),
    isDirty: () => !!config && !!savedConfig && (
      JSON.stringify(config) !== JSON.stringify(savedConfig) ||
      portText !== String(savedConfig.port) || bypassText !== savedConfig.bypass.join(", ") ||
      password !== "" || clearPassword ||
      PROXY_PROTOCOLS.some((protocol) => advancedPorts[protocol] !== String(savedConfig[protocol].port) ||
        advancedPasswords[protocol] !== "") || advancedClearPasswords.length > 0
    ),
    isSaving: () => savingRef.current,
    discard: () => { if (snapshotRef.current) applyLoaded(snapshotRef.current); },
    save: handleSave,
  };
  useScopedDraft(scope);
  const reload = async () => { if (await confirmDraftLeave(scope)) await load(); };

  let summary: string | null = null;
  if (savedConfig) {
    const endpoint = savedConfig.enabled
      ? proxyConfigLabel(savedConfig)
      : t("proxy.disabled");
    summary = reloadSuggested
      ? t("proxy.summaryReloadRequired", { endpoint })
      : unavailable
        ? t("proxy.unavailable")
        : needsApply
          ? t("proxy.summaryNeedsApply", { endpoint })
          : savedConfig.enabled
            ? savedConfig.per_protocol
              ? t("proxy.summaryPerProtocol", { endpoint })
              : t("proxy.summary", {
                  endpoint,
                  auth: savedConfig.auth_enabled ? t("proxy.authOn") : t("proxy.authOff"),
                })
            : t("proxy.summaryDisabled");
  }

  return (
    <SettingsDetailPage
      title={t("proxy.title")}
      onBack={onBack ? () => { void confirmDraftLeave(scope).then((ok) => { if (ok) onBack(); }); } : undefined}
      actions={
        loadState === "ready" ? (
          <button
            className="primary-btn"
            data-testid="settings-proxy-save"
            onClick={() => void handleSave()}
            disabled={saving}
          >
            {saving ? t("proxy.saving") : t("proxy.save")}
          </button>
        ) : undefined
      }
    >
      {/* 固定说明:不可关闭、不可编辑。代理只覆盖应用内 Rust 出站请求,
          Terminal / Shell 的用户环境完全不参与。 */}
      <p className="settings-proxy-note" data-testid="settings-proxy-shell-isolation">
        {t("proxy.shellIsolation")}
      </p>

      {loadState === "ready" && unavailable && (
        <p
          className="settings-proxy-error"
          data-testid="settings-proxy-unavailable"
        >
          {t("proxy.runtimeUnavailable", { error: unavailable })}
        </p>
      )}

      {loadState === "ready" && legacyBypassIgnored > 0 && (
        <p
          className="hint"
          data-testid="settings-proxy-legacy-bypass-ignored"
        >
          {t("proxy.legacyBypassIgnored", { count: legacyBypassIgnored })}
        </p>
      )}

      {loadState === "ready" && needsApply && (
        <p className="hint" data-testid="settings-proxy-needs-apply">
          {t("proxy.needsApplyHint")}
        </p>
      )}

      {loadState === "loading" && (
        <p className="hint" data-testid="settings-proxy-loading">
          {t("proxy.loading")}
        </p>
      )}

      {loadState === "error" && (
        <div data-testid="settings-proxy-load-error-wrap">
          <p className="settings-proxy-error" data-testid="settings-proxy-load-error">
            {t("proxy.loadFailed", { error: loadError ?? "" })}
          </p>
          <button
            className="ghost-btn"
            data-testid="settings-proxy-retry"
            onClick={() => void load()}
          >
            {t("proxy.retry")}
          </button>
        </div>
      )}

      {loadState === "ready" && config && (
        <fieldset disabled={saving} className="settings-editor-fieldset">
          <p className="hint" data-testid="settings-proxy-summary">
            {summary}
          </p>

          {savedConfig?.enabled && savedConfig.direct_scopes.length > 0 && (
            <p className="hint" data-testid="settings-proxy-scope-summary">
              {t("proxy.scopeSummary", {
                count: savedConfig.direct_scopes.length,
              })}
            </p>
          )}

          <div className="form-row">
            <label className="form-row-checkbox">
              <input
                type="checkbox"
                checked={config.enabled}
                onChange={(e) => update({ enabled: e.target.checked })}
                data-testid="settings-proxy-enabled"
              />
              {t("proxy.enabledLabel")}
            </label>
          </div>

          <div className="form-row">
            <label className="form-row-checkbox">
              <input
                type="checkbox"
                checked={config.per_protocol}
                onChange={(e) => togglePerProtocol(e.target.checked)}
                data-testid="settings-proxy-per-protocol"
              />
              {t("proxy.perProtocol")}
            </label>
            <p className="hint hint--sub">{t("proxy.perProtocolHint")}</p>
          </div>

          <div className="form-row" data-testid="settings-proxy-scopes">
            <label>{t("proxy.scopesTitle")}</label>
            <p className="hint hint--sub">{t("proxy.scopesHint")}</p>
            <div className="settings-proxy-scope-grid">
              {PROXY_SCOPES.map((scope) => (
                <label className="form-row-checkbox" key={scope}>
                  <input
                    type="checkbox"
                    checked={!config.direct_scopes.includes(scope)}
                    onChange={(e) => {
                      const remaining = config.direct_scopes.filter(
                        (item) => item !== scope,
                      );
                      update({
                        direct_scopes: e.target.checked
                          ? remaining
                          : [...remaining, scope],
                      });
                    }}
                    data-testid={`settings-proxy-scope-${scope}`}
                  />
                  {t(`proxy.scopes.${scope}`)}
                </label>
              ))}
            </div>
          </div>

          {!config.per_protocol ? (
            <>
          <div className="form-row">
            <label htmlFor="settings-proxy-protocol">
              {t("proxy.protocol")}
            </label>
            <select
              id="settings-proxy-protocol"
              value={config.protocol}
              onChange={(e) =>
                update({ protocol: e.target.value as ProxyProtocol })
              }
              data-testid="settings-proxy-protocol"
            >
              {PROXY_PROTOCOLS.map((protocol) => (
                <option key={protocol} value={protocol}>
                  {protocol.toUpperCase()}
                </option>
              ))}
            </select>
          </div>

          <div className="settings-proxy-row-fields">
            <div className="form-row">
              <label htmlFor="settings-proxy-host">{t("proxy.host")}</label>
              <input
                id="settings-proxy-host"
                type="text"
                value={config.host}
                onChange={(e) => update({ host: e.target.value })}
                placeholder={t("proxy.hostPlaceholder")}
                data-testid="settings-proxy-host"
              />
            </div>
            <div className="form-row">
              <label htmlFor="settings-proxy-port">{t("proxy.port")}</label>
              <input
                id="settings-proxy-port"
                type="number"
                min={0}
                max={65535}
                value={portText}
                onChange={(e) => {
                  clearFeedback();
                  setPortText(e.target.value);
                }}
                data-testid="settings-proxy-port"
              />
            </div>
          </div>

          <div className="form-row">
            <label className="form-row-checkbox">
              <input
                type="checkbox"
                checked={config.auth_enabled}
                onChange={(e) => {
                  clearFeedback();
                  setConfig({ ...config, auth_enabled: e.target.checked });
                  if (!e.target.checked) {
                    setPassword("");
                    setClearPassword(false);
                  }
                }}
                data-testid="settings-proxy-auth-enabled"
              />
              {t("proxy.authEnabled")}
            </label>
          </div>

          {config.auth_enabled && (
            <>
              <div className="form-row">
                <label htmlFor="settings-proxy-username">
                  {t("proxy.username")}
                </label>
                <input
                  id="settings-proxy-username"
                  type="text"
                  value={config.username}
                  onChange={(e) => update({ username: e.target.value })}
                  autoComplete="username"
                  data-testid="settings-proxy-username"
                />
              </div>
              <div className="form-row">
                <label htmlFor="settings-proxy-password">
                  {t("proxy.password")}
                </label>
                <input
                  id="settings-proxy-password"
                  type="password"
                  autoComplete="new-password"
                  value={password}
                  onChange={(e) => {
                    clearFeedback();
                    setPassword(e.target.value);
                    if (e.target.value !== "") setClearPassword(false);
                  }}
                  placeholder={
                    hasStoredPassword === true
                      ? t("proxy.passwordKeepPlaceholder")
                      : hasStoredPassword === false
                        ? t("proxy.passwordPlaceholder")
                        : t("proxy.passwordUnknownPlaceholder")
                  }
                  data-testid="settings-proxy-password"
                />
              </div>
            </>
          )}

          {/* 清除入口与认证开关解耦:即使认证已关闭,keychain 里也可能
              留有旧密码,用户需要能显式删除。 */}
          <div className="form-row">
            <button
              type="button"
              className="ghost-btn"
              data-testid="settings-proxy-clear-password"
              disabled={clearPassword || hasStoredPassword === false}
              onClick={() => {
                clearFeedback();
                setPassword("");
                setClearPassword(true);
                setNotice(t("proxy.passwordClearPending"));
              }}
            >
              {t("proxy.clearPassword")}
            </button>
            {clearPassword && (
              <button
                type="button"
                className="ghost-btn"
                data-testid="settings-proxy-cancel-clear-password"
                onClick={() => {
                  clearFeedback();
                  setClearPassword(false);
                }}
              >
                {t("proxy.cancelClearPassword")}
              </button>
            )}
            <p className="hint hint--sub">{t("proxy.passwordHint")}</p>
          </div>
            </>
          ) : (
            <div className="settings-proxy-advanced" data-testid="settings-proxy-advanced">
              <p className="hint hint--sub">{t("proxy.endpointRoutingHint")}</p>
              {PROXY_PROTOCOLS.map((protocol) => {
                const endpoint = config[protocol];
                const label = protocol.toUpperCase();
                const clear = advancedClearPasswords.includes(protocol);
                const stored = advancedHasPassword[protocol];
                return (
                  <section
                    className="settings-proxy-endpoint"
                    key={protocol}
                    data-testid={`settings-proxy-endpoint-${protocol}`}
                  >
                    <div className="settings-proxy-endpoint-title">
                      <strong>{label}</strong>
                      <span className="hint hint--sub">
                        {t(`proxy.endpointHints.${protocol}`)}
                      </span>
                    </div>
                    <div className="form-row">
                      <label className="form-row-checkbox">
                        <input
                          type="checkbox"
                          checked={endpoint.enabled}
                          onChange={(e) =>
                            updateEndpoint(protocol, { enabled: e.target.checked })
                          }
                          data-testid={`settings-proxy-${protocol}-enabled`}
                        />
                        {t("proxy.endpointEnabled")}
                      </label>
                    </div>
                    <div className="settings-proxy-row-fields">
                      <div className="form-row">
                        <label htmlFor={`settings-proxy-${protocol}-host`}>
                          {t("proxy.host")}
                        </label>
                        <input
                          id={`settings-proxy-${protocol}-host`}
                          type="text"
                          value={endpoint.host}
                          onChange={(e) =>
                            updateEndpoint(protocol, { host: e.target.value })
                          }
                          placeholder={t("proxy.hostPlaceholder")}
                          data-testid={`settings-proxy-${protocol}-host`}
                        />
                      </div>
                      <div className="form-row">
                        <label htmlFor={`settings-proxy-${protocol}-port`}>
                          {t("proxy.port")}
                        </label>
                        <input
                          id={`settings-proxy-${protocol}-port`}
                          type="number"
                          min={0}
                          max={65535}
                          value={advancedPorts[protocol]}
                          onChange={(e) => {
                            clearFeedback();
                            setAdvancedPorts((ports) => ({
                              ...ports,
                              [protocol]: e.target.value,
                            }));
                          }}
                          data-testid={`settings-proxy-${protocol}-port`}
                        />
                      </div>
                    </div>
                    <div className="form-row">
                      <label className="form-row-checkbox">
                        <input
                          type="checkbox"
                          checked={endpoint.auth_enabled}
                          onChange={(e) => {
                            updateEndpoint(protocol, {
                              auth_enabled: e.target.checked,
                            });
                            if (!e.target.checked) {
                              setAdvancedPasswords((passwords) => ({
                                ...passwords,
                                [protocol]: "",
                              }));
                              setAdvancedClearPasswords((slots) =>
                                slots.filter((slot) => slot !== protocol),
                              );
                            }
                          }}
                          data-testid={`settings-proxy-${protocol}-auth-enabled`}
                        />
                        {t("proxy.authEnabled")}
                      </label>
                    </div>
                    {endpoint.auth_enabled && (
                      <div className="settings-proxy-row-fields">
                        <div className="form-row">
                          <label htmlFor={`settings-proxy-${protocol}-username`}>
                            {t("proxy.username")}
                          </label>
                          <input
                            id={`settings-proxy-${protocol}-username`}
                            type="text"
                            value={endpoint.username}
                            onChange={(e) =>
                              updateEndpoint(protocol, { username: e.target.value })
                            }
                            autoComplete="username"
                            data-testid={`settings-proxy-${protocol}-username`}
                          />
                        </div>
                        <div className="form-row">
                          <label htmlFor={`settings-proxy-${protocol}-password`}>
                            {t("proxy.password")}
                          </label>
                          <input
                            id={`settings-proxy-${protocol}-password`}
                            type="password"
                            autoComplete="new-password"
                            value={advancedPasswords[protocol]}
                            onChange={(e) => {
                              clearFeedback();
                              setAdvancedPasswords((passwords) => ({
                                ...passwords,
                                [protocol]: e.target.value,
                              }));
                              if (e.target.value !== "") {
                                setAdvancedClearPasswords((slots) =>
                                  slots.filter((slot) => slot !== protocol),
                                );
                              }
                            }}
                            placeholder={
                              stored === true
                                ? t("proxy.passwordKeepPlaceholder")
                                : stored === false
                                  ? t("proxy.passwordPlaceholder")
                                  : t("proxy.passwordUnknownPlaceholder")
                            }
                            data-testid={`settings-proxy-${protocol}-password`}
                          />
                        </div>
                      </div>
                    )}
                    {(endpoint.auth_enabled || stored === true || clear) && (
                      <div className="form-row settings-proxy-endpoint-actions">
                        <button
                          type="button"
                          className="ghost-btn"
                          data-testid={`settings-proxy-${protocol}-clear-password`}
                          disabled={clear || stored === false}
                          onClick={() => {
                            clearFeedback();
                            setAdvancedPasswords((passwords) => ({
                              ...passwords,
                              [protocol]: "",
                            }));
                            setAdvancedClearPasswords((slots) => [
                              ...slots.filter((slot) => slot !== protocol),
                              protocol,
                            ]);
                            setNotice(t("proxy.passwordClearPending"));
                          }}
                        >
                          {t("proxy.clearPassword")}
                        </button>
                        {clear && (
                          <button
                            type="button"
                            className="ghost-btn"
                            data-testid={`settings-proxy-${protocol}-cancel-clear-password`}
                            onClick={() => {
                              clearFeedback();
                              setAdvancedClearPasswords((slots) =>
                                slots.filter((slot) => slot !== protocol),
                              );
                            }}
                          >
                            {t("proxy.cancelClearPassword")}
                          </button>
                        )}
                      </div>
                    )}
                  </section>
                );
              })}
              <p className="hint hint--sub">{t("proxy.passwordHint")}</p>
            </div>
          )}

          <div className="form-row">
            <label htmlFor="settings-proxy-bypass">{t("proxy.bypass")}</label>
            <input
              id="settings-proxy-bypass"
              type="text"
              value={bypassText}
              onChange={(e) => {
                clearFeedback();
                setBypassText(e.target.value);
              }}
              placeholder={t("proxy.bypassPlaceholder")}
              data-testid="settings-proxy-bypass"
            />
            <p className="hint hint--sub">{t("proxy.bypassHint")}</p>
          </div>

          <p className="hint" data-testid="settings-proxy-loopback">
            {t("proxy.loopback")}
          </p>

          {formError && (
            <p className="settings-proxy-error" data-testid="settings-proxy-error">
              {formError}
            </p>
          )}
          {reloadSuggested && (
            <button className="ghost-btn" data-testid="settings-proxy-reload"
              disabled={saving} onClick={() => void reload()}>
              {t("proxy.reload")}
            </button>
          )}
          {notice && (
            <p className="hint" data-testid="settings-proxy-notice">
              {notice}
            </p>
          )}
        </fieldset>
      )}
    </SettingsDetailPage>
  );
}
