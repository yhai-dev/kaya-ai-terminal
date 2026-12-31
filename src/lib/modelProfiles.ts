import { providerCatalogContracts } from "./providerCatalog";
import { subscribeLoginChange } from "./auth";
import { codexModelConfigurationChanged, switchChatModel } from "./codexRuntime";
// 2026-08-29 模型一级公民(spec 2026-08-28-model-profiles-design):
// 模型切换助手。store 的 setActiveModel 是同步纯投影;keychain 读取是
// async,由本模块串起来 —— store 不反向依赖 secrets.ts(循环 import 隔离)。

import {
  builtinModelProfile,
  useStore,
  type ModelProfile,
} from "./store";
import {
  modelLibraryEditorGet,
  modelLibraryList,
  modelLibraryUpsert,
  profileProviderId,
  profileToChatEndpoint,
  profileToProvider,
  providersToProfiles,
} from "./modelLibrary";
import {
  llmApiKeyName,
  secretGet,
  isProviderCredentialReadBlocked,
  SECRET_KEY_LLM_API_KEY,
  acquireLegacyChatSource,
  copyIntoLegacySlot,
  releaseLegacyChatSource,
} from "./secrets";

/**
 * R2 评审修复(2026-08-29 Minor-1):并发切换代际闸。两次快速切换 A→B
 * 的 keychain await 窗口交错,若 A 的读取后落地,旧实现会用 A 的投影
 * 覆盖 B —— 每次进入 ++switchGen,await 完比对,过期落点作废(后进者赢)。
 */
let switchGen = 0;
// 手动选择和模型库激活都使用相同的登录代际，覆盖读钥匙串及等待宿主的整个窗口。
subscribeLoginChange(invalidateInFlightSwitches);

/**
 * 切换当前生效模型:byok 先读 per-profile keychain key,再同步投影进
 * llm 快照。返回目标 profile 供调用方 toast;id 未知 / 已是 active /
 * 代际过期(有更新的切换在后)/ 目标已在 await 窗口内被删除 返回
 * null(调用方据此不弹 toast)。
 * keychain 失败降级空 key 切换 —— 与
 * initSecretsFromKeychain 的「内存态可支撑本次会话」语义一致。
 *
 * R1 评审修复(2026-08-29):per-profile key 缺失时回落旧单 key
 * `llm_api_key` —— standby byok profile 场景(v39 迁移派生 but
 * initSecretsFromKeychain 的复制前移只覆盖当时的 active),不回落会
 * 空 key 切换、401 到下次重启。命中即复制前移(保留旧 key 做回滚
 * 兜底,与 initSecretsFromKeychain 同语义);复制写失败不阻断切换。
 *
 * R2 评审修复(2026-08-29):回落收敛到带 legacyKeyFallback 标记的
 * profile(仅 v39 迁移派生条目)—— 新建 profile 不回落,否则旧 key
 * 会被绑到无关 endpoint 并经复制前移持久化;用户显式改/清 key 后
 * 标记摘除 + legacy 单 key 删除(Settings save),显式删除不再复活。
 *
 * 2026-10-16(供应商分层 Task 11):profile id 编码 `<provider_id>:<model_id>`,
 * keychain key 是 provider 级(`llm_api_key_<p_id>`)—— 取 provider 段
 * (profileProviderId);旧式裸 id(m_…,未上推的 legacy profile)原样兼容。
 */
