import { ResumeGenerations, type ResumeGeneration } from "./resumeGenerations";
// C 工作流(2026-08-16):chat 控制 tab 授权的前端镜像 + 卡片化授权流。
// 授权的真相源在 Rust 侧 ControlGrantStore(terminal_write 校验用);
// 这里只镜像「哪个 tab 已被授权、是哪个 agent」,供 TabStrip 角标
// 与撤销入口使用。内存 only——与 Rust 侧一样,app 重启即清空。
//
// 卡片化:授权请求不再走全局 modal(askConfirm),改为向消息流 append
// 一条携带 grantRequest 的 UI-only 消息(与 TaskDraftCard 同范式)。
// 每个请求一张卡,天然修复 singleton modal 互顶;卡片随会话持久化,
// 授权决策在会话记录里可见。UI-only 消息结构性不进 LLM context
// (llm.ts 只发当前输入,历史由 Rust ConversationStore 维护)。
//
// 2026-10-16(跨机协同 Task 10,spec 2026-10-15 §5):同一卡片组件承载
// 跨机授权卡 —— 双端可见可批、先批先赢、镜像消解:
//   - peerSync 的 grant_request 槽注册 handlePeerGrantRequest:
//     direction "incoming"(本机是发起端,对端执行侧上行请求)与
//     "local_exec"(本机是执行端,PeerNodeRuntime / PeerPump 的本机弹卡回路)
//     都落成带 origin 标注的 GrantRequest 卡。
//   - 批答分流(respondGrantRequest):origin 为对象 → peer_grant_respond
//     (Rust 侧经 PeerPump / RemoteGrantStore 分流:发起端 → 定向发执行端;
//     执行端 → 落 RemoteGrantStore + 补执行 + 镜像回发起端);不写本机 grants
//     镜像 —— 跨机授权占 `remote:` 命名空间(RemoteGrantStore 键带来源设备/
//     pane/agent/generation 维度,pid 哨兵 0),与桌面 terminal_write 互不串扰,
//     TabStrip 角标不为 peer 授权点亮。
//   - peerSync 的 grant_respond 槽注册 handlePeerGrantRespond:任一端
//     批卡的镜像到达 → 按 grant_id 消解本机卡片;同一 grant_id 重复
//     消解幂等(Rust 侧 pending 一次性消费,前端同步语义)。
import i18n from "i18next";
import { useStore, type GrantRequest } from "./store";
import { controlGrantRespond, controlGrantList } from "./tauri";
import { coordinationSchedulingAuthority } from "./coordination";
import { agentTabLabel } from "./agentIdentity";
import { getRunningAgent, parseRemotePaneId, remotePaneId } from "./runningAgents";
import { hasUsableChatCredential } from "./modelStatus";
import { toast } from "./toast";
import { isSelfInducedStreamingReset } from "./streamingReset";
import type { PeerErrorCode, PeerFrameEvent } from "./peer";
import type { PeerGrantSyncFrame, PeerRemoteGrantRequestedFrame } from "./peerSync";

// 2026-08-20 tab/pane 失配修复:镜像 key 是 paneId —— Rust wire 的
// tab_id 实为 paneId(v31 起每 pane 独立 PTY),tab.id 与 paneId 独立
// 生成,仅迁移旧 tab 相等。此前按 tab.id 查询/清理,split pane / 新
// tab 下全部落空。
const grants = new Map<string, string>(); // pane_id → agent_id
/** pane_id → 未决授权请求(Rust 侧仍在等 control_grant_respond 的卡片)。
 *  `conversation_id` 随卡片一起记住(2026-10-23 #129):孤儿补卡必须带回
 *  原会话归属,否则补出来的卡批准后只能 fail-closed 不补发。 */
const pendingRequests = new Map<
  string,
  { msgId: string; agent_id: string; pid: number; conversation_id?: string }
>();
/** grant_id → 未决跨机授权卡(2026-10-16,Task 10):card 快照供孤儿对账
 *  补卡。key 是 grant_id 而非 paneId —— peer 卡的批答/镜像消解都按
 *  grant_id 对账,且对端 tab_id 在本机命名空间里无意义。 */
const pendingPeerRequests = new Map<string, { msgId: string; card: GrantRequest }>();
const awaitingRemoteResumeGrantIds = new Set<string>();
const awaitingRemoteResolutionGrantIds = new Set<string>();
const resumedPeerGrantIds = new Set<string>();

type RemoteGrantResolutionStatus =
  | "approved"
  | "approved_and_executed"
  | "denied"
  | "expired"
  | "write_failed";

interface EarlyResolvedGrantEntry {
  grantId: string;
  deviceId: string;
  paneId: string;
  agentId: string;
  generation: string;
  resolutionStatus: RemoteGrantResolutionStatus;
  authoritative: boolean;
  originKind?: PeerGrantResolvedPayload["origin_kind"];
  errorCode?: PeerErrorCode;
  recordedAt: number;
}

const EARLY_RESOLVED_GRANT_LIMIT = 128;
const EARLY_RESOLVED_GRANT_TTL_MS = 60_000;
const earlyResolvedGrants = new Map<string, EarlyResolvedGrantEntry>();

function isNonEmptyString(v: unknown): v is string {
  return typeof v === "string" && v.length > 0;
}

function earlyResolvedGrantKey(
  grantId: string,
  deviceId: string,
  paneId: string,
  agentId: string,
  generation: string,
): string {
  return JSON.stringify([grantId, deviceId, paneId, agentId, generation]);
}

function pruneEarlyResolvedGrants(now = Date.now()): void {
  for (const [key, entry] of earlyResolvedGrants) {
    if (now - entry.recordedAt > EARLY_RESOLVED_GRANT_TTL_MS) {
      earlyResolvedGrants.delete(key);
    }
  }
}

function recordEarlyResolvedGrant(
  entry: Omit<EarlyResolvedGrantEntry, "recordedAt">,
): void {
  const now = Date.now();
  pruneEarlyResolvedGrants(now);
  const key = earlyResolvedGrantKey(
    entry.grantId,
    entry.deviceId,
    entry.paneId,
    entry.agentId,
    entry.generation,
  );
  const existing = earlyResolvedGrants.get(key);
  if (existing && existing.authoritative && !entry.authoritative) {
    return;
  }
  if (existing && existing.resolutionStatus !== "approved" && entry.resolutionStatus === "approved") {
    return;
  }
  if (existing) earlyResolvedGrants.delete(key);
  while (earlyResolvedGrants.size >= EARLY_RESOLVED_GRANT_LIMIT) {
    const oldest = earlyResolvedGrants.keys().next().value;
    if (oldest === undefined) break;
    earlyResolvedGrants.delete(oldest);
  }
  earlyResolvedGrants.set(key, { ...entry, recordedAt: now });
}

function takeEarlyResolvedGrant(
  grantId: string,
  deviceId: string,
  paneId: string,
  agentId: string,
  generation: string,
): EarlyResolvedGrantEntry | undefined {
  if (
    !isNonEmptyString(grantId) ||
    !isNonEmptyString(deviceId) ||
    !isNonEmptyString(paneId) ||
    !isNonEmptyString(agentId) ||
    !isNonEmptyString(generation)
  ) {
    return undefined;
  }
  pruneEarlyResolvedGrants();
  const key = earlyResolvedGrantKey(grantId, deviceId, paneId, agentId, generation);
  const entry = earlyResolvedGrants.get(key);
  if (!entry) return undefined;
  earlyResolvedGrants.delete(key);
  return entry;
}
/** pane_id → 已批准但因回合在途被推迟的 resume 登记(2026-10-23 mid-turn
 *  授权丢回合修复):授权卡在回合流式收尾窗口就可点击,旧实现此刻直接跳过
 *  补回合 —— 但在途回合通常说完「请授权」就结束,没有下一次 terminal_write
 *  会「自然吃到新授权」,授权后石沉大海(卡片却照样翻「已授权」)。改为登记
 *  后由 llmStreaming true→false 沿补发(见文件底部订阅)。
 *  ⏹/Esc 中止在途回合同样产生 true→false 沿,但 stopAgent 先置 streaming
 *  false(llm.ts:1035)、后清 currentConversationId(:1052)—— flush 沿
 *  同步对账会假性通过,权威会话对账因此下沉到 fire 时刻(fireGrantResume
 *  的 expectedConversationId 复核):中止/新对话的补发在 fire 时刻被拦下
 *  + toast,不会落进零上下文的新会话。
 *  同一沿多条 deferred(多 tab 同窗口批准)时只有第一条能起跑
 *  (runAgent 入口同步置 streaming,llm.ts:318),其余拿 "busy"
 *  重新登记,等下一个沿自然重试(见 flushDeferredGrantResumes;重试上限
 *  MAX_DEFERRED_BUSY_RETRIES,超限放弃 + toast)。已知边界(如实声明):
 *  host_turn_skipped(IM 在途让位)也归 busy,其重登记等的是下一个**桌面**
 *  streaming 沿 —— 若用户此后只从 IM 渠道互动,登记会挂到下次桌面回合或
 *  app 重启(内存态),挂起期间无提示;授权本身已落 Rust,用户随时发一句
 *  话即可继续。
 *  已接受的残余风险(刻意不做「回合内吃到授权则取消 deferred」的事件跟踪):
 *  若在途回合真的自己重试成功,deferred resume 会再补一发 —— hostGranted
 *  文案本就指示「先 terminal_read 确认画面再继续」,且 Rust 侧有 60s 重复
 *  写入软警告兜底,重复窗口无害,跟踪复杂度不值。
 *  锚定粒度(2026-10-23 review round-6 阻塞 1):登记是**会话级**的,与
 *  Rust 侧按 pid 的授权生命周期不同步 —— agent 重启(镜像经
 *  invalidateGrantMirror 失效)与 supersede 都**不**清它;显式撤销与
 *  pane 生命周期终点(removeGrant)才清。
 *  会话锚点取**卡片自带的 wire conversation_id**(2026-10-23 #129),不是
 *  「点击时刻的 currentConversationId」:后者是代理量,IM / 远端会话触发
 *  的卡片会落进当前桌面会话,两者不等价。老卡 / peer 卡没有该字段时
 *  fail-closed —— 不登记、不补发,只给「手动发一句」提示。
 *  清除路径全集:① 用户显式撤销 / 关 pane / 重连(removeGrant,重连另给
 *  info 提示);② 会话切换(chatSessionId 变,文件底部订阅 —— 新会话上下文
 *  里没有那次被暂停的写入,补回合无意义);③ 补发落地成功;④ 用户拒绝该
 *  pane 的(新)授权卡(deny 分支 —— 尊重显式拒绝);⑤ 等待超时
 *  (expiresAt,见两个 TTL 常量)。②③④⑤ 都不静默:用户已被承诺「回合
 *  结束后自动继续」,丢弃时给可见提示。 */
