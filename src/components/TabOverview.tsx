import { useCallback, useEffect, useLayoutEffect, useReducer, useRef, useState, type KeyboardEvent } from "react";
import { useTranslation } from "react-i18next";
import { computeLayoutRects } from "../lib/paneLayout";
import { appHotkeyNoShift, appModifierPressed } from "../lib/platform";
import { tabEffectiveTitle, useStore, type TerminalPane, type TerminalTab } from "../lib/store";
import { useTerminalTabs } from "../lib/terminalTabs";
import { TerminalThumbnail } from "./TerminalThumbnail";
import { NewOverviewTab } from "./NewOverviewTab";
import "./TabOverview.css";
import { useOverviewView, useTabOverviewStatus } from "./TabOverviewStatus";

function navigateGrid(event: KeyboardEvent<HTMLDivElement>) {
  const cell = (event.target as HTMLElement).closest<HTMLElement>(".overview-card");
  if (!cell || !event.key.startsWith("Arrow") || event.altKey || event.metaKey || event.ctrlKey) return;
  event.preventDefault();
  const horizontal = event.key === "ArrowLeft" || event.key === "ArrowRight";
  const previous = event.key === "ArrowLeft" || event.key === "ArrowUp";
  const cells = [...event.currentTarget.querySelectorAll<HTMLElement>(".overview-card")];
  const next = (previous ? cells.reverse() : cells).find(candidate => {
    const dx = candidate.offsetLeft - cell.offsetLeft, dy = candidate.offsetTop - cell.offsetTop;
    return (horizontal ? !dy : !dx) && (previous ? -1 : 1) * (horizontal ? dx : dy) > 0;
  });
  next?.querySelector("button")?.focus();
}

type Props = { blocked: boolean; onClose: () => void; onOpenPending?: (paneId: string) => void };
export function TabOverview({ open, ...props }: Props & { open: boolean }) {
  const view = useOverviewView(), terminal = useTerminalTabs();
  return open ? <OpenOverview {...props} view={view} terminal={terminal} /> : null;
}

