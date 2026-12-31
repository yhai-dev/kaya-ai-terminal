// v41(2026-09-02 schedule_manage):chat 内 LLM 定时任务变更
// (add / remove / set_enabled)的一次性授权卡片流,照 configEditGrants.ts
// 全范式 —— 但有一个结构性差异:schedules 真相源在**前端 store**(不像
// agent_config 真相在 Rust 侧 grant store),批准时卡片 handler 直接调
// store action(addSchedule / removeSchedule / setScheduleEnabled),
// 不需要 Rust 侧授权态、不需要 respond Tauri 命令。每次 mutation 都出
// 新卡(无持久 grant)。
//
// 卡片是 UI-only 消息(结构性不进 LLM context,同 grantRequest 卡片),
// 随会话持久化;rehydrate 时 pending 一律翻 expired(messagesPersist.ts)。
import i18n from "i18next";
import { useStore, type ScheduleChangeRequest } from "./store";
import { parseDailyTime } from "./dailyTime";
import { showToast, toast } from "./toast";

/** Rust `schedule_change_requested` 事件的 payload(snake_case,见
 *  llmTypes.ts)。 */
export interface ScheduleChangeEvt {
  change_id: string;
  conversation_id: string;
  action: "add" | "remove" | "set_enabled";
  schedule_id?: string;
  enabled?: boolean;
  prompt?: string;
  schedule_kind?: "interval" | "daily";
  interval_minutes?: number;
  daily_time?: string;
  max_runs?: number;
}

/** `${conversation_id}:${fingerprint}` → 未决变更请求(卡片 msgId +
 *  补卡所需的原始 payload)。 */
const pendingRequests = new Map<
  string,
  { msgId: string; conversation_id: string; fingerprint: string; request: ScheduleChangeRequest }
>();

/** 变更指纹:action + 目标 id + prompt + 周期/次数字段。同指纹的 pending
 *  卡翻 superseded(LLM 重复发起同一变更,只有最新一张可点)。 */
function fingerprintOf(r: {
  action: string;
  scheduleId?: string;
  prompt?: string;
  scheduleKind?: string;
  intervalMinutes?: number;
  dailyTime?: string;
  maxRuns?: number;
  enabled?: boolean;
}): string {
  return JSON.stringify([
    r.action,
    r.scheduleId,
    r.prompt,
    r.scheduleKind,
    r.intervalMinutes,
    r.dailyTime,
    r.maxRuns,
    r.enabled,
  ]);
}

function keyOf(conversationId: string, fingerprint: string): string {
  return `${conversationId}${fingerprint}`;
}

function deleteByMsgId(msgId: string): void {
  for (const [k, p] of Array.from(pendingRequests)) {
    if (p.msgId === msgId) pendingRequests.delete(k);
  }
}

/** prompt 摘要截断:40 code point(审批卡面比 Settings 列表窄,取更短的
 *  40;SettingsSchedules 列表摘要是 60 —— 「同惯例」仅指按 code point
 *  切:`[...s]` 不把 emoji 的 surrogate pair 切成两半,数字刻意不同)。 */
function truncatePrompt(prompt: string): string {
  const cps = [...prompt];
  return cps.length > 40 ? `${cps.slice(0, 40).join("")}…` : prompt;
}

/** 已定位任务的标签:截断后的裸 prompt 文本。引号由 i18n key 携带
 *  (zh「」/ en "",与 summaryAdd 同惯例)—— 焊死在 label 上会让 en
 *  界面出现 CJK 括号(review round-2 E1 初版教训)。 */
function labelOf(prompt: string): string {
  return truncatePrompt(prompt);
}

/** 变更摘要里的任务标签(2026-09-07 review round-2 E1):live store 解析
 *  id → prompt 文本(截断,引号由 i18n key 携带),查不到(陈旧卡片:
 *  任务在卡片挂起期间被用户手删)回落原始 id。此前摘要直接插裸
 *  UUID —— Settings → 定时任务列表只显示 prompt,用户没有任何
 *  id→prompt 对照面,审批 remove/disable 等于盲批。
 *  已知取舍(review round-3 G-6,wontfix):pending 卡渲染期 live 计算
 *  本标签,但卡片组件不订阅 schedules(只按 message 引用 memo)——
 *  挂起期间用户在 Settings 改了任务 prompt,卡片仍显示旧 label,批准
 *  后的 host banner 用新 label;可接受的 staleness,不为它引入订阅。 */