interface RemoteResumeBinding {
  grantId: string;
  deviceId: string;
  deviceName?: string;
  paneId: string;
  agentId: string;
  generation: string;
}

interface DeferredResume {
  agent_id: string;
  conversationId: string;
  busyRetries: number;
  /** 截止时间戳(ms),登记时**恒设**,只是档位不同:
   *  - 首次等待(回合在途)= DEFERRED_RESUME_MAX_WAIT_MS(30 分钟)——
   *    宽松上限只兜「在途回合挂死不结束」这种反向风险,正常长回合不会被
   *    误杀;此前不设 TTL,挂死时「已授权会自动继续」的承诺永不兑现也
   *    永不提示(2026-10-23 #129);
   *  - busy 重试链 = DEFERRED_RESUME_TTL_MS(5 分钟)—— 重试链是为了兑现
   *    承诺,拿数小时的陈旧上下文补发反而危险。
   *  超时一律按「无法自动继续」处置(下一次桌面 streaming 沿 + toast)。 */
  expiresAt: number;
  remoteBinding?: RemoteResumeBinding;
}

const deferredResumes = new Map<string, DeferredResume>();
// 每次新批准 / 撤销 / 拒绝都会推进 pane 代际;迟到的异步回调不得复活旧登记。
const deferredResumeGenerations = new ResumeGenerations((key) => deferredResumes.has(key));
/** deferred 补发撞 busy 的重试上限:每个沿至多推进一格,N 个 tab 同窗口
 *  批准时第 N 条需要 N-1 次重试,3 对「同窗口 ≤4 个 tab」留足余量;超限
 *  放弃并 toast(可见性兜底),不再无限挂账。 */
const MAX_DEFERRED_BUSY_RETRIES = 3;
/** busy 重试链的存活上限(对齐 codingMode 的 PENDING_TTL_MS 先例):超时
 *  在下一个 flush(下一次桌面回合结束)时放弃 + toast,不再拿陈旧上下文
 *  补发。 */
const DEFERRED_RESUME_TTL_MS = 5 * 60 * 1000;
/** 普通「回合在途」条目的宽松上限(2026-10-23 #129):它防的不是上下文陈旧
 *  (30 分钟仍可接受),而是「在途回合挂死、边沿永不到来 → 登记永久等待,
 *  而对用户的承诺永不兑现也永不提示」。取 30 分钟:远大于正常 agent 回合
 *  时长,又能在一次挂死后的下一个桌面回合就把话说清楚。 */
const DEFERRED_RESUME_MAX_WAIT_MS = 30 * 60 * 1000;
const subscribers = new Set<() => void>();

export function subscribeGrants(fn: () => void): () => void {
  subscribers.add(fn);
  return () => {
    subscribers.delete(fn);
  };
}

export function isGranted(tabId: string): boolean {
  return grants.has(tabId);
}

export function grantAgent(tabId: string): string | undefined {
  return grants.get(tabId);
}

/** 该 pane 是否还有已批准待补发的 resume 登记(2026-10-23 #129)。
 *  给 TabStrip 的撤销入口用:round-6 起 supersede / agent 重启只做
 *  invalidateGrantMirror,会出现「有 deferred 登记但镜像已失效」的 pane ——
 *  只按镜像遍历会让它既不亮角标也不可撤销,与 removeGrant 宣称的「显式撤销
 *  会清 deferred」口径不一致。只读查询,不触发通知。 */
export function hasDeferredResume(tabId: string): boolean {
  return deferredResumes.has(tabId);
}

/** 只清授权镜像,不动 deferred resume 登记(2026-10-23 review round-6 阻塞 1):
 *  「Rust 侧授权失效」不等于「补回合无意义」。deferred 是**会话级**锚定 ——
 *  它不自己执行写入,而是在原会话(上下文里仍有那次被暂停的写入)里请 LLM
 *  重试;Rust 的 pid 只约束 terminal_write 的校验,不约束这条 LLM 指令。
 *  因此 agent 重启(handoffDispatch 的 agent_exited / agent_appeared)与同
 *  tab 新授权请求(handleControlGrantRequest 的 supersede)这些「授权生命
 *  周期失效」路径都只清镜像,保留已向用户承诺过的「回合结束后自动继续」。
 *  它们之后再批准的新卡会另行登记(或按立即路径补发)。 */
export function invalidateGrantMirror(tabId: string): void {
  if (grants.delete(tabId)) notify();
}

/** 用户显式撤销(TabStrip)与 pane 生命周期终点(关 pane / 重连)专用:
 *  连 deferred resume 一起清 —— 用户已明确表达「不要了」,补回合里的
 *  terminal_write 只会再撞一次弹卡;pane 已不在则补发本身无处落地。
 *  与 invalidateGrantMirror 的分工见其注释(review round-6 阻塞 1 前,
 *  supersede 也走这里,会把刚承诺的自动继续无声作废)。 */
export function removeGrant(tabId: string): void {
  invalidateGrantMirror(tabId);
  advanceDeferredResumeGeneration(tabId, "cancelled");
  // 只有 deferred 而没有镜像的 pane(round-6 之后的新形态)也要让订阅者
  // 重渲染 —— 否则 TabStrip 的撤销入口不会消失(2026-10-23 #129)。
  dropDeferredResume(tabId);
}

/** pane 生命周期终点的清理(closePaneCore / closeTabCore 经
 *  dropPaneAgentMirrors 调用,2026-08-20 起按 paneId):清掉该 pane 的
 *  未决授权请求。否则 pane 已关,pendingRequests 里的僵尸条目会在下一
 *  次 messages 重置(新会话/capMessages)时被孤儿对账复活成一张指向死
 *  pane 的卡(round-2 review Important-2)。卡片本身留在消息流里作历史。
 *  注意与 removeGrant 分开:TabStrip 的撤销入口只清授权镜像,不该顺手
 *  删掉用户还没决策的 pending 请求。 */
export function removePendingGrantRequest(tabId: string): void {
  pendingRequests.delete(tabId);
}

/** 该 pane 是否还有未决策的授权卡(2026-09-23 发版 review M-1):
 *  队列 settle 登记待派发前的存活检查 —— 卡片在回合在飞期间已被
 *  批准/拒绝时,消费点(批准分流 takePendingDispatch)已过,登记
 *  再无消费者,会成为悬挂死账。 */
export function hasPendingGrantRequest(tabId: string): boolean {
  return pendingRequests.has(tabId);
}

/** 镜像自愈(2026-09-23 发版 review M-1′):IM 渠道 / 云中继远程的批准
 *  直接写 Rust 授权态、不经过本镜像;control_grant_request 回
 *  already_granted 时从权威源(control_grant_list)把镜像补齐。
 *  返回是否自愈成功 —— 失败时调用方不得重走派发闸(闸读镜像,
 *  会回到 no_grant 形成循环)。 */
export async function healGrantMirrorFromRust(tabId: string): Promise<boolean> {
  try {
    const hit = (await controlGrantList()).find((g) => g.tab_id === tabId);
    if (!hit) return false;
    grants.set(tabId, hit.agent_id);
    notify();
    return true;
  } catch {
    return false;
  }
}

// 卡片里的 {{tab}} 标签:组合可辨识标签(实例 ID + 项目/cwd 尾段)的
// 单一实现在 agentIdentity.ts(2026-10-01 起与 IM 渠道推送共用);
// 授权卡片三处(新卡 / 孤儿补卡 / 批准后 host 回合文本)统一调
// agentTabLabel,与飞书/Slack 授权卡片同源同组合逻辑(IM 侧另有
// debounce 快照 + 整段 60 字符截断,边界上允许短暂延迟/截断差异)。

/** LLM 事件入口:tui_control_grant_requested → append 授权卡片消息。
 *  `conversation_id` 是 wire 上该授权请求的真实会话归属(2026-10-23 #129,
 *  见文件头「会话锚点」):Rust 的事件类型恒带该字段;函数签名允许缺省只为
 *  兼容旧调用面,缺省时卡片没有该字段 → 批准后 fail-closed 不自动补发
 *  (只提示手动发一句),绝不会退回「按点击时刻的当前会话猜」。 */
