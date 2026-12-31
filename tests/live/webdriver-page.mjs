import { createWdioSession } from "../../scripts/dev-verify-trace.mjs";
import { probeStageOf } from "./scenarios/probe-stages.mjs";

const testid = (id) => `[data-testid="${id}"]`;

async function readBridge(operation, paneId, field, agent, generation, sessionId, marker, epoch, revision, attemptId, baselineEpoch, baselineRevision, fenceSeq, writer) {
  return readRequest({
    operation,
    ...(paneId !== undefined ? { pane_id: paneId } : {}),
    ...(field !== undefined ? { field } : {}),
    ...(agent !== undefined ? { agent } : {}),
    ...(generation !== undefined ? { generation } : {}),
    ...(sessionId !== undefined ? { session_id: sessionId } : {}),
    ...(marker !== undefined ? { marker } : {}),
    ...(epoch !== undefined ? { epoch } : {}),
    ...(revision !== undefined ? { revision } : {}),
    ...(attemptId !== undefined ? { attempt_id: attemptId } : {}),
    ...(baselineEpoch !== undefined ? { baseline_epoch: baselineEpoch } : {}),
    ...(baselineRevision !== undefined ? { baseline_revision: baselineRevision } : {}),
    ...(fenceSeq !== undefined ? { fence_seq: fenceSeq } : {}),
    ...(writer !== undefined ? { writer } : {}),
  });
}

async function readRequest(request) {
  if (!ui.browser) throw new Error("read_only_bridge_unavailable");
  ui.markOperation(`read:${request.operation}`);
  // fix round 5:每个失败边界都带固定阶段码(闭集,零正文)—— 页面 catch
  // 在页内打标(page_catch),Node 侧 wdio 异常/结果缺标归
  // webdriver_return;桥的失败结果原样带阶段码(闭集校验后挂到
  // error.probeStage 随场景与 supervisor 证据带出)。
  // Task 6N:页面桥的失败信封用 `code` 键而不是 `error` 键 —— WebDriver
  // 上游对 resolve 恒回 HTTP 200,wdio 客户端把 value 带 truthy `error`
  // 键的 200 响应当**失败响应**抛协议异常(真实根因,见
  // scenarios/execute-async-contract.test.mjs);`code` 键按结构化正常
  // 返回穿越,在 Node 侧闭集解包。
  let result;
  try {
    result = await ui.browser.executeAsync(function (request, done) {
      try {
        Promise.resolve(window.__verifyReadOnly(request)).then(
          (value) => done(value),
          () => done({ ok: false, code: "read_only_failed", stage: "page_catch" }),
        );
      } catch {
        done({ ok: false, code: "read_only_failed", stage: "page_catch" });
      }
    }, request);
  } catch {
    const error = new Error("read_only_failed");
    error.probeStage = "webdriver_return";
    throw error;
  }
  if (result?.ok !== true) {
    // 桥层失败码是固定短码(read_only_rejected / read_only_failed /
    // 探测命令的固定错误码闭集)—— 原样上抛,不并成笼统的 read_only_failed。
    const raw = result?.code;
    const code = typeof raw === "string" && /^[a-z][a-z0-9:_-]{0,127}$/.test(raw)
      ? raw
      : "read_only_failed";
    const error = new Error(code);
    error.probeStage = probeStageOf(result?.stage) ?? "webdriver_return";
    throw error;
  }
  return result.value;
}