export function scheduleLabel(scheduleId: string | undefined): string {
  if (!scheduleId) return "";
  const target = useStore.getState().schedules.find((s) => s.id === scheduleId);
  return target ? labelOf(target.prompt) : scheduleId;
}

/** 重新启用该任务是否会触发 runCount 重置(「再来 N 次」)——会则返回
 *  {label, max},不会返回 null。pending 卡片摘要与 respond 路径共用同一把尺
 *  (2026-09-03 review R2 Minor:知情同意要落在决策点上——用户点「允许」
 *  那一刻就该看到重置提示,而不是只在批准后的 host 回合里)。读 live
 *  store:卡片挂起期间用户可能已手动改过任务。 */
export function enableResetTarget(
  scheduleId: string | undefined,
): { label: string; max: number } | null {
  if (!scheduleId) return null;
  const target = useStore.getState().schedules.find((s) => s.id === scheduleId);
  if (
    target &&
    typeof target.maxRuns === "number" &&
    Number.isFinite(target.maxRuns) &&
    target.maxRuns >= 1 &&
    (target.runCount ?? 0) >= target.maxRuns
  ) {
    return { label: labelOf(target.prompt), max: target.maxRuns };
  }
  return null;
}

/** 人类可读的变更摘要(卡片文案 / host 回合文案 / 终态行共用)。
 *  双语全部走 i18n key 插值,不硬编码句子;prompt 按 code point 截断
 *  40 字防超长任务文本撑爆卡片(SettingsSchedules 列表摘要为 60,卡面更窄取 40)。 */
export function scheduleChangeSummary(req: ScheduleChangeRequest): string {
  if (req.action === "add") {
    const prompt = truncatePrompt(req.prompt ?? "");
    const cycle =
      req.scheduleKind === "daily"
        ? i18n.t("chat:scheduleRequest.cycleDaily", { time: req.dailyTime })
        : i18n.t("chat:scheduleRequest.cycleInterval", { n: req.intervalMinutes });
    const maxRunsSuffix =
      typeof req.maxRuns === "number"
        ? i18n.t("chat:scheduleRequest.maxRunsSuffix", { max: req.maxRuns })
        : "";
    return i18n.t("chat:scheduleRequest.summaryAdd", { cycle, prompt, maxRunsSuffix });
  }
  if (req.action === "remove") {
    return i18n.t("chat:scheduleRequest.summaryRemove", { label: scheduleLabel(req.scheduleId) });
  }
  return req.enabled === false
    ? i18n.t("chat:scheduleRequest.summaryDisable", { label: scheduleLabel(req.scheduleId) })
    : i18n.t("chat:scheduleRequest.summaryEnable", { label: scheduleLabel(req.scheduleId) });
}

/** 决策时快照的目标缺失守卫(review round-5 M-1):remove/set_enabled 的
 *  目标若在卡片挂起期间被手删,决策时 live 重算的 scheduleLabel 查找
 *  落空、回落裸 UUID —— 此时创建时快照(含 prompt 标签)优先;目标
 *  仍在则用 live 版本(反映挂起期间的改名 / enableReset 增强)。
 *  add 无目标查找,恒 live。deny / failClosed / stale 三分支共用
 *  同一把尺,单点化。 */
function decisionSnapshot(card: ScheduleChangeRequest, liveSummary: string): string {
  if (card.action !== "add" && card.scheduleId) {
    const target = useStore
      .getState()
      .schedules.find((s) => s.id === card.scheduleId);
    if (!target) return card.summarySnapshot ?? liveSummary;
  }
  return liveSummary;
}