export async function handleControlGrantRequest(evt: {
  tab_id: string;
  agent_id: string;
  pid: number;
  conversation_id?: string;
  grant_id?: string;
  device_id?: string;
  device_name?: string;
  generation?: string;
  preview?: string;
  direction?: "incoming" | "local_exec";
  grant_source?: GrantRequest["grant_source"];
}): Promise<void> {
  const st = useStore.getState();
  if (evt.grant_id && evt.device_id) {
    if (
      pendingPeerRequests.has(evt.grant_id) ||
      st.messages.some((m) => m.grantRequest?.grant_id === evt.grant_id)
    ) {
      return;
    }
    const direction = evt.direction ?? "incoming";
    const remoteTabLabel =
      direction === "local_exec"
        ? agentTabLabel(evt.tab_id)
        : (getRunningAgent(remotePaneId(evt.device_id, evt.tab_id))?.instanceId ?? evt.tab_id);
    const early = evt.generation
      ? takeEarlyResolvedGrant(
          evt.grant_id,
          evt.device_id,
          evt.tab_id,
          evt.agent_id,
          evt.generation,
        )
      : undefined;
    const card: GrantRequest = {
      tab_id: evt.tab_id,
      tab_label: remoteTabLabel,
      agent_id: evt.agent_id,
      pid: evt.pid ?? 0,
      status: early ? remoteGrantNextStatus(early.resolutionStatus) : "pending",
      ...(evt.conversation_id !== undefined ? { conversation_id: evt.conversation_id } : {}),
      origin: {
        deviceId: evt.device_id,
        ...(evt.device_name ? { deviceName: evt.device_name } : {}),
        direction,
      },
      grant_id: evt.grant_id,
      device_id: evt.device_id,
      ...(evt.device_name ? { device_name: evt.device_name } : {}),
      ...(evt.generation ? { generation: evt.generation } : {}),
      ...(evt.preview !== undefined ? { preview: evt.preview } : {}),
      ...(evt.grant_source !== undefined ? { grant_source: evt.grant_source } : {}),
    };
    const msgId = st.pushMessage({ role: "assistant", content: "", grantRequest: card });
    if (early) {
      if (!early.authoritative) {
        awaitingRemoteResolutionGrantIds.add(evt.grant_id);
        if (
          early.resolutionStatus === "approved" &&
          card.grant_source === "desktop_llm" &&
          Boolean(card.conversation_id) &&
          direction === "incoming" &&
          !resumedPeerGrantIds.has(evt.grant_id)
        ) {
          awaitingRemoteResumeGrantIds.add(evt.grant_id);
        }
      }
      finalizeRemoteGrantEffects(
        evt.grant_id,
        card,
        early.resolutionStatus,
        early.authoritative,
        early.originKind,
        early.errorCode,
      );
      return;
    }
    pendingPeerRequests.set(evt.grant_id, { msgId, card });
    return;
  }

  invalidateGrantMirror(evt.tab_id);
  // 本机授权 supersede 严格过滤 !origin && !grant_id，绝不误杀 B 端跨机执行授权卡。
  for (const m of st.messages) {
    if (
      m.grantRequest?.status === "pending" &&
      !m.grantRequest.origin &&
      !m.grantRequest.grant_id &&
      m.grantRequest.tab_id === evt.tab_id
    ) {
      st.updateMessage(m.id, {
        grantRequest: { ...m.grantRequest, status: "superseded" },
      });
    }
  }
  const msgId = st.pushMessage({
    role: "assistant",
    content: "",
    grantRequest: {
      tab_id: evt.tab_id,
      tab_label: agentTabLabel(evt.tab_id),
      agent_id: evt.agent_id,
      pid: evt.pid,
      status: "pending",
      ...(evt.conversation_id !== undefined ? { conversation_id: evt.conversation_id } : {}),
    },
  });
  pendingRequests.set(evt.tab_id, {
    msgId,
    agent_id: evt.agent_id,
    pid: evt.pid,
    ...(evt.conversation_id !== undefined ? { conversation_id: evt.conversation_id } : {}),
  });
}

// ─── 跨机授权卡(v2 节点协议)─────────────────────────────────────────────

export interface PeerGrantResolvedPayload {
  grant_id: string;
  device_id: string;
  pane_id: string;
  agent_id: string;
  generation: string;
  origin_kind?: "desktop_llm" | "im_channel" | "todo_dock" | "direct_slash";
  resolution:
    | { status: "approved" | "approved_and_executed" | "denied" | "expired" }
    | { status: "write_failed"; code: PeerErrorCode };
}

function rememberResumedGrant(grantId: string): void {
  resumedPeerGrantIds.add(grantId);
  if (resumedPeerGrantIds.size > 256) {
    const oldest = resumedPeerGrantIds.values().next().value;
    if (oldest !== undefined) resumedPeerGrantIds.delete(oldest);
  }
}

function isStalePeerGrantError(err: unknown): boolean {
  const msg = err instanceof Error ? err.message : String(err);
  if (/^entitlement:/i.test(msg)) return false;
  return /stale|expired|unknown|not_found|bad_request|out_of_scope|invalid.*grant|grant.*invalid|grant.*expired/i.test(
    msg,
  );
}

/** B 端 `local_exec` 跨机授权弹卡 → 统一经 handleControlGrantRequest 入流。 */
export function handlePeerRemoteGrantRequested(
  frame: PeerRemoteGrantRequestedFrame,
  event: PeerFrameEvent,
): void {
  if (
    typeof frame.grant_id !== "string" ||
    !frame.grant_id ||
    typeof frame.pane_id !== "string" ||
    !frame.pane_id ||
    typeof frame.agent_id !== "string" ||
    !frame.agent_id ||
    typeof frame.generation !== "string" ||
    !frame.generation ||
    typeof frame.preview !== "string"
  ) {
    return;
  }
  const deviceId =
    typeof frame.device_id === "string" && frame.device_id
      ? frame.device_id
      : event.from_device_id;
  void handleControlGrantRequest({
    tab_id: frame.pane_id,
    agent_id: frame.agent_id,
    pid: 0,
    grant_id: frame.grant_id,
    device_id: deviceId,
    device_name: typeof frame.device_name === "string" ? frame.device_name : undefined,
    generation: frame.generation,
    preview: frame.preview,
    direction: event.direction === "local_exec" ? "local_exec" : "incoming",
    grant_source: "local_exec",
  });
}

function triggerRemoteDesktopResume(gr: GrantRequest): void {
  const anchorConversationId = gr.conversation_id;
  const deviceId =
    gr.device_id ?? (typeof gr.origin === "object" && gr.origin ? gr.origin.deviceId : "");
  if (!anchorConversationId) return;
  if (
    !isNonEmptyString(gr.grant_id) ||
    !isNonEmptyString(deviceId) ||
    !isNonEmptyString(gr.tab_id) ||
    !isNonEmptyString(gr.agent_id) ||
    !isNonEmptyString(gr.generation)
  ) {
    toastGrantResumeFailed();
    return;
  }
  const deviceName =
    gr.device_name ??
    (typeof gr.origin === "object" && gr.origin ? gr.origin.deviceName : undefined);
  const remoteBinding: RemoteResumeBinding = {
    grantId: gr.grant_id,
    deviceId,
    ...(deviceName ? { deviceName } : {}),
    paneId: gr.tab_id,
    agentId: gr.agent_id,
    generation: gr.generation,
  };
  const resumeKey = remotePaneId(deviceId, gr.tab_id);
  const st = useStore.getState();
  if (!isTargetPaneAlive(resumeKey, remoteBinding)) {
    toastGrantResumeFailed();
    return;
  }
  if (anchorConversationId !== st.currentConversationId) {
    if (st.currentConversationId === "") toastGrantResumeFailed();
    else toast.warning(i18n.t("chat:grants.otherSessionContinue"));
    return;
  }
  if (!st.codingMode) {
    toastCodingOff();
    return;
  }
  if (st.llmStreaming) {
    registerDeferredResume(resumeKey, gr.agent_id, anchorConversationId, {
      remoteBinding,
    });
    advanceDeferredResumeGeneration(resumeKey);
    toast.info(i18n.t("chat:grants.deferredInfo"));
    return;
  }
  void deferredResumeGenerations.track(resumeKey, () => {
    const resumeGeneration = advanceDeferredResumeGeneration(resumeKey);
    dropDeferredResume(resumeKey);
    return fireGrantResume(
      resumeKey,
      gr.agent_id,
      anchorConversationId,
      resumeGeneration,
      remoteBinding,
    ).then((outcome) => {
      if (!isCurrentDeferredResumeGeneration(resumeKey, resumeGeneration)) {
        if (resumeGeneration.invalidatedBy === "session") toastForResumeOutcome("stale");
        else if (
          resumeGeneration.invalidatedBy === "superseded" &&
          outcome === "busy" &&
          deferredResumes.has(resumeKey)
        ) {
          toast.info(i18n.t("chat:grants.deferredQueued"));
        }
        return;
      }
      if (outcome === "busy") {
        if (!isRemoteResumeTargetAlive(resumeKey, remoteBinding)) {
          toastGrantResumeFailed();
          return;
        }
        const written = registerDeferredResume(
          resumeKey,
          gr.agent_id,
          anchorConversationId,
          { retrying: true, onlyIfAbsent: true, remoteBinding },
        );
        toast.info(
          i18n.t(written ? "chat:grants.deferredInfo" : "chat:grants.deferredQueued"),
        );
        return;
      }
      if (outcome !== "started") toastForResumeOutcome(outcome);
    });
  });
}

