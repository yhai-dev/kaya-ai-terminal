// 只证明手动中断的真值链。投影源时序另行验收。
import { randomBytes } from "node:crypto";
import { join } from "node:path";
import { activePaneId, readOnly, running, ui } from "../webdriver-page.mjs";
import { chooseG2Candidate } from "./g2-sample.mjs";
import {runGuardedPane, guardedChunk, guardedKey} from "./g2-probe-pane.mjs";
import { primeWriteLogCursor, readTerminalWriteState, waitTerminalWriteSettled } from "./terminal-write-log.mjs";

const versions = {
  "kimi-code": ["2.8.1", "chat_completions"],
  codex: ["0.172.0", "responses"],
  "claude-code": ["2.1.319", "messages"],
  opencode: ["1.19.5", "chat_completions"],
};
const clock = () => Number(process.hrtime.bigint() / 1_000_000n);
const isTime = (value) => Number.isSafeInteger(value) && value >= 0;
const outcome = (status, truth_ms = null) => ({ status, truth_ms });

export function runGuardedInterruptProbe(options) {
  return runGuardedPane({...options,restoration:'cancelled_recovered',
    restoreProof:(result)=>result?.status==='proof_ready' && isTime(result.truth_ms)});
}

export async function measureInterruptProbe({
  protocol, ready, verify, arm, submit, waitHeld, stillHeld, interrupt,
  waitClosed, recovered, now, release, clear,
}) {
  let held;
  let armed;
  let closed = false;
  let result = outcome("not_ready");
  async function probe() {
    if (!await ready() || !await verify()) return outcome("not_ready");
    const controlId = arm();
    if (typeof controlId !== "string" || !/^control-[1-9]\d*$/.test(controlId)) return outcome("hold_missing");
    armed = controlId;
    await submit();
    const receipt = await waitHeld(controlId);
    if (!receipt?.id || receipt.control_id !== controlId || receipt.protocol !== protocol || !isTime(receipt.truth_ms)) {
      return outcome("hold_missing");
    }
    held = receipt;
    if (!await verify()) return outcome("scope_changed");
    const started = now();
    if (!isTime(started) || started < held.truth_ms || !stillHeld(held.id)) return outcome("abort_unconfirmed");
    const sent = await interrupt(held.id);
    if (!isTime(sent) || sent < started) return outcome("settlement_missing");
    const close = await waitClosed(controlId, held.id);
    const checked = now();
    if (!close || close.id !== controlId || close.held_id !== held.id || close.protocol !== protocol ||
        close.mode !== "hold" || close.outcome !== "client_closed" || !isTime(close.truth_ms) ||
        !isTime(checked) || close.truth_ms < sent || close.truth_ms > checked || close.truth_ms - sent > 5000) {
      return outcome("abort_unconfirmed");
    }
    closed = true;
    if (!await verify() || !await recovered() || !await verify()) return outcome("recovery_unconfirmed");
    return outcome("proof_ready", close.truth_ms);
  }
  try {
    result = await probe();
  } catch {
    result = outcome("probe_failed");
  } finally {
    try {
      if (held && !closed && stillHeld(held.id) && !release(held.id)) result = outcome("cleanup_failed");
      if (armed && clear(armed) === false) result = outcome("cleanup_failed");
    } catch {
      result = outcome("cleanup_failed");
    }
  }
  return result;
}

function samePane(frame, identity) {
  return frame?.initialized === true && frame.gap === false && Array.isArray(frame.instances) && frame.instances.filter((item) =>
    item.pane_id === identity.pane_id && item.agent_id === identity.agent_id &&
    item.session_id === identity.session_id && item.generation === identity.generation
  ).length === 1;
}

async function selectPane(pane, signal) {
  const panel = ui.browser.$(`[data-testid="terminal-panel"]:has(textarea[data-pane-id="${pane}"])`);
  const tab = await panel.getAttribute("data-tab-id");
  if (typeof tab !== "string" || !/^[a-f0-9-]{36}$/.test(tab)) throw new Error("verify_interrupt_tab");
  await ui.browser.$(`.tab-strip-tab[data-tab-id="${tab}"]`).click();
  await ui.waitForStep(async () => await activePaneId() === pane, {
    signal, timeout: 10000, code: "g2-interrupt-pane",
  });
}

async function ctrlC(pane, signal, verify, keys) {
  keys.assertPane(pane);
  if (signal?.aborted) throw new DOMException("aborted", "AbortError");
  const overlay = await ui.waitForStep(async () => {
    const element = ui.browser.$(`textarea.terminal-overlay[data-pane-id="${pane}"]`);
    return await ui.visible(element) ? element : null;
  }, { signal, code: "g2-interrupt-overlay", timeout: 5000 });
  await overlay.click();
  if (!await verify()) throw new Error("verify_interrupt_scope");
  await keys.beforeKey();
  if (!await verify()) throw new Error("verify_interrupt_scope");
  keys.assertPane(pane);
  keys.assertOwns();
  if (signal?.aborted) throw new DOMException("aborted", "AbortError");
  const sent = clock();
  await ui.browser.performActions([{ type: "key", id: "keyboard", actions: [
    { type: "keyDown", value: "\uE009" },
    { type: "keyDown", value: "c" },
    { type: "keyUp", value: "c" },
    { type: "keyUp", value: "\uE009" },
  ] }]);
  return sent;
}

