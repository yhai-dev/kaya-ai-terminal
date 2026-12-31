// chat slash 命令层(2026-08-18):`/` 收归 kaya 自身命令空间,本地解析、
// 本地执行,不消耗 LLM 回合,与 codingMode 开关无关(显式用户动作,
// 零自动行为;codingMode 的 watcher 状态只做本地事实维护)。
// 注册表:/agents(列出运行中协同 agent + 卡片点击绑定)、/sessions(历史
// 对话 session 列表 + 卡片点击查看只读历史,数据源 audit trail)、/new
// (新建对话)、/memory stats（系统 Codex 记忆统计）、/compact（压缩当前线程）、/help。
// 未知 /命令:已绑定目标时原文转发(写入其输入行并回车,等价终端手敲),
// 未绑定时报错指引。绑定是会话级内存态(store.agentTarget),新会话清空。
// spec: docs/superpowers/specs/2026-08-18-chat-slash-commands-and-agent-forwarding-design.md
//     + docs/superpowers/specs/2026-08-18-chat-slash-sessions-and-new-design.md
import i18n from "i18next";
import { isTerminalOnlyAgent } from "./antigravity";
import { useStore, paneLabel, type AgentTargetBinding, type AgentsNotice } from "./store";
import { auditListSessions, auditReadSession, codingTargets, agentCommand } from "./tauri";
import { applyUserInputGuard, truncateToUtf8Bytes } from "./userInputGuard";
import type { ScrubRedaction } from "./scrubber";
import { recordEvent } from "./audit";
import { showToast } from "./toast";
import { newChatSession } from "./newChatSession";
import { formatMonthDayTime } from "./text";
import { clearAgentActivity } from "./agentActivity";
import { getRunningAgent, listRunningAgents, parseRemotePaneId } from "./runningAgents";
import { peerAgentWrite, PEER_WRITE_TEXT_MAX_BYTES, type PeerErrorCode } from "./peer";
import { listPeerDevices, peerDeviceLabel } from "./peerSync";
import { handleControlGrantRequest } from "./controlGrants";
import { readSharedMemory, sharedMemoryErrorKey, sharedMemoryLabel } from "./codexMemory";
import { buildChatOptions, llmCompactConversation } from "./llmClient";
import { isChatModelSelectionMissing, chatModelSelectionError } from "./modelLibrary";
import {
  codexModelConfigurationChanged,
  parseCodexRuntimeErrorCode,
  formatCodexRuntimeError,
} from "./codexRuntime";
import { localizeChatError } from "./agentErrors";
import { entitlementFriendlyText, isEntitlementError, useAuth } from "./auth";
import { keychainTransientText } from "./platform";

// 2026-08-20 tab/pane 失配修复:实现收敛到 store.ts 的单一 paneLabel
// (遍历各 tab 的 panes map 按 paneId 寻址),此处仅对外重导出 ——
// controlGrants/interactionNotices 的卡片 {{tab}} 标签用同一份,防三份
// 副本漂移。后端的 tab_id 实为 paneId(Terminal.tsx createShellSession
// 传 tab_id: paneId)。
export { paneLabel };

/** 绑定失效类错误(Rust 文案子串)→ 自动清绑定并提示重新 /agents。
 *  绑定的是「agent pane」,agent 退出(回普通 shell)同样算失效;
 *  Round2 I-1:同 pane 前台切到别的 agent(身份比对失败)同样失效。 */
function isBindingStaleError(msg: string): boolean {
  return (
    msg.startsWith("unknown tab_id") ||
    msg.includes("PTY 已关闭") ||
    msg.includes("前台不是受支持的 AI CLI") ||
    msg.includes("前台已切换")
  );
}

function showForwardError(message: string): void {
  if (message === "agent_input_unsupported" || isBindingStaleError(message)) {
    const state = useStore.getState();
    state.setAgentTarget(null);
    state.setPendingAgentTargetNote(null);
    showToast("error", message === "agent_input_unsupported"
      ? i18n.t("chat:agentAccess.useNativeTerminal")
      : i18n.t("chat:commands.bindingStale", { error: message }));
    return;
  }
  showToast("error", message);
}

/** Chat.handleSend 的第一道短路:返回 true = 已消费(不再走 LLM)。
 *  命令名大小写不敏感(/HELP 与 /help 等效,与 slashCommands 菜单的
 *  filter 一致;未知命令转发仍用原文 text)。
 *  同步点:新增 kaya 命令分支时,slashCommands.ts 的 SLASH_COMMANDS
 *  菜单注册表必须一起加(菜单只是入口,执行在本函数)。 */