function remoteGrantNextStatus(
  resolutionStatus: RemoteGrantResolutionStatus,
): GrantRequest["status"] {
  if (resolutionStatus === "approved" || resolutionStatus === "approved_and_executed") {
    return "granted";
  }
  return resolutionStatus === "denied" ? "denied" : "expired";
}

function finalizeRemoteGrantEffects(
  grantId: string,
  gr: GrantRequest | undefined,
  resolutionStatus: RemoteGrantResolutionStatus,
  canResume: boolean,
  originKind?: PeerGrantResolvedPayload["origin_kind"],
  errorCode?: PeerErrorCode,
): void {
  if (resolutionStatus === "write_failed") {
    toast.error(
      errorCode === "ambiguous"
        ? i18n.t("chat:agentAccess.errors.peer_agent_ambiguous")
        : i18n.t("chat:agentAccess.errors.peer_agent_failed"),
    );
    return;
  }
  if (
    resolutionStatus === "approved" &&
    gr?.grant_source === "desktop_llm" &&
    (!originKind || originKind === "desktop_llm") &&
    Boolean(gr.conversation_id) &&
    typeof gr.origin === "object" &&
    gr.origin?.direction === "incoming" &&
    canResume &&
    !resumedPeerGrantIds.has(grantId)
  ) {
    rememberResumedGrant(grantId);
    triggerRemoteDesktopResume(gr);
  }
}

function applyRemoteGrantResolution(params: {
  grantId: string;
  deviceId: string;
  paneId: string;
  agentId: string;
  generation: string;
  resolutionStatus: RemoteGrantResolutionStatus;
  authoritative: boolean;
  originKind?: PeerGrantResolvedPayload["origin_kind"];
  errorCode?: PeerErrorCode;
}): void {
  const {
    grantId,
    deviceId,
    paneId,
    agentId,
    generation,
    resolutionStatus,
    authoritative,
    originKind,
    errorCode,
  } = params;
  if (
    !isNonEmptyString(grantId) ||
    !isNonEmptyString(deviceId) ||
    !isNonEmptyString(paneId) ||
    !isNonEmptyString(agentId) ||
    !isNonEmptyString(generation)
  ) {
    return;
  }
  const st = useStore.getState();
  const tracked = pendingPeerRequests.get(grantId);
  const msg = tracked
    ? st.messages.find((m) => m.id === tracked.msgId)
    : st.messages.find((m) => m.grantRequest?.grant_id === grantId);
  const gr = msg?.grantRequest;
  const candidateCard = gr ?? tracked?.card;
  if (!candidateCard) {
    awaitingRemoteResumeGrantIds.delete(grantId);
    awaitingRemoteResolutionGrantIds.delete(grantId);
    recordEarlyResolvedGrant({
      grantId,
      deviceId,
      paneId,
      agentId,
      generation,
      resolutionStatus,
      authoritative,
      originKind,
      errorCode,
    });
    return;
  }
  const cardDeviceId =
    candidateCard.device_id ??
    (typeof candidateCard.origin === "object" && candidateCard.origin ? candidateCard.origin.deviceId : "");
  if (
    cardDeviceId !== deviceId ||
    candidateCard.tab_id !== paneId ||
    candidateCard.agent_id !== agentId ||
    (candidateCard.generation ?? "") !== generation
  ) {
    return;
  }
  const nextStatus = remoteGrantNextStatus(resolutionStatus);

  const awaitingResume = authoritative ? awaitingRemoteResumeGrantIds.delete(grantId) : false;
  const awaitingResolution = authoritative ? awaitingRemoteResolutionGrantIds.delete(grantId) : false;
  const healable =
    candidateCard.status === "pending" ||
    (candidateCard.status === "expired" &&
      typeof candidateCard.origin === "object" &&
      candidateCard.origin !== null &&
      candidateCard.origin.direction === "incoming" &&
      (nextStatus === "granted" || nextStatus === "denied"));

  if (msg && gr && (healable || ((awaitingResume || awaitingResolution) && gr.status !== nextStatus))) {
    st.updateMessage(msg.id, {
      grantRequest: { ...gr, status: nextStatus },
    });
  }
  if (!authoritative) {
    awaitingRemoteResolutionGrantIds.add(grantId);
  }
  if (
    !authoritative &&
    resolutionStatus === "approved" &&
    candidateCard.grant_source === "desktop_llm" &&
    Boolean(candidateCard.conversation_id) &&
    typeof candidateCard.origin === "object" &&
    candidateCard.origin?.direction === "incoming" &&
    !resumedPeerGrantIds.has(grantId)
  ) {
    awaitingRemoteResumeGrantIds.add(grantId);
  }
  pendingPeerRequests.delete(grantId);

  finalizeRemoteGrantEffects(
    grantId,
    candidateCard,
    resolutionStatus,
    authoritative && (healable || awaitingResume),
    originKind,
    errorCode,
  );
}

/** peer `grant_sync` 帧入口 → 消解授权卡并在 Desktop LLM Approved 时自动续跑。 */
export function handlePeerGrantSync(
  frame: PeerGrantSyncFrame,
  event: PeerFrameEvent,
): void {
  if (
    !isNonEmptyString(frame.grant_id) ||
    !isNonEmptyString(event.from_device_id) ||
    !isNonEmptyString(frame.pane_id) ||
    !isNonEmptyString(frame.agent_id) ||
    !isNonEmptyString(frame.generation)
  ) {
    return;
  }
  if (frame.action === "resolved") {
    applyRemoteGrantResolution({
      grantId: frame.grant_id,
      deviceId: event.from_device_id,
      paneId: frame.pane_id,
      agentId: frame.agent_id,
      generation: frame.generation,
      resolutionStatus: frame.status ?? "expired",
      authoritative: true,
      errorCode: frame.code,
    });
  } else if (frame.action === "decision") {
    applyRemoteGrantResolution({
      grantId: frame.grant_id,
      deviceId: event.from_device_id,
      paneId: frame.pane_id,
      agentId: frame.agent_id,
      generation: frame.generation,
      resolutionStatus: frame.approved ? "approved" : "denied",
      authoritative: false,
    });
  }
}

/** Tauri `peer:grant-resolved` 事件入口。 */
export function handlePeerGrantResolvedEvent(payload: PeerGrantResolvedPayload): void {
  if (
    !payload ||
    !isNonEmptyString(payload.grant_id) ||
    !isNonEmptyString(payload.device_id) ||
    !isNonEmptyString(payload.pane_id) ||
    !isNonEmptyString(payload.agent_id) ||
    !isNonEmptyString(payload.generation)
  ) {
    return;
  }
  const res = payload.resolution;
  applyRemoteGrantResolution({
    grantId: payload.grant_id,
    deviceId: payload.device_id,
    paneId: payload.pane_id,
    agentId: payload.agent_id,
    generation: payload.generation,
    resolutionStatus: res.status,
    authoritative: true,
    originKind: payload.origin_kind,
    errorCode: res.status === "write_failed" ? res.code : undefined,
  });
}

/** 对端 bye / 离线 / 不兼容时立即清理该设备未决跨机授权卡，杜绝新会话僵尸复活。 */
export function failPeerGrantsForDevice(deviceId: string): void {
  if (!deviceId) return;
  for (const [key, entry] of Array.from(earlyResolvedGrants)) {
    if (entry.deviceId === deviceId) {
      earlyResolvedGrants.delete(key);
    }
  }
  const st = useStore.getState();
  for (const [grantId, tracked] of Array.from(pendingPeerRequests)) {
    const gr = tracked.card;
    const dev = gr.device_id ?? (typeof gr.origin === "object" && gr.origin ? gr.origin.deviceId : "");
    if (dev !== deviceId) continue;
    pendingPeerRequests.delete(grantId);
    awaitingRemoteResumeGrantIds.delete(grantId);
    awaitingRemoteResolutionGrantIds.delete(grantId);
    const msg = st.messages.find((m) => m.id === tracked.msgId);
    if (msg?.grantRequest?.status === "pending") {
      st.updateMessage(msg.id, {
        grantRequest: { ...msg.grantRequest, status: "expired" },
      });
    }
  }
  for (const m of useStore.getState().messages) {
    const gr = m.grantRequest;
    if (!gr || gr.status !== "pending") continue;
    const dev = gr.device_id ?? (typeof gr.origin === "object" && gr.origin ? gr.origin.deviceId : "");
    if (dev === deviceId) {
      if (gr.grant_id) {
        pendingPeerRequests.delete(gr.grant_id);
        awaitingRemoteResumeGrantIds.delete(gr.grant_id);
        awaitingRemoteResolutionGrantIds.delete(gr.grant_id);
      }
      useStore.getState().updateMessage(m.id, {
        grantRequest: { ...gr, status: "expired" },
      });
    }
  }
}

// peerSync 单槽注册收敛在 peerGrants.ts(独立接线模块):controlGrants
// 在 setup 链上(llmEventListener 静态 import),若此处静态 import
// peerSync 会让 peerSync 在测试 setup 阶段被缓存进 module registry,
// 毒化 peerSync 自身测试的 in-file listen mock(2026-10-16 实测回归)。
// task_state 槽由 handoffDispatch 占用,互不冲突 —— 每类帧一个槽,
// 后者顶替,见 peerSync.ts。

/** 补回合结局:"started" 之外,runAgent 的 "busy"/"failed" 原样带回;
 *  "no_credential" = 凭据闸拦下;"stale" = fire 时刻会话对账失败
 *  (deferred 专用,见 fireGrantResume);"error" = 动态 import / invoke
 *  抛错。结局处置交给调用方:立即路径一律 warning toast;deferred 路径
 *  "busy" 重新登记(见 flushDeferredGrantResumes)。 */
