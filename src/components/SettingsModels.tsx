// 2026-09-10:模型配置从「通用」tab 抽离成独立组件 / 独立 tab
// (SettingsModels,用户要求「模型配置单独一个 tab」)。
// 2026-10-16 供应商分层 Task 12:UI 重写为「供应商分层」形态 ——
// 左栏供应商列表(settings/models/ProviderList.tsx:名称 + 模型数 +
// key 状态点;顶部「+ 添加供应商」开目录选择器 PresetPicker)+ 右栏
// 供应商详情(settings/models/ProviderDetail.tsx:认证 / 协议端点 /
// 模型列表三区)。草稿模型与归一化是纯函数(settings/models/providerDraft.ts)。
// 本壳只做状态编排:选中行、草稿、脏检查、keychain 回填竞态守卫、
// 版本化保存 / 删除、只读候选、状态卡与用量数据源。
//
// 与「通用」tab 彻底解耦:本组件只碰模型库 / chat 运行时镜像,不碰
// shell / scrubber / 联网搜索。Settings 的 `save` 只剩通用项。

import {
  forwardRef,
  useCallback,
  useEffect,
  useImperativeHandle,
  useRef,
  useState,
} from "react";
import { useTranslation } from "react-i18next";
import {
  useStore,
  builtinModelProfile,
} from "../lib/store";
import { useAuth } from "../lib/auth";
import {
  beginModelLibraryMutation,
  captureModelActivation,
  loadModelLibraryIntoStore,
  publishRemovedCodexModel,
} from "../lib/modelProfiles";
import {
  genProviderId,
  isChatgptUpstreamProvider,
  modelLibraryDelete,
  modelLibraryEditorGet,
  modelLibraryFetchModels,
  modelLibraryOverview,
  modelLibraryUpsert,
  profileProviderId,
  profileToProvider,
  type ModelLibraryDiscoveryResult,
  type ModelLibraryOverview,
  type ModelProviderEditorSnapshot,
} from "../lib/modelLibrary";
import { useModelUsage } from "../lib/modelUsage";
import { getCachedAgents, refreshAgentsCache } from "../lib/agentsCache";
import type { AgentInfo } from "../lib/agents";
import { agentErrorSentinel, localizeAgentError } from "../lib/agentErrors";
import { openExternalUrl } from "../lib/tauri";
import {
  clearOAuthStatus,
  refreshOAuthStatus,
  setOAuthStatus,
  useOAuthStates,
} from "../lib/oauthStates";
import {
  providerOauthCancel,
  providerOauthLogout,
  providerOauthStart,
} from "../lib/providerOauth";
import {
  SECRET_KEY_LLM_API_KEY,
  llmApiKeyName,
  secretDelete,
  secretGet,
  acquireLegacyChatSource,
  isLegacyChatEntryId,
  releaseLegacyChatSource,
  type LegacyChatSourceLease,
} from "../lib/secrets";
import { toast } from "../lib/toast";
import { askConfirm } from "../lib/confirmDialog";
import { builtinModelSupportsThinking, useChatModels } from "../lib/chatModels";
import type { CatalogProvider } from "../lib/providerCatalog";
import {
  DEFAULT_CHAT_SLICE,
  catalogToProvider,
  clampContextMessages,
  normalizeProviderDraft,
  providerToDraft,
  draftModelId,
  sameProviderDraft,
  type ProviderDraft,
} from "./settings/models/providerDraft";
import { ProviderList } from "./settings/models/ProviderList";
import { ProviderDetail } from "./settings/models/ProviderDetail";
import { PresetPicker } from "./settings/models/PresetPicker";
import { useScopedDraft } from "./AppNavigation";
import { confirmDraftLeave, type ScopedDraft } from "../lib/navigationDrafts";

/** 内置条目的草稿(不进库;也是「编辑目标取不到」时的回落形态)。 */
function builtinProviderDraft(): ProviderDraft {
  const st = useStore.getState();
  const b =
    st.modelProfiles.find((x) => x.id === "builtin") ?? builtinModelProfile();
  return {
    id: "builtin",
    name: "",
    apiKey: "",
    // 内置条目不进库:认证方式恒 api_key(选择器整段不渲染)。
    authKind: "api_key",
    chat: {
      base_url: b.baseUrl,
      reasoning_model: b.reasoningModel || null,
      thinking: b.thinking ? "on" : "off",
      max_context_messages: b.maxContextMessages,
    },
    anthropic: null,
    openai: null,
    models: [{ id: b.model, enabled: true, vision: "auto" }],
  };
}

/** 库 provider / 旧 chat profile → 草稿。取不到(provider 已删且无
 *  profile)→ null。 */
function draftForId(id: string): ProviderDraft | null {
  const st = useStore.getState();
  if (id === "builtin") return builtinProviderDraft();
  const provider = st.modelLibraryProviders.find((e) => e.id === id);
  if (provider) {
    return {
      ...providerToDraft(provider),
      apiKey: "",
      // 旧单 key 回落资格(`legacyKeyFallback`)挂在 **chat 镜像**上,provider
      // 形状(库文件)不存它 —— 升级前上推失败的 legacy 条目会走本分支,
      // 不从这里读回来就会让「用户显式清空 key 后 legacy 单 key 被复活」的
      // 老问题(R2 评审修复)从这条路径回来。
      legacyKeyFallback: st.modelProfiles.find((x) => x.id === id)?.legacyKeyFallback,
    };
  }
  // 未上推成功的旧 chat profile(镜像里还没有 provider 形状)→ 以草稿
  // 形状打开(与 providerToDraft 对 profileToProvider 产物同形)。
  const p = st.modelProfiles.find((x) => x.id === id);
  if (!p) return null;
  return {
    ...providerToDraft(profileToProvider(p)),
    apiKey: "",
    legacyKeyFallback: p.legacyKeyFallback,
  };
}

