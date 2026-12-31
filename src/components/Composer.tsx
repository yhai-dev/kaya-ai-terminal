import { useState, useRef, useEffect, useLayoutEffect, useSyncExternalStore, type ClipboardEvent } from "react";
import { useTranslation } from "react-i18next";
import { useStore, findPaneById, tabEffectiveTitle } from "../lib/store";
import { subscribeThreadWorkContext } from "../lib/coordinationThreadContext";
import { subscribeLoginChange, useAuth } from "../lib/auth";
import { agentErrorSentinel, localizeAgentError } from "../lib/agentErrors";
import { llmLastPersistError } from "../lib/llmClient";
import { filterSlashCommands, type SlashCommand } from "../lib/slashCommands";
import { filterAgentMentions } from "../lib/agentMentions";
import { formatAgentLabel } from "../lib/agentIdentity";
import { bindAgentTarget, unbindAgentTarget } from "../lib/chatCommands";
import { peerDeviceDisplayName } from "../lib/peerDeviceName";
import { collapseHome, cwdDisplayParts } from "../lib/cwdUtil";
import { useResolvedHome } from "../lib/useResolvedHome";
import { showToast } from "../lib/toast";
import { agentsInstall, agentsInstallRuntime, agentsList, agentsUpdate } from "../lib/agents";
import {
  agentTasksSnapshot,
  agentTasksVersion,
  ensureAgentTaskListener,
  failAgentTask,
  setAgentTaskCommand,
  startAgentTask,
  subscribeAgentTasks,
} from "../lib/agentTaskState";
import { useChatModels, selectionDisplayName } from "../lib/chatModels";
import { imageCapability, providerOfActiveModel } from "../lib/imageCapability";
import { useProviderCatalog } from "../lib/providerCatalog";
import {
  processPastedImage,
  formatImageSize,
  type PendingImage,
  type PasteRejectReason,
} from "../lib/imagePaste";
import { enforceImageBudget, setPendingImageDraftForBudget } from "../lib/imageBudget";
import { ModelSwitcher } from "./ModelSwitcher";
import { CodexNativeControls } from "./CodexNativeControls";
import { WorkspaceIcon } from "./icons";
import { useOptionalAppNavigation } from "./AppNavigation";
import type { OutboundImage, RunAgentOutcome } from "../lib/llm";
import {
  codexModelConfigurationChanged,
  fetchCodexRuntimeStatus,
  formatCodexRuntimeError,
  parseCodexRuntimeErrorCode,
} from "../lib/codexRuntime";
import { gatewaySetEnabled } from "../lib/gateway";
import {
  listRunningAgents,
  runningAgentsVersion,
  subscribeRunningAgents,
  type RunningAgentInfo,
} from "../lib/runningAgents";
import {
  getGitProjectCacheSnapshot,
  gitProjectCacheVersion,
  requestGitProjectResolve,
  subscribeGitProjectCache,
} from "../lib/gitProjectCache";
import { resolveExplicitProjectName } from "../lib/projectGroups";

type CodexAction = "install" | "update";

function codexActionFor(reason: string | undefined): CodexAction | null {
  if (reason === "sidecar_missing") return "install";
  if (reason === "sidecar_hash_mismatch") return "update";
  return null;
}

/** @ 菜单的 cwd/tab 标题解析(2026-09-17):菜单已展示目录,过滤也要
 *  能按目录/标题命中。pane 已关(条目残留窗口期)返回空串退化为仅
 *  名称匹配。非响应式读:菜单只在 @token 编辑期间打开,文本变化必
 *  触发重渲,cwd 滞后一拍无实际影响。
 *  v2.3.3 review R1:过滤文本同时注入折叠形态(collapseHome 后的
 *  ~/…,与菜单第二行展示同形) —— 旧实现只带原始 cwd,用户照着
 *  看到的形态输入 @~/github 不命中(「看得见搜不到」)。 */
function agentMentionSearchText(a: RunningAgentInfo, home: string): string {
  const found = findPaneById(useStore.getState().terminal.tabs, a.paneId);
  if (!found) return "";
  const cwd = found.pane.cwd;
  const collapsed = cwd ? collapseHome(cwd, home) : "";
  // 折叠形态与原始形态并列注入;两者相同(home 未解析)时不重复。
  const cwdForms = collapsed && collapsed !== cwd ? `${cwd} ${collapsed}` : cwd;
  // v46:项目标签一并注入(v51 起在 pane 上)—— 菜单第二行展示项目名,
  // 过滤必须能按项目命中(与 2026-09-17 cwd 注入同款「看得见搜得到」原则)。
  return `${cwdForms} ${tabEffectiveTitle(found.tab)} ${found.pane.project ?? ""}`;
}

/** @ 菜单项第二行的 cwd(home 折叠);pane 已关返回空串(该行省略)。 */
function agentMentionCwd(a: RunningAgentInfo, home: string): string {
  const found = findPaneById(useStore.getState().terminal.tabs, a.paneId);
  if (!found || !found.pane.cwd) return "";
  return collapseHome(found.pane.cwd, home);
}

/** @ 菜单项第二行的项目/任务标签：优先展示已归属项目名与任务备注（不重复拼接）。 */
function agentMentionProject(a: RunningAgentInfo): string {
  const state = useStore.getState();
  const found = findPaneById(state.terminal.tabs, a.paneId);
  const note = a.origin ? (a.project?.trim() ?? "") : (found?.pane.project?.trim() ?? "");
  const cwd = a.origin ? a.cwd : found?.pane.cwd;
  const projectName = resolveExplicitProjectName(
    a,
    cwd,
    state.workspaceProjects ?? [],
    getGitProjectCacheSnapshot(),
  );
  if (projectName && note && projectName !== note) {
    return `${projectName} · ${note}`;
  }
  return projectName || note;
}

/** 粘贴 reject reason → toast 文案 key(2026-10-02,Task 6)。 */
const REJECT_TOAST_KEY: Record<PasteRejectReason, string> = {
  too_many: "composer.imageTooMany",
  too_large: "composer.imageTooLarge",
  unsupported_type: "composer.imageUnsupportedType",
  decode_failed: "composer.imageDecodeFailed",
};

function resizeComposerInput(input: HTMLTextAreaElement) {
  // terminal-focused 冷启动时 Chat 仍挂载但 display:none；此时
  // scrollHeight=0，不能把这个不可见测量写成后续一直沿用的高度。
  if (input.getBoundingClientRect().width === 0) return;
  input.style.overflowY = "hidden";
  input.style.height = "auto";
  const style = getComputedStyle(input);
  // 全局 border-box：scrollHeight 含 padding、不含 border。
  const border = Number.parseFloat(style.borderTopWidth) + Number.parseFloat(style.borderBottomWidth);
  const height = input.scrollHeight + border;
  input.style.height = `${Math.min(height, 200)}px`;
  input.style.overflowY = height > 200 ? "auto" : "hidden";
}

