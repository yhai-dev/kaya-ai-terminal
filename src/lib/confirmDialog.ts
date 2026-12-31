// Round-90c: lightweight promise-based singleton for showing the in-app
// confirmation modal (replaces @tauri-apps/plugin-dialog's `ask()`).
//
// Why custom modal instead of plugin-dialog's NSAlert:
//   - Icon: NSAlert shows the macOS system folder / generic icon when no
//     app icon is set as the dialog owner. We want kaya's logo instead.
//   - Position: NSAlert always centers on the app window. We need the
//     tab-close dialog to center on the **shell pane** (right side of
//     the split layout), not the whole app window.
//   - Cancel behavior: although plugin-dialog's `ask()` does return false
//     on Cancel correctly (verified by tabCloseConfirm.test.ts), the user
//     reported that clicking Cancel still closed the tab. The custom
//     modal removes all ambiguity — `resolveConfirm(false)` always sets
//     the resolve to false and never triggers any side-effect.
//
// API:
//   askConfirm({ message, title?, position? }) → Promise<boolean>
//   subscribeConfirm(fn) → unsubscribe   (used by ConfirmDialog component)
//   getCurrentConfirm() → opts | null     (read by ConfirmDialog)
//   resolveConfirm(ok) → void             (called by ConfirmDialog buttons)
//
// Concurrency: only one dialog at a time. If a second `askConfirm` call
// lands while one is open, it cancels the first (resolves false) and
// opens the new one — this matches typical UX where the newest dialog
// wins (and prevents deadlock if a stale dialog stays open).
//
// State is module-level (singleton). Tests can drive this via the
// exported `resolveConfirm` + `getCurrentConfirm` helpers without
// needing a DOM render.

export type ConfirmPosition = "app-center" | "shell-pane-center";

export interface ConfirmOpts {
  message: string;
  title?: string;
  position?: ConfirmPosition;
}

export interface ConfirmState extends ConfirmOpts {
  /** Stable id so the component can detect "this is the SAME dialog"
   *  between renders (avoid unmount/remount flicker). */
  id: number;
}

let currentState: ConfirmState | null = null;
let pendingResolve: ((ok: boolean) => void) | null = null;
let nextId = 1;
const subscribers = new Set<() => void>();

export function askConfirm(opts: ConfirmOpts): Promise<boolean> {
  // Cancel any prior pending dialog — the new one wins. The previous
  // Promise resolves false so the prior caller's "if (ok) closeTab(...)"
  // doesn't fire.
  if (pendingResolve) {
    const prior = pendingResolve;
    pendingResolve = null;
    prior(false);
  }
  return new Promise<boolean>((resolve) => {
    pendingResolve = resolve;
    currentState = {
      ...opts,
      position: opts.position ?? "app-center",
      id: nextId++,
    };
    notify();
  });
}

export function getCurrentConfirm(): ConfirmState | null {
  return currentState;
}

export function subscribeConfirm(fn: () => void): () => void {
  subscribers.add(fn);
  return () => {
    subscribers.delete(fn);
  };
}

/**
 * Resolve the current pending dialog. After this call, no dialog is
 * shown and `getCurrentConfirm()` returns null until the next
 * `askConfirm`. Pass `true` for OK, `false` for Cancel / Esc / backdrop.
 *
 * Idempotent: calling twice is a no-op (subsequent calls do nothing).
 */
export function resolveConfirm(ok: boolean): void {
  if (!pendingResolve) return;
  const r = pendingResolve;
  pendingResolve = null;
  currentState = null;
  r(ok);
  notify();
}

/** Test-only: clear all state without resolving. */
export function __resetConfirmDialogForTests(): void {
  if (pendingResolve) {
    pendingResolve(false);
    pendingResolve = null;
  }
  currentState = null;
  subscribers.clear();
}

function notify(): void {
  // Snapshot the subscriber set before iterating. A subscriber's
  // callback may unsubscribe itself (via useEffect cleanup), and V8's
  // Set iterator semantics during in-flight mutation are
  // implementation-defined — the iteration could skip the next
  // element or duplicate an already-visited one. Snapshotting makes
  // the dispatch deterministic. The cost is one Set copy per dialog
  // event; subscribers are typically just one (ConfirmDialog), so this
  // is cheap.
  for (const fn of Array.from(subscribers)) fn();
}