// 2026-08-10 安全审查 Task 4:BYOK API key 持久化从 localStorage 迁到
// OS keychain(与 OAuth token 同一保护等级)。
//
// 内存态行为不变:LLM / 搜索调用仍从内存 store 拿 key(src/lib/llm.ts、
// Settings.tsx 的 searchSetConfig)。变的只是持久化位置:
//   - store.ts partialize 不再持久化 apiKey(写 "" scrub);
//   - Settings 保存时经 secret_set / secret_delete 同步 keychain;
//   - 启动(rehydrate 后)由 initSecretsFromKeychain() 从 keychain 回填
//     内存 store,并把旧 localStorage 明文一次性迁移进 keychain。
//
// Rust 侧命令 src-tauri/src/secret_tauri.rs:key 白名单
// `^[a-z0-9_]{1,64}$` + 只允许下面的白名单常量,前端无法读写任意条目。
// (2026-08-25 起 Rust 侧存储合并为单 keychain 条目的 JSON map,
// 白名单 key 是其中字段 —— 减少 macOS 按 item 授权的密码弹窗;
// 对本文件的命令 wire 无影响。)

import { invoke } from "@tauri-apps/api/core";
import i18n from "i18next";
import { useStore } from "./store";
import { profileProviderId } from "./modelLibrary";
import { showToast } from "./toast";

/**
 * 2026-08-31 W4 review 修复:keychain 读写失败此前只 console.error,BYOK
 * 用户表现为 LLM 401 却无任何 UI 线索可排查。session 内首次失败弹一次
 * toast.warning 指引(防抖:模块级 flag,后续失败仍只 console.error,
 * 不每次读都弹)。toast 文案在 settings:keychainUnavailable。
 */
let keychainUnavailableWarned = false;
function warnKeychainUnavailableOnce(): void {
  if (keychainUnavailableWarned) return;
  keychainUnavailableWarned = true;
  showToast("warning", i18n.t("settings:keychainUnavailable"));
}

/** 测试专用:重置 session 级防抖 flag(生产路径不调用;模块级 flag 在
 *  同一 vitest 文件内跨用例残留,各用例 beforeEach 里调它拿干净状态)。 */
export function __resetKeychainUnavailableWarnForTests(): void {
  keychainUnavailableWarned = false;
}

/** BYOK(openai-compatible)LLM key 的 keychain account 名。 */
export const SECRET_KEY_LLM_API_KEY = "llm_api_key";
/**
 * per-profile BYOK key(2026-08-29 模型一级公民):`llm_api_key_<profileId>`。
 * 形状规则 ^[a-z0-9_]{1,64}$ 只允许下划线(不能用点);profileId 形态
 * "m_"+8hex 天然兼容。⚠️ 与 Rust 侧 is_llm_profile_key 前缀判定一一对应。
 * 旧单 key SECRET_KEY_LLM_API_KEY 保留:迁移复制前移的回滚兜底来源。
 *
 * 2026-10-16(供应商分层 Task 11):v2 起 key 是 **provider 级**
 * (`llm_api_key_<p_id>`);Chat profile id 是 compound
 * `<provider_id>:<model_id>` —— 调用方必须先用 modelLibrary 的
 * `profileProviderId` 取 provider 段再调本函数(compound id 里的 ":"
 * 不在 key 白名单字符集内,直接拼会得到非法 key 名)。
 */
export const llmApiKeyName = (profileId: string): string =>
  `llm_api_key_${profileId}`;

/** Tavily 搜索 key 的 keychain account 名(`search_api_key_<provider>` 命名)。 */
export const SECRET_KEY_SEARCH_API_KEY_TAVILY = "search_api_key_tavily";
/**
 * IM channel(2026-08-21 Task 7/8)渠道凭据的 keychain account 名。
 * 与 Rust 白名单(src-tauri/src/secret_tauri.rs ALLOWED_SECRET_KEYS)及
 * channel_tauri.rs::secret_key_for 一一对应,改任一侧两侧都要改。
 */
