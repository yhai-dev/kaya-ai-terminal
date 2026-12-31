// Chat 容器 —— 左侧消息流 + 输入框
//
// Render-isolation 设计(跟 StatusPill 同款,补在 thinking 阶段 UI 卡死
// 的剩余尾巴):不要直接 `useStore((s) => s.messages)`,那样
// appendReasoning 60Hz 期间每帧 messages 数组引用都换 → Chat 60Hz
// 重渲染 → Composer 跟着 60Hz 重渲染(Composer 无 memo,内部 useState /
// useEffect 每次都跑一遍)。乘以 60 帧后变成主线程可见的卡顿。
//
// 正确做法:useEffect + useStore.subscribe 手动监听 store 变化,
// callback 里用 getState() 算当前依赖的字段;messages 字段用浅比较
// (id / content / toolCalls 引用相等即认为没变)决定是否更新。reasoning
// 字段不在比较里 —— 它由 ReasoningBlock 自己通过 messageId narrow
// selector 订阅,Chat 本身不读 m.reasoning。
import { isChatModelSelectionMissing, chatModelSelectionError } from "../lib/modelLibrary";
import { useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useStore, type Message } from "../lib/store";
import kayaLogo from "../assets/kaya-logo.png";
import { runAgent, stopAgent, isLocalBaseUrl, type OutboundImage, type RunAgentOutcome } from "../lib/llm";
import { hasUsableChatCredential } from "../lib/modelStatus";
import { profileProviderId } from "../lib/modelLibrary";
import { refreshOAuthStatus, useOAuthStates } from "../lib/oauthStates";
import { detectTaskIntent } from "../lib/taskIntent";
import { handleTaskIntent } from "../lib/taskChat";
import { applyUserInputGuard } from "../lib/userInputGuard";
import { recordEvent } from "../lib/audit";
import { MessageItem } from "./MessageItem";
import { Composer } from "./Composer";
import { TodoDock } from "./TodoDock";
import { ChatAuthGate, useChatAccessLocked } from "./ChatAuthGate";
import { ChatTrialBanner } from "./ChatTrialBanner";
import { SupervisorReports } from "./AgentSupervision";
import { tryChatCommand } from "../lib/chatCommands";
import { showToast } from "../lib/toast";

/**
 * 浅比较两个 messages 数组 —— 看 Chat → MessageItem 真正渲染的字段
 * (id / role / content / toolCalls / redactions / kind / taskDraft),跟
 * MessageItem 的 areEqual 同步 —— 任何让 MessageItem 决定重渲染的
 * 字段变化,Chat 这边也得重渲染,否则 MessageItem 拿到的还是旧 m
 * (reference 相等)、旧 props。
 * reasoning 不在比较里 —— 它由 ReasoningBlock 自己通过 messageId
 * narrow selector 订阅,Chat 本身不读 m.reasoning。
 *
 * Round-10 fix: also compare `redactions` and `kind`. The user-input
 * guard stamps `m.redactions` onto the user message at runAgent entry
 * (scrub-first, then truncate). The store keeps the same `m.id` and
 * the same `m.content` (the scrubbed text), so without the
 * `redactions` compare the badge never appeared in the chat UI when
 * the message was redacted. `m.kind` carries the `tool_limit` /
 * `idle_timeout` banner routing on assistant messages — same story,
 * the banner never reached the user without this compare.
 *
 * 返回 true = 等价(Chat 不需要重渲染),false = 不等(Chat 必须重渲染)。
 *
 * 2026-08-18 终审 fix:补 `agentsNotice` 比较 —— /agents 卡片点击绑定/
 * 解除(bindAgentTargetFromCard / unbindAgentTarget,chatCommands.ts)
 * 原经 updateMessage 只改 agentsNotice,缺这项比较时 Chat 判等价不重渲
 * 染,卡片「当前目标/解除」行的出现与消失被 memo 静默吞掉。Round3 起
 * 绑定/解除只写 live agentTarget、不再 updateMessage 回写卡片,比较项
 * 保留作防御性不变量(任何 future agentsNotice 变更都需触发重渲染)。
 */
