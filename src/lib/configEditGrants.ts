import { ResumeGenerations, type ResumeGeneration } from "./resumeGenerations";
// P2-F1(2026-08-17):agent_config edit 授权的前端卡片流,与
// controlGrants.ts(terminal_write)同一范式 —— 授权的真相源在 Rust 侧
// ConfigEditGrantStore(agent_config 工具校验用),这里只管卡片与回写。
// 差异:授权绑定 (conversation_id, agent_id) 而非 (tab, agent, pid),
// 因此没有角标/撤销镜像 —— 只有卡片。
//
// 卡片是 UI-only 消息(结构性不进 LLM context,同 grantRequest 卡片),
// 随会话持久化;rehydrate 时 pending 一律翻 expired(messagesPersist.ts)。
import i18n from "i18next";
import { useStore } from "./store";
import { agentConfigEditRespond } from "./tauri";
import { hasUsableChatCredential } from "./modelStatus";
import { isSelfInducedStreamingReset } from "./streamingReset";
import { toast } from "./toast";

/** `${conversation_id}:${agent_id}` → 未决授权请求(Rust 侧仍在等
 *  agent_config_edit_respond 的卡片)。 */
const pendingRequests = new Map<
  string,
  { msgId: string; conversation_id: string; agent_id: string; path: string; keys: string[] }
>();

function keyOf(conversationId: string, agentId: string): string {
  // 键内分隔符:2026-10-24 起显式加 "|" —— 旧写法直接拼接
  // `${conv}${agent}`,不同 (conv, agent) 对可能撞同一个键(conv "c_abc" +
  // agent "code" vs conv "c_ab" + agent "ccode"),而 deferred 登记表的键
  // 就是这个串:撞键会让一个 agent 的补发清掉/覆盖另一个 agent 的登记。
  // 本表的键是模块内私有的(不落盘、不进 wire),改格式零兼容负担。
  return `${conversationId}|${agentId}`;
}

/** 已批准但因回合在途被推迟的补回合登记(2026-10-23 #129,item 96)。
 *
 *  与 controlGrants.ts 的 deferredResumes 同源同因:授权卡在回合流式收尾
 *  窗口就可点击,旧实现此刻直接跳过补回合(`if (!st2.llmStreaming)`),而
 *  在途回合通常说完「请授权」就结束,没有下一次 agent_config 调用会「自然
 *  吃到新授权」—— 授权只写进了 Rust 侧 ConfigEditGrantStore、编辑永久丢失,
 *  卡片却照样翻「granted」。改为登记后由 llmStreaming true→false 沿补发。
 *
 *  刻意**不复用** controlGrants 的实现:两者的锚点(会话 vs 会话+agent)、
 *  闸序(terminal 补发要查目标 pane 存活 / coding 模式,配置编辑不需要)与
 *  文案都不同,抽公共层会让两边都长满可选参数;此处状态机很小,独立一份
 *  更好读。语义改动务必两边同步(尤其 TTL 与自造沿过滤)。
 *
 *  清除路径:① 补发落地成功;② 会话切换(chatSessionId 变);③ 用户拒绝该
 *  (conversation, agent) 的新卡(尊重显式拒绝);④ 超过 expiresAt;
 *  ⑤ 立即补发前清同 key 的旧登记(2026-10-24 review 阻塞:本条已经立即
 *  补发,残留条目会在下一个沿再补一轮 → 同一 (conv, agent) 两条补发)。
 *  ②③④ 都给可见提示(用户已被承诺「回合结束后自动继续」);⑤ 不提示 ——
 *  旧承诺被本条立即补发当场兑现。 */
const deferredResumes = new Map<
  string,
  {
    agent_id: string;
    conversationId: string;
    path: string;
    busyRetries: number;
    /** 截止时间戳(ms),登记时恒设:首次等待 30 分钟(兜在途回合挂死),
     *  busy 重试链 5 分钟(不拿陈旧上下文补发)。 */
    expiresAt: number;
  }
>();
// 与 controlGrants 同口径:key 级代际使撤销 / 拒绝 / 新批准前的旧回调失效。
const deferredResumeGenerations = new ResumeGenerations((key) => deferredResumes.has(key));
/** 首次等待的宽松上限(与 controlGrants.ts 同值同理由)。 */
const DEFERRED_RESUME_MAX_WAIT_MS = 30 * 60 * 1000;
/** busy 重试链的存活上限。 */
const DEFERRED_RESUME_TTL_MS = 5 * 60 * 1000;
/** busy 重试上限(同 controlGrants:每个沿至多推进一格)。 */
const MAX_DEFERRED_BUSY_RETRIES = 3;