export const readOnly = {
  authSnapshot: () => readBridge("auth_snapshot"),
  gatewayStatus: () => readBridge("gateway_status"),
  modelLibraryList: () => readBridge("model_library"),
  modelLibraryOverview: () => readBridge("model_overview"),
  agentsList: () => readBridge("agents_list"),
  agentRuntimeInstance: (tabId) => readBridge("runtime_instance", tabId),
  // 只读原生探测(Task 6I):对 codex 会话发一次 `/status`,读当轮真实
  // thinking / permission 值(闭集 token;`"unknown"` = 读到真实值但不在
  // 闭集;失败抛固定错误码)。
  nativeFieldProbe: (paneId, field) => readBridge("runtime_native_field", paneId, field),
  // 注册表 runtime idle proof 重签状态(Task 6N fix round 4):结构元数据
  // `{ present, sample_seq, sampled_at_elapsed_ms }` —— 与 dispatch 帧闸同
  // 一份证明对象;探测后保存前 settle 等「序号晚于锚点的新证明」
  // (isolated-test 只读,agent 闭集 codex + claude-code(6P fix round 5,
  // claude-code 只服务 fresh C 的 model/thinking 探测 not_idle 重试),
  // feature-off 固定码拒绝)。
  idleProof: (paneId, agent) => readBridge("idle_proof", paneId, undefined, agent),
  activeModelId: () => readBridge("active_model_id"),
  paneSessionReady: (paneId) => readBridge("pane_session", paneId),
  observationFeed: () => readBridge("observation_feed"),
  uiWindowBegin: (pane, agent, generation, sessionId) => readBridge("ui_window_begin", pane, undefined, agent, generation, sessionId),
  uiWindowFinish: (handle) => readBridge("ui_window_finish", undefined, undefined, undefined, undefined, undefined, undefined, undefined, undefined, handle),
  uiWindowCancel: (handle) => readBridge("ui_window_cancel", undefined, undefined, undefined, undefined, undefined, undefined, undefined, undefined, handle),
  uiWindowDiag: () => readBridge("ui_window_diag"),
  g2SafetyFreezeSetup: (expectedAll) => readRequest({
    operation: "g2_safety_freeze_setup",
    expected_all: expectedAll,
  }),
  g2SafetyBegin: ({ mode, agent, target = null, expectedAll = [], idleCheckArmed = false }) => readRequest({
    operation: "g2_safety_begin",
    safety_mode: mode,
    agent,
    target,
    expected_all: expectedAll,
    idle_check_armed: idleCheckArmed,
  }),
  g2SafetyMarkTruth: (handle, active) => readRequest({
    operation: "g2_safety_mark_truth",
    attempt_id: handle,
    truth_active: active,
  }),
  g2SafetyFinish: (handle, discoveredTarget = null) => readRequest({
    operation: "g2_safety_finish",
    attempt_id: handle,
    target: discoveredTarget,
  }),
  g2SafetyCancel: (handle) => readRequest({
    operation: "g2_safety_cancel",
    attempt_id: handle,
  }),
  g2QuietPublicationCalibration: (pane, agent, generation, session, nonce) => readRequest({
    operation: "g2_quiet_publication_calibration", pane_id: pane, agent, generation, session_id: session,
    ...(nonce === undefined ? {} : { calibration_nonce: nonce }),
  }),
  injectedProjectionConflict: (pane,agent,generation,session,writer) => readBridge("g2_injected_projection_conflict",pane,undefined,agent,generation,session,undefined,undefined,undefined,undefined,undefined,undefined,undefined,writer),
  injectedSubscriberGap: (pane,agent,generation,session,writer) => readBridge("g2_injected_subscriber_gap",pane,undefined,agent,generation,session,undefined,undefined,undefined,undefined,undefined,undefined,undefined,writer),
  nativeWaitAnchor: (pane,agent,generation,session) => readBridge("native_wait_anchor",pane,undefined,agent,generation,session),
  nativeWaitSnapshot: (pane,agent,generation,session) => readBridge("native_wait_snapshot",pane,undefined,agent,generation,session),
  slowObservationFeed: () => readBridge("slow_observation_feed"),
  composerReady: (paneId, agent, generation, sessionId) => readBridge("composer_ready", paneId, undefined, agent, generation, sessionId),
  composerDiagnostic: (paneId, agent, generation, sessionId) => readBridge("composer_diagnostic", paneId, undefined, agent, generation, sessionId),
  opencodeComposerGeometry: (paneId, generation, sessionId) => readBridge("opencode_composer_geometry", paneId, undefined, "opencode", generation, sessionId),
  screenSampleAge: (paneId, agent, generation, sessionId) => readBridge("screen_sample_age", paneId, undefined, agent, generation, sessionId),
  screenInputSampleAge: (paneId, agent, generation, sessionId) => readBridge("screen_input_sample_age", paneId, undefined, agent, generation, sessionId),
  syntheticMarker: (paneId, agent, generation, sessionId, marker) => readBridge("synthetic_marker", paneId, undefined, agent, generation, sessionId, marker),
  draftCheckpoint: (paneId, agent, generation, sessionId, marker) => readBridge("draft_checkpoint", paneId, undefined, agent, generation, sessionId, marker),
  draftCheckpointDiagnostic: (paneId, agent, generation, sessionId, marker) => readBridge("draft_checkpoint_diagnostic", paneId, undefined, agent, generation, sessionId, marker),
  watcherGear: () => readBridge("watcher_gear"),
  slowDiscoveryProof: (pane, agent, generation, session, epoch, revision, baselineEpoch, baselineRevision) => readBridge("slow_discovery_proof", pane, undefined, agent, generation, session, undefined, epoch, revision, undefined, baselineEpoch, baselineRevision),
  slowDiscoveryDiagnostic: (pane, agent, generation, session, epoch, revision, baselineEpoch, baselineRevision) => readBridge("slow_discovery_diagnostic", pane, undefined, agent, generation, session, undefined, epoch, revision, undefined, baselineEpoch, baselineRevision),
  launchReceipt: (pane, agent, generation, session, attemptId) => readBridge("launch_receipt", pane, undefined, agent, generation, session, undefined, undefined, undefined, attemptId),
  launchCleanupBinding: (pane, agent, generation, attemptId) => readBridge("launch_cleanup_binding", pane, undefined, agent, generation, undefined, undefined, undefined, undefined, attemptId),
  waitCheckpoint: (pane, agent, generation, session, nonce) => readBridge("wait_checkpoint", pane, undefined, agent, generation, session, nonce),
  waitPrompt: (pane, agent, generation, session, kind, nonce) => readBridge("wait_prompt", pane, kind, agent, generation, session, nonce),
  waitPromptDiagnostic: (pane, agent, generation, session, kind, nonce) => readBridge("wait_prompt_diagnostic", pane, kind, agent, generation, session, nonce),
  waitPromptGeometry: (pane, agent, generation, session, kind, nonce) => readBridge("wait_prompt_geometry", pane, kind, agent, generation, session, nonce),
  paneIds: () => readBridge("pane_ids"),
  paneTabScope: (pane) => readBridge("pane_tab_scope", pane),
  coldShellTruth: (pane,session) => readBridge("cold_shell_truth",pane,undefined,undefined,undefined,session),
  coldNegativeProof: (pane,agent,generation,session,epoch,revision,fence) => readBridge("cold_negative_proof",pane,undefined,agent,generation,session,undefined,undefined,undefined,undefined,epoch,revision,fence),
  workspaceShellIdle: (paneId) => readBridge("workspace_shell_idle", paneId),
};

