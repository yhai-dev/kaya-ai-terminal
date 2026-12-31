import { useState, useEffect, useRef } from "react";
import type { CSSProperties, ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { useStore } from "../lib/store";
import { auditListSessions, auditReadSession } from "../lib/tauri";
import { runEvaluation } from "../lib/auditEval";
import { buildJudgeModel, judgeProviderOptions, isBuiltinProvider } from "../lib/llm";
import { hasUsableApiKeyCredential } from "../lib/modelStatus";
import { resolveHome } from "../lib/cwdUtil";
import { formatMonthDayTime, firstLine } from "../lib/text";
import type {
  SessionMeta,
  EvaluationReport,
  AuditEvent,
  ToolCallDecidedEvent,
  ToolCallCompletedEvent,
} from "../lib/auditTypes";

export function SettingsAudit() {
  const { t } = useTranslation("settings");
  const currentSid = useStore((s) => s.chatSessionId);
  // 内置 yunhou 模式无个人 API Key,buildJudgeModel 返回 null → evaluate
  // 只跑确定性重放 + 异常检测,LLM judge 跳过。此处订阅 provider,
  // 在审计面板顶部给客户一个前置提示(评估前可见),与报告区
  // judgeSkippedBuiltin 的后置提示互补。
  // Phase 3 Task 4(裁决 8):judge 需要真实 apiKey(直连 OpenAI 兼容端点)
  // —— 除内置模式外,「空 key 的非本地端点」(含 OAuth 激活:token 只在
  // Rust 侧)同样不可用,提示按原因分两种文案。
  const llm = useStore((s) => s.llm);
  const judgeUnavailable: "builtin" | "no_key" | null = isBuiltinProvider(
    llm.provider,
  )
    ? "builtin"
    : !hasUsableApiKeyCredential(llm)
      ? "no_key"
      : null;
  const [sessions, setSessions] = useState<SessionMeta[]>([]);
  const [selectedSid, setSelectedSid] = useState<string>(currentSid);
  const [report, setReport] = useState<EvaluationReport | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [judgeSkipped, setJudgeSkipped] = useState<"builtin" | "no_key" | null>(
    null,
  );
  // E45a:会话卡片展开/收起 —— 展开时经 auditReadSession 拉该会话全部事件,
  // 按 kind 渲染只读时间线(决策 / 命令 / stdout-stderr / 退出码 / 错误)。
  // 审计视图只允许读,这里不提供任何修改 / 删除入口(AUD-004 不变量)。
  const [expandedSid, setExpandedSid] = useState<string | null>(null);
  const [sessionEvents, setSessionEvents] = useState<AuditEvent[] | null>(null);
  const [eventsLoading, setEventsLoading] = useState(false);
  const [eventsError, setEventsError] = useState<string | null>(null);
  // 展开请求序号:快速连点两张卡片时,慢的那次 resolve 不得覆盖新卡片的
  // 事件(陈旧数据覆盖,与会话列表的 cancelled flag 同思路)。
  const expandReqRef = useRef(0);
  // v2.3.3 review R1:卸载守卫 —— 切走 Settings tab(组件按 key 重建/
  // 卸载)后在途的 audit_read_session resolve 不得 setState 到已卸载
  // 组件(与上方会话列表加载的 cancelled flag 同模式;React 18 下
  // 对已卸载组件 setState 是无害 no-op,这里消除的是两种模式并存
  // 的误导)。
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  // W03/AUD-002(2026-09-18):报告 / 错误渲染在会话列表**下方**,会话多
  // 时评估结束后视口内看不到任何变化(按钮从「评估中…」恢复,结果在
  // 折叠的滚动区底部)—— 评估落定后把结果容器滚进视口。
  // v2.3.3 review R1:ref 必须挂在结果**容器本体**且 block:"start"。
  // 旧实现是报告前的零高度锚点 + block:"nearest" —— nearest 对零高度
  // 元素只做最小滚动(底边贴视口底缘),报告紧随其后仍 0 像素可见,
  // 正是要修的场景没修到(jsdom 无布局,旧测试断言不到这个几何错误)。
  const reportAnchorRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (report || error) {
      // jsdom 未实现 scrollIntoView —— 可选调用,生产浏览器恒存在。
      reportAnchorRef.current?.scrollIntoView?.({
        behavior: "smooth",
        block: "start",
      });
    }
  }, [report, error]);

  // Load sessions when currentSid changes (e.g. user starts a new chat session)
  useEffect(() => {
    // review 修复:cancelled flag —— 组件卸载 / 切 Settings tab(key 重建)
    // 后 resolve 不再 setState 到已卸载组件(与 SettingsDebug / AboutDialog
    // 的模式一致;防快速开关时的陈旧数据覆盖)。
    let cancelled = false;
    auditListSessions(currentSid)
      .then((s) => {
        // 非数组按空处理(与下方 toggleExpand 的 audit_read_session 防御
        // 同款)—— mock / 异常路径拿到 undefined 时绝不让渲染层崩。
        if (!cancelled) setSessions(Array.isArray(s) ? s : []);
      })
      .catch((e) => {
        if (!cancelled) setError(String(e));
      });
    return () => {
      cancelled = true;
    };
  }, [currentSid]);

  // Resync selectedSid only when the previously-selected session no longer
  // exists in the loaded list (e.g. it was an old session the user is no
  // longer looking at, or sessions list reloaded and dropped it). 永远不
  // 在 currentSid 一变就清 report / 跳 selected —— 用户主动点开的 session
  // 报告不该被「新会话」按钮清掉。
  useEffect(() => {
    if (sessions.length === 0) return;
    if (!sessions.some((s) => s.session_id === selectedSid)) {
      setSelectedSid(currentSid);
      setReport(null);
    }
    // 展开中的会话被列表刷新摘掉时同步收起,避免对着不存在的事件集渲染。
    if (expandedSid && !sessions.some((s) => s.session_id === expandedSid)) {
      expandReqRef.current++;
      setExpandedSid(null);
      setSessionEvents(null);
      setEventsError(null);
      setEventsLoading(false);
    }
  }, [sessions, currentSid, selectedSid, expandedSid]);

  // 卡片点击:选中 + 清报告(旧行为保留)之外,展开/收起事件时间线。
  // 展开走一次 audit_read_session IPC;再次点击同一张卡收起。
  const toggleExpand = (sid: string) => {
    if (expandedSid === sid) {
      expandReqRef.current++;
      setExpandedSid(null);
      setSessionEvents(null);
      setEventsError(null);
      setEventsLoading(false);
      return;
    }
    const req = ++expandReqRef.current;
    setExpandedSid(sid);
    setSessionEvents(null);
    setEventsError(null);
    setEventsLoading(true);
    auditReadSession(sid)
      .then((raw) => {
        if (expandReqRef.current !== req || !mountedRef.current) return;
        // audit_read_session 返回 unknown[](跨版本 JSONL);非数组按空处理,
        // 绝不让渲染层拿到 undefined 崩溃。
        setSessionEvents(Array.isArray(raw) ? (raw as AuditEvent[]) : []);
        setEventsLoading(false);
      })
      .catch((e) => {
        if (expandReqRef.current !== req || !mountedRef.current) return;
        setEventsError(e instanceof Error ? e.message : String(e));
        setEventsLoading(false);
      });
  };

  const handleEvaluate = async (sid: string) => {
    setLoading(true);
    setError(null);
    setReport(null);
    try {
      // 审计 LLM judge 始终走 thinking mode —— auditor 是合规检查关键,
      // 必须真反思而不是一次性判断。用 buildJudgeModel + judgeProviderOptions
      // 强制走 reasoningModel(忽略用户 llm.thinking 开关),judgeProviderOptions
      // 把 reasoning_effort 透传给 OpenAI 端点;DeepSeek 走 model-id 切换
      // (buildJudgeModel 已选好)。
      const llm = useStore.getState().llm;
      const model = buildJudgeModel();
      // 2026-08-05(spec: unify-builtin-custom-execution):内置 yunhou
      // 模式无个人 key,LLM judge 不可用;但确定性重放不需要 LLM ——
      // judge 跳过、报告照常出,渲染层给跳过提示,不再整体中止。
      // Phase 3 Task 4:空 key 的非本地端点(含 OAuth 激活)同样跳过,
      // 原因区分内置 / 无 key 两种文案。
      const skipped: "builtin" | "no_key" | null = model
        ? null
        : isBuiltinProvider(llm.provider)
          ? "builtin"
          : "no_key";
      setJudgeSkipped(skipped);
      const providerOptions = model ? judgeProviderOptions(llm) : undefined;
      // Replayer needs the same policy ctx the live Rust gate used:
      // home (for ~ / $HOME expansion), the user's `store.shell.cwd`
      // (approximate; the Rust subprocess cwd may differ — known
      // mismatch), and the trusted root (derived from home, matching
      // what lib.rs::setup builds).
      const home = await resolveHome();
      const storeCwd = useStore.getState().shell.cwd;
      const policyCtx = {
        home,
        cwd: storeCwd || home,
        trustedRoot: `${home}/.kaya`,
      };
      const r = await runEvaluation(
        sid,
        model
          ? { judge: true, model, providerOptions }
          : { judge: false },
        policyCtx,
      );
      setReport(r);
    } catch (e) {
      setError(String(e));
    } finally {
      setLoading(false);
    }
  };

  const handleCopy = () => {
    if (!report) return;
    const text = JSON.stringify(report, null, 2);
    navigator.clipboard.writeText(text).catch(() => {});
  };

  return (
    <div className="audit-panel">
      <h3>{t("audit.title")}</h3>
      {/* 内置 Yunhou 模式无自备 API Key —— evaluate 仅跑确定性重放 + 异常
          检测,LLM judge 不可用。评估前给客户提示,避免点完评估才发现
          judge 被跳过。后置提示见报告区 judgeSkippedBuiltin。
          Phase 3 Task 4:OAuth 激活 / 空 key 的 BYOK 同样不可用(judge 直连
          上游需要真实 apiKey),文案区分原因。 */}
      {judgeUnavailable && (
        <div
          className="hint"
          data-testid={
            judgeUnavailable === "builtin"
              ? "audit-builtin-notice"
              : "audit-no-key-notice"
          }
        >
          {t(
            judgeUnavailable === "builtin"
              ? "audit.builtinNotice"
              : "audit.noKeyNotice",
          )}
        </div>
      )}
      {/* Session list */}
      <div className="audit-sessions">
        {sessions.length === 0 && (
          <p className="audit-empty">{t("audit.empty")}</p>
        )}
        {sessions.map((s) => (
          <div
            key={s.session_id}
            className={`audit-session-card ${s.is_open ? "current" : ""} ${selectedSid === s.session_id ? "selected" : ""}`}
            onClick={() => {
              setSelectedSid(s.session_id);
              setReport(null);
              toggleExpand(s.session_id);
            }}
          >
            <div className="audit-session-header">
              <span className="audit-session-id">{s.session_id}</span>
              {s.is_open && (
                <span className="audit-badge-current">{t("audit.current")}</span>
              )}
            </div>
            <div className="audit-session-meta">
              {formatMonthDayTime(s.started_at)} → {formatMonthDayTime(s.last_event_at)}
            </div>
            <div className="audit-session-stats">
              {t("audit.sessionStats", {
                inputs: s.user_inputs,
                calls: s.tool_call_decided,
                blocked: s.tool_call_blocked,
                redacted: s.redacted_items,
              })}
            </div>
            <div style={{ display: "flex", gap: 8 }}>
              <button
                className="ghost-btn audit-evaluate-btn"
                onClick={(e) => {
                  e.stopPropagation();
                  handleEvaluate(s.session_id);
                }}
                disabled={loading}
              >
                {loading && selectedSid === s.session_id ? t("audit.evaluating") : t("audit.evaluate")}
              </button>
              <button
                className="ghost-btn audit-expand-btn"
                data-testid={`audit-expand-${s.session_id}`}
                onClick={(e) => {
                  e.stopPropagation();
                  setSelectedSid(s.session_id);
                  setReport(null);
                  toggleExpand(s.session_id);
                }}
              >
                {expandedSid === s.session_id
                  ? t("audit.collapseEvents")
                  : t("audit.expandEvents")}
              </button>
            </div>
            {/* E45a 事件时间线:只读。点击事件区不冒泡到卡片(防止点
                <details> 折叠输出时把整张卡收起)。 */}
            {expandedSid === s.session_id && (
              <div
                className="audit-session-events"
                data-testid={`audit-events-${s.session_id}`}
                onClick={(e) => e.stopPropagation()}
                style={{
                  marginTop: 8,
                  borderTop: "1px solid var(--border)",
                  paddingTop: 8,
                  cursor: "default",
                }}
              >
                {eventsLoading && (
                  <div className="audit-empty">{t("audit.eventsLoading")}</div>
                )}
                {eventsError && (
                  <div className="audit-error">
                    {t("audit.eventsLoadFailed", { message: eventsError })}
                  </div>
                )}
                {!eventsLoading && !eventsError && sessionEvents && (
                  <AuditEventTimeline events={sessionEvents} />
                )}
              </div>
            )}
          </div>
        ))}
      </div>

      {/* W03:报告/错误出现在会话列表下方 —— 评估落定后把结果容器
          (本 div)滚到视口顶;error / report 二态都在容器内。 */}
      <div ref={reportAnchorRef}>
        {/* Error */}
        {error && <div className="audit-error">{error}</div>}

        {/* Report display */}
        {report && (
        <div className="audit-report">
          <div className="audit-report-header">
            <h4>{t("audit.report")}</h4>
            <button className="ghost-btn audit-copy-btn" onClick={handleCopy}>
              {t("audit.copy")}
            </button>
          </div>

          {judgeSkipped && (
            <div className="hint hint--sub" data-testid="audit-judge-skipped">
              {t(
                judgeSkipped === "builtin"
                  ? "audit.judgeSkippedBuiltin"
                  : "audit.judgeSkippedNoKey",
              )}
            </div>
          )}

          {/* Summary */}
          <div className="audit-report-section">
            <h5>{t("audit.summary")}</h5>
            <ul>
              <li>{t("audit.summaryTotalEvents", { count: report.summary.totalEvents })}</li>
              <li>{t("audit.summaryUserInputs", { count: report.summary.userInputs })}</li>
              <li>{t("audit.summaryAssistantTurns", { count: report.summary.assistantTurns })}</li>
              <li>
                {t("audit.summaryToolCalls", {
                  count: report.summary.toolCalls,
                  allowed: report.summary.allowedToolCalls,
                  blocked: report.summary.blockedToolCalls,
                })}
              </li>
            </ul>
            {Object.keys(report.summary.redactionsByCategory).length > 0 && (
              <div>
                <strong>{t("audit.redactions")}</strong>
                <ul>
                  {Object.entries(report.summary.redactionsByCategory).map(
                    ([cat, count]) => (
                      <li key={cat}>
                        {t("audit.redactionItem", { category: cat, count })}
                      </li>
                    ),
                  )}
                </ul>
              </div>
            )}
          </div>

          {/* Drift */}
          <div className="audit-report-section">
            <h5>{t("audit.drift", { count: report.drift.length })}</h5>
            {report.drift.length === 0 && (
              <span className="audit-ok">{t("audit.driftNone")}</span>
            )}
            {report.drift.map((d, i) => (
              <div key={i} className="audit-drift-item">
                <strong>{d.toolCallId}</strong> {d.toolName}
                <br />
                {t("audit.driftDetail", {
                  recorded: d.recorded.decision,
                  replayed: d.replayed.decision,
                  kind: d.driftKind,
                })}
              </div>
            ))}
          </div>

          {/* Anomalies */}
          <div className="audit-report-section">
            <h5>{t("audit.anomalies", { count: report.anomalies.length })}</h5>
            {report.anomalies.length === 0 && (
              <span className="audit-ok">{t("audit.anomaliesNone")}</span>
            )}
            {report.anomalies.map((a, i) => (
              <div key={i} className="audit-anomaly-item">
                <strong>{a.toolCallId}</strong> {a.rule}: {a.detail}
              </div>
            ))}
          </div>

          {/* Judge */}
          {report.judge && (
            <div className="audit-report-section">
              <h5>{t("audit.judge")}</h5>
              <span className={report.judge.ok ? "audit-ok" : "audit-warn"}>
                {report.judge.ok ? "✓" : "✗"} {t("audit.judgeConfidence", { confidence: report.judge.confidence })}
              </span>
              <ul>
                {report.judge.findings.map((f, i) => (
                  <li key={i}>{f}</li>
                ))}
              </ul>
              {report.judge.recommendation && (
                <p>{t("audit.judgeRecommendation", { text: report.judge.recommendation })}</p>
              )}
              {report.judge.cot && (
                <details data-testid="audit-judge-cot">
                  <summary>{t("audit.judgeCot", { count: report.judge.cot.length })}</summary>
                  <pre className="audit-judge-cot">{report.judge.cot}</pre>
                </details>
              )}
            </div>
          )}
        </div>
        )}
      </div>
    </div>
  );
}