/** LLM 事件入口:agent_config_edit_requested → append 授权卡片消息。 */
export async function handleConfigEditRequest(evt: {
  conversation_id: string;
  agent_id: string;
  path: string;
  keys: string[];
}): Promise<void> {
  const st = useStore.getState();
  // 同 (conversation, agent) 的旧 pending 卡片翻 superseded —— 旧卡对应的
  // 是上一个 patch,允许它没有任何意义(Rust 侧每张卡只对应一次请求);
  // 且 respondConfigEditRequest 对非 pending 是 no-op,点旧卡不会误授权。
  for (const m of st.messages) {
    if (
      m.configEditRequest?.status === "pending" &&
      m.configEditRequest.conversation_id === evt.conversation_id &&
      m.configEditRequest.agent_id === evt.agent_id
    ) {
      st.updateMessage(m.id, {
        configEditRequest: { ...m.configEditRequest, status: "superseded" },
      });
    }
  }
  const msgId = st.pushMessage({
    role: "assistant",
    content: "",
    configEditRequest: {
      conversation_id: evt.conversation_id,
      agent_id: evt.agent_id,
      path: evt.path,
      keys: evt.keys,
      status: "pending",
    },
  });
  pendingRequests.set(keyOf(evt.conversation_id, evt.agent_id), {
    msgId,
    conversation_id: evt.conversation_id,
    agent_id: evt.agent_id,
    path: evt.path,
    keys: evt.keys,
  });
}