export function tryChatCommand(text: string): boolean {
  if (!text.startsWith("/")) return false;
  const head = text.split(/\s+/)[0]!.toLowerCase();
  // 裸 "/":没有命令名,无可执行/可转发内容 —— 已绑定目标时原先会落到
  // agentCommand → Rust 长度校验,报「命令长度须在 2 到 200 字节之间」,
  // 不可行动(2026-08-18 终审 minor fix)。这里本地拦截,给可行动指引。
  if (head === "/") {
    showToast("error", i18n.t("chat:commands.emptyCommand"));
    return true;
  }
  if (head === "/agents") {
    void showAgentsCard();
    return true;
  }
  if (head === "/new") {
    // 与顶栏 NewSessionButton / AppMenu「新对话」共用同一入口
    // (newChatSession = stopAgent + startNewChatSession),防逻辑漂移。
    // 新 session 消息列表已清空,确认走 toast 而非 pushMessage。
    newChatSession();
    showToast("info", i18n.t("chat:commands.newCreated"));
    return true;
  }
  if (head === "/sessions") {
    void showSessionsCard();
    return true;
  }
  if (head === "/memory") {
    void runMemoryCommand(text);
    return true;
  }
  if (head === "/compact") {
    void runCompact();
    return true;
  }
  if (head === "/help") {
    useStore.getState().pushMessage({
      role: "assistant",
      content: i18n.t("chat:commands.help"),
    });
    return true;
  }
  void forwardAgentCommand(text);
  return true;
}

/** `/agents`:查询运行中协同 agent,推 agentsNotice 卡片。
 *  wire 是 snake_case(codingTargets 的 AgentTarget),卡片 facet 用
 *  camelCase(AgentsNotice.items),这里显式逐字段映射。
 *  Round3 M-2:pane 标题是用户/程序可控内容(OSC 0),与转发 host 卡片
 *  同一纪律 —— 入 store(含 localStorage 持久化)前逐项过 aggressive
 *  input guard,各 label 的 redactions 聚合进消息级 redactions。 */
async function showAgentsCard(): Promise<void> {
  let targets;
  try {
    targets = await codingTargets();
  } catch (e) {
    showToast("error", e instanceof Error ? e.message : String(e));
    return;
  }
  const st = useStore.getState();
  // 逐 label 聚合 redactions(Map<category, count>,同 scrubber 的聚合
  // 语义),合并进消息级 redactions —— 持久化元数据(随消息落
  // localStorage,供审计/未来展示)。卡片消息 role 是 assistant,user
  // badge gate(MessageItem `m.role === "user"`)不命中,故无需 badge
  // 展示 —— 卡片内 label 已内联 [REDACTED:…] 标记,信息不丢。
  const redactionCounts = new Map<string, number>();
  const seenTabIds = new Set<string>();
  const items: AgentsNotice["items"] = [];
  for (const t of targets) {
    if (isTerminalOnlyAgent(t.agent_id)) continue;
    const guarded = applyUserInputGuard(paneLabel(t.tab_id), "aggressive");
    for (const r of guarded.redactions) {
      redactionCounts.set(r.category, (redactionCounts.get(r.category) ?? 0) + r.count);
    }
    seenTabIds.add(t.tab_id);
    items.push({
      tabId: t.tab_id,
      agentId: t.agent_id,
      displayName: t.display_name,
      waiting: t.waiting,
      label: guarded.text,
    });
  }
  const devices = listPeerDevices();
  for (const agent of listRunningAgents()) {
    if (!agent.origin || isTerminalOnlyAgent(agent.agentId)) continue;
    if (seenTabIds.has(agent.paneId)) continue;
    const peer = devices.find((d) => d.device_id === agent.origin!.deviceId);
    if (!peer?.online || peer.incompatible_version) continue;
    const guardedLabel = applyUserInputGuard(agent.instanceId, "aggressive");
    const guardedDevice = applyUserInputGuard(
      peerDeviceLabel(agent.origin.deviceId, agent.origin.deviceName),
      "aggressive",
    );
    for (const r of [...guardedLabel.redactions, ...guardedDevice.redactions]) {
      redactionCounts.set(r.category, (redactionCounts.get(r.category) ?? 0) + r.count);
    }
    seenTabIds.add(agent.paneId);
    items.push({
      tabId: agent.paneId,
      agentId: agent.agentId,
      displayName: agent.displayName,
      waiting: agent.state === "waiting",
      label: guardedLabel.text,
      deviceId: agent.origin.deviceId,
      deviceName: guardedDevice.text,
      generation: agent.generation,
      ...(agent.accessMode === "observe" || agent.accessMode === "control"
        ? { accessMode: agent.accessMode }
        : {}),
    });
  }
  const redactions = Array.from(redactionCounts.entries())
    .map(([category, count]) => ({ category, count }))
    .sort((a, b) => a.category.localeCompare(b.category));
  st.pushMessage({
    role: "assistant",
    content: "",
    agentsNotice: { items },
    redactions: redactions.length > 0 ? redactions : undefined,
  });
}

/** 历史查看渲染常量:最多回看最近 100 条对话事件,单条文本 2000
 *  UTF-8 字节,整条约 48KiB 总量上限(消息体还有 64KiB 截断分支,
 *  这里留余量;超限在尾部标注)。 */