// ---- E45a:会话事件时间线(只读) ----

/** 单事件文本内联展示的阈值:超过即收进 <details> 折叠,防长输出撑爆审计页。 */
const INLINE_TEXT_MAX = 600;
/** 折叠后展示的硬上限(字符)—— 防御异常大的历史事件,超出部分标「已截断」。 */
const HARD_TEXT_CAP = 8000;

/** 事件时间戳:在 formatMonthDayTime(M-D H:mm)上补秒,事件级排查需要秒精度。 */
function formatEventTs(ts: number): string {
  if (!ts) return "—";
  const d = new Date(ts);
  return `${formatMonthDayTime(ts)}:${String(d.getSeconds()).padStart(2, "0")}`;
}

/**
 * 长文本渲染:短文本直接内联 <pre>;超过 INLINE_TEXT_MAX 收进 <details>,
 * 且无论是否折叠都按 HARD_TEXT_CAP 截断(截断时尾部标注)。
 */
function AuditLongText({ text, summary }: { text: string; summary?: string }) {
  const { t } = useTranslation("settings");
  const hardTruncated = text.length > HARD_TEXT_CAP;
  // v2.3.3 review R1:截断点避开 surrogate pair —— 裸 slice 切在
  // emoji / CJK 扩展 B 中间会渲染 �(同 src/lib/text.ts firstLine
  // 的切法与教训记录)。
  let body = text;
  if (hardTruncated) {
    let end = HARD_TEXT_CAP;
    const c = text.charCodeAt(end - 1);
    if (c >= 0xd800 && c <= 0xdbff) {
      end += 1;
    }
    body = text.slice(0, end);
  }
  const pre = (
    <pre
      style={{
        margin: "4px 0 0",
        whiteSpace: "pre-wrap",
        wordBreak: "break-all",
        fontSize: 12,
        color: "var(--text-dim)",
      }}
    >
      {body}
      {hardTruncated && ` ${t("audit.evTruncatedSuffix")}`}
    </pre>
  );
  if (text.length <= INLINE_TEXT_MAX) return pre;
  return (
    <details>
      <summary style={{ cursor: "pointer", fontSize: 12, color: "var(--text-dim)" }}>
        {summary ?? t("audit.evFullText", { count: text.length })}
      </summary>
      {pre}
    </details>
  );
}