export interface SettingsModelsHandle {
  save: () => Promise<boolean>;
  discard: () => void;
  /**
   * 编辑器草稿是否有未保存修改。Settings 切走「模型」tab 时经它问
   * (切 tab 会卸载本组件,需要守卫,否则未保存草稿被静默丢弃)。
   */
  isDirty: () => boolean;
  /**
   * 保存是否在途(2026-10-16 发版 review round-3 M4):Settings 的切 tab /
   * 关窗守卫必须感知它 —— 只看 isDirty 时,在途保存期间切走会卸载组件,
   * 重挂后 savingRef 复位,允许与在途写并发的第二次保存。在途 = 直接拦下,
   * 不弹确认。
   */
  isSaving: () => boolean;
}

/**
 * 模型配置面板(独立 tab)。Settings 用 `key={activeTab}` 重挂 modal-body,
 * 关弹窗时整个子树卸载 —— 因此 mount 即「打开」;草稿初值取当前 active
 * 条目所在的 provider(取不到回退内置)。
 */
export const SettingsModels = forwardRef<SettingsModelsHandle, {
  target?: { providerId: string; modelId?: string };
}>(
  function SettingsModels({ target }, ref) {
    const { t } = useTranslation(["settings", "errors"]);
    // 同时订阅 chat 镜像 + 库 provider 原始切片 —— 编辑器走
    // "local state + save" 模式;列表数据源 = modelLibraryProviders(v2)。
    const modelLibraryProviders = useStore((s) => s.modelLibraryProviders);
    const activeModelId = useStore((s) => s.activeModelId);
    const upsertModelProfile = useStore((s) => s.upsertModelProfile);
    const setActiveModel = useStore((s) => s.setActiveModel);
    // 付费门:内置模型块的升级提示要用 hasPaidAccess()(布尔 selector,
    // 快照翻转自愈)。
    const paidAccess = useAuth((s) => s.hasPaidAccess());
    const isLoggedIn = useAuth((s) => s.snapshot !== null);
    const builtinChatModel = useStore((s) => s.builtinChatModel);
    const builtinCatalogModels = useChatModels((s) => s.models);
    const builtinThinkingAvailable = builtinModelSupportsThinking(
      builtinChatModel,
      builtinCatalogModels,
    );

    // 当前选中(详情编辑目标):active 条目所在 provider,取不到回退内置。
    const [selectedId, setSelectedId] = useState<string>(() => {
      const pid = target?.providerId ??
        (activeModelId === "builtin" ? "builtin" : profileProviderId(activeModelId));
      return draftForId(pid) ? pid : target ? "" : "builtin";
    });
    const [draft, setDraft] = useState<ProviderDraft>(
      () => draftForId(selectedId) ?? builtinProviderDraft(),
    );
    const [editorIssue, setEditorIssue] = useState<"load" | "conflict" | "saved" | null>(null);
    const issueRef = useRef<typeof editorIssue>(null);
    const changeIssue = (next: typeof editorIssue) => { issueRef.current = next; setEditorIssue(next); };
    const [loading, setLoading] = useState(false);
    const loadingRef = useRef(false);
    const editorSnapshot = useRef<ModelProviderEditorSnapshot | undefined>(undefined);
    const restoreIds = useRef(new Set<string>());
    const mounted = useRef(false);
    const [discovery, setDiscovery] = useState<ModelLibraryDiscoveryResult | null>(null);
    const [fetchingId, setFetchingId] = useState<string | null>(null);
    const [fetchError, setFetchError] = useState<string | null>(null);
    const discoveryEpoch = useRef(0);
    const resetDiscovery = () => {
      ++discoveryEpoch.current;
      setDiscovery(null);
      setFetchingId(null);
      setFetchError(null);
    };
    const [targetMissing, setTargetMissing] = useState(!!target && selectedId === "");
    const [focusRequest, setFocusRequest] = useState<{ providerId: string; modelId?: string }>();
    const detailRef = useRef<HTMLFieldSetElement>(null);
    // 目录选择器(「+ 添加供应商」)
    const [pickerOpen, setPickerOpen] = useState(false);
    const pickerTriggerRef = useRef<HTMLElement | null>(null);
    // R1 评审修复(2026-08-29,保留):回填落点核对编辑目标 / 用户手改 / 本趟是否
    // 仍 live。apiKeyDirtyRef = 用户动过 key 输入框;backfillPendingRef =
    // 「回填结果未知」的条目 id(读失败保留置位 → 保存时按「不碰 keychain」处理,
    // 绝不顺手删掉读不到的 key)。
    const selectedIdRef = useRef(selectedId);
    // 每次载入 / 新建草稿推进编辑代际;迟到的 save 只能收尾自己那一代编辑器。
    const editorGenerationRef = useRef(0);
    const apiKeyDirtyRef = useRef(false);
    // Phase 3 Task 4(裁决 3):auth_kind 的 dirty 标记(仿 apiKeyDirtyRef)。
    // 只有用户显式切换认证方式才把 auth_kind 写进 upsert payload —— 未脏
    // 必须省略该键(Rust 三态 None = 保留既有值,否则会把 oauth 洗成
    // api_key)。
    const authKindDirtyRef = useRef(false);
    const backfillPendingRef = useRef<string | null>(null);
    // save 在途守卫(review round-1 C2):ref 做逻辑闸(state 同 tick 读到旧值),
    // state 只做按钮置灰。
    const savingRef = useRef(false);
    const [saving, setSaving] = useState(false);
    // 「新增即生效」标记:目录选择器实例化的草稿保存成功后自动设为 active
    const [isNewProfile, setIsNewProfile] = useState(false);
    const [showKey, setShowKey] = useState(false);
    // 脏检查基准(2026-10-16 Task 12 双栏):载入 / 实例化 / 保存成功时的
    // 草稿快照。目录选择器实例化的新草稿带预填端点与模型 —— 以空草稿为
    // 基准会「一选中就脏」(点别的行误弹丢弃确认),必须以实例化值本身为
    // 基准。apiKey 单列(dirty 标记),不参与本比较。
    const pristineDraftRef = useRef<ProviderDraft>(draft);

    const localizeProviderError = (raw: string, fallback?: { id?: string; name?: string }) => {
      const sentinel = agentErrorSentinel(raw);
      const m = sentinel.match(/^model_provider_endpoint_unconfirmed:([\s\S]+)$/);
      if (m) {
        const pid = m[1];
        const fromStore = useStore.getState().modelLibraryProviders.find((p) => p.id === pid)?.name;
        const fallbackName = !fallback?.id || fallback.id === pid ? fallback?.name?.trim() : undefined;
        const displayName = fromStore?.trim() || fallbackName || pid;
        return t("agents.errors.providerEndpointUnconfirmed", { id: displayName });
      }
      return localizeAgentError(raw, t);
    };

    const loadEntryDraft = async (id: string, preserveKey?: string) => {
      const gen = ++editorGenerationRef.current;
      const current = () => mounted.current && gen === editorGenerationRef.current;
      selectedIdRef.current = id;
      setSelectedId(id);
      setTargetMissing(false);
      setIsNewProfile(false);
      resetDiscovery();
      editorSnapshot.current = undefined;
      restoreIds.current = new Set();
      apiKeyDirtyRef.current = false;
      authKindDirtyRef.current = false;
      backfillPendingRef.current = null;
      changeIssue(null);
      const legacy = useStore.getState().legacyChatProfiles.find((p) => p.id === id);
      const fromLibrary = id !== "builtin" && !legacy;
      loadingRef.current = fromLibrary;
      setLoading(fromLibrary);
      try {
        const snapshot = fromLibrary ? await modelLibraryEditorGet(id) : undefined;
        if (!current()) return false;
        if (fromLibrary && (!snapshot || snapshot.provider.id !== id || !snapshot.revision || !Array.isArray(snapshot.excluded_model_ids))) throw new Error("editor_snapshot_missing");
        editorSnapshot.current = snapshot;
        const source = snapshot ? providerToDraft(snapshot.provider) : legacy ? providerToDraft(profileToProvider(legacy)) : builtinProviderDraft();
        const next = { ...source, apiKey: preserveKey ?? "", legacyKeyFallback: legacy?.legacyKeyFallback ?? useStore.getState().modelProfiles.find((p) => p.id === useStore.getState().activeModelId && profileProviderId(p.id) === id)?.legacyKeyFallback };
        setDraft(next);
        pristineDraftRef.current = next;
        loadingRef.current = false;
        setLoading(false);
        if (id === "builtin" || preserveKey !== undefined) return true;
        backfillPendingRef.current = id;
        try {
          const key = (await secretGet(llmApiKeyName(id))) ?? "";
          if (current() && backfillPendingRef.current === id) {
            if (!apiKeyDirtyRef.current && key !== "") setDraft((cur) => ({ ...cur, apiKey: key }));
            backfillPendingRef.current = null;
          }
        } catch (error) {
          // 未确认的端点不能回填旧 key，也不能将读取失败解释为清空。
          const raw = String(error);
          if (current() && !apiKeyDirtyRef.current && agentErrorSentinel(raw).startsWith("model_provider_endpoint_unconfirmed:")) {
            toast.warning(localizeProviderError(raw, { id, name: source.name }));
          }
        }
        return current();
      } catch {
        if (current()) {
          loadingRef.current = false;
          setLoading(false);
          changeIssue("load");
        }
        return false;
      }
    };

    useEffect(() => {
      mounted.current = true;
      if (selectedIdRef.current) void loadEntryDraft(selectedIdRef.current);
      return () => { mounted.current = false; ++editorGenerationRef.current; ++discoveryEpoch.current; };
      // eslint-disable-next-line react-hooks/exhaustive-deps
    }, []);

    // ── 状态卡数据源(2026-10-12 设置页重设计 Task 5)──
    // overview:绑定表 + 各 provider key 存在性;agents:agent_id →
    // display_name 解析。两者失败都只影响状态点/绑定标签,不阻断编辑主流程。
    const [overview, setOverview] = useState<ModelLibraryOverview | null>(null);
    const [agents, setAgents] = useState<AgentInfo[] | null>(getCachedAgents());
    const refreshOverview = useCallback(async () => {
      try {
        const r = await modelLibraryOverview();
        // 测试 / 旧版后端可能返回 undefined —— 保持旧值,不覆盖。
        if (r) setOverview(r);
      } catch {
        /* overview 读取失败:状态点/绑定标签暂缺,下次打开自愈 */
      }
    }, []);
    useEffect(() => {
      void refreshOverview();
      void refreshAgentsCache()
        .then((r) => {
          if (r) setAgents(r.agents);
        })
        .catch(() => {
          /* 目录探测失败:绑定标签回退显示 agent_id,不算致命 */
        });
    }, [refreshOverview]);

    const oauthStates = useOAuthStates();
    const discoveryBusy = useRef(new Set<string>());
    const connectionChanged = () => {
      const base = pristineDraftRef.current;
      const connection = (d: ProviderDraft) => [d.authKind, d.chat?.base_url, d.chat?.enabled,
        d.anthropic?.base_url, d.anthropic?.enabled, d.openai?.base_url,
        d.openai?.enabled, d.openai?.wire];
      return apiKeyDirtyRef.current || authKindDirtyRef.current ||
        JSON.stringify(connection(draft)) !== JSON.stringify(connection(base));
    };
    const discover = async () => {
      const snapshot = editorSnapshot.current;
      if (!snapshot || issueRef.current || loadingRef.current || savingRef.current || oauthBusyRef.current ||
        isChatgptUpstreamProvider(snapshot.provider) || connectionChanged() || discoveryBusy.current.has(snapshot.provider.id)) return;
      const { provider, revision } = snapshot;
      const epoch = ++discoveryEpoch.current;
      discoveryBusy.current.add(provider.id);
      setFetchingId(provider.id);
      setDiscovery(null);
      setFetchError(null);
      const current = () => mounted.current && discoveryEpoch.current === epoch && editorSnapshot.current === snapshot;
      try {
        const result = await modelLibraryFetchModels(provider.id);
        if (!current()) return;
        if (result?.provider_id === provider.id && result.revision === revision && Array.isArray(result.model_ids)) {
          setDiscovery(result);
          setFetchError(result.error);
        } else setFetchError("model_fetch_stale");
      } catch (error) {
        if (current()) setFetchError(String(error));
      } finally {
        discoveryBusy.current.delete(provider.id);
        if (current()) setFetchingId(null);
      }
    };

    // ── BYOK 用量探测(Task 8):只探 overview 确认 **key 存在** 的
    // provider(无 key 探测注定 error/auth "no_key",白跑一趟还把灰点压黄)。
    // Phase 3 review M-4:oauth provider 的凭据不进 `key_present`(keychain
    // api_key 不存在),同样纳入自动探测 —— 无 adapter 的 OAuth 行自然
    // 显示 unsupported;有 adapter 的由 Rust 走 resolve_bearer 探测。
    const usages = useModelUsage((s) => s.usages);
    useEffect(() => {
      if (!overview) return;
      const ids = modelLibraryProviders
        .filter(
          (e) => overview.key_present[e.id] === true || e.auth_kind === "oauth",
        )
        .map((e) => e.id);
      void useModelUsage.getState().refresh(ids);
    }, [overview, modelLibraryProviders]);

    // ── Phase 3 Task 4:OAuth 状态(易失,lib/oauthStates;变量声明在上方
    // 触发点 3 之前)──
    // 壳负责「providers 变化时对 auth_kind === "oauth" 的条目各刷一次」
    // (1-2 个 IPC;状态点与状态卡共用这份缓存)。每挂载期每条目只自动刷
    // 一次(记账闸,防失败时反复空转);显式动作(start / cancel / logout)
    // 与 pending 轮询各自写缓存,不走这条自动链。
    const oauthRefreshTriedRef = useRef<Set<string>>(new Set());
    useEffect(() => {
      for (const p of modelLibraryProviders) {
        if (p.auth_kind !== "oauth") continue;
        // review I:缓存是**模块级易失**的(只被 logout 清),不能因为
        // 「已有缓存」就跳过 —— Rust 侧的 expired 标记只有
        // `provider_oauth_status` 读得到,跳过会让设置页在 token 被上游
        // 拒后永久显示「已登录」。每挂载期每条目仍只自动刷一次
        // (oauthRefreshTriedRef 防失败空转)。
        if (oauthRefreshTriedRef.current.has(p.id)) continue;
        oauthRefreshTriedRef.current.add(p.id);
        void refreshOAuthStatus(p.id);
      }
    }, [modelLibraryProviders]);

    // OAuth 动作在途(ref 做逻辑闸、state 只做按钮置灰 —— 与 savingRef 同款)。
    const oauthBusyRef = useRef(false);
    const [oauthBusy, setOAuthBusy] = useState(false);
    const withOAuthBusy = async (op: () => Promise<void>) => {
      if (oauthBusyRef.current) return;
      oauthBusyRef.current = true;
      setOAuthBusy(true);
      try {
        await op();
      } finally {
        oauthBusyRef.current = false;
        setOAuthBusy(false);
      }
    };

    /** 登录 / 重新登录:start → 写易失状态(pending,user_code + 验证
     *  链接)。reject(model_provider_oauth_unsupported:<id> /
     *  oauth_not_startable / oauth_provider_not_oauth / begin 类哨兵)
     *  → 落 error 态,哨兵经状态卡的 localizeAgentError 上屏。 */
    const oauthLogin = (providerId: string) =>
      withOAuthBusy(async () => {
        try {
          const flow = await providerOauthStart(providerId);
          if (flow && typeof flow.user_code === "string") {
            setOAuthStatus({
              provider_id: providerId,
              state: "pending",
              user_code: flow.user_code,
              verification_url: flow.verification_url,
              error: null,
            });
            // 2026-10-27(OpenAI ChatGPT 订阅):浏览器 PKCE flow **没有**
            // 对照码(user_code 为空)—— 授权在用户自己的浏览器里完成,
            // 直接把授权页交给系统浏览器;打不开也不阻断(卡片上仍有
            // 「打开验证页面」按钮可手点)。
            if (!flow.user_code && flow.verification_url) {
              void openExternalUrl(flow.verification_url);
            }
          } else {
            // 防御:mock / 旧版后端无返回 —— 以真状态为准。
            await refreshOAuthStatus(providerId);
          }
        } catch (e) {
          // 并发 start / cancel 已使本次请求失效:Rust 的真实 flow 可能已由
          // 更新动作接管,重拉状态而不是把迟到的 superseded 写成 error。
          if (String(e) === "oauth_flow_superseded") {
            await refreshOAuthStatus(providerId);
            return;
          }
          setOAuthStatus({
            provider_id: providerId,
            state: "error",
            user_code: null,
            verification_url: null,
            error: String(e),
          });
        }
      });

    /** 取消进行中的 flow(abort 轮询 + 清 entry;不碰已登录凭据 —— 那是
     *  退出登录)。取消后以真状态为准(可能恰好已在浏览器批准)。 */
    const oauthCancel = (providerId: string) =>
      withOAuthBusy(async () => {
        try {
          await providerOauthCancel(providerId);
        } catch {
          /* cancel 幂等 no-op:失败不改变现状 */
        }
        await refreshOAuthStatus(providerId);
      });

    const oauthLogout = (providerId: string) =>
      withOAuthBusy(async () => {
        resetDiscovery();
        const end = beginModelLibraryMutation();
        try {
          const fallback = { id: providerId, name: draft.id === providerId ? draft.name : undefined };
          const res = await providerOauthLogout(providerId);
          for (const w of res?.warnings ?? []) toast.warning(localizeProviderError(w, fallback));
          clearOAuthStatus(providerId);
          void refreshOverview();
          void useModelUsage.getState().refreshOne(providerId);
        } catch (e) {
          toast.warning(localizeProviderError(String(e), { id: providerId, name: draft.id === providerId ? draft.name : undefined }));
          void refreshOAuthStatus(providerId);
        } finally {
          end();
          await loadModelLibraryIntoStore();
        }
      });

    // 点条目行选中:有未保存修改时先确认(R2 闸语义不变,触发点从
    // 「换条目」变为「换选中行」)。
    const clearMissingTarget = () => {
      editorGenerationRef.current += 1;
      resetDiscovery();
      editorSnapshot.current = undefined;
      changeIssue(null);
      loadingRef.current = false;
      setLoading(false);
      selectedIdRef.current = "";
      setSelectedId("");
      setTargetMissing(true);
      const empty = builtinProviderDraft();
      setDraft(empty);
      pristineDraftRef.current = empty;
      apiKeyDirtyRef.current = false;
      authKindDirtyRef.current = false;
      backfillPendingRef.current = null;
    };
    const selectEntry = async (id: string) => {
      if (id === selectedIdRef.current) return true;
      const generation = editorGenerationRef.current;
      if (!await confirmDraftLeave(editorScope, () => editorGenerationRef.current === generation)) return false;
      if (!draftForId(id)) {
        clearMissingTarget();
        return false;
      }
      return loadEntryDraft(id);
    };

    // 当前编辑器草稿是否有未保存修改:与载入/实例化/上次保存成功时的
    // 草稿快照逐字段比对(pristineDraftRef);apiKey / authKind 单列 ——
    // 用户动过 key 输入框或显式切换认证方式即算未保存。
    const isDraftDirty = () => {
      if (loadingRef.current || issueRef.current === "load" || issueRef.current === "saved") return false;
      if (apiKeyDirtyRef.current || restoreIds.current.size > 0) return true;
      if (authKindDirtyRef.current) return true;
      return !sameProviderDraft(draft, pristineDraftRef.current);
    };

    const addProvider = async () => {
      const trigger = document.activeElement;
      const generation = editorGenerationRef.current;
      if (!await confirmDraftLeave(editorScope, () => editorGenerationRef.current === generation)) return;
      pickerTriggerRef.current = trigger instanceof HTMLElement ? trigger : null;
      setPickerOpen(true);
    };
    const closePicker = () => {
      setPickerOpen(false);
      const trigger = pickerTriggerRef.current;
      if (trigger?.isConnected && !trigger.closest("[inert]") && trigger.getClientRects().length) trigger.focus();
    };

    /** 目录选择器选中即实例化:preset_id 定格、端点预填、models 从目录
     *  快照预填 source:"auto"(catalogToProvider)。未落库 —— 用户审阅 /
     *  输 key 后点保存才写。 */
    const pickPreset = (entry: CatalogProvider) => {
      const id = genProviderId();
      const provider = catalogToProvider(entry, id);
      const d = providerToDraft(provider);
      // 2026-10-19 多账号:同一目录供应商可加多条(preset 查重闸已放开,
      // Rust 侧 base_url+key 闸兜底真·重复),实例化时重名自动加序号后缀
      // ("DeepSeek" → "DeepSeek 2" → …),否则列表里多条同名分不清账号。
      if (d.name) {
        const taken = new Set(
          useStore.getState().modelLibraryProviders.map((p) => p.name),
        );
        if (taken.has(d.name)) {
          let n = 2;
          while (taken.has(`${d.name} ${n}`)) n += 1;
          d.name = `${d.name} ${n}`;
        }
      }
      // 目录条目无模型快照(如 custom 空白模板):预填一行空模型行,
      // 用户直接填 id(归一化时空 id 行会被丢弃,不会落库)。
      if (d.models.length === 0) {
        d.models = [{ id: "", enabled: true, vision: "auto" }];
      }
      editorGenerationRef.current += 1;
      resetDiscovery();
      changeIssue(null);
      editorSnapshot.current = undefined;
      restoreIds.current = new Set();
      loadingRef.current = false;
      setLoading(false);
      selectedIdRef.current = id;
      setSelectedId(id);
      setDraft({ ...d, apiKey: "" });
      pristineDraftRef.current = { ...d, apiKey: "" };
      apiKeyDirtyRef.current = false;
      authKindDirtyRef.current = false;
      backfillPendingRef.current = null;
      setIsNewProfile(true); // 保存成功后自动设为 active(只对能聊天的条目,见 save 的 C1 注释)
      setTargetMissing(false);
      setPickerOpen(false);
    };

    const deleteProfile = async (providerId: string, label: string) => {
      if (savingRef.current || loadingRef.current || issueRef.current) return;
      const generation = editorGenerationRef.current;
      const snapshot = editorSnapshot.current;
      const legacy = useStore.getState().legacyChatProfiles.find((p) => p.id === providerId);
      if (!snapshot && !legacy) return;
      if (!await askConfirm({ message: t("llm.deleteProfileConfirm", { name: label }) })) return;
      if (generation !== editorGenerationRef.current || savingRef.current) return;
      savingRef.current = true;
      setSaving(true);
      resetDiscovery();
      const end = beginModelLibraryMutation();
      // PR #203 终审修复:未上推 legacy 条目的专属 key 清理,与 boot 迁移 /
      // 显式保存 / 复制前移共用旧 m_ 源单飞票,持票跨整条删除,finally 释放。
      let legacyLease: LegacyChatSourceLease | null = null;
      try {
        if (snapshot) {
          // 已保存条目:只走版本化删除(含已迁入 legacy_entry_id 的供应商)。
          // 冲突/读取失败绝不回退通用删 key —— 陈旧的删除请求不碰任何凭据。
          await modelLibraryDelete(providerId, snapshot.revision);
          publishRemovedCodexModel(providerId);
          const migratedId = snapshot.provider.legacy_entry_id;
          if (migratedId) {
            const st = useStore.getState();
            st.setLegacyChatProfiles(st.legacyChatProfiles.filter((p) => p.id !== migratedId));
          }
        } else if (legacy) {
          // 无 snapshot 的纯 legacy 删除:恢复 v39 前的本条专属 key 清理。
          // 确认后复核:组件仍活跃(代际)、同一对象身份、id 形态精准
          // (m_ + 8 小写 hex)、未被库迁移接管 —— 任一不符保守保留条目,
          // 不写任何槽,也不当任意通用 key。注意并回镜像的伪 provider
          // (profileToProvider)id 即旧 id 且同样带 legacy_entry_id,只有
          // id 不同的库 provider(真 p_ 上推产物)才算「迁移已接管」。
          const now = useStore.getState();
          const same = now.legacyChatProfiles.find((p) => p.id === legacy.id);
          const unusable =
            legacy.kind !== "byok" ||
            !isLegacyChatEntryId(legacy.id) ||
            now.modelLibraryProviders.some(
              (x) => x.legacy_entry_id === legacy.id && x.id !== legacy.id,
            ) ||
            !same || same !== legacy || generation !== editorGenerationRef.current;
          if (unusable) {
            toast.warning(t("llm.libraryWriteFailed"));
            return;
          }
          legacyLease = acquireLegacyChatSource(legacy.id);
          if (!legacyLease) {
            // 迁移/保存/另一删除在途:不竞争,保留条目,用户可重试。
            toast.warning(t("llm.libraryWriteFailed"));
            return;
          }
          // 仅用本条 m_ 专属 key;不碰 p_ key、旧共享 llm_api_key、OAuth 或其它条目。
          try {
            await secretDelete(llmApiKeyName(legacy.id));
          } catch (error) {
            // keychain 拒绝:保留旧条目 + 可见错误(可重试),不吞错误假报删除。
            // eslint-disable-next-line no-console
            console.error("[SettingsModels] 旧条目专属 key 清理失败(条目保留,可重试):", error);
            toast.warning(t("keychainWriteFailed"));
            return;
          }
          const st = useStore.getState();
          st.setLegacyChatProfiles(st.legacyChatProfiles.filter((p) => p.id !== legacy.id));
          publishRemovedCodexModel(providerId);
        }
        clearOAuthStatus(providerId);
      } catch (error) {
        const code = String(error);
        if (agentErrorSentinel(code) === "model_provider_edit_conflict") changeIssue("conflict");
        const message = localizeProviderError(code, { id: providerId, name: draft.name });
        toast.warning(message === code ? t("llm.libraryWriteFailed") : message);
        return;
      } finally {
        releaseLegacyChatSource(legacyLease);
        end();
        savingRef.current = false;
        setSaving(false);
      }
      if (mounted.current && generation === editorGenerationRef.current) void loadEntryDraft("builtin");
      if (await loadModelLibraryIntoStore() === "failed") toast.warning(t("llm.savedReloadFailed"));
      void refreshOverview();
    };

    const save = async (): Promise<boolean> => {
      if (savingRef.current || loadingRef.current || issueRef.current || !mounted.current) return false;
      if (draft.id === "builtin") {
        const chat = draft.chat ?? DEFAULT_CHAT_SLICE;
        const builtin = builtinModelProfile(chat.thinking !== "off", clampContextMessages(chat.max_context_messages));
        upsertModelProfile(builtin);
        if (useStore.getState().activeModelId === "builtin") setActiveModel("builtin", "");
        pristineDraftRef.current = draft;
        return true;
      }
      const snapshot = editorSnapshot.current;
      const legacy = useStore.getState().legacyChatProfiles.find((p) => p.id === draft.id);
      if (!snapshot && !isNewProfile && !legacy) return false;
      const normalized = normalizeProviderDraft(draft, snapshot?.provider ?? null);
      if ("error" in normalized) {
        toast.warning(t(normalized.error === "none" ? "llm.noEndpointEnabled" : normalized.error === "invalidUrl"
          ? "llm.invalidBaseUrl" : "llm.baseUrlOrModelRequired"));
        return false;
      }
      const provider = normalized.provider;
      if (!provider.id) provider.id = snapshot?.provider.id ?? genProviderId();
      if (authKindDirtyRef.current || (!snapshot && draft.authKind === "oauth")) provider.auth_kind = draft.authKind;
      const modelIds = new Set(provider.models.map((m) => m.id));
      // 明确改名的单模型可在权威回读后继续选中。删除一行时不改选其它行。
      const renamedModel = snapshot?.provider.models.length === 1 && provider.models.length === 1 &&
        !modelIds.has(snapshot.provider.models[0].id) ? provider.models[0].id : undefined;
      const restore = [...restoreIds.current].filter((id) => modelIds.has(id));
      if (snapshot?.excluded_model_ids.some((id) => modelIds.has(id) && !restoreIds.current.has(id))) {
        toast.warning(t("agents.errors.modelRestoreRequired"));
        return false;
      }
      const keyReadUnknown = backfillPendingRef.current === draft.id && !apiKeyDirtyRef.current;
      const trimKey = draft.apiKey.trim();
      const writeKey = apiKeyDirtyRef.current || isNewProfile || !!legacy;
      const clearKey = apiKeyDirtyRef.current && !trimKey;
      const consumeLegacy = apiKeyDirtyRef.current && draft.legacyKeyFallback === true;
      const generation = editorGenerationRef.current;
      const current = () => mounted.current && generation === editorGenerationRef.current;
      // PR #203 终审修复:显式保存旧条目(= 上推)持旧 m_ 源单飞票,与 boot
      // 迁移 / 复制前移互斥(UI 层删除已被 savingRef 互斥);持票跨「写库 +
      // 摘除旧源」,finally 释放。忙时可见失败,用户可重试。
      let legacyLease: LegacyChatSourceLease | null = null;
      if (legacy) {
        legacyLease = acquireLegacyChatSource(legacy.id);
        if (!legacyLease) {
          toast.warning(t("llm.libraryWriteFailed"));
          return false;
        }
      }
      savingRef.current = true;
      setSaving(true);
      resetDiscovery();
      const end = beginModelLibraryMutation();
      const activation = captureModelActivation();
      try {
        try {
          const result = await modelLibraryUpsert(provider, snapshot ? {
            kind: "update", expected_revision: snapshot.revision, restore_model_ids: restore,
          } : { kind: "create" }, writeKey ? trimKey || null : null, clearKey);
          if (snapshot) {
            const removed = new Set(snapshot.provider.models.filter((model) => !modelIds.has(model.id)).map((model) => model.id));
            if (removed.size) publishRemovedCodexModel(provider.id, removed);
          }
          const fallback = { id: provider.id, name: provider.name || draft.name };
          for (const w of result?.warnings ?? []) toast.warning(localizeProviderError(w, fallback));
        } catch (error) {
          const code = String(error);
          if (current() && agentErrorSentinel(code) === "model_provider_edit_conflict") changeIssue("conflict");
          const message = localizeProviderError(code, { id: provider.id, name: provider.name || draft.name });
          toast.warning(message === code ? t("llm.libraryWriteFailed") : message);
          return false;
        } finally { end(); }
        if (legacy) {
          const st = useStore.getState();
          st.setLegacyChatProfiles(st.legacyChatProfiles.filter((p) => p.id !== legacy.id));
        }
        if (consumeLegacy) await secretDelete(SECRET_KEY_LLM_API_KEY).catch(() => toast.warning(t("keychainWriteFailed")));
        if (snapshot && draft.authKind !== (snapshot.provider.auth_kind ?? "api_key")) {
          clearOAuthStatus(provider.id);
          oauthRefreshTriedRef.current.delete(provider.id);
          if (draft.authKind === "oauth") void refreshOAuthStatus(provider.id);
        }
        if (current()) {
          selectedIdRef.current = provider.id;
          setSelectedId(provider.id);
          setIsNewProfile(false);
          apiKeyDirtyRef.current = false;
          authKindDirtyRef.current = false;
          restoreIds.current = new Set();
          pristineDraftRef.current = draft;
          editorSnapshot.current = undefined;
          changeIssue("saved");
        }
        const verdict = await loadModelLibraryIntoStore({ edit: {
          ...activation, providerId: provider.id, renamedModel, activate: isNewProfile || (!!legacy && activation.activeId === legacy.id),
          preserveCurrentKey: !(writeKey && trimKey) && !clearKey,
        } });
        void refreshOverview();
        void useModelUsage.getState().refreshOne(provider.id);
        if (!current()) return false;
        if (verdict !== "published") {
          toast.warning(t("llm.savedReloadFailed"));
          return true;
        }
        const saved = await modelLibraryEditorGet(provider.id).catch(() => null);
        if (!current()) return false;
        if (!saved || saved.provider.id !== provider.id) {
          toast.warning(t("llm.savedReloadFailed"));
          return true;
        }
        const next = { ...providerToDraft(saved.provider), apiKey: trimKey };
        editorSnapshot.current = saved;
        if (!keyReadUnknown) backfillPendingRef.current = null;
        pristineDraftRef.current = next;
        setDraft(next);
        changeIssue(null);
        return !keyReadUnknown;
      } finally {
        releaseLegacyChatSource(legacyLease);
        savingRef.current = false;
        if (mounted.current) setSaving(false);
      }
    };

    const reloadEditor = async () => {
      const id = selectedIdRef.current;
      const generation = editorGenerationRef.current;
      if (issueRef.current === "conflict" && isDraftDirty() &&
        !await askConfirm({ message: t("llm.reloadDiscardConfirm") })) return;
      if (!mounted.current || generation !== editorGenerationRef.current || savingRef.current) return;
      await loadModelLibraryIntoStore();
      if (!mounted.current || generation !== editorGenerationRef.current) return;
      await loadEntryDraft(id);
    };

    const editorScope = {
      id: `model-provider:${selectedId}`,
      label: t("tab.models"),
      isDirty: isDraftDirty,
      isSaving: () => savingRef.current,
      discard: () => {
        if (isNewProfile) { apiKeyDirtyRef.current = false; authKindDirtyRef.current = false; setDraft(pristineDraftRef.current); }
        else void loadEntryDraft(selectedIdRef.current);
      },
      save,
    } satisfies ScopedDraft;
    useScopedDraft(editorScope);
    useImperativeHandle(ref, () => editorScope);
    useEffect(() => {
      if (!selectedId || selectedId === "builtin" || isNewProfile || savingRef.current || issueRef.current === "saved") return;
      if (!modelLibraryProviders.some((provider) => provider.id === selectedId)) {
        // Preserve a dirty editor but invalidate its write authority when the provider vanishes.
        if (isDraftDirty()) {
          if (issueRef.current !== "conflict") changeIssue("conflict");
        } else clearMissingTarget();
      }
      // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [modelLibraryProviders, selectedId, isNewProfile]);
    useEffect(() => {
      let cancelled = false;
      if (target?.providerId) void selectEntry(target.providerId).then((selected) => {
        if (selected && !cancelled) setFocusRequest({ ...target });
      });
      return () => { cancelled = true; };
      // 仅消费新的外部目标；普通输入不重新触发导航。
      // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [target]);
    useEffect(() => {
      if (!focusRequest || loading || selectedId !== focusRequest.providerId) return;
      const frame = requestAnimationFrame(() => {
        const detail = detailRef.current;
        const row = [...detail?.querySelectorAll<HTMLElement>("[data-model-id]") ?? []]
          .find((el) => el.dataset.modelId === focusRequest.modelId);
        (row ?? detail)?.focus({ preventScroll: true });
        row?.scrollIntoView?.({ block: "nearest" });
      });
      return () => cancelAnimationFrame(frame);
    }, [focusRequest, selectedId, loading]);

    const isBuiltinDraft = draft.id === "builtin";
    const snapshot = editorSnapshot.current;
    const existingProvider = snapshot?.provider ?? null;
    const currentDiscovery = discovery?.revision === snapshot?.revision && discovery?.provider_id === draft.id ? discovery : null;
    const updateRows: NonNullable<React.ComponentProps<typeof ProviderDetail>["onPickModels"]> = (rows, restoring) => {
      if (savingRef.current || loadingRef.current || issueRef.current) return;
      if (restoring && snapshot) {
        for (const row of rows) {
          const id = draftModelId(draft, row);
          if (snapshot.excluded_model_ids.includes(id)) restoreIds.current.add(id);
        }
      }
      setDraft((current) => {
        const additions = [...current.models];
        const ids = new Set(current.models.map((row) => draftModelId(current, row)));
        for (const row of rows) {
          const id = draftModelId(current, row);
          if (!ids.has(id)) { ids.add(id); additions.push(row); }
        }
        return { ...current, models: additions };
      });
    };

    return (
      <>
        <h3>{t("llm.profiles")}</h3>
        <p className="hint">{t("llm.profilesHint")}</p>
        <div className="settings-provider-mobile">
        <select className="settings-provider-picker" data-testid="settings-profile-picker-mobile" aria-label={t("llm.profiles")}
          value={selectedId} disabled={saving} onChange={(e) => void selectEntry(e.target.value)}>
          {selectedId === "" && <option value="" disabled>{t("llm.profiles")}</option>}
          <option value="builtin">{t("llm.editingBuiltin")}</option>
          {modelLibraryProviders.map((provider) => <option key={provider.id} value={provider.id}>{provider.name}</option>)}
          {!modelLibraryProviders.some((provider) => provider.id === selectedId) && selectedId !== "builtin" && selectedId !== "" &&
            <option value={selectedId}>{draft.name}</option>}
        </select>
        <button className="ghost-btn" disabled={saving} onClick={() => void addProvider()}
          data-testid="settings-profile-add-mobile"
          aria-label={t("llm.addProvider")} title={t("llm.addProvider")}>+</button>
        </div>
        {/* 供应商分层双栏(2026-10-16 Task 12):左栏列表 + 右栏详情 */}
        <div className="settings-models-split">
          <ProviderList
            providers={modelLibraryProviders}
            overview={overview}
            agents={agents}
            usages={usages}
            activeModelId={activeModelId}
            selectedId={selectedId}
            isLoggedIn={isLoggedIn}
            paidAccess={paidAccess}
            onSelect={(id) => void selectEntry(id)}
            onAdd={() => void addProvider()}
          />
          {targetMissing ? <p className="hint" role="status">{t("navigation.targetUnavailable")}</p> :
          <div>
          {editorIssue && <div role="status" data-testid="model-editor-reload-required">
            <p>{t(editorIssue === "saved" ? "llm.savedReloadFailed" : editorIssue === "conflict" ? "agents.errors.modelEditConflict" : "llm.editorReadFailed")}</p>
            <button data-testid="model-editor-reload" type="button" onClick={() => void reloadEditor()} disabled={saving || loading}>{t("llm.editorReload")}</button>
          </div>}
          {loading ? <p role="status">{t("llm.editorLoading")}</p> : editorIssue === "load" ? null :
          <fieldset ref={detailRef} tabIndex={-1} disabled={saving || editorIssue === "saved"} className="settings-editor-fieldset">
          <ProviderDetail
            key={selectedId + ":" + (snapshot?.revision ?? "") }
            draft={draft}
            saving={saving}
            fetching={fetchingId === draft.id}
            showKey={showKey}
            modelsFetchedAt={currentDiscovery?.fetched_at ?? existingProvider?.models_fetched_at ?? null}
            modelsFetchError={fetchError ?? (currentDiscovery ? null : existingProvider?.models_fetch_error) ?? null}
            skippedSecretIds={currentDiscovery?.skipped_secret_ids}
            onlineIds={currentDiscovery?.status === "online" && !connectionChanged() ? currentDiscovery.model_ids : null}
            savedRows={pristineDraftRef.current.models}
            boundModelIds={Object.values(overview?.bindings ?? {}).flatMap((binding) =>
              binding.provider_id === draft.id && binding.model_id ? [binding.model_id] : [])}
            excludedIds={snapshot?.excluded_model_ids}
            discoveryNeedsSave={connectionChanged()}
            candidateEpoch={discoveryEpoch.current}
            onPickModels={updateRows}
            saveBlocked={!!editorIssue}
            oauthStatus={oauthStates[draft.id] ?? null}
            oauthBusy={oauthBusy}
            // start 读的是库状态:草稿脏 / 条目还没落库(含未上推的 legacy
            // 草稿)都先保存才能登录(裁决 6)。
            oauthNeedsSave={!isBuiltinDraft && (isDraftDirty() || !existingProvider)}
            existsInLibrary={!isBuiltinDraft && !!existingProvider}
            paidAccess={paidAccess}
            builtinThinkingAvailable={builtinThinkingAvailable}
            onDraftChange={(next) => {
              if (savingRef.current) return;
              const ids = new Set(next.models.map((row) => draftModelId(next, row)));
              for (const id of restoreIds.current) if (!ids.has(id)) restoreIds.current.delete(id);
              setDraft(next);
            }}
            onAuthKindChange={(kind) => {
              if (savingRef.current) return;
              // 显式切换才置脏(auth_kind 回传纪律,见 save 注释)。
              authKindDirtyRef.current = true;
              setDraft({ ...draft, authKind: kind });
            }}
            onApiKeyEdit={(value) => {
              if (savingRef.current) return;
              // R1 评审修复:手改标记 —— 在途回填的迟到落点不得覆盖
              apiKeyDirtyRef.current = true;
              setDraft({ ...draft, apiKey: value });
            }}
            onToggleShowKey={() => setShowKey(!showKey)}
            onRefreshModels={() => void discover()}
            onOAuthLogin={() => void oauthLogin(draft.id)}
            onOAuthCancel={() => void oauthCancel(draft.id)}
            onOAuthLogout={() => void oauthLogout(draft.id)}
            onSave={() => void save()}
            onDelete={() =>
              void deleteProfile(
                draft.id,
                draft.name || draft.models[0]?.id || draft.id,
              )
            }
          />
          </fieldset>}
          </div>}
        </div>
        {pickerOpen && (
          <PresetPicker onPick={pickPreset} onClose={closePicker} />
        )}
      </>
    );
  },
);