const HISTORY_MAX_EVENTS = 100;
const HISTORY_TEXT_BYTES = 2000;
const HISTORY_TOTAL_BYTES = 48 * 1024;
/** 卡片列表上限(见 showSessionsCard 的 review 修复注释)。 */
const SESSIONS_CARD_LIMIT = 50;

/** `/sessions`:列出历史对话 session(audit trail 投影),推 sessionsNotice
 *  卡片。wire 是 snake_case(SessionMeta),卡片 facet 用 camelCase,显式
 *  逐字段映射(同 showAgentsCard 纪律)。 */
async function showSessionsCard(): Promise<void> {
  const st = useStore.getState();
  let metas;
  try {
    metas = await auditListSessions(st.chatSessionId);
  } catch (e) {
    showToast("error", e instanceof Error ? e.message : String(e));
    return;
  }
  const items = metas
    .map((s) => ({
      sessionId: s.session_id,
      startedAt: s.started_at,
      userInputs: s.user_inputs,
      isCurrent: s.is_open,
    }))
    .sort((a, b) => b.startedAt - a.startedAt)
    // review 修复:audit_list_sessions 后端无上限,重用户几百个 session
    // 会撑大卡片 + localStorage 持久化 —— 只列最近 50 个(卡片是「快速
    // 回顾入口」,不是全量清单;更早的仍可被别的途径触达)。
    .slice(0, SESSIONS_CARD_LIMIT);
  st.pushMessage({
    role: "assistant",
    content: "",
    sessionsNotice: { items },
  });
}

/** 卡片「查看」:读该 session 的 audit 事件,把 user-input / assistant-turn
 *  重建为一条只读 markdown 历史消息。
 *  隐私纪律:audit 文本写入时已 scrub + truncate,但 messages 会进 LLM
 *  上下文与 localStorage —— 渲染前每条文本仍过 aggressive input guard
 *  (纵深防御,同 /agents label),redactions 聚合进消息级元数据。 */
/** 同一 session 的查看请求在途标记(2026-08-18 复审 Minor-5 修复):防
 *  双击「查看」连推两条重复历史消息。请求结束后无论成败都移除。 */
const sessionLoadsInFlight = new Set<string>();

export async function viewSessionFromCard(sessionId: string): Promise<void> {
  if (sessionLoadsInFlight.has(sessionId)) return;
  sessionLoadsInFlight.add(sessionId);
  try {
    await viewSessionFromCardInner(sessionId);
  } finally {
    sessionLoadsInFlight.delete(sessionId);
  }
}

async function viewSessionFromCardInner(sessionId: string): Promise<void> {
  let events: unknown[];
  try {
    events = await auditReadSession(sessionId);
  } catch (e) {
    showToast("error", e instanceof Error ? e.message : String(e));
    return;
  }
  const turns: { ts: number; role: "user" | "assistant"; text: string }[] = [];
  for (const e of events) {
    // audit_read_session 返回 unknown[](跨版本 JSONL,字段可能缺失),
    // 用宽松结构类型 narrow,不直接 cast 到判别联合(两类事件 kind 不同,
    // 直接 & 会塌成 never)。
    const ev = e as { kind?: unknown; ts?: unknown; text?: unknown };
    const text = typeof ev.text === "string" ? ev.text : "";
    // review 修复(M4 + Minor-2):user-input 与 assistant-turn 一视同仁 ——
    // 空/纯空白文本事件直接跳过,不渲染无内容的「**你** · 时间」空块。
    if (!text.trim()) continue;
    if (ev.kind === "user-input") {
      turns.push({ ts: typeof ev.ts === "number" ? ev.ts : 0, role: "user", text });
    } else if (ev.kind === "assistant-turn") {
      turns.push({ ts: typeof ev.ts === "number" ? ev.ts : 0, role: "assistant", text });
    }
  }
  turns.sort((a, b) => a.ts - b.ts);
  if (turns.length === 0) {
    useStore.getState().pushMessage({
      role: "assistant",
      content: i18n.t("chat:commands.historyEmpty", { sessionId }),
    });
    return;
  }
  const shown = turns.slice(-HISTORY_MAX_EVENTS);
  const redactionCounts = new Map<string, number>();
  const parts: string[] = [
    `### ${i18n.t("chat:commands.historyTitle", { sessionId, count: turns.length })}`,
    "",
    i18n.t("chat:commands.historyFromAudit"),
    "",
  ];
  // 保留集选择(review 复审修复,2026-08-18):
  //  - 从**最新**往回累计字节预算 —— 历史查看里最新对话最相关,48KiB
  //    超限时丢旧不丢新(此前的升序正序累计会丢最新的对话,倒果为因);
  //  - 每块**先 scrub 后 truncate**(userInputGuard.ts:4 的不变量:
  //    secret 骑在 2000 字节截断边界时,先截断会把 secret 切半,scrubber
  //    的正则对残缺片段失配 → 半截 secret 泄漏。audit 文本虽在写入时已
  //    scrub,此处是纵深防御,顺序仍须符合项目规则);
  //  - 字节上限判定在 guard 之后、redactions 统计之前(I2):被上限丢掉的
  //    块不污染消息级脱敏计数;
  //  - redactions 按「渲染后可见的占位符」统计(复审 Minor-1):guard 的
  //    redactions 覆盖整段原文,2000 字节截断可能切掉边界外的占位符 ——
  //    直接数 t.text 里可见的 [REDACTED:<category>] 标记,与展示内容
  //    严格一致(格式见 scrubber.ts:676)。
  const selected: string[] = [];
  let budget = HISTORY_TOTAL_BYTES;
  for (let i = shown.length - 1; i >= 0; i--) {
    const turn = shown[i]!;
    const guarded = applyUserInputGuard(turn.text, "aggressive");
    const t = truncateToUtf8Bytes(guarded.text, HISTORY_TEXT_BYTES);
    const roleLabel =
      turn.role === "user"
        ? i18n.t("chat:message.role.user")
        : i18n.t("chat:message.role.assistant");
    let block = `**${roleLabel}** · ${formatMonthDayTime(turn.ts)}\n\n${t.text}`;
    if (t.wasTruncated) {
      block += `\n\n${i18n.t("chat:commands.historyTruncated")}`;
    }
    const blockBytes = new TextEncoder().encode(block).length;
    if (budget - blockBytes < 0) {
      break;
    }
    budget -= blockBytes;
    for (const m of t.text.matchAll(/\[REDACTED:([a-z0-9-]+)\]/g)) {
      const cat = m[1]!;
      redactionCounts.set(cat, (redactionCounts.get(cat) ?? 0) + 1);
    }
    selected.push(block);
  }
  // 倒序选完后翻回时间升序渲染。
  selected.reverse();
  for (const block of selected) {
    parts.push(block, "");
  }
  const omittedTotal = turns.length - selected.length;
  if (omittedTotal > 0) {
    parts.push(i18n.t("chat:commands.historyOmitted", { count: omittedTotal }));
  }
  const redactions = Array.from(redactionCounts.entries())
    .map(([category, count]) => ({ category, count }))
    .sort((a, b) => a.category.localeCompare(b.category));
  useStore.getState().pushMessage({
    role: "assistant",
    content: parts.join("\n").trimEnd(),
    redactions: redactions.length > 0 ? redactions : undefined,
  });
}