export function Composer({
  onSend,
  onSendWithoutRuntime,
  onStop,
  disabled,
  stoppable,
}: {
  // 2026-10-02 粘贴图片(Task 6):第二参为待发图片(内存态 PendingImage,
  // 结构与 OutboundImage 兼容);无图恒为空数组(不传 undefined,调用方
  // 统一按 length 判)。
  onSend: (text: string, images: OutboundImage[]) => RunAgentOutcome | Promise<RunAgentOutcome> | void;
  /** 处理无需当前 Chat 运行时的本地命令及任务操作。 */
  onSendWithoutRuntime?: (text: string, images: OutboundImage[]) => boolean | "blocked";
  onStop: () => void;
  disabled: boolean;
  /** 是否渲染 ⏹ 停止按钮 / Esc 触发 onStop(2026-10-04 发版 review 最终轮
   *  Minor 1):disabled 还覆盖「/compact 压缩进行中」——那时没有可停的
   *  回合,渲染 ⏹ 点了停不掉还弹「已停止本次回复」误导横幅。缺省回退
   *  disabled(既有调用方/测试零扰动)。 */
  stoppable?: boolean;
}) {
  const { t } = useTranslation("chat");
  const settingsT = useTranslation("settings").t;
  // 见 props 注释:停止能力只看「回合在飞」,压缩进行中不可停。
  const canStop = stoppable ?? disabled;
  const [text, updateText] = useState("");
  const draftRevision = useRef(0);
  const codexDispatch = useRef(0);
  const setText = (value: string) => {
    draftRevision.current += 1;
    updateText(value);
  };
  const ref = useRef<HTMLTextAreaElement>(null);
  // slash 命令菜单(2026-08-18):输入 / 唤出 kaya 自身命令列表(类似
  // Kimi TUI)。打开态由 text 派生(filterSlashCommands 命中即弹),
  // dismissed 只承载「Esc 主动关闭」——文本一变即复位重弹。
  // spec: docs/superpowers/specs/2026-08-18-slash-command-menu-design.md
  const [menuDismissed, setMenuDismissed] = useState(false);
  const [menuIndex, setMenuIndex] = useState(0);
  const matches = filterSlashCommands(text);
  const menuOpen = !menuDismissed && matches.length > 0;
  const activeIndex = Math.min(menuIndex, matches.length - 1);

  // @ mention 菜单(2026-09-16):输入 @ 唤出当前运行中的 agent 列表,
  // 选中即绑定(bindAgentTarget 自带 toast/换绑便签),之后消息经既有
  // 绑定路径转给该 agent。打开态由 text 末尾的 @token 派生,与 slash
  // 菜单互斥(slash 要求 / 开头无空白,mention 要求 @ 前是行首/空白)。
  // 列表数据来自 runningAgents 注册表,订阅其版本号驱动重渲染。
  useSyncExternalStore(subscribeRunningAgents, runningAgentsVersion);
  useSyncExternalStore(subscribeGitProjectCache, gitProjectCacheVersion);
  useStore((s) => s.workspaceProjects);
  const [mentionDismissed, setMentionDismissed] = useState(false);
  const [mentionIndex, setMentionIndex] = useState(0);
  // 光标位置(onSelect 维护;onChange 复位为 null=未知按末尾处理):
  // 文本以 @token 结尾但光标已被移到中段时,菜单不该还开着——否则
  // Enter/Tab 会在用户并未编辑 token 的情况下误绑定(2026-09-16 review)。
  const [caret, setCaret] = useState<number | null>(null);
  const caretMidText = caret !== null && caret < text.length;
  // v2.3.3 review R1:mention 的 home 折叠解析要提前到过滤之前(过滤
  // 文本注入折叠形态)。mentionMaybeOpen 与 filterAgentMentions 的开态
  // 判定同一条正则(仅正则、不查 agent 列表,恒廉价);agent 全无时
  // 白解析一次 home 是可接受的瞬时成本。
  const mentionMaybeOpen =
    !mentionDismissed && !caretMidText && /(?:^|\s)@[^\s@]*$/.test(text);
  // home 折叠只在菜单打开时解析(菜单是瞬态 UI,不为没打开的菜单白打 IPC)。
  const mentionHome = useResolvedHome(mentionMaybeOpen);
  const mention = caretMidText
    ? null
    : filterAgentMentions(
        text,
        listRunningAgents(),
        (a) => agentMentionSearchText(a, mentionHome),
        // 2026-09-19 两级匹配:项目标签是身份字段 —— 身份有命中时
        // 不再被 cwd 子串淹没(@u 命中项目 users,不再连带
        // ~/Downloads/yunhou 的所有 agent)。
        (a) => agentMentionProject(a),
      );
  const mentionMatches = mention?.matches ?? [];
  const mentionOpen = !mentionDismissed && mention !== null;
  const activeMentionIndex = Math.min(mentionIndex, mentionMatches.length - 1);

  // 侧栏收起或纯聊天视图下，@ 菜单打开时按缓存缺失补一次只读 Git 项目探测，
  // 确保无需展开侧栏也能显示已归属 Git 仓库项目名并支持按项目名过滤。
  useEffect(() => {
    if (!mentionOpen) return;
    const tabs = useStore.getState().terminal.tabs;
    const cwds: string[] = [];
    for (const agent of listRunningAgents()) {
      if (agent.origin) continue;
      const cwd = findPaneById(tabs, agent.paneId)?.pane.cwd?.trim();
      if (cwd) cwds.push(cwd);
    }
    if (cwds.length > 0) void requestGitProjectResolve(cwds);
  }, [mentionOpen]);

  /** 选中菜单项:补全为「/name 」(尾随空格使 filter 失配、菜单自动关),
   *  不直接发送 —— 发送仍走原有 Enter/submit → tryChatCommand 路径。 */
  const pickCommand = (cmd: SlashCommand) => {
    setText(`/${cmd.name} `);
    setMenuIndex(0);
    ref.current?.focus();
  };

  /** 选中 mention 项:立即绑定(label 用结构化实例 ID,与侧栏/卡片
   *  同一把手),并把 @token 补全带入输入框(与 slash 菜单补全
   *  「/name 」同模式)——用户能直接看到消息将发给谁;尾随空格使
   *  filter 失配、菜单自动关。不切 tab、不直接发送。
   *  (2026-09-16 修复:初版选中即剥掉 token,输入框不留痕迹,用户
   *  无法确认绑定目标 —— 改为补全带入,发送时 mention 文本随消息
   *  一起发出,与微信/Slack 的 @ 语义一致。
   *  2026-10-01 晚场:补全文本从裸实例 ID 升级为组合可辨识标签
   *  「@实例ID · 项目(cwd尾段) 」,与授权卡片 / IM 推送同一组合
   *  (agentIdentity.formatAgentLabel)——多实例下裸「kimi-code #1」
   *  仍分不清是谁;裸 @token 门禁由补全文本的尾随空格保证(标签段
   *  可能含 @ —— 项目名是用户输入,门禁 token 要求结尾空白,标签
   *  不在文本末尾所以不会误触菜单)。) */
  // pickAgent 有副作用(绑定 + toast),非幂等:onMouseDown→onClick
  // 双触发实测不可达(补全后菜单卸载,click 不再派发;SR 激活只发
  // click),仍用 lastMentionPickRef 去重兜底;文本变化即复位。
  const lastMentionPickRef = useRef<string | null>(null);
  const pickAgent = (agent: RunningAgentInfo) => {
    if (!mention) return;
    const pickKey = `${mention.tokenStart}:${agent.paneId}`;
    if (lastMentionPickRef.current === pickKey) return;
    lastMentionPickRef.current = pickKey;
    // 远程实例(origin 非空)的绑定携带 deviceId/deviceName/generation，
    // 由本机 Kaya 单脑统一协调；tabId 为 UI 合成 paneId (`remote:<deviceId>:<paneId>`)。
    bindAgentTarget({
      tabId: agent.paneId,
      agentId: agent.agentId,
      displayName: agent.displayName,
      label: agent.instanceId,
      ...(agent.origin
        ? { deviceId: agent.origin.deviceId, deviceName: agent.origin.deviceName, generation: agent.generation }
        : {}),
    });
    // 组合可辨识标签(实例 ID + 项目/cwd 尾段,与授权卡片同构);
    // pane 已关(残留窗口期)退化为裸实例 ID。远程实例无本地 pane,
    // 项目/cwd 段天然缺省,设备名走 formatAgentLabel 的 originDeviceName
    // 尾段(同样过 cleanPart —— 对端可控文本)。
    const found = findPaneById(useStore.getState().terminal.tabs, agent.paneId);
    const cwdBase = found?.pane.cwd ? cwdDisplayParts(found.pane.cwd).base : "";
    const label = formatAgentLabel(
      agent.instanceId,
      found?.pane.project,
      cwdBase,
      agent.origin?.deviceName,
    );
    setText(`${text.slice(0, mention.tokenStart)}@${label} `);
    setMentionIndex(0);
    ref.current?.focus();
  };

  const agentTarget = useStore((s) => s.agentTarget);
  const persistError = useStore((s) => s.persistError);
  const setPersistError = useStore((s) => s.setPersistError);
  const setLastDismissedError = useStore((s) => s.setLastDismissedError);
  const setLastActivePane = useStore((s) => s.setLastActivePane);
  const [checkingCodex, setCheckingCodex] = useState(false);
  const [codexAction, setCodexAction] = useState<CodexAction | null>(null);
  const contextRevision = useRef(0);
  const codexActionIntent = useRef<{ action: CodexAction; resume: () => void; task?: symbol } | null>(null);
  const codexActionStarting = useRef(false);
  useSyncExternalStore(subscribeAgentTasks, agentTasksVersion);
  const codexTask = agentTasksSnapshot().codex;
  const checkingCodexRef = useRef(false);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    const invalidateIntent = () => {
      contextRevision.current += 1;
      codexActionIntent.current = null;
      setCodexAction(null);
    };
    // ChatAuthGate 在退出或失去有效订阅/试用时只隐藏输入栏，须同步作废预检和安装接续，保留原草稿。
    const unsubscribeLogin = subscribeLoginChange(invalidateIntent);
    let hadPaidAccess = useAuth.getState().hasPaidAccess();
    const unsubscribePaid = useAuth.subscribe((next, prev) => {
      const nextPaid = next.hasPaidAccess();
      if ((hadPaidAccess && !nextPaid)
          || next.paidAccessLossEpoch !== prev.paidAccessLossEpoch) {
        invalidateIntent();
      }
      hadPaidAccess = nextPaid;
    });
    const unsubscribeWork = subscribeThreadWorkContext(invalidateIntent);
    const unsubscribeStore = useStore.subscribe((next, prev) => {
      if (next.chatSessionId !== prev.chatSessionId
          || next.currentConversationId !== prev.currentConversationId
          || codexModelConfigurationChanged(prev, next)
          || next.chatWorkspace !== prev.chatWorkspace
          || next.agentTarget !== prev.agentTarget
          || next.llmStreaming !== prev.llmStreaming
          || next.compactInProgress !== prev.compactInProgress) {
        invalidateIntent();
      }
    });
    return () => {
      unsubscribeLogin();
      unsubscribePaid();
      unsubscribeWork();
      unsubscribeStore();
    };
  }, []);

  const offerCodexAction = (action: CodexAction, resume: () => void) => {
    const task = agentTasksSnapshot().codex;
    codexActionIntent.current = {
      action,
      resume,
      task: task?.running && task.action === action ? task.identity : undefined,
    };
    setCodexAction(action);
  };

  const cancelCodexAction = () => {
    codexActionIntent.current = null;
    setCodexAction(null);
  };

  const resumeCodexAction = (intent: NonNullable<typeof codexActionIntent.current>) => {
    if (!mountedRef.current || codexActionIntent.current !== intent) return;
    cancelCodexAction();
    if (!ref.current?.closest("[inert]")) intent.resume();
  };

  useEffect(() => {
    const intent = codexActionIntent.current;
    if (!intent?.task || !codexTask || codexTask.identity !== intent.task
        || codexTask.action !== intent.action || codexTask.running || codexTask.awaitingStart) return;
    intent.task = undefined;
    if (codexTask.success && codexTask.operationId) resumeCodexAction(intent);
  });

  const runCodexAction = async () => {
    const intent = codexActionIntent.current;
    if (!intent || codexActionStarting.current) return;
    codexActionStarting.current = true;
    const taskAtClick = agentTasksSnapshot().codex;
    let ticket: symbol | null = null;
    try {
      await ensureAgentTaskListener();
      const list = await agentsList().catch(() => null);
      const agent = list?.agents?.find((entry) => entry.id === "codex");
      if (!mountedRef.current || codexActionIntent.current !== intent) return;
      const task = agentTasksSnapshot().codex;
      if (task?.action === intent.action && (task.running || task.awaitingStart
          || taskAtClick?.running || task.identity !== taskAtClick?.identity)) {
        if (task.running || task.awaitingStart) intent.task = task.identity;
        else if (task.success && task.operationId) resumeCodexAction(intent);
        return;
      }
      if (task?.running || task?.awaitingStart) return;
      if (intent.action === "install" && agent?.installed && !agent.repair_available) {
        if (agent.launch_readiness === "ready") {
          resumeCodexAction(intent);
        } else {
          void navigation?.navigate({ kind: "settings", page: "agents", agentId: "codex" });
        }
        return;
      }
      if (intent.action === "update" && agent && !agent.can_update) {
        if (agent.codex_update_error) showToast("error", localizeAgentError(agent.codex_update_error, settingsT));
        void navigation?.navigate({ kind: "settings", page: "agents", agentId: "codex" });
        return;
      }
      ticket = startAgentTask("codex", intent.action);
      if (!ticket) return;
      intent.task = ticket;
      const started = await (intent.action === "update"
        ? agentsUpdate("codex")
        : agent?.repair_available ? agentsInstallRuntime("codex") : agentsInstall("codex"));
      setAgentTaskCommand("codex", ticket, started.command, started.operation_id);
    } catch (error) {
      if (ticket) failAgentTask("codex", ticket, String(error));
      const code = agentErrorSentinel(String(error));
      showToast("error", code === "codex_path_blocked" || code === "codex_install_conflict"
        ? localizeAgentError(String(error), settingsT)
        : t("agentInstall.doneFail", { agent: "Codex" }));
    } finally {
      codexActionStarting.current = false;
    }
  };

  // ── 粘贴图片(2026-10-02,Task 6;spec §2.3)─────────────────────────
  // 待发图片只存内存 state(R6:不落 persist —— base64 大图进
  // localStorage 会爆配额,会话/界面关闭即消失)。imagesRef 与 state
  // 镜像:paste 的 async 循环里要按当前张数过闸,闭包里的 state 快照
  // 会漏掉同一批先 append 的图。
  const [images, setImages] = useState<PendingImage[]>([]);
  const imagesRef = useRef<PendingImage[]>(images);
  const setImagesBoth = (next: PendingImage[]) => {
    draftRevision.current += 1;
    imagesRef.current = next;
    setImages(next);
    setPendingImageDraftForBudget(next);
  };
  useEffect(() => () => setPendingImageDraftForBudget([]), []);

  // 能力闸(Task 5 imageCapability):快照现取,模型中途切换时 chips
  // 保留、提示条与闸按当前模型实时重算(spec §3)。内置 display name
  // 复用 ModelSwitcher 的 selectionDisplayName;「跟随默认」(返回
  // null)→ i18n 文案。BYOK 分支 builtinDisplayName 不参与判定,传
  // 空串(2026-10-03 复审修复:签名收紧为必传)。
  const llmProvider = useStore((s) => s.llm.provider);
  const byokModel = useStore((s) => s.llm.model);
  const builtinChatModel = useStore((s) => s.builtinChatModel);
  // 2026-10-03 设计修订:活动模型库条目的「图片输入」三态声明
  // (auto/on/off),声明压过 LiteLLM 查表;内置 / 取不到 → "auto"
  // (内置链路 fail-closed 不受声明影响,imageCapability 内部处理)。
  const activeVision = useStore(
    (s) =>
      s.modelProfiles.find((p) => p.id === s.activeModelId)?.vision ?? "auto",
  );
  const catalogModels = useChatModels((s) => s.models);
  const refreshChatModels = useChatModels((s) => s.refresh);
  const hasPendingImages = images.length > 0;
  const wasBuiltinPendingImagesRef = useRef(false);
  useEffect(() => {
    const builtinPending = llmProvider === "yunhou" && hasPendingImages;
    const shouldRefresh = builtinPending && !wasBuiltinPendingImagesRef.current;
    wasBuiltinPendingImagesRef.current = builtinPending;
    if (
      shouldRefresh &&
      useAuth.getState().hasPaidAccess() &&
      typeof refreshChatModels === "function"
    ) {
      void refreshChatModels(true);
    }
  }, [llmProvider, hasPendingImages, refreshChatModels]);
  // 冷启动也加载目录;缓存落定触发重渲,图片闸不会停在 LiteLLM 兜底结果。

  // 2026-10-24 匹配收敛:目录蒸馏优先于 LiteLLM —— 需要活动模型所属的
  // 库供应商(preset_id / 端点)来做目录反查。
  const activeLibraryProvider = useStore((s) =>
    providerOfActiveModel(s.modelLibraryProviders, s.activeModelId),
  );
  useProviderCatalog(
    activeVision === "auto"
      && (llmProvider === "yunhou" ? catalogModels.length > 0 : activeLibraryProvider !== undefined)
      && hasPendingImages,
  );
  const cap = imageCapability({
    provider: llmProvider,
    byokModel,
    builtinModelId: builtinChatModel,
    builtinDisplayName:
      llmProvider === "yunhou"
        ? (selectionDisplayName(catalogModels, builtinChatModel) ??
          t("composer.imagesDefaultModel"))
        : "",
    vision: activeVision,
    libraryProvider: activeLibraryProvider,
    builtinCatalogModels: catalogModels,
  });
  // 能力闸硬阻断(spec §2.3):不支持看图的模型 + 有图 → submit 早退 +
  // 按钮 disabled(同一条规则),toast 明示(showToast 同文去重兜底,
  // 连按 Enter 不刷屏)。
  const imageHardBlock = images.length > 0 && cap.support === "no";

  // 发送前复核:异步预检(fetchCodexRuntimeStatus / 网关恢复)期间,内置
  // 模型目录可能从 unknown 落定为服务端明确的 no —— 渲染期的
  // imageHardBlock 已经过期,真正 onSend 前必须按实时状态重算一次。
  const liveImageCapability = () => {
    const state = useStore.getState();
    const models = useChatModels.getState().models;
    return imageCapability({
      provider: state.llm.provider,
      byokModel: state.llm.model,
      builtinModelId: state.builtinChatModel,
      builtinDisplayName:
        state.llm.provider === "yunhou"
          ? (selectionDisplayName(models, state.builtinChatModel)
            ?? t("composer.imagesDefaultModel"))
          : "",
      vision:
        state.modelProfiles.find((p) => p.id === state.activeModelId)?.vision ?? "auto",
      libraryProvider: providerOfActiveModel(state.modelLibraryProviders, state.activeModelId),
      builtinCatalogModels: models,
    });
  };

  /** 粘贴入口:clipboardData.files 里的 image/* 走 processPastedImage
   *  管线(降采样 / 剥元数据 / 体积与张数闸);剪贴板无图片文件时不
   *  preventDefault,纯文本粘贴零变化(N4)。disabled(流式)时直接
   *  忽略 —— 与 textarea readOnly 对齐(readOnly 不挡 paste 事件,
   *  需显式拦)。reject 按 reason toast,图片不进待发列表(验收 6)。
   *  2026-11-12 Task 7(32 MiB live 预算):管线通过后过预算闸 ——
   *  超预算先淘汰最旧合格终态消息 payload(imageBudget 内部,零副作用
   *  plan-then-apply);凑不够则 toast 明确拒绝,待发图片原样保留
   *  (不清图、不静默丢新图)。 */
  const navigation = useOptionalAppNavigation();
  const fileInput = useRef<HTMLInputElement>(null);
  const addImages = (files: File[]) => {
    if (disabled || ref.current?.closest("[inert]")) return;
    void (async () => {
      for (const f of files) {
        const res = await processPastedImage(f, imagesRef.current.length);
        if (!res.ok) {
          showToast("warning", t(REJECT_TOAST_KEY[res.reason]));
          continue;
        }
        const verdict = enforceImageBudget(res.image, imagesRef.current);
        if (!verdict.ok) {
          showToast("warning", t("composer.imageBudgetExceeded"));
          continue;
        }
        setImagesBoth([...imagesRef.current, res.image]);
      }
    })();
  };
  const onPaste = (e: ClipboardEvent<HTMLTextAreaElement>) => {
    if (disabled || ref.current?.closest("[inert]")) return;
    const files = [...(e.clipboardData?.files ?? [])].filter((f) => f.type.startsWith("image/"));
    if (!files.length) return;
    e.preventDefault();
    addImages(files);
  };

  const removeImage = (idx: number) => {
    setImagesBoth(imagesRef.current.filter((_, i) => i !== idx));
  };

  // Round-23/24/30/31: re-fetch persist error after each chat
  // turn. The boot effect (App.tsx) handles the initial
  // fetch; this effect re-checks on the
  // `streaming: true → false` edge (turn-finished). A new
  // error from the write that just completed lands here
  // within ~1s; a successful write clears the banner.
  // Round-30 tightened the dependency to the turn-finished
  // edge only. Round-31 fixed a re-show race: previously
  // if the user dismissed the banner mid-turn, the post-
  // turn re-fetch would silently re-show the SAME error
  // (the user already saw it and clicked ×). Now we
  // snapshot `persistError` at turn start; the re-fetch
  // only re-shows the banner if the new error string
  // DIFFERS from the snapshot — i.e. escalation only,
  // not auto-redisplay of what the user already saw.
  // (Cancellation via the × button is "I've seen this
  // error, don't pester me again until something new
  // happens" — round-31's escalation-only logic matches
  // that intent.)
  const wasStreamingRef = useRef(disabled);
  const turnStartErrorRef = useRef<string | null>(null);
  useEffect(() => {
    if (!wasStreamingRef.current && disabled) {
      // Edge: idle → streaming (turn started). Snapshot the
      // current persist error so the post-turn re-fetch can
      // compare against it.
      turnStartErrorRef.current = persistError;
      wasStreamingRef.current = true;
      return;
    }
    if (wasStreamingRef.current && !disabled) {
      // Edge: streaming → idle (turn finished). Fetch the
      // latest error; only re-show if it differs from the
      // snapshot. The snapshot is `null` for a clean turn
      // start (banner was already hidden) — any new error
      // shows. The snapshot is non-null if the user had
      // already dismissed the banner mid-turn — only an
      // escalated / different error (e.g. "disk full" →
      // "permission denied" or a new disk-full instance
      // from a different write) re-shows.
      let cancelled = false;
      const tick = async () => {
        try {
          const err = await llmLastPersistError();
          if (cancelled) return;
          // Escalation rule (round-91 review fix): only re-show
          // if the error string differs from EITHER the
          // pre-turn snapshot OR the user's mid-turn dismissal
          // (lastDismissedError). 之前只看 pre-turn snapshot,
          // 如果 user 在 turn 期间 dismiss 了这个 error,turn
          // 结束后还会重新弹,违反 round-31 "dismiss until
          // something new" 语义。
          //
          // - err === turnStartErrorRef.current:
          //   同 pre-turn error,用户还没看到 → 不弹(跟之前一样)
          // - err === useStore.getState().lastDismissedError:
          //   user 已经在 turn 期间 dismiss 了这个具体 string →
          //   不弹(尊重 dismiss,直到新的 error 出现)
          // - err 都不等:新的 / 升级的 error → 弹
          const dismissed = useStore.getState().lastDismissedError;
          if (err !== turnStartErrorRef.current && err !== dismissed) {
            setPersistError(err);
          }
        } catch {
          // Ignore — banner stays in last-known state.
        }
      };
      void tick();
      wasStreamingRef.current = false;
      return () => {
        cancelled = true;
      };
    }
  }, [disabled, persistError, setPersistError]);

  useLayoutEffect(() => {
    if (ref.current) resizeComposerInput(ref.current);
  }, [text]);

  useLayoutEffect(() => {
    const input = ref.current;
    if (!input) return;
    let previousWidth = input.getBoundingClientRect().width;
    const observer = new ResizeObserver(() => {
      const width = input.getBoundingClientRect().width;
      if (width === previousWidth) return;
      previousWidth = width;
      resizeComposerInput(input);
    });
    // 只响应外框宽度（含隐藏→显示），忽略自身高度/滚动条变化，
    // 避免 autosize 引发 ResizeObserver 循环。
    observer.observe(input);
    return () => observer.disconnect();
  }, []);

  const submit = () => {
    // 2026-10-02 粘贴图片:空文本但有图也允许发送(纯图消息,R2 边界);
    // text.trim() 为空时 onSend 传 ""。
    if (
      disabled ||
      checkingCodexRef.current ||
      checkingCodex ||
      ref.current?.closest("[inert]")
    ) {
      return;
    }
    const trimmed = text.trim();
    if (!trimmed && images.length === 0) return;
    // 能力闸硬阻断(与按钮 disabled 同一条规则):不发送不清图,toast
    // 明示一次。unknown(未确认)不阻断 —— 提示条已带警告样式,发送
    // 与否交给用户(spec §2.3:不静默丢图,也不替用户做决定)。
    if (imageHardBlock) {
      showToast(
        "warning",
        cap.builtinBlocked
          ? t("composer.imagesUnsupportedBuiltin")
          : t("composer.imagesUnsupported", { model: cap.modelLabel }),
      );
      return;
    }
    // slash 命令不携带图片；数字是普通聊天输入，不能作为隐式授权。
    if (images.length > 0 && trimmed.startsWith("/")) {
      showToast("warning", t("composer.imageCommandConflict"));
      return;
    }
    const clearDraft = () => {
      setText("");
      setImagesBoth([]);
    };
    // 远程绑定仅为普通 Chat 提供目标，显式斜杠命令才可直接转发给 Agent。
    if (trimmed.startsWith("/")) {
      onSend(trimmed, images);
      clearDraft();
      return;
    }
    const local = onSendWithoutRuntime?.(trimmed, images);
    if (local) {
      if (local !== "blocked") clearDraft();
      return;
    }

    const revision = contextRevision.current;
    const paidAccessLossEpoch = useAuth.getState().paidAccessLossEpoch;
    const selectedDraft = draftRevision.current;
    const isCurrent = () => {
      const state = useStore.getState();
      return mountedRef.current && !state.llmStreaming && !state.compactInProgress
        && contextRevision.current === revision
        && useAuth.getState().paidAccessLossEpoch === paidAccessLossEpoch
        && !ref.current?.closest("[inert]")
        && draftRevision.current === selectedDraft;
    };
    const checkAndSend = async () => {
      if (checkingCodexRef.current || !isCurrent()) return;
      checkingCodexRef.current = true;
      setCheckingCodex(true);
      try {
        let status = await fetchCodexRuntimeStatus().catch(() => null);
        if (!isCurrent()) return;
        if (status?.reason_code === "gateway_unavailable") {
          try {
            await gatewaySetEnabled(true);
          } catch (err) {
            if (!isCurrent()) return;
            const recoveryCode =
              parseCodexRuntimeErrorCode(err) ?? "gateway_unavailable";
            cancelCodexAction();
            showToast("warning", formatCodexRuntimeError(recoveryCode, t));
            return;
          }
          if (!isCurrent()) return;
          status = await fetchCodexRuntimeStatus().catch(() => null);
          if (!isCurrent()) return;
        }
        const action = codexActionFor(status?.reason_code);
        if (action) {
          offerCodexAction(action, () => void checkAndSend());
        }
        if (!status?.available) {
          if (action === "install") return;
          if (!action) cancelCodexAction();
          showToast("warning", formatCodexRuntimeError(status?.reason_code ?? "switch_failed", t));
          return;
        }
        cancelCodexAction();
      } finally {
        checkingCodexRef.current = false;
        if (mountedRef.current) setCheckingCodex(false);
      }
      if (!isCurrent()) return;
      // 发送前复核付费身份:试用 / 订阅自然到期不会触发 store 事件,等待中的
      // 发送意图不能在失权后继续提交。
      if (!useAuth.getState().hasPaidAccess()) {
        contextRevision.current += 1;
        showToast("warning", t("composer.entitlementLost"));
        return;
      }
      // 发送前复核能力闸:预检期间目录 / 模型配置可能已变,服务端明确
      // 不支持看图时必须在途拦截,图片不进请求。
      if (images.length > 0) {
        const liveCap = liveImageCapability();
        if (liveCap.support === "no") {
          showToast(
            "warning",
            liveCap.builtinBlocked
              ? t("composer.imagesUnsupportedBuiltin")
              : t("composer.imagesUnsupported", { model: liveCap.modelLabel }),
          );
          return;
        }
      }
      const sessionId = useStore.getState().chatSessionId;
      const ticket = ++codexDispatch.current;
      const ownsDraft = () => mountedRef.current && codexDispatch.current === ticket
        && draftRevision.current === selectedDraft && useStore.getState().chatSessionId === sessionId;
      try {
        const outcome = await onSend(trimmed, images);
        if ((outcome === "started" || outcome === undefined) && ownsDraft()) clearDraft();
      } catch {
        if (ownsDraft()) showToast("warning", formatCodexRuntimeError("launch_failed", t));
      }
    };
    void checkAndSend();
  };

  // Round-23/24: persist-error banner. The ConversationStore
  // background writer silently swallowed ENOSPC / EROFS / EACCES
  // (round-22 audit finding 2). The wire layer
  // (`llmLastPersistError`) is in place; this surfaces the
  // error in the chat panel so the user knows their conversation
  // history is no longer being persisted. The banner is
  // dismissable (clicking × clears the store field; the next
  // turn re-fetches and re-shows if the error is still present).
  // Round-38: also records the dismissed error string in
  // `lastDismissedError` so the boot effect in App.tsx skips
  // resurrecting the same banner on cold start. Cleared on
  // the next successful write (when the Rust side reports
  // `persistError === null` on the next turn).
  const dismissPersistBanner = () => {
    if (persistError) {
      setLastDismissedError(persistError);
    }
    setPersistError(null);
  };

  return (
    <div className="composer">
      {persistError && (
        <div
          className="persist-error-banner"
          role="alert"
          data-testid="persist-error-banner"
        >
          <span className="persist-error-text">
            {t("composer.persistError", { error: persistError })}
          </span>
          <button
            className="persist-error-dismiss"
            onClick={dismissPersistBanner}
            aria-label={t("composer.persistErrorDismiss")}
          >
            ×
          </button>
        </div>
      )}
      {/* 粘贴图片(2026-10-02,Task 6):发送提示条(R5 + N2)在 chips
          上方,两者插在 persist-error-banner 之下、textarea 之上。
          三态:yes=info 纯告知;unknown=warning 样式(未确认支持看图,
          不硬阻断);no=warning 样式 + 发送硬阻断(见 submit/按钮)。 */}
      {images.length > 0 && (
        <div
          className={`composer-image-target${cap.support === "yes" ? "" : " warning"}`}
          data-testid="composer-image-target"
        >
          {cap.support === "no"
            ? cap.builtinBlocked
              ? t("composer.imagesUnsupportedBuiltin")
              : t("composer.imagesUnsupported", { model: cap.modelLabel })
            : cap.support === "unknown"
              ? t("composer.imagesTargetUnknown", {
                  count: images.length,
                  model: cap.modelLabel,
                })
              : t("composer.imagesTarget", {
                  count: images.length,
                  model: cap.modelLabel,
                })}
        </div>
      )}
      {agentTarget && (
        <div
          className="composer-bound-bar composer-image-target"
          data-testid="composer-bound-bar"
          style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 8 }}
        >
          <span data-testid="composer-bound-target">
            {agentTarget.deviceId
              ? t("composer.boundBarRemote", {
                  device: peerDeviceDisplayName(agentTarget.deviceName ?? "", agentTarget.deviceId),
                  target: agentTarget.label || agentTarget.displayName,
                })
              : t("composer.boundBar", {
                  target: agentTarget.label || agentTarget.displayName,
                })}
          </span>
          <button
            type="button"
            className="ghost-btn"
            onClick={() => unbindAgentTarget()}
            data-testid="composer-unbind"
          >
            {t("composer.unbind")}
          </button>
        </div>
      )}
      <div className="composer-surface" data-testid="composer-surface">
      {images.length > 0 && (
        <div className="composer-images" data-testid="composer-images">
          {images.map((img, i) => (
            // chips 是本地追加/尾部删除的瞬态列表,index key 足够;
            // dataUrl 做 key 反而让同图粘贴两次撞 key。
            <div
              className="composer-image-chip"
              data-testid="composer-image-chip"
              key={i}
            >
              <img src={img.dataUrl} alt="" />
              <span className="composer-image-chip-size">
                {formatImageSize(img.bytes)}
              </span>
              <button
                type="button"
                className="composer-image-chip-remove"
                disabled={disabled}
                aria-label={t("composer.imageRemove")}
                // mousedown preventDefault 保住 textarea 焦点(与菜单项
                // 同模式);click 兜底 SR/键盘激活。
                onMouseDown={(e) => e.preventDefault()}
                onClick={() => removeImage(i)}
              >
                ×
              </button>
            </div>
          ))}
        </div>
      )}
      <textarea
        ref={ref}
        value={text}
        data-testid="composer-input"
        onPaste={onPaste}
        onChange={(e) => {
          setText(e.target.value);
          // 文本变化即复位菜单态(Esc 关闭后重新输入要能再弹;高亮归零
          // 防过滤结果变短后 activeIndex 悬空 —— Math.min clamp 只是兜底)。
          setMenuDismissed(false);
          setMenuIndex(0);
          setMentionDismissed(false);
          setMentionIndex(0);
          // 光标位置复位为「未知」(按末尾处理),随后的 select 事件会
          // 重新落定;去重键也一并复位(新 token 允许再次绑定同一 agent)。
          setCaret(null);
          lastMentionPickRef.current = null;
        }}
        onFocus={() => setLastActivePane("chat")}
        onSelect={(e) => setCaret(e.currentTarget.selectionStart)}
        // 点菜单外任意处(含发送按钮/终端)即关闭菜单 —— 菜单项自身
        // onMouseDown preventDefault 保焦点,blur 不会在选中前误关。
        onBlur={() => {
          setMenuDismissed(true);
          setMentionDismissed(true);
        }}
        onKeyDown={(e) => {
          if (ref.current?.closest("[inert]")) return;
          // IME 合成中的 Enter:让 IME 处理,不要发送。
          const ne = e.nativeEvent as KeyboardEvent;
          // @ mention 菜单键盘交互(打开时优先于发送,语义与 slash 菜单
          // 对齐,差异:Enter/Tab 永远选中高亮项立即绑定,不直接发送 ——
          // @token 是消息中段的组合输入,不是整条命令)。空候选时 Esc 与
          // Tab 消费掉(Tab 防焦点移出),其余键(含 Enter)落回正常路径,
          // 不挡发送。
          if (mentionOpen) {
            if (e.key === "Escape") {
              e.preventDefault();
              setMentionDismissed(true);
              return;
            }
            if (disabled) {
              e.preventDefault();
              return;
            }
            if (mentionMatches.length === 0) {
              // 无候选:Tab 消费掉防焦点移出输入框;Enter 不消费,
              // 落回正常发送(空候选时没有可选目标)。
              if (e.key === "Tab" && !e.shiftKey) {
                e.preventDefault();
                return;
              }
            } else {
              if (e.key === "ArrowDown") {
                e.preventDefault();
                setMentionIndex((activeMentionIndex + 1) % mentionMatches.length);
                return;
              }
              if (e.key === "ArrowUp") {
                e.preventDefault();
                setMentionIndex(
                  (activeMentionIndex - 1 + mentionMatches.length) % mentionMatches.length,
                );
                return;
              }
              if (e.key === "Tab" && !e.shiftKey) {
                e.preventDefault();
                pickAgent(mentionMatches[activeMentionIndex]!);
                return;
              }
              if (e.key === "Enter" && !e.shiftKey) {
                if (ne.isComposing || ne.keyCode === 229) return;
                e.preventDefault();
                pickAgent(mentionMatches[activeMentionIndex]!);
                return;
              }
            }
          }
          // slash 命令菜单键盘交互(打开时优先于发送/停止):
          // Esc 永远只关菜单(不触发 onStop),随后才是 ↑/↓ 导航、
          // Tab 补全、Enter 精确命中整条命令则直接发送、否则补全高亮项。
          // disabled(流式)时菜单理论上不可达(submit 已清空文本),若仍
          // 打开只允许 Esc 关闭,其余键消费掉,防止对 readOnly 输入框写入。
          if (menuOpen) {
            if (e.key === "Escape") {
              e.preventDefault();
              setMenuDismissed(true);
              return;
            }
            if (disabled) {
              // 防御分支(正常流式不可达:send 清空文本、readOnly 拦输入):
              // preventDefault 消费掉 Tab/箭头等默认行为,菜单只等 Esc 关。
              e.preventDefault();
              return;
            }
            if (e.key === "ArrowDown") {
              e.preventDefault();
              setMenuIndex((activeIndex + 1) % matches.length);
              return;
            }
            if (e.key === "ArrowUp") {
              e.preventDefault();
              setMenuIndex((activeIndex - 1 + matches.length) % matches.length);
              return;
            }
            // Shift+Tab 让给默认(焦点后退),不补全。
            if (e.key === "Tab" && !e.shiftKey) {
              e.preventDefault();
              pickCommand(matches[activeIndex]!);
              return;
            }
            if (e.key === "Enter" && !e.shiftKey) {
              if (ne.isComposing || ne.keyCode === 229) return;
              e.preventDefault();
              // 精确命中判定与 filter 同为大小写不敏感(/HELP 与 /help
              // 等效,与 tryChatCommand 的 lowercase head 一致)。
              if (matches.some((c) => text.toLowerCase() === `/${c.name}`)) {
                submit();
              } else {
                pickCommand(matches[activeIndex]!);
              }
              return;
            }
          }
          if (e.key === "Enter" && !e.shiftKey) {
            if (ne.isComposing || ne.keyCode === 229) return;
            e.preventDefault();
            submit();
            return;
          }
          // Esc 取消待接续的 Codex 操作，或停止当前流式回合。
          if (e.key === "Escape") {
            // round-4 review 修复:modal(Settings 的 .modal-mask /
            // ConfirmDialog 的 .confirm-dialog-overlay)打开时,Esc 属于
            // modal(关弹窗)—— 焦点虽还留在本 textarea,不能再触发
            // onStop 取消正在跑的 turn(否则一次 Esc 双重生效:停 turn +
            // 事件冒泡关 modal)。守卫放在 disabled 判断之前:modal 期间
            // 连 preventDefault 都不做,事件原样冒泡给 modal 挂在 window
            // 的 Esc 关闭处理器。选择器与 Terminal.tsx 的 isModalOpen 一致。
            if (document.querySelector(".modal-mask, .confirm-dialog-overlay")) return;
            if (codexActionIntent.current) {
              e.preventDefault();
              cancelCodexAction();
            } else if (canStop) {
              e.preventDefault();
              onStop();
            }
          }
        }}
        placeholder={t("composer.placeholder")}
        aria-label={t("composer.placeholder")}
        rows={1}
        // 用 readOnly 替代 disabled:流式时仍然需要接收键盘事件(尤其是 Esc → 停止),
        // disabled 会让 textarea 失焦,keydown 永远不 fire。
        readOnly={disabled}
        // combobox 弹层模式:textarea 以 role="combobox" 承载 listbox
        // popup 语义(aria-expanded 在裸 textbox 上不合法)。HTML-ARIA
        // 严格约束下 textarea 只能有 textbox role,这里是 pragma 选择:
        // 屏幕阅读器由此获得「有下拉、开/关、当前活动项」完整提示。
        role="combobox"
        aria-haspopup="listbox"
        aria-expanded={menuOpen || mentionOpen}
        aria-controls={
          menuOpen ? "slash-command-menu" : mentionOpen ? "agent-mention-menu" : undefined
        }
        aria-activedescendant={
          menuOpen
            ? `slash-command-option-${matches[activeIndex]!.name}`
            : mentionOpen && mentionMatches.length > 0
              ? `agent-mention-option-${mentionMatches[activeMentionIndex]!.paneId}`
              : undefined
        }
      />
      {menuOpen && (
        // 绝对定位浮在 composer 上方(见 App.css .slash-menu),不参与
        // .composer 的 flex-wrap 布局。onMouseDown preventDefault 保住
        // textarea 焦点(click 会在 blur 之后才到)。
        <div
          className="slash-menu"
          role="listbox"
          id="slash-command-menu"
          aria-label={t("commands.menuLabel")}
          data-testid="slash-command-menu"
          // 菜单空白处(padding/边框)点击 = 点击外部 → 关闭菜单。
          // 不 preventDefault:选项自身的 onMouseDown 会 preventDefault
          // 保住 textarea 焦点,冒泡到这里再 dismiss 无害(补全后菜单
          // 本就因尾随空格关闭)。
          onMouseDown={() => setMenuDismissed(true)}
        >
          {matches.map((cmd, i) => (
            <button
              type="button"
              key={cmd.name}
              id={`slash-command-option-${cmd.name}`}
              role="option"
              aria-selected={i === activeIndex}
              className={`slash-menu-item${i === activeIndex ? " active" : ""}`}
              data-testid={`slash-command-${cmd.name}`}
              // role="option" 的本义是非可聚焦元素,这里用 <button> 是
              // pragma:可点、有语义名,且实际永远拿不到焦点(Tab 被
              // 拦截、mousedown preventDefault、顺序在 textarea 之后),
              // activedescendant 管理不受影响。
              onMouseEnter={() => setMenuIndex(i)}
              // onMouseDown + preventDefault 保住 textarea 焦点(blur
              // 不会在选中前误关菜单);onClick 兜底虚拟光标/键盘激活
              // (SR 的「激活」只发 click,不发 mousedown)。两者都触发
              // pickCommand 幂等,无副作用。
              onMouseDown={(e) => {
                e.preventDefault();
                pickCommand(cmd);
              }}
              onClick={() => pickCommand(cmd)}
            >
              <span className="slash-menu-name">/{cmd.name}</span>
              <span className="slash-menu-desc">{t(cmd.descriptionKey)}</span>
            </button>
          ))}
        </div>
      )}
      {mentionOpen && (
        // @ mention 菜单:复用 .slash-menu 定位/条目样式(见 App.css),
        // 选中即绑定,与 slash 菜单的「补全文本」语义不同。
        <div
          className="slash-menu"
          role="listbox"
          id="agent-mention-menu"
          aria-label={t("commands.mentionMenuLabel")}
          data-testid="agent-mention-menu"
          onMouseDown={() => setMentionDismissed(true)}
        >
          {mentionMatches.length === 0 ? (
            <div className="mention-menu-empty" data-testid="agent-mention-empty">
              {mention!.query
                ? t("commands.mentionNoMatch", {
                    // 截断防超长查询撑爆提示行(cosmetic,2026-09-16 review)。
                    query:
                      mention!.query.length > 40
                        ? `${mention!.query.slice(0, 40)}…`
                        : mention!.query,
                  })
                : t("commands.mentionEmpty")}
            </div>
          ) : (
            mentionMatches.map((agent, i) => {
              const cwd = agentMentionCwd(agent, mentionHome);
              const project = agentMentionProject(agent);
              return (
              <button
                type="button"
                key={agent.paneId}
                id={`agent-mention-option-${agent.paneId}`}
                role="option"
                aria-selected={i === activeMentionIndex}
                className={`slash-menu-item${i === activeMentionIndex ? " active" : ""}`}
                data-testid={`agent-mention-${agent.paneId}`}
                onMouseEnter={() => setMentionIndex(i)}
                onMouseDown={(e) => {
                  e.preventDefault();
                  pickAgent(agent);
                }}
                onClick={() => pickAgent(agent)}
              >
                <span className="slash-menu-name">@{agent.instanceId}</span>
                {/* 2026-10-16(跨机协同 Task 12):远程实例标来源设备
                    (标题行 badge,与项目徽标同位;对端可控文本,React
                    文本节点纯展示)。 */}
                {agent.origin && (
                  <span
                    className="agent-mention-device"
                    data-testid={`agent-mention-device-${agent.paneId}`}
                  >
                    {agent.origin.deviceName}
                  </span>
                )}
                {/* 2026-09-19:项目标签提升为标题行 badge(用户要求 @ 时
                    显眼可见);过滤经 agentMentionSearchText 注入,按项目名
                    可命中(「看得见搜得到」)。 */}
                {project && (
                  <span
                    className="agent-mention-project"
                    data-testid={`agent-mention-project-${agent.paneId}`}
                  >
                    {project}
                  </span>
                )}
                <span className="slash-menu-desc">
                  {agent.state === "waiting"
                    ? t("commands.mentionStateWaiting")
                    : agent.state === "idle"
                      ? t("commands.mentionStateIdle")
                      : t("commands.mentionStateRunning")}
                  {/* 2026-09-17:状态 · cwd · 活动摘要 —— 同名多实例靠
                      目录与「在做什么」区分,选中前就能辨认。 */}
                  {cwd && ` · ${cwd}`}
                  {agent.excerpt && ` · ${agent.excerpt}`}
                </span>
              </button>
              );
            })
          )}
        </div>
      )}
      <div className="composer-footer" data-testid="composer-footer">
      <input ref={fileInput} type="file" hidden multiple accept="image/png,image/jpeg,image/webp,image/gif"
        data-testid="composer-file-input" onChange={(event) => {
          addImages(Array.from(event.target.files ?? []));
          event.target.value = "";
        }} />
      <button type="button" className="icon-btn composer-attach" disabled={disabled}
        title={t("composer.attach")} aria-label={t("composer.attach")} onClick={() => fileInput.current?.click()}>
        <WorkspaceIcon name="plus" size={20} />
      </button>
      <ModelSwitcher placement="composer" onOpen={() => {}}
        onOpenSettings={() => { void navigation?.navigate({ kind: "settings", page: "models" }); }} />
      <CodexNativeControls disabled={disabled || checkingCodex} />
      {codexAction && (
        <div className="composer-runtime-switcher" role="group" aria-label={t("codexRuntime.codexLabel")}>
          <button
              type="button"
              className="composer-runtime-pill"
              disabled={disabled || checkingCodex || !!codexTask?.running}
              title={codexTask?.line || undefined}
              onClick={() => void runCodexAction()}
              data-testid={`composer-${codexAction}-codex`}
            >
              {t(codexTask?.running && codexTask.action === codexAction
                ? codexAction === "install" ? "codexRuntime.installing" : "codexRuntime.updating"
                : `codexRuntime.${codexAction}`)}
            </button>
          {codexTask?.running && codexTask.action === codexAction && (
            <button type="button" className="composer-runtime-pill" onClick={cancelCodexAction}>
              {t("codexRuntime.cancelWait")}
            </button>
          )}
        </div>
      )}
      {canStop ? (
        <button
          type="button"
          className="stop-btn"
          onClick={onStop}
          data-testid="composer-stop"
          title={t("composer.stop")}
          aria-label={t("composer.stop")}
        >
          <WorkspaceIcon name="stop" />
        </button>
      ) : (
        <button
          type="button"
          className="primary-btn send-btn"
          onClick={submit}
          title={t("composer.send")}
          aria-label={t("composer.send")}
          disabled={
            disabled ||
            checkingCodex ||
            imageHardBlock ||
            (!text.trim() && images.length === 0)
          }
        >
          <WorkspaceIcon name="send" />
        </button>
      )}
      </div>
      </div>
    </div>
  );
}