export async function switchActiveModel(
  id: string,
): Promise<ModelProfile | null> {
  const s = useStore.getState();
  const p = s.modelProfiles.find((x) => x.id === id);
  // R2 复审修复(2026-08-29 Minor B):no-op 点击(未知 id / 已是 active)
  // 在代际递增【之前】返回 —— 否则在途切换的 keychain await 窗口里一次
  // no-op 点击就 bump 代际,把在途切换的完成落点静默作废(用户先前的
  // 有效点击丢失,且无 toast)。只有真实发起的切换才消耗代际。
  if (!p || (s.activeModelId === id && s.removedChatModelId !== id)) return null;
  const gen = ++switchGen;
  // 选择模型时就固定会话和路由。读钥匙串或准备切换期间的往返变化也要取消。
  let invalidated = false;
  const unsubscribeStore = useStore.subscribe((next, prev) => {
    if (next.chatSessionId !== prev.chatSessionId || next.currentConversationId !== prev.currentConversationId ||
        next.chatWorkspace !== prev.chatWorkspace || next.llmStreaming !== prev.llmStreaming ||
        next.compactInProgress !== prev.compactInProgress ||
        codexModelConfigurationChanged(prev, next) || codexModelConfigurationChanged(prev, next, id)) {
      invalidated = true;
    }
  });
  const isCurrent = () => !invalidated && gen === switchGen && useStore.getState().modelProfiles.some((x) => x.id === id);
  try {
    return await switchSelectedModel(p, isCurrent);
  } finally {
    unsubscribeStore();
  }
}

/**
 * 切换到内置模型或在内建子模型之间切换（含 `""` = 跟随默认）：
 * - 跨供应商（BYOK → 内置）：走完整交接（`carry_summary`）并原子提交 `activeModelId` + `builtinChatModel`；
 * - 同供应商（内置 A → 内置 B / 跟随默认）：走 `validate_only` 校验并原子解绑旧会话 + 更新 `builtinChatModel`；
 * - 仅在已在内置、未被标记移除且子模型 id 一致时返回 `false`（no-op）。
 */
export async function switchBuiltinModel(
  targetBuiltinModelId: string,
): Promise<boolean> {
  const normalized = targetBuiltinModelId.trim();
  const s = useStore.getState();
  const p =
    s.modelProfiles.find((x) => x.kind === "builtin") ?? builtinModelProfile();
  if (
    s.activeModelId === p.id &&
    s.removedChatModelId !== p.id &&
    s.builtinChatModel === normalized
  ) {
    return false;
  }
  const gen = ++switchGen;
  let invalidated = false;
  const unsubscribeStore = useStore.subscribe((next, prev) => {
    if (
      next.chatSessionId !== prev.chatSessionId ||
      next.currentConversationId !== prev.currentConversationId ||
      next.chatWorkspace !== prev.chatWorkspace ||
      next.llmStreaming !== prev.llmStreaming ||
      next.compactInProgress !== prev.compactInProgress ||
      codexModelConfigurationChanged(prev, next) ||
      codexModelConfigurationChanged(prev, next, p.id)
    ) {
      invalidated = true;
    }
  });
  const isCurrent = () => !invalidated && gen === switchGen;
  try {
    const result = await switchChatModel(p, "", isCurrent, {
      builtinModelId: normalized,
    });
    if (!result.ok) {
      if (!isCurrent()) return false;
      const reason = result.reasonCode ?? "switch_failed";
      throw new Error(
        /^(?:gateway_owner_blocked|codex_runtime):/i.test(reason)
          ? reason
          : `codex_runtime:${reason}`,
      );
    }
    return true;
  } finally {
    unsubscribeStore();
  }
}

async function switchSelectedModel(p: ModelProfile, isCurrent: () => boolean): Promise<ModelProfile | null> {
  let apiKey = "";
  if (p.kind === "byok") {
    const keyName = llmApiKeyName(profileProviderId(p.id));
    try {
      apiKey = (await secretGet(keyName)) ?? "";
      if (!isCurrent()) return null;
      if (!apiKey && p.legacyKeyFallback === true) {
        const legacy = await secretGet(SECRET_KEY_LLM_API_KEY);
        if (!isCurrent()) return null;
        if (legacy) {
          apiKey = legacy;
          try {
            // PR #203 终审修复:复制前移写旧 m_ 槽前,旧源须仍在且拿得到
            // 单飞票(显式删除/迁移/保存持票期间跳过,下一切换重试);非旧
            // m_ 槽(新 p_ provider 的 key)维持既有直写行为。
            await copyIntoLegacySlot(profileProviderId(p.id), keyName, legacy);
          } catch (e) {
            // eslint-disable-next-line no-console
            console.error("[modelProfiles] legacy key 复制前移失败(下次切换重试):", e);
          }
        }
      }
    } catch (e) {
      // eslint-disable-next-line no-console
      console.error("[modelProfiles] keychain 读取失败,按空 key 切换:", e);
    }
  }
  if (!isCurrent()) return null;
  const result = await switchChatModel(p, apiKey, isCurrent);
  if (!result.ok) {
    if (!isCurrent()) return null;
    const reason = result.reasonCode ?? "switch_failed";
    throw new Error(
      /^(?:gateway_owner_blocked|codex_runtime):/i.test(reason)
        ? reason
        : `codex_runtime:${reason}`,
    );
  }
  return p;
}

