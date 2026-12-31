// 定时任务调度器(2026-09-02,spec:
// docs/superpowers/specs/2026-09-02-pane-focus-tab-rename-schedules-design.md)。
//
// 前端调度(Rust tokio 方案要复刻整条桌面会话发起链 —— model/key/locale/
// entitlement 快照都在前端 store,IM 的 handle_inbound 是 IM 会话语境不适用)。
// 注入通路 = runAgent({messageKind:"host"}) —— codingMode watcher 自动回合
// 同款,上屏 / audit / 持久化全自动。
//
// 驱动:60s setInterval tick + window focus / visibilitychange 各做一次
// due-check(覆盖 WKWebView 后台 throttle 与「每天几点」跨过睡眠的场景);
// boot 挂载(App.tsx,installShellOutputRouter 同款单例模式)。
//
// 防 hammer:lastRunAt 推进矩阵(2026-09-02 R1 review 修订;
// 2026-09-03 review 拆分「推进」与「计数」):
//   started → 推进 + recordScheduleRun 计数(runCount 递增,跑满自动停);
//   failed / 预检静默跳过(已落定的不满足)→ 只推进 lastRunAt,不计数
//   (advanceScheduleLastRun —— 从未触达 LLM,maxRuns 语义 = 「实际发起
//   N 次」而非「消耗 N 个周期」;否则订阅过期期间 skip 会静默烧光
//   maxRuns=1 的任务);busy(有回合在途)→ 不推进 —— 本轮跳过、等
//   下一 tick 重试,daily 任务当天不静默丢失;auth 未落定
//   (settled=false)→ 不推进、下 tick 重判;in-flight(await 窗口内
//   重入)→ 本轮直接跳过。

import { useStore, type ScheduledTask } from "./store";
import { runAgent } from "./llm";
import { useAuth } from "./auth";
import { checkAuthGate } from "./hostTurn";
import { parseDailyTime } from "./dailyTime";
import i18n from "i18next";

// 单一实现在 ./dailyTime(零依赖小模块,store.ts migrate 也复用);
// 这里 re-export 保持既有 import 路径(schedules.test.ts /
// SettingsSchedules)不变。
export { parseDailyTime } from "./dailyTime";

const TICK_MS = 60_000;

/** due 判定(纯函数):
 *  - interval:now - (lastRunAt ?? createdAt) >= intervalMinutes * 60_000;
 *    intervalMinutes 非有限 number / < 1 或 enabled !== true → false。
 *  - daily:今天本地 HH:mm 已过,且 lastRunAt 不在今天该时刻之后
 *    (lastRunAt 缺省 = 从未跑 → 时刻已过即 due)。
 *  - v41:maxRuns 脏值(非有限 number / < 1)→ false;「跑满」不在这里
 *    判定(recordScheduleRun 自动置 enabled=false 表达,重新启用由
 *    setScheduleEnabled 重置 runCount)。
 *  R5-K1(2026-09-02 review):脏字段 fail-closed 与 migrate 滤器
 *  (store.ts R4-J2 条目级收口)同款条件 —— 同版本 rehydrate 走 merge
 *  浅合并不过 migrate,脏 payload(intervalMinutes 是字符串 "30"、
 *  enabled 是脏真值 "yes")直接进 store;不拦的话 UI 显示「已失效」
 *  的任务照常在 fire 消耗配额。 */
export function isDue(task: ScheduledTask, now: number): boolean {
  if (task.enabled !== true) return false;
  // v41(2026-09-02 次数上限):脏 maxRuns fail-closed(R5-K1 脏字段同款)
  // —— 同版本 rehydrate 走 merge 浅合并不过 migrate,脏 payload
  // (字符串 "10"、NaN、0)直接进 store,不拦会照常 fire 消耗配额。
  // 「跑满」不由 isDue 判定:recordScheduleRun 达到 maxRuns 已自动置
  // enabled=false(上面的 enabled 检查天然挡住);手动重新启用 =
  // 「再来 N 次」(setScheduleEnabled 会重置 runCount=0),故这里不做
  // runCount >= maxRuns 检查,只拦脏 maxRuns。
  const maxRuns = task.maxRuns;
  if (
    maxRuns !== undefined &&
    (typeof maxRuns !== "number" || !Number.isFinite(maxRuns) || maxRuns < 1)
  )
    return false;
  if (task.kind === "interval") {
    const minutes = task.intervalMinutes;
    if (typeof minutes !== "number" || !Number.isFinite(minutes) || minutes < 1)
      return false;
    return now - (task.lastRunAt ?? task.createdAt) >= minutes * 60_000;
  }
  // F6(2026-09-02 review):范围校验与表单层(SettingsSchedules)对齐 ——
  // 「25:00」永不 due;「9:99」会被 setHours 进位解释成 10:39,必须拦下。
  const parsed = parseDailyTime(task.dailyTime ?? "");
  if (!parsed) return false;
  const target = new Date(now);
  target.setHours(parsed.hour, parsed.minute, 0, 0);
  if (now < target.getTime()) return false; // 今天该时刻还没到
  return (task.lastRunAt ?? 0) < target.getTime();
}