/** 绑定核心(2026-09-14 抽出):/agents 卡片与 Agents 侧栏共用。
 *  换绑便签 + toast 语义与原 bindAgentTargetFromCard 一致。 */
export function bindAgentTarget(binding: AgentTargetBinding): void {
  if (isTerminalOnlyAgent(binding.agentId)) return;
  const st = useStore.getState();
  const prev = st.agentTarget;
  const isSwitch = prev !== null && prev.tabId !== binding.tabId;
  if (isSwitch) {
    // 跨 tab 换绑:不同 tab 大概率是不同项目/上下文 —— 留一次性便签给
    // LLM(下条出站消息 prepend,见 llm.ts runAgent),不强制清上下文
    // (同项目多 agent 是常见用法)。label 是结构化实例 ID(三处统一
    // 把手,2026-09-14)或过 guard 的卡片 item.label(未登记回退)。
    st.setPendingAgentTargetNote(
      i18n.t("chat:commands.targetSwitchedNote", {
        fromTab: prev!.label,
        fromAgent: prev!.displayName,
        toTab: binding.label,
        toAgent: binding.displayName,
      }),
    );
  }
  st.setAgentTarget(binding);
  // 切换时只发切换 toast(含新目标),不再叠加 bound toast(双 toast 噪音)。
  // toast.ts 的 ToastKind 只有 error/warning/info,绑定成功用 info。
  showToast(
    "info",
    isSwitch
      ? i18n.t("chat:commands.targetSwitchedToast", { label: binding.label, agent: binding.displayName })
      : i18n.t("chat:commands.bound", { label: binding.label, agent: binding.displayName }),
  );
}

/** 卡片点击绑定:只写绑定态,不回写卡片 —— 卡片头部由 live agentTarget
 *  narrow selector 订阅驱动(Round2 M-1),updateMessage 回写已无读者
 *  (Round3 删除 boundTabId 死字段)。历史卡片的按钮保持可点(重新绑定
 *  无害,失效由转发侧 fail-closed 兜底)。 */