/**
 * R3 评审修复(2026-08-29 Minor-2):Settings 保存写了某 byok profile 的
 * keychain key 时,在途切换 await 到的旧值已过期 —— 作废之(bump
 * switchGen,在途切换完成时按代际闸返回 null、不投影);用户重新点击
 * 即触发新鲜读取拿到新值(no-op 守卫不拦:目标从未被激活,
 * activeModelId !== id)。
 */
export function invalidateInFlightSwitches(): void {
  ++switchGen;
}

/** 列表/Toast 显示名:builtin 走 i18n 标签;byok 空 name 回落 model。
 *  2026-10-16(供应商分层 Task 13):v2 投影的 byok name 是 provider 名
 *  (同一 provider 的多模型共享),只显示 name 区分不出模型 —— 带模型 id
 *  (与 Rust `provider_model_display` 的「provider 名 (模型 id)」同口径);
 *  name 缺省或恰等于 model(旧式单模型 profile)时不重复。 */
export function profileDisplayName(
  p: ModelProfile,
  builtinLabel: string,
): string {
  if (p.kind === "builtin") return builtinLabel;
  if (!p.name || p.name === p.model) return p.name || p.model;
  return `${p.name} (${p.model})`;
}

let readSequence = 0;
let mutationGeneration = 0;
let mutationsInFlight = 0;

export function beginModelLibraryMutation(): () => void {
  ++mutationGeneration;
  ++mutationsInFlight;
  invalidateInFlightSwitches();
  let ended = false;
  return () => {
    if (ended) return;
    ended = true;
    --mutationsInFlight;
  };
}

export type ModelLibraryReadResult = "published" | "superseded" | "failed";
export function captureModelActivation() {
  return { activeId: useStore.getState().activeModelId, switchEpoch: switchGen };
}

/** 经已提交的显式删除发布状态。回读暂缺或失败均不推断删除。 */
export function publishRemovedCodexModel(providerId: string, removedModelIds?: ReadonlySet<string>): void {
  const st = useStore.getState();
  const id = st.activeModelId;
  if (profileProviderId(id) !== providerId) return;
  if (removedModelIds && !removedModelIds.has(id.slice(providerId.length + 1))) return;
  // 提交已删除的候选立即从镜像摘除。只有之后的权威 List 才能重新发布。
  const isRemoved = (modelId: string) => !removedModelIds || removedModelIds.has(modelId);
  useStore.setState({
    removedChatModelId: id,
    llm: { ...st.llm, apiKey: "" },
    modelProfiles: st.modelProfiles.filter((profile) =>
      profileProviderId(profile.id) !== providerId || !isRemoved(profile.model)),
    modelLibraryProviders: st.modelLibraryProviders.flatMap((provider) => {
      if (provider.id !== providerId) return [provider];
      if (!removedModelIds) return [];
      return [{ ...provider, models: provider.models.filter((model) => !isRemoved(model.id)) }];
    }),
  });
}

type ReadOptions = {
  edit?: ReturnType<typeof captureModelActivation> & { providerId: string; activate: boolean; preserveCurrentKey: boolean; renamedModel?: string };
  preserveConversation?: boolean;
};

