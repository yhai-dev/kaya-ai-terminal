// Task 5: kimi 字段场景(页面) —— 真实模型库 → 网关 → PTY 全链路,覆盖
// open_picker 首帧修复(4999df72)的真实复验。页面职责红线:
//   - 只做真实 UI setup(登录 seam / 模型库编辑 / 网关绑定 / 启动 agent)
//     与生产只读投影读取(runningAgents 状态栏摘要);
//   - A 上经 AgentRuntimeConfigDialog 真实控件提交字段(生产待生效队列);
//   - 返回非敏感原始证据 { applied, secondInstanceBefore,
//     secondInstanceAfter, nativeEvidenceTypes, version };
//   - 不算 verdict、不碰配置、不读 token、不启动 C —— 那些全是 Node 侧。
//
// Task 6H:与 agent 无关的共用件(登录 / fixture provider / workspace tab /
// 实例配置弹窗提交 / 候选选择纯函数)抽到 `runtime-field.mjs`,kimi 与 codex
// 共用同一份实现;本文件只留 kimi 专属部分(绑定 / 启动 / 字段场景)。
import { ui, readOnly, running, statusSummary } from "../webdriver-page.mjs";
import {
  aliasForModel,
  applyField,
  ensurePaidLogin,
  ensureFixtureProvider,
  openAgentConfigDialog,
  launchAgentFromMenu,
  prepareWorkspaceTab,
  readApplied,
  selectFieldTarget,
  waitIdle,
  postSaveInputCheck,
} from "./runtime-field.mjs";
import { bindKimiCode } from "./gateway.mjs";

export const AGENT_ID = "kimi-code";

// 兼容既有 import(kimi 场景的公开面不变)。
export {
  ensurePaidLogin,
  ensureFixtureProvider,
  openAgentConfigDialog,
  prepareWorkspaceTab,
  selectFieldTarget,
  waitIdle,
};


// —— 3) kimi-code 网关绑定(idempotent:库里的绑定已经是 via_gateway 才跳过)——
//
// 判据必须是**绑定**(`model library overview` 的 bindings[kimi-code]
// .via_gateway),不能看网关目录里有没有 `kaya/` 行:目录里那行来自
// **库里的模型**(provider 有 key 就有凭据),与「这个 agent 是否已接入」
// 无关 —— 用目录判会让 fresh 实例跳过绑定,Agent 起来时配置里没有模型
// (实测:C 实例的 .kimi-code/config.toml 仍是空模板,状态栏没有模型段)。
export async function ensureKimiBinding(ctx) {
  const overview = await readOnly.modelLibraryOverview().catch(() => null);
  const binding = overview?.bindings?.["kimi-code"];
  if (binding?.via_gateway === true) return;
  await bindKimiCode(ctx); // gateway.mjs 的真实 UI 绑定流程
}


// —— 4) A/B 两个并发 kimi 实例(tab-strip agent 菜单真实启动)——
export async function launchKimiTab(ctx) {
  const { signal } = ctx;
  await prepareWorkspaceTab(ctx); // 活动 tab = $HOME,agent 新 tab 继承它
  const before = new Set((await running.list()).map((a) => a.paneId));
  // 保持菜单打开,等异步 agents 探测完成后点真实启动项(统一入口)。
  await launchAgentFromMenu(ctx, AGENT_ID);
  let previous = null;
  return ui.waitForStep(async () => {
    const agents = await running.list();
    const summary = JSON.stringify(agents.map((a) => ({ paneId: a.paneId, state: a.state, status: a.status ?? null })));
    if (summary !== previous) {
      console.log(`[dev-verify] running_agents ${summary}`);
      previous = summary;
    }
    const found = agents.find((a) => a.agentId === "kimi-code" && !a.origin && !before.has(a.paneId));
    return found ? found.paneId : null;
  }, { signal, timeout: 90_000, code: "kimi-agent-pane" });
}

async function ensureTwoKimiInstances(ctx) {
  const { signal } = ctx;
  const have = async () => (await running.list()).filter((a) => a.agentId === "kimi-code" && !a.origin).sort((x, y) => x.seq - y.seq);
  let agents = await have();
  while (agents.length < 2) {
    await launchKimiTab(ctx);
    agents = await have();
  }
  return { aPane: agents[0].paneId, bPane: agents[1].paneId };
}



// —— 场景入口 ——
// kimi-instances(setup 相,supervisor 在 kimi 字段场景前自动前置):
// 登录 + provider + 绑定 + A/B 两个并发实例就绪。不判 diff —— 字段场景的
// 基线快照只在 A/B 稳定后取(native_harness 同口径:A/B 稳定 → 基线 → 操作)。
export async function runKimiInstances(ctx) {
  const { signal } = ctx;
  await ensurePaidLogin(ctx);
  await ensureFixtureProvider(ctx);
  await ensureKimiBinding(ctx);
  const { aPane, bPane } = await ensureTwoKimiInstances(ctx);
  if (!ctx.deferIdle) {
    await waitIdle(aPane, { signal, requireModel: true, code: "kimi-agent-idle" });
    await waitIdle(bPane, { signal, requireModel: true, code: "kimi-agent-idle" });
  }
  return { ok: true, instances: 2 };
}