type GrantResumeOutcome =
  | "started"
  | "busy"
  | "failed"
  | "no_credential"
  | "stale"
  | "other_session"
  | "error";

/** 授权批准后的补回合发射器(respond 立即路径与 deferred 触发路径共用,
 *  2026-10-23 mid-turn 修复):动态 import(非顶层静态)与
 *  llmEventListener→codingMode 同一考虑,避免 setup 阶段真实模块抢先求值
 *  导致测试 mock 失效。
 *  `expectedConversationId` **必传**(2026-10-23 #129):两个调用点都传,
 *  曾经的 optional + undefined 分支是死代码,还会让未来新调用点静默绕过
 *  会话护栏 —— 这条护栏是 round-4/6 的修复核心,不能靠自觉。
 *  `generation` 同样必传:fire 前再核对 pane 代际,撤销 / 拒绝 / 新批准后的
 *  旧异步操作不得起跑;busy 回调只有在代际仍有效时才能重新登记。
 *  fire 时刻(import 落地、runAgent 之前)复核:stopAgent 先置 streaming
 *  false 后清 conv(llm.ts:1035 → :1052),flush 沿的同步对账对这条时序
 *  是假性通过;不复核的话,⏹/新对话后 runAgent 会建一个零上下文的新会话,
 *  把「重试刚才的写入」发给没有那次写入上下文的 AI。 */
function fireGrantResume(
  tabId: string,
  agentId: string,
  expectedConversationId: string,
  generation: ResumeGeneration,
  remoteBinding?: RemoteResumeBinding,
): Promise<GrantResumeOutcome> {
  return import("./llm")
    .then(async (m): Promise<GrantResumeOutcome> => {
      if (!isCurrentDeferredResumeGeneration(tabId, generation)) return "stale";
      // 凭据判定先于会话判定(2026-10-23 #129):两者同时不成立时,
      // 「会话已切换」的文案会引导用户「发一句话重试」,而发消息会先撞
      // Chat 的 apiKey 闸 —— 正确指引是「先配置凭据」。凭据闸单一实现在
      // modelStatus(Phase 3 Task 4):缺凭据(非内置 / 非本地 / 无 apiKey /
      // 非 OAuth)时,自动回合只会换回「请配置 apiKey」的报错。
      if (!hasUsableChatCredential(useStore.getState().llm)) return "no_credential";
      // 空串 = 卡片来自没有会话上下文的请求(⏹ 清空 conv 后的老卡 /
      // wire 缺字段) —— 视同「无法自动继续」丢弃 + 引导,与 flush 层的
      // 空串对账口径一致(round-4 review:此前「视同未知跳过」会让立即路径
      // 把零上下文的补发发进一个刚新建的会话)。
      if (expectedConversationId === "") {
        return "stale";
      }
      // 卡片来自其他会话(IM / 远端 / 另一个窗口):在本会话补发会让一个
      // 没有那次写入上下文的 AI 去「重试」—— fail-closed,并给可执行的
      // 指引(回到原会话继续),而不是笼统的「发一句话」。
      // 当前会话为空串(⏹ / 新对话把 conv 清掉)= 会话已结束,归 "stale"
      // (与历史文案 / 既有测试口径一致),不是「卡片属于别的会话」。
      const currentConversationId = useStore.getState().currentConversationId;
      if (currentConversationId !== expectedConversationId) {
        return currentConversationId === "" ? "stale" : "other_session";
      }
      const parsedRemote = parseRemotePaneId(tabId);
      if (parsedRemote && (!remoteBinding || !isRemoteResumeTargetAlive(tabId, remoteBinding))) {
        return "stale";
      }
      const liveRemote = parsedRemote ? getRunningAgent(tabId) : undefined;
      const tabDisplay = parsedRemote
        ? (liveRemote?.instanceId ?? parsedRemote.tabId)
        : agentTabLabel(tabId);
      const remoteDeviceName = liveRemote?.origin?.deviceName ?? remoteBinding?.deviceName;
      const agentTargetOverride =
        parsedRemote && remoteBinding
          ? {
              tabId,
              agentId: remoteBinding.agentId,
              displayName: liveRemote?.displayName ?? remoteBinding.agentId,
              label: liveRemote?.instanceId ?? parsedRemote.tabId,
              deviceId: remoteBinding.deviceId,
              ...(remoteDeviceName ? { deviceName: remoteDeviceName } : {}),
              generation: remoteBinding.generation,
            }
          : undefined;
      return m.runAgent({
        userText: i18n.t("chat:grants.hostGranted", {
          tab: tabDisplay,
          agent: agentId,
        }),
        displayText: i18n.t("chat:grants.hostGrantedDisplay"),
        messageKind: "host",
        ...(agentTargetOverride && remoteBinding
          ? {
              agentTargetOverride,
              isTargetCurrent: () => isRemoteResumeTargetAlive(tabId, remoteBinding),
            }
          : { agentTargetOverride: null }),
      });
    })
    .catch((e) => {
      console.error("[grants] auto-resume turn failed", e);
      return "error" as const;
    });
}

/** 补回合失败的可见性兜底(2026-10-23):凭据闸失败 / 会话已切换 / runAgent
 *  未起跑 / invoke 抛错,此前全部只有 console.error,用户看到的是「已授权
 *  但什么都没发生」—— 统一 warning toast 引导用户手动发一句让 AI 重试。
 *  注意刻意叠加:runAgent 的 "failed" 分支(entitlement 等)自己已弹过
 *  原因 banner/toast(llm.ts:893),本条补的是「下一步怎么办」的行动
 *  指引,两者语义不重复。 */
function toastGrantResumeFailed(): void {
  toast.warning(i18n.t("chat:grants.manualContinue"));
}

/** coding 模式已关闭时的补发处置(2026-10-23 #129,item 117):补出的 host
 *  回合没有 terminal_write 工具,模型只能回「做不了」—— 与其发一个必然
 *  失败的回合,不如直接给「手动继续」指引并说明原因。仍走 warning 级
 *  (行动指引),与 manualContinue 同级。 */
function toastCodingOff(): void {
  toast.warning(i18n.t("chat:grants.codingOff"));
}

function isRemoteResumeTargetAlive(
  resumeKey: string,
  binding: RemoteResumeBinding,
): boolean {
  const parsed = parseRemotePaneId(resumeKey);
  if (!parsed || parsed.deviceId !== binding.deviceId || parsed.tabId !== binding.paneId) {
    return false;
  }
  const info = getRunningAgent(resumeKey);
  return Boolean(
    info &&
      info.agentId === binding.agentId &&
      info.generation === binding.generation &&
      (!info.origin || info.origin.deviceId === binding.deviceId),
  );
}

/** 目标 pane 是否还活着(2026-10-23 #129,item 98):补发闸此前读的是
 *  **全局活动 pane** 的 shellAlive —— 活动 pane EOF 卡 false 时,被授权的
 *  健康 pane 也无法自动继续。按 paneId(即卡片 tab_id,见文件头)查终端
 *  镜像里该 pane 自己的 status。
 *  找不到该 pane 时退回全局 shellAlive:卡片可能来自已关闭的 pane(镜像与
 *  deferred 已随 close 清掉)或终端镜像尚未建好(启动早期),此时没有更强
 *  的信号,退回旧语义比新增一条静默丢弃更安全。 */
function isTargetPaneAlive(paneId: string, remoteBinding?: RemoteResumeBinding): boolean {
  if (parseRemotePaneId(paneId)) {
    if (!remoteBinding) return false;
    return isRemoteResumeTargetAlive(paneId, remoteBinding);
  }
  const st = useStore.getState();
  for (const tab of st.terminal.tabs) {
    const pane = tab.panes[paneId];
    if (pane) return pane.status !== "dead";
  }
  // 镜像里一个 pane 都没有 = 启动早期(终端镜像未建)才退回全局 signal;
  // 镜像非空但查不到该 pane = 它已被关闭 → dead。否则「await 窗口里 pane
  // 被关掉」会被全局 shellAlive 误判成活着,补出一个发往死 pane 的回合。
  const hasPaneMirror = st.terminal.tabs.some(
    (tab) => Object.keys(tab.panes).length > 0,
  );
  return hasPaneMirror ? false : st.shellAlive;
}

/** 按结局给指引(round-4 review):凭据缺失单独文案 —— 让用户「发一句话
 *  重试」会撞 Chat 的 apiKey 闸绕一圈,直接提示去配置;其余结局(会话已
 *  切换 / failed / error)沿用「手动发一句」。 */
function toastForResumeOutcome(outcome: GrantResumeOutcome): void {
  if (outcome === "no_credential") {
    toast.warning(i18n.t("chat:grants.needCredential"));
    return;
  }
  if (outcome === "other_session") {
    // 卡片属于别的会话:指引必须可执行(回到原会话),不能是「随便发一句」。
    toast.warning(i18n.t("chat:grants.otherSessionContinue"));
    return;
  }
  toastGrantResumeFailed();
}

function advanceDeferredResumeGeneration(tabId: string, reason?: ResumeGeneration["invalidatedBy"]): ResumeGeneration {
  return deferredResumeGenerations.advance(tabId, reason);
}

function isCurrentDeferredResumeGeneration(tabId: string, generation: ResumeGeneration): boolean {
  return deferredResumeGenerations.isCurrent(tabId, generation);
}

