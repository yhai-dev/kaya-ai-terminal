// IM channel Settings 面板(2026-08-21 Task 8,spec:
// docs/superpowers/specs/2026-08-21-im-channels-design.md)。
//
// 渠道配置五件套(channelEnabled / channelKind / channelAppId /
// channelBotId / channelAllowlist)直接读写 store(即时生效,无保存按钮
// —— 与 locale 切换同一模式);App Secret / 企微 Secret **不经 store**:
// 失焦即 secretSet 写 OS keychain(src/lib/secrets.ts),不从 keychain
// 回读明文,「已保存」状态用本地 dirty 标记表达。
//
// 启停走 Rust 命令(channel_start / channel_stop / channel_status,契约见
// src-tauri/src/channel_tauri.rs Task 7)。start args 的装配统一收口在
// src/lib/channelClient.ts::startChannelFromStore(2026-08-22 Task 5,
// 与 boot 自动拉起共用;LLM 字段映射照抄 src/lib/llm.ts::runAgent 先例:
// provider 是内置 yunhou 时 api_key 传空串,Rust 走 JWT refresher,不把
// 残留 BYOK key 发上 wire),本组件的 onStart 只做薄壳调用 + toast。
//
// 2026-10-13 下钻重构(阶段 2 Task 2):渠道从「radio 单选 + 条件渲染」改为
// 真条目导航 —— 列表页三行(SettingsItemRow)+ 按渠道详情页
// (ChannelDetail)。wecom 维持单向门:disabled 只挡新选择(新用户行置灰、
// 不可进详情);存量用户(channelKind 持久化停在 wecom)行可点、详情可进、
// 可手动启停。provision 恢复 effect 与
// 5s 状态轮询留在顶层(列表/详情共享);secret 本地 state 在 ChannelDetail
// 内,外层 key={kind} 切渠道即 remount,dirty 标记自然重置。
//
// ⚠️ 本组件不 console.log 任何输入值(secret / appId / allowlist)。

import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import QRCode from "qrcode";
import { useStore } from "../lib/store";
import { useAuth } from "../lib/auth";
import {
  SECRET_KEY_CHANNEL_FEISHU_APP_SECRET,
  SECRET_KEY_CHANNEL_SLACK_APP_TOKEN,
  SECRET_KEY_CHANNEL_SLACK_BOT_TOKEN,
  SECRET_KEY_CHANNEL_WECOM_SECRET,
  secretSet,
} from "../lib/secrets";
import {
  channelProvisionFeishuStart,
  channelProvisionFeishuStatus,
  channelSetMirror,
  channelStartErrorText,
  channelStop,
  startChannelFromStore,
} from "../lib/channelClient";
import { refreshChannelStatusOnce } from "../lib/channelStatus";
import { showToast } from "../lib/toast";
import { SettingsItemRow } from "./SettingsItemRow";
import { SettingsDetailPage } from "./SettingsDetailPage";
import { useScopedDraft } from "./AppNavigation";
import { confirmDraftLeave, type ScopedDraft } from "../lib/navigationDrafts";

/** 扫码状态轮询间隔(ms)。 */
const PROVISION_POLL_INTERVAL_MS = 2000;

/**
 * 解析 allowlist 文本框内容:每行一个 ID,去首尾空白、滤掉空行。
 * onAllowlistChange(击键写 store)与 store→textarea 回声 effect
 * (比对 store 值与本地文本)共用同一份解析,避免「改一处漏另一处」
 * 的静默回归(2026-08-23 review)。
 */
function parseAllowlist(text: string): string[] {
  return text
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
}

/**
 * 飞书扫码弹窗(Task 11):渲染 verification_url 二维码 + 2s 轮询
 * status。done → 自动回填 App ID / allowlist 并关窗;error → 显示错误
 * 文案;关闭时清理轮询 interval(effect cleanup)。
 */