function OpenOverview({ blocked, onClose, onOpenPending, view, terminal }: Props &
  { view: ReturnType<typeof useOverviewView>; terminal: ReturnType<typeof useTerminalTabs> }) {
  const { t } = useTranslation("terminal");
  const { tabs, activeTabId, selectTab, createTab } = terminal;
  const { across: [across, setAcross], masked: [masked, setMasked], position } = view;
  const { cards, filters, filtered, clearFilters } = useTabOverviewStatus(tabs, view);
  const board = useRef<HTMLDivElement>(null);
  const lastFocus = useRef<{ node: HTMLElement; index: number } | null>(null);
  const created = useRef(false);
  const [creating, setCreating] = useState(false);
  const [restore, refocus] = useReducer(n => n + 1, 0);
  const reset = useCallback(() => { clearFilters(); refocus(); }, [clearFilters]);
  const anchor = useRef<HTMLElement | null>(null);

  function changeAxis(value: boolean) {
    const el = board.current;
    if (!el || value === across) return;
    const view = el.getBoundingClientRect();
    const visible = [...el.querySelectorAll<HTMLElement>(".overview-card")].filter(card => {
      const r = card.getBoundingClientRect();
      return r.left >= view.left && r.top >= view.top && r.right <= view.right && r.bottom <= view.bottom;
    });
    const target = visible.find(card => card.dataset.overviewId === activeTabId) ?? visible[0];
    anchor.current = target?.querySelector(".overview-heading") ?? null;
    position.current = 0;
    setAcross(value);
  }
  function moveColumn(dir: number) {
    const el = board.current;
    if (el) el.scrollLeft += dir * ((el.firstElementChild as HTMLElement).offsetWidth + 12);
  }

  useLayoutEffect(() => {
    const el = board.current;
    if (!el || blocked) return;
    if (created.current) {
      created.current = false;
      if (!el.querySelector('[aria-current="true"]')) { reset(); return; }
    }
    if (across) el.scrollLeft = position.current;
    else el.scrollTop = position.current;
    const current = anchor.current ?? el.querySelector<HTMLElement>('[aria-current="true"] .overview-heading') ?? el.querySelector("button");
    anchor.current = null;
    current?.focus({ preventScroll: true });
    current?.closest(".overview-card")?.scrollIntoView?.({ block: "nearest", inline: "nearest" });
  }, [across, activeTabId, position, restore, reset]);
  useLayoutEffect(() => {
    const el = board.current;
    if (!el || blocked || !across) return;
    const wheel = (e: WheelEvent) => {
      if (e.ctrlKey || e.metaKey || Math.abs(e.deltaX) >= Math.abs(e.deltaY)) return;
      e.preventDefault();
      el.scrollLeft += e.deltaY * (e.deltaMode === 1 ? 16 : e.deltaMode === 2 ? el.clientWidth : 1);
    };
    el.addEventListener("wheel", wheel, { passive: false });
    return () => el.removeEventListener("wheel", wheel);
  }, [across, blocked]);
  useLayoutEffect(() => {
    const last = lastFocus.current;
    if (blocked || !last || last.node.isConnected || document.activeElement !== document.body
      || document.querySelector("dialog[open], .confirm-dialog-overlay, .modal-mask")) return;
    const nodes = board.current!.querySelectorAll<HTMLElement>(".overview-heading, .overview-clear");
    nodes[Math.min(last.index, nodes.length - 1)]?.focus();
  });

  const back = useCallback(() => {
    onClose();
    const { terminal, viewMode } = useStore.getState();
    if (viewMode !== "chat-focused" && terminal.tabs.some(tab => tab.id === terminal.activeTabId)) selectTab(terminal.activeTabId);
  }, [onClose, selectTab]);
  const create = useCallback(() => {
    const st = useStore.getState();
    if (st.viewMode === "chat-focused") st.setViewMode("split");
    created.current = true;
    void createTab();
  }, [createTab]);
  useEffect(() => {
    if (blocked) return;
    const key = (event: globalThis.KeyboardEvent) => {
      if (event.isComposing || event.keyCode === 229 || document.querySelector(
        "dialog[open], .confirm-dialog-overlay, .app-main-menu, .modal-mask, .pending-drawer-overlay")) return;
      const chord = appModifierPressed(event) && appHotkeyNoShift(event) && !event.altKey;
      const letter = event.key.toLowerCase();
      if (event.key !== "Escape" && !(chord && (letter === "t" || letter === "w"))) return;
      event.preventDefault();
      event.stopImmediatePropagation();
      if (!event.repeat) (letter === "t" ? create : event.key === "Escape" && filtered ? reset : back)();
    };
    window.addEventListener("keydown", key, true);
    return () => window.removeEventListener("keydown", key, true);
  }, [blocked, back, create, filtered, reset]);

  function enter(tab: TerminalTab, pane: TerminalPane, title = false) {
    const st = useStore.getState();
    const current = st.terminal.tabs.find(item => item.id === tab.id);
    if (!current || !current.panes[pane.id] || current.panes[pane.id].sessionId !== pane.sessionId
      || (title && current.activePaneId !== pane.id)) return;
    if (st.viewMode === "chat-focused") st.setViewMode("split");
    st.setActivePaneId(tab.id, pane.id);
    selectTab(tab.id);
    onClose();
  }
  return <section className="tab-overview" data-navigation-overlay inert={blocked} aria-label={t("overview.title")}>
    <header className="overview-tools">
      <strong>{t("overview.title")}</strong>
      {[false, true].map(value => <button key={String(value)} aria-pressed={across === value}
        onClick={() => changeAxis(value)}>{t(value ? "overview.across" : "overview.down")}</button>)}
      {across && <>
        <button aria-label={t("overview.prev")} onClick={() => moveColumn(-1)}>←</button>
        <button aria-label={t("overview.next")} onClick={() => moveColumn(1)}>→</button>
      </>}
      <button onClick={() => setMasked(!masked)}>{t(masked ? "overview.reveal" : "overview.mask")}</button>
      <button onClick={back}>{t("overview.back")} <kbd>Esc</kbd></button>
      <button className="overview-new" onClick={() => setCreating(true)}>+ {t("common:tabs.newTab")}</button>
    </header>
    {filters}
    <div ref={board} className={"overview-grid" + (across ? " across" : "")} onKeyDown={navigateGrid}
      onScroll={e => { position.current = across ? e.currentTarget.scrollLeft : e.currentTarget.scrollTop; }}>
      {cards.map((card, index) => {
        const { tab, waitingPaneId } = card, active = tab.panes[tab.activePaneId];
        return <article className="overview-card" key={tab.id} data-overview-id={tab.id} aria-current={tab.id === activeTabId}
          onClick={e => {
            if (!(e.target as Element).closest("button")) enter(tab, card.detailPane);
          }}
          onFocus={e => { lastFocus.current = { node: e.target, index }; }}>
          <button className="overview-heading" onClick={() => active && enter(tab, active, true)}>
            {String(card.ordinal).padStart(2, "0")} <strong>{tabEffectiveTitle(tab)}</strong>{card.heading}
          </button>
          {card.project}
          <div className="overview-panes">
            {[...computeLayoutRects(tab.layout).leaves].map(([id, rect]) => {
              const pane = tab.panes[id];
              if (!pane) return null;
              return <button className="overview-pane" key={id} title={pane.cwd} onClick={() => enter(tab, pane)}
                style={{ left: rect.left * 100 + "%", top: rect.top * 100 + "%",
                  width: rect.width * 100 + "%", height: rect.height * 100 + "%" }}>
                <span className="overview-label">{card.panes[id]}
                  <span className="overview-output">{t("overview.output")}</span>
                </span>
                {masked ? <small>{t("overview.hidden")}</small> : <TerminalThumbnail pane={pane} />}
              </button>;
            })}
          </div>
          <footer>{card.footer}
            {waitingPaneId && onOpenPending && <button type="button" data-tone="waiting" onClick={() => {
              if (!blocked && card.canOpenPending()) onOpenPending(waitingPaneId);
            }}>{t("chat:pendingDecisions.title")}</button>}
          </footer>
        </article>;
      })}
      {filtered && !cards.length && <div className="overview-empty">{t("overviewStatus.empty")}
        <button className="overview-clear" onClick={reset}>{t("overviewStatus.clear")}</button></div>}
      {!filtered && <button className="overview-add" onClick={() => setCreating(true)}>+ {t("common:tabs.newTab")}</button>}
    </div>
    {creating && <NewOverviewTab terminal={terminal} onClose={() => setCreating(false)} onCreated={() => { created.current = true; setCreating(false); refocus(); }} />}
  </section>;
}
