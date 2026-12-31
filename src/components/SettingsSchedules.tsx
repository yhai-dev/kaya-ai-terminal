// Settings → 定时任务面板(2026-09-02,spec:
// docs/superpowers/specs/2026-09-02-pane-focus-tab-rename-schedules-design.md)。
// 列表(prompt 摘要 / 类型描述 / 启停 / 删除)+ 新建表单(prompt 文本域 +
// 类型切换 + interval 分钟数或 daily 时间)。首版不做编辑 —— 删了重建。
// 任务直接读写 store(即时生效,与 SettingsChannel 同模式,无保存按钮)。

import { useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { useStore, type ScheduledTask } from "../lib/store";
import { parseDailyTime } from "../lib/schedules";
import { showToast } from "../lib/toast";
import { truncateToUtf8Bytes } from "../lib/userInputGuard";
import { useScopedDraft } from "./AppNavigation";

function describeKind(task: ScheduledTask, t: (k: string, o?: Record<string, unknown>) => string): string {
  // R4-J2(2026-09-02):字段缺失/非法的脏任务(同版本 rehydrate 走
  // merge 不过 migrate,或 migrate 前的旧 payload)不再渲染「每  分钟」
  // /「每天  」残句,显示「已失效」占位 —— 这类任务 isDue 侧 fail-closed
  // 永不 fire,占位文案让用户一眼看出是死配置。
  if (task.kind === "interval") {
    const n = task.intervalMinutes;
    if (typeof n !== "number" || !Number.isFinite(n) || n < 1) {
      return t("schedules.invalid");
    }
    return t("schedules.everyMinutes", { n });
  }
  if (typeof task.dailyTime !== "string" || !parseDailyTime(task.dailyTime)) {
    return t("schedules.invalid");
  }
  return t("schedules.dailyAt", { time: task.dailyTime });
}

export function SettingsSchedules() {
  const { t } = useTranslation("settings");
  const schedules = useStore((s) => s.schedules);
  const addSchedule = useStore((s) => s.addSchedule);
  const removeSchedule = useStore((s) => s.removeSchedule);
  const setScheduleEnabled = useStore((s) => s.setScheduleEnabled);

  const [prompt, setPrompt] = useState("");
  const [kind, setKind] = useState<"interval" | "daily">("interval");
  const [intervalMinutes, setIntervalMinutes] = useState("10");
  const [dailyTime, setDailyTime] = useState("09:00");
  // v41(2026-09-02 次数上限):留空 = 不限;脏值(非有限 number / <1)
  // 提交时 toast 拒绝(与 intervalInvalid 同模式)。
  const [maxRuns, setMaxRuns] = useState("");
  const baseline = useRef({ prompt: "", kind: "interval" as "interval" | "daily", intervalMinutes: "10", dailyTime: "09:00", maxRuns: "" });
  useScopedDraft({
    id: "schedules:new", label: t("schedules.addTitle"),
    isDirty: () => JSON.stringify({ prompt, kind, intervalMinutes, dailyTime, maxRuns }) !== JSON.stringify(baseline.current),
    isSaving: () => false,
    discard: () => {
      const saved = baseline.current;
      setPrompt(saved.prompt); setKind(saved.kind); setIntervalMinutes(saved.intervalMinutes);
      setDailyTime(saved.dailyTime); setMaxRuns(saved.maxRuns);
    },
  });

  const onAdd = () => {
    const p = prompt.trim();
    if (!p) {
      showToast("warning", t("schedules.promptRequired"));
      return;
    }
    // 次数上限:可选;填了就必须是 ≥1 的整数,脏值拒整条(防「以为设了
    // 上限其实没存上」的静默落差 —— store addSchedule 对脏 maxRuns 只丢
    // 字段不拒,UI 层必须把丑话说在前面)。
    let cleanMaxRuns: number | undefined;
    if (maxRuns.trim() !== "") {
      const n = Number(maxRuns);
      if (!Number.isFinite(n) || n < 1) {
        showToast("warning", t("schedules.maxRunsInvalid"));
        return;
      }
      cleanMaxRuns = Math.floor(n);
    }
    // R6-L3(2026-09-02):超长 prompt 提交前预检 —— 与 store addSchedule
    // 同一把尺(UTF-8 字节 32 KiB,code-point 边界)。textarea 的
    // maxLength=32768 是 UTF-16 单元上限,全中文 32768 字 ≈96 KiB 字节
    // 仍会超;此前静默截断无任何反馈,这里截断时 toast 告知。
    const truncated = truncateToUtf8Bytes(p, 32 * 1024);
    if (truncated.wasTruncated) {
      showToast("warning", t("schedules.promptTruncated"));
    }
    if (kind === "interval") {
      const n = Number(intervalMinutes);
      if (!Number.isFinite(n) || n < 1) {
        showToast("warning", t("schedules.intervalInvalid"));
        return;
      }
      addSchedule({
        prompt: truncated.text,
        kind,
        intervalMinutes: Math.floor(n),
        enabled: true,
        ...(cleanMaxRuns !== undefined ? { maxRuns: cleanMaxRuns } : {}),
      });
    } else {
      // type="time" 原生已约束 HH:mm 范围,这里兜底解析防直写非法值
      // (Task 4 评审待办:调度器层不校验,「25:00」永不 due、「9:99」会被
      // 解释成 10:39 —— 表单层必须拦下)。R2-G12:判定与 isDue 共用
      // parseDailyTime,防两处漂移。
      if (!parseDailyTime(dailyTime)) {
        showToast("warning", t("schedules.dailyTimeInvalid"));
        return;
      }
      addSchedule({
        prompt: truncated.text,
        kind,
        dailyTime,
        enabled: true,
        ...(cleanMaxRuns !== undefined ? { maxRuns: cleanMaxRuns } : {}),
      });
    }
    setPrompt("");
    setMaxRuns("");
    baseline.current = { prompt: "", kind, intervalMinutes, dailyTime, maxRuns: "" };
  };

  return (
    <div className="settings-section" data-testid="settings-schedules-panel">
      <h3>{t("schedules.title")}</h3>
      <p className="hint">{t("schedules.hint")}</p>

      {schedules.length === 0 ? (
        <p className="hint" data-testid="settings-schedules-empty">
          {t("schedules.empty")}
        </p>
      ) : (
        <div className="settings-schedules-list">
          {schedules.map((task) => (
            <div className="form-row" key={task.id} data-testid={`schedule-row-${task.id}`}>
              <label className="form-row-checkbox">
                <input
                  type="checkbox"
                  // R6-L2(2026-09-02):与 isDue 的 fail-closed 对齐 —— 脏真值
                  // (同版本 rehydrate 不过 migrate,enabled: "yes" 直接进
                  // store)不得显示勾选,否则 UI 与调度器自相矛盾。
                  checked={task.enabled === true}
                  onChange={(e) => setScheduleEnabled(task.id, e.target.checked)}
                  data-testid={`schedule-toggle-${task.id}`}
                />
                <span className="settings-schedules-prompt">
                  {// R6-L1(2026-09-02):按 code point 切(与 normalizeCustomTitle
                  // 同惯例)—— String.slice 按 UTF-16 单元切,第 60 单元骑
                  // emoji 高位代理时显示乱码。
                  (() => {
                    const cps = [...task.prompt];
                    return cps.length > 60 ? `${cps.slice(0, 60).join("")}…` : task.prompt;
                  })()}
                </span>
              </label>
              <span className="hint ml-8">{describeKind(task, t)}</span>
              {// v41(2026-09-02):有合法 maxRuns 时显示触发进度
              // 「runCount/maxRuns」;脏 maxRuns(旧 payload / 同版本
              // rehydrate 浅合并)不显示(与 isDue fail-closed 对齐)。
              typeof task.maxRuns === "number" &&
                Number.isFinite(task.maxRuns) &&
                task.maxRuns >= 1 && (
                  <span className="hint ml-8" data-testid={`schedule-progress-${task.id}`}>
                    {t("schedules.runsProgress", { count: task.runCount ?? 0, max: task.maxRuns })}
                  </span>
                )}
              <button
                className="ghost-btn ghost-btn--danger"
                onClick={() => removeSchedule(task.id)}
                data-testid={`schedule-delete-${task.id}`}
              >
                {t("schedules.delete")}
              </button>
            </div>
          ))}
        </div>
      )}

      <h3>{t("schedules.addTitle")}</h3>
      <div className="form-row">
        <label htmlFor="schedule-prompt">{t("schedules.promptLabel")}</label>
        <textarea
          id="schedule-prompt"
          rows={3}
          value={prompt}
          onChange={(e) => setPrompt(e.target.value)}
          placeholder={t("schedules.promptPlaceholder")}
          maxLength={32768} // R4-J3:UI 层字符上限兜底;store 层 addSchedule
          // 按 UTF-8 字节截断 32 KiB(R5-K2,与 user input guard 同一把尺)
          data-testid="schedule-form-prompt"
        />
      </div>
      <div className="form-row">
        <label>{t("schedules.kindLabel")}</label>
        <div className="provider-options">
          <label className="form-row-radio">
            <input
              type="radio"
              name="schedule-kind"
              checked={kind === "interval"}
              onChange={() => setKind("interval")}
              data-testid="schedule-kind-interval"
            />
            {t("schedules.kindInterval")}
          </label>
          <label className="form-row-radio">
            <input
              type="radio"
              name="schedule-kind"
              checked={kind === "daily"}
              onChange={() => setKind("daily")}
              data-testid="schedule-kind-daily"
            />
            {t("schedules.kindDaily")}
          </label>
        </div>
      </div>
      {kind === "interval" ? (
        <div className="form-row">
          <label htmlFor="schedule-interval">{t("schedules.intervalLabel")}</label>
          <input
            id="schedule-interval"
            type="number"
            min={1}
            value={intervalMinutes}
            onChange={(e) => setIntervalMinutes(e.target.value)}
            data-testid="schedule-form-interval"
          />
        </div>
      ) : (
        <div className="form-row">
          <label htmlFor="schedule-daily-time">{t("schedules.dailyLabel")}</label>
          <input
            id="schedule-daily-time"
            type="time"
            value={dailyTime}
            onChange={(e) => setDailyTime(e.target.value)}
            data-testid="schedule-form-daily-time"
          />
        </div>
      )}
      <div className="form-row">
        <label htmlFor="schedule-max-runs">{t("schedules.maxRunsLabel")}</label>
        <input
          id="schedule-max-runs"
          type="number"
          min={1}
          value={maxRuns}
          onChange={(e) => setMaxRuns(e.target.value)}
          placeholder={t("schedules.maxRunsHint")}
          data-testid="schedule-form-max-runs"
        />
      </div>
      <div className="account-actions">
        <button className="primary-btn" onClick={onAdd} data-testid="schedule-form-add">
          {t("schedules.add")}
        </button>
      </div>
    </div>
  );
}