function FeishuProvisionModal({
  url,
  onClose,
}: {
  url: string;
  onClose: () => void;
}) {
  const { t } = useTranslation("settings");
  const setChannelAppId = useStore((s) => s.setChannelAppId);
  const setChannelAllowlist = useStore((s) => s.setChannelAllowlist);
  // 二维码 data URL(qrcode.toDataURL 异步生成)
  const [qrDataUrl, setQrDataUrl] = useState<string | null>(null);
  // done/error 后停止轮询但仍展示结果,用户手动关闭
  const [finished, setFinished] = useState<"done" | "error" | null>(null);
  const [errorText, setErrorText] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    QRCode.toDataURL(url)
      .then((dataUrl) => {
        if (!cancelled) setQrDataUrl(dataUrl);
      })
      .catch(() => {
        // 二维码生成失败不致命:提示改用链接(测试/异常环境兜底)
        if (!cancelled) setErrorText(t("channel.provisionQrFailed"));
      });
    return () => {
      cancelled = true;
    };
  }, [url, t]);

  useEffect(() => {
    let cancelled = false;
    // 挂载即先轮询一次(否则 setInterval 首次触发要等满间隔),之后按
    // 固定间隔继续;卸载/关窗时清理(cancelled + clearInterval)。
    const poll = async () => {
      try {
        const s = await channelProvisionFeishuStatus();
        if (cancelled) return;
        if (s.state === "done") {
          setFinished("done");
          // 自动回填:App ID + allowlist 锁定创建者本人(spec Task 11;
          // dmPolicy allowlist 语义 —— 名单外消息在 Rust 侧直接丢弃)
          if (s.app_id) setChannelAppId(s.app_id);
          if (s.open_id) setChannelAllowlist([s.open_id]);
          showToast("info", t("channel.provisionDone"));
          onClose();
        } else if (s.state === "error") {
          setFinished("error");
          setErrorText(s.error || t("channel.provisionFailed", { error: "" }));
        }
      } catch {
        // 单次查询失败静默,下个周期重试
      }
    };
    void poll();
    const timer = setInterval(poll, PROVISION_POLL_INTERVAL_MS);
    return () => {
      cancelled = true;
      clearInterval(timer);
    };
  }, [setChannelAppId, setChannelAllowlist, t, onClose]);

  return (
    <div className="settings-channel-modal-overlay" data-testid="settings-channel-provision-modal">
      <div className="settings-channel-modal">
        <h4>{t("channel.provisionTitle")}</h4>
        <p className="hint">{t("channel.provisionHint")}</p>
        {qrDataUrl ? (
          <img
            src={qrDataUrl}
            alt={t("channel.provisionQrAlt")}
            data-testid="settings-channel-provision-qrcode"
          />
        ) : (
          !errorText && <p className="hint">{t("channel.provisionPending")}</p>
        )}
        {finished === null && errorText === null && (
          <p className="hint" data-testid="settings-channel-provision-waiting">
            {t("channel.provisionWaiting")}
          </p>
        )}
        {errorText && (
          <p className="hint" data-testid="settings-channel-provision-error">
            {errorText}
          </p>
        )}
        <p className="hint">{t("channel.provisionPermissionHint")}</p>
        <div className="account-actions">
          <button
            className="ghost-btn"
            onClick={onClose}
            data-testid="settings-channel-provision-close"
          >
            {t("channel.provisionClose")}
          </button>
        </div>
      </div>
    </div>
  );
}

/** 渠道状态区(2026-09-06,任务 8):last_inbound_at(unix 秒)→ 相对时间
 *  文案。null = 渠道进程内尚无准入入站(或 wecom 无此观测)→ 「从未」。 */
function lastInboundText(
  t: (key: string, opts?: Record<string, unknown>) => string,
  ts: number | null,
): string {
  if (!ts) return t("channel.lastInboundNever");
  const minutes = Math.floor((Date.now() - ts * 1000) / 60_000);
  if (minutes < 1) return t("channel.lastInboundJustNow");
  if (minutes < 60) return t("channel.lastInboundMinutesAgo", { count: minutes });
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return t("channel.lastInboundHoursAgo", { count: hours });
  return t("channel.lastInboundDaysAgo", { count: Math.floor(hours / 24) });
}

/** 单渠道详情页(2026-10-13 下钻重构):原 radio 条件渲染的表单 JSX 整体
 *  迁入,渲染分支读 prop kind 而非 store.channelKind。wecom 分支不是死
 *  代码:单向门语义下,channelKind === "wecom" 的存量用户可进详情页
 *  手动启停(disabled 只挡新选择)。
 *  外层必须包 <ChannelDetail key={kind}>:切渠道即 remount,secret 输入
 *  与「已保存」dirty 标记自然重置。 */