/** 授权落定(或目标已消失)后自动补 host 回合 —— 与 configEditGrants.ts
 *  2026-08-23 修复同款:请求变更的那个 agent 回合早已结束(工具返回
 *  marker 后 LLM 收场),批准只落了 store,LLM 无感知;补一个 host 回合
 *  请 LLM 向用户确认结果。闸序收敛 hostTurn 公共原语(2026-10-10,
 *  spec §6):busyPolicy=drop —— 回合在跑时跳过(在途回合的 list 会自然
 *  看到新状态,语义不变);auth 闸并入 fireHostTurnGuarded —— 登出 /
 *  无付费时静默放弃(旧行为是发出后被 llm_chat 硬门打回 banner)。
 *  动态 import 的双重理由(2026-10-10 实测):① 同 configEditGrants ——
 *  避免 vi.mock 被模块级静态依赖绕过;② hostTurn 静态引用 ./auth,若本
 *  文件静态 import 它,setup.ts 的 eager 模块链(setup → llmEventListener
 *  → scheduleRequests → hostTurn → auth)会让 auth.ts 在测试文件的
 *  vi.mock("@tauri-apps/api/core") 注册前就以 setup 的 invoke 包装实例化
 *  并缓存,auth.test.ts 全组 23 例因此拿不到自己的 invoke mock。 */
function fireHostTurn(i18nKey: string, summary: string): void {
  void import("./hostTurn")
    .then((m) =>
      m.fireHostTurnGuarded({
        userText: i18n.t(i18nKey, { summary }),
        // 2026-09-07(简单有效):banner 只显示一句事实(display key =
        // wire key + "Display" 后缀),LLM 纪律文案不上屏。
        // G-3/H-5 瘦身后 Display key 已无占位符,不再传 { summary }
        // (review round-4 H-6 清死参数)。
        displayText: i18n.t(`${i18nKey}Display`),
      }),
    )
    .then((outcome) => {
      // 2026-10-23 #129(item 97):busyPolicy="drop" 下 busy 此前完全静默 ——
      // 变更本体在批准时已落 store(真相源在前端),丢的只是「请 LLM 向用户
      // 确认」这一句。给 info 提示(reason 不是失败,只是没能自动确认),
      // 否则用户看到「已允许」却再没有任何回音。auth / 凭据闸的静默放弃
      // 是既有设计(登出时不该被定时任务打扰),保持不变。
      if (outcome === "busy") {
        toast.info(i18n.t("chat:scheduleRequest.hostTurnDropped", { summary }));
      }
    })
    .catch((e) => console.error("[schedule-requests] auto-resume turn failed", e));
}

/** LLM 事件入口:schedule_change_requested → append 授权卡片消息。 */
export async function handleScheduleChangeRequest(evt: ScheduleChangeEvt): Promise<void> {
  const st = useStore.getState();
  const request: ScheduleChangeRequest = {
    changeId: evt.change_id,
    action: evt.action,
    status: "pending",
    ...(evt.schedule_id !== undefined ? { scheduleId: evt.schedule_id } : {}),
    ...(evt.enabled !== undefined ? { enabled: evt.enabled } : {}),
    ...(evt.prompt !== undefined ? { prompt: evt.prompt } : {}),
    ...(evt.schedule_kind !== undefined ? { scheduleKind: evt.schedule_kind } : {}),
    ...(evt.interval_minutes !== undefined ? { intervalMinutes: evt.interval_minutes } : {}),
    ...(evt.daily_time !== undefined ? { dailyTime: evt.daily_time } : {}),
    ...(evt.max_runs !== undefined ? { maxRuns: evt.max_runs } : {}),
  };
  // 2026-09-07(review round-3 F-1):创建时先落一版摘要快照。pending 卡
  // 渲染始终用 live 计算(用户可能在挂起期间改任务),快照只服务终态行
  // —— superseded 卡直接保留创建时版本;respond 各终态翻牌时更新为
  // 决策时版本(批准 remove 后任务已删,此时再 live 重算只剩裸 UUID)。
  request.summarySnapshot = scheduleChangeSummary(request);
  const fingerprint = fingerprintOf(request);
  // 同指纹的旧 pending 卡片翻 superseded —— 旧卡对应的是上一次重复发起,
  // 允许它没有意义;respondScheduleChange 对非 pending no-op,点旧卡
  // 不会误生效(同 configEditGrants 的 supersede 语义)。
  // 2026-09-03 review(Minor):此扫描刻意是 conversation 无关的 —— 卡片
  // 只存在于当前 conversation 的 messages 里(st.messages 即当前会话消息
  // 流);跨会话的同指纹碰撞会自愈合(批准后用户看到的是更新的那张卡),
  // 按 conversation 再过滤没有收益。
  for (const m of st.messages) {
    if (
      m.scheduleRequest?.status === "pending" &&
      fingerprintOf(m.scheduleRequest) === fingerprint
    ) {
      st.updateMessage(m.id, {
        scheduleRequest: { ...m.scheduleRequest, status: "superseded" },
      });
      deleteByMsgId(m.id);
    }
  }
  const msgId = st.pushMessage({
    role: "assistant",
    content: "",
    scheduleRequest: request,
  });
  pendingRequests.set(keyOf(evt.conversation_id, fingerprint), {
    msgId,
    conversation_id: evt.conversation_id,
    fingerprint,
    request,
  });
}

