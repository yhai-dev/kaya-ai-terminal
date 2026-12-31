// Task 4: fresh-default 共用模块 —— C 实例(独立 fresh run)的页面场景,
// fresh-default-{kimi,codex,claude,opencode} 四个闭集 id 共用(Task 5–7
// 逐 agent 登记进 registry 与 --scenario 矩阵外的内部驱动)。
//
// driver 在独立 fresh run 的 WebView 内**只做**:与 A 同口径的 UI setup
// (mock 登录 seam / fixture provider「isolated mock」+ 思考声明 / 目标
// agent 的网关绑定)→ 等网关 running 后经 tab-strip agent 菜单启动**默认
// 状态**的 agent → 读默认原生状态(状态栏类型化摘要)→ 返回
// { defaultNativeState: string|null, version: string|null }。
// **不做任何字段修改、不碰配置、不算 verdict** —— A/B/C 汇总与四值判定
// 一律由 supervisor(Node)完成。C 的 provider/绑定配置必须与 A 基线同
// 口径(显示名/思考声明),否则默认状态摘要与 A 不可比。
//
// Task 6H:codex 的 C 是**真实 C**(不再是 null 占位)—— 独立 run 的默认
// HOME 里按同口径建 provider + 绑定 codex,起一个**未做任何字段修改**的
// codex 实例,读它的默认原生状态(C 必须是真实观测,不能是占位)。
import { readOnly, running, statusSummary } from "../webdriver-page.mjs";
import {
  credentialReadyRows,
  ensurePaidLogin,
  ensureFixtureProvider,
  waitIdle,
} from "./runtime-field.mjs";
import { ensureKimiBinding, launchKimiTab } from "./kimi.mjs";
import { ensureCodexBinding, ensureFixtureThinkingDefault, launchCodexTab, probeCodexNativeFields, codexProbeSettle, codexIdleProofSettle } from "./codex.mjs";
import { ensureClaudeBinding, launchClaudeTab, probeClaudeNativeFields, claudeIdleRetryProbe } from "./claude.mjs";
import { ensureOpencodeBinding, launchOpencodeTab, opencodeCurrentModelEfforts, probeOpencodeNativeFields } from "./opencode.mjs";
import { waitProbeIdleEdge } from "./idle-edge.mjs";
import { join } from "node:path";

async function kimiDefaultNativeState(ctx) {
  const { signal } = ctx;
  await ensurePaidLogin(ctx);
  await ensureFixtureProvider(ctx);
  await ensureKimiBinding(ctx);
  const paneId = await launchKimiTab(ctx);
  await waitIdle(paneId, { signal, requireModel: true, code: "kimi-agent-idle" });
  return { paneId };
}

async function codexDefaultNativeState(ctx) {
  const { signal } = ctx;
  await ensurePaidLogin(ctx);
  await ensureFixtureProvider(ctx);
  // 受控初始状态(controller fix round 3 裁决):C 与 A 同口径,先建
  // thinking=medium 再绑定。
  await ensureFixtureThinkingDefault(ctx);
  await ensureCodexBinding(ctx);
  const paneId = await launchCodexTab(ctx);
  await waitIdle(paneId, { signal, requireModel: true, code: "codex-agent-idle" });
  return { paneId };
}

async function claudeDefaultNativeState(ctx) {
  const { signal } = ctx;
  await ensurePaidLogin(ctx);
  await ensureFixtureProvider(ctx);
  // Task 6P 共享受控 fixture:A 的 HOME 里 codex 场景已把共享模型行的
  // thinking_default 设为 medium,claude 绑定 sync 把它投影成
  // settings.json 的 effortLevel(claude 的默认思考档)。C 必须与 A
  // **同口径**先建 thinking=medium 再绑定 —— 否则 C 的 claude 读到
  // 厂商内置默认档,与 A 的当轮真实基线不可比(controller run
  // c470966f96e8 实证 A=medium / C=high → fresh_default_unchanged 假)。
  await ensureFixtureThinkingDefault(ctx);
  await ensureClaudeBinding(ctx);
  const paneId = await launchClaudeTab(ctx);
  await waitIdle(paneId, { signal, requireModel: true, code: "claude-agent-idle" });
  return { paneId };
}

