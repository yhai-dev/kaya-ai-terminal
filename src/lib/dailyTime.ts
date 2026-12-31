// daily 时间串解析(2026-09-02,独立小模块)。
//
// 原本长在 schedules.ts;R4-J2 起 store.ts 的 migrate 也要复用(schedules
// 僵尸任务整条滤除),而 schedules.ts import store.ts,store 反向 import
// 会成环 —— 抽到这个零依赖模块,store / schedules / SettingsSchedules
// 三方共用同一判定,防两处漂移。

/** HH:mm 且 hour ≤ 23 / minute ≤ 59 才合法,否则 null。表单层
 *  (SettingsSchedules)、调度器(isDue)、store migrate 共用同一判定 ——
 *  type="time" 原生/jsdom 都会把非法值归一成空串,组件层走不到范围
 *  分支;范围校验的真实消费方是调度器与 migrate(脏持久化 dailyTime
 *  可以是「25:00」),抽纯函数防两处漂移。 */
export function parseDailyTime(
  s: string,
): { hour: number; minute: number } | null {
  const m = /^(\d{1,2}):(\d{2})$/.exec(s);
  if (!m) return null;
  const hour = Number(m[1]);
  const minute = Number(m[2]);
  if (hour > 23 || minute > 59) return null;
  return { hour, minute };
}