/** 卡片按钮入口:允许/拒绝。非 pending 卡片 no-op(重复点击/过期/被取代)。 */
export async function respondConfigEditRequest(messageId: string, allow: boolean): Promise<void> {
  const card = useStore.getState().messages.find((m) => m.id === messageId)?.configEditRequest;
  if (!card) return;
  return deferredResumeGenerations.track(keyOf(card.conversation_id, card.agent_id), () => respondConfigEditRequestInner(messageId, allow));
}
async function respondConfigEditRequestInner(
  messageId: string,
  allow: boolean,
): Promise<void> {
  const st = useStore.getState();
  const cr = st.messages.find((m) => m.id === messageId)?.configEditRequest;
  if (!cr || cr.status !== "pending") return;
  await agentConfigEditRespond(cr.conversation_id, cr.agent_id, allow, cr.keys);
  // 重读守卫:await 期间卡片可能已被新请求翻 superseded
  // (handleConfigEditRequest),此时回写 granted/denied 会覆盖 superseded
  // —— 直接放弃(同 controlGrants.ts 的守卫)。
  // 已知边缘(round-2 review Minor #4,暂不修):await 期间卡片若被
  // capMessages 淘汰/会话清空(而非 superseded),current 为 undefined,
  // 这里同样放弃回写,但 pendingRequests 条目没删 —— 下一次 reconcile
  // 会补一张新 pending 卡。用户再点时 agentConfigEditRespond 幂等,
  // Rust 侧自愈,仅是 UX 噪音。
  const current = useStore
    .getState()
    .messages.find((m) => m.id === messageId)?.configEditRequest;
  if (!current) {
    // 2026-10-23 #129(与 controlGrants 同源):await 期间卡片被 capMessages
    // 淘汰 / 会话清空(而非 superseded)—— Rust 侧授权已落,但补回合与镜像
    // 都不会执行,是「授权已记录却什么都没发生」的静默路径。给可见提示
    // —— 只对**批准**有意义:拒绝本来就是「什么都不会发生」。
    if (allow) toast.warning(i18n.t("chat:grants.respondCardGone"));
    return;
  }
  if (current.status !== "pending") return;
  st.updateMessage(messageId, {
    configEditRequest: { ...cr, status: allow ? "granted" : "denied" },
  });
  pendingRequests.delete(keyOf(cr.conversation_id, cr.agent_id));
  if (!allow) {
    // 2026-10-23 #129(item 107 的同源):显式拒绝要尊重 —— 清掉该
    // (conversation, agent) 已登记的补发,否则回合结束后仍会补一句
    // 「用户已允许修改配置,请重试」撞新的一次授权请求。
    advanceDeferredResumeGeneration(keyOf(cr.conversation_id, cr.agent_id), "cancelled");
    if (deferredResumes.delete(keyOf(cr.conversation_id, cr.agent_id))) {
      // 与 controlGrants 同款:显式拒绝清掉先前承诺时要说出来。
      toast.info(i18n.t("chat:grants.deferredCancelled"));
    }
    return;
  }
  // 2026-08-23 修复「agent_config 批准后 chat 不自动继续」:与
  // controlGrants.ts 的 auto-resume(2026-08-17)同款 —— 请求授权的
  // 那个 agent 回合早已结束(工具返回 host marker 后 LLM 收场,
  // chat_finished 已发),点击允许只写 Rust 侧授权态,LLM 无感知。
  // 这里自动补一个 host 回合,请 LLM 重试被暂停的修改。
  // 2026-10-23 #129(item 96):回合在途时旧实现静默跳过(编辑永久丢失),
  // 改为登记 deferred,由 llmStreaming true→false 沿补发 —— 与
  // controlGrants 的 mid-turn 修复同根因。
  const st2 = useStore.getState();
  const key = keyOf(cr.conversation_id, cr.agent_id);
  if (!cr.conversation_id) {
    // 空串 = 无会话上下文(wire 缺字段 / 派发路径),不补发。
    toast.warning(i18n.t("chat:grants.configEditManualContinue"));
    return;
  }
  if (cr.conversation_id !== st2.currentConversationId) {
    // 卡片来自其他会话:补回合必须在原会话里才有上下文,本会话不补发。
    // 当前会话为空串 = 会话已结束,走通用「手动发一句」指引。
    if (st2.currentConversationId === "") {
      toast.warning(i18n.t("chat:grants.configEditManualContinue"));
      return;
    }
    toast.warning(i18n.t("chat:grants.otherSessionContinue"));
    return;
  }
  const resumeGeneration = advanceDeferredResumeGeneration(key);
  if (st2.llmStreaming) {
    registerDeferredResume(key, cr.conversation_id, cr.agent_id, cr.path);
    toast.info(i18n.t("chat:grants.configEditDeferredInfo"));
    return;
  }
  // 2026-10-24 review(阻塞):立即补发前先清同 key 的旧 deferred 登记 ——
  // 不清的话,残留条目会在下一个 llmStreaming true→false 沿再补一次回合
  // (本条已经立即补发),同一 (conversation, agent) 凭空多出第二轮「请重试
  // 修改配置」的 host 回合。与 controlGrants.ts 的 dropDeferredResume
  // (gr.tab_id) 同款(同源同因,那边是对照实现)。
  // 代际已在本批准路径同步推进,此后到达的旧回调不得删除或覆盖本次登记。
  // busy 结局按下面既有逻辑重新登记:此刻旧条目已不存在,登记必写入,
  // 用户照样拿到「回合结束后会自动让 AI 继续」的可见提示。
  deferredResumes.delete(key);
  void deferredResumeGenerations.track(key, () => fireConfigEditResume(
    cr.conversation_id,
    cr.agent_id,
    cr.path,
    key,
    resumeGeneration,
  ).then((outcome) => {
    if (!isCurrentDeferredResumeGeneration(key, resumeGeneration)) {
          if (resumeGeneration.invalidatedBy === "session") toastForResumeOutcome("stale");
          else if (resumeGeneration.invalidatedBy === "superseded" && outcome === "busy" && deferredResumes.has(key)) toast.info(i18n.t("chat:grants.deferredQueued"));
          return;
        }
    if (outcome === "busy") {
      // 点击时刻还没在流式,但 await 窗口里别的回合可能已起跑;
      // 与 controlGrants 同款:busy 不是终态,登记等下一沿。
      const written = registerDeferredResume(
        key,
        cr.conversation_id,
        cr.agent_id,
        cr.path,
        { retrying: true, onlyIfAbsent: true },
      );
      toast.info(
        i18n.t(written ? "chat:grants.configEditDeferredInfo" : "chat:grants.deferredQueued"),
      );
      return;
    }
    toastForResumeOutcome(outcome);
  }));
}

/** 补回合结局(与 controlGrants.ts 同口径,少一个 "stale" 之外的差异)。 */
type ConfigEditResumeOutcome =
  | "started"
  | "busy"
  | "failed"
  | "no_credential"
  | "stale"
  | "error";

/** 按结局给指引:凭据缺失单独文案(「发一句话」会撞 apiKey 闸),其余沿用
 *  「已允许修改配置,但未能自动继续」。 */
function toastForResumeOutcome(outcome: ConfigEditResumeOutcome): void {
  if (outcome === "started") return;
  if (outcome === "no_credential") {
    toast.warning(i18n.t("chat:grants.needCredential"));
    return;
  }
  toast.warning(i18n.t("chat:grants.configEditManualContinue"));
}