const kimiWaitTarget=({pane_id,session_id,generation},writer,nonce)=>
  ({tabId:pane_id,expectedSession:session_id,expectedGeneration:generation,expectedWriter:writer,nonce});
const kimiWaitAction=(request)=>ui.browser.executeAsync((input,done)=>{
  Promise.resolve(window.__verifyKimiWaitAction?.(input)).then((value)=>done(value??false),()=>done(false));
},request);
export const beginKimiWaitLease=(identity,writer,nonce)=>kimiWaitAction({...kimiWaitTarget(identity,writer,nonce),action:'begin'});
export const finishKimiWaitLease=async(lease)=>await kimiWaitAction({action:'finish',lease})===true;
export const verifyKimiWaitKey=async(identity,writer,nonce,action,lease)=>
  await kimiWaitAction({...kimiWaitTarget(identity,writer,nonce),action,lease})===true;

async function projection(kind, paneId) {
  const operations = {
    list: "running_list",
    get: "running_get",
    config: "runtime_config",
    activePane: "active_pane",
    cwd: "pane_cwd",
  };
  const operation = operations[kind];
  if (!operation) throw new Error("read_only_projection_rejected");
  return readBridge(operation, paneId);
}

export const running = {
  list: () => projection("list"),
  get: (paneId) => projection("get", paneId),
  configState: (paneId) => projection("config", paneId),
};

export function statusSummary(status) {
  if (!status || typeof status !== "object") return null;
  const pick = (value) => typeof value === "string" && value.length > 0 ? value : "-";
  return `model=${pick(status.model)}|thinking=${pick(status.thinking)}|permission=${pick(status.permission)}`;
}

export const activePaneId = () => projection("activePane");
export const paneCwd = (paneId) => projection("cwd", paneId);
export const snapshotHasPaidAccess = (snapshot) => Boolean(snapshot && snapshot.has_access === true);