/** 卡片按钮入口:允许/拒绝。非 pending 卡片 no-op(重复点击/过期/被取代)。 */
export async function respondScheduleChange(
  messageId: string,
  allow: boolean,
): Promise<void> {
  const st = useStore.getState();
  const card = st.messages.find((m) => m.id === messageId)?.scheduleRequest;
  if (!card || card.status !== "pending") return;
  // 与 configEditGrants 的差异:没有 IPC await —— store action 是同步的,
  // 批准路径上没有「await 期间卡片被 superseded」的窗口,因此不需要
  // await 后重读守卫;终态回写前的 pending 判定就是上面这一次。
  // 摘要先算一次(决策时):deny / failClosed / stale-expired / granted
  // 四个终态翻牌都把它写进 summarySnapshot(F-1);目标在挂起期间被
  // 手删时经 decisionSnapshot 回落创建时快照,不留裸 UUID(M-1)。
  let summary = scheduleChangeSummary(card);
  if (!allow) {
    st.updateMessage(messageId, {
      scheduleRequest: {
        ...card,
        status: "denied",
        summarySnapshot: decisionSnapshot(card, summary),
      },
    });
    deleteByMsgId(messageId);
    return;
  }

  // 批准前再校验(fail-closed):事件 payload 来自 LLM 工具调用,Rust 侧
  // 已校验过,但卡片可能来自旧版本持久化/异常事件;不过检就翻 expired +
  // toast,不补回合(LLM 重试时会重新发起)。add 参数非法与 set_enabled
  // 缺 enabled 字段(2026-09-03 review,理论不可达但 fail 方向必须
  // fail-closed 而非静默 disable)共用此出口。
  const failClosed = () => {
    showToast("warning", i18n.t("chat:scheduleRequest.invalidParams"));
    st.updateMessage(messageId, {
      scheduleRequest: {
        ...card,
        status: "expired",
        summarySnapshot: decisionSnapshot(card, summary),
      },
    });
    deleteByMsgId(messageId);
  };

  if (card.action === "add") {
    // add 的 fail-closed 校验:prompt 非空、kind 合法、interval →
    // intervalMinutes 有限 ≥1、daily → parseDailyTime 非 null。
    const prompt = (card.prompt ?? "").trim();
    const kind = card.scheduleKind;
    if (
      !prompt ||
      (kind !== "interval" && kind !== "daily") ||
      (kind === "interval" &&
        (typeof card.intervalMinutes !== "number" ||
          !Number.isFinite(card.intervalMinutes) ||
          card.intervalMinutes < 1)) ||
      (kind === "daily" &&
        (typeof card.dailyTime !== "string" || parseDailyTime(card.dailyTime) === null))
    ) {
      failClosed();
      return;
    }
    st.addSchedule({
      prompt,
      kind,
      ...(kind === "interval"
        ? { intervalMinutes: card.intervalMinutes }
        : { dailyTime: card.dailyTime }),
      ...(typeof card.maxRuns === "number" ? { maxRuns: card.maxRuns } : {}),
      enabled: true,
    });
  } else {
    // remove / set_enabled:目标必须还在 store.schedules 里 —— 卡片挂起
    // 期间用户可能已手动删除该任务,此时变更无的放矢:toast + 卡片翻
    // expired + 补 host 回合告知 LLM「目标已不存在」(否则 LLM 以为变更
    // 已生效,下次 list 才发现不一致)。
    const target = useStore.getState().schedules.find((s) => s.id === card.scheduleId);
    if (!target) {
      showToast("warning", i18n.t("chat:scheduleRequest.stale"));
      // review round-4 I-2:目标已删时 live 重算的 summary 只剩裸 UUID
      // (scheduleLabel 查找落空),必须优先保留创建时快照(prompt 标签)
      // —— 终态行与 host 回合文案都用它;老持久化卡无快照才回落 live。
      // round-5 M-1:该判定单点化为 decisionSnapshot(与 deny/failClosed
      // 同一把尺;此处目标已确认不在,helper 必然走快照分支)。
      const snapshot = decisionSnapshot(card, summary);
      st.updateMessage(messageId, {
        scheduleRequest: { ...card, status: "expired", summarySnapshot: snapshot },
      });
      deleteByMsgId(messageId);
      fireHostTurn("chat:grants.scheduleHostTargetGone", snapshot);
      return;
    }
    if (card.action === "remove") {
      st.removeSchedule(target.id);
    } else {
      // set_enabled:缺 enabled 字段时不得静默按 disable 处理(2026-09-03
      // review Minor)—— Rust 工具层已拒,理论不可达;一旦走到这里,fail
      // 方向必须走 failClosed(expired + toast,与 add 参数非法同款)。
      if (typeof card.enabled !== "boolean") {
        failClosed();
        return;
      }
      // 2026-09-03 review(Important):重新启用跑满任务时
      // setScheduleEnabled 会重置 runCount(「再来 N 次」)—— 摘要必须带
      // 重置提示,否则用户以为只是「启用任务 id」,不知道旧计数被清零。
      // 判定与 pending 卡片摘要共用 enableResetTarget(读 live store),
      // 且必须在 setScheduleEnabled 之前读(调用后 runCount 已被重置)。
      const reset = card.enabled === true ? enableResetTarget(card.scheduleId) : null;
      if (reset) {
        summary = i18n.t("chat:scheduleRequest.summaryEnableReset", {
          label: reset.label,
          max: reset.max,
        });
      }
      st.setScheduleEnabled(target.id, card.enabled);
    }
  }

  st.updateMessage(messageId, {
    scheduleRequest: {
      ...card,
      status: "granted",
      // review round-6 M-2:granted 块不能用 decisionSnapshot —— remove
      // 分支的 removeSchedule 已先执行,helper 的 live 查找必然落空、
      // 恒回落创建时快照;而此处目标存在性已被上方检查确认(add 无
      // 目标概念;set_enabled 不删目标),决策时 live 版本就是 summary
      // (与下方 host 回合同源,F-1 的「决策时版本」承诺)。挂起期间
      // 改名 / 切 locale 时终态行与 host banner 不再一文一名。
      summarySnapshot: summary,
    },
  });
  deleteByMsgId(messageId);
  fireHostTurn("chat:grants.scheduleHostGranted", summary);
}