function ChannelDetail({
  kind,
  onBack,
}: {
  kind: "feishu" | "slack" | "wecom";
  onBack: () => void;
}) {
  const { t } = useTranslation("settings");
  const channelEnabled = useStore((s) => s.channelEnabled);
  const setChannelEnabled = useStore((s) => s.setChannelEnabled);
  const channelKind = useStore((s) => s.channelKind);
  const setChannelKind = useStore((s) => s.setChannelKind);
  const channelAppId = useStore((s) => s.channelAppId);
  const setChannelAppId = useStore((s) => s.setChannelAppId);
  const channelBotId = useStore((s) => s.channelBotId);
  const setChannelBotId = useStore((s) => s.setChannelBotId);
  const channelAllowlist = useStore((s) => s.channelAllowlist);
  const setChannelAllowlist = useStore((s) => s.setChannelAllowlist);
  // v38(2026-08-22 镜像对齐 P1):桌面 → IM 镜像开关(opt-in)
  const channelMirrorEnabled = useStore((s) => s.channelMirrorEnabled);
  const setChannelMirrorEnabled = useStore((s) => s.setChannelMirrorEnabled);
  // 镜像文案按详情页平台联动(2026-09-20;2026-10-13 起按 prop kind 计算,
  // 不再读 store.channelKind):飞书 / 企微 / Slack 各自显示平台名,不再
  // 硬编码「飞书」(镜像能力本身渠道无关,见 channel_tauri.rs
  // build_mirror_sink)。
  const channelPlatformName = t(
    kind === "feishu"
      ? "channel.platformFeishu"
      : kind === "slack"
        ? "channel.platformSlack"
        : "channel.platformWecom",
  );

  // secret 输入:只进内存,失焦写 keychain 后立即清空(同
  // SettingsAccount advanced token 的截屏卫生思路)
  const [secretInput, setSecretInput] = useState("");
  // 「已保存」dirty 标记:成功 secretSet 过一次就置 true;切渠道由外层
  // key={kind} remount 自然重置(两个平台是两个独立 keychain 条目,标记
  // 不能跨平台复用)
  const [secretSaved, setSecretSaved] = useState(false);
  const [savingSecret, setSavingSecret] = useState(false);
  const savingSecretRef = useRef(false);
  const [secretError, setSecretError] = useState(false);

  // 2026-09-20 Slack 渠道(Task 6):两把钥匙(bot token xoxb- / app-level
  // token xapp-),各自独立的内存输入 + 失焦保存 + 「已保存」标记 ——
  // 复用 feishu/wecom 的失焦即存模式,只是 slack 有两个 keychain 条目。
  const [slackBotTokenInput, setSlackBotTokenInput] = useState("");
  const [slackAppTokenInput, setSlackAppTokenInput] = useState("");
  const [slackBotTokenSaved, setSlackBotTokenSaved] = useState(false);
  const [slackAppTokenSaved, setSlackAppTokenSaved] = useState(false);

  // allowlist textarea:本地文本态,每次变更即解析回 store 数组
  // (每行一个 id,trim 后滤掉空白行)
  const [allowlistText, setAllowlistText] = useState(() =>
    channelAllowlist.join("\n"),
  );
  // store 侧的外部写入(飞书扫码即连 Task 11 的自动回填)要同步回
  // textarea 文本态,否则用户看到的是空框、一编辑就会把回填覆盖掉。
  // 但不能无条件 join 回写:onAllowlistChange 每次击键都会把解析结果
  // 写回 store,回声 effect 再用 join("\n") 覆盖文本态,用户刚按下的
  // 换行(尾部空行在解析时被滤掉)会立即被吃掉,「每行一个 ID」键盘
  // 输入不可用(review 2026-08-23)。因此仅当 store 值与本地文本的
  // 解析结果不一致(= 变更来自外部)时才回写;一致说明变更源头就是
  // 本组件,保留用户原文(含尚未产生新 id 的尾部换行)。
  useEffect(() => {
    setAllowlistText((prev) => {
      const parsed = parseAllowlist(prev);
      const same =
        parsed.length === channelAllowlist.length &&
        parsed.every((id, i) => id === channelAllowlist[i]);
      return same ? prev : channelAllowlist.join("\n");
    });
  }, [channelAllowlist]);

  // 启停 busy 标记("start" | "stop" | null)+ 状态行
  const [busy, setBusy] = useState<"start" | "stop" | null>(null);
  // 2026-09-01:状态行改读 store.channelStatus 全局缓存(App boot 的
  // 15s 轮询 + focus 补拉写入;顶栏镜像 icon 共用同一数据源),
  // 本面板的 5s 轮询(顶层 SettingsChannel)只负责刷新缓存。
  const status = useStore((s) => s.channelStatus);

  // 飞书扫码即连(Task 11):非 null = 弹窗展示中的二维码 URL
  // (2026-10-13 迁入详情页;「回面板可见」的 pending 提示行留在顶层列表)
  const [provisionUrl, setProvisionUrl] = useState<string | null>(null);

  // 2026-09-01:刷新走全局缓存写入(channelStatus.ts),状态本体在
  // store;失败保留旧缓存(refreshChannelStatusOnce 内部已吞错)。
  const refreshStatus = useCallback(async () => {
    await refreshChannelStatusOnce();
  }, []);

  const onStartProvision = useCallback(async () => {
    try {
      const r = await channelProvisionFeishuStart();
      setProvisionUrl(r.verification_url);
    } catch (e) {
      showToast("error", t("channel.provisionFailed", { error: String(e) }));
    }
  }, [t]);

  // 失焦与离开确认共用同步单飞锁；每把钥匙只有写成功才摘除本地草稿。
  const saveCredentials = async (only?: "bot" | "app"): Promise<boolean> => {
    if (savingSecretRef.current) return false;
    const fields = kind === "slack" ? [
      { which: "bot", key: SECRET_KEY_CHANNEL_SLACK_BOT_TOKEN, value: slackBotTokenInput,
        clear: () => { setSlackBotTokenInput(""); setSlackBotTokenSaved(true); } },
      { which: "app", key: SECRET_KEY_CHANNEL_SLACK_APP_TOKEN, value: slackAppTokenInput,
        clear: () => { setSlackAppTokenInput(""); setSlackAppTokenSaved(true); } },
    ] : [{
      which: "secret", key: kind === "feishu" ? SECRET_KEY_CHANNEL_FEISHU_APP_SECRET : SECRET_KEY_CHANNEL_WECOM_SECRET,
      value: secretInput, clear: () => { setSecretInput(""); setSecretSaved(true); },
    }];
    savingSecretRef.current = true;
    setSavingSecret(true);
    setSecretError(false);
    try {
      for (const field of fields) {
        if ((only && field.which !== only) || !field.value.trim()) continue;
        await secretSet(field.key, field.value);
        field.clear();
        showToast("info", t("channel.secretSaved"));
      }
      return true;
    } catch (e) {
      setSecretError(true);
      showToast("error", t("channel.secretSaveFailed", { error: String(e) }));
      return false;
    } finally {
      savingSecretRef.current = false;
      setSavingSecret(false);
    }
  };
  const credentialScope: ScopedDraft = {
    id: `channel-credentials:${kind}`,
    label: channelPlatformName,
    isDirty: () => !!(secretInput.trim() || slackBotTokenInput.trim() || slackAppTokenInput.trim()),
    isSaving: () => savingSecretRef.current,
    discard: () => {
      setSecretInput("");
      setSlackBotTokenInput("");
      setSlackAppTokenInput("");
      setSecretError(false);
    },
    save: () => saveCredentials(),
  };
  useScopedDraft(credentialScope);
  const goBack = async () => {
    if (await confirmDraftLeave(credentialScope)) onBack();
  };

  const onAllowlistChange = useCallback(
    (text: string) => {
      setAllowlistText(text);
      setChannelAllowlist(parseAllowlist(text));
    },
    [setChannelAllowlist],
  );

  const onStart = useCallback(async () => {
    try {
      setBusy("start");
      // 2026-10-13 下钻化钉死:先钉住 channelKind 再装配 —— 渠道 Kind 停在
      // 别的平台时,在飞书详情页点启动不能拉起 slack(zustand set 同步,
      // 顺序安全)。onStop 不需要(stop 不看 kind)。
      setChannelKind(kind);
      // 装配逻辑收口到 channelClient.startChannelFromStore(2026-08-22):
      // 与 boot 自动拉起共用同一份 args 组装,避免双处漂移。
      // final-review fix:配置不齐(identity 空 / allowlist 空)时装配
      // 返回 false 且不发起 invoke —— 必须报错误提示而非假「启动成功」。
      const ok = await startChannelFromStore();
      if (!ok) {
        showToast("error", t("channel.startNotConfigured"));
        return;
      }
      // 2026-08-24:手动启动成功 = durable 启用 —— 同步置 boot 自动拉起
      // 门控(App.tsx 的 channelEnabled),否则用户没勾复选框时 app 重启
      // 后渠道静默不拉起(当夜事故复盘)。对称地,2026-09-06 起手动停止
      // 成功会清掉该 flag(见 onStop):「停止 = 关闭,重启不再自动拉起」。
      setChannelEnabled(true);
      showToast("info", t("channel.startSuccess"));
    } catch (e) {
      // 2026-09-06:文案收口到 channelStartErrorText —— entitlement 门禁类
      // (未登录/未订阅)不抛原文上屏,与 boot 自动拉起、顶栏镜像 icon
      // 两路同一文案。
      showToast("error", channelStartErrorText(e));
    } finally {
      setBusy(null);
      void refreshStatus();
    }
  }, [kind, t, refreshStatus, setChannelKind, setChannelEnabled]);

  // v38(2026-08-22 镜像对齐 P1):镜像开关切换 —— 写 store(持久化)外,
  // 无条件即时调 channel_set_mirror(Rust 未运行也 Ok,仅写共享标志;
  // 与顶栏「同步到飞书」按钮同一语义,2026-08-24 对齐)。曾按
  // statusRunning 门控,运行中渠道会因此与 store 偏好漂移(实际在跑
  // 却跳过下发);2026-09-01 起状态已有轮询(本面板 5s + 全局 15s
  // 缓存,见上方 status 注释),但门控依然不做 —— 轮询窗口内状态仍
  // 可能陈旧,无条件下发在任何状态下都不会出错。
  // 2026-09-06 失败回滚:store 先写后同步,invoke 失败会让开关与 Rust
  // 共享标志漂移并持续到下次 channel_start —— 失败时在「用户未再次
  // 扳动」前提下回退 store(与顶栏开关一致)。
  const onMirrorChange = useCallback(
    async (v: boolean) => {
      setChannelMirrorEnabled(v);
      try {
        await channelSetMirror(v);
      } catch (e) {
        if (useStore.getState().channelMirrorEnabled === v) {
          setChannelMirrorEnabled(!v);
        }
        showToast("error", t("channel.mirrorSetFailed", { error: String(e) }));
      }
    },
    [setChannelMirrorEnabled, t],
  );

  const onStop = useCallback(async () => {
    try {
      setBusy("stop");
      await channelStop();
      // 2026-09-06:手动停止 = 关闭 —— 同时清 boot 自动拉起门控
      // (channelEnabled),否则用户停止后重启 app 又被 boot 静默拉起,
      // 「停止」看起来没生效。与 2026-08-24「手动启动成功置 true」对称
      // (见 onStart);仅 invoke 成功才翻态 —— 停止失败时渠道可能仍在跑,
      // 保留「希望在线」语义。
      setChannelEnabled(false);
    } catch (e) {
      showToast("error", t("channel.stopFailed", { error: String(e) }));
    } finally {
      setBusy(null);
      void refreshStatus();
    }
  }, [t, refreshStatus, setChannelEnabled]);

  // 2026-08-25 门禁(2026-11-09 由付费门收敛为登录门):未登录禁用启动按钮
  // 并给登录提示(Rust channel_start 仍有登录硬门兜底,这里是 UI 前置提示)。
  // selector 返回布尔原始值 —— 订阅 snapshot 存在性,登录/登出翻转即重渲染。
  // 2026-09-20 Slack:无身份 ID(凭据全在 keychain),启动门槛只剩
  // allowlist 非空 + 已登录;feishu/wecom 仍需身份 ID 非空。
  // 2026-10-13 下钻化:identity 按 prop kind 取(不再读 store.channelKind)。
  const loggedOut = useAuth((s) => s.snapshot === null);
  const identityValue =
    kind === "feishu" ? channelAppId : kind === "wecom" ? channelBotId : "";
  const startDisabled =
    busy !== null ||
    (kind !== "slack" && !identityValue.trim()) ||
    channelAllowlist.length === 0 ||
    loggedOut; // 2026-11-09 登录门:未登录禁用(订阅 expired / cancelled 不影响)

  return (
    <SettingsDetailPage title={channelPlatformName} onBack={() => void goBack()}>
      {/* 2026-10-13 下钻化:「启用」checkbox 语义钉死 —— checked 同时看
          channelEnabled 与 channelKind === kind;勾选 = kind + enabled
          双写,取消只清 enabled(不动 kind)。 */}
      <div className="form-row">
        <label className="form-row-checkbox">
          <input
            type="checkbox"
            checked={channelEnabled && channelKind === kind}
            onChange={(e) => {
              if (e.target.checked) {
                setChannelKind(kind);
                setChannelEnabled(true);
              } else {
                setChannelEnabled(false);
              }
            }}
            data-testid="settings-channel-enabled"
          />
          {t("channel.enabled")}
        </label>
      </div>

      {kind === "feishu" ? (
        <div className="form-row">
          <label htmlFor="settings-channel-app-id">{t("channel.appId")}</label>
          <input
            id="settings-channel-app-id"
            type="text"
            value={channelAppId}
            onChange={(e) => setChannelAppId(e.target.value)}
            spellCheck={false}
            autoComplete="off"
            placeholder="cli_"
            data-testid="settings-channel-app-id"
          />
          {/* 飞书扫码即连(Task 11):推荐路径 —— 手机飞书扫码确认后自动
              创建应用并回填 App ID + allowlist;下方手动输入保留为 fallback */}
          <button
            className="ghost-btn"
            onClick={onStartProvision}
            data-testid="settings-channel-provision-button"
          >
            {t("channel.provisionButton")}
          </button>
        </div>
      ) : kind === "slack" ? (
        // 2026-09-20 Slack:无身份 ID 输入(凭据全走 keychain,app_id 传
        // 空串由 Rust 忽略);改为建 app 指引文案。无二维码 / provision UI。
        <div className="form-row">
          <p className="hint" data-testid="settings-channel-slack-guide">
            {t("channel.slackGuide")}
          </p>
        </div>
      ) : (
        <div className="form-row">
          <label htmlFor="settings-channel-bot-id">{t("channel.botId")}</label>
          <input
            id="settings-channel-bot-id"
            type="text"
            value={channelBotId}
            onChange={(e) => setChannelBotId(e.target.value)}
            spellCheck={false}
            autoComplete="off"
            data-testid="settings-channel-bot-id"
          />
        </div>
      )}

      {kind === "slack" ? (
        <>
          <div className="form-row">
            <label htmlFor="settings-channel-slack-bot-token">
              {t("channel.slackBotToken")}
            </label>
            <input
              id="settings-channel-slack-bot-token"
              type="password"
              value={slackBotTokenInput}
              onChange={(e) => setSlackBotTokenInput(e.target.value)}
              onBlur={() => void saveCredentials("bot")}
              disabled={savingSecret}
              spellCheck={false}
              autoComplete="new-password"
              placeholder={
                slackBotTokenSaved
                  ? t("channel.secretPlaceholderSaved")
                  : undefined
              }
              data-testid="settings-channel-slack-bot-token"
            />
            <p className="hint">{t("channel.slackBotTokenHint")}</p>
          </div>
          <div className="form-row">
            <label htmlFor="settings-channel-slack-app-token">
              {t("channel.slackAppToken")}
            </label>
            <input
              id="settings-channel-slack-app-token"
              type="password"
              value={slackAppTokenInput}
              onChange={(e) => setSlackAppTokenInput(e.target.value)}
              onBlur={() => void saveCredentials("app")}
              disabled={savingSecret}
              spellCheck={false}
              autoComplete="new-password"
              placeholder={
                slackAppTokenSaved
                  ? t("channel.secretPlaceholderSaved")
                  : undefined
              }
              data-testid="settings-channel-slack-app-token"
            />
            <p className="hint">{t("channel.slackAppTokenHint")}</p>
          </div>
          <p className="hint">{t("channel.secretHint")}</p>
        </>
      ) : (
        <div className="form-row">
          <label htmlFor="settings-channel-secret">
            {kind === "feishu"
              ? t("channel.secretFeishu")
              : t("channel.secretWecom")}
          </label>
          <input
            id="settings-channel-secret"
            type="password"
            value={secretInput}
            onChange={(e) => setSecretInput(e.target.value)}
            onBlur={() => void saveCredentials()}
            disabled={savingSecret}
            spellCheck={false}
            autoComplete="new-password"
            placeholder={
              secretSaved ? t("channel.secretPlaceholderSaved") : undefined
            }
            data-testid="settings-channel-secret"
          />
          <p className="hint">{t("channel.secretHint")}</p>
        </div>
      )}
      {secretError && <p className="hint error" role="alert">{t("channel.secretSaveFailed", { error: "" })}</p>}

      <div className="form-row">
        <label htmlFor="settings-channel-allowlist">
          {t("channel.allowlist")}
        </label>
        <textarea
          id="settings-channel-allowlist"
          rows={4}
          value={allowlistText}
          onChange={(e) => onAllowlistChange(e.target.value)}
          spellCheck={false}
          autoComplete="off"
          data-testid="settings-channel-allowlist"
        />
        <p className="hint">
          {kind === "slack"
            ? t("channel.slackAllowlistHint")
            : t("channel.allowlistHint")}
        </p>
        <p className="hint">{t("channel.memoryHint")}</p>
      </div>

      {/* v38(2026-08-22 镜像对齐 P1):桌面 → IM 镜像开关(opt-in)。
          扳动即写 store + 无条件调 channel_set_mirror(Rust 未运行也 Ok,
          仅写共享标志;与顶栏按钮同一语义,2026-08-24 对齐)。
          文案按详情页平台联动(prop kind 计算)。 */}
      <div className="form-row">
        <label className="form-row-checkbox">
          <input
            type="checkbox"
            checked={channelMirrorEnabled}
            onChange={(e) => void onMirrorChange(e.target.checked)}
            data-testid="settings-channel-mirror"
          />
          {t("channel.mirrorEnabled", { platform: channelPlatformName })}
        </label>
        <p className="hint">{t("channel.mirrorHint", { platform: channelPlatformName })}</p>
        {/* B2(2026-08-26):镜像开关的状态可见性 —— 开关只写 store +
            共享标志,渠道未运行 / 镜像绑定未建立时开关形同虚设且无任
            何提示(全新装机 sessions.json 不存在即后者)。status ===
            null(未查询 / 查询失败)时两条 hint 都不显示。 */}
        {channelMirrorEnabled && status !== null && !status.running && (
          <p className="hint" data-testid="settings-channel-mirror-not-running">
            {t("channel.mirrorNotRunningHint")}
          </p>
        )}
        {channelMirrorEnabled && status?.running === true && !status.mirror_target && (
          <p className="hint" data-testid="settings-channel-mirror-no-target">
            {t("channel.mirrorNoTargetHint", { platform: channelPlatformName })}
          </p>
        )}
      </div>

      <div className="account-actions">
        <button
          className="primary-btn"
          onClick={onStart}
          disabled={startDisabled}
          data-testid="settings-channel-start"
        >
          {busy === "start" ? t("channel.starting") : t("channel.start")}
        </button>
        <button
          className="ghost-btn ghost-btn--danger"
          onClick={onStop}
          disabled={busy !== null}
          data-testid="settings-channel-stop"
        >
          {busy === "stop" ? t("channel.stopping") : t("channel.stop")}
        </button>
      </div>

      {/* 2026-11-09 登录门:未登录在启动按钮下方给登录提示(订阅状态不影响) */}
      {loggedOut && (
        <p className="hint" data-testid="settings-channel-login-hint">
          {t("gate.loginRequired")}
        </p>
      )}

      <p className="hint" data-testid="settings-channel-status">
        {status === null
          ? ""
          : status.running && status.kind
            ? // 2026-08-26:running 时不再掩藏 last_error —— WS 重连期间
              // 「假显运行中」是 Windows 入站全死的唯一可见信号(B4 把
              // 错误实时写进槽,显示层不能把它盖住)。
              status.last_error
              ? t("channel.statusRunningWithError", {
                  kind: status.kind,
                  error: status.last_error,
                })
              : t("channel.statusRunning", { kind: status.kind })
            : status.last_error
              ? t("channel.statusError", { error: status.last_error })
              : t("channel.statusStopped")}
      </p>

      {/* 2026-09-06(任务 8)渠道观测:最近入站时间(区分「连不上」与
          「连上了但平台不推事件」)+ 非准入丢弃计数(>0 时引导检查
          白名单 —— 「渠道在跑但陌生人消息没反应」的量化可见性)。
          status === null(未查询/查询失败)时不显示。相对时间随面板
          5s 轮询写入新 status 对象自然重算。 */}
      {status !== null && (
        <p className="hint" data-testid="settings-channel-last-inbound">
          {t("channel.lastInbound", { time: lastInboundText(t, status.last_inbound_at) })}
        </p>
      )}
      {status !== null && status.dropped_not_allowlisted > 0 && (
        <p className="hint" data-testid="settings-channel-dropped">
          {t("channel.droppedNotAllowlisted", { count: status.dropped_not_allowlisted })}
        </p>
      )}

      {kind === "feishu" && provisionUrl !== null && (
        <FeishuProvisionModal url={provisionUrl} onClose={() => setProvisionUrl(null)} />
      )}
    </SettingsDetailPage>
  );
}