export function bindAgentTargetFromCard(messageId: string, tabId: string): void {
  const st = useStore.getState();
  const m = st.messages.find((x) => x.id === messageId);
  const item = m?.agentsNotice?.items.find((i) => i.tabId === tabId);
  if (!item) return;
  const live = getRunningAgent(tabId);
  if (item.deviceId || parseRemotePaneId(tabId)) {
    const parsedRemote = parseRemotePaneId(tabId);
    const peer = item.deviceId
      ? listPeerDevices().find((d) => d.device_id === item.deviceId)
      : undefined;
    const validRemote = Boolean(
      parsedRemote &&
        typeof item.deviceId === "string" &&
        item.deviceId.length > 0 &&
        parsedRemote.deviceId === item.deviceId &&
        typeof item.generation === "string" &&
        item.generation.length > 0 &&
        live &&
        live.origin?.deviceId === item.deviceId &&
        live.agentId === item.agentId &&
        live.generation === item.generation &&
        peer?.online &&
        !peer.incompatible_version,
    );
    if (!validRemote) {
      showToast("error", i18n.t("chat:commands.peerForwardBadTarget"));
      return;
    }
  }
  const binding: AgentTargetBinding = {
    tabId,
    agentId: item.agentId,
    displayName: item.displayName,
    // 2026-09-14 三处统一把手(spec §3):agent 已登记进 runningAgents
    // 时 label 用结构化实例 ID(`<display_name> #序号`,与侧栏卡片 /
    // 交互通知卡片同一把手);未登记(boot 盲窗等旧路径)回退卡片
    // item.label,行为对旧路径零回归。
    label: live?.instanceId ?? item.label,
    ...(item.deviceId
      ? {
          deviceId: item.deviceId,
          deviceName: live?.origin?.deviceName ?? item.deviceName,
          generation: item.generation,
        }
      : {}),
  };
  bindAgentTarget(binding);
}

/** 卡片「解除」:清绑定态 + 一次性切换便签 —— 头部解除按钮由 live
 *  订阅驱动,清绑后即时消失,无需(也不能)回写某一张具体卡片(messageId
 *  无读者)。便签随绑定一起清:换绑 A→B 写了便签后再解除,便签不应再
 *  存活到下一条 LLM 消息(目标已变回「未绑定」,旧切换提示只会误导)。 */
export function unbindAgentTarget(): void {
  // 2026-08-28(Minor-3):解绑同时清该 tab 的「最近状态」锚点 —— 否则
  // agent_exited 记录残留,手动重新绑定同 tab 后绑定前缀仍显示
  // 「最近状态:已退出(N 分钟前)」。agentActivity 是无依赖叶子模块,
  // 静态 import 不成环。
  const target = useStore.getState().agentTarget;
  if (target) clearAgentActivity(target.tabId);
  useStore.getState().setAgentTarget(null);
  useStore.getState().setPendingAgentTargetNote(null);
  showToast("info", i18n.t("chat:commands.unbound"));
}

/** 本地 Agent 的直接指令通道:显式 target + 原文,复用 Rust 身份复验。
 *  调用方负责各自的展示与审计;remote target 和超长文本在 IPC 前拒绝。 */
export function executeAgentCommand(
  target: AgentTargetBinding,
  text: string,
): Promise<void> {
  if (target.deviceId || parseRemotePaneId(target.tabId)) {
    throw new Error(i18n.t("chat:agentWorkspace.remoteCommandUnsupported"));
  }
  if (new TextEncoder().encode(text).length > 200) {
    throw new Error(i18n.t("chat:commands.commandTooLong"));
  }
  return agentCommand(target.tabId, text, target.agentId);
}

/** 未知 /命令 转发:绑定态 → 本机 agent_command / 远程 peerAgentWrite。 */
async function forwardAgentCommand(text: string): Promise<void> {
  const target = useStore.getState().agentTarget;
  if (!target) {
    showToast("error", i18n.t("chat:commands.noBinding"));
    return;
  }
  if (target.deviceId || parseRemotePaneId(target.tabId)) {
    await forwardRemoteSlashCommand(text, target);
    return;
  }
  let errMsg: string | null = null;
  try {
    await executeAgentCommand(target, text);
  } catch (e) {
    errMsg = e instanceof Error ? e.message : String(e);
  }
  if (errMsg !== null) {
    showForwardError(errMsg);
    return;
  }
  // host 卡片:user role + kind "host"(复用 MessageItem 灰底 banner),
  // 整段文本过 input guard(硬底线:命令参数与 pane 标题都是用户可控
  // 内容),redactions 照带。不调 runAgent,不耗 LLM 回合;卡片 ≤300
  // 字节量级,不会触发 64KiB 截断分支。
  const card = i18n.t("chat:commands.forwarded", {
    label: paneLabel(target.tabId),
    agent: target.displayName,
    text,
  });
  const guarded = applyUserInputGuard(card, "aggressive");
  useStore.getState().pushMessage({
    role: "user",
    content: guarded.text,
    redactions: guarded.redactions.length > 0 ? guarded.redactions : undefined,
    kind: "host",
  });
  // Round2 M-2:转发成功也记 user-input 审计事件 —— 与 taskIntent 路径
  // (Chat.tsx)同一纪律,防转发动作在审计轨迹里留空洞。文本用 guard
  // 后的同一份(命令参数可能带 PII/密钥,不落原文)。
  recordEvent({
    kind: "user-input",
    ts: Date.now(),
    sessionId: useStore.getState().chatSessionId,
    text: guarded.text,
    redactions: guarded.redactions.length > 0 ? guarded.redactions : undefined,
  });
}