export const ui = {
  lastOperation: "scenario_start",
  markOperation(id) {
    this.lastOperation = typeof id === "string" && /^[a-z0-9][a-z0-9:_-]{0,127}$/.test(id) ? id : "invalid_operation";
  },
  byTestId(id) { this.markOperation(id); return this.browser.$(testid(id)); },
  byTestIdAll(id) { this.markOperation(id); return this.browser.$$(testid(id)); },
  async visible(element) {
    if (!element) return false;
    try { return await (await element).isDisplayed(); } catch { return false; }
  },
  async waitFor(fn, { signal, timeout = 15_000, interval = 100 } = {}) {
    const start = Date.now();
    for (;;) {
      if (signal?.aborted) throw new DOMException("aborted", "AbortError");
      const value = await fn();
      if (value) return value;
      if (Date.now() - start > timeout) throw new Error("wait_for_timeout");
      await new Promise((resolve) => setTimeout(resolve, interval));
    }
  },
  async waitTestId(id, opts = {}) {
    return this.waitFor(async () => {
      const element = this.byTestId(id);
      return await this.visible(element) ? element : null;
    }, opts).catch((error) => {
      if (error?.message === "wait_for_timeout") throw new Error(`wait_for_timeout:${id}`);
      throw error;
    });
  },
  // 裸等待(不锚在某个 testid 上)的显式失败码:报告只回固定短码,
  // 不回显任何界面文本 —— 但必须能指出**卡在哪一步**。
  async waitForStep(fn, { signal, timeout = 15_000, interval = 100, code = "step" } = {}) {
    return this.waitFor(fn, { signal, timeout, interval }).catch((error) => {
      if (error?.message === "wait_for_timeout") throw new Error(`wait_for_timeout:${code}`);
      throw error;
    });
  },
  async clickTestId(id, opts = {}) {
    const element = await this.waitTestId(id, opts);
    await element.click();
    return element;
  },
  async openProviderEditor(id, opts = {}) {
    const item = this.byTestId(`settings-profile-item-${id}`);
    if (await this.visible(item)) {
      await item.click();
      return;
    }
    const picker = await this.waitTestId("settings-profile-picker-mobile", opts);
    await this.selectOption(picker, (option) => option.value === id);
  },
  async clickFirstVisibleTestId(ids, opts = {}) {
    const elements = ids.map((id) => this.byTestId(id));
    return this.waitForStep(async () => {
      for (const [index, element] of elements.entries()) {
        if (await this.visible(element)) {
          this.markOperation(ids[index]);
          await element.click();
          return element;
        }
      }
      return null;
    }, { ...opts, code: ids.join("|") });
  },
  async fill(element, value) {
    const el = await element;
    await el.setValue(value);
    return el;
  },
  async fillTestId(id, value, opts = {}) {
    const element = await this.waitTestId(id, opts);
    await this.fill(element, value);
    return { value: await element.getValue(), element };
  },
  async selectOption(select, predicate) {
    const options = await (await select).$$("option");
    const candidates = [];
    for (const option of options) candidates.push({ value: await option.getAttribute("value"), option });
    const chosen = candidates.find((candidate) => predicate(candidate));
    if (!chosen) throw new Error(`option_not_found:${await (await select).getAttribute("data-testid") ?? "select"}`);
    // React 跟踪 value setter:插件的 selectByAttribute 只改 DOM 值时,
    // 组件的 onChange 不会触发(草稿不变 → 保存按钮恒禁用)。这里走
    // **原生 setter + change 事件**,与用户点选产生的路径一致。
    await (await select).execute((element, value) => {
      const setter = Object.getOwnPropertyDescriptor(window.HTMLSelectElement.prototype, "value").set;
      setter.call(element, value);
      element.dispatchEvent(new Event("change", { bubbles: true }));
    }, chosen.value);
    return chosen.value;
  },
  // 下拉框的**候选取值**(生产投影出来的可选集合)。
  //
  // 空 value(「保持当前」那一项)不算候选 —— 提交它等于「不改」。
  // 这份列表就是**数据层闭集 ∩ 当前模型有效集合**的生产投影:场景据此
  // 判断「目标在不在闭集里」,而不是自己猜一张表。
  async optionValues(select) {
    const options = await (await select).$$("option");
    const values = [];
    for (const option of options) {
      const value = await option.getAttribute("value");
      if (typeof value === "string" && value.length > 0) values.push(value);
    }
    return values;
  },
  // 元素的 disabled 状态(读 DOM 属性,不依赖插件的 getProperty 语义)。
  async elementDisabled(element) {
    try {
      return (await element.execute((node) => node.disabled === true)) === true;
    } catch {
      return false;
    }
  },
  async closeSettings() {
    if (await this.visible(this.browser.$(".modal-mask")) || await this.visible(this.byTestId("settings-close"))) {
      await this.clickTestId("settings-close");
    }
    const confirm = this.byTestId("confirm-dialog-ok");
    if (await this.visible(confirm)) await confirm.click();
    await this.waitFor(async () => {
      const layers = await this.browser.$$(".settings-surface,.modal-mask,.confirm-dialog-overlay");
      for (const layer of layers) if (await this.visible(layer)) return null;
      return true;
    }, { timeout: 10_000 });
  },
};