/** 登记一条 deferred 补发(等下一个 llmStreaming true→false 沿,机制见文件头
 *  deferredResumes 注释)。`retrying` = 已进入 busy 重试链,取更短的
 *  DEFERRED_RESUME_TTL_MS;首次等待(回合在途)取宽松的
 *  DEFERRED_RESUME_MAX_WAIT_MS(两条路径都设截止时间,见成员注释)。
 *  `onlyIfAbsent` = 不得顶掉更新的登记(同 tab 更晚的批准 / 已排队的
 *  重试链自有其会话锚点)。
 *  返回值 = 是否真的写入(2026-10-23 #129,item 103):被 `onlyIfAbsent`
 *  跳过时调用方**不得**再弹「会自动继续」的承诺 —— 既有条目可能是上一轮
 *  重试链的旧锚点(busyRetries 已达上限),承诺未必兑现。 */
function registerDeferredResume(
  tabId: string,
  agentId: string,
  conversationId: string,
  opts?: { retrying?: boolean; onlyIfAbsent?: boolean; remoteBinding?: RemoteResumeBinding },
): boolean {
  if (opts?.onlyIfAbsent && deferredResumes.has(tabId)) return false;
  deferredResumes.set(tabId, {
    agent_id: agentId,
    conversationId,
    busyRetries: 0,
    expiresAt:
      Date.now() +
      (opts?.retrying ? DEFERRED_RESUME_TTL_MS : DEFERRED_RESUME_MAX_WAIT_MS),
    ...(opts?.remoteBinding ? { remoteBinding: opts.remoteBinding } : {}),
  });
  // TabStrip 的撤销入口按「镜像 或 deferred」遍历(2026-10-23 #129,item 104),
  // 登记/清除都要让订阅者重渲染。
  notify();
  return true;
}

/** 清掉一条 deferred 登记并通知订阅者(有才通知)。 */
function dropDeferredResume(tabId: string): boolean {
  if (!deferredResumes.delete(tabId)) return false;
  deferredResumeGenerations.collect(tabId);
  notify();
  return true;
}

/** 卡片按钮入口:允许/拒绝。非 pending 卡片 no-op(重复点击/过期/被取代)。 */
export async function respondGrantRequest(messageId: string, allow: boolean): Promise<void> {
  const card = useStore.getState().messages.find((m) => m.id === messageId)?.grantRequest;
  if (!card) return;
  const lockKey =
    typeof card.origin === "object" && card.origin
      ? remotePaneId(card.device_id ?? card.origin.deviceId, card.tab_id)
      : card.tab_id;
  return deferredResumeGenerations.track(lockKey, () => respondGrantRequestInner(messageId, allow));
}
async function respondGrantRequestInner(
  messageId: string,
  allow: boolean,
): Promise<void> {
  const st = useStore.getState();
  const gr = st.messages.find((m) => m.id === messageId)?.grantRequest;
  if (!gr || gr.status !== "pending") return;
  const approvalGenerationAtClick = deferredResumeGenerations.get(gr.tab_id);
  const anchorConversationId = gr.conversation_id;
  if (typeof gr.origin === "object" && gr.origin) {
    const deviceId = gr.device_id ?? gr.origin.deviceId;
    const generation = gr.generation ?? "";
    if (!gr.grant_id || !deviceId || !generation) {
      if (gr.grant_id) pendingPeerRequests.delete(gr.grant_id);
      st.updateMessage(messageId, { grantRequest: { ...gr, status: "expired" } });
      return;
    }
    const trackResume =
      allow &&
      gr.grant_source === "desktop_llm" &&
      Boolean(anchorConversationId) &&
      gr.origin.direction === "incoming";
    if (trackResume) awaitingRemoteResumeGrantIds.add(gr.grant_id);
    awaitingRemoteResolutionGrantIds.add(gr.grant_id);
    const { peerGrantRespond } = await import("./peer");
    try {
      await peerGrantRespond({
        deviceId,
        grantId: gr.grant_id,
        paneId: gr.tab_id,
        agentId: gr.agent_id,
        generation,
        approved: allow,
      });
    } catch (err) {
      awaitingRemoteResumeGrantIds.delete(gr.grant_id);
      awaitingRemoteResolutionGrantIds.delete(gr.grant_id);
      if (isStalePeerGrantError(err)) {
        pendingPeerRequests.delete(gr.grant_id);
        const latest = useStore.getState().messages.find((m) => m.id === messageId)?.grantRequest;
        if (latest?.status === "pending") {
          useStore.getState().updateMessage(messageId, {
            grantRequest: { ...latest, status: "expired" },
          });
        }
      }
      throw err;
    }
    const current = useStore
      .getState()
      .messages.find((m) => m.id === messageId)?.grantRequest;
    if (!current || current.status !== "pending") return;
    st.updateMessage(messageId, {
      grantRequest: { ...gr, status: allow ? "granted" : "denied" },
    });
    pendingPeerRequests.delete(gr.grant_id);
    return;
  }
  await controlGrantRespond(gr.tab_id, gr.agent_id, gr.pid, allow);
  // 重读守卫:await 期间卡片可能已被同 tab 的新请求翻 superseded
  // (handleControlGrantRequest)。此时回写 granted/denied 会覆盖
  // superseded,且把旧 pid 的授权写进镜像 —— 直接放弃。
  // 已知边缘(同 configEditGrants.ts 的 round-2 Minor #4,暂不修):
  // await 期间卡片若被 capMessages 淘汰/会话清空(而非 superseded),
  // current 为 undefined,这里同样放弃回写,但 pendingRequests 条目没删
  // —— 下一次 reconcile 会补一张新 pending 卡;用户再点时
  // controlGrantRespond 幂等,Rust 侧自愈,仅是 UX 噪音。
  const current = useStore
    .getState()
    .messages.find((m) => m.id === messageId)?.grantRequest;
  if (!current) {
    // 2026-10-23 #129:await 期间卡片被 capMessages 淘汰 / 会话清空(而非
    // superseded)—— Rust 侧授权已落(controlGrantRespond 已经返回),
    // 但镜像与 deferred 都不会执行,是「授权已记录却什么都没发生」的
    // 静默路径(窗口窄但真实)。给 warning toast 让用户知道要手动继续。
    if (allow) toast.warning(i18n.t("chat:grants.respondCardGone"));
    return;
  }
  if (current.status !== "pending") {
    // superseded / 已终态 = 良性竞态(旧卡被新请求取代),不打扰用户。
    return;
  }
  st.updateMessage(messageId, {
    grantRequest: { ...gr, status: allow ? "granted" : "denied" },
  });
  pendingRequests.delete(gr.tab_id);
  if (!allow) {
    // 2026-10-23 #129(item 107):拒绝要**尊重** —— 拒绝的可能是 supersede
    // 后的新卡,此时先前登记的 deferred(锚在旧 pid 的会话)若留着,回合
    // 结束后仍会补发「用户已授权,请重试写入」→ 撞新 pid 未授权再弹一张卡。
    // 写本身被 Rust 挡下(非越权),但「显式拒绝」被无视是承诺不一致。
    // 真清掉一条已登记的承诺时说出来(不再静默)。
    advanceDeferredResumeGeneration(gr.tab_id, "cancelled");
    if (dropDeferredResume(gr.tab_id)) {
      toast.info(i18n.t("chat:grants.deferredCancelled"));
    }
    // 2026-09-22(spec §6.3,Task 8):拒绝时清掉该 pane 的待派发登记,
    // 条目保持 pending 等用户手动处理。动态 import 防环(handoffDispatch
    // 静态 import 本模块);登记清理非关键路径,失败静默。
    // 2026-10-10 round 2 review Important #1:待汇报登记同款清理 ——
    // 拒绝后悬挂残留会被后续同 tab 无关授权卡的批准误消费
    // (takePendingReport 命中 → 补跑汇总,把「请汇报进展」写进 agent)。
    void import("./handoffDispatch")
      .then((m) => {
        m.clearPendingDispatch(gr.tab_id);
        m.clearPendingReport(gr.tab_id);
      })
      .catch(() => {});
  }
  if (allow) {
    if (!isCurrentDeferredResumeGeneration(gr.tab_id, approvalGenerationAtClick)) return;
    // 所有批准分支在同一个同步点确立新旧顺序;之后的 await 只接受当前代际。
    const approvalGeneration = advanceDeferredResumeGeneration(gr.tab_id);
    grants.set(gr.tab_id, gr.agent_id);
    notify();
    // 2026-09-22(spec §6.3,Task 8,断层 3 修复):队列派发触发的授权,
    // 批准后分流回派发引擎重走完整派发(带验收接线),不起裸补回合 ——
    // 裸补回合会把任务写进 pane 执行而队列停留在 pending 无验收。
    // 动态 import 防环(同上)。
    const hd = await import("./handoffDispatch");
    if (!isCurrentDeferredResumeGeneration(gr.tab_id, approvalGeneration)) return;
    const pendingItemId = hd.takePendingDispatch(gr.tab_id);
    if (pendingItemId) {
      void hd.dispatchAgentTodoNow(pendingItemId);
      return;
    }
    // 2026-10-10(感知底座 spec §6):汇报回合触发的授权,批准后分流重跑
    // 汇总(这次已授权,自报能写进去)。队列派发分流优先(先注册先消费)。
    if (hd.takePendingReport(gr.tab_id)) {
      // .catch(round 11):占位前段的极端 reject 不冒 unhandled 噪音。
      void hd.fireProgressReport("grant_resume")
        .catch((e) => console.error("[queue] progress report failed", e));
      return;
    }
    // 2026-08-17 修复「点了授权还要再发一句已授权才继续」:请求授权
    // 的那个 agent 回合早已结束(工具结果让它提示用户授权后收场),
    // 点击允许只写 Rust 侧授权态,LLM 无感知,必须用户再发一句话才
    // 有新回合。这里自动补一个 host 回合,请 agent 重试被暂停的写入。
    const st2 = useStore.getState();
    if (!isTargetPaneAlive(gr.tab_id)) {
      // 2026-10-23:闸从全局 shellAlive 改为**目标 pane** 存活判定(item 98)
      // —— 活动 pane EOF 卡 false 时,被授权的健康 pane 也曾无法自动继续。
      // 目标 pane 确实已死时给 warning toast 引导手动发一句(不登记
      // deferred:回合边沿到达时 pane 还是死的,徒增悬挂账)。
      toastGrantResumeFailed();
      return;
    }
    if (!anchorConversationId) {
      // 协调工作由本机Scheduler在授权变化后重评估；单独请求的卡不补Chat。
      const authority = await coordinationSchedulingAuthority().catch(() => null);
      if (authority?.authority === "coordination" && authority.tombstone === false) return;
      // wire 缺会话归属的老卡 / peer 卡(2026-10-23 #129),以及空串
      // (2026-10-24 review:pty_tauri 的 control_grant_request 对派发路径
      // **刻意** emit `conversation_id: ""`,空串不是真会话 id):fail-closed
      // —— 不猜会话、不补发,只给「手动发一句」指引(授权本身已落 Rust)。
      toastGrantResumeFailed();
      return;
    }
    if (anchorConversationId !== st2.currentConversationId) {
      // 当前会话为空串(⏹ / 新对话把 conv 清掉)= 会话已结束,不是「卡片
      // 属于别的会话」—— 走通用的「手动发一句话」指引(与 fire 时刻的
      // `stale` 同口径)。
      if (st2.currentConversationId === "") {
        toastGrantResumeFailed();
        return;
      }
      // 卡片来自其他会话(IM 镜像 / 远端 / 另一个窗口):那张卡上的「继续」
      // 只在原会话里有上下文。登记 deferred 等于先承诺后反悔,直接给可执行
      // 指引(回到原会话),不补发。
      toast.warning(i18n.t("chat:grants.otherSessionContinue"));
      return;
    }
    if (!st2.codingMode) {
      // coding 模式已关闭 → 补出的 host 回合没有 terminal_write,模型只能回
      // 「做不了」(2026-10-23 #129,item 117;与 flush 同一条闸)。
      toastCodingOff();
      return;
    }
    const resumeGeneration = approvalGeneration;
    if (st2.llmStreaming) {
      // 2026-10-23 mid-turn 授权丢回合修复:授权卡在回合流式收尾窗口就
      // 可点击 —— 旧实现此刻直接跳过补回合,但在途回合通常说完「请授权」
      // 就结束,没有下一次 terminal_write 会「自然吃到新授权」,授权永久
      // 丢失(真实审计:授权后 11 小时无写入)。改为登记 deferred,由
      // llmStreaming true→false 沿补发(见文件底部订阅)。会话锚点取卡片
      // 自带的 wire conversation_id:flush 时若已换会话,新会话上下文里
      // 没有那次被暂停的写入,补发无意义(按此丢弃)。
      registerDeferredResume(gr.tab_id, gr.agent_id, anchorConversationId);
      toast.info(i18n.t("chat:grants.deferredInfo"));
      return;
    }
    // 立即路径同样带会话护栏(与 deferred 对称):上面的
    // await controlGrantRespond / import(handoffDispatch) 窗口里用户
    // 可能已 ⏹/新会话 —— 补回合不得落进零上下文的新会话。
    // 先清同 tab 的旧 deferred:不清理的话,残留条目会在下一个沿再补一次
    // 回合(本条已经立即补发),凭空多出一轮「请重试写入」。
    // 代际已在本批准路径同步推进,此后到达的旧回调不得删除或覆盖本次登记。
    dropDeferredResume(gr.tab_id);
    void deferredResumeGenerations.track(gr.tab_id, () => fireGrantResume(gr.tab_id, gr.agent_id, anchorConversationId, resumeGeneration).then(
      (outcome) => {
        if (!isCurrentDeferredResumeGeneration(gr.tab_id, resumeGeneration)) {
          if (resumeGeneration.invalidatedBy === "session") toastForResumeOutcome("stale");
          else if (resumeGeneration.invalidatedBy === "superseded" && outcome === "busy" && deferredResumes.has(gr.tab_id)) toast.info(i18n.t("chat:grants.deferredQueued"));
          return;
        }
        if (outcome === "busy") {
          // 2026-10-23 review round-6 阻塞 2:"busy" 不是终态。点击时刻还没
          // 在流式,但 await 窗口里别的回合可能已起跑(runAgent 入口同步置
          // streaming),或同会话有 IM 回合在途(host_turn_skipped)—— 这正是
          // deferred 路径会等过去、立即路径却当失败放弃的同一个条件。改为
          // 登记 deferred 复用有界重试 + TTL(两条路径就此对称),并给用户
          // 一条可见提示(点击后本来什么都不会发生)。
          // item 103:登记被 onlyIfAbsent 跳过时不承诺「会自动继续」——
          // 既有条目可能是旧锚点/已耗尽重试预算,改给中性排队提示。
          const written = registerDeferredResume(
            gr.tab_id,
            gr.agent_id,
            anchorConversationId,
            { retrying: true, onlyIfAbsent: true },
          );
          toast.info(
            i18n.t(written ? "chat:grants.deferredInfo" : "chat:grants.deferredQueued"),
          );
          return;
        }
        // 其余未起跑结局给 warning toast 兜底(2026-10-23,不再静默;
        // 凭据缺失走单独文案)。
        if (outcome !== "started") toastForResumeOutcome(outcome);
      },
    ));
  }
}