export const SECRET_KEY_CHANNEL_FEISHU_APP_SECRET = "channel_feishu_app_secret";
export const SECRET_KEY_CHANNEL_WECOM_SECRET = "channel_wecom_secret";
// 2026-09-20 Slack 渠道:bot token(xoxb-…)与 app-level token(xapp-…,
// Socket Mode 连接凭证)两把钥匙,各自独立 keychain 条目;与 Rust 白名单
// (src-tauri/src/secret_tauri.rs ALLOWED_SECRET_KEYS)一一对应。
export const SECRET_KEY_CHANNEL_SLACK_BOT_TOKEN = "channel_slack_bot_token";
export const SECRET_KEY_CHANNEL_SLACK_APP_TOKEN = "channel_slack_app_token";

/**
 * 应用代理密码的 Rust 内部 keychain 键。通用 secretGet/Set/Delete 会被 Rust
 * 拒绝；Task 4 不提供 TS 读写 API，只能由 proxy command 在保存事务内访问。
 * 高级分协议槽位（proxy_http_password / proxy_https_password /
 * proxy_socks5_password）同样只在 Rust 内使用，故意不导出给前端。
 */
export const SECRET_KEY_PROXY_PASSWORD = "proxy_password";

export async function secretGet(key: string): Promise<string | null> {
  return invoke<string | null>("secret_get", { key });
}

/** 安全拒读不能按普通 Keychain 故障回落旧内存或 legacy key。 */
export function isProviderCredentialReadBlocked(error: unknown): boolean {
  return /^model_provider_(?:credential_update_incomplete|configuration_changed|endpoint_unconfirmed)(?::|$)/.test(
    String(error).replace(/^Error:\s*/, ""),
  );
}

export async function secretSet(key: string, value: string): Promise<void> {
  return invoke<void>("secret_set", { key, value });
}

export async function secretDelete(key: string): Promise<void> {
  return invoke<void>("secret_delete", { key });
}

// ── 旧 m_ Chat 源的逐 ID 单飞领用(PR #203 终审修复,2026-11-23)──────
// 未上推的旧 chat 条目(id 形态 `m_` + 8 位小写 hex)在升级窗口内同时是
// 「重试上推来源」(boot 迁移 migrateChatProfilesToLibrary / Settings 显式
// 保存)与「可删除对象」(SettingsModels.deleteProfile)。三方共用同一把
// 内存单飞领用:显式删除清理本条专属 key 时,迁移 / 保存不在同一旧源上
// 读写;复制前移(switchActiveModel / initSecretsFromKeychain 的 legacy
// 回落)也只在该旧源仍在且拿得到票时写同一槽 —— 删除已摘条目的迟到回包
// 不得复写专属 key。纯内存、同一 renderer,无跨进程语义,也不是通用锁:
// 非旧 m_ 形态一律拒绝发票,p_ 源与新写入维持既有行为。

/** 历史 chat 条目的精准 id 形态:`m_` + 8 位小写 hex(迁移铸造口径)。 */
const LEGACY_CHAT_ENTRY_ID = /^m_[0-9a-f]{8}$/;

export function isLegacyChatEntryId(id: string): boolean {
  return LEGACY_CHAT_ENTRY_ID.test(id);
}

export interface LegacyChatSourceLease {
  id: string;
  ticket: number;
}

const legacyChatSourceTickets = new Map<string, number>();
let legacyChatSourceSeq = 0;

/** 非阻塞领用:旧源空闲时拿票;忙(删除/迁移/保存在途)返回 null。
 *  调用方持票期间不得跨 await 释放,finally 里归还。 */
export function acquireLegacyChatSource(id: string): LegacyChatSourceLease | null {
  if (!isLegacyChatEntryId(id) || legacyChatSourceTickets.has(id)) return null;
  const ticket = ++legacyChatSourceSeq;
  legacyChatSourceTickets.set(id, ticket);
  return { id, ticket };
}

