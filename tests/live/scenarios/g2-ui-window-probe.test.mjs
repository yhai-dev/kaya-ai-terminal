import test from 'node:test';
import assert from 'node:assert/strict';
import { JSDOM } from 'jsdom';
import { createUiWindowProbe } from './g2-ui-window-probe.mjs';

const scope = { pane_id: 'pane-1', agent: 'codex', generation: '123:456', session_id: 'session-1' };

function setup({ mode = 'sidebar' } = {}) {
  const html = mode === 'sidebar'
    ? '<!doctype html><body><aside data-testid="agents-sidebar"><div data-testid="agents-sidebar-item-pane-1"><div class="agents-card-meta"><span data-testid="agent-main-state-pane-1" data-observation-state="running">working</span></div></div></aside></body>'
    : '<!doctype html><body><div class="tab-strip"><div class="tab-strip-tab tab-strip-tab--active" data-tab-id="tab-1" data-observation-state="screen_active">codex</div></div></body>';
  const dom = new JSDOM(html, { pretendToBeVisual: true });
  const { window } = dom;
  const { document } = window;
  const target = document.querySelector('[data-observation-state]');
  window.innerWidth = 1000;
  window.innerHeight = 1000;
  const rect = { left: 10, right: 110, top: 10, bottom: 30, width: 100, height: 20 };
  target.getBoundingClientRect = () => rect;
  target.getClientRects = () => [rect];
  document.elementFromPoint = () => target;
  let agent = { paneId: 'pane-1', agentId: 'codex', seq: 7 };
  let tab = { id: 'tab-1', activePaneId: 'pane-1' };
  let pane = { sessionId: 'session-1' };
  let projection = { state: mode === 'sidebar' ? 'running' : 'screen_active' };
  let feed = { pane_id: 'pane-1', agent_id: 'codex', generation: '123:456', session_id: 'session-1', projection };
  let feedMode = true;
  const listeners = { store: new Set(), agents: new Set(), feed: new Set() };
  const deps = {
    window,
    document,
    getRunningAgent: () => agent,
    useStore: {
      getState: () => ({ terminal: { tabs: [] } }),
      subscribe: (fn) => { listeners.store.add(fn); return () => listeners.store.delete(fn); },
    },
    findPaneById: () => (pane ? { tab, pane } : null),
    localObservationFor: () => feed,
    usesObservationFeed: () => feedMode,
    subscribeNativeObservation: (fn) => { listeners.feed.add(fn); return () => listeners.feed.delete(fn); },
    subscribeRunningAgents: (fn) => { listeners.agents.add(fn); return () => listeners.agents.delete(fn); },
    mainStateForProjection: (p) => p.state,
  };
  const probe = createUiWindowProbe(deps);
  return {
    window,
    document,
    target,
    probe,
    setState(s) { projection.state = s; target.setAttribute('data-observation-state', s); },
    setPane(value) { pane = value; for (const f of listeners.store) f(); },
    setTab(value) { tab = value; for (const f of listeners.store) f(); },
    setAgent(value) { agent = value; for (const f of listeners.agents) f(); },
    setFeed(value) { feed = value; for (const f of listeners.feed) f(); },
    setMode(value) { feedMode = value; for (const f of listeners.feed) f(); },
    close: () => window.close(),
  };
}

const flush = () => new Promise((resolve) => queueMicrotask(resolve));

test('sidebar: records visible state commits and never emits false_idle_or_completion', async () => {
  const x = setup({ mode: 'sidebar' });
  try {
    const id = x.probe.begin(scope);
    assert.ok(id);
    x.setState('idle_candidate');
    await flush();
    x.setState('ended');
    await flush();
    const result = x.probe.finish(id);
    assert.equal(result.coverage, 'observed_dom_only');
    assert.deepEqual(result.commits.map((c) => c.state), ['running', 'idle_candidate', 'ended']);
    assert.equal(Object.hasOwn(result, 'false_idle_or_completion'), false);
  } finally {
    x.close();
  }
});

test('tab_strip fallback: observes visible active tab data-observation-state when sidebar is closed', async () => {
  const x = setup({ mode: 'tab_strip' });
  try {
    const id = x.probe.begin(scope);
    assert.ok(id);
    x.setState('running');
    await flush();
    const result = x.probe.finish(id);
    assert.equal(result.coverage, 'observed_dom_only');
    assert.deepEqual(result.commits.map((c) => c.state), ['screen_active', 'running']);
  } finally {
    x.close();
  }
});

test('tab_strip fallback: fails closed if activePaneId switches away from target pane', () => {
  const x = setup({ mode: 'tab_strip' });
  try {
    const id = x.probe.begin(scope);
    assert.ok(id);
    x.setTab({ id: 'tab-1', activePaneId: 'pane-2' });
    assert.equal(x.probe.finish(id), null);
  } finally {
    x.close();
  }
});

test('hidden, occluded, session swap, scroll, and mismatched projection fail closed', async () => {
  const x = setup({ mode: 'sidebar' });
  try {
    x.document.elementFromPoint = () => x.document.body;
    assert.equal(x.probe.begin(scope), null);
    x.document.elementFromPoint = () => x.target;
    const id1 = x.probe.begin(scope);
    assert.ok(id1);
    x.setPane({ sessionId: 'other' });
    x.setPane({ sessionId: 'session-1' });
    assert.equal(x.probe.finish(id1), null);
    const id2 = x.probe.begin(scope);
    assert.ok(id2);
    x.window.dispatchEvent(new x.window.Event('scroll'));
    assert.equal(x.probe.finish(id2), null);
    x.target.setAttribute('data-observation-state', 'ended');
    assert.equal(x.probe.begin(scope), null);
  } finally {
    x.close();
  }
});

test('known React pill and card color transitions stay valid while unknown classes fail closed', async () => {
  const x = setup({ mode: 'sidebar' });
  try {
    x.target.className = 'agents-pill agents-pill--observation agents-pill--running';
    const card = x.document.querySelector('[data-testid="agents-sidebar-item-pane-1"]');
    card.className = 'agents-card agents-card--running';
    const id1 = x.probe.begin(scope);
    assert.ok(id1);
    x.setState('idle_candidate');
    x.target.className = 'agents-pill agents-pill--observation agents-pill--idle';
    card.className = 'agents-card agents-card--idle';
    await flush();
    assert.equal(x.probe.finish(id1)?.commits.at(-1).state, 'idle_candidate');

    const id2 = x.probe.begin(scope);
    assert.ok(id2);
    x.target.className = 'unexpected-overlay';
    await flush();
    assert.equal(x.probe.finish(id2), null);
  } finally {
    x.close();
  }
});

test('unrelated sibling scroll/animation does not invalidate, while unknown projection matching DOM is observed', async () => {
  const x = setup({ mode: 'tab_strip' });
  try {
    const sibling = x.document.createElement('div');
    x.document.body.appendChild(sibling);
    x.setState('unknown');
    const id = x.probe.begin(scope);
    assert.ok(id);
    sibling.dispatchEvent(new x.window.Event('scroll', { bubbles: true }));
    sibling.dispatchEvent(new x.window.Event('animationstart', { bubbles: true }));
    await flush();
    const res = x.probe.finish(id);
    assert.deepEqual(res?.commits.map((c) => c.state), ['unknown']);
  } finally {
    x.close();
  }
});