/** 补回合发射器(立即路径与 deferred 触发路径共用)。动态 import 的理由同
 *  controlGrants.ts(避免 setup 阶段真实模块抢先求值导致测试 mock 失效)。
 *  凭据判定先于会话判定(会话不服时「发一句话」也会撞 apiKey 闸);会话锚点
 *  是卡片自带的 conversation_id —— 换会话后新会话上下文里没有那次被暂停的
 *  修改,补发无意义。 */
function fireConfigEditResume(
  conversationId: string,
  agentId: string,
  path: string,
  key: string,
  generation: ResumeGeneration,
): Promise<ConfigEditResumeOutcome> {
  return import("./llm")
    .then(async (m): Promise<ConfigEditResumeOutcome> => {
      if (!isCurrentDeferredResumeGeneration(key, generation)) return "stale";
      if (!hasUsableChatCredential(useStore.getState().llm)) return "no_credential";
      if (useStore.getState().currentConversationId !== conversationId) return "stale";
      const outcome = await m.runAgent({
        userText: i18n.t("chat:grants.configEditHostGranted", { agent: agentId, path }),
        // 2026-09-07(简单有效):banner 只显示一句事实,LLM 指令不上屏。
        // G-3 瘦身(review round-3):Display key 已无占位符(细节在
        // 卡片终态行),不再传 agent/path(review round-4 H-6 清死参数)。
        displayText: i18n.t("chat:grants.configEditHostGrantedDisplay"),
        messageKind: "host",
        agentTargetOverride: null,
      });
      return outcome as ConfigEditResumeOutcome;
    })
    .catch((e) => {
      console.error("[config-edit-grants] auto-resume turn failed", e);
      return "error" as const;
    });
}

function advanceDeferredResumeGeneration(key: string, reason?: ResumeGeneration["invalidatedBy"]): ResumeGeneration {
  return deferredResumeGenerations.advance(key, reason);
}

function isCurrentDeferredResumeGeneration(key: string, generation: ResumeGeneration): boolean {
  return deferredResumeGenerations.isCurrent(key, generation);
}

/** 登记一条 deferred 补发;`onlyIfAbsent` 跳过时返回 false(调用方不得再
 *  承诺「会自动继续」)。 */
function registerDeferredResume(
  key: string,
  conversationId: string,
  agentId: string,
  path: string,
  opts?: { retrying?: boolean; onlyIfAbsent?: boolean },
): boolean {
  if (opts?.onlyIfAbsent && deferredResumes.has(key)) return false;
  deferredResumes.set(key, {
    agent_id: agentId,
    conversationId,
    path,
    busyRetries: 0,
    expiresAt:
      Date.now() +
      (opts?.retrying ? DEFERRED_RESUME_TTL_MS : DEFERRED_RESUME_MAX_WAIT_MS),
  });
  return true;
}

/** llmStreaming true→false 沿:补发 deferred(与 controlGrants 的 flush 同款,
 *  必须在该沿的**同步段**执行 —— 抢到本轮第一个回合槽的依据)。 */
function flushDeferredResumes(): void {
  if (deferredResumes.size === 0) return;
  const st = useStore.getState();
  for (const [key, d] of Array.from(deferredResumes)) {
    const release = deferredResumeGenerations.retain(key);
    try {
      const resumeGeneration = deferredResumeGenerations.get(key);
      // 先 delete 再 fire:补发回合自身会再产生 true→false 沿。
      deferredResumes.delete(key);
      if (Date.now() > d.expiresAt) {
        toastForResumeOutcome("stale");
        continue;
      }
      if (d.conversationId !== st.currentConversationId) {
        toastForResumeOutcome("stale");
        continue;
      }
      void deferredResumeGenerations.track(key, () => fireConfigEditResume(
        d.conversationId,
        d.agent_id,
        d.path,
        key,
        resumeGeneration,
      ).then((outcome) => {
        if (!isCurrentDeferredResumeGeneration(key, resumeGeneration)) {
            if (resumeGeneration.invalidatedBy === "session") toastForResumeOutcome("stale");
            else if (resumeGeneration.invalidatedBy === "superseded" && outcome === "busy" && deferredResumes.has(key)) toast.info(i18n.t("chat:grants.deferredQueued"));
            return;
          }
        if (outcome === "busy") {
          if (d.busyRetries >= MAX_DEFERRED_BUSY_RETRIES) {
            toastForResumeOutcome("busy");
            return;
          }
          if (!deferredResumes.has(key)) {
            deferredResumes.set(key, {
              ...d,
              busyRetries: d.busyRetries + 1,
              expiresAt: Math.min(d.expiresAt, Date.now() + DEFERRED_RESUME_TTL_MS),
            });
            toast.info(i18n.t("chat:grants.deferredQueued"));
          }
          return;
        }
        toastForResumeOutcome(outcome);
      }));
    } finally {
      release();
    }
  }
}