export function releaseLegacyChatSource(lease: LegacyChatSourceLease | null): void {
  if (!lease) return;
  // 只认当前票:过期票(已释放后又被重领)不得摘掉较新的持有者。
  if (legacyChatSourceTickets.get(lease.id) === lease.ticket) {
    legacyChatSourceTickets.delete(lease.id);
  }
}

/** legacy 回落的复制前移写(旧单 key `llm_api_key` → per-profile 槽)。
 *  PR #203:目标槽是旧 m_ 槽时,旧源须仍在(legacyChatProfiles 未摘)且
 *  拿得到单飞票才持票写 —— 显式删除持票期间跳过(best-effort,下一切换 /
 *  启动重试),删除已摘条目的迟到回包不得复写专属 key。非旧 m_ 槽(新 p_
 *  provider 的 key)维持既有直写行为,不经本闸。 */
export async function copyIntoLegacySlot(
  slotId: string,
  keyName: string,
  value: string,
): Promise<void> {
  if (!isLegacyChatEntryId(slotId)) {
    await secretSet(keyName, value);
    return;
  }
  if (!useStore.getState().legacyChatProfiles.some((x) => x.id === slotId)) return;
  const lease = acquireLegacyChatSource(slotId);
  if (!lease) return;
  try {
    await secretSet(keyName, value);
  } finally {
    releaseLegacyChatSource(lease);
  }
}

/**
 * 启动时(rehydrate 后)调用一次(App.tsx boot effect):
 *
 * 1) 一次性迁移:rehydrate 把旧 persisted JSON(v29 及以前)里的明文
 *    apiKey 带进了内存 —— 先 secret_set 迁进 keychain,成功后清空内存
 *    对象中的残留,set 触发 persist 重写把 localStorage scrub 掉。
 *    幂等:清掉后内存 apiKey 为 "",后续启动不会再进迁移分支。
 *    keychain 写失败时【不清内存】:本次会话仍可用。注意没有"下次启动
 *    重试"—— persist version bump(v29→v30)时 zustand 在 rehydrate 后
 *    立即用新 partialize 重写 localStorage(scrub 发生在模块加载、早于
 *    本函数),迁移一旦失败,下次启动 persisted JSON 里已无明文;quit 后
 *    需在 Settings 重填(重填即重新写入 keychain)。
 * 2) keychain → 内存回填:正常启动(partialize 已 scrub,内存 apiKey 为
 *    "")从 keychain 读回,LLM / Tavily 调用行为与旧版一致。迁移写失败
 *    的 key 跳过回填 —— 否则读回的旧值会覆盖内存中较新的迁移值(读写
 *    ACL 不对称边角)。v39 起 llm key 走 active byok profile 的
 *    per-profile key(llmApiKeyName),缺失时从旧单 key 复制前移
 *    (R2 评审修复 2026-08-29:仅限带 legacyKeyFallback 的迁移派生
 *    profile,新建 profile 不回落);active 是 builtin 时不回填 llm key。
 *
 * keychain 整体不可用(极罕见)时降级不阻塞 boot;内存里 rehydrate 出的
 * 旧值仍可支撑本次会话。2026-08-31 W4:失败不再只 console.error ——
 * 各 catch 分支调 warnKeychainUnavailableOnce() 弹一次 session 级 toast
 * (防抖),给 BYOK 用户一个可排查的 UI 信号。
 */