interface RemoteSlashBindingSnapshot {
  deviceId?: string;
  tabId?: string;
  agentId?: string;
  generation?: string;
}

function clearStaleRemoteBinding(expected?: RemoteSlashBindingSnapshot): void {
  const st = useStore.getState();
  const current = st.agentTarget;
  const matchesExpected =
    !expected ||
    (current !== null &&
      current.deviceId === expected.deviceId &&
      current.tabId === expected.tabId &&
      current.agentId === expected.agentId &&
      current.generation === expected.generation);
  if (matchesExpected) {
    st.setAgentTarget(null);
    st.setPendingAgentTargetNote(null);
  }
  showToast("error", i18n.t("chat:commands.peerForwardBadTarget"));
}

function showRemoteSlashError(
  code: PeerErrorCode,
  expected?: RemoteSlashBindingSnapshot,
): void {
  if (code === "stale_instance" || code === "out_of_scope") {
    clearStaleRemoteBinding(expected);
    return;
  }
  if (code === "access_denied") {
    showToast("error", i18n.t("chat:agentAccess.errors.peer_agent_denied"));
    return;
  }
  if (code === "bad_request") {
    showToast("error", i18n.t("chat:agentAccess.errors.peer_agent_bad_request"));
    return;
  }
  if (code === "busy") {
    showToast("error", i18n.t("chat:agentAccess.errors.peer_agent_busy"));
    return;
  }
  if (code === "ambiguous") {
    showToast("error", i18n.t("chat:agentAccess.errors.peer_agent_ambiguous"));
    return;
  }
  showToast("error", i18n.t("chat:agentAccess.errors.peer_agent_failed"));
}

/** 远程未知 /xxx 斜杠命令直传:走 v2 peer_agent_write(queueOnGrant: true,
 *  origin: direct_slash),需要远程授权时统一落成跨机授权卡。 */
async function forwardRemoteSlashCommand(
  text: string,
  target: AgentTargetBinding,
): Promise<void> {
  const deviceId = target.deviceId;
  const parsed = parseRemotePaneId(target.tabId);
  const expected: RemoteSlashBindingSnapshot = {
    deviceId: target.deviceId,
    tabId: target.tabId,
    agentId: target.agentId,
    generation: target.generation,
  };
  if (
    !deviceId ||
    !parsed ||
    parsed.deviceId !== deviceId ||
    !target.agentId ||
    !target.generation
  ) {
    clearStaleRemoteBinding(expected);
    return;
  }
  const device = listPeerDevices().find((d) => d.device_id === deviceId);
  if (device && (!device.online || device.incompatible_version)) {
    showToast(
      "error",
      device.incompatible_version
        ? i18n.t("chat:agentAccess.upgradeRequired")
        : i18n.t("chat:agentAccess.offline"),
    );
    return;
  }
  const live = getRunningAgent(target.tabId);
  // 严格校验四元组 (deviceId, paneId, agentId, generation) 与绑定快照一致；
  // 缺失/已退出/换代/换 Agent 一律拒绝并清绑定，零远端写入。
  if (
    !live ||
    !live.origin ||
    live.origin.deviceId !== deviceId ||
    live.paneId !== target.tabId ||
    live.agentId !== target.agentId ||
    !live.generation ||
    live.generation !== target.generation
  ) {
    clearStaleRemoteBinding(expected);
    return;
  }
  const generation = target.generation;
  if (live.accessMode === "observe") {
    showToast("error", i18n.t("chat:agentAccess.observeOnly"));
    return;
  }
  // 跨机斜杠命令出网前必须过同一条 aggressive 输入守卫（先 scrub 后校验上限），
  // 绝不让原始密钥 / PII 跨设备发往对端或进入跨机授权预览。
  const guardedInput = applyUserInputGuard(text, "aggressive");
  if (
    guardedInput.wasTruncated ||
    new TextEncoder().encode(guardedInput.text).length > PEER_WRITE_TEXT_MAX_BYTES
  ) {
    showToast("error", i18n.t("chat:commands.peerForwardTooLong"));
    return;
  }
  const st = useStore.getState();
  const res = await peerAgentWrite({
    deviceId,
    paneId: parsed.tabId,
    agentId: target.agentId,
    generation,
    text: guardedInput.text,
    submit: true,
    queueOnGrant: true,
    origin: {
      kind: "direct_slash",
      conversation_id: st.currentConversationId || null,
    },
  }).catch((e) => {
    const msg = e instanceof Error ? e.message : String(e);
    if (msg === "ambiguous") {
      showRemoteSlashError("ambiguous", expected);
      return null;
    }
    showToast("error", isEntitlementError(e) ? entitlementFriendlyText(msg) : msg);
    return null;
  });
  if (!res) return;
  if (res.status === "err") {
    showRemoteSlashError(res.code, expected);
    return;
  }
  const deviceName = peerDeviceLabel(deviceId, live.origin.deviceName ?? target.deviceName);
  if (res.status === "need_grant") {
    void handleControlGrantRequest({
      tab_id: parsed.tabId,
      agent_id: target.agentId,
      pid: 0,
      grant_id: res.grant_id,
      device_id: deviceId,
      device_name: deviceName,
      generation,
      preview: res.preview,
      direction: "incoming",
      conversation_id: st.currentConversationId || undefined,
      grant_source: "direct_slash",
    });
    showToast("info", i18n.t("chat:queue.grantRequested"));
    return;
  }
  const card = i18n.t("chat:commands.forwardedRemote", {
    device: deviceName,
    label: live.instanceId ?? target.label,
    agent: target.displayName,
    text: guardedInput.text,
  });
  const cardGuarded = applyUserInputGuard(card, "aggressive");
  const redactionCounts = new Map<string, number>();
  for (const r of [...guardedInput.redactions, ...cardGuarded.redactions]) {
    redactionCounts.set(r.category, (redactionCounts.get(r.category) ?? 0) + r.count);
  }
  const redactions = Array.from(redactionCounts.entries())
    .map(([category, count]) => ({ category, count }))
    .sort((a, b) => a.category.localeCompare(b.category));
  st.pushMessage({
    role: "user",
    content: cardGuarded.text,
    redactions: redactions.length > 0 ? redactions : undefined,
    kind: "host",
  });
  recordEvent({
    kind: "user-input",
    ts: Date.now(),
    sessionId: st.chatSessionId,
    text: cardGuarded.text,
    redactions: redactions.length > 0 ? redactions : undefined,
  });
}