export function SettingsChannel() {
  const { t } = useTranslation("settings");
  const channelEnabled = useStore((s) => s.channelEnabled);
  const channelKind = useStore((s) => s.channelKind);
  const channelAppId = useStore((s) => s.channelAppId);
  const channelBotId = useStore((s) => s.channelBotId);
  const setChannelAppId = useStore((s) => s.setChannelAppId);
  const setChannelAllowlist = useStore((s) => s.setChannelAllowlist);
  // 2026-09-01:状态行改读 store.channelStatus 全局缓存(App boot 的
  // 15s 轮询 + focus 补拉写入;顶栏镜像 icon 共用同一数据源),
  // 本面板的 5s 轮询只负责刷新缓存,不再持有本地副本。
  const status = useStore((s) => s.channelStatus);

  // 2026-10-13 下钻重构(阶段 2):渠道从「radio 单选 + 条件渲染」改为
  // 真条目导航(spec §5)。wecom 维持单向门:disabled 只挡新选择 ——
  // channelKind 自 v37 起持久化,存量用户(channelKind === "wecom")仍可
  // 点进详情页手动启停;其他人行置灰不可进。
  const [selected, setSelected] = useState<"feishu" | "slack" | "wecom" | null>(
    null,
  );

  // I-2(fix round-2):mount 补查发现 pending 时的面板提示行 —— 用户
  // 提前关窗 / WebView 重载后,弹窗内轮询已不存在,pending 会话需要一条
  // 「可重开弹窗」的提示才不至于变成黑洞。
  // 2026-10-13:提示行留在顶层列表页(「回面板可见」的兜底);弹窗本体
  // 迁入飞书详情页,两者按视图互斥,不再需要 provisionUrl 联合条件。
  const [pendingProvisionHint, setPendingProvisionHint] = useState(false);

  // I-2(fix round-2):provision 结果的唯一消费者原本是弹窗内轮询 ——
  // 用户提前关窗或 WebView 重载后无人再查 status:「关窗后才扫码」时
  // secret 已写 Keychain 但 app_id/open_id 永不回填。挂载时补查一次:
  // done → 回填 + toast;pending → 面板提示行;error/idle 不动。
  // ref 守卫保证只跑一次:回填会触发重渲染,而 t 的引用在部分环境下
  // 不稳定,依赖数组无法阻止 effect 重入(重入即无限回填循环)。
  const provisionRecoveryRan = useRef(false);
  useEffect(() => {
    if (provisionRecoveryRan.current) return;
    provisionRecoveryRan.current = true;
    let cancelled = false;
    void (async () => {
      try {
        const s = await channelProvisionFeishuStatus();
        if (cancelled) return;
        if (s.state === "done") {
          if (s.app_id) setChannelAppId(s.app_id);
          if (s.open_id) setChannelAllowlist([s.open_id]);
          showToast("info", t("channel.provisionRecovered"));
        } else if (s.state === "pending") {
          setPendingProvisionHint(true);
        }
      } catch {
        // 查询失败静默(命令不可用 / 状态未就绪),不阻塞面板渲染
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [t, setChannelAppId, setChannelAllowlist]);

  // 2026-09-01:刷新走全局缓存写入(channelStatus.ts),状态本体在
  // store;失败保留旧缓存(refreshChannelStatusOnce 内部已吞错)。
  const refreshStatus = useCallback(async () => {
    await refreshChannelStatusOnce();
  }, []);

  // 挂载时拉一次状态,之后 5s 轮询(2026-08-26):B4 起 WS 重连错误实时
  // 写 last_error,不轮询的话「显示运行中、实际入站全死」在面板上永不
  // 浮现(此前只在挂载/启停操作后各查一次)。invoke 很轻,关闭面板即清。
  // 2026-10-13 下钻化:轮询留在顶层,列表/详情共享同一份缓存。
  useEffect(() => {
    void refreshStatus();
    const timer = setInterval(() => void refreshStatus(), 5000);
    return () => clearInterval(timer);
  }, [refreshStatus]);

  if (selected !== null) {
    return (
      <div className="settings-section" data-testid="settings-channel-panel">
        {/* key={kind}:切渠道即 remount,详情页内 secret 输入与「已保存」
            dirty 标记自然重置(两个平台是独立 keychain 条目)。 */}
        <ChannelDetail
          key={selected}
          kind={selected}
          onBack={() => setSelected(null)}
        />
      </div>
    );
  }

  // 列表行状态文案(三态):运行中(全局 status 按行 kind 匹配)/ 未运行 /
  // 未配置(飞书按 App ID、wecom 按 BotID 判定;slack 凭据在 keychain
  // 前端不可知,非 running 一律「未运行」)。wecom 行仅存量用户
  // (channelKind === "wecom")显示状态;非存量用户显示「暂未开放」。
  const legacyWecom = channelKind === "wecom";
  const feishuState =
    status?.running && status.kind === "feishu"
      ? { tone: "ok" as const, text: t("channel.stateRunning") }
      : channelAppId.trim().length > 0
        ? { tone: "off" as const, text: t("channel.stateStopped") }
        : { tone: "off" as const, text: t("channel.stateNotConfigured") };
  const slackState =
    status?.running && status.kind === "slack"
      ? { tone: "ok" as const, text: t("channel.stateRunning") }
      : { tone: "off" as const, text: t("channel.stateStopped") };
  const wecomState = legacyWecom
    ? status?.running && status.kind === "wecom"
      ? { tone: "ok" as const, text: t("channel.stateRunning") }
      : channelBotId.trim().length > 0
        ? { tone: "off" as const, text: t("channel.stateStopped") }
        : { tone: "off" as const, text: t("channel.stateNotConfigured") }
    : null;

  return (
    <div className="settings-section" data-testid="settings-channel-panel">
      <h3>{t("channel.title")}</h3>
      <p className="hint">{t("channel.hint")}</p>

      {pendingProvisionHint && (
        <p className="hint" data-testid="settings-channel-provision-pending-hint">
          {t("channel.provisionPendingHint")}
        </p>
      )}

      <div className="settings-item-list">
        <SettingsItemRow
          statusTone={feishuState.tone}
          statusTitle={feishuState.text}
          statusTestId="settings-channel-item-feishu-status"
          title={t("channel.platformFeishu")}
          subtitle={<span className="hint hint--sub">{feishuState.text}</span>}
          trailing={
            channelEnabled && channelKind === "feishu" ? (
              <span className="model-profile-item-badge">{t("channel.enabled")}</span>
            ) : undefined
          }
          onClick={() => setSelected("feishu")}
          testId="settings-channel-item-feishu"
        />
        <SettingsItemRow
          statusTone={slackState.tone}
          statusTitle={slackState.text}
          statusTestId="settings-channel-item-slack-status"
          title={t("channel.platformSlack")}
          subtitle={<span className="hint hint--sub">{slackState.text}</span>}
          trailing={
            channelEnabled && channelKind === "slack" ? (
              <span className="model-profile-item-badge">{t("channel.enabled")}</span>
            ) : undefined
          }
          onClick={() => setSelected("slack")}
          testId="settings-channel-item-slack"
        />
        {/* 2026-08-23:企业微信入口暂未开放(后续再实现)。单向门:
            disabled 只挡「新选择」—— channelKind 自 v37 起持久化,
            存量用户(channelKind === "wecom")行可点、可进详情手动启停;
            其他人行置灰,副行显示「暂未开放」。 */}
        <SettingsItemRow
          statusTone={wecomState?.tone}
          statusTitle={wecomState?.text}
          statusTestId="settings-channel-item-wecom-status"
          title={t("channel.platformWecom")}
          subtitle={
            <span className="hint hint--sub">
              {wecomState ? wecomState.text : t("channel.wecomSoonSuffix")}
            </span>
          }
          trailing={
            legacyWecom && channelEnabled ? (
              <span className="model-profile-item-badge">{t("channel.enabled")}</span>
            ) : undefined
          }
          disabled={!legacyWecom}
          onClick={legacyWecom ? () => setSelected("wecom") : undefined}
          testId="settings-channel-item-wecom"
        />
      </div>
    </div>
  );
}