export function __resetGrantsForTests(): void {
  grants.clear();
  pendingRequests.clear();
  pendingPeerRequests.clear();
  awaitingRemoteResumeGrantIds.clear();
  awaitingRemoteResolutionGrantIds.clear();
  resumedPeerGrantIds.clear();
  earlyResolvedGrants.clear();
  deferredResumes.clear();
  deferredResumeGenerations.clear();
  subscribers.clear();
}

/** e2e 测试出口(2026-09-19 任务队列):授权镜像是本模块的内存态,Playwright
 *  页外无法 import;shim 经页内动态 import 拿到同一模块实例后调本函数,
 *  模拟「卡片已批准」的终态(不走 respondGrantRequest —— 那需要一张真实
 *  卡片 msgId 与 Rust control_grant_respond 往返)。 */
export function __grantForTests(tabId: string, agentId: string): void {
  grants.set(tabId, agentId);
  notify();
}

/** e2e 测试出口(2026-10-23,review round-8 minor):deferred resume 的登记数。
 *  给 spec 一个不依赖 toast 可见性(toast 5s 自动消失)的同步点。 */
export function __deferredResumeCountForTests(): number {
  return deferredResumes.size;
}

/** 只读测试出口：确认撤销后无在飞引用的代际条目已回收。 */
export function __deferredResumeGenerationCountForTests(): number {
  return deferredResumeGenerations.size;
}

function notify(): void {
  for (const fn of Array.from(subscribers)) fn();
}

// 孤儿对账(2026-08-17 修复):pending 授权卡片是「Rust 还在等
// control_grant_respond」的唯一 UI 入口。startNewChatSession 清空
// messages / capMessages 淘汰最旧消息时卡片消失,用户永远无法决策,
// LLM 永久挂起。这里把 pendingRequests 当作「messages 里 pending 卡片」
// 的派生态:messages 引用变化时检查 tracked msgId 是否还在,不在就补
// 一张新 pending 卡(决策权仍在用户,响应的是原 tab/agent/pid)。
// 订阅而非改 store:三条淘汰路径(新会话 / App.tsx 幽灵 session /
// capMessages)自动全覆盖,且避免 store ↔ 镜像模块的循环依赖。
function reconcilePendingGrantCards(): void {
  if (pendingRequests.size === 0 && pendingPeerRequests.size === 0) return;
  const st = useStore.getState();
  for (const [tabId, p] of Array.from(pendingRequests)) {
    if (st.messages.some((m) => m.id === p.msgId)) continue;
    // 先删再补:pushMessage 的 set 会同步触发本订阅(嵌套对账),
    // 若条目还在 map 里会被误判仍为孤儿 → 无限递归。
    pendingRequests.delete(tabId);
    const msgId = st.pushMessage({
      role: "assistant",
      content: "",
      grantRequest: {
        tab_id: tabId,
        tab_label: agentTabLabel(tabId),
        agent_id: p.agent_id,
        pid: p.pid,
        status: "pending",
        // 补卡必须带回原会话归属(2026-10-23 #129):否则补出来的卡批准后
        // 没有可证锚点,只能 fail-closed 不补发。
        ...(p.conversation_id !== undefined ? { conversation_id: p.conversation_id } : {}),
      },
    });
    pendingRequests.set(tabId, { ...p, msgId });
    // 每次调用只补一张卡就返回(round-2 review Important-1):pushMessage
    // 同步再触发本订阅,嵌套调用拿着最新 state 依次处理其余孤儿,自然
    // 终止。若带着进入时的 st 快照继续迭代,嵌套调用已补过卡的条目会被
    // 误判「msgId 不在 messages」→ 先 delete 掉嵌套刚注册的新条目,再
    // 补第二张卡 → 重复卡 + 一条无人跟踪的野卡(≥2 孤儿批量重置时)。
    return;
  }
  // 跨机授权卡同款对账(2026-10-16,Task 10):Rust 侧 PeerShared.pending
  // 仍在等批答,卡片被清必须补回,否则该派发永久挂起。卡片快照原样
  // 补回(origin/grant_id/preview 都是冻结数据,无需重取标签)。
  for (const [grantId, p] of Array.from(pendingPeerRequests)) {
    if (st.messages.some((m) => m.id === p.msgId)) continue;
    pendingPeerRequests.delete(grantId);
    const msgId = st.pushMessage({
      role: "assistant",
      content: "",
      grantRequest: p.card,
    });
    pendingPeerRequests.set(grantId, { msgId, card: p.card });
    return; // 同上:每次只补一张,嵌套对账处理其余
  }
}