/** 2026-10-02 粘贴图片 P2(Task 9):把已落盘图片的**绝对路径**经
 *  agentCommand 文本通道交接给绑定的编程 agent(由 agent 自行读取该
 *  文件,agent 需支持读图;自动粘贴进输入框物理不支持,spec §2.5)。
 *  绑定检查 / 200 字节预检 / host 卡片回显 / user-input 审计全部与
 *  上方 forwardAgentCommand 同口径 —— 这是同一条「chat → agent 输入行」
 *  通道,纪律不可漂移。 */
export async function sendImageToAgent(path: string): Promise<void> {
  const target = useStore.getState().agentTarget;
  if (!target) {
    showToast("error", i18n.t("chat:commands.noBinding"));
    return;
  }
  // 远程绑定(2026-10-16,Task 12):交接的是**本机**绝对路径,对端设备
  // 上不可达 —— fail-closed 拒绝,不把必然失效的路径文本发给远程 agent。
  if (target.deviceId || parseRemotePaneId(target.tabId)) {
    showToast("error", i18n.t("chat:commands.remoteImageUnsupported"));
    return;
  }
  const text = i18n.t("chat:messageItem.agentImageHandoff", { path });
  // 与 forwardAgentCommand 同款的 200 字节预检(Rust agent_command
  // 硬上限):家目录深时 路径 + 前缀 可能超限,本地先拦给可行动文案。
  if (new TextEncoder().encode(text).length > 200) {
    showToast("error", i18n.t("chat:commands.commandTooLong"));
    return;
  }
  let errMsg: string | null = null;
  try {
    // 绑定 agentId 身份比对(Round2 I-1)照带:同 pane 前台切到别的
    // agent 后,fail-closed 拒绝比错发图片路径好。
    await agentCommand(target.tabId, text, target.agentId);
  } catch (e) {
    errMsg = e instanceof Error ? e.message : String(e);
  }
  if (errMsg !== null) {
    showForwardError(errMsg);
    return;
  }
  showToast("info", i18n.t("chat:messageItem.imageSentToAgent"));
  // host 卡片回显 + user-input 审计:与 forwardAgentCommand :417-442
  // 同纪律(交接动作在审计轨迹里不留空洞;卡片文本过 aggressive guard)。
  const card = i18n.t("chat:commands.forwarded", {
    label: paneLabel(target.tabId),
    agent: target.displayName,
    text,
  });
  const guarded = applyUserInputGuard(card, "aggressive");
  useStore.getState().pushMessage({
    role: "user",
    content: guarded.text,
    redactions: guarded.redactions.length > 0 ? guarded.redactions : undefined,
    kind: "host",
  });
  recordEvent({
    kind: "user-input",
    ts: Date.now(),
    sessionId: useStore.getState().chatSessionId,
    text: guarded.text,
    redactions: guarded.redactions.length > 0 ? guarded.redactions : undefined,
  });
}

// —— /compact(2026-10-02,会话压缩)——