export function __resetScheduleRequestsForTests(): void {
  pendingRequests.clear();
}

// 孤儿对账:与 configEditGrants.ts 同一模式(2026-08-17 修复的同款坑)——
// pending 卡片是用户决策变更的唯一 UI 入口;capMessages 淘汰最旧消息时
// 卡片消失,用户永远无法决策。messages 引用变化时检查 tracked msgId 是否
// 还在,不在就补一张新 pending 卡(决策权仍在用户,补的卡带原 payload)。
// 例外:孤儿的 conversation_id ≠ 当前 currentConversationId(典型:
// startNewChatSession 重置)时不补卡直接清条目 —— 补出来的卡绑的是死
// conversation,点了只是 UX 噪音;新会话的 LLM 需要时会重新请求
// (PRIVACY:「新会话会重新询问」)。
function reconcilePendingScheduleCards(): void {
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
      scheduleRequest: { ...p.request, status: "pending" },
    });
    pendingRequests.set(key, { ...p, msgId });
    // 每次调用只补一张卡就返回(round-2 review Important-1):pushMessage
    // 同步再触发本订阅,嵌套调用拿着最新 state 依次处理其余孤儿,自然
    // 终止。
    return;
  }
}

useStore.subscribe((s, prev) => {
  if (s.messages !== prev.messages) reconcilePendingScheduleCards();
});