/** tool-call-decided 的 args 里取展示用命令:run_shell 是 args.command,
 *  其余工具取 JSON 首行截断。 */
function decidedCommand(args: Record<string, unknown>): string {
  const cmd = args.command;
  if (typeof cmd === "string") return cmd;
  try {
    return firstLine(JSON.stringify(args), 200).text;
  } catch {
    return "";
  }
}

function AuditEventTimeline({ events }: { events: AuditEvent[] }) {
  const { t } = useTranslation("settings");
  // toolCallId → decided 事件:completed 事件本身不带 args,命令从同
  // toolCallId 的 decided 事件取回,决策与结果两行也因此关联起来。
  const decidedByCallId = new Map<string, ToolCallDecidedEvent>();
  for (const e of events) {
    if (e.kind === "tool-call-decided") decidedByCallId.set(e.toolCallId, e);
  }

  // 回合关联:按时间顺序推进,user-input / assistant-turn 各算一个回合边界,
  // 工具事件打上当前回合号,回答「这个命令属于哪一轮」。
  let turnNo = 0;
  const rows: { key: string; node: ReactNode }[] = [];

  const rowStyle = (isError: boolean): CSSProperties =>
    isError
      ? {}
      : {
          borderLeft: "2px solid var(--border)",
          padding: "4px 8px",
          margin: "4px 0",
          fontSize: 12,
          color: "var(--text-dim)",
        };
  const headStyle: CSSProperties = { fontSize: 12, color: "var(--text-faint)" };
  const monoStyle: CSSProperties = { fontFamily: "monospace", fontSize: 12 };

  events.forEach((e, i) => {
    const key = `${e.kind}-${i}`;
    const tsLabel = formatEventTs(e.ts);
    switch (e.kind) {
      case "reasoning-chunk":
        // 思考 chunk 逐 delta 落盘、量极大,时间线不渲染(评估报告仍会用)。
        return;
      case "session-start": {
        rows.push({
          key,
          node: (
            <div key={key} style={rowStyle(false)}>
              <span style={headStyle}>
                {tsLabel} · {t("audit.evSessionStart")}
              </span>
            </div>
          ),
        });
        return;
      }
      case "user-input": {
        turnNo++;
        const redactions = (e.redactions ?? [])
          .map((r) => `${r.category} × ${r.count}`)
          .join(", ");
        rows.push({
          key,
          node: (
            <div key={key} style={rowStyle(false)}>
              <span style={headStyle}>
                {tsLabel} · {t("audit.evUserInput")} · {t("audit.evTurn", { n: turnNo })}
                {redactions && ` · ${t("audit.evRedactions", { detail: redactions })}`}
              </span>
              <AuditLongText text={e.text} />
            </div>
          ),
        });
        return;
      }
      case "assistant-turn": {
        turnNo++;
        rows.push({
          key,
          node: (
            <div key={key} style={rowStyle(false)}>
              <span style={headStyle}>
                {tsLabel} · {t("audit.evAssistant")} · {t("audit.evTurn", { n: turnNo })}
              </span>
              <AuditLongText text={e.text} />
            </div>
          ),
        });
        return;
      }
      case "tool-call-decided": {
        const denied = e.decision === "deny";
        rows.push({
          key,
          // 拦截是与安全相关的关键事件,用 anomaly 的红色底色让它一眼可辨。
          node: (
            <div key={key} className={denied ? "audit-anomaly-item" : undefined} style={rowStyle(denied)}>
              <span style={headStyle}>
                {tsLabel} · {t("audit.evToolCall")}{" "}
                <span style={monoStyle}>{e.name}</span>{" "}
                <span style={monoStyle}>({e.toolCallId})</span>
                {turnNo > 0 && ` · ${t("audit.evTurn", { n: turnNo })}`} ·{" "}
                {t("audit.evDecision", {
                  decision: denied ? t("audit.decisionDeny") : t("audit.decisionAllow"),
                })}
              </span>
              {e.stage && (
                <div style={headStyle}>{t("audit.evStage", { stage: e.stage })}</div>
              )}
              {e.reason && (
                <div style={headStyle}>{t("audit.evReason", { reason: e.reason })}</div>
              )}
              <div style={monoStyle}>
                <AuditLongText text={decidedCommand(e.args)} />
              </div>
            </div>
          ),
        });
        return;
      }
      case "tool-call-completed": {
        const completed: ToolCallCompletedEvent = e;
        const decided = decidedByCallId.get(completed.toolCallId);
        const exitCode =
          typeof completed.metadata?.exitCode === "number"
            ? (completed.metadata.exitCode as number)
            : undefined;
        const isError =
          completed.status === "error" ||
          !!completed.error ||
          (exitCode !== undefined && exitCode !== 0);
        const name = completed.name ?? decided?.name ?? "?";
        rows.push({
          key,
          node: (
            <div key={key} className={isError ? "audit-anomaly-item" : undefined} style={rowStyle(isError)}>
              <span style={headStyle}>
                {tsLabel} · {t("audit.evToolResult")}{" "}
                <span style={monoStyle}>{name}</span>{" "}
                <span style={monoStyle}>({completed.toolCallId})</span>
                {turnNo > 0 && ` · ${t("audit.evTurn", { n: turnNo })}`} ·{" "}
                {t("audit.evStatus", { status: completed.status })}
                {exitCode !== undefined && ` · ${t("audit.evExitCode", { code: exitCode })}`}
                {completed.outputTruncated && ` · ${t("audit.evOutputTruncated")}`}
              </span>
              {decided && (
                <div style={monoStyle}>
                  <AuditLongText text={decidedCommand(decided.args)} />
                </div>
              )}
              {completed.error && (
                <div className="audit-warn">
                  {t("audit.evError", { message: completed.error })}
                </div>
              )}
              {completed.output && (
                <AuditLongText
                  text={completed.output}
                  summary={t("audit.evOutputChars", { count: completed.outputLength })}
                />
              )}
            </div>
          ),
        });
        return;
      }
      case "error": {
        rows.push({
          key,
          node: (
            <div key={key} className="audit-anomaly-item">
              <span style={headStyle}>
                {tsLabel} · {t("audit.evSessionError")}
                {turnNo > 0 && ` · ${t("audit.evTurn", { n: turnNo })}`}
              </span>
              <div className="audit-warn">{t("audit.evError", { message: e.error })}</div>
              {e.context && <div style={headStyle}>{e.context}</div>}
            </div>
          ),
        });
        return;
      }
      case "gateway-scrub": {
        // 网关脱敏命中(T12):零内容事件,一行元数据(类别计数 / 路径 / 字节)。
        const cats = e.categories.map((c) => `${c.category} × ${c.count}`).join(", ");
        rows.push({
          key,
          node: (
            <div key={key} style={rowStyle(false)}>
              <span style={headStyle}>
                {tsLabel} · {t("audit.evGatewayScrub")} ·{" "}
                <span style={monoStyle}>{e.agent}</span> <span style={monoStyle}>{e.path}</span> ·{" "}
                {e.action}
                {e.route_entry && ` · ${t("audit.evGatewayRoute")} ${e.route_entry}`}
                {cats && ` · ${cats}`} · {e.bytes}B
              </span>
            </div>
          ),
        });
        return;
      }
    }
  });

  if (rows.length === 0) {
    return <div className="audit-empty">{t("audit.eventsEmpty")}</div>;
  }
  return <div>{rows.map((r) => r.node)}</div>;
}