/** Codex 只压缩当前线程。长期记忆由 App Server 在后台处理。 */
async function runCompact(): Promise<void> {
  const st = useStore.getState();
  // 在途回合禁止压缩:回合在写历史,压缩会与 append 交叠(Rust 侧另有
  // abort_flags 互斥兜底,这里是提前避让 + 可行动提示)。压缩进行中
  // 同样禁重入(状态消息会被第二条覆盖)。
  if (st.llmStreaming || st.compactInProgress) {
    showToast("error", i18n.t("chat:commands.compactBusy"));
    return;
  }
  const conversationId = st.currentConversationId;
  if (!conversationId || st.messages.length === 0) {
    st.pushMessage({
      role: "assistant",
      content: i18n.t("chat:commands.compactEmpty"),
    });
    return;
  }
  if (isChatModelSelectionMissing(st)) {
    showToast("error", i18n.t(chatModelSelectionError(st)));
    return;
  }
  const route = buildChatOptions(st);
  // 绑定提交时的会话和模型，禁止压缩目标在提交前漂移。
  let invalidated = false;
  const unsubscribe = useStore.subscribe((next) => {
    if (
      next.currentConversationId !== conversationId ||
      next.chatSessionId !== st.chatSessionId ||
      next.chatWorkspace !== st.chatWorkspace ||
      codexModelConfigurationChanged(st, next) ||
      isChatModelSelectionMissing(next, st.activeModelId)
    ) invalidated = true;
  });
  // 2026-10-04(发版 review v3.0.1 range I2):压缩期间禁发 —— 否则
  // 用户新回合 append 的历史会被 apply_compaction 静默 truncate(丢
  // 用户消息,甚至留孤儿 Tool 消息)。Composer 发送闸读此标志;Rust
  // 侧 apply_compaction 前的 abort_flags 复查是 fail-closed 兜底。
  st.setCompactInProgress(true);
  const statusId = st.pushMessage({
    role: "assistant",
    content: i18n.t("chat:commands.compactSummarizing"),
  });
  const finish = (content: string, redactions?: ScrubRedaction[]) =>
    useStore.getState().updateMessage(statusId, { content, redactions });
  try {
    await Promise.resolve();
    if (invalidated) {
      finish(i18n.t("chat:commands.compactSelectionChanged"));
      return;
    }
    const res = await llmCompactConversation(conversationId, route);
    if (!res.summary && res.dropped_messages === 0) {
      finish(i18n.t("chat:commands.compactCodexDone"));
      return;
    }
    // 模型生成的摘要写入本地历史前先按 aggressive 规则脱敏。
    const guarded = applyUserInputGuard(res.summary, "aggressive");
    finish(
      i18n.t("chat:commands.compactDone", {
        count: res.dropped_messages,
        summary: guarded.text,
      }),
      guarded.redactions.length > 0 ? guarded.redactions : undefined,
    );
  } catch (e) {
    const msg = e instanceof Error ? e.message : String(e);
    const codexCode = parseCodexRuntimeErrorCode(e);
    if (msg === "nothing_to_compact") {
      finish(i18n.t("chat:commands.compactEmpty"));
    } else if (msg === "conversation_busy") {
      finish(i18n.t("chat:commands.compactBusy"));
    } else if (msg.startsWith("entitlement:")) {
      const reason = msg.replace(/^entitlement:\s*/, "");
      if (reason === "not logged in") {
        finish(i18n.t("chat:commands.compactNeedAuth"));
      } else {
        finish(entitlementFriendlyText(msg));
        void useAuth.getState().checkEntitlement().catch(() => {});
      }
    } else if (msg.includes("builtin_model_rejected:")) {
      const notAllowed = msg.includes("model_not_allowed");
      useStore.getState().setBuiltinChatModel("");
      void import("./chatModels").then(({ useChatModels }) => {
        void useChatModels.getState().refresh(true);
      });
      finish(
        i18n.t(
          notAllowed
            ? "chat:finishBanner.modelNotAllowed"
            : "chat:finishBanner.modelUnknown",
        ),
      );
    } else if (msg.includes("keychain get refresh (transient)")) {
      finish(keychainTransientText());
    } else if (codexCode) {
      finish(
        i18n.t("chat:commands.compactFailed", {
          error: formatCodexRuntimeError(codexCode, i18n.t),
        }),
      );
    } else {
      finish(
        i18n.t("chat:commands.compactFailed", {
          error: localizeChatError(msg, i18n.t),
        }),
      );
    }
  } finally {
    unsubscribe();
    useStore.getState().setCompactInProgress(false);
  }
}

async function runMemoryCommand(text: string): Promise<void> {
  const sub = text.split(/\s+/)[1]?.toLowerCase();
  if (sub === "stats") {
    await showMemoryStats();
    return;
  }
  useStore.getState().pushMessage({
    role: "assistant",
    content: i18n.t("chat:commands.memoryUsage"),
  });
}

/** 状态消息只显示计数和可用性，不把跨项目摘要复制到历史。 */
async function showMemoryStats(): Promise<void> {
  const { currentConversationId, chatSessionId } = useStore.getState();
  const isCurrent = () => {
    const state = useStore.getState();
    return state.currentConversationId === currentConversationId && state.chatSessionId === chatSessionId;
  };
  try {
    const status = await readSharedMemory(true);
    if (isCurrent()) {
      useStore.getState().pushMessage({ role: "assistant", content: sharedMemoryLabel(status) });
    }
  } catch (error) {
    if (isCurrent()) showToast("error", i18n.t(`settings:${sharedMemoryErrorKey(error)}`));
  }
}