function messagesRenderablyEqual(a: Message[], b: Message[]): boolean {
  if (a === b) return true;
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    const ma = a[i];
    const mb = b[i];
    if (ma === mb) continue;
    if (ma.id !== mb.id) return false;
    if (ma.role !== mb.role) return false;
    if (ma.content !== mb.content) return false;
    if (ma.toolCalls !== mb.toolCalls) return false;
    if (ma.redactions !== mb.redactions) return false;
    if (ma.kind !== mb.kind) return false;
    if (ma.action !== mb.action || ma.retryText !== mb.retryText) return false;
    if (ma.retryImages !== mb.retryImages || ma.retryHadImages !== mb.retryHadImages) return false;
    if (ma.hiddenInChat !== mb.hiddenInChat) return false;
    // 2026-09-07:host banner 的 displayContent(与 MessageItem 侧
    // messageItemAreEqual 同步)—— host 消息的展示文本更新必须触发重渲染。
    if (ma.displayContent !== mb.displayContent) return false;
    if (ma.taskDraft !== mb.taskDraft) return false;
    if (ma.grantRequest !== mb.grantRequest) return false;
    if (ma.interactionNotice !== mb.interactionNotice) return false;
    if (ma.agentsNotice !== mb.agentsNotice) return false;
    // 2026-08-20 review fix:补 configEditRequest / sessionsNotice 比较 ——
    // respondConfigEditRequest(configEditGrants.ts)在 IPC 成功后
    // updateMessage 只翻 configEditRequest.status(pending→granted/denied),
    // viewSessionFromCard 回写 sessionsNotice —— 缺这两项时 Chat 判等价
    // 不重渲染,ConfigEditCard / SessionsCard 永远停在旧状态(memo 吞回写,
    // 与 MessageItem 侧 messageItemAreEqual 的字段清单对齐)。
    if (ma.configEditRequest !== mb.configEditRequest) return false;
    // 2026-10-21(通用 Agent 配置优化):补 configOptimizeProposal 比较 ——
    // applyConfigOptimize(configOptimize.ts)原地改写卡片状态(pending →
    // applied / rolled_back)与验证报告,缺这项时建议卡永远停在 pending
    // (memo 吞回写,同 configEditRequest / scheduleRequest)。
    if (ma.configOptimizeProposal !== mb.configOptimizeProposal) return false;
    if (ma.sessionsNotice !== mb.sessionsNotice) return false;
    // v41(2026-09-03 e2e 抓出):补 scheduleRequest 比较 ——
    // respondScheduleChange(scheduleRequests.ts)批准/拒绝只翻
    // scheduleRequest.status(pending→granted/denied),缺这项时
    // ScheduleChangeCard 永远停在 pending(memo 吞回写,同上;
    // 单测直渲 MessageItem 覆盖不到,只有全链路 e2e 会暴露)。
    if (ma.scheduleRequest !== mb.scheduleRequest) return false;
  }
  return true;
}

interface ChatDeps {
  streaming: boolean;
  /** /compact 进行中(2026-10-04 range I2):与 streaming 同列禁发。 */
  compacting: boolean;
  messages: Message[];
}