export async function openSettingsTab(tab, { signal } = {}) {
  await ui.clickTestId("settings-btn", { signal, timeout: 30_000 });
  const target = await ui.waitFor(async () => {
    const nav = ui.byTestId(`settings-nav-${tab}`);
    if (await ui.visible(nav)) return nav;
    const collapsed = ui.byTestId(`settings-tab-${tab}`);
    return await ui.visible(collapsed) ? collapsed : null;
  }, { signal, timeout: 15_000 });
  await target.click();
  return target;
}

// 仅发送一个有界可打印块；Enter 必须由调用方复核身份后另发。
export async function terminalInputChunk(paneId, text, { signal } = {}) {
  if (typeof text !== "string" || !/^[\x20-\x7e]{1,256}$/.test(text)) throw new Error("verify_terminal_chunk_invalid");
  if (signal?.aborted) throw new DOMException("aborted", "AbortError");
  try {
    const overlay = await ui.browser.$(`textarea.terminal-overlay[data-pane-id="${paneId}"]`);
    if (!(await ui.visible(overlay))) throw new Error("not_visible");
    await overlay.click();
    await overlay.execute((element, value) => {
      element.dispatchEvent(new InputEvent("beforeinput", { inputType: "insertText", data: value, bubbles: true, cancelable: true }));
    }, text);
  } catch (error) {
    if (error?.name === "AbortError") throw error;
    throw new Error("verify_terminal_chunk_failed");
  }
}

export async function terminalType(paneId, text, { signal, delay = 30 } = {}) {
  try {
    const overlay = await ui.browser.$(`textarea.terminal-overlay[data-pane-id="${paneId}"]`);
    if (!(await ui.visible(overlay))) throw new Error("wait_for_timeout:terminal-overlay");
    await overlay.click();
    for (const ch of text) {
      if (signal?.aborted) throw new DOMException("aborted", "AbortError");
      if (ch === "\n") {
        await ui.browser.performActions([{ type: "key", id: "keyboard", actions: [
          { type: "keyDown", value: "\uE007" },
          { type: "keyUp", value: "\uE007" },
        ] }]);
      } else {
        await overlay.execute((element, value) => {
          element.dispatchEvent(new KeyboardEvent("keydown", { key: value, bubbles: true, cancelable: true }));
          element.dispatchEvent(new InputEvent("beforeinput", { inputType: "insertText", data: value, bubbles: true, cancelable: true }));
          element.dispatchEvent(new KeyboardEvent("keyup", { key: value, bubbles: true, cancelable: true }));
        }, ch);
      }
      await new Promise((resolve) => setTimeout(resolve, delay));
    }
  } catch (error) {
    if (error?.name === "AbortError") throw error;
    const kind = error?.name === "TypeError" ? "type_error" : "failed";
    throw new Error(`verify_terminal_type_${kind}`);
  }
}

export async function createPage({ port, token, browser = null } = {}) {
  const session = browser ?? await createWdioSession({ port, token });
  if (process.env.KAYA_VERIFY_STDERR === "1") console.log(`[dev-verify] webdriver_session=${session.sessionId}`);
  Object.assign(ui, { browser: session });
  return {
    browser: session,
    ui,
    readOnly,
    running,
    async close() {
      try {
        await session.deleteSession();
      } finally {
        if (ui.browser === session) ui.browser = null;
      }
    },
  };
}
