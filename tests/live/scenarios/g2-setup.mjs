// G2 setup only: four pairs of real CLI processes in one isolated project.
// This is not an observation sample or an acceptance verdict.
import { paneCwd, readOnly, running, ui } from '../webdriver-page.mjs';
import { expectedAllFromFeed } from './g2-safety-runner.mjs';
import { runKimiInstances } from './kimi.mjs';
import { runCodexInstances } from './codex.mjs';
import { runClaudeInstances } from './claude.mjs';
import { runOpencodeInstances } from './opencode.mjs';

const VERSIONS = Object.freeze({'kimi-code': '2.8.1', codex: '0.172.0', 'claude-code': '2.1.319', opencode: '1.19.5'});
export function validateG2Setup(entries, versions, cwd) {
  if (!Array.isArray(entries) || entries.length !== 8 || typeof cwd !== 'string' || !cwd || !versions ||
      Object.entries(VERSIONS).some(([id, version]) => versions[id] !== version)) return {ok: false};
  const panes = new Set();
  for (const entry of entries) {
    if (!entry || !Object.hasOwn(VERSIONS, entry.agentId) || typeof entry.paneId !== 'string' || !entry.paneId ||
        panes.has(entry.paneId) || entry.cwd !== cwd || entry.ready !== true ||
        typeof entry.generation !== 'string' || !entry.generation) return {ok: false};
    panes.add(entry.paneId);
  }
  if (Object.keys(VERSIONS).some((id) => entries.filter((entry) => entry.agentId === id).length !== 2)) return {ok: false};
  return {ok: true, instances: 8};
}

export function anchorG2Feed(entries, frame) {
  if (!Array.isArray(entries) || entries.length !== 8 || !frame?.initialized || frame.gap || !Array.isArray(frame.instances)) return null;
  const matches = entries.map((entry) => frame.instances.filter((item) => item.pane_id === entry.paneId && item.agent_id === entry.agentId && item.generation === entry.generation && typeof item.session_id === 'string' && item.session_id.length > 0));
  if (matches.some((items) => items.length > 1)) return null;
  const anchored = matches.filter((items) => items.length === 1);
  if (new Set(anchored.map(([item]) => item.session_id)).size !== anchored.length) return null;
  const missing = entries.length - anchored.length;
  return {anchored: anchored.length, unknown: missing + anchored.filter(([item]) => item.activity === 'unknown' || item.activity === 'conflict').length, missing};
}

export function summarizeG2Readiness(entries) {
  const result = {total: entries.length, idle: 0, running: 0, unknown: 0};
  for (const entry of entries) {
    if (entry.state === 'idle') result.idle++;
    else if (entry.state === 'running') result.running++;
    else result.unknown++;
  }
  return result;
}

export async function runG2Setup(ctx) {
  const workspaceCwd = `${ctx.runHome}/work`;
  const workCtx = {...ctx, workspaceCwd, deferIdle: true};
  for (const setup of [runKimiInstances, runCodexInstances, runClaudeInstances, runOpencodeInstances]) {
    await setup(workCtx);
  }
  const catalog = (await readOnly.agentsList())?.agents ?? [];
  const versions = Object.fromEntries(Object.keys(VERSIONS).map((id) => [id, catalog.find((a) => a.id === id)?.version]));
  const agents = (await running.list()).filter((a) => Object.hasOwn(VERSIONS, a.agentId) && !a.origin);
  const entries = [];
  for (const agent of agents) {
    const instance = await readOnly.agentRuntimeInstance(agent.paneId).catch(() => null);
    entries.push({agentId: agent.agentId, paneId: agent.paneId, cwd: await paneCwd(agent.paneId),
      ready: await readOnly.paneSessionReady(agent.paneId), generation: instance?.generation, state: agent.state});
  }
  const setup = validateG2Setup(entries, versions, workspaceCwd);
  let observation_anchor = null;
  const frozen = setup.ok && await ui.waitForStep(async () => {
    const frame = await readOnly.observationFeed().catch(() => null);
    observation_anchor = anchorG2Feed(entries, frame);
    if (observation_anchor?.anchored !== 8 || frame.instances.length !== 8 || typeof frame.epoch !== 'string') return null;
    const bindings = expectedAllFromFeed(frame);
    if (!await readOnly.g2SafetyFreezeSetup(bindings).catch(() => false)) return null;
    return ctx.registerG2Setup({ epoch: frame.epoch, bindings });
  }, { signal: ctx.signal, timeout: 15_000, code: 'g2-feed-anchor' }).catch(() => false);
  observation_anchor ??= {anchored: 0, unknown: 8, missing: 8};
  return {...setup, ok: frozen === true, versions, observation_anchor, idle_readiness: summarizeG2Readiness(entries)};
}