export async function initSecretsFromKeychain(): Promise<void> {
  const st = useStore.getState();
  // v39(2026-08-29 模型一级公民):llm key 归属 active byok profile 的
  // per-profile key;active 是 builtin 时 LLM 不需要 key(不回填,切走时
  // 由 modelProfiles.ts::switchActiveModel 现读)。
  // 2026-10-16(Task 11):profile id 是 compound `<provider_id>:<model_id>`,
  // keychain key 是 provider 级 —— 取 provider 段(旧式裸 id 原样兼容)。
  const activeProfile = st.modelProfiles.find((p) => p.id === st.activeModelId);
  const activeByokKey =
    activeProfile?.kind === "byok"
      ? llmApiKeyName(profileProviderId(activeProfile.id))
      : null;
  // 回填写落的代际锚点(R1 评审修复,见下方回填段):await 窗口内 active
  // 可能已切走,写 llm 快照前用它复查。
  const activeByokProfileId =
    activeProfile?.kind === "byok" ? activeProfile.id : null;
  // R2 评审修复(2026-08-29):legacy `llm_api_key` 回落/复制前移只服务
  // 带 legacyKeyFallback 标记的迁移派生 profile —— 新建 profile 不回落
  // (旧 key 不得绑到无关 endpoint);显式删除的 key 也不再被 legacy 复活。
  const legacyFallbackOk =
    activeProfile?.kind === "byok" && activeProfile.legacyKeyFallback === true;

  // 1) 一次性迁移(仅在迁移成功后才清内存,见函数注释)
  // review 修复(Round 2):记下 secret_set 失败的 key —— 读写 ACL 不对称
  // (写被拒、读放行)时,下面回填阶段的 secret_get 读到的是 keychain 里的
  // 旧值,不跳过就会用旧值覆盖内存中较新的迁移值。
  const migrateWriteFailed = new Set<string>();
  let llmMigrated = false;
  if (st.llm.apiKey) {
    // v39:写到 per-profile key(active byok);无 active byok profile 的
    // 极端残留(旧 payload 明文 + 用户从未建过 byok)仍写旧单 key。
    const target = activeByokKey ?? SECRET_KEY_LLM_API_KEY;
    try {
      await secretSet(target, st.llm.apiKey);
      llmMigrated = true;
    } catch (e) {
      migrateWriteFailed.add(target);
      // eslint-disable-next-line no-console
      console.error("[secrets] llm api key 迁移 keychain 失败,本次保留内存态:", e);
      warnKeychainUnavailableOnce();
    }
  }
  const legacyTavily = st.searchProviders.find((p) => p.provider === "tavily");
  let searchMigrated = false;
  if (legacyTavily?.apiKey) {
    try {
      await secretSet(SECRET_KEY_SEARCH_API_KEY_TAVILY, legacyTavily.apiKey);
      searchMigrated = true;
    } catch (e) {
      migrateWriteFailed.add(SECRET_KEY_SEARCH_API_KEY_TAVILY);
      // eslint-disable-next-line no-console
      console.error("[secrets] search_api_key_tavily 迁移 keychain 失败,本次保留内存态:", e);
      warnKeychainUnavailableOnce();
    }
  }
  if (llmMigrated) {
    useStore.getState().setLLMConfig({ apiKey: "" });
  }
  if (searchMigrated) {
    const cur = useStore.getState();
    cur.setSearchProviders(
      cur.searchProviders.map((p) =>
        p.provider === "tavily" ? { ...p, apiKey: "" } : p,
      ),
    );
  }

  // 2) keychain → 内存回填(迁移刚写入的值也会经此路径回到内存;
  //    迁移写失败的 key 跳过回填,保留内存中较新的值,见上方注释)
  //
  // 复审修复(2026-08-16):读取用 allSettled / try-catch 逐条收,任一条
  // reject 不影响其它 key —— 旧实现 Promise.all 整体 return,迁移已成功
  // (内存已清空)时另一条 key 读失败会让本会话 LLM key 丢失(写入成功 +
  // 读回失败的窗口,keychain 有值但内存为空,BYOK 用户 401 且无重试路径)。
  if (activeByokKey) {
    // v39:per-profile key 优先;缺失时读旧单 key 复制前移(保留旧 key
    // 做回滚兜底,下版本退役)。复制写失败不阻断回填(内存用旧值,下次
    // 启动重试复制)。
    // R2 评审修复(2026-08-29):legacy 读取只在 legacyFallbackOk(迁移
    // 派生 profile)时发起;无标记 profile 不读旧单 key,自然无回落、
    // 无复制前移。
    const results = await Promise.allSettled([
      secretGet(activeByokKey),
      legacyFallbackOk
        ? secretGet(SECRET_KEY_LLM_API_KEY)
        : Promise.resolve(null),
    ]);
    for (const r of results) {
      if (r.status === "rejected") {
        // review R2 W4:单条 entry 损坏/读失败 ≠ 钥匙串整体不可用,
        // 只记 console,不弹「系统钥匙串不可用」整体文案(会误导用户
        // 重填所有密钥)。整体不可用由下方迁移写失败等路径弹 toast。
        // eslint-disable-next-line no-console
        console.error("[secrets] keychain 读取失败(单条):", r.reason);
      }
    }
    const profileKey =
      results[0].status === "fulfilled" ? results[0].value : null;
    const legacyKey =
      results[1].status === "fulfilled" ? results[1].value : null;
    const blocked = results[0].status === "rejected" && isProviderCredentialReadBlocked(results[0].reason);
    if (blocked && useStore.getState().activeModelId === activeByokProfileId) {
      useStore.getState().setLLMConfig({ apiKey: "" });
    }
    const effective = blocked ? null : profileKey ?? legacyKey;
    if (effective && !migrateWriteFailed.has(activeByokKey)) {
      // R1 评审修复(2026-08-29):await 窗口内用户可能已切走 active 模型
      // (顶栏切换 / switchActiveModel)—— 把旧 profile 的 key 写进 llm
      // 快照会污染新 active 的配置。写前复查 activeModelId 仍是捕获时的
      // profile;切走则丢弃本次回填(新 active 的 key 由切换路径现读)。
      if (useStore.getState().activeModelId === activeByokProfileId) {
        useStore.getState().setLLMConfig({ apiKey: effective });
      }
      if (!profileKey && legacyKey) {
        // PR #203 终审修复:复制前移写旧 m_ 槽与显式删除/迁移/保存互斥 —
        // 旧源已摘或持票在途时跳过(best-effort,下次启动重试);非旧 m_ 槽
        // (新 p_ provider 的 key)维持既有直写行为。
        try {
          await copyIntoLegacySlot(
            activeByokProfileId ? profileProviderId(activeByokProfileId) : "",
            activeByokKey,
            legacyKey,
          );
        } catch (e) {
          // eslint-disable-next-line no-console
          console.error("[secrets] llm key 复制前移失败(下次启动重试):", e);
          warnKeychainUnavailableOnce();
        }
      }
    }
  }
  // tavily 回填(独立读取,单条失败不影响 llm)
  let tavilyKey: string | null = null;
  try {
    tavilyKey = await secretGet(SECRET_KEY_SEARCH_API_KEY_TAVILY);
  } catch (e) {
    // review R2 W4:单条读失败只记 console(同上,不弹整体不可用文案)。
    // eslint-disable-next-line no-console
    console.error("[secrets] keychain 读取失败(单条):", e);
  }
  if (tavilyKey && !migrateWriteFailed.has(SECRET_KEY_SEARCH_API_KEY_TAVILY)) {
    const cur = useStore.getState();
    const existing = cur.searchProviders.find((p) => p.provider === "tavily");
    if (existing) {
      cur.setSearchProviders(
        cur.searchProviders.map((p) =>
          p.provider === "tavily" ? { ...p, apiKey: tavilyKey } : p,
        ),
      );
    } else {
      // keychain 有 key 但内存无条目(异常状态):补一条默认关闭开关的
      // 条目保住 key,开关等用户下次在 Settings 里确认。
      cur.setSearchProviders([
        ...cur.searchProviders,
        {
          provider: "tavily",
          apiKey: tavilyKey,
          searchEnabled: false,
          extractEnabled: false,
        },
      ]);
    }
  }
}
