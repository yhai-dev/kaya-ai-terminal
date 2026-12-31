// 仅用于 isolated WebView 验收：观测真实渲染 DOM 的观察主状态闭集属性，零文本内容。
import { UI_STATES } from './g2-safety-schema.mjs';

const AGENTS = new Set(['codex', 'kimi-code', 'claude-code', 'opencode']);
const token = (s) => typeof s === 'string' && /^[A-Za-z0-9_.:-]{1,128}$/.test(s);

export function createUiWindowProbe({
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
}) {
  const active = new Map();
  let lastReason = 'none';
  const failWith = (reason) => { lastReason = reason; return null; };

  function validScope(s) {
    return (
      !!s &&
      typeof s === 'object' &&
      !Array.isArray(s) &&
      Object.keys(s).sort().join(',') === 'agent,generation,pane_id,session_id' &&
      token(s.pane_id) &&
      token(s.generation) &&
      token(s.session_id) &&
      AGENTS.has(s.agent)
    );
  }

  function binding(s, seq) {
    const a = getRunningAgent(s.pane_id);
    const foundPane = findPaneById(useStore.getState().terminal.tabs, s.pane_id);
    const p = foundPane?.pane;
    if (!a || a.origin || a.paneId !== s.pane_id || a.agentId !== s.agent || !Number.isSafeInteger(a.seq) || a.seq !== seq) {
      return failWith('binding_agent');
    }
    if (p?.sessionId !== s.session_id) return failWith('binding_session');
    if (!usesObservationFeed()) return failWith('binding_feed_mode');
    if (a.generation !== undefined && a.generation !== s.generation) return failWith('binding_generation');
    const row = localObservationFor(s.pane_id, s.session_id, s.agent, s.generation);
    if (
      !row ||
      row.pane_id !== s.pane_id ||
      row.agent_id !== s.agent ||
      row.generation !== s.generation ||
      row.session_id !== s.session_id ||
      !row.projection
    ) {
      return failWith('binding_observation');
    }
    const state = mainStateForProjection(row.projection);
    if (!UI_STATES.has(state)) return failWith('binding_state');
    return { state, tab: foundPane.tab ?? null };
  }

  function visible(node) {
    if (document.visibilityState !== 'visible') { lastReason = 'vis_document'; return false; }
    if (!node.isConnected || typeof document.elementFromPoint !== 'function') { lastReason = 'vis_disconnected'; return false; }
    for (let p = node; p && p.nodeType === 1; p = p.parentElement) {
      if (p.hasAttribute('hidden') || p.hasAttribute('inert') || p.getAttribute('aria-hidden') === 'true') {
        lastReason = 'vis_attr';
        return false;
      }
      const c = window.getComputedStyle(p);
      if (
        !c ||
        c.display === 'none' ||
        c.visibility === 'hidden' ||
        c.visibility === 'collapse' ||
        c.contentVisibility === 'hidden' ||
        (c.opacity !== '' && Number(c.opacity) === 0)
      ) {
        lastReason = 'vis_style';
        return false;
      }
    }
    const r = node.getBoundingClientRect();
    const x = (r.left + r.right) / 2;
    const y = (r.top + r.bottom) / 2;
    if (!node.getClientRects().length || !(r.width > 0 && r.height > 0 && x >= 0 && y >= 0 && x < window.innerWidth && y < window.innerHeight)) {
      lastReason = 'vis_rect';
      return false;
    }
    const top = document.elementFromPoint(x, y);
    if (!top || (top !== node && !node.contains(top))) {
      lastReason = 'vis_occluded';
      return false;
    }
    return true;
  }

  function sidebarNodes(s) {
    const sidebars = [...document.querySelectorAll('[data-testid="agents-sidebar"]')];
    if (sidebars.length !== 1) return null;
    const sidebar = sidebars[0];
    const cards = [...sidebar.querySelectorAll('[data-testid]')].filter(
      (e) => e.getAttribute('data-testid') === `agents-sidebar-item-${s.pane_id}`,
    );
    if (cards.length !== 1) return null;
    const card = cards[0];
    const pills = [...card.querySelectorAll('[data-observation-state]')].filter(
      (e) => e.getAttribute('data-testid') === `agent-main-state-${s.pane_id}`,
    );
    if (pills.length !== 1) return null;
    const pill = pills[0];
    return visible(pill) ? { surface: 'sidebar', root: sidebar, card, target: pill } : null;
  }

  function tabStripNodes(s, tab) {
    if (!tab || typeof tab.id !== 'string' || tab.activePaneId !== s.pane_id) return null;
    const tabs = [...document.querySelectorAll('[data-tab-id][data-observation-state]')].filter(
      (e) => e.getAttribute('data-tab-id') === tab.id,
    );
    if (tabs.length !== 1) return null;
    const tabEl = tabs[0];
    return visible(tabEl) ? { surface: 'tab_strip', root: tabEl, card: null, target: tabEl } : null;
  }

  function resolveNodes(s, tab, preferredSurface = null) {
    if (preferredSurface === 'sidebar') return sidebarNodes(s);
    if (preferredSurface === 'tab_strip') return tabStripNodes(s, tab);
    return sidebarNodes(s) ?? tabStripNodes(s, tab);
  }

  function cleanup(slot) {
    if (slot.timer !== undefined) window.clearTimeout(slot.timer);
    slot.observer?.disconnect();
    for (const fn of slot.unsubscribe) {
      try { fn(); } catch {}
    }
    for (const [target, type, fn, opts] of slot.events) {
      target.removeEventListener(type, fn, opts);
    }
  }

  function snapshot(slot) {
    if (slot.failed) return false;
    try {
      const bound = binding(slot.scope, slot.seq);
      if (!bound) return (slot.failed = true), false;
      const found = resolveNodes(slot.scope, bound.tab, slot.nodes.surface);
      if (!found || found.root !== slot.nodes.root || found.card !== slot.nodes.card || found.target !== slot.nodes.target) {
        lastReason = 'snapshot_nodes';
        return (slot.failed = true), false;
      }
      const actual = found.target.getAttribute('data-observation-state');
      if (!UI_STATES.has(actual) || actual !== bound.state || actual === 'degraded') {
        lastReason = actual === 'degraded' ? 'state_degraded' : 'state_mismatch';
        return (slot.failed = true), false;
      }
      if (slot.commits.at(-1)?.state !== actual) {
        if (slot.commits.length >= 64) { lastReason = 'commit_overflow'; return (slot.failed = true), false; }
        const offset = Math.floor(window.performance.now() - slot.start);
        if (!Number.isSafeInteger(offset) || offset < 0 || (slot.commits.length && offset < slot.commits.at(-1).offset_ms)) {
          lastReason = 'clock_invalid';
          return (slot.failed = true), false;
        }
        slot.commits.push({ state: actual, offset_ms: offset });
      }
      return true;
    } catch {
      lastReason = 'snapshot_error';
      slot.failed = true;
      return false;
    }
  }

  function process(slot, records) {
    if (slot.failed) return;
    const changes = records.filter(
      (r) => r.type === 'attributes' && r.target === slot.nodes.target && r.attributeName === 'data-observation-state',
    );
    if (changes.length > 1) {
      lastReason = 'mutation_multi_state';
      slot.failed = true;
      return;
    }
    const pillColorRe = /^agents-pill agents-pill--observation agents-pill--(waiting|idle|running|unknown)$/;
    const cardClassRe = /^agents-card agents-card--(waiting|idle|running)$/;
    for (const r of records) {
      if (
        r.type === 'attributes' &&
        ['hidden', 'aria-hidden', 'inert', 'style', 'class'].includes(r.attributeName) &&
        r.target.contains(slot.nodes.target)
      ) {
        const pillColor =
          slot.nodes.surface === 'sidebar' &&
          r.attributeName === 'class' &&
          r.target === slot.nodes.target &&
          changes.length === 1 &&
          records.filter((x) => x.type === 'attributes' && x.target === r.target && x.attributeName === 'class').length === 1 &&
          pillColorRe.test(r.oldValue ?? '') &&
          pillColorRe.test(r.target.getAttribute('class') ?? '');
        const cardColor =
          slot.nodes.surface === 'sidebar' &&
          r.attributeName === 'class' &&
          r.target === slot.nodes.card &&
          records.filter((x) => x.type === 'attributes' && x.target === r.target && x.attributeName === 'class').length === 1 &&
          cardClassRe.test(r.oldValue ?? '') &&
          cardClassRe.test(r.target.getAttribute('class') ?? '');
        if (!pillColor && !cardColor) {
          lastReason = `mutation_attr_${r.attributeName}`;
          slot.failed = true;
          return;
        }
      }
      if (
        r.type === 'childList' &&
        (!slot.nodes.root.isConnected || (slot.nodes.card && !slot.nodes.card.isConnected) || !slot.nodes.target.isConnected)
      ) {
        lastReason = 'mutation_disconnected';
        slot.failed = true;
        return;
      }
    }
    snapshot(slot);
  }

  function affectsTarget(slot, event) {
    const t = event?.target;
    if (!t || t === window || t === document) return true;
    try {
      return typeof t.contains === 'function' && (t.contains(slot.nodes.target) || slot.nodes.target.contains(t));
    } catch {
      return true;
    }
  }

  function begin(scope) {
    lastReason = 'none';
    if (!validScope(scope) || active.size >= 8) return failWith('invalid_scope');
    let slot;
    try {
      const agent = getRunningAgent(scope.pane_id);
      if (!agent || !Number.isSafeInteger(agent.seq)) return failWith('no_agent');
      const bound = binding(scope, agent.seq);
      if (!bound) return null;
      const found = resolveNodes(scope, bound.tab);
      if (!found) {
        if (lastReason === 'none') lastReason = 'no_nodes';
        return null;
      }
      slot = {
        scope: { ...scope },
        seq: agent.seq,
        nodes: found,
        commits: [],
        start: window.performance.now(),
        failed: false,
        unsubscribe: [],
        events: [],
        observer: null,
        timer: undefined,
      };
      if (!snapshot(slot)) return null;
      const observer = new window.MutationObserver((records) => process(slot, records));
      slot.observer = observer;
      observer.observe(found.root, {
        subtree: true,
        childList: true,
        attributes: true,
        attributeOldValue: true,
        attributeFilter: ['data-testid', 'data-tab-id', 'data-observation-state', 'hidden', 'aria-hidden', 'inert', 'style', 'class'],
      });
      for (let p = found.root.parentElement; p; p = p.parentElement) {
        observer.observe(p, {
          attributes: true,
          childList: true,
          attributeFilter: ['hidden', 'aria-hidden', 'inert', 'style', 'class'],
        });
      }
      const onIdentity = () => {
        try {
          if (!binding(slot.scope, slot.seq)) slot.failed = true;
        } catch {
          lastReason = 'identity_error';
          slot.failed = true;
        }
      };
      slot.unsubscribe.push(
        useStore.subscribe(onIdentity),
        subscribeRunningAgents(onIdentity),
        subscribeNativeObservation(onIdentity),
      );
      const invalidateGlobal = (event) => { lastReason = `event_${event?.type ?? 'global'}`; slot.failed = true; };
      const invalidateScoped = (event) => {
        if (affectsTarget(slot, event)) {
          lastReason = `event_${event?.type ?? 'scoped'}`;
          slot.failed = true;
        }
      };
      for (const [target, type, fn, opts] of [
        [window, 'resize', invalidateGlobal, false],
        [document, 'visibilitychange', invalidateGlobal, false],
        [window, 'scroll', invalidateScoped, true],
        [window, 'animationstart', invalidateScoped, true],
        [window, 'transitionrun', invalidateScoped, true],
      ]) {
        target.addEventListener(type, fn, opts);
        slot.events.push([target, type, fn, opts]);
      }
      const handle = window.crypto.randomUUID();
      if (typeof handle !== 'string' || active.has(handle)) {
        cleanup(slot);
        return failWith('handle_error');
      }
      active.set(handle, slot);
      slot.timer = window.setTimeout(() => cancel(handle), 60_000);
      return handle;
    } catch {
      if (slot) cleanup(slot);
      return failWith('begin_error');
    }
  }

  function finish(handle) {
    const slot = active.get(handle);
    if (!slot) return failWith('no_handle');
    active.delete(handle);
    try {
      process(slot, slot.observer.takeRecords());
      if (!snapshot(slot)) return null;
      return {
        coverage: 'observed_dom_only',
        commits: slot.commits.map((v) => ({ ...v })),
      };
    } catch {
      return failWith('finish_error');
    } finally {
      cleanup(slot);
    }
  }

  function cancel(handle) {
    const slot = active.get(handle);
    if (!slot) return false;
    active.delete(handle);
    cleanup(slot);
    return true;
  }

  function lastFailReason() {
    return lastReason;
  }

  return { begin, finish, cancel, lastFailReason };
}
