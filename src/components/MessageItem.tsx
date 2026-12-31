import { isDecisionMessage, MessageDecisionCard } from "./MessageDecisionCard";
import { memo, useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import ReactMarkdown, { type Components } from "react-markdown";
import remarkGfm from "remark-gfm";
import { boundChatSessionId, useStore, type Message, type ToolCall } from "../lib/store";
import { splitMarkdownBlocks } from "../lib/markdownBlocks";
import { stripThinkBlocks } from "../lib/thinkStrip";
import { firstLine, formatMonthDayTime } from "../lib/text";
import { peerDeviceDisplayName } from "../lib/peerDeviceName";
import { openExternalUrl } from "../lib/tauri";
import { CoordinationPlanReference } from "./CoordinationPlanCard";
import { friendlyToolErrorKey } from "../lib/toolErrorDisplay";
import { bindAgentTargetFromCard, unbindAgentTarget, viewSessionFromCard, sendImageToAgent } from "../lib/chatCommands";
import { resumeChat } from "../lib/resumeChat";
import { newChatSession } from "../lib/newChatSession";
import { runAgent, type OutboundImage } from "../lib/llm";
import { imageCapability, providerOfActiveModel } from "../lib/imageCapability";
import { observeImageVisibility } from "../lib/imageVisibility";
import { useChatModels, selectionDisplayName } from "../lib/chatModels";
import { toast } from "../lib/toast";
import kayaIcon from "../assets/kaya-icon.svg";

// 截断软上限 —— observer 模式下没有 run_shell 触发的截断,这个 UI
// 暂时保留给历史消息 / 后续 tool 沿用。值跟原 store.OUTPUT_SOFT_LIMIT (50_000) 同步。
const OUTPUT_SOFT_LIMIT = 50_000;

/** `/agents` 卡片(chat slash 命令,2026-08-18):列出运行中协同 agent,
 *  点击绑定本会话的转发目标;头部显示当前绑定。
 *  Round2 M-1:头部改读 **live `agentTarget`**(narrow selector 订阅)——
 *  此前读卡片快照 boundTabId,转发侧 stale 清绑定(setAgentTarget(null))
 *  后头部仍显示「已绑定 + 解除」,与实际绑定态分叉。Round3:
 *  boundTabId 死字段删除 —— 卡片不存绑定快照,绑定/解除只写 live
 *  agentTarget(无 updateMessage 回写)。2026-08-18 review minor #2:
 *  label/displayName 直读绑定快照(绑定写入时取自卡片 item,已过 guard),
 *  不再从 live tabId 反向查卡片 items。按钮 fail-closed —— 绑定死 pane
 *  时转发侧复验拒绝并清绑定。 */
function AgentsCard({ m }: { m: Message }) {
  const { t } = useTranslation(["chat", "common"]);
  const notice = m.agentsNotice!;
  // live 绑定态(非卡片快照):stale 清除后头部即时消失。
  const agentTarget = useStore((s) => s.agentTarget);
  return (
    <div className="agents-card" data-testid="agents-card">
      <div className="agents-card-title">{t("commands.agentsTitle")}</div>
      {agentTarget ? (
        <div className="agents-card-bound">
          <span>
            {agentTarget.deviceId
              ? `[${peerDeviceDisplayName(agentTarget.deviceName ?? "", agentTarget.deviceId)}] `
              : ""}
            {t("commands.agentsBound", {
              label: agentTarget.label,
              agent: agentTarget.displayName,
            })}
          </span>
          <button
            className="ghost-btn"
            onClick={() => unbindAgentTarget()}
            data-testid="agents-unbind"
          >
            {t("commands.agentsUnbind")}
          </button>
        </div>
      ) : null}
      {notice.items.length === 0 ? (
        <div className="agents-card-empty">{t("commands.agentsEmpty")}</div>
      ) : (
        <div className="agents-card-list">
          {notice.items.map((it) => (
            <div className="agents-card-item" key={it.tabId}>
              <span>
                {it.deviceId
                  ? `[${peerDeviceDisplayName(it.deviceName ?? "", it.deviceId)}] `
                  : ""}
                {it.label} · {it.displayName}
                {it.accessMode === "observe" ? ` · ${t("common:agentsSidebar.observeOnly")}` : ""}
                {it.waiting ? ` · ${t("commands.agentsWaiting")}` : ""}
              </span>
              <button
                className="ghost-btn"
                onClick={() => bindAgentTargetFromCard(m.id, it.tabId)}
                data-testid={`agents-bind-${it.tabId}`}
              >
                {t("commands.agentsBind")}
              </button>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

/** `/sessions` 卡片(chat slash 命令,2026-08-18):列出历史对话 session
 *  (audit trail 投影),点「查看」把该 session 的对话历史重建为一条只读
 *  消息(viewSessionFromCard 另推新消息,不回写卡片 —— 无 pending 语义,
 *  历史卡片的按钮保持可点,session 被清理时 audit_read_session 报错走
 *  toast,fail-closed)。 */
function SessionsCard({ m }: { m: Message }) {
  const { t } = useTranslation("chat");
  const currentSessionId = useStore((s) => s.chatSessionId);
  const boundSessionId = useStore(boundChatSessionId);
  const notice = m.sessionsNotice!;
  return (
    <div className="agents-card" data-testid="sessions-card">
      <div className="agents-card-title">{t("commands.sessionsTitle")}</div>
      {notice.items.length === 0 ? (
        <div className="agents-card-empty">{t("commands.sessionsEmpty")}</div>
      ) : (
        <div className="agents-card-list">
          {notice.items.map((it) => (
            <div className="agents-card-item" key={it.sessionId}>
              <span>
                {formatMonthDayTime(it.startedAt)} · {it.sessionId}
                {it.sessionId === currentSessionId ? ` · ${t("commands.sessionsCurrent")}` : ""}
                {` · ${t("commands.sessionsUserInputs", { count: it.userInputs })}`}
              </span>
              <button
                className="ghost-btn"
                onClick={() => void viewSessionFromCard(it.sessionId)}
                data-testid={`sessions-view-${it.sessionId}`}
              >
                {t("commands.sessionsView")}
              </button>
              {it.sessionId !== boundSessionId && (
                <button type="button" className="ghost-btn"
                  data-testid={`sessions-resume-${it.sessionId}`}
                  onClick={() => void resumeChat(it.sessionId, it.startedAt)}>
                  {t("commands.sessionsResume")}
                </button>
              )}
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

function ToolCallBlock({ tc }: { tc: ToolCall }) {
  const { t } = useTranslation("chat");
  // coding 模式噪音治理(2026-08-17):host 监控回合里 agent 例行调的
  // terminal_read/terminal_write 会把整屏画面转储进 chat,纯干扰用户
  // —— 默认折叠(头部状态行保留,点头行可展开看原文);coding 关闭或
  // 其他工具(run_shell 等)照旧默认展开。
  const codingMode = useStore((s) => s.codingMode);
  const hostPlumbing =
    tc.name === "terminal_read" || tc.name === "terminal_write";
  const [open, setOpen] = useState(!(codingMode && hostPlumbing));
  // I2 (2026-08-20 review):初始折叠态依赖 codingMode,但 useState 只在
  // mount 时取值 —— 用户切换 coding 模式后已挂载的卡片不会自动更新
  // (terminal_read/write 卡仍按旧模式折叠/展开)。补 effect 跟随
  // codingMode 切换折叠态(hostPlumbing 由 tc.name 决定,卡片挂载后
  // 恒定,放 deps 只是形式完整性)。
  useEffect(() => {
    setOpen(!(codingMode && hostPlumbing));
  }, [codingMode, hostPlumbing]);
  const [expanded, setExpanded] = useState(false);

  const statusLabel: Record<ToolCall["status"], string> = {
    pending: t("message.tool.status.pending"),
    running: t("message.tool.status.running"),
    done: t("message.tool.status.done"),
    error: t("message.tool.status.error"),
  };

  const args =
    tc.args && typeof tc.args === "object"
      ? (tc.args as Record<string, unknown>)
      : null;
  const asStr = (v: unknown) => (typeof v === "string" ? v : "");
  const previewRaw = !args
    ? ""
    : tc.name === "run_shell" || tc.name === "commandExecution"
      ? asStr(args.command)
      : tc.name === "webSearch"
        ? asStr(args.query)
        : tc.name === "mcpToolCall"
          ? [asStr(args.server), asStr(args.tool)].filter(Boolean).join("/")
          : tc.name === "fileChange" && Array.isArray(args.paths)
            ? args.paths.filter((p): p is string => typeof p === "string").slice(0, 3).join(", ")
            : tc.name === "collabAgentToolCall"
              ? asStr(args.tool)
              : "";
  const isCommand = previewRaw.length > 0;
  const cmdPreview = firstLine(previewRaw, 80);
  const durationSec =
    tc.finishedAt && tc.startedAt
      ? Math.max(0, (tc.finishedAt - tc.startedAt) / 1000)
      : null;
  // Round-117 review follow-up (Fix 4): surface WHY a tool call
  // produced no output. Without these badges, the user sees
  // "(无输出)" and has no signal whether the command timed out
  // (LLM should have retried with narrower scope), was truncated
  // (LLM should have split the call), or exited non-zero. The LLM
  // now gets a [host] marker in the same cases (Fix 1); this is
  // the user-facing mirror so the human inspecting the chat card
  // also sees the failure mode.
  const showTimeoutBadge = tc.timedOut === true;
  const showTruncatedBadge = tc.outputTruncated === true;
  const showExitCodeBadge =
    tc.exitCode !== undefined &&
    tc.exitCode !== null &&
    tc.exitCode !== 0 &&
    // Don't double-up with timeout (timeout implies exitCode=null).
    !showTimeoutBadge;
  // 决定 output 显示:展开 → outputFull;否则 output(可能已截断)
  const visibleOutput = expanded && tc.outputFull ? tc.outputFull : tc.output;

  return (
    <div className={`tc-block tc-${tc.status}`}>
      {/* role="button" + tabIndex + Enter/Space:div onClick 对键盘用户
          不可达(round 审计 a11y);aria-expanded 让读屏知道折叠状态。 */}
      <div
        className="tc-header"
        role="button"
        tabIndex={0}
        aria-expanded={open}
        onClick={() => setOpen(!open)}
        onKeyDown={(e) => {
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            setOpen(!open);
          }
        }}
      >
        <span className={`tc-status-dot dot-${tc.status}`} />
        <span className="tc-name">{tc.name}</span>
        {isCommand && cmdPreview.text && (
          <code className="tc-cmd-preview">{cmdPreview.text}</code>
        )}
        <span className="tc-status-label">{statusLabel[tc.status]}</span>
        {showTimeoutBadge && (
          <span
            className="tc-badge tc-badge-timeout"
            title={t("message.tool.badgeTimeoutTitle")}
          >
            {t("message.tool.badgeTimeout")}
          </span>
        )}
        {showTruncatedBadge && (
          <span
            className="tc-badge tc-badge-truncated"
            title={t("message.tool.badgeTruncatedTitle")}
          >
            {t("message.tool.badgeTruncated")}
          </span>
        )}
        {showExitCodeBadge && (
          <span
            className="tc-badge tc-badge-exit"
            title={t("message.tool.badgeExitTitle", { code: tc.exitCode })}
          >
            {t("message.tool.badgeExit", { code: tc.exitCode })}
          </span>
        )}
        {durationSec !== null && (
          <span className="tc-duration">{durationSec.toFixed(1)}s</span>
        )}
        <span className="tc-toggle">{open ? "▾" : "▸"}</span>
      </div>

      {tc.status === "error" && tc.error && (
        <div className="tc-error-banner" role="alert">
          <span className="tc-error-icon">⚠</span>
          {/* 2026-09-07(简单有效):`[policy:*]` / `[safety:*]` deny 前缀
              是给 LLM 映射规则用的(PRIVACY.md 7 子类契约),用户看这串
              英文无法行动 —— 映射成人话上屏,原文进 title tooltip。 */}
          <span
            className="tc-error-text"
            title={friendlyToolErrorKey(tc.error) ? tc.error : undefined}
          >
            {tc.error === "shell disconnected"
              ? t("message.tool.shellDisconnected")
              : (() => {
                  const friendlyKey = friendlyToolErrorKey(tc.error);
                  return friendlyKey ? t(friendlyKey) : tc.error;
                })()}
          </span>
        </div>
      )}

      {open && (visibleOutput !== undefined || tc.error) && (
        <div className="tc-output-wrap">
          {/* 无 error 或失败命令带非空输出时展示 output */}
          {visibleOutput !== undefined && (!tc.error || visibleOutput.length > 0) && (
            <pre className="tc-output">
              {visibleOutput || <span className="tc-muted">{t("message.tool.noOutput")}</span>}
            </pre>
          )}
          {/* 截断 / 展开切换 */}
          {/* review 修复:展开按钮必须同时要求 `outputFull` 存在。
              生产代码(Rust 架构)中 `outputFull` 零生产者 —— 只有
              `outputTruncated: true` 被写(见 llmEventListener.ts)。
              仅凭 outputTruncated 渲染按钮 = reload 后或运行时的
              静默无操作按钮(点了 visibleOutput 不变)。加
              `outputFull !== undefined` 条件后,没有完整内容的截断
              输出只显示截断徽标,不再渲染死按钮。 */}
          {tc.outputTruncated && tc.outputFull !== undefined && (
            <div className="tc-truncated-bar">
              <span className="tc-muted">
                {t("message.tool.truncated", {
                  limit: (OUTPUT_SOFT_LIMIT / 1000).toFixed(0),
                  full: tc.outputFull
                    ? t("message.tool.truncatedFull", {
                        size: (tc.outputFull.length / 1000).toFixed(1),
                      })
                    : "",
                })}
              </span>
              <button
                className="ghost-btn tc-expand-btn"
                onClick={() => setExpanded(!expanded)}
                data-testid="tc-expand"
              >
                {expanded ? t("message.tool.collapse") : t("message.tool.expand")}
              </button>
            </div>
          )}
          {tc.redactions && tc.redactions.length > 0 && (
            <div className="redaction-badge" data-testid="tc-redaction-badge">
              {"🔒 "}
              {t("message.tool.redacted", {
                count: tc.redactions.reduce((s, r) => s + r.count, 0),
              })}
              {t("message.tool.redactedCategories", {
                categories:
                  tc.redactions.length <= 3
                    ? tc.redactions
                        .map((r) => `${r.category}×${r.count}`)
                        .join(", ")
                    : tc.redactions
                        .slice(0, 3)
                        .map((r) => `${r.category}×${r.count}`)
                        .join(", ") +
                      t("message.tool.redactedOverflow", {
                        count: tc.redactions.length - 3,
                      }),
              })}
            </div>
          )}
        </div>
      )}
    </div>
  );
}

/**
 * Reasoning / chain-of-thought 折叠块 —— 默认折叠(thinking 内容通常很长)。
 *
 * 关键:**按 messageId 做 narrow selector 订阅**,而不是从 props 接 reasoning
 * 字符串。这样:
 *   - 父 MessageItem 的 memo 可以完全忽略 m.reasoning 字段(见下方
 *     areEqual),正在思考的那条 message 本体不重渲染,<ReactMarkdown> 不重跑
 *   - 只有这个 ReasoningBlock 自己每帧更新一次"字数"label(几个文本节点,
 *     成本可忽略),不再连带触发整条 message 的 markdown reparse
 *
 * thinking 模式关闭时 reasoning 始终 undefined,组件返回 null,空 div 也没。
 */
function ReasoningBlock({ messageId }: { messageId: string }) {
  const { t } = useTranslation("chat");
  // narrow selector —— zustand 只在 *本订阅器返回值的引用变化* 时才让本组件
  // 重渲染(`Object.is(prevResult, nextResult)`)。下面这个 find()?.reasoning
  // 返回的是 message.reasoning 字符串本身,只有 appendReasoning(messageId)
  // 真改了这条 message 的 reasoning 时才会变 —— 其他 message 的 reasoning
  // 变化、或不相关的 store 写(setShellAlive / setScrubLevel / setEnvCache
  // 等)都不会让本组件重渲染。
  //
  // 但 *selector 函数本身* 在任何 store 写入都会被 zustand 调一次去算新快照,
  // 也就是说每次 store 写都跑一次 messages.find()(命中即停,平均扫 N/2)。
  // 整体成本估算:
  //   - M = 当前挂载的 ReasoningBlock 数(= 开了 thinking 的可见 assistant
  //     message 数;thinking 不开时恒 0)
  //   - N = messages 数组长度,硬上限 = MAX_STORE_MESSAGES = 1000
  //     (store.ts:85;注意不是 maxContextMessages —— 那是发给 LLM 的上下文
  //     窗口,与 store 容量无关)
  //   - 单次 store 写的 finder 工作:M × N 次引用比较 ≈ M*N × 10ns
  //   - 典型流式(M 个位数、N=1000、20Hz delta):20 × 5 × 1000 × 10ns
  //     ≈ 1ms/sec,可忽略
  //   - 病态上界 M=N=1000、60Hz:60 × 10⁶ × 10ns ≈ 600ms/sec —— 该上界
  //     要求 1000 条消息全部带 reasoning 且全部挂载,现实会话达不到
  // 真正贵的是 memo bail 失败时的 markdown reparse(那次几十 ms),memo 已经把
  // 它截断。
  //
  // 若将来真逼近病态上界(场景:本地长 session 全量开 thinking 的 power
  // user),再把 reasoning 拆成独立 slice(`reasoningById: Record<string,
  // string>`,O(1) 查找)。当前会话规模下做这个改造收益 < 1ms/sec,不值得
  // 为它增加 appendReasoning / store migration 的复杂度。
  const reasoning = useStore((s) =>
    s.messages.find((m) => m.id === messageId)?.reasoning,
  );
  const [open, setOpen] = useState(false);
  if (!reasoning) return null;
  const len = reasoning.length;
  return (
    <div className="reasoning-block" data-testid="reasoning-block">
      {/* 同 ToolCallBlock 的 tc-header:键盘可达(role/tabIndex/Enter/Space)*/}
      <div
        className="reasoning-header"
        role="button"
        tabIndex={0}
        aria-expanded={open}
        onClick={() => setOpen(!open)}
        onKeyDown={(e) => {
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            setOpen(!open);
          }
        }}
        data-testid="reasoning-toggle"
      >
        <span className="reasoning-icon">💭</span>
        <span className="reasoning-label">{t("message.reasoning.label")}</span>
        <span className="reasoning-len">{t("message.reasoning.len", { count: len })}</span>
        <span className="reasoning-chevron">{open ? "▾" : "▸"}</span>
      </div>
      {open && (
        <pre
          className="reasoning-content"
          data-testid="reasoning-content"
        >
          {reasoning}
        </pre>
      )}
    </div>
  );
}

// markdown 渲染配置提升到模块级:每次渲染传同一个引用,memo 的浅比较
// (props 引用相等)才能对 sealed 块生效。内容跟 v1.1.7 内联版本完全一致。
const markdownRemarkPlugins = [remarkGfm];

const markdownComponents: Components = {
  // v1.1.7:显式覆盖 react-markdown 默认的 `a` 渲染器。
  // 默认渲染的 `<a href>` 在 WKWebView(Tauri 单 WebView 架构)
  // 里直接 in-place 导航,会替换整个 kaya UI(用户报告的"点链接
  // 全屏覆盖、回不来"bug)。新渲染器:
  // - 外部 href 的 onClick → e.preventDefault() + openExternalUrl()
  //   → macOS 系统默认浏览器打开,kaya WebView 保持原状
  // - 同文档 `#fragment` 保留原生页内跳转;其它 relative / unsupported
  //   scheme 渲染为 inert text,避免把 kaya 导航走
  // - 外部链接失败时 fire-and-forget,不污染聊天
  //
  // v1.1.7 review fix:
  // - `node` prop 必须 destructure 出来 —— react-markdown 把它当
  //   ExtraProps 传过来,如果不取走会通过 `{...props}` spread 到
  //   `<a>` 上,在 console 触发 `React does not recognize the 'node'
  //   prop on a DOM element` warning,并把 ast node 序列化进 DOM 属性
  // - `preventDefault()` 仅用于 external href;fragment 不拦截默认行为。
  //   unsupported / empty href 不会创建可导航的 `<a>` 元素
  a: ({ node: _node, href, children, ...props }) => {
    const isFragmentHref =
      typeof href === "string" && href.startsWith("#");
    const isExternalHref =
      typeof href === "string" &&
      /^(?:https?|mailto|tel):/i.test(href);

    // Keep same-document fragments usable without sending
    // them through the external opener. Other relative or
    // unsupported schemes stay inert so they cannot navigate
    // the Tauri WebView away from kaya.
    if (!isFragmentHref && !isExternalHref) {
      return (
        <span className="message-link-blocked">
          {children}
        </span>
      );
    }

    return (
      <a
        {...props}
        href={href}
        target={isFragmentHref ? undefined : "_blank"}
        rel={isFragmentHref ? undefined : "noopener noreferrer"}
        onClick={(e) => {
          if (isFragmentHref) return;
          e.preventDefault();
          if (typeof href !== "string") return;
          void openExternalUrl(href);
        }}
      >
        {children}
      </a>
    );
  },
  // Assistant content is untrusted: a remote markdown image
  // would trigger a network request merely by rendering the
  // message. Keep image syntax inert so LLM output cannot
  // create a silent tracking/egress channel.
  img: ({ node: _node, src: _src, alt }) =>
    alt ? (
      <span
        className="message-image-alt"
        role="img"
        aria-label={alt}
      >
        {alt}
      </span>
    ) : null,
};

/**
 * 单个 markdown 块的渲染。默认浅比较:content 字符串不变 → 整条 bail,
 * <ReactMarkdown> 不重跑 unified pipeline。sealed(已完成)块靠这个 memo
 * 封住,流式 delta 到达时永远只有尾部 in-progress 块重解析。
 */
const MarkdownBlock = memo(function MarkdownBlock({
  content,
}: {
  content: string;
}) {
  return (
    <ReactMarkdown
      remarkPlugins={markdownRemarkPlugins}
      components={markdownComponents}
    >
      {content}
    </ReactMarkdown>
  );
});

/**
 * 流式 markdown 的稳定前缀分块渲染。
 *
 * 背景:Rust 端把 LLM text_delta 按 50ms 批量上抛
 * (crates/kaya-core/src/llm/events.rs) → llmEventListener →
 * appendToMessage,流式期间本条 message 以 ~20Hz 重渲染。若整条 content
 * 每个 delta 都完整跑一遍 unified/remark pipeline,单 turn 解析成本是
 * O(n²)(30KB 回答在收尾阶段每 50ms 重解析 30KB),与 xterm 渲染、键盘
 * 输入抢主线程。
 *
 * 这里把 content 按空行边界切块(见 lib/markdownBlocks.ts,围栏安全):
 * sealed 块内容不再变化,经 MarkdownBlock 的 memo 直接 bail;只有尾部
 * 块随 delta 重解析。单 turn 总解析量 ~O(n)。key 用数组下标 —— 分块
 * 具有前缀稳定性,sealed 块只追加不移动。
 */
function MarkdownContent({
  content,
  stripThink = false,
}: {
  content: string;
  // 2026-09-06:assistant 正文渲染前兜底剥除完整 <think> 块(防旧
  // localStorage 消息与任何漏网;主防线在 Rust agent loop 的
  // think_strip.rs)。user 消息不剥 —— 用户故意输入的标签文本原样显示。
  stripThink?: boolean;
}) {
  const blocks = useMemo(
    () => splitMarkdownBlocks(stripThink ? stripThinkBlocks(content) : content),
    [content, stripThink],
  );
  return (
    <>
      {blocks.map((b, i) => (
        <MarkdownBlock key={i} content={b} />
      ))}
    </>
  );
}

/**
 * E51(2026-09-18):错误/超时 banner 的「重试」动作 —— 用 banner 生成时
 * 快照进消息条目的原文(m.retryText,v2.3.3 review R1)重新 runAgent,
 * 快照缺失(reload 后 retryText 已被持久化层 strip)时不渲染重试,绝不
 * 回退 store.lastSentText —— 那是后一回合的原文。快照语义:点哪条
 * banner 就重发哪条对应的原文。流式中禁用(runAgent 会被 busy 闸早退,
 * 禁掉比点了没反应清晰)。
 * 2026-10-02 粘贴图片:重发时把图片暂存(getLastSentImages,与
 * lastSentText 同生命周期)一并带回。
 */
function RetryAction({
  retryText,
  retryImages,
  retryHadImages,
}: {
  retryText?: string;
  retryImages?: OutboundImage[];
  retryHadImages?: boolean;
}) {
  const { t } = useTranslation("chat");
  const streaming = useStore((s) => s.llmStreaming);
  // 只认本条 banner 的快照。纯图片消息的原文是空串，仍是合法快照；
  // reload 后快照缺失时按钮直接消失，不回退全局暂存（可能属于另一回合）。
  if (retryText === undefined) return null;
  const text = retryText;
  const onRetry = () => {
    // 图片只认本条 banner 的快照:原回合有图但快照已丢(reload)时明确
    // 拒绝,绝不借用别回合的全局暂存。
    if (retryHadImages && !retryImages?.length) {
      toast.warning(t("finishBanner.retryImagesLost"));
      return;
    }
    const images = retryImages?.length ? retryImages : null;
    // 2026-10-03 复审修复:带图重试也要过能力闸 —— 失败后用户可能已切到
    // 不支持看图的模型,直发会绕开 Composer 的能力闸在上游 400。判定
    // 快照现取(点击时刻的当前模型),与 Composer 同一 imageCapability
    // 口径;support = no 时 toast 明示并放弃重试(不静默、不发送),
    // unknown 维持 warn-but-allow(与发送闸一致)。
    if (images?.length) {
      const st = useStore.getState();
      const cap = imageCapability({
        provider: st.llm.provider,
        byokModel: st.llm.model,
        builtinModelId: st.builtinChatModel,
        builtinDisplayName:
          st.llm.provider === "yunhou"
            ? (selectionDisplayName(
                useChatModels.getState().models,
                st.builtinChatModel,
              ) ?? t("composer.imagesDefaultModel"))
            : "",
        // 2026-10-03 设计修订:活动条目的三态声明,与 Composer 同口径。
        vision:
          st.modelProfiles.find((p) => p.id === st.activeModelId)?.vision ??
          "auto",
        // 2026-10-24 匹配收敛:目录蒸馏优先(与 Composer 同一实现)。
        libraryProvider: providerOfActiveModel(
          st.modelLibraryProviders,
          st.activeModelId,
        ),
        builtinCatalogModels: useChatModels.getState().models,
      });
      if (cap.support === "no") {
        toast.warning(
          cap.builtinBlocked
            ? t("composer.imagesUnsupportedBuiltin")
            : t("composer.imagesUnsupported", { model: cap.modelLabel }),
        );
        return;
      }
      if (cap.support === "unknown") {
        toast.warning(
          t("composer.imagesTargetUnknown", {
            count: images.length,
            model: cap.modelLabel,
          }),
        );
      }
    }
    void runAgent({ userText: text, images: images ?? undefined });
  };
  return (
    <button
      type="button"
      className="message-kind-action"
      data-testid="message-kind-action-retry"
      disabled={streaming}
      onClick={onRetry}
    >
      {t("finishBanner.retryAction")}
    </button>
  );
}

/** 2026-11-12(Task 7,内存泄漏修复;fix round 1 双向门控):图片
 *  「可视才挂 <img>/decode」。每图恒定一个 IntersectionObserver:
 *  enter 挂全质量 <img>,exit 卸载恢复同尺寸轻量占位 —— 解码(RGBA)
 *  内存有界于当前可视集,反复滚动不累积(32 MiB 源预算管不到解码
 *  膨胀)。无 IntersectionObserver 的环境(旧 WebView / jsdom)按
 *  立即可见处理 —— 既有缩略图用例语义不变。data: 白名单守卫由调用方
 *  (下方渲染分支)承担,本组件只收白名单内的 src。
 *  effect 空依赖:observer 生命周期 = 本组件挂载期;组件卸载(消息
 *  移除 / dataUrl 被预算淘汰)时 dispose 恰好一次。 */
function LazyMessageImage({ src }: { src: string }) {
  const [visible, setVisible] = useState(false);
  const wrapRef = useRef<HTMLSpanElement>(null);
  useEffect(() => {
    const el = wrapRef.current;
    if (!el) return;
    return observeImageVisibility(el, (v) => setVisible(v));
  }, []);
  return (
    <span ref={wrapRef} className="message-image-lazy">
      {visible ? (
        <img data-testid="message-image" src={src} alt="" />
      ) : (
        <span
          className="message-image-placeholder"
          data-testid="message-image-placeholder"
        />
      )}
    </span>
  );
}

function MessageItemInner({ m }: { m: Message }) {
  const { t } = useTranslation("chat");
  // kind banner: distinct visual treatment when this message is a
  // system-level notice ("已达工具调用上限", "LLM 流式响应超时") rather
  // than user-typed / model-generated content. The icon + .message-kind-*
  // class makes these unmissable in the scrollback.
  const kindBanner = (() => {
    if (!m.kind) return null;
    if (m.kind === "warning") {
      return (
        <div className="message-kind-banner message-kind-warning" data-testid="message-kind-warning">
          <span className="message-kind-icon">⚠</span>
          <span>{m.content}</span>
          {/* E51:超时 / 登录过期等 warning 终态同样给「重试」入口。 */}
          {m.action === "retry" && (
            <RetryAction
              retryText={m.retryText}
              retryImages={m.retryImages}
              retryHadImages={m.retryHadImages}
            />
          )}
        </div>
      );
    }
    if (m.kind === "error") {
      return (
        <div className="message-kind-banner message-kind-error" data-testid="message-kind-error">
          <span className="message-kind-icon">⛔</span>
          <span>{m.content}</span>
          {/* v44(2026-09-14):上游拒绝终态 banner 的「开新会话」动作。
              点击即开新会话(newChatSession 与顶栏 + 按钮同一条路径),
              不再要求用户自己敲 /new。 */}
          {m.action === "new_session" && (
            <button
              type="button"
              className="message-kind-action"
              data-testid="message-kind-action-new-session"
              onClick={() => newChatSession()}
            >
              {t("finishBanner.newSessionAction")}
            </button>
          )}
          {/* E51(2026-09-18):generic error 终态 banner 的「重试」动作。 */}
          {m.action === "retry" && (
            <RetryAction
              retryText={m.retryText}
              retryImages={m.retryImages}
              retryHadImages={m.retryHadImages}
            />
          )}
        </div>
      );
    }
    // coding 模式(Task 5):host 指令回合的 UI 回声 —— kaya 自主汇报
    // 「对方在等决策 / 跑完了」时以 user role + kind "host" 进消息流,
    // 渲染为中性灰 banner,与 warning/error 的告警色区分。
    // 2026-09-07(简单有效):displayContent 存在时只显示它(一句事实),
    // content 里的完整 LLM 指令(terminal_read 用法 / 纪律约束)不上屏。
    if (m.kind === "host") {
      return (
        <div className="message-kind-banner message-kind-host" data-testid="message-kind-host">
          <span className="message-kind-icon">⚙</span>
          <span>{m.displayContent ?? m.content}</span>
        </div>
      );
    }
    // Round-26: render `kind: "info"` as a soft notice banner.
    // Distinct from `warning` (yellow ⚠) and `error` (red ⛔):
    // `info` (blue ℹ) is for non-urgent, non-error notices like the
    // truncation notice ("已截断: 原 5.0 KiB → 4.0 KiB") that the
    // store `info` field was added in v16 to support. The
    // truncation notice at `src/lib/llm.ts:67-71` is the first
    // production user; future soft notices (e.g. model fallback,
    // rate limit) can also use `kind: "info"`.
    if (m.kind === "info") {
      return (
        <div className="message-kind-banner message-kind-info" data-testid="message-kind-info">
          <span className="message-kind-icon">ℹ</span>
          <span>{m.content}</span>
        </div>
      );
    }
    return null;
  })();

  const remoteOriginBadge = m.remoteOrigin ? (
    <div className="message-remote-origin" data-testid={`message-remote-origin-${m.id}`}>
      {t("commands.peerHostReplyFrom", {
        device: peerDeviceDisplayName(m.remoteOrigin.deviceName, m.remoteOrigin.deviceId),
      })}
    </div>
  ) : null;

  return (
    <div id={`chat-message-${m.id}`} data-message-id={m.id} tabIndex={-1}
      className={`message message-${m.role}${m.kind ? ` message-kind message-kind-${m.kind}` : ""}`}>
      <div className="message-role">
        {m.role === "assistant" ? (
          // assistant 徽标用 kaya 图标(品牌一致,替换原 "YH" 文本);
          // alt 保留角色文案供读屏。
          <img
            className="message-role-icon"
            src={kayaIcon}
            alt={t("message.role.assistant")}
          />
        ) : m.role === "user" ? (
          t("message.role.user")
        ) : (
          t("message.role.system")
        )}
      </div>
      <div className="message-body">
        {isDecisionMessage(m) ? (
          <MessageDecisionCard message={m} />
        ) : m.agentsNotice ? (
          <AgentsCard m={m} />
        ) : m.sessionsNotice ? (
          <SessionsCard m={m} />
        ) : (
          <>
            {/* ReasoningBlock 按 messageId 自己订阅,不从 m.reasoning 走 props。
                role gate:reasoning 通道只可能挂在 assistant 上,user/system 消息
                完全不需要订阅,省下 N-1 个无意义的 zustand selector 唤醒。 */}
            {m.role === "assistant" && !kindBanner && <ReasoningBlock messageId={m.id} />}
            {/* 2026-10-02 粘贴图片(Task 7):用户消息图片,渲染在正文
                MarkdownContent 之前。缩略图直出 <img src=dataUrl> —— data:
                是本地 base64,与 markdownComponents 里 assistant 远程 img
                惰性化分支(:746 附近,防 LLM 输出静默外联)互不干扰。
                persist 剥离 images 后只剩 imageCount(rehydrate 形态),
                渲染占位小字。
                Task 9(P2):data: 白名单守卫 —— 非 data: 的 dataUrl 一律不
                渲染 img(防未来生产者写入远程 URL 被静默渲染成外联请求;
                path 字段绝不作为 img src);path 存在时 chip 下出「发送给
                agent」小按钮(路径交接,sendImageToAgent)。 */}
            {m.role === "user" && m.images && m.images.length > 0 && (
              <div className="message-images">
                {m.images.map((img) => (
                  <div key={img.id} className="message-image-chip">
                    {img.dataUrl ? (
                      img.dataUrl.startsWith("data:") && (
                        <LazyMessageImage src={img.dataUrl} />
                      )
                    ) : (
                      // 2026-11-12 Task 7(32 MiB live 预算淘汰):dataUrl
                      // 已被摘(内存回收),渲染淘汰占位;path(发送给
                      // agent 路径交接)与下方按钮不受影响。
                      <span
                        className="message-image-evicted"
                        data-testid="message-image-evicted"
                      >
                        {t("messageItem.imageEvicted")}
                      </span>
                    )}
                    {img.path && (
                      <button
                        type="button"
                        className="message-image-send-agent"
                        data-testid="message-image-send-agent"
                        title={t("messageItem.sendImageToAgentTitle")}
                        onClick={() => void sendImageToAgent(img.path!)}
                      >
                        {t("messageItem.sendImageToAgent")}
                      </button>
                    )}
                  </div>
                ))}
              </div>
            )}
            {m.role === "user" &&
              (!m.images || m.images.length === 0) &&
              (m.imageCount ?? 0) > 0 && (
                <div
                  className="message-images-cleared"
                  data-testid="message-images-cleared"
                >
                  {t("messageItem.imagesCleared", { count: m.imageCount })}
                </div>
              )}
            {remoteOriginBadge}
            {kindBanner ?? (
              m.content && (
                <div className="message-text">
                  {/* 稳定前缀分块渲染:sealed 块 memo 封住,流式 delta 只让尾部
                      块重解析(见上方 MarkdownContent 注释)。
                      assistant 正文额外过一遍 <think> 剥除兜底(2026-09-06)。 */}
                  <MarkdownContent
                    content={m.content}
                    stripThink={m.role === "assistant"}
                  />
                </div>
              )
            )}
          </>
        )}
        {m.role === "user" && m.redactions && m.redactions.length > 0 && (
          <div
            className="redaction-badge"
            data-testid="user-redaction-badge"
          >
            {"🔒 "}
            {t("message.userRedactionBadge", {
              count: m.redactions.reduce((s, r) => s + r.count, 0),
            })}
            {t("message.tool.redactedCategories", {
              categories:
                m.redactions.length <= 3
                  ? m.redactions
                      .map((r) => `${r.category}×${r.count}`)
                      .join(", ")
                  : m.redactions
                      .slice(0, 3)
                      .map((r) => `${r.category}×${r.count}`)
                      .join(", ") +
                    t("message.tool.redactedOverflow", {
                      count: m.redactions.length - 3,
                    }),
            })}
          </div>
        )}
        {m.toolCalls && m.toolCalls.length > 0 && (
          <div className="message-tcs">
            {m.toolCalls.map((tc) => (
              <div key={tc.id}>
                <ToolCallBlock tc={tc} />
                {tc.name === "task_queue" && tc.args.action === "propose_plan" && tc.status === "done" && tc.output && (
                  <CoordinationPlanReference output={tc.output} />
                )}
              </div>
            ))}
          </div>
        )}
      </div>
    </div>
  );
}

/**
 * MessageItem 自定义 memo —— **必须忽略 m.reasoning**。
 *
 * 背景:DeepSeek reasoner / o-series thinking 阶段 reasoning-delta 30-100 t/s,
 * Rust 端按 50ms 批量上抛事件(crates/kaya-core/src/llm/events.rs 的批量
 * 窗口;前端没有额外的节流),store 写入 ~20Hz,每次 appendReasoning 都会
 * 让那条 message 的对象引用变化。如果用默认浅比较,正在思考的那条 message
 * 每个批次都会重渲染 → 它的 markdown 跟着重跑 unified pipeline → 主线程被
 * 打满 → UI 冻死。(注:真正流式输出的那条 message content 本身仍在涨,
 * memo 挡不住它 —— 那一路由 MarkdownContent 的稳定前缀分块把重解析范围
 * 收敛到尾部块,见上方注释。)
 *
 * 比较的字段 = "MessageItemInner 渲染输出真正读到的字段":role / content /
 * toolCalls / images / imageCount(引用相等);id 留作"props 拿到完全不同
 * 的 m"时的兜底安全网。
 *
 * **不参与比较的字段**(故意):
 *   - reasoning   —— 由内层 ReasoningBlock 通过 messageId narrow selector
 *                    自己订阅,不进 props,memo 看不见它,bail 不会被它阻断
 *   - createdAt   —— MessageItemInner 不渲染它,变化无可见效果
 *
 * **新增 Message 字段时**:如果该字段会被 MessageItemInner 渲染出来,必须
 * 同步加入下方比较;否则按 reasoning 的方式拆出子组件用 narrow selector
 * 自己订阅。两条路任选,**但不能既不比较也不订阅** —— 那样字段变更不
 * 触发任何重渲染,UI 显示陈旧值。
 *
 * 已拆窄订阅的实例(2026-08-18 Round2 M-1):`AgentsCard` 头部读 live
 * `agentTarget`(store 顶层字段,不在 Message 上)—— 头部自身订阅不受
 * 下方比较影响;卡片**列表项**由 `agentsNotice` 的引用比较兜底(防御性
 * 不变量 —— Round3 起绑定/解除只写 live agentTarget、不再 updateMessage
 * 回写,列表项引用 push 后恒不变,无活跃回写路径;若未来恢复 message
 * 级回写,缺比较将重演 memo 吞回写),与 Chat.tsx 侧口径一致。
 */
function messageItemAreEqual(
  prev: { m: Message },
  next: { m: Message },
): boolean {
  if (prev.m === next.m) return true;
  return (
    prev.m.id === next.m.id &&
    prev.m.role === next.m.role &&
    prev.m.content === next.m.content &&
    prev.m.toolCalls === next.m.toolCalls &&
    prev.m.redactions === next.m.redactions &&
    prev.m.kind === next.m.kind &&
    prev.m.action === next.m.action &&
    prev.m.retryText === next.m.retryText &&
    prev.m.retryImages === next.m.retryImages &&
    prev.m.retryHadImages === next.m.retryHadImages &&
    prev.m.displayContent === next.m.displayContent &&
    prev.m.taskDraft === next.m.taskDraft &&
    prev.m.grantRequest === next.m.grantRequest &&
    prev.m.configEditRequest === next.m.configEditRequest &&
    prev.m.configOptimizeProposal === next.m.configOptimizeProposal &&
    prev.m.scheduleRequest === next.m.scheduleRequest &&
    prev.m.agentsNotice === next.m.agentsNotice &&
    prev.m.sessionsNotice === next.m.sessionsNotice &&
    prev.m.interactionNotice === next.m.interactionNotice &&
    prev.m.images === next.m.images &&
    prev.m.imageCount === next.m.imageCount &&
    prev.m.remoteOrigin === next.m.remoteOrigin
  );
}

export const MessageItem = memo(MessageItemInner, messageItemAreEqual);
// memo() 不会自动透传 inner function 的 name 到 wrapper;给 wrapper 显式
// 设 displayName,React DevTools 才能正确显示为 "MessageItem" 而非
// "Memo(MessageItemInner)"。这条断言由 MessageItem.render-isolation.test
// 锁住。
MessageItem.displayName = "MessageItem";