useStore.subscribe((s, prev) => {
  if (s.messages !== prev.messages) reconcilePendingGrantCards();
});

/** llmStreaming true→false 沿:补发 deferred resume(2026-10-23 mid-turn
 *  授权丢回合修复,登记表见文件头 deferredResumes 注释)。
 *  **必须在沿的同步段执行**(不排队微任务):这是 deferred 抢到该边第一个
 *  回合槽的前提,顺序依赖见下方订阅注释。 */
function flushDeferredGrantResumes(): void {
  if (deferredResumes.size === 0) return;
  const st = useStore.getState();
  for (const [tabId, d] of Array.from(deferredResumes)) {
    const release = deferredResumeGenerations.retain(tabId);
    try {
      const resumeGeneration = deferredResumeGenerations.get(tabId);
      // 先 delete 再 fire:补发的 resume 回合自身会再置 streaming true→false,
      // 条目若还在 map 里会被自己的结束沿重入。通知订阅者让 TabStrip 的
      // 撤销角标随登记消失(2026-10-23 #129,item 104)。
      dropDeferredResume(tabId);
      // 会话对账第一层(同步早退):登记后用户新会话/切会话,新会话上下文里
      // 没有那次被暂停的写入,补回合只会让 AI 一头雾水 —— 丢弃并引导用户
      // 手动发一句。注意这层挡不住 stopAgent 时序(streaming false 先于
      // conv 清空,llm.ts:1035 → :1052),权威对账在 fire 时刻(fireGrantResume
      // 的 expectedConversationId);两层并存:本层为「早已切换」省一次 fire,
      // fire 层兜 ⏹/新对话的真实时序。
      if (d.conversationId !== st.currentConversationId) {
        // 与立即路径同口径:空串 = 无会话上下文(会话已结束)→ 通用指引;
        // 有值但不同 = 卡片属于别的会话 → 可执行指引(回到原会话)。
        if (!d.conversationId || st.currentConversationId === "") {
          toastGrantResumeFailed();
        } else {
          toast.warning(i18n.t("chat:grants.otherSessionContinue"));
        }
        continue;
      }
      // 截止时间(2026-10-23 #129,item 101):两种登记都带 expiresAt,只是
      // 档位不同(首次等待 30 分钟 / busy 重试链 5 分钟,见常量注释)——
      // 在途回合挂死不结束时,登记不会永久沉默等待。
      if (Date.now() > d.expiresAt) {
        toastGrantResumeFailed();
        continue;
      }
      // 以触发时刻为准复核目标 pane 是否还活着(2026-10-23 #129,item 98:
      // 不再读全局 shellAlive);凭据闸在 fireGrantResume 内复核。失败同样
      // 不再静默。
      if (!isTargetPaneAlive(tabId, d.remoteBinding)) {
        toastGrantResumeFailed();
        continue;
      }
      // coding 模式已关闭 → 补出的回合没有 terminal_write,模型只能回
      // 「做不了」(2026-10-23 #129,item 117)。不发这个必然失败的回合,
      // 直接给「手动继续 + 开启 coding 模式」的指引。
      if (!st.codingMode) {
        toastCodingOff();
        continue;
      }
      void deferredResumeGenerations.track(tabId, () =>
        fireGrantResume(
          tabId,
          d.agent_id,
          d.conversationId,
          resumeGeneration,
          d.remoteBinding,
        ).then((outcome) => {
          if (!isCurrentDeferredResumeGeneration(tabId, resumeGeneration)) {
            if (resumeGeneration.invalidatedBy === "session") toastForResumeOutcome("stale");
            else if (
              resumeGeneration.invalidatedBy === "superseded" &&
              outcome === "busy" &&
              deferredResumes.has(tabId)
            ) {
              toast.info(i18n.t("chat:grants.deferredQueued"));
            }
            return;
          }
          if (outcome === "busy") {
            if (
              parseRemotePaneId(tabId) &&
              (!d.remoteBinding || !isRemoteResumeTargetAlive(tabId, d.remoteBinding))
            ) {
              toastGrantResumeFailed();
              return;
            }
            // 同一沿多条 deferred(多 tab 同窗口批准)撞车:第一条的 resume
            // 回合已把 streaming 置回 true,本条撞 runAgent 入口闸;
            // host_turn_skipped(IM 在途让位)同归 busy。重新登记,等下一个
            // true→false 沿自然重试 —— 每个沿至多推进一格;超
            // MAX_DEFERRED_BUSY_RETRIES 放弃 + toast,不再无限挂账。
            // 不覆盖已有更新登记(同 tab 新授权卡批准后会写入新条目)。
            if (d.busyRetries >= MAX_DEFERRED_BUSY_RETRIES) {
              toastGrantResumeFailed();
              return;
            }
            if (!deferredResumes.has(tabId)) {
              deferredResumes.set(tabId, {
                ...d,
                busyRetries: d.busyRetries + 1,
                // 重试链的 5 分钟从**第一次** busy 起计,不随每次重试续期
                // (见 DEFERRED_RESUME_TTL_MS)。
                expiresAt: Math.min(d.expiresAt, Date.now() + DEFERRED_RESUME_TTL_MS),
              });
              notify();
              // 2026-10-23 #129(item 100):重登记此前对用户完全静默 —— 用户
              // 已被告知「回合结束后会自动继续」,若此后只从 IM 渠道互动,条目
              // 会一直挂到下次桌面回合。给一条中性排队提示,说明它还在等。
              toast.info(i18n.t("chat:grants.deferredQueued"));
            }
            return;
          }
          if (outcome !== "started") toastForResumeOutcome(outcome);
        }),
      );
    } finally {
      release();
    }
  }
}

// deferred 补发的触发订阅(2026-10-23):flush 必须在 streaming 边的
// **同步段**执行 —— 这是 deferred 抢到「该边第一个回合槽」的全部依据,
// 且依赖以下顺序(勿调换):
//   ① llm.ts:1035(stopAgent)/ llmEventListener.ts:1119(chat_finished)
//      都**先同步** `setLLMStreaming(false)` —— 本订阅在这一刻同步跑完
//      flush,fireGrantResume 期间的 `import("./llm")` 在此排队;
//   ② 之后才在 llm.ts:1040 / llmEventListener.ts:1522 排
//      `import("./codingMode")` 的微任务。
// 于是 deferred 的 runAgent 先于 codingMode 的补发落地。若顺序调换(先
// codingMode 后置 streaming,或把 flush 改成异步),codingMode 会先占掉
// streaming 槽,deferred 连续撞 busy,毫秒内烧光 MAX_DEFERRED_BUSY_RETRIES
// 的 3 次预算并 toast 放弃。controlGrants.test.ts 的
// 「flush 在 streaming 沿的同步段执行」用例钉住 ①(flush 同步取走条目的
// 断言),改异步排队会让它失败。
useStore.subscribe((s, prev) => {
  if (!prev.llmStreaming || s.llmStreaming) return;
  // 自造沿丢弃(2026-10-23 review round-7,round-8 收窄):flush 的触发条件
  // 「llmStreaming true→false 沿」**不等于**「一个真实回合结束」—— runAgent
  // 在回合起跑前的失败路径(建会话失败 / 代际自检 / conv-busy 预检 /
  // llm_chat 前置拒绝)会自己复位 streaming,凭空造出一条沿。若不跳过,
  // ≥2 条待办会互相点火,把 busy 重试预算在毫秒内烧光。
  // round-8 起改为**按沿打标**(见 ./streamingReset):只有 runAgent 明确
  // 标记的那条自造沿被跳过,补发尝试在飞期间到达的**真实**回合结束沿照常
  // 触发 —— round-7 的「在飞窗口全局抑制」会连真实沿一起吞掉(非 busy
  // 登记无 TTL,可能永远等不到下一个沿)。
  if (isSelfInducedStreamingReset()) return;
  flushDeferredGrantResumes();
});

// 会话切换清 deferred(2026-10-23 review round-3):busy 重登记的条目要等
// 下一个桌面 streaming 沿,期间用户可能已开新会话(chatSessionId 变)——
// 留着会在一次毫不相关的回合结束时冒出「授权已记录」的迟到 toast。
// 按会话语义丢弃,但**不再静默**(2026-10-23 review round-8 阻塞 2):用户
// 已被承诺「当前回合结束后会自动让 AI 继续」,无声作废等于骗人 —— 有登记
// 才提示,没有登记的常规新会话不该被打扰。
useStore.subscribe((s, prev) => {
  if (s.chatSessionId === prev.chatSessionId) return;
  for (const tabId of deferredResumeGenerations.keys()) {
    advanceDeferredResumeGeneration(tabId, "session");
  }
  if (deferredResumes.size === 0) return;
  deferredResumes.clear();
  for (const key of deferredResumeGenerations.keys()) deferredResumeGenerations.collect(key);
  notify();
  toast.info(i18n.t("chat:grants.sessionDropped"));
});