/** 全量镜像只接受权威 List；所有 await 前后都核对读取票。 */
export async function loadModelLibraryIntoStore({ edit, preserveConversation = false }: ReadOptions = {}): Promise<ModelLibraryReadResult> {
  const ticket = ++readSequence;
  const generation = mutationGeneration;
  const current = () => readSequence === ticket && mutationGeneration === generation && mutationsInFlight === 0;
  if (!current()) return "superseded";
  try {
    const providers = await modelLibraryList();
    if (!current()) return "superseded";
    if (!Array.isArray(providers)) return "failed";
    await providerCatalogContracts().catch(() => undefined);
    if (!current()) return "superseded";
    const st = useStore.getState();
    const activeId = st.activeModelId;
    const activeSwitch = switchGen;
    const b = st.builtinModelSettings;
    const builtin = b ? builtinModelProfile(b.thinking, b.maxContextMessages) : builtinModelProfile();
    const pendingLegacy = st.legacyChatProfiles.filter((p) => !providers.some((x) => x.legacy_entry_id === p.id));
    const profiles = [builtin, ...providersToProfiles(providers), ...pendingLegacy];
    const edited = edit && edit.activeId === activeId && edit.switchEpoch === activeSwitch;
    const renamed = edited && edit.renamedModel && profileProviderId(activeId) === edit.providerId
      ? profiles.find((profile) => profile.id === `${edit.providerId}:${edit.renamedModel}`) : undefined;
    if (st.removedChatModelId === activeId && !renamed) {
      st.setModelLibrary([...providers, ...pendingLegacy.map(profileToProvider)], profiles);
      return "published";
    }
    let target = renamed ?? profiles.find((p) => p.id === activeId);
    let updateActive = !target;
    const migrated = !target && providers.find((p) => p.legacy_entry_id === activeId);
    if (migrated) {
      const prior = st.legacyChatProfiles.find((p) => p.id === activeId);
      const priorModel = prior?.model ?? st.llm.model;
      target = profiles.find((p) => profileProviderId(p.id) === migrated.id && p.model === priorModel);
    } else if (edited && (edit.activate || profileProviderId(activeId) === edit.providerId)) {
      updateActive = true;
      if (edit.activate || !target) {
        target = profiles.find((p) => p.kind === "byok" && profileProviderId(p.id) === edit.providerId) ?? target;
      }
    }
    const healingLegacy = !!migrated && !!target;
    if (!target) {
      target ??= builtin;
      updateActive = false;
    }
    let apiKey = "";
    if (updateActive && target.kind === "byok") {
      const providerId = profileProviderId(target.id);
      const preserveKey = !edited || edit.providerId !== providerId || edit.preserveCurrentKey;
      let blocked = false;
      try {
        apiKey = (await secretGet(llmApiKeyName(providerId))) ?? "";
      } catch (error) {
        blocked = isProviderCredentialReadBlocked(error);
        // 未写入新凭据的普通编辑，在锁匙串不可读时保留原 active 值。
        if (!blocked && target.id === activeId && preserveKey) apiKey = st.llm.apiKey;
      }
      if (healingLegacy && !apiKey && !blocked && preserveKey) apiKey = st.llm.apiKey;
    }
    if (!current()) return "superseded";
    const now = useStore.getState();
    now.setModelLibrary([...providers, ...pendingLegacy.map(profileToProvider)], profiles);
    if (current() && now.activeModelId === activeId && useStore.getState().activeModelId === activeId && switchGen === activeSwitch) {
      if (updateActive && target.id !== activeId) {
        const activeStillCurrent = () => current() && switchGen === activeSwitch && useStore.getState().activeModelId === activeId;
        const healDuringBoot = healingLegacy && preserveConversation;
        const projectMigratedModel = (): ModelLibraryReadResult => {
          const live = useStore.getState();
          const oldModel = live.legacyChatProfiles.find((profile) => profile.id === activeId)?.model ?? live.llm.model;
          if (!activeStillCurrent() ||
              live.chatSessionId !== now.chatSessionId ||
              live.currentConversationId !== now.currentConversationId ||
              target.model !== oldModel ||
              !live.modelLibraryProviders.some((provider) =>
                provider.id === profileProviderId(target.id) && provider.legacy_entry_id === activeId)) {
            return "superseded";
          }
          // 同源 ID 投影沿用当前会话、恢复票和待交接状态。
          live.setActiveModel(target.id, apiKey);
          return useStore.getState().activeModelId === target.id ? "published" : "superseded";
        };
        // 空会话保存设置只更新本地投影，不能要求先安装 CLI 或已经启动网关。
        if (!now.currentConversationId && !now.llmStreaming && !now.compactInProgress) {
          if (!activeStillCurrent()) return "superseded";
          now.setActiveModel(target.id, apiKey);
          return useStore.getState().activeModelId === target.id ? "published" : "superseded";
        }
        // 启动恢复时仅在账号模型库确认同一来源和同一模型 ID 后修正本地 ID。
        // 恢复显示不发起模型切换，不创建第二个线程。
        if (healDuringBoot) return projectMigratedModel();
        const switched = await switchChatModel(target, apiKey, activeStillCurrent, {
          preserveConversation: healingLegacy || preserveConversation,
        });
        if (!switched.ok) return activeStillCurrent() ? "failed" : "superseded";
      } else if (updateActive) {
        now.setActiveModel(target.id, apiKey);
      }
    }
    return "published";
  } catch {
    return current() ? "failed" : "superseded";
  }
}