// 自造沿过滤(round-7/8,见 streamingReset.ts):runAgent 起跑前的失败路径
// 会自己复位 streaming,那不是回合边界。
useStore.subscribe((s, prev) => {
  if (!prev.llmStreaming || s.llmStreaming) return;
  if (isSelfInducedStreamingReset()) return;
  flushDeferredResumes();
});

// 会话切换清 deferred(同 controlGrants):新会话上下文里没有那次被暂停的
// 修改,补发无意义;有登记才提示,不打扰常规新会话。
useStore.subscribe((s, prev) => {
  if (s.chatSessionId === prev.chatSessionId) return;
  for (const key of deferredResumeGenerations.keys()) {
    advanceDeferredResumeGeneration(key, "session");
  }
  if (deferredResumes.size === 0) return;
  deferredResumes.clear();
  for (const key of deferredResumeGenerations.keys()) deferredResumeGenerations.collect(key);
  toast.info(i18n.t("chat:grants.configEditSessionDropped"));
});

export function __resetConfigEditGrantsForTests(): void {
  pendingRequests.clear();
  deferredResumes.clear();
  deferredResumeGenerations.clear();
}

/** 测试出口(2026-10-24):当前 deferred 登记的快照。
 *  单测要断言「旧登记被正确替换」得看条目内容(busyRetries / path 锚点),
 *  只有条数不够(同键至多一条,条数恒为 1 时也分不清是旧是新)。
 *  与 controlGrants.ts 的 __deferredResumeCountForTests 同一定位。 */
export function __deferredResumesForTests(): Array<{
  key: string;
  agent_id: string;
  conversationId: string;
  path: string;
  busyRetries: number;
  expiresAt: number;
}> {
  return Array.from(deferredResumes.entries()).map(([key, d]) => ({ key, ...d }));
}

// 孤儿对账:与 controlGrants.ts 的 reconcilePendingGrantCards 同一模式
// (2026-08-17 修复的同款坑)—— pending 卡片是「Rust 还在等
// agent_config_edit_respond」的唯一 UI 入口;capMessages 淘汰最旧消息
// 时卡片消失,用户永远无法决策。messages 引用变化时检查 tracked msgId
// 是否还在,不在就补一张新 pending 卡(决策权仍在用户,响应的是原
// conversation/agent)。
// 例外:孤儿的 conversation_id ≠ 当前 currentConversationId(典型:
// startNewChatSession 重置)时不补卡直接清条目 —— 补出来的卡绑的是死
// conversation,点了只是 UX 噪音;新会话的 LLM 需要时会重新请求
// (PRIVACY:「新会话会重新询问」)。
function reconcilePendingConfigEditCards(): void {
  if (pendingRequests.size === 0) return;
  const st = useStore.getState();
  for (const [key, p] of Array.from(pendingRequests)) {
    if (st.messages.some((m) => m.id === p.msgId)) continue;
    if (p.conversation_id !== st.currentConversationId) {
      pendingRequests.delete(key);
      continue;
    }
    // 先删再补:pushMessage 的 set 会同步触发本订阅(嵌套对账),
    // 若条目还在 map 里会被误判仍为孤儿 → 无限递归。
    pendingRequests.delete(key);
    const msgId = st.pushMessage({
      role: "assistant",
      content: "",
      configEditRequest: {
        conversation_id: p.conversation_id,
        agent_id: p.agent_id,
        path: p.path,
        keys: p.keys,
        status: "pending",
      },
    });
    pendingRequests.set(key, { ...p, msgId });
    // 每次调用只补一张卡就返回(round-2 review Important-1,同
    // controlGrants.ts):pushMessage 同步再触发本订阅,嵌套调用拿着最新
    // state 依次处理其余孤儿(含死 conversation 清理),自然终止。带 st
    // 快照继续迭代会把嵌套已补卡的条目误判成孤儿 → 重复卡。
    return;
  }
}

useStore.subscribe((s, prev) => {
  if (s.messages !== prev.messages) reconcilePendingConfigEditCards();
});
