import { useState, useEffect } from "react";
import { useTranslation } from "react-i18next";
import { useStore } from "../lib/store";
import {
  debugListSessions,
  debugListTurns,
  debugReadTurn,
  debugPurgeAll,
  type DebugSessionMeta,
  type DebugTurnMeta,
} from "../lib/tauri";
import { llmPersistDrops } from "../lib/llmClient";

/**
 * Debug capture 面板 —— 仅 dev build 可见(Settings.tsx 用 import.meta.env.DEV 守卫)。
 * 完全独立于 Audit tab:不同目录、不同命令、不同 UI 组件。
 * 用途:调 prompt 时回看 LLM 实际看到的 system/tools/history;换 model 时
 * 对比 totalUsage 和 steps 长度。
 */
export function SettingsDebug() {
  const { t } = useTranslation("settings");
  const debugCapture = useStore((s) => s.debugCapture);
  const setDebugCapture = useStore((s) => s.setDebugCapture);

  const [sessions, setSessions] = useState<DebugSessionMeta[]>([]);
  const [selectedSid, setSelectedSid] = useState<string | null>(null);
  const [turns, setTurns] = useState<DebugTurnMeta[]>([]);
  const [selectedTurn, setSelectedTurn] = useState<number | null>(null);
  const [turnPayload, setTurnPayload] = useState<unknown | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // Round-117: 累计 dropped persist snapshot 数。慢盘下这个值会
  // 上升,等于"内存跟磁盘脱钩的次数"。5s 轮询足够 reactive 又不浪费 IPC。
  const [persistDrops, setPersistDrops] = useState<number>(0);

  // 加载 session 列表
  const refreshSessions = async () => {
    try {
      const raw = await debugListSessions();
      // 非数组按空处理(同下方 mount 加载的防御)。
      const list = Array.isArray(raw) ? raw : [];
      setSessions(list);
      if (list.length > 0 && !selectedSid) {
        setSelectedSid(list[0].session_id);
      }
    } catch (e) {
      setError(String(e));
    }
  };

  useEffect(() => {
    // review 修复:cancelled flag(与 SettingsAudit 同模式)—— 卸载 /
    // 切 tab 后 resolve 不 setState 到已卸载组件。手动刷新按钮仍走
    // refreshSessions(用户在场,无竞态问题)。
    let cancelled = false;
    debugListSessions()
      .then((raw) => {
        if (cancelled) return;
        // 非数组按空处理 —— mock / 异常路径拿到 undefined 时绝不让
        // 渲染层崩(与 SettingsAudit 的 sessions 加载防御同款)。
        const list = Array.isArray(raw) ? raw : [];
        setSessions(list);
        if (list.length > 0 && !selectedSid) {
          setSelectedSid(list[0].session_id);
        }
      })
      .catch((e) => {
        if (!cancelled) setError(String(e));
      });
    return () => {
      cancelled = true;
    };
    // 切到 debug tab 时刷新一次 —— 因为可能新 turn 已经在跑
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Round-117: 5s 轮询 persist drops 计数。Tauri 暂未 ready 或
  // permission 拒绝时 swallow,让 UI 不显示 placeholder 数字。
  useEffect(() => {
    let cancelled = false;
    const refresh = async () => {
      try {
        const n = await llmPersistDrops();
        if (!cancelled) setPersistDrops(n);
      } catch {
        /* Tauri not ready / permission denied — ignore */
      }
    };
    refresh();
    const interval = setInterval(refresh, 5000);
    return () => {
      cancelled = true;
      clearInterval(interval);
    };
  }, []);

  // 切 session 时加载 turns
  useEffect(() => {
    if (!selectedSid) {
      setTurns([]);
      return;
    }
    debugListTurns(selectedSid)
      .then(setTurns)
      .catch((e) => setError(String(e)));
    setSelectedTurn(null);
    setTurnPayload(null);
  }, [selectedSid]);

  // 切 turn 时读 payload —— 用 cancelled flag 防止 race:
  // 用户快速连点不同 turn 时,旧 promise 后到的会覆盖新 turn 的数据。
  useEffect(() => {
    if (!selectedSid || selectedTurn === null) {
      setTurnPayload(null);
      return;
    }
    let cancelled = false;
    setLoading(true);
    debugReadTurn(selectedSid, selectedTurn)
      .then((data) => {
        if (!cancelled) setTurnPayload(data);
      })
      .catch((e) => {
        if (!cancelled) setError(String(e));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [selectedSid, selectedTurn]);

  const handlePurge = async () => {
    if (!confirm(t("debug.purgeConfirm"))) return;
    try {
      const r = await debugPurgeAll();
      setSessions([]);
      setTurns([]);
      setSelectedSid(null);
      setSelectedTurn(null);
      setTurnPayload(null);
      setError(null);
      alert(t("debug.purgeDone", { sessions: r.sessions_removed, turns: r.turns_removed }));
    } catch (e) {
      setError(String(e));
    }
  };

  return (
    <div className="debug-panel">
      <h3>{t("debug.title")}</h3>

      {/* 顶部 toggle —— commit onChange,直接调 setDebugCapture */}
      <div className="debug-toggle-row">
        <label className="debug-toggle">
          <input
            type="checkbox"
            checked={debugCapture}
            onChange={(e) => setDebugCapture(e.target.checked)}
            data-testid="debug-capture-toggle"
          />
          <span>{t("debug.toggle")}</span>
        </label>
        <p className="debug-hint">{t("debug.hint")}</p>
      </div>

      {/* Round-117: 顶栏显示累计 persist drop 数。5s 轮询,
          dev-only 面板(被 Settings.tsx::import.meta.env.DEV 守卫)。
          0 = 一切顺利;持续上涨 = 慢盘,可能需要查 iCloud sync / 加密 APFS。 */}
      <div className="debug-status-row" data-testid="persist-drops-indicator">
        <span className="debug-status-label">
          {t("debug.persistDrops", { count: persistDrops })}
        </span>
      </div>

      <div className="debug-toolbar">
        <button onClick={refreshSessions} disabled={loading}>
          {t("debug.refresh")}
        </button>
        <button onClick={handlePurge} className="debug-purge-btn">
          {t("debug.purge")}
        </button>
      </div>

      {error && <div className="debug-error">{error}</div>}

      <div className="debug-layout">
        {/* 左:sessions 列表 */}
        <div className="debug-sessions">
          <h4>{t("debug.sessions", { count: sessions.length })}</h4>
          {sessions.length === 0 && <p className="debug-empty">{t("debug.sessionsEmpty")}</p>}
          {sessions.map((s) => (
            <div
              key={s.session_id}
              className={`debug-session-card ${selectedSid === s.session_id ? "selected" : ""}`}
              onClick={() => setSelectedSid(s.session_id)}
            >
              <div className="debug-session-id">{s.session_id}</div>
              <div className="debug-session-meta">
                {s.turn_count} turns · {formatBytes(s.total_bytes)}
              </div>
              <div className="debug-session-time">
                {formatTime(s.last_captured_at)}
              </div>
            </div>
          ))}
        </div>

        {/* 中:turns 列表 */}
        <div className="debug-turns">
          <h4>{t("debug.turns")}</h4>
          {!selectedSid && <p className="debug-empty">{t("debug.selectSession")}</p>}
          {selectedSid && turns.length === 0 && (
            <p className="debug-empty">{t("debug.turnsEmpty")}</p>
          )}
          {turns.map((turn) => (
            <div
              key={turn.turn_index}
              className={`debug-turn-card ${selectedTurn === turn.turn_index ? "selected" : ""}`}
              onClick={() => setSelectedTurn(turn.turn_index)}
              data-testid={`debug-turn-${turn.turn_index}`}
            >
              <div className="debug-turn-header">
                <strong>{t("debug.turnHeader", { index: turn.turn_index })}</strong>
                <span className="debug-turn-flags">
                  {turn.has_request && <span title={t("debug.turnRequestFlag")}>📥</span>}
                  {turn.has_response && <span title={t("debug.turnResponseFlag")}>📤</span>}
                </span>
              </div>
              <div className="debug-turn-meta">
                {formatBytes(turn.size_bytes)} · {formatTime(turn.captured_at)}
              </div>
            </div>
          ))}
        </div>

        {/* 右:turn 详情 */}
        <div className="debug-detail">
          <h4>{t("debug.detail")}</h4>
          {loading && <p>{t("debug.loading")}</p>}
          {!loading && !turnPayload && (
            <p className="debug-empty">{t("debug.selectTurn")}</p>
          )}
          {turnPayload ? (
            <div className="debug-payload">
              <DebugPayloadView payload={turnPayload as DebugTurnPayloadShape} />
            </div>
          ) : null}
        </div>
      </div>
    </div>
  );
}

// ---- 详情渲染 ----

interface DebugTurnPayloadShape {
  schemaVersion?: number;
  turnIndex?: number;
  capturedAt?: number;
  request?: unknown;
  response?: unknown;
}

function DebugPayloadView({ payload }: { payload: DebugTurnPayloadShape }) {
  const { t } = useTranslation("settings");
  return (
    <>
      <div className="debug-meta">
        {t("debug.turnHeader", { index: payload.turnIndex })} · capturedAt {formatTime(payload.capturedAt ?? 0)}
      </div>
      <details open>
        <summary>{t("debug.requestTitle")}</summary>
        <pre className="debug-json">
          {payload.request ? JSON.stringify(payload.request, null, 2) : t("debug.notCaptured")}
        </pre>
      </details>
      <details open>
        <summary>{t("debug.responseTitle")}</summary>
        <pre className="debug-json">
          {payload.response ? JSON.stringify(payload.response, null, 2) : t("debug.notCaptured")}
        </pre>
      </details>
    </>
  );
}

// ---- helpers ----

function formatBytes(b: number): string {
  if (b < 1024) return `${b} B`;
  if (b < 1024 * 1024) return `${(b / 1024).toFixed(1)} KB`;
  return `${(b / 1024 / 1024).toFixed(2)} MB`;
}

function formatTime(ts: number): string {
  if (!ts) return "—";
  const d = new Date(ts);
  return `${d.getMonth() + 1}-${d.getDate()} ${d.getHours()}:${String(d.getMinutes()).padStart(2, "0")}:${String(d.getSeconds()).padStart(2, "0")}`;
}