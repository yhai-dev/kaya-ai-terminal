// Task 4 集成(设计 §6):最小 isolated Vite scope 模块 —— 只在验收 Vite
// 实例经 transformIndexHtml 注入(见 scripts/dev-verify-desktop.mjs);生产
// src/main.tsx 与 production bundle 均不含。
//
// window.__recordVerifyAction(scope) 登记当前动作区间并写固定 ui_action;
// window.__verifyReadOnly(request) 只提供固定生产只读投影,不接受命令名或自由参数
// (Task 6I 例外:`runtime_native_field` 是对 codex 会话发一次**只读**
// `/status` 的窄探测 —— 字段/agent 双闭集、后端 isolated-test 之外固定码
// 拒绝、返回结构化 DTO `{ value, error }`(恰一非空;预期探测失败不走
// 异常,不跨边界丢码),不改任何配置。Task 6J 扩展:claude-code 的 model
// 探测(重开 /model picker 读 ✔ 行;agent 身份来自当轮实例读数,不是
// 调用方自报)。
// 不携带 proxy token / fixture key / 任何 runHome 配置;自由文本一律拒绝。
import { appendAppLog, agentRuntimeInstanceGet, agentRuntimeIdleProofNow, agentRuntimeNativeFieldProbe } from "/src/lib/tauri.ts";
import { invoke } from "/node_modules/@tauri-apps/api/core.js";
import { summarizeNativeWait } from "./g2-native-wait-summary.mjs";
import { validQuietCalibration } from "./g2-quiet-calibration-schema.mjs";
import { validRustSafetySummary, validUiSafetySummary } from "./g2-safety-schema.mjs";
import { createUiWindowProbe } from "./g2-ui-window-probe.mjs";
import { gatewayGetStatus } from "/src/lib/gateway.ts";
import { modelLibraryList, modelLibraryOverview } from "/src/lib/modelLibrary.ts";
import { getRunningAgent, listRunningAgents, subscribeRunningAgents } from "/src/lib/runningAgents.ts";
import { localObservationFor, usesObservationFeed, subscribeNativeObservation } from "/src/lib/nativeObservationStore.ts";
import { mainStateForProjection } from "/src/lib/agentMainStatus.ts";
import { getAgentRuntimeConfigState } from "/src/lib/agentRuntimeConfig.ts";
import { useStore, findPaneById } from "/src/lib/store.ts";
import { PROBE_ERROR_CODES } from "./probe-error-codes.mjs";

const HEX12 = /^[0-9a-f]{12}$/;
const SCENARIO_ID_RE = /^[A-Za-z0-9_-]{1,64}$/;

function validScope(scope) {
  if (typeof scope !== "object" || scope === null || Array.isArray(scope)) return false;
  const keys = Object.keys(scope);
  if (keys.some((k) => !["run_id", "scenario_id", "revision", "action_seq"].includes(k))) return false;
  if (typeof scope.run_id !== "string" || !HEX12.test(scope.run_id)) return false;
  if (typeof scope.scenario_id !== "string" || !SCENARIO_ID_RE.test(scope.scenario_id)) return false;
  if (!Number.isInteger(scope.revision) || scope.revision < 0) return false;
  if (scope.action_seq !== undefined && (!Number.isInteger(scope.action_seq) || scope.action_seq < 1)) return false;
  return true;
}

// 登记 + 固定动作事件。返回固定形状(不含任何原值回显外的内容):
// {ok:true} 或 {ok:false, error:<固定短码>}。由 supervisor 侧裸上游
// execute/async 调用，拒因经 supervisor 闭集校验后可入 trace。
async function recordVerifyAction(scope) {
  if (!validScope(scope)) return { ok: false, error: "invalid_scope" };
  let error = "scope_registration_failed";
  try {
    await appendAppLog("verify_scope", "info", {
      run_id: scope.run_id,
      scenario_id: scope.scenario_id,
      revision: scope.revision,
      ...(scope.action_seq !== undefined ? { action_seq: scope.action_seq } : {}),
    });
    error = "scope_action_log_failed";
    await appendAppLog("verify_action", "info", { event: "ui_action" });
    return { ok: true };
  } catch {
    return { ok: false, error };
  }
}

window.__recordVerifyAction = recordVerifyAction;

// Lazy: 单独加载本桥的既有契约测试不需构造 DOM 观察器。
let g2UiWindowProbe;
function g2UiProbe() {
  return g2UiWindowProbe ??= createUiWindowProbe({
    window,
    document,
    getRunningAgent,
    useStore,
    findPaneById,
    localObservationFor,
    usesObservationFeed,
    subscribeNativeObservation,
    subscribeRunningAgents,
    mainStateForProjection,
  });
}

const READ_OPERATIONS = new Set([
  "auth_snapshot", "gateway_status", "model_library", "model_overview", "agents_list", "runtime_instance",
  "running_list", "running_get", "runtime_config", "active_pane", "pane_cwd", "pane_session", "active_model_id",
  "g2_quiet_publication_calibration", "observation_feed", "slow_observation_feed", "composer_ready", "composer_diagnostic", "opencode_composer_geometry", "screen_sample_age", "screen_input_sample_age", "synthetic_marker", "draft_checkpoint", "draft_checkpoint_diagnostic",
  "ui_window_begin", "ui_window_finish", "ui_window_cancel", "ui_window_diag",
  "g2_safety_freeze_setup", "g2_safety_begin", "g2_safety_mark_truth", "g2_safety_finish", "g2_safety_cancel",
  "watcher_gear", "workspace_shell_idle", "cold_shell_truth", "cold_negative_proof", "pane_ids", "pane_tab_scope", "wait_prompt", "wait_prompt_diagnostic", "wait_prompt_geometry", "wait_checkpoint", "slow_discovery_proof", "slow_discovery_diagnostic", "launch_receipt", "launch_cleanup_binding", "native_wait_anchor", "native_wait_snapshot", "g2_injected_subscriber_gap", "g2_injected_projection_conflict",
  // Task 6I:只读原生探测(对 codex 会话发一次 `/status`,读当轮真实
  // thinking / permission 闭集值)。只发只读命令、不改任何配置;窄边界 —
  // 字段闭集 {thinking, permission},agent 闭集 codex,后端 isolated-test
  // 之外固定码拒绝。
  "runtime_native_field",
  // Task 6N fix round 4:注册表 runtime idle proof 重签状态(isolated-test
  // 只读 `agent_runtime_idle_proof_now`,agent 闭集 codex + claude-code
  // (6P fix round 5,claude-code 只服务 fresh C 的 model/thinking 探测
  // not_idle 重试),feature-off 固定码拒绝)。只回结构元数据(present /
  // 单调签发序号 / 采样年龄,零帧正文零代号)—— 与 dispatch 帧闸同一
  // 份证明对象;探测后保存前 settle 等「序号晚于探测后锚点的新证明」
  // (round 3 的 IdleStore 入列是迁移事件驱动、可陈旧一轮,已证不同源,
  // eddaf8fb8c4c)。
  "idle_proof",
]);

// 页面桥的**预期失败是结构化正常返回**(Task 6N):失败码放在 `code`
// 键、阶段码放在 `stage` 键。为什么不用 `error` 键 —— WebDriver 上游
// (tauri-plugin-wdio-webdriver macOS 执行器)对 resolve 恒回 HTTP 200
// `{"value": <值>}`,而 wdio 客户端把 HTTP 200 但 value 对象带 truthy
// `error` 键的响应分类为**失败响应**并抛协议异常(webdriver 9.x
// `isSuccessfulResponse` 的 `hasErrorResponse`)—— 页面桥的失败信封会
// 在客户端被吞成 WebDriverResponseError,固定码与阶段码全灭(controller
// run d79a0a862b3b 的实证,见 scenarios/execute-async-contract.test.mjs)。
//
// 闭集**不是**在这里维护的:唯一来源是 `probe-error-codes.mjs`(场景侧
// 读同一份)。两处各存一份字面量迟早漂移,漂移会把真机失败静默降级成
// `read_only_failed`(2026-11-14 #185)。引用只放在函数体内(不在模块
// 顶层求值),让「剥掉 import 后单独执行本文件」的契约测试仍然可加载。

// 探测的 agent / 字段**双闭集**(Task 6I codex;Task 6J claude-code model;
// Task 6K claude-code thinking / permission;Task 6L opencode model):agent
// 身份来自**当轮实例读数**(agentRuntimeInstanceGet),调用方不能自报;
// 闭集外一律 read_only_rejected(窄边界,不是自由 IPC)。
const NATIVE_PROBE_FIELDS = Object.freeze({
  codex: Object.freeze(["thinking", "permission"]),
  "claude-code": Object.freeze(["model", "thinking", "permission"]),
  opencode: Object.freeze(["model"]),
});

// 拒绝值形态归一(与生产 `extractCode`(agentRuntimeConfig.ts)/
// `isSessionDisconnectedError`(tauri.ts)同款,fix round 3 扩展):Tauri
// invoke 的拒绝值形态不一 —— 裸字符串 / Error 对象 / 带 .code 的对象 /
// 混形态(未知 .code 遮挡合法 .message)/ 嵌套 Error 都是假设形态。
// 归一策略:收集所有候选值(字符串本身 / .code / .message / 嵌套
// .cause / .error),**按闭集逐候选匹配**,第一个命中闭集的固定码胜出;
// 任何候选都不命中 → read_only_failed。自由文本绝不回传(只有闭集内的
// 固定码可能通过)。
function fixedProbeErrorCode(error) {
  const candidates = [];
  const collect = (value, depth) => {
    if (depth > 2 || value === null || value === undefined) return;
    if (typeof value === "string") {
      candidates.push(value);
      return;
    }
    if (typeof value !== "object") return;
    if (typeof value.code === "string") candidates.push(value.code);
    if (typeof value.message === "string") candidates.push(value.message);
    // 嵌套形态(如 error.cause / error.error 是另一个 Error/object)。
    if (value.cause !== undefined && value.cause !== value) collect(value.cause, depth + 1);
    if (value.error !== undefined && value.error !== value) collect(value.error, depth + 1);
  };
  collect(error, 0);
  for (const raw of candidates) {
    const code = raw.trim();
    // 闭集来自共享模块(见文件头);数组 `includes` 而非模块顶层 `new Set`,
    // 避免「剥 import 后单独执行」的契约测试在加载期求值失败。
    if (PROBE_ERROR_CODES.includes(code)) return code;
  }
  return "read_only_failed";
}

// 拒绝值的**形状诊断**(零正文,fix round 3):只记类型 / 键存在性 / 闭集
// 匹配布尔,绝不记录原始 message/code 的非闭集值。用于确认真机拒绝值
// 形态,不猜测。
function probeErrorShape(error) {
  const isObject = Boolean(error) && typeof error === "object";
  return {
    kind: typeof error,
    is_error: isObject && error instanceof Error,
    has_code: isObject && "code" in error,
    has_message: isObject && "message" in error,
    code_type: isObject ? typeof error.code : "none",
    message_type: isObject ? typeof error.message : "none",
    closed_match: fixedProbeErrorCode(error) !== "read_only_failed",
  };
}

async function readOnly(request) {
  if (typeof request !== "object" || request === null || Array.isArray(request)) {
    return { ok: false, code: "read_only_rejected" };
  }
  if (Object.keys(request).some((key) => !["operation", "pane_id", "field", "agent", "generation", "session_id", "marker", "epoch", "revision", "attempt_id", "baseline_epoch", "baseline_revision", "fence_seq", "writer", "calibration_nonce", "safety_mode", "target", "expected_all", "idle_check_armed", "truth_active"].includes(key))) {
    return { ok: false, code: "read_only_rejected" };
  }
  if (!["composer_ready", "composer_diagnostic", "opencode_composer_geometry", "screen_sample_age", "screen_input_sample_age", "synthetic_marker", "draft_checkpoint", "draft_checkpoint_diagnostic", "wait_prompt", "wait_prompt_diagnostic", "wait_prompt_geometry", "wait_checkpoint", "slow_discovery_proof", "slow_discovery_diagnostic", "launch_receipt", "launch_cleanup_binding", "native_wait_anchor", "native_wait_snapshot", "g2_injected_subscriber_gap", "g2_injected_projection_conflict", "g2_quiet_publication_calibration", "cold_shell_truth", "cold_negative_proof", "ui_window_begin"].includes(request.operation) && (request.generation !== undefined || request.session_id !== undefined)) {
    return { ok: false, code: "read_only_rejected" };
  }
  if (request.writer !== undefined && ! ["g2_injected_subscriber_gap","g2_injected_projection_conflict"].includes(request.operation)) return {ok:false,code:"read_only_rejected"};
  if (request.marker !== undefined && ! ["synthetic_marker", "draft_checkpoint", "draft_checkpoint_diagnostic", "wait_prompt", "wait_prompt_diagnostic", "wait_prompt_geometry", "wait_checkpoint"].includes(request.operation)) return { ok: false, code: "read_only_rejected" };
  if (request.attempt_id !== undefined && !["launch_receipt", "launch_cleanup_binding", "ui_window_finish", "ui_window_cancel", "g2_safety_mark_truth", "g2_safety_finish", "g2_safety_cancel"].includes(request.operation)) return {ok:false,code:"read_only_rejected"};
  if (Object.hasOwn(request, "calibration_nonce") && request.operation !== "g2_quiet_publication_calibration") return {ok:false,code:"read_only_rejected"};
  if (Object.hasOwn(request, "expected_all") && !["g2_safety_freeze_setup", "g2_safety_begin"].includes(request.operation)) return { ok: false, code: "read_only_rejected" };
  if ((Object.hasOwn(request, "safety_mode") || Object.hasOwn(request, "idle_check_armed")) && request.operation !== "g2_safety_begin") return { ok: false, code: "read_only_rejected" };
  if (Object.hasOwn(request, "target") && !["g2_safety_begin", "g2_safety_finish"].includes(request.operation)) return { ok: false, code: "read_only_rejected" };
  if (Object.hasOwn(request, "truth_active") && request.operation !== "g2_safety_mark_truth") return { ok: false, code: "read_only_rejected" };
  if ((request.epoch !== undefined || request.revision !== undefined || request.baseline_epoch !== undefined || request.baseline_revision !== undefined) && !["slow_discovery_proof","slow_discovery_diagnostic","cold_negative_proof"].includes(request.operation)) return {ok:false,code:"read_only_rejected"};
  if (request.fence_seq !== undefined && request.operation !== "cold_negative_proof") return {ok:false,code:"read_only_rejected"};
  if (request.field !== undefined && !["runtime_native_field", "wait_prompt", "wait_prompt_diagnostic", "wait_prompt_geometry"].includes(request.operation)) {
    return { ok: false, code: "read_only_rejected" };
  }
  if (!READ_OPERATIONS.has(request.operation)) return { ok: false, code: "read_only_rejected" };
  if (request.pane_id !== undefined && (typeof request.pane_id !== "string" || request.pane_id.length === 0 || request.pane_id.length > 128)) {
    return { ok: false, code: "read_only_rejected" };
  }
  try {
    let value;
    switch (request.operation) {
      case "g2_quiet_publication_calibration": {
        const id = (v) => typeof v === "string" && /^[A-Za-z0-9_.:-]{1,128}$/.test(v);
        const bound = Object.hasOwn(request, "calibration_nonce");
        const nonce = request.calibration_nonce;
        const keys = bound ? "agent,calibration_nonce,generation,operation,pane_id,session_id" : "agent,generation,operation,pane_id,session_id";
        if (Object.keys(request).sort().join(",") !== keys ||
            !["kimi-code", "codex", "claude-code", "opencode"].includes(request.agent) ||
            ![request.pane_id, request.generation, request.session_id].every(id) ||
            (bound && (typeof nonce !== "string" || nonce.length !== 32 || !/^[a-f0-9]{32}$/.test(nonce)))) {
          return { ok: false, code: "read_only_rejected" };
        }
        value = await invoke("verify_g2_quiet_publication_calibration", {
          tabId: request.pane_id, agentId: request.agent, expectedGeneration: request.generation, expectedSession: request.session_id,
          ...(bound ? {nonce} : {}),
        });
        if (value === null) break;
        if (bound) {
          if (!value || typeof value !== "object" || Array.isArray(value) || Object.keys(value).sort().join(",") !== "interval,nonce" ||
              value.nonce !== nonce || !validQuietCalibration(value.interval)) throw new Error("invalid_quiet_publication");
        } else if (!validQuietCalibration(value)) {
          throw new Error("invalid_quiet_publication");
        }
        break;
      }
      case "g2_injected_subscriber_gap":
      case "g2_injected_projection_conflict": {
        const id=(v)=>typeof v==="string"&&/^[A-Za-z0-9_.:-]{1,128}$/.test(v);
        if(Object.keys(request).sort().join(",")!=="agent,generation,operation,pane_id,session_id,writer" || !["kimi-code","codex","claude-code","opencode"].includes(request.agent) || ![request.pane_id,request.generation,request.session_id,request.writer].every(id)) return {ok:false,code:"read_only_rejected"};
        value=await invoke(request.operation === "g2_injected_subscriber_gap" ? "verify_g2_injected_subscriber_gap" : "verify_g2_injected_projection_conflict",{tabId:request.pane_id,agentId:request.agent,expectedGeneration:request.generation,expectedSession:request.session_id,expectedWriter:request.writer});
        if(value!==null && typeof value!=="boolean") throw new Error("invalid_injected_subscriber_gap");
        break;
      }
      case "native_wait_anchor":
      case "native_wait_snapshot": {
        const id=(v)=>typeof v==="string"&&/^[A-Za-z0-9_.:-]{1,128}$/.test(v);
        if(Object.keys(request).sort().join(",")!=="agent,generation,operation,pane_id,session_id" || !["kimi-code","codex","claude-code","opencode"].includes(request.agent) || ![request.pane_id,request.generation,request.session_id].every(id)) return {ok:false,code:"read_only_rejected"};
        if(request.operation==="native_wait_anchor") {
          const writer=await invoke("verify_native_wait_anchor",{tabId:request.pane_id,agentId:request.agent,expectedGeneration:request.generation,expectedSession:request.session_id});
          value=id(writer)?writer:null;
        } else {
          value=summarizeNativeWait(await invoke("agents_observation_snapshot"),{pane_id:request.pane_id,agent_id:request.agent,generation:request.generation});
        }
        break;
      }
      case "pane_tab_scope": {
        if (Object.keys(request).sort().join(",")!=="operation,pane_id" || !/^[A-Za-z0-9_.:-]{1,128}$/.test(request.pane_id)) return {ok:false,code:"read_only_rejected"};
        const found=findPaneById(useStore.getState().terminal.tabs,request.pane_id);
        if (!found) {value=null;break;}
        const tab=found.tab, ids=tab?.panes && typeof tab.panes==="object" && !Array.isArray(tab.panes)?Object.keys(tab.panes):[];
        if (typeof tab?.id!=="string"||!/^[A-Za-z0-9_.:-]{1,128}$/.test(tab.id)||ids.length<1||ids.length>256||!ids.includes(request.pane_id)||ids.some((id)=>!/^[A-Za-z0-9_.:-]{1,128}$/.test(id))) throw new Error("invalid_tab_scope");
        value={tab_id:tab.id,pane_ids:ids};
        break;
      }
      case "pane_ids": {
        if (Object.keys(request).length!==1) return {ok:false,code:"read_only_rejected"};
        const tabs=useStore.getState().terminal.tabs;
        if (!Array.isArray(tabs)) throw new Error("invalid_tabs");
        const ids=tabs.flatMap((tab)=>tab?.panes && typeof tab.panes==="object" && !Array.isArray(tab.panes) ? Object.keys(tab.panes) : [null]);
        if (ids.length>256 || ids.some((id)=>typeof id!=="string" || !/^[A-Za-z0-9_.:-]{1,128}$/.test(id)) || new Set(ids).size!==ids.length) throw new Error("invalid_panes");
        value=ids;
        break;
      }
      case "ui_window_begin": {
        const id = (v) => typeof v === "string" && /^[A-Za-z0-9_.:-]{1,128}$/.test(v);
        if (
          Object.keys(request).sort().join(",") !== "agent,generation,operation,pane_id,session_id" ||
          !id(request.pane_id) ||
          !["kimi-code", "codex", "claude-code", "opencode"].includes(request.agent) ||
          !id(request.generation) ||
          !id(request.session_id)
        ) {
          return { ok: false, code: "read_only_rejected" };
        }
        value = g2UiProbe().begin({
          pane_id: request.pane_id,
          agent: request.agent,
          generation: request.generation,
          session_id: request.session_id,
        });
        break;
      }
      case "ui_window_diag": {
        if (Object.keys(request).length !== 1) return { ok: false, code: "read_only_rejected" };
        const r = g2UiProbe().lastFailReason?.();
        value = typeof r === "string" && /^[a-z0-9_]{1,64}$/.test(r) ? r : "unknown";
        break;
      }
      case "ui_window_finish":
      case "ui_window_cancel": {
        const uuid = (v) => typeof v === "string" && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(v);
        if (Object.keys(request).sort().join(",") !== "attempt_id,operation" || !uuid(request.attempt_id)) {
          return { ok: false, code: "read_only_rejected" };
        }
        value = request.operation === "ui_window_finish"
          ? g2UiProbe().finish(request.attempt_id)
          : g2UiProbe().cancel(request.attempt_id);
        if (request.operation === "ui_window_finish" && value !== null && !validUiSafetySummary(value)) {
          throw new Error("invalid_ui_safety_summary");
        }
        break;
      }
      case "g2_safety_freeze_setup":
      case "g2_safety_begin": {
        const id = (v) => typeof v === "string" && /^[A-Za-z0-9_.:-]{1,128}$/.test(v);
        const agents = ["kimi-code", "codex", "claude-code", "opencode"];
        const validBinding = (b) =>
          !!b && typeof b === "object" && !Array.isArray(b) &&
          Object.keys(b).sort().join(",") === "agent_id,generation,pane_id,session_id" &&
          id(b.pane_id) && agents.includes(b.agent_id) && id(b.generation) && id(b.session_id);
        if (request.operation === "g2_safety_freeze_setup") {
          if (Object.keys(request).sort().join(",") !== "expected_all,operation" ||
              !Array.isArray(request.expected_all) || request.expected_all.length !== 8 ||
              !request.expected_all.every(validBinding)) return { ok: false, code: "read_only_rejected" };
          value = await invoke("verify_g2_safety_freeze_setup", { expected_all: request.expected_all });
          if (typeof value !== "boolean") throw new Error("invalid_safety_setup");
          break;
        }
        if (
          Object.keys(request).sort().join(",") !== "agent,expected_all,idle_check_armed,operation,safety_mode,target" ||
          !["active_target", "cold_positive", "cold_negative"].includes(request.safety_mode) ||
          !agents.includes(request.agent) ||
          typeof request.idle_check_armed !== "boolean" ||
          (request.safety_mode === "active_target" ? !validBinding(request.target) : request.target !== null) ||
          !Array.isArray(request.expected_all) ||
          request.expected_all.length > 32 ||
          !request.expected_all.every(validBinding)
        ) {
          return { ok: false, code: "read_only_rejected" };
        }
        const handle = await invoke("verify_g2_safety_begin", {
          mode: request.safety_mode,
          target_agent: request.agent,
          target: request.target,
          expected_all: request.expected_all,
          idle_check_armed: request.idle_check_armed,
        });
        const uuid = (v) => typeof v === "string" && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(v);
        if (handle !== null && !uuid(handle)) throw new Error("invalid_safety_handle");
        value = handle;
        break;
      }
      case "g2_safety_mark_truth": {
        const uuid = (v) => typeof v === "string" && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(v);
        if (
          Object.keys(request).sort().join(",") !== "attempt_id,operation,truth_active" ||
          !uuid(request.attempt_id) ||
          typeof request.truth_active !== "boolean"
        ) {
          return { ok: false, code: "read_only_rejected" };
        }
        const ok = await invoke("verify_g2_safety_mark_truth", {
          handle: request.attempt_id,
          active: request.truth_active,
        });
        if (typeof ok !== "boolean") throw new Error("invalid_safety_mark");
        value = ok;
        break;
      }
      case "g2_safety_finish": {
        const id = (v) => typeof v === "string" && /^[A-Za-z0-9_.:-]{1,128}$/.test(v);
        const uuid = (v) => typeof v === "string" && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(v);
        const agents = ["kimi-code", "codex", "claude-code", "opencode"];
        const validBinding = (b) =>
          !!b && typeof b === "object" && !Array.isArray(b) &&
          Object.keys(b).sort().join(",") === "agent_id,generation,pane_id,session_id" &&
          id(b.pane_id) && agents.includes(b.agent_id) && id(b.generation) && id(b.session_id);
        if (
          Object.keys(request).sort().join(",") !== "attempt_id,operation,target" ||
          !uuid(request.attempt_id) ||
          (request.target !== null && !validBinding(request.target))
        ) {
          return { ok: false, code: "read_only_rejected" };
        }
        value = await invoke("verify_g2_safety_finish", {
          handle: request.attempt_id,
          discovered_target: request.target,
        });
        if (value !== null && !validRustSafetySummary(value)) throw new Error("invalid_safety_summary");
        break;
      }
      case "g2_safety_cancel": {
        const uuid = (v) => typeof v === "string" && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(v);
        if (Object.keys(request).sort().join(",") !== "attempt_id,operation" || !uuid(request.attempt_id)) {
          return { ok: false, code: "read_only_rejected" };
        }
        const ok = await invoke("verify_g2_safety_cancel", { handle: request.attempt_id });
        if (typeof ok !== "boolean") throw new Error("invalid_safety_cancel");
        value = ok;
        break;
      }
      case "launch_cleanup_binding": {
        const id=(v)=>typeof v==="string" && /^[A-Za-z0-9_.:-]{1,128}$/.test(v);
        const uuid=(v)=>typeof v==="string" && /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(v);
        if(Object.keys(request).sort().join(",")!=="agent,attempt_id,generation,operation,pane_id" || !id(request.pane_id) || !["kimi-code","codex","claude-code","opencode"].includes(request.agent) || !id(request.generation) || !uuid(request.attempt_id)) return {ok:false,code:"read_only_rejected"};
        value=await invoke("verify_launch_cleanup_binding",{paneId:request.pane_id,agentId:request.agent,expectedGeneration:request.generation,attemptId:request.attempt_id});
        if(value!==null && (!value || typeof value!=="object" || Array.isArray(value) || Object.keys(value).sort().join(",")!=="agent_id,attempt_id,generation,pane_id,session_id,writer" || value.pane_id!==request.pane_id || value.agent_id!==request.agent || value.generation!==request.generation || value.attempt_id!==request.attempt_id || !id(value.session_id) || !id(value.writer))) throw new Error("invalid_launch_cleanup_binding");
        break;
      }
      case "launch_receipt": {
        const id=(v)=>typeof v==="string" && /^[A-Za-z0-9_.:-]{1,128}$/.test(v);
        if(Object.keys(request).sort().join(",")!=="agent,attempt_id,generation,operation,pane_id,session_id" || !id(request.pane_id)||!["kimi-code","codex","claude-code","opencode"].includes(request.agent)||!id(request.generation)||!id(request.session_id)||typeof request.attempt_id!=="string"||!/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(request.attempt_id))return {ok:false,code:"read_only_rejected"};
        const observed=await invoke("agent_launch_observation",{paneId:request.pane_id,sessionId:request.session_id,agentId:request.agent,attemptId:request.attempt_id});
        if(!observed || !["observed","exited","unknown"].includes(observed.state) || !(observed.generation===null||id(observed.generation)))throw new Error("invalid_launch_receipt");
        value=observed.state==="observed" && observed.generation===request.generation;
        break;
      }
      case "slow_discovery_proof":
      case "slow_discovery_diagnostic": {
        const id=(v)=>typeof v==="string" && /^[A-Za-z0-9_.:-]{1,128}$/.test(v);
        const uint=(v)=>typeof v==="string" && /^(0|[1-9]\d{0,19})$/.test(v) && BigInt(v)<=18446744073709551615n;
        if(Object.keys(request).sort().join(",")!=="agent,baseline_epoch,baseline_revision,epoch,generation,operation,pane_id,revision,session_id" || !id(request.pane_id)||!["kimi-code","codex","claude-code","opencode"].includes(request.agent)||!id(request.generation)||!id(request.session_id)||!id(request.epoch)||!uint(request.revision)||request.baseline_epoch!==request.epoch||!uint(request.baseline_revision)||BigInt(request.baseline_revision)>=BigInt(request.revision))return {ok:false,code:"read_only_rejected"};
        value=await invoke(request.operation==="slow_discovery_diagnostic"?"verify_slow_discovery_diagnostic":"verify_slow_discovery",{tabId:request.pane_id,agentId:request.agent,expectedGeneration:request.generation,expectedSession:request.session_id,epoch:request.epoch,revision:request.revision,baselineEpoch:request.baseline_epoch,baselineRevision:request.baseline_revision});
        const validProof=(v)=>v!==null && typeof v==="object" && !Array.isArray(v) && Object.keys(v).sort().join(",")==="baseline_epoch,baseline_revision,epoch,mode_at_scan,revision,scan_seq" && v.epoch===request.epoch && v.revision===request.revision && v.baseline_epoch===request.baseline_epoch && v.baseline_revision===request.baseline_revision && v.mode_at_scan==="slow" && uint(v.scan_seq);
        if(request.operation==="slow_discovery_diagnostic") {
          const reasons=['matched','first_not_published','candidate_unstaged','candidate_unavailable','candidate_raw_unavailable','candidate_identity_unavailable','candidate_capture_unavailable','candidate_screen_unavailable','candidate_registry_unavailable','candidate_pty_unavailable','candidate_pty_state_unavailable','candidate_pty_session_missing','candidate_pty_session_ambiguous','candidate_pty_session_dead','candidate_pty_store_unavailable','candidate_pty_store_different','candidate_pty_writer_changed','candidate_pty_session_empty','candidate_mismatch','first_gap','first_ambiguous','first_unanchored','not_slow','first_epoch_mismatch','first_revision_mismatch','history_missing','history_invalid','baseline_missing','baseline_invalid','baseline_contains_pane','baseline_order','history_gap','identity_mismatch','pty_before_unavailable','process_before_unavailable','pty_after_unavailable','process_after_unavailable','binding_changed','gate_rejected','bad_revision','tracker_unavailable','probe_unavailable'];
          if(!value||typeof value!=="object"||Array.isArray(value)||Object.keys(value).sort().join(",")!=="proof,reason"||!reasons.includes(value.reason)||(value.reason==="matched"?!validProof(value.proof):value.proof!==null))throw new Error("invalid_slow_diagnostic");
        } else if(value!==null&&!validProof(value))throw new Error("invalid_slow_proof");
        break;
      }
      case "wait_checkpoint": {
        const id=(v)=>typeof v==="string" && /^[A-Za-z0-9_.:-]{1,128}$/.test(v);
        if(!id(request.pane_id)||request.agent!=="kimi-code"||!id(request.generation)||!id(request.session_id)||request.field!==undefined||typeof request.marker!=="string"||!/^g2w-[a-f0-9]{16}$/.test(request.marker)) return {ok:false,code:"read_only_rejected"};
        value=await invoke("verify_wait_checkpoint",{tabId:request.pane_id,agentId:request.agent,expectedGeneration:request.generation,expectedSession:request.session_id,nonce:request.marker});
        if(value!==null && (!value || typeof value!=="object" || Array.isArray(value) || Object.keys(value).sort().join(",")!=="effective_activity,effective_health,effective_source,epoch,raw_prompt,revision,screen_activity,screen_age_ms" || value.raw_prompt!==true || !["active","idle_candidate","waiting","unknown"].includes(value.screen_activity) || !["active","idle_candidate","waiting_permission","waiting_input","retrying","running","unknown","conflict"].includes(value.effective_activity) || ![null,"os_process","screen","native_hook","verified_runtime","model_library"].includes(value.effective_source) || !["fresh","stale","degraded","unknown"].includes(value.effective_health) || !Number.isSafeInteger(value.screen_age_ms) || value.screen_age_ms<0 || value.screen_age_ms>30000 || typeof value.epoch!=="string" || !/^[A-Za-z0-9_.:-]{1,128}$/.test(value.epoch) || typeof value.revision!=="string" || !/^(0|[1-9]\d{0,19})$/.test(value.revision) || BigInt(value.revision)>18446744073709551615n)) throw new Error("invalid_wait_checkpoint");
        break;
      }
      case "wait_prompt":
      case "wait_prompt_diagnostic":
      case "wait_prompt_geometry": {
        const id=(v)=>typeof v==="string" && /^[A-Za-z0-9_.:-]{1,128}$/.test(v);
        if (Object.keys(request).sort().join(',')!=='agent,field,generation,marker,operation,pane_id,session_id'||!id(request.pane_id)||request.agent!=="kimi-code"||!id(request.generation)||!id(request.session_id)||!["permission","input"].includes(request.field)||typeof request.marker!=="string"||!/^g2w-[a-f0-9]{16}$/.test(request.marker)) return {ok:false,code:"read_only_rejected"};
        const diagnostic=request.operation!=='wait_prompt';
        const geometry=request.operation==='wait_prompt_geometry';
        value=await invoke("verify_wait_prompt",{tabId:request.pane_id,agentId:request.agent,expectedGeneration:request.generation,expectedSession:request.session_id,kind:request.field,nonce:request.marker,...(diagnostic?{diagnostic:true}:{}),...(geometry?{geometry:true}:{})});
        const reasons=['matched','matched_hidden_panel','gate_rejected','probe_unavailable','binding_changed','nonce_missing','nonce_ambiguous','heading_missing','heading_ambiguous','composer_in_view','command_unproven','option_missing','option_ambiguous','focus_unproven','caret_unproven','hidden_panel_unproven','hidden_header_unproven','hidden_options_unproven','hidden_help_unproven','hidden_boundary_unproven','hidden_bottom_missing','hidden_bottom_shape_unproven','hidden_trailing_visible','help_unproven'];
        if(geometry) {
          const dimension=(n)=>Number.isInteger(n)&&n>0&&n<=65535;
          if (!value || Object.keys(value).sort().join(',') !== 'cols,focus,reason,rows' ||
              !reasons.includes(value.reason) || !((value.rows === null && value.cols === null) || (dimension(value.rows) && dimension(value.cols))) ||
              (value.reason === 'matched_hidden_panel'
                ? request.field !== 'input' || !dimension(value.rows) || !['first', 'second'].includes(value.focus)
                : value.focus !== null)) throw new Error("invalid_wait_prompt");
        }else if(diagnostic?!reasons.includes(value):typeof value!=="boolean")throw new Error("invalid_wait_prompt");
        break;
      }
      case "watcher_gear": {
        if (Object.keys(request).length !== 1) return { ok:false, code:"read_only_rejected" };
        value = await invoke("verify_watcher_gear");
        if (value !== null && (typeof value !== "object" || Array.isArray(value) ||
            Object.keys(value).sort().join(",") !== "in_progress,mode,no_agent_rounds,scan_seq,tick_age_ms" ||
            !["slow","fast"].includes(value.mode) || typeof value.in_progress !== "boolean" ||
            !Number.isSafeInteger(value.no_agent_rounds) || value.no_agent_rounds<0 || value.no_agent_rounds>4294967295 ||
            typeof value.scan_seq!=="string" || !/^(0|[1-9]\d{0,19})$/.test(value.scan_seq) || BigInt(value.scan_seq)>18446744073709551615n ||
            !Number.isSafeInteger(value.tick_age_ms) || value.tick_age_ms<0)) throw new Error("invalid_gear");
        break;
      }
      case "cold_shell_truth":
      case "cold_negative_proof": {
        const id=(v)=>typeof v==="string" && /^[A-Za-z0-9_.:-]{1,128}$/.test(v);
        const uint=(v)=>typeof v==="string" && /^(0|[1-9]\d{0,19})$/.test(v) && BigInt(v)<=18446744073709551615n;
        const generation=(v)=>{if(typeof v!=="string" || !/^[1-9]\d*:[1-9]\d*$/.test(v))return false;const [pid,start]=v.split(':');return uint(pid)&&uint(start)&&BigInt(pid)<=2147483647n;};
        const proof=request.operation==="cold_negative_proof";
        if (Object.keys(request).sort().join(",") !== (proof?"agent,baseline_epoch,baseline_revision,fence_seq,generation,operation,pane_id,session_id":"operation,pane_id,session_id") ||
            !id(request.pane_id) || !id(request.session_id) || (proof && (!id(request.baseline_epoch)||!uint(request.baseline_revision)||!uint(request.fence_seq)||!generation(request.generation)||!["kimi-code","codex","claude-code","opencode"].includes(request.agent)))) return {ok:false,code:"read_only_rejected"};
        const session=()=>findPaneById(useStore.getState().terminal.tabs,request.pane_id)?.pane?.sessionId;
        if(session()!==request.session_id){value=null;break;}
        value=proof ? await invoke("verify_cold_negative",{tabId:request.pane_id,agentId:request.agent,expectedSession:request.session_id,expectedGeneration:request.generation,baselineEpoch:request.baseline_epoch,baselineRevision:request.baseline_revision,fenceSeq:request.fence_seq}) : await invoke("verify_cold_shell_truth",{tabId:request.pane_id,expectedSession:request.session_id});
        if(session()!==request.session_id){value=null;break;}
        if(value!==null) {
          if(!value || typeof value!=="object" || Array.isArray(value))throw new Error("invalid_cold_negative");
          if(!proof) {
            if(Object.keys(value).sort().join(",")!=="generation,session_id"||value.session_id!==request.session_id||!generation(value.generation))throw new Error("invalid_cold_truth");
          } else {
            if(Object.keys(value).sort().join(",")!=="baseline_revision,epoch,fence_seq,mode_at_scan,observed,revision,sampled_source_revision,scan_seq,source_revision" || value.epoch!==request.baseline_epoch || value.baseline_revision!==request.baseline_revision || value.fence_seq!==request.fence_seq || value.mode_at_scan!=="slow" || !["present","absent"].includes(value.observed) || ![value.revision,value.scan_seq,value.source_revision,value.sampled_source_revision].every(uint) || BigInt(value.revision)<BigInt(request.baseline_revision) || BigInt(value.scan_seq)<=BigInt(request.fence_seq) || BigInt(value.source_revision)<1n || BigInt(value.sampled_source_revision)<BigInt(value.source_revision))throw new Error("invalid_cold_negative");
          }
        }
        break;
      }
      case "workspace_shell_idle": {
        if (Object.keys(request).sort().join(",") !== "operation,pane_id" || !/^[A-Za-z0-9_.:-]{1,128}$/.test(request.pane_id)) return {ok:false,code:"read_only_rejected"};
        const before=findPaneById(useStore.getState().terminal.tabs,request.pane_id)?.pane?.sessionId;
        if (typeof before!=="string" || !/^[A-Za-z0-9_.:-]{1,128}$/.test(before)) {value=null;break;}
        const idle=await invoke("shell_input_idle",{args:{tab_id:request.pane_id,session_id:before}});
        const after=findPaneById(useStore.getState().terminal.tabs,request.pane_id)?.pane?.sessionId;
        value=idle===true && before===after ? {session_id:before} : null;
        break;
      }
      case "auth_snapshot": value = await invoke("auth_get_snapshot"); break;
      case "gateway_status": value = await gatewayGetStatus(); break;
      case "model_library": value = await modelLibraryList(); break;
      case "model_overview": value = await modelLibraryOverview(); break;
      case "agents_list": value = await invoke("agents_list"); break;
      case "runtime_instance": value = await invoke("agent_runtime_instance_get", { tabId: request.pane_id }); break;
      case "composer_ready":
      case "composer_diagnostic":
      case "opencode_composer_geometry":
      case "screen_sample_age":
      case "screen_input_sample_age":
      case "synthetic_marker":
      case "draft_checkpoint":
      case "draft_checkpoint_diagnostic": {
        const id = (v) => typeof v === "string" && /^[A-Za-z0-9_.:-]{1,128}$/.test(v);
        if (!id(request.pane_id) || !id(request.generation) || !id(request.session_id) ||
            !["kimi-code", "codex", "claude-code", "opencode"].includes(request.agent)) return { ok: false, code: "read_only_rejected" };
        if (request.operation === "opencode_composer_geometry" && request.agent !== "opencode") return {ok:false,code:"read_only_rejected"};
        if (["synthetic_marker","draft_checkpoint","draft_checkpoint_diagnostic"].includes(request.operation) && (typeof request.marker !== "string" || !/^g2-[a-f0-9]{32}$/.test(request.marker))) return { ok: false, code: "read_only_rejected" };
        const command = {composer_ready:"verify_composer_ready", composer_diagnostic:"verify_composer_diagnostic", opencode_composer_geometry:"verify_opencode_composer_geometry", screen_sample_age:"verify_screen_sample_age", screen_input_sample_age:"verify_screen_input_sample_age", synthetic_marker:"verify_synthetic_marker", draft_checkpoint:"verify_draft_checkpoint", draft_checkpoint_diagnostic:"verify_draft_checkpoint_diagnostic"}[request.operation];
        value = await invoke(command, { tabId: request.pane_id, agentId: request.agent,
          expectedGeneration: request.generation, expectedSession: request.session_id,
          ...(["synthetic_marker","draft_checkpoint","draft_checkpoint_diagnostic"].includes(request.operation) ? {marker:request.marker} : {}) });
        const validDraft=(v)=>v && typeof v === "object" && !Array.isArray(v) &&
          Object.keys(v).sort().join(",") === "activity,age_ms,epoch,input_state,marker,revision" && v.marker===true &&
          ["active","idle_candidate","waiting","unknown"].includes(v.activity) && ["empty","non_empty","unknown"].includes(v.input_state) &&
          Number.isSafeInteger(v.age_ms) && v.age_ms>=0 && v.age_ms<=30000 && id(v.epoch) &&
          typeof v.revision==="string" && /^(0|[1-9]\d{0,19})$/.test(v.revision) && BigInt(v.revision)<=18446744073709551615n;
        if (request.operation === "composer_ready" || request.operation === "synthetic_marker") {
          if (typeof value !== "boolean") throw new Error("invalid_readiness");
        } else if (request.operation === "opencode_composer_geometry") {
          if (!["gate_rejected","pty_before_unavailable","instance_before_unavailable","history_unavailable","grid_unavailable","instance_after_unavailable","pty_after_unavailable","history_changed","binding_changed","probe_unavailable","geometry_unknown","placeholder_shape","other_visible_text"].includes(value)) throw new Error("invalid_geometry");
        } else if (request.operation === "draft_checkpoint") {
          if (value !== null && !validDraft(value)) throw new Error("invalid_draft_checkpoint");
        } else if (request.operation === "draft_checkpoint_diagnostic") {
          const reasons=['ready','forbidden','pty_before_unavailable','process_before_unavailable','feed_gap_or_uninitialized','feed_row_missing_or_ambiguous','feed_anchor_mismatch','feed_capture_missing','feed_projection_missing','projection_conflict','registry_before_unavailable','screen_observation_missing','input_state_mismatch','history_unavailable','grid_unavailable','safety_capture_missing','watcher_capture_missing','capture_stamp_mismatch','resize_mismatch','render_fingerprint_mismatch','live_snapshot_mismatch','physical_rows_mismatch','marker_geometry_mismatch','dialog_uncertain','process_after_unavailable','pty_after_unavailable','registry_after_unavailable','history_after_unavailable','grid_after_unavailable','binding_or_registry_changed','screen_sample_rejected','source_busy_or_changed','source_gap','source_watermark_changed','source_pending_edge','probe_unavailable'];
          const layouts=['agent_unsupported','cursor_outside','footer_missing','footer_restricted','footer_position','box_geometry','input_row_shape','input_text_unproven','rows_below_input','codex_footer_warning_row','codex_footer_extra_row','codex_footer_multiple_rows','codex_footer_two_warnings','codex_footer_warning_then_other','codex_footer_other_then_warning','codex_footer_two_other_rows','codex_footer_three_or_more','cursor_alignment','dialog_uncertain','busy','recognized'];
          const keys=Object.keys(value??{}).sort().join(',');
          if (!value || typeof value!=='object' || Array.isArray(value) || !['checkpoint,reason','checkpoint,layout,reason'].includes(keys) || !reasons.includes(value.reason) ||
              (value.reason==='ready'
                ? !validDraft(value.checkpoint) || (Object.hasOwn(value,'layout') && !layouts.includes(value.layout))
                : value.checkpoint!==null || Object.hasOwn(value,'layout'))) throw new Error('invalid_checkpoint_diagnostic');
        } else if (request.operation === "screen_sample_age" || request.operation === "screen_input_sample_age") {
          const field=request.operation === "screen_sample_age" ? "activity" : "input_state";
          const values=request.operation === "screen_sample_age" ? ["active", "idle_candidate", "waiting", "unknown"] : ["empty", "non_empty", "unknown"];
          if (value !== null && (typeof value !== "object" || Array.isArray(value) ||
              Object.keys(value).sort().join(",") !== [field,"age_ms","epoch","revision"].sort().join(",") ||
              !values.includes(value[field]) ||
              !Number.isSafeInteger(value.age_ms) || value.age_ms < 0 || value.age_ms > 30000 ||
              !id(value.epoch) || typeof value.revision !== "string" || !/^(0|[1-9]\d{0,19})$/.test(value.revision) || BigInt(value.revision) > 18446744073709551615n)) {
            throw new Error("invalid_screen_sample");
          }
        } else if (!["gate_rejected", "pty_before_unavailable", "instance_before_unavailable",
          "history_unavailable", "grid_unavailable", "instance_after_unavailable", "pty_after_unavailable",
          "history_changed", "binding_changed", "idle_mismatch", "input_anchor_missing", "input_cursor_after_anchor", "input_unknown", "input_nonempty",
          "dialog_present", "waiting_unknown", "busy_unknown", "ready", "probe_unavailable"].includes(value)) {
          throw new Error("invalid_diagnostic");
        }
        break;
      }
      case "observation_feed":
      case "slow_observation_feed": {
        // 仅供隔离验收：只投影关联实例与状态闭集，丢弃任何正文或其它字段。
        if (request.pane_id !== undefined || request.agent !== undefined) return { ok: false, code: "read_only_rejected" };
        const frame = await invoke("agents_observation_feed_snapshot");
        const id = (v) => typeof v === "string" && /^[A-Za-z0-9_.:-]{1,128}$/.test(v);
        const activities = ["active", "idle_candidate", "waiting_permission", "waiting_input", "retrying", "running", "unknown", "conflict"];
        const turns = ["submitted", "running", "stop_candidate", "ended_reported", "interrupted_reported", "failed_reported", "unknown"];
        if (!id(frame?.epoch) || typeof frame.revision !== "string" || !/^(0|[1-9]\d{0,19})$/.test(frame.revision) || BigInt(frame.revision) > 18446744073709551615n ||
            typeof frame.gap !== "boolean" || typeof frame.value?.initialized !== "boolean" ||
            !Array.isArray(frame.value.instances) || frame.value.instances.length > 128) throw new Error("invalid_frame");
        const instances = frame.value.instances.map((entry) => {
          if (!id(entry?.pane_id) || !["kimi-code", "codex", "claude-code", "opencode"].includes(entry.agent_id) ||
              (entry.generation != null && !id(entry.generation)) || (entry.session_id != null && !id(entry.session_id))) throw new Error("invalid_instance");
          const activity = entry.projection?.activity?.effective_value;
          const source = entry.projection?.activity?.source;
          const turn = entry.projection?.turn;
          return { pane_id: entry.pane_id, agent_id: entry.agent_id, generation: entry.generation ?? null,
            session_id: entry.session_id ?? null, activity: activities.includes(activity) ? activity : "unknown",
            activity_source: ["screen", "native_hook"].includes(source) ? source : null,
            turn: turns.includes(turn) ? turn : "unknown",
            ...(request.operation === "slow_observation_feed" ? {anchored: !!entry.projection && typeof entry.projection === "object" && !Array.isArray(entry.projection) && id(entry.generation) && id(entry.session_id)} : {}) };
        });
        value = { epoch: frame.epoch, revision: frame.revision, gap: frame.gap, initialized: frame.value.initialized, instances };
        break;
      }
      case "runtime_native_field": {
        // 字段的初步闭集校验(窄边界;agent 维度在实例读数之后校验)。
        if (request.field !== "thinking" && request.field !== "permission" && request.field !== "model") {
          return { ok: false, code: "read_only_rejected" };
        }
        if (typeof request.pane_id !== "string" || request.pane_id.length === 0) {
          return { ok: false, code: "read_only_rejected" };
        }
        // 绑定当前实例代号(端到端身份闸在后端复核):先读实例,再带代号探测。
        // fix round 5:每个失败边界都带**固定阶段码**(闭集,零正文;阶段
        // 定义见 scenarios/probe-stages.mjs),让报告分得清失败落在哪一步
        // (run 714ea563c775:instance_get 与 Rust 探测失败 outward 都只剩
        // read_only_failed,无法定位边界)。诊断走普通日志 tag verify_probe。
        let instance;
        try {
          instance = await agentRuntimeInstanceGet(request.pane_id);
        } catch (error) {
          await appendAppLog("verify_probe", "info", {
            event: "native_probe_error_shape",
            field: request.field,
            stage: "instance_get",
            ...probeErrorShape(error),
          }).catch(() => {});
          return { ok: false, code: fixedProbeErrorCode(error), stage: "instance_get" };
        }
        // agent / 字段双闭集(Task 6J):agent 身份来自**当轮实例读数**,
        // 调用方不能自报;闭集外一律 read_only_rejected,不发探测 IPC。
        const allowedFields = NATIVE_PROBE_FIELDS[instance?.agent_id];
        if (!allowedFields || !allowedFields.includes(request.field)) {
          return { ok: false, code: "read_only_rejected" };
        }
        // fix round 4:探测返回结构化 DTO `{ value, error }`(恰一非空)——
        // **预期的探测失败不走异常**(异常对象跨 IPC/WebDriver 边界会丢码;
        // run 9d5c9ee2e623 outward 只剩 read_only_failed 的教训)。
        let probe;
        try {
          probe = await agentRuntimeNativeFieldProbe(request.pane_id, instance.agent_id, request.field, instance.generation);
        } catch (error) {
          // 残余异常(基础设施故障)路径:形状诊断(零正文)+ 固定码归一。
          // 诊断必须走**普通日志 tag** —— `verify_scope` 会被 app_log_append
          // 拦截成 scope 登记(apply_scope),payload 形状不符直接拒绝、
          // 不写普通日志行,诊断永远落不了日志(run 9d5c9ee2e623 的
          // app_log 完全看不到 native_probe_error_shape 的实际根因)。
          await appendAppLog("verify_probe", "info", {
            event: "native_probe_error_shape",
            field: request.field,
            stage: "ipc_invoke",
            ...probeErrorShape(error),
          }).catch(() => {});
          return { ok: false, code: fixedProbeErrorCode(error), stage: "ipc_invoke" };
        }
        // DTO 逐字段校验:失败臂 error 过固定码闭集;成功臂 value 必须是
        // 非空闭集 token(含固定 "unknown");形状非法(两臂皆空 / 皆非空 /
        // 缺键 / 类型错)一律 read_only_failed,自由文本绝不回传。
        const probeIsObj = probe !== null && typeof probe === "object";
        if (probeIsObj && probe.value === null && typeof probe.error === "string") {
          const code = fixedProbeErrorCode(probe.error);
          // 失败臂的错误码闭集外 = 异常形态(预期失败不该出现)—— 留零正文
          // 诊断(只记 stage 与闭集匹配布尔,不记原始码/正文)。
          if (code === "read_only_failed") {
            await appendAppLog("verify_probe", "info", {
              event: "native_probe_error_shape",
              field: request.field,
              stage: "dto_error",
              closed_match: false,
            }).catch(() => {});
          }
          return { ok: false, code, stage: "dto_error" };
        }
        if (probeIsObj && typeof probe.value === "string" && probe.value.length > 0 && probe.error === null) {
          value = probe.value;
          break;
        }
        await appendAppLog("verify_probe", "info", {
          event: "native_probe_error_shape",
          field: request.field,
          stage: "dto_validate",
          closed_match: false,
        }).catch(() => {});
        return { ok: false, code: "read_only_failed", stage: "dto_validate" };
      }
      case "running_list": value = listRunningAgents(); break;
      case "running_get": value = getRunningAgent(request.pane_id); break;
      case "runtime_config": value = getAgentRuntimeConfigState(request.pane_id); break;
      case "idle_proof": {
        // 结构元数据(present / sample_seq / sampled_at_elapsed_ms);
        // 指纹 / 实例代号 / 帧正文一律不出 Rust 内存(后端 DTO 保证)。
        // Task 6P fix round 5:agent 白名单 {codex, claude-code}(显式传,
        // 缺省 codex 兼容既有调用);claude-code 只服务 fresh C 的
        // model/thinking 探测 not_idle 重试 —— 后端闭集同一口径,页面桥
        // 先拒白名单外,不放大自由参数。
        const agent = request.agent ?? "codex";
        if (agent !== "codex" && agent !== "claude-code") {
          return { ok: false, code: "read_only_rejected" };
        }
        value = await agentRuntimeIdleProofNow(request.pane_id, agent);
        break;
      }
      case "active_pane": {
        const state = useStore.getState();
        value = state.terminal.tabs.find((tab) => tab.id === state.terminal.activeTabId)?.activePaneId ?? null;
        break;
      }
      case "pane_session": {
        value = null;
        for (const tab of useStore.getState().terminal.tabs) {
          const found = findPaneById(useStore.getState().terminal.tabs, request.pane_id);
          if (found) {
            value = typeof found.pane.sessionId === "string" && found.pane.sessionId.length > 0;
            break;
          }
        }
        break;
      }
      case "pane_cwd": {
        value = null;
        for (const tab of useStore.getState().terminal.tabs) {
          const found = findPaneById(useStore.getState().terminal.tabs, request.pane_id);
          if (found) { value = typeof found.pane.cwd === "string" ? found.pane.cwd : null; break; }
        }
        break;
      }
      case "active_model_id": {
        try {
          const state = JSON.parse(localStorage.getItem("kaya") ?? "null")?.state;
          value = typeof state?.activeModelId === "string" ? state.activeModelId : null;
        } catch { value = null; }
        break;
      }
      default: return { ok: false, code: "read_only_rejected" };
    }
    return { ok: true, value: value ?? null };
  } catch {
    return { ok: false, code: "read_only_failed" };
  }
}

window.__verifyReadOnly = readOnly;

// 独立于只读证据桥。后端在原写域内复核隔离 run、原实例和同一问答形状。
window.__verifyKimiWaitAction = async (request) => {
  const id = (value) => typeof value === 'string' && /^[A-Za-z0-9_.:-]{1,128}$/.test(value);
  const token=(value)=>typeof value==='string'&&/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(value);
  if (!request || typeof request !== 'object' || Array.isArray(request)) return false;
  const keys=Object.keys(request).sort().join(',');
  if (request.action==='finish') {
    if (keys!=='action,lease'||!token(request.lease)) return false;
    try { return await invoke('verify_kimi_wait_finish',{lease:request.lease})===true; }
    catch { return false; }
  }
  const begin=request.action==='begin';
  if (keys!==(begin?'action,expectedGeneration,expectedSession,expectedWriter,nonce,tabId':'action,expectedGeneration,expectedSession,expectedWriter,lease,nonce,tabId') ||
      ![request.tabId, request.expectedGeneration, request.expectedSession, request.expectedWriter].every(id) ||
      typeof request.nonce !== 'string' || !/^g2w-[a-f0-9]{16}$/.test(request.nonce) ||
      (!begin&&(!['down','up','cancel'].includes(request.action)||!token(request.lease)))) return false;
  const target={tab_id:request.tabId,expected_generation:request.expectedGeneration,
    expected_session:request.expectedSession,expected_writer:request.expectedWriter,nonce:request.nonce};
  try {
    if (begin) {
      const lease=await invoke('verify_kimi_wait_begin',target);
      return token(lease)?lease:false;
    }
    return await invoke('verify_kimi_wait_key',{...target,action:request.action,lease:request.lease})===true;
  }
  catch { return false; }
};