/** 逐条消费旧来源；已采用的条目只补缺失切片，不重建用户删除的模型。 */
export async function migrateChatProfilesToLibrary(): Promise<void> {
  const st = useStore.getState();
  if (st.modelLibrarySynced) return;
  const legacy = st.legacyChatProfiles.filter((p) => p.kind === "byok");
  const stillPending = (id: string) => useStore.getState().legacyChatProfiles.some((p) => p.id === id);
  const consume = (id: string) => {
    const now = useStore.getState();
    now.setLegacyChatProfiles(now.legacyChatProfiles.filter((p) => p.id !== id));
  };
  try {
    if (legacy.length) {
      const providers = await modelLibraryList();
      if (!Array.isArray(providers)) return;
      for (const p of legacy) {
        if (!stillPending(p.id)) continue;
        // PR #203 终审修复:旧 m_ 源单飞票跨本条「读 key + 写库」全程 —
        // 显式删除/保存持票期间不竞争:本条不消费、保留到下次启动重试。
        const lease = acquireLegacyChatSource(p.id);
        if (!lease) continue;
        try {
          const known = providers.find((row) => row.legacy_entry_id === p.id);
          if (known) {
            const { provider, revision } = await modelLibraryEditorGet(known.id);
            if (!stillPending(p.id)) continue;
            if (provider.legacy_entry_id !== p.id) continue;
            if (!provider.chat && provider.models.some((model) => model.id === p.model)) {
              const end = beginModelLibraryMutation();
              try {
                await modelLibraryUpsert({ ...provider, chat: profileToChatEndpoint(p) },
                  { kind: "update", expected_revision: revision, restore_model_ids: [] });
              } finally { end(); }
            }
          } else {
            const ownKey = (await secretGet(llmApiKeyName(p.id))) ?? null;
            const apiKey = ownKey ?? (p.legacyKeyFallback ? await secretGet(SECRET_KEY_LLM_API_KEY) : null);
            if (!stillPending(p.id)) continue;
            const end = beginModelLibraryMutation();
            try { await modelLibraryUpsert({ ...profileToProvider(p), id: "" }, { kind: "create" }, apiKey); }
            finally { end(); }
          }
          consume(p.id);
        } finally {
          releaseLegacyChatSource(lease);
        }
      }
    }
    if (!useStore.getState().legacyChatProfiles.some((p) => p.kind === "byok")) st.setModelLibrarySynced(true);
  } catch {
    // 保留尚未消费的来源，下一次启动重试。
  }
}