async function probeAgent(ctx, agent, protocol, agents) {
  const candidates = agents.filter((item) => item.agentId === agent && !item.origin);
  if (candidates.length !== 2) return outcome("not_ready");
  const candidate = await chooseG2Candidate(candidates, async ({ paneId: pane }) => {
    if (!ctx.g2PaneGuard.available(pane)) return null;
    await selectPane(pane, ctx.signal);
    const frame = await readOnly.observationFeed();
    const matches = frame?.gap === false && frame.initialized
      ? frame.instances.filter((item) => item.pane_id === pane && item.agent_id === agent &&
          item.generation && item.session_id)
      : [];
    if (matches.length !== 1) return null;
    const identity = matches[0];
    const ready = await readOnly.composerReady(pane, agent, identity.generation, identity.session_id);
    return { pane, identity, ready };
  });
  if (!candidate?.ready) return outcome("not_ready");
  const pane=candidate.pane;
  const identity=Object.freeze(Object.fromEntries(['pane_id','agent_id','session_id','generation'].map((key)=>[key,candidate.identity[key]])));
  const fixture = ctx.fixtureControl;
  const matchesOs = (instance) =>
    instance?.tab_id === pane && instance.agent_id === agent && instance.generation === identity.generation;
  const verify = async () =>
    await activePaneId() === pane &&
    matchesOs(await readOnly.agentRuntimeInstance(pane).catch(() => null)) &&
    samePane(await readOnly.observationFeed().catch(() => null), identity) &&
    matchesOs(await readOnly.agentRuntimeInstance(pane).catch(() => null)) &&
    await activePaneId() === pane;
  const ready = () => readOnly.composerReady(pane, agent, identity.generation, identity.session_id).catch(() => false);
  const marker = `g2-${randomBytes(16).toString("hex")}`;
  const logsDir = join(ctx.runHome, ".kaya", "logs");
  const settle = async (send) => {
    const cursor = primeWriteLogCursor(logsDir);
    const before = readTerminalWriteState(logsDir, pane, { cursor });
    const sent = await send();
    await waitTerminalWriteSettled({ logsDir, paneId: pane, before, cursor, signal: ctx.signal, timeoutMs: 5000 });
    return sent;
  };
  const wait = (read, timeout, code) => ui.waitForStep(read, {
    timeout, code, signal: ctx.signal,
  }).catch(() => null);

  const guarded = await runGuardedInterruptProbe({guard:ctx.g2PaneGuard,identity,verify,ready,
    noRequests:async()=>fixture.controlsIdle() && fixture.requestsIdle(),run:async(keys)=>measureInterruptProbe({
    protocol, ready: async () => fixture.controlsIdle() && fixture.requestsIdle() && await ready(), verify,
    arm: () => fixture.queueControl({ protocol, mode: "hold", marker }),
    submit: async () => {
      if (!await verify()) throw new Error("verify_interrupt_scope");
      await settle(() => guardedChunk(keys,pane,`Reply briefly. ${marker}`,ctx.signal));
      if (!await verify()) throw new Error("verify_interrupt_scope");
      await settle(() => guardedKey(keys,pane,"\n",ctx.signal));
    },
    waitHeld: (id) => wait(() => fixture.held().find((item) => item.control_id === id) ?? null, 20000, "g2-interrupt-held"),
    stillHeld: (id) => fixture.held().some((item) => item.id === id),
    interrupt: (heldId) => settle(() => ctrlC(pane, ctx.signal, async () =>
      await verify() && fixture.held().some((item) => item.id === heldId)
    , keys)),
    waitClosed: (id, heldId) => wait(() => fixture.receipts().find((item) =>
      item.id === id && item.held_id === heldId && item.outcome === "client_closed"
    ) ?? null, 5000, "g2-interrupt-close"),
    recovered: async () => !!await wait(
      async () => await ready() && await verify(), 10000, "g2-interrupt-recovery",
    ),
    now: clock,
    release: (id) => fixture.releaseHeld(id),
    clear: (controlId) => fixture.discardControl(controlId),
  })});
  return guarded.result;
}

export async function runG2InterruptProbe(ctx) {
  if (!ctx.g2PaneGuard || typeof ctx.g2PaneGuard.available!=='function') throw new Error('verify_g2_guard_missing');
  const agents = await running.list();
  const catalog = (await readOnly.agentsList())?.agents ?? [];
  const records = [];
  for (const [agent, [version, protocol]] of Object.entries(versions)) {
    const result = catalog.some((entry) => entry.id === agent && entry.version === version && entry.installed === true)
      ? await probeAgent(ctx, agent, protocol, agents).catch(() => outcome("probe_failed"))
      : outcome("not_ready");
    records.push({ agent_id: agent, version, ...result });
    if (result.status === "cleanup_failed") break;
  }
  return {
    ok: records.length === 4 && records.every((row) => row.status === "proof_ready"),
    scope: "interrupt_truth_only",
    records,
  };
}
