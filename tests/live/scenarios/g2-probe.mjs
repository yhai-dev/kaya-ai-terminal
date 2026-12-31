// 探索性真实 CLI ↔ 本地 fixture 链路检查；不计入 G2 指标样本。
import { randomBytes } from 'node:crypto';
import { activePaneId, readOnly, running, ui } from '../webdriver-page.mjs';
import { chooseG2Candidate } from './g2-sample.mjs';
import { runGuardedPane, guardedChunk, guardedKey } from './g2-probe-pane.mjs';

const samePane = (frame, identity) =>
  frame?.initialized === true && frame.gap === false && Array.isArray(frame.instances) &&
  frame.instances.filter((item) =>
    item.pane_id === identity.pane_id && item.agent_id === identity.agent_id &&
    item.session_id === identity.session_id && item.generation === identity.generation
  ).length === 1;

async function selectPane(pane, signal) {
  const panel = ui.browser.$(`[data-testid="terminal-panel"]:has(textarea[data-pane-id="${pane}"])`);
  const tab = await panel.getAttribute('data-tab-id');
  if (typeof tab !== 'string' || !/^[a-f0-9-]{36}$/.test(tab)) return false;
  await ui.browser.$(`.tab-strip-tab[data-tab-id="${tab}"]`).click();
  await ui.waitForStep(async () => (await activePaneId()) === pane, {
    signal, timeout: 10000, code: 'g2-probe-pane',
  });
  return true;
}

// 仅当受控请求完成释放、收到匹配 completedHolds 回执并确认恢复与无在途请求时，才允许解封租约。
export function runGuardedFixtureProbe(options) {
  return runGuardedPane({
    ...options,
    restoration: 'submitted_recovered',
    restoreProof: typeof options?.restoreProof === 'function'
      ? options.restoreProof
      : (result) => result?.status === 'held' && result?.completion_proven === true,
  });
}

export async function probeOne({
  ready,
  verify = async () => true,
  arm,
  send,
  waitHeld,
  release,
  waitCompletion,
  recovered,
  clear,
}) {
  let held = null;
  let controlId = null;
  let status = 'failed';
  let releasedOk = false;
  let completionProven = false;
  let clearedOk = true;
  if (!await ready().catch(() => false) || !await verify().catch(() => false)) return { status: 'not_ready' };
  try {
    controlId = arm();
    if (!await verify().catch(() => false)) {
      status = 'scope_changed';
    } else {
      await send();
      held = await waitHeld(controlId);
      status = held?.id ? 'held' : 'not_held';
    }
  } catch {
    status = 'failed';
  } finally {
    try {
      if (held?.id) {
        releasedOk = !!release(held.id);
        if (!releasedOk) status = 'cleanup_failed';
      }
    } catch {
      status = 'cleanup_failed';
    }
    if (status === 'held' && releasedOk && typeof waitCompletion === 'function') {
      try {
        const done = await waitCompletion(controlId, held.id);
        completionProven = Boolean(
          done &&
          typeof done === 'object' &&
          done.id === controlId &&
          done.held_id === held.id &&
          done.outcome === 'response_finished',
        );
      } catch {
        completionProven = false;
      }
    }
    try {
      if (clear(controlId) === false) {
        clearedOk = false;
        status = 'cleanup_failed';
      }
    } catch {
      clearedOk = false;
      status = 'cleanup_failed';
    }
    if (!clearedOk) completionProven = false;
    if (status === 'held' && completionProven && typeof recovered === 'function') {
      try {
        completionProven = (await recovered()) === true;
      } catch {
        completionProven = false;
      }
    }
  }
  if (typeof waitCompletion === 'function') {
    return { status, completion_proven: status === 'held' && completionProven };
  }
  return { status };
}