/** F1 预检结局:
 *  - "ok":可 fire;
 *  - "skip":已确定会被 llm_chat 硬门拒 → 静默跳过,lastRunAt 照推进;
 *  - "retry-later":auth 快照未落定(settled=false,boot refresh 在飞)
 *    —— 无法判定登录态,本轮不 fire 也【不推进】(下 tick 重判),
 *    避免 boot 竞态把到期任务误判「未登录」吞掉(e2e 实证)。 */
type FirePrecheck = "ok" | "skip" | "retry-later";

/** F1(2026-09-02 review):fire 前可执行性预检 —— 与 llm_chat 硬门
 *  (require_login → builtin 付费,llm_commands.rs::check_chat_gates;
 *  2026-11-09 起 coding 不再是付费来源)对应的前端快照条件。不满足时
 *  runAgent 内部会 toast + pushMessage + setRequestSettingsOpen 自动弹
 *  Settings(每周期打扰用户,boot 即弹),故不满足则本轮静默跳过
 *  (不 toast / 不写消息 / 不弹 Settings),lastRunAt 照推进(本轮算
 *  「过」,下一周期再说)。
 *  范围仅限这两道 entitlement 门 —— 刻意不加 BYOK 配置缺失
 *  (base_url/model 皆空)的 skip:配置错误的可见失败(每周期一条
 *  失败 banner)比静默 skip 更能提示误配(R3 复核裁决,2026-09-02)。 */
function firePrecheck(): FirePrecheck {
  // auth 三闸收敛 hostTurn.checkAuthGate(2026-10-10,spec §6):语义逐条
  // 映射 —— auth_unsettled → retry-later(不推进,下 tick 重判,避免
  // boot 竞态把到期任务误判「未登录」吞掉);no_auth / no_paid → skip
  // (已确定会被 llm_chat 硬门拒:未登录 require_login 拒;内置模型无付费
  // 时付费门拒 —— 静默跳过,lastRunAt 照推进;coding / BYOK 登录即可,
  // 2026-11-09 起不再拦)。apiKey 预检刻意不做(R3 复核裁决,见函数头注释)。
  const gate = checkAuthGate();
  if (gate === "auth_unsettled") return "retry-later";
  if (gate !== null) return "skip";
  return "ok";
}

/** F2(2026-09-02 review):await 期间的重入防护 —— fire 改成按任务
 *  await runAgent 后,60s tick / focus / visibilitychange 可能在 await
 *  窗口内再次进入 fireDueSchedules;此刻 lastRunAt 尚未推进(busy 不
 *  推进),单靠 due 判定拦不住重入。模块级 in-flight 集合(task.id
 *  粒度),在途任务本轮直接跳过。 */
const inFlight = new Set<string>();

/** 对全部 due 且 enabled 的任务按顺序各起一个 host 回合。lastRunAt
 *  推进矩阵见文件头;runAgent 在回合启动(llm_chat invoke 被接受)后
 *  即 resolve "started",不会等回合跑完,故 await 不阻塞后续任务
 *  (第二个起会拿 "busy" —— llmStreaming 闸)。 */