export function createFreshDefaultScenario(agentId) {
  return async function freshDefault(ctx) {
    if (agentId === "kimi-code") {
      const { signal } = ctx;
      const { paneId } = await kimiDefaultNativeState(ctx);
      const agents = await readOnly.agentsList().catch(() => null);
      const entry = agents?.agents?.find((a) => a.id === agentId) ?? null;
      const version = typeof entry?.version === "string" && entry.version.length > 0 ? entry.version : null;
      return { defaultNativeState: statusSummary((await running.get(paneId))?.status), version };
    }
    if (agentId === "codex") {
      const { paneId } = await codexDefaultNativeState(ctx);
      const agents = await readOnly.agentsList().catch(() => null);
      const entry = agents?.agents?.find((a) => a.id === agentId) ?? null;
      const version = typeof entry?.version === "string" && entry.version.length > 0 ? entry.version : null;
      // Task 6I:C 的 thinking / permission 不上状态栏 → 状态栏摘要是两个
      // `-`,比较它们不构成「默认未变」的证明。必须取得**当轮真实**默认
      // 证据(只读原生探测,与 A 的前向基线同一采集口径)。
      // fix round 4:逐字段**独立**探测 —— 一个字段失败不阻断另一个字段
      // 的证据(run 9d5c9ee2e623 的教训:thinking 探测失败把 permission
      // 一起吞掉,报告只看到 null)。逐字段记实际值或固定错误码(supervisor
      // 判 not_proven,不伪造)。
      // fix round 5(run 714ea563c775):两个探测之间等 pane 回到 idle
      // (实测:第一个探测的 /status 渲染让 pane 离开 idle,第二个探测被
      // 空闲闸正确拒成 not_idle —— 88ms 快速失败、无 Rust 标记)。
      // Task 6N(run d79a0a862b3b):投影轮询等不到这个状态 —— thinking
      // 探测后投影仍报**旧** idle(watcher 无新 emit),生产闸已按帧尾
      // 不匹配判 Busy(90ms 拒 not_idle)。settle 改为锚 app_log 的
      // 「晚于最后 output-flush 的新 idle emit」(与生产闸同源,
      // 见 codex.mjs waitProbeIdleEdge)。
      // 逐字段阶段码(nativeFieldStages)随证据带出,报告分得清失败边界。
      const { values, errors, stages } = await probeCodexNativeFields(
        (field) => readOnly.nativeFieldProbe(paneId, field),
        { settle: () => codexProbeSettle(ctx, paneId) },
      );
      return {
        defaultNativeState: statusSummary((await running.get(paneId))?.status),
        version,
        nativeFieldValues: values,
        nativeFieldErrors: errors,
        nativeFieldStages: stages,
      };
    }
    // Task 6J + 6K:claude 的 C。Claude 状态栏**没有模型段**(模型段是
    // 模型库绑定兜底)—— 状态栏摘要里 model 段的比较不构成「默认未变」
    // 的证明;thinking 也不上状态栏。必须取得**当轮真实**默认证据
    // (model 重开 `/model` 读 ✔ 行反查目录别名;thinking 重开 `/effort`
    // 读 ▲ 当前档位 —— 都是只读原生探测;permission 与 A 的基线**同来源**:
    // 生产 watcher 的新鲜状态栏读数,真实屏幕解析)—— 与 A 的前向基线
    // 同一采集口径;探测失败逐字段记固定错误码(supervisor 判
    // not_proven,不伪造);探测 settle(首探测前 + 相邻字段之间)等
    // 「晚于最后 output-flush 的新 idle emit」(idle-edge.mjs,与生产空闲
    // 闸同源;fix round 1:permission 有状态栏读数时不再触发原生 probe,
    // 也不消耗一次探测间等待)。
    if (agentId === "claude-code") {
      const { paneId } = await claudeDefaultNativeState(ctx);
      const agents = await readOnly.agentsList().catch(() => null);
      const entry = agents?.agents?.find((a) => a.id === agentId) ?? null;
      const version = typeof entry?.version === "string" && entry.version.length > 0 ? entry.version : null;
      // fix round 4(controller run 4d615b56896e;C run d7410298a2ab 字节级
      // 时间线):claude C 与 codex 6N 同型 —— 投影 waitIdle 接受**旧**
      // idle 边沿(idle emit 后 298ms 的同 pane 渲染 flush 使生产闸拒写,
      // 投影无新 emit 仍报旧 idle),实证**首个** model 探测就撞
      // agent_runtime_not_idle(dto_error)。探测 settle(首探测前 + 探测
      // 间)一律锚「晚于最后 output-flush 的新 idle emit」(与生产空闲闸
      // 同源,见 idle-edge.mjs waitProbeIdleEdge);不放宽 not_idle、不
      // 跳过探测、C 比较口径不变。
      // fix round 5(controller run 4fd33afac360;C run dcd9286dff63 字节级
      // 时间线):边沿 settle 仍挡不住「preamble 期自发重画」—— 首个
      // model 探测 invoke 后 52ms(+19.967s)C TUI 自发 flush 94B, Rust
      // 前置期间证明被清,空闲闸采样 not_idle(113ms 快败);实测 claude
      // C 的 idle 窗口仅 ~0.4s,而 thinking 探测(130ms 后)同窗口通过。
      // 探测接 not_idle 有界重试:被 not_idle 拒后等**与生产空闲闸同源**
      // 的注册表证明重签(agent_runtime_idle_proof_now 的 sample_seq
      // 晚于失败后锚点,agent 闭集 codex + claude-code)再重试,有界
      // 3 次;其余固定码零重试、不放宽 not_idle、不跳过探测。
      const probeSettle = () => waitProbeIdleEdge({
        logsDir: join(ctx.runHome, ".kaya", "logs"),
        paneId,
        signal: ctx.signal,
      });
      const idleProofSettle = () => codexIdleProofSettle({
        paneId,
        signal: ctx.signal,
        idleProof: () => readOnly.idleProof(paneId, "claude-code"),
      });
      const observedPermission = (await running.get(paneId))?.status?.permission;
      await probeSettle();
      const { values, errors, stages, sources } = await probeClaudeNativeFields(
        (field) => claudeIdleRetryProbe({
          probe: () => readOnly.nativeFieldProbe(paneId, field),
          idleProofSettle,
        }),
        {
          settle: probeSettle,
          observed: { permission: observedPermission },
        },
      );
      return {
        defaultNativeState: statusSummary((await running.get(paneId))?.status),
        version,
        nativeFieldValues: values,
        nativeFieldErrors: errors,
        nativeFieldStages: stages,
        nativeFieldSources: sources,
      };
    }
    // Task 6L:opencode 的 C。OpenCode 状态栏**有**模型段(完整行锚点形态)
    // —— C 的当轮真实证据优先取生产 watcher 的新鲜状态栏段(锚点形态映射
    // → 目录别名,与 A 的基线同来源同口径);段缺失 / 绑定兜底形态(裸
    // id)时回落只读原生探测(重开 `/models` 读 `●` 行),不伪填;逐字段
    // 记实际值 / 固定错误码 / 来源(status_bar / native_probe),supervisor
    // 判 not_proven 时报告分得清失败边界。
    // Task 6M:thinking / Permission 逐字段加入 —— thinking 有已选 variant
    // 时直接用状态栏读数;未选 variant 时用**同一生产默认证据**(当前模型
    // 身份 + 绑定身份 + 有效集合的生产默认首项,来源 default_first);
    // Permission 只认状态栏读数(读不到不盲按、不伪填)。
    if (agentId === "opencode") {
      const { signal } = ctx;
      await ensurePaidLogin(ctx);
      await ensureFixtureProvider(ctx);
      await ensureOpencodeBinding(ctx);
      const paneId = await launchOpencodeTab(ctx);
      await waitIdle(paneId, { signal, requireModel: true, code: "opencode-agent-idle" });
      const agents = await readOnly.agentsList().catch(() => null);
      const entry = agents?.agents?.find((a) => a.id === agentId) ?? null;
      const version = typeof entry?.version === "string" && entry.version.length > 0 ? entry.version : null;
      const rows = await credentialReadyRows(ctx);
      const observedStatus = (await running.get(paneId))?.status ?? {};
      const overview = await readOnly.modelLibraryOverview().catch(() => null);
      const bindingReady = overview?.bindings?.opencode?.via_gateway === true;
      const { values, errors, stages, sources } = await probeOpencodeNativeFields(
        (field) => readOnly.nativeFieldProbe(paneId, field),
        {
          settle: () => waitIdle(paneId, { signal: ctx.signal, requireModel: true, code: "opencode-agent-idle" }),
          observed: {
            model: observedStatus.model,
            thinking: observedStatus.thinking,
            permission: observedStatus.permission,
          },
          rows,
          bindingReady,
          // 未选 variant 的生产默认证据:C 自己的当前模型身份 + 有效集合
          // (C 的 fixture provider 与 A 同口径,默认首项必须逐字相等)。
          effortsFor: async () =>
            opencodeCurrentModelEfforts(observedStatus.model, rows).catch(() => null),
        },
      );
      return {
        defaultNativeState: statusSummary((await running.get(paneId))?.status),
        version,
        nativeFieldValues: values,
        nativeFieldErrors: errors,
        nativeFieldStages: stages,
        nativeFieldSources: sources,
      };
    }
    // Task 6–7 按 agent 逐字段落地;未落地的 agent 如实返回 null(→
    // 该 agent 的 freshDefaultUnchanged 记 not_proven,不影响 A 证据)。
    return { defaultNativeState: null, version: null };
  };
}

export const freshDefaultKimi = createFreshDefaultScenario("kimi-code");
export const freshDefaultCodex = createFreshDefaultScenario("codex");
export const freshDefaultClaude = createFreshDefaultScenario("claude-code");
export const freshDefaultOpencode = createFreshDefaultScenario("opencode");