export async function runKimiField(ctx, { field, target, mode = "forward" }) {
  const { signal } = ctx;
  await ensurePaidLogin(ctx);
  await ensureFixtureProvider(ctx);
  await ensureKimiBinding(ctx);
  const { aPane, bPane } = await ensureTwoKimiInstances(ctx);
  await waitIdle(aPane, { signal, requireModel: true, code: "kimi-agent-idle" });
  await waitIdle(bPane, { signal, requireModel: true, code: "kimi-agent-idle" });

  const secondBefore = statusSummary((await running.get(bPane))?.status);
  const baseline = (await running.get(aPane))?.status ?? {};
  // 实例代号(Rust 侧真实身份)是否存在:弹窗保存按钮在没有代号时恒禁用,
  // 这里只回布尔,不回代号本身。
  const instance = await readOnly.agentRuntimeInstance(aPane).catch(() => null);
  const instanceGenerationPresent =
    typeof instance?.generation === "string" && instance.generation.length > 0;

  let matches;
  let targetValue = null;
  // 该字段**当轮真实基线**(原生状态栏值)。返回场景据此恢复前向之前的
  // 值;null = 这个字段没有可比基线(模型字段用别名比)。
  let baselineValue = null;
  // 提交尝试证据(与 codex/claude 已验收同款口径):applyField 返回
  // { outcome, attempts, firstError } —— 成功=1 次 applied;preSubmit
  // 失败(目标解析/选项选择,还没点保存)由外层纠正为 0 次;提交后
  // 错误=1 次 + 固定首错码。结构化验收要求每个方向 apply_attempts=1,
  // 不得缺省(null),也不允许任何第二次重试(I1)。
  let apply = null;

  if (field === "model") {
    // 数据层事实先行:网关目录里有没有这个 **credential-ready** 的目标行。
    const alias = await aliasForModel(ctx, target);
    if (!alias) {
      // 数据层明确证明目标不在闭集里 → unsupported(零写入)。
      throw new Error("verify_target_not_in_closed_set");
    }
    targetValue = alias;
    matches = (v) => typeof v === "string" && (v.includes(`(${target})`) || v === alias);
    try {
      apply = await applyField(ctx, aPane, "model", async (select) => {
        await ui.selectOption(select, (o) => o.value === alias);
      });
    } catch (error) {
      // 目录里有 credential-ready 目标、生产弹窗却没提供 → **生产缺陷**
      // (独立审查 I2):不是 unsupported。
      if (/^option_not_found/.test(String(error?.message ?? ""))) {
        throw new Error("verify_model_option_missing");
      }
      throw error;
    }
  } else if (field === "thinking" || field === "permission") {
    // 当轮真实基线:读不到就不猜(目标选择必须依据真实 baseline)。
    const current = baseline[field];
    if (typeof current !== "string" || current.length === 0) {
      throw new Error("verify_baseline_unknown");
    }
    baselineValue = current;
    // 返回场景:恢复**它自己的前向**在当轮取到的基线(supervisor 传
    // 进来);本轮没有前向 → 用场景声明的出厂默认目标(不盲等、不猜)。
    const requested = mode === "return"
      ? (typeof ctx.returnTarget === "string" && ctx.returnTarget.length > 0 ? ctx.returnTarget : target)
      : target;
    // 返回场景**不替换**目标(替换等于没返回);前向场景允许在「目标 ==
    // 基线」时换一个候选集合里的别的值,避免无变化提交。
    const allowSubstitute = mode !== "return";
    let goal = null;
    matches = (v) => v === goal;
    try {
      apply = await applyField(ctx, aPane, field, async (select) => {
        try {
          // 候选取值 = 生产弹窗的下拉候选(数据层闭集 ∩ 当前模型有效集合)。
          const options = await ui.optionValues(select);
          goal = selectFieldTarget({ requested, baseline: current, options, allowSubstitute });
          targetValue = goal;
          await ui.selectOption(select, (o) => o.value === goal);
        } catch (error) {
          // 目标解析 / 选项选择失败都发生在**提交之前**(还没点保存)→
          // 零提交,与「提交过一次」严格区分(codex 同款口径)。
          if (error && typeof error === "object") error.preSubmit = true;
          throw error;
        }
      });
    } catch (error) {
      if (error?.preSubmit === true && typeof error.applyAttempts === "number") {
        // 零提交 ≠ 提交过一次:attachApplyInfo 给所有逃逸错误都附了
        // attempts=1,preSubmit 必须纠正为 0。
        error.applyAttempts = 0;
      }
      // 目标在候选集合里但生产弹窗没提供 → **生产缺陷**,不是 unsupported。
      if (/^option_not_found/.test(String(error?.message ?? ""))) {
        throw new Error("verify_field_option_missing");
      }
      throw error;
    }
  } else {
    throw new Error("scenario_error");
  }

  const { applied } = await readApplied(aPane, field, matches, { signal });
  // 保存后的输入检查:四家共用同一入口(门禁 + 写结算判据见 runtime-field.mjs)。
  const inputCheck = await postSaveInputCheck(ctx, aPane, apply);
  const secondAfter = statusSummary((await running.get(bPane))?.status);
  const agents = await readOnly.agentsList().catch(() => null);
  const entry = agents?.agents?.find((a) => a.id === "kimi-code") ?? null;
  const version = typeof entry?.version === "string" && entry.version.length > 0 ? entry.version : null;
  return {
    applied,
    // 提交尝试:第一次的结局 / 尝试次数(固定为一次)/ 第一次的固定错误码
    // (与 codex/claude 已验收同款;结构化验收要求 success=1、
    // preSubmit=0、提交后错误=1 + 固定码,不允许缺省或反推)。
    applyOutcome: apply?.outcome ?? null,
    applyAttempts: apply?.attempts ?? null,
    applyFirstError: apply?.firstError ?? null,
    targetPane: aPane,
    targetValue,
    baselineValue,
    instanceGenerationPresent,
    secondInstanceBefore: secondBefore,
    secondInstanceAfter: secondAfter,
    nativeEvidenceTypes: ["rust_runtime_apply_field"],
    // 保存后终端仍可写(见 runtime-field.mjs::verifyTerminalInput)。
    inputCheck,
    version,
  };
}