export async function fireDueSchedules(now = Date.now()): Promise<void> {
  const due = useStore.getState().schedules.filter((t) => isDue(t, now));
  for (const task of due) {
    if (inFlight.has(task.id)) continue; // await 窗口内重入,本轮跳过
    inFlight.add(task.id);
    try {
      // R3-H3(2026-09-02):入口 due 快照跨 await 失效 —— 前一个任务的
      // await 期间用户可能已删除/禁用本任务,快照里的旧副本仍 due。fire
      // 前按 id 重读 live store,不存在或已禁用则跳过(不 fire 不推进:
      // 已删无从推进;禁用后重启用 lastRunAt 应仍是禁用前的值)。
      const live = useStore
        .getState()
        .schedules.find((x) => x.id === task.id);
      if (!live || !live.enabled) continue;
      const precheck = firePrecheck();
      if (precheck === "retry-later") continue; // 不 fire 不推进,下 tick 重判
      if (precheck === "skip") {
        // F1:前置不满足 → 静默跳过本轮,lastRunAt 照推进(见 firePrecheck)。
        // 2026-09-03 review:只推进不计数 —— 未触达 LLM,advanceScheduleLastRun
        // 不烧 runCount(否则 maxRuns=1 在订阅过期期间被静默自动停用)。
        useStore.getState().advanceScheduleLastRun(task.id, now);
        continue;
      }
      const outcome = await runAgent({
        userText: task.prompt,
        // 2026-09-07(review round-2 E3):banner 只显示截断事实(40 code
        // point,与审批卡摘要同尺)—— 此前无 displayText,fire banner
        // 全文回显 prompt(最长 32KB)。display 引用与 wire 同一份
        // task.prompt(due 快照;live 重读只做存在/启用校验)—— banner
        // 引用的就是 LLM 实际收到的那份文本,跨 await 编辑不造成
        // display/wire 分叉。
        displayText: (() => {
          const cps = [...task.prompt];
          const short = cps.length > 40 ? `${cps.slice(0, 40).join("")}…` : task.prompt;
          return i18n.t("chat:scheduleRequest.fireDisplay", { prompt: short });
        })(),
        messageKind: "host",
        mustReply: true, agentTargetOverride: null,
      });
      // F2:busy(有回合在途)不推进 —— 下一 tick due 判定仍成立,重试。
      // 2026-09-03 review:仅 started(llm_chat 已接受、回合真实发起)走
      // recordScheduleRun 计数;failed(前置拒绝,未触达 LLM)只推进
      // lastRunAt 防 hammer,不烧 runCount。
      if (outcome === "started") {
        useStore.getState().recordScheduleRun(task.id, now);
      } else if (outcome !== "busy") {
        useStore.getState().advanceScheduleLastRun(task.id, now);
      }
    } catch (e) {
      // R2-G4(2026-09-02):这是真实可达的 rejection 路径 —— runAgent 在
      // llmNewConversation 失败(IPC 断线 / entitlement 拒绝)时会复位
      // streaming 后 rethrow(llm.ts),并非「理论不 reject」。catch 是
      // 必要防御:按 failed 同款处理 —— 只推进 lastRunAt 防 hammer,不计数
      // (2026-09-03 review,同上面的 failed 分支)。
      console.warn("[schedules] fire failed", e);
      useStore.getState().advanceScheduleLastRun(task.id, now);
    } finally {
      inFlight.delete(task.id);
    }
  }
}

let installed = false;
/** init 代际:stop→re-init(StrictMode 双跑)后,旧代的 settle 等待
 *  回调不得再触发 due-check。 */
let initGeneration = 0;

/** 等 useAuth.settled 翻 true 的兜底超时(channelClient
 *  waitAuthSettled 同款语义):超时也照跑 due-check —— 由 firePrecheck
 *  按当时快照判定(settled=false → retry-later 不吞任务)。 */
const AUTH_SETTLE_TIMEOUT_MS = 10_000;

/** 等 auth settled(boot 立即 due-check 专用):已 settled 立即返回。
 *  F1 预检依赖 snapshot,未落定时 boot 即 due 的任务会被误判「未登录」
 *  静默吞掉 —— boot 这一次必须等(渠道 startChannelWhenReady 同款)。 */
function waitAuthSettled(): Promise<void> {
  return new Promise((resolve) => {
    const finish = () => {
      clearTimeout(timer);
      unsub();
      resolve();
    };
    const timer = setTimeout(finish, AUTH_SETTLE_TIMEOUT_MS);
    const unsub = useAuth.subscribe((s) => {
      if (s.settled) finish();
    });
    if (useAuth.getState().settled) finish();
  });
}

/** boot 挂载(幂等):等 auth settled 后做一次立即 due-check + 60s tick
 *  + focus / visibilitychange 补查。返回停止函数(App cleanup / 测试用)。 */
export function initSchedules(): () => void {
  if (installed) return () => {};
  installed = true;
  const gen = ++initGeneration;
  // boot 立即 due-check 先等 auth settled —— 否则快照未落定,
  // firePrecheck 只能 retry-later,到期任务要等满一个 60s tick。
  void waitAuthSettled().then(() => {
    if (installed && gen === initGeneration) void fireDueSchedules();
  });
  const timer = setInterval(() => void fireDueSchedules(), TICK_MS);
  const onWake = () => void fireDueSchedules();
  window.addEventListener("focus", onWake);
  document.addEventListener("visibilitychange", onWake);
  return () => {
    clearInterval(timer);
    window.removeEventListener("focus", onWake);
    document.removeEventListener("visibilitychange", onWake);
    installed = false;
  };
}