export async function runG2FixtureProbe(ctx) {
  if (!ctx?.g2PaneGuard || typeof ctx.g2PaneGuard.available !== 'function' ||
      typeof ctx.g2PaneGuard.acquire !== 'function' || typeof ctx.g2PaneGuard.owns !== 'function' ||
      typeof ctx.g2PaneGuard.exclude !== 'function') {
    throw new Error('verify_g2_guard_missing');
  }
  const protocol = {'kimi-code':'chat_completions', codex:'responses', 'claude-code':'messages', opencode:'chat_completions'};
  const agents = await running.list();
  const records = [];
  for (const [agentId, name] of Object.entries(protocol)) {
    const candidates = agents.filter((item) => item.agentId === agentId && !item.origin);
    if (candidates.length !== 2) { records.push({agent_id:agentId,status:'instance_missing'}); continue; }
    let diagnostic = 'precheck_unavailable';
    const candidate = await chooseG2Candidate(candidates, async ({ paneId: pane }) => {
      if (!ctx.g2PaneGuard.available(pane)) {
        diagnostic = 'pane_excluded';
        return null;
      }
      if (!await selectPane(pane, ctx.signal).catch(() => false)) return null;
      const os = await readOnly.agentRuntimeInstance(pane).catch(() => null);
      if (os?.tab_id !== pane || os.agent_id !== agentId || typeof os.generation !== 'string' || !os.generation) {
        return null;
      }
      const frame = await readOnly.observationFeed().catch(() => null);
      const matches = frame?.gap === false && frame.initialized === true && Array.isArray(frame.instances)
        ? frame.instances.filter((item) =>
            item.pane_id === pane && item.agent_id === agentId &&
            item.generation === os.generation && typeof item.session_id === 'string' && item.session_id.length > 0)
        : [];
      if (matches.length !== 1) return null;
      const identity = {
        pane_id: pane,
        agent_id: agentId,
        session_id: matches[0].session_id,
        generation: os.generation,
      };
      const isReady = await readOnly.composerReady(pane, agentId, identity.generation, identity.session_id).catch(() => false);
      if (!isReady) {
        diagnostic = await readOnly.composerDiagnostic(pane, agentId, identity.generation, identity.session_id)
          .catch(() => 'diagnostic_unavailable');
      }
      return { pane, identity, ready: isReady };
    });
    if (!candidate?.ready) {
      records.push({ agent_id: agentId, status: 'not_ready', diagnostic });
      break;
    }
    const pane = candidate.pane;
    const identity = Object.freeze(Object.fromEntries(
      ['pane_id', 'agent_id', 'session_id', 'generation'].map((key) => [key, candidate.identity[key]]),
    ));
    const fixture = ctx.fixtureControl;
    const matchesOs = (instance) =>
      instance?.tab_id === pane && instance.agent_id === agentId && instance.generation === identity.generation;
    const verify = async () =>
      await activePaneId() === pane &&
      matchesOs(await readOnly.agentRuntimeInstance(pane).catch(() => null)) &&
      samePane(await readOnly.observationFeed().catch(() => null), identity) &&
      matchesOs(await readOnly.agentRuntimeInstance(pane).catch(() => null)) &&
      await activePaneId() === pane;
    const ready = () => readOnly.composerReady(pane, agentId, identity.generation, identity.session_id).catch(() => false);
    const noRequests = async () => fixture.controlsIdle() && fixture.requestsIdle();
    const marker = `g2-${randomBytes(16).toString('hex')}`;
    const wait = (read, timeout, code) => ui.waitForStep(read, {
      signal: ctx.signal, timeout, code,
    }).catch(() => null);

    let guarded;
    try {
      guarded = await runGuardedFixtureProbe({
        guard: ctx.g2PaneGuard,
        identity,
        verify,
        ready,
        noRequests,
        run: async (keys) => probeOne({
          ready: async () => await noRequests() && await ready(),
          verify,
          arm: () => {
            if (!fixture.controlsIdle() || !fixture.requestsIdle()) throw new Error('control_busy');
            return fixture.queueControl({ protocol: name, mode: 'hold', marker });
          },
          send: async () => {
            if (!await verify()) throw new Error('scope_changed');
            await guardedChunk(keys, pane, `Reply briefly. ${marker}`, ctx.signal);
            if (!await verify()) throw new Error('scope_changed');
            await guardedKey(keys, pane, '\n', ctx.signal);
          },
          waitHeld: (controlId) => wait(() => {
            const held = fixture.held();
            return held.length === 1 && held[0].protocol === name && held[0].control_id === controlId ? held[0] : null;
          }, 20000, 'g2-fixture-held'),
          release: (id) => fixture.releaseHeld(id),
          waitCompletion: (controlId, heldId) => wait(() =>
            fixture.completedHolds().find((item) =>
              item.id === controlId && item.held_id === heldId && item.outcome === 'response_finished'
            ) ?? null,
          4500, 'g2-fixture-completion'),
          recovered: async () => !!await wait(
            async () => await verify() && await ready() && await noRequests(),
            30000, 'g2-fixture-recovery',
          ),
          clear: (controlId) => (typeof controlId === 'string' ? fixture.discardControl(controlId) : true),
        }),
      });
    } catch {
      guarded = { result: { status: 'failed' }, lease_released: false, had_lease: false };
    }
    const result = guarded.result ?? { status: 'failed' };
    records.push({
      agent_id: agentId,
      status: result.status,
      lease_released: guarded.lease_released,
      ...(result.status === 'not_ready' ? { diagnostic } : {}),
    });
    // 一个未消费控制票、未释放请求或未证明恢复的 pane 会破坏后续归因，直接终止。
    if (result.status !== 'held' || guarded.lease_released !== true) break;
  }
  return {
    ok: records.length === 4 && records.every((row) => row.status === 'held' && row.lease_released === true),
    scope: 'protocol_probe_only',
    records,
  };
}