export function Chat({ revealMessage }: { revealMessage?: { id: string } } = {}) {
  const { t } = useTranslation("chat");
  const codexPhase = useStore((s) =>
    s.llmStreaming && s.codexTurnPhase?.conversationId === s.currentConversationId
      ? s.codexTurnPhase.phase
      : null,
  );
  // pushMessage 走 zustand action 引用,稳定,可直接 useStore
  const pushMessage = useStore((s) => s.pushMessage);
  // AppInfo 用于 empty state 副落点。appInfo 是启动 fetch 一次的
  // 运行时字段(见 store.ts round-56),用 narrow selector 拉,
  // 不订阅整个 store 防止 60Hz 重渲染(跟 m.redactions 同款)。
  const appInfo = useStore((s) => s.appInfo);
  // apiKey 用 narrow selector:只在 empty state 渲染 API key 引导提示
  // 提示时需要它,流式阶段不动它。handleSend 验证路径另走 useStore.getState()
  // 拿最新值,不依赖这个闭包(原 ChatDeps.apiKey 设计也是这个原因)。
  const apiKey = useStore((s) => s.llm.apiKey);
  const llmProvider = useStore((s) => s.llm.provider);
  const llmBaseUrl = useStore((s) => s.llm.baseUrl);
  // 2026-08-04 review:本地端点(Ollama/LM Studio/vLLM on localhost)不需要
  // api_key —— CLI 已支持 keyless,桌面端 gate 必须放行,否则 Settings 的
  // Ollama preset 不填假 key 就发不出消息。
  const localEndpoint = useMemo(() => isLocalBaseUrl(llmBaseUrl), [llmBaseUrl]);
  // Phase 3 Task 4(2026-10-17):凭据就绪判定(空态提示用)—— OAuth 条目
  // 空 key 也是「就绪」(token 由 Rust 侧解析)。判定本体与 8 处 gate 同源
  // (modelStatus.hasUsableChatCredential,经 store 现读当前 active 模型的
  // 库 provider);依赖列额外带上 activeModelId / 库列表,保证「切模型 /
  // 库更新」时重算重渲染(窄 selector,不订阅整个 store)。
  const activeModelId = useStore((s) => s.activeModelId);
  const modelLibraryProviders = useStore((s) => s.modelLibraryProviders);
  const credentialReady = useMemo(
    () =>
      hasUsableChatCredential({
        provider: llmProvider,
        baseUrl: llmBaseUrl,
        apiKey,
      }),
    [llmProvider, llmBaseUrl, apiKey, activeModelId, modelLibraryProviders],
  );
  // Phase 3 review Minor:OAuth 状态在 Chat 侧的可见提示。设置页能显示红点,
  // 但 Chat 此前只在发送失败后才有 banner —— 同一个 provider 两处口径不一致。
  // 只读易失缓存;未载时补一次 status(1 个 IPC,按 provider 去重)。
  const oauthStates = useOAuthStates();
  const activeOauthProviderId = useMemo(() => {
    if (llmProvider === "yunhou") return null;
    const provider = modelLibraryProviders.find(
      (p) => p.id === profileProviderId(activeModelId),
    );
    return provider?.auth_kind === "oauth" ? provider.id : null;
  }, [llmProvider, activeModelId, modelLibraryProviders]);
  useEffect(() => {
    if (!activeOauthProviderId) return;
    if (oauthStates[activeOauthProviderId]) return;
    // 不按 ref 记账:设置页「退出登录」经 clearOAuthStatus 删缓存后,Chat
    // 必须能补拉回 idle(否则空态掉进「无提示」)。失败时
    // refreshOAuthStatus 不写缓存、deps 不变 → 不会重试打转。
    void refreshOAuthStatus(activeOauthProviderId);
  }, [activeOauthProviderId, oauthStates]);
  const activeOauthState = activeOauthProviderId
    ? (oauthStates[activeOauthProviderId]?.state ?? null)
    : null;
  // 用 lazy initializer —— 每次 mount 拿到全新对象,避免多个 Chat 实例
  // 共享同一个 messages 数组(任何一处误改都会污染所有实例)
  const [deps, setDeps] = useState<ChatDeps>(() => ({
    streaming: false,
    compacting: false,
    messages: [],
  }));
  const scrollRef = useRef<HTMLDivElement>(null);
  // PTY 启动在 App.tsx 里负责(共享给 Terminal 组件),这里不再重复

  useEffect(() => {
    const update = () => {
      const s = useStore.getState();
      setDeps((prev) => {
        const nextMessages = messagesRenderablyEqual(prev.messages, s.messages)
          ? prev.messages
          : s.messages;
        if (
          prev.streaming === s.llmStreaming &&
          prev.compacting === s.compactInProgress &&
          nextMessages === prev.messages
        ) {
          return prev; // 全部 bail
        }
        return {
          streaming: s.llmStreaming,
          compacting: s.compactInProgress,
          messages: nextMessages,
        };
      });
      // 贴底跟随的 reasoning 补位(2026-08-18 review):messagesRenderablyEqual
      // 故意不比较 m.reasoning,appendReasoning(~20Hz)只换消息对象引用,
      // deps 全部 bail → 下方 [messages, streaming] effect 不重跑 —— 用户
      // 展开思考块中途流式时视口会静默停住。本回调在**每次** store 写
      // (含 reasoning delta)都执行,贴底时补一次 scrollTo:预渲染时序,
      // 每帧收敛,不触发 React 重渲染。messages/streaming 的正式跟随
      // 仍走 effect(提交后时序,scrollHeight 已更新)。
      const el = scrollRef.current;
      if (el && stuckToBottomRef.current) {
        el.scrollTo({ top: el.scrollHeight });
      }
    };
    update();
    return useStore.subscribe(update);
  }, []);

  const { streaming, compacting, messages } = deps;

  // 贴底跟随(2026-08-17 修正):旧实现只在 messages.length / streaming
  // 变化时判断一次是否贴底 —— 流式增长(length 不变)期间内容把视口顶
  // 上去后就再也不滚,即用户报告的"chat 有输出时不自动滚动"。改为:
  // scroll 事件实时维护 stuckToBottomRef(距底 ≤100px 视为贴底),任何
  // 渲染级变化(新消息/流式 delta/工具卡追加)后若贴底就跟到底;用户
  // 主动上滚看历史时不打断,滚回底部附近自动恢复跟随。瞬时滚动 ——
  // 流式 ~20Hz 下 smooth 会排队 lag。
  const stuckToBottomRef = useRef(true);
  useEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    const onScroll = () => {
      stuckToBottomRef.current =
        el.scrollHeight - el.scrollTop - el.clientHeight <= 100;
    };
    el.addEventListener("scroll", onScroll, { passive: true });
    return () => el.removeEventListener("scroll", onScroll);
  }, []);

  // 2026-09-13:WKWebView 首绘时 .chat-scroll 这类 overflow 滚动容器
  // (自动成为合成层)偶发不栅格化 —— 消息早已进 DOM,但屏幕空白,
  // 用户滚一下逼合成器 re-raster 才出现(与 fullscreen_watchdog 记录的
  // tauri#14843 同族)。mount 后做两次延迟 1px 滚动微扰(双 rAF 一次、
  // 300ms 兜底一次),主动触发合成层重绘;位置精确保留,scroll 监听
  // 重算贴底,无副作用。scrollHeight <= clientHeight 时微扰为 no-op。
  useEffect(() => {
    const nudge = () => {
      const node = scrollRef.current;
      if (!node) return;
      const p = node.scrollTop;
      const down = Math.max(p - 1, 0);
      if (down !== p) {
        // 分数像素(如 0.5)时 p-1 会被钳到 0,先归一算出真实目标位,
        // 保证两次赋值都是有效位移(合成器才会 re-raster)且净位置为零。
        node.scrollTop = down;
        node.scrollTop = p;
      } else {
        node.scrollTop = 1;
        node.scrollTop = 0;
      }
    };
    let second = 0;
    const first = window.requestAnimationFrame(() => {
      second = window.requestAnimationFrame(nudge);
    });
    const timer = window.setTimeout(nudge, 300);
    return () => {
      window.cancelAnimationFrame(first);
      window.cancelAnimationFrame(second);
      window.clearTimeout(timer);
    };
  }, []);

  useEffect(() => {
    const el = scrollRef.current;
    if (!el || !stuckToBottomRef.current) return;
    el.scrollTo({ top: el.scrollHeight });
  }, [messages, streaming, codexPhase]);

  const revealedMessage = useRef<typeof revealMessage>(undefined);
  useEffect(() => {
    if (!revealMessage || revealedMessage.current === revealMessage) return;
    const frame = requestAnimationFrame(() => {
      const container = scrollRef.current;
      if (!container) return;
      revealedMessage.current = revealMessage;
      stuckToBottomRef.current = false;
      const message = useStore.getState().messages.find((item) => item.id === revealMessage.id && !item.hiddenInChat);
      const target = message ? document.getElementById(`chat-message-${message.id}`) : null;
      if (target && container.contains(target)) {
        target.scrollIntoView({ block: "center" });
        target.focus({ preventScroll: true });
      } else {
        container.focus({ preventScroll: true });
        showToast("warning", t("pendingDecisions.messageUnavailable"));
      }
    });
    return () => cancelAnimationFrame(frame);
  }, [revealMessage, t]);

  const handleSendWithoutRuntime = (text: string, images: OutboundImage[]) => {
    // chat slash 命令层(2026-08-18):`/` 收归 kaya 自身命令空间,本地
    // 消费(/agents、/help)或转发给绑定的编程 agent,不耗 LLM 回合,
    // 在一切 gate 之前短路。
    // 带图时 Composer 的冲突闸(images + `/` → toast 拦下)已
    // 挡在 onSend 之前,这里不再重复判。
    if (tryChatCommand(text)) return true;
    // 数字走普通发送路径；快捷应答只在抽屉内明确聚焦的待决项生效。
    // 发送正常消息 = 用户想看到后续输出,强制恢复贴底跟随(即使用户
    // 刚才上滚翻了历史)。
    stuckToBottomRef.current = true;
    // 走 useStore.getState() 现取最新值,而不是闭包 deps.apiKey。
    // 修 review finding:用户点「发送」时如果 apiKey / sessionId / shellAlive
    // 刚被改(setLLMConfig / reconnect 触发),deps 还没来得及 flush 到 Chat,
    // 闭包会拿到旧的 apiKey 走错分支。getState() 永远拿当前值,跟原代码语义一致。
    const live = useStore.getState();
    // 凭据闸(Phase 3 Task 4;单一实现在 modelStatus.hasUsableChatCredential):
    // 缺凭据 = 非内置 / 非本地 / 无 apiKey / 非 OAuth —— 与 8 处 gate 同源。
    // Round-138:内置模式(yunhou /chat 代理)不需要 apiKey —— v28 默认
    // provider=yunhou 且 apiKey 恒为空。2026-08-04 review:本地端点
    // (Ollama/LM Studio/vLLM)同样免 key —— 与 CLI(chat_driver.rs 的
    // is_local_base_url)对齐,否则 Settings 的 Ollama preset 不填假 key
    // 就发不出消息。Phase 3:OAuth 条目的 token 由 Rust 侧发送期解析
    // (resolve_bearer),前端不做存在性检查。
    const needsApiKey = !hasUsableChatCredential(live.llm);
    // 本地待办命令直接执行。普通对话和记忆请求交给 Codex。
    const intent = detectTaskIntent(text);
    if ((intent.kind === "none" || intent.kind === "extract" || images.length > 0) &&
        isChatModelSelectionMissing(live)) {
      pushMessage({ role: "assistant", content: t(chatModelSelectionError(live)) });
      return "blocked" as const;
    }
    if (images.length === 0 && intent.kind !== "none") {
      if (intent.kind === "extract" && needsApiKey) {
        pushMessage({
          role: "assistant",
          content: t("validation.apiKeyMissing"),
        });
        return true;
      }
      if (intent.kind === "extract" && !live.shellAlive) {
        pushMessage({
          role: "assistant",
          content: t("validation.shellNotReady"),
        });
        return true;
      }
      // 任务意图路径绕过了 runAgent,需在此处(且仅此处)回显用户消息,
      // 用与 runAgent 相同的 scrub + truncate 管线,保证 PII 不落 store。
      const guarded = applyUserInputGuard(text, "aggressive");
      pushMessage({
        role: "user",
        content: guarded.text,
        redactions: guarded.redactions.length > 0 ? guarded.redactions : undefined,
      });
      if (guarded.wasTruncated && guarded.truncationNotice) {
        pushMessage({
          role: "system",
          content: guarded.truncationNotice,
          kind: "info",
        });
      }
      // 与 runAgent 对齐:任务意图路径也要把 user-input 写入 audit JSONL,
      // 否则审计轨迹在 chat 侧有空洞(任务命令 / 提炼原文不被归档)。
      recordEvent({
        kind: "user-input",
        ts: Date.now(),
        sessionId: useStore.getState().chatSessionId,
        text: guarded.text,
        redactions: guarded.redactions.length > 0 ? guarded.redactions : undefined,
      });
      void handleTaskIntent(intent);
      return true;
    }
    return false;
  };

  const handleSend = (text: string, images: OutboundImage[] = []): RunAgentOutcome | Promise<RunAgentOutcome> | void => {
    const handled = handleSendWithoutRuntime(text, images);
    if (handled) return handled === "blocked" ? "failed" : undefined;
    const live = useStore.getState();
    // apiKey gate(条件 = 上方 needsApiKey;内置模式 / 本地端点免 key 的
    // 注释见 needsApiKey 定义处)。
    if (!hasUsableChatCredential(live.llm)) {
      pushMessage({
        role: "assistant",
        content: t("validation.apiKeyMissing"),
      });
      return "failed";
    }
    return runAgent({ userText: text, images: images.length ? images : undefined });
  };

  // 2026-10-22(配置优化内联进设置页):设置页「分析配置」inline 回合的
  // 消息带 hiddenInChat 标记 —— 持久化 / 审计照旧,但不在 Chat 视图
  // 上屏(整条流程在设置页「配置优化」卡内呈现)。
  const visibleMessages = messages.filter((m) => !m.hiddenInChat);
  // 失权时锁定整个 Chat 面板(消息区 / 报错重试 / 待办),只留门禁引导;
  // 与 ChatAuthGate 同一口径(同一 hook)。
  const chatLocked = useChatAccessLocked();

  return (
    <div className="chat-root">
      <div className="chat-scroll" ref={scrollRef} tabIndex={-1} inert={chatLocked}>
        {visibleMessages.length === 0 && (
          <div className="empty-state">
            <img
              className="empty-logo"
              src={kayaLogo}
              alt=""
              width={96}
              height={96}
              draggable={false}
            />
            <h2>{t("empty.title")}</h2>
            <p>{t("empty.slogan")}</p>
            <p className="empty-codex-scope">{t("empty.codexScope")}</p>
            {!credentialReady && !localEndpoint && (
              <p className="empty-hint">{t("empty.apiKeyHint")}</p>
            )}
            {!apiKey && llmProvider !== "yunhou" && localEndpoint && (
              <p className="empty-hint">{t("empty.localEndpointHint")}</p>
            )}
            {(activeOauthState === "idle" ||
              activeOauthState === "expired" ||
              activeOauthState === "denied" ||
              activeOauthState === "error") && (
              <p className="empty-hint" data-testid="empty-oauth-hint">
                {activeOauthState === "expired"
                  ? t("empty.oauthExpiredHint")
                  : t("empty.oauthLoginHint")}
              </p>
            )}
            {appInfo && (
              <p
                className="empty-version"
                data-testid="empty-version"
              >
                v{appInfo.version} · {appInfo.product_name}
              </p>
            )}
          </div>
        )}
        {visibleMessages.map((m) => (
          <MessageItem key={m.id} m={m} />
        ))}
        <SupervisorReports />
        {codexPhase && (
          <p className="chat-runtime-phase" role="status">
            {t(`codexRuntime.phase.${codexPhase}`)}
          </p>
        )}
      </div>

      {/* Round-130: trial 剩 ≤ 2 天时显示条幅，提示升级。
          spec §6.7 要求「不阻塞输入」—— 只放 chat composer 上面的小条幅。 */}
      <div style={{ display: "contents" }} inert={chatLocked}>
        <ChatTrialBanner />
        {/* 跨 Agent To Do List 区(2026-09-21 重设计):composer 上方可折叠
            todo 列表,只列 todoList 跨 Agent 条目(不含 tasks 记录条目),
            会话级开合、默认收起。 */}
        <TodoDock />
      </div>
      <ChatAuthGate>
        <Composer
          onSend={handleSend}
          onSendWithoutRuntime={handleSendWithoutRuntime}
          onStop={() => stopAgent()}
          disabled={streaming || compacting}
          stoppable={streaming}
        />
      </ChatAuthGate>
    </div>
  );
}
