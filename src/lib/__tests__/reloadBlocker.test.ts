// src/lib/__tests__/reloadBlocker.test.ts
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  installReloadBlocker,
  __resetReloadBlockerForTests,
} from "../reloadBlocker";

/** 触发 document-level contextmenu 并返回 event */
function fireContextMenu(target: EventTarget = document): MouseEvent {
  const ev = new MouseEvent("contextmenu", { bubbles: true, cancelable: true });
  target.dispatchEvent(ev);
  return ev;
}

/** 触发 window-level keydown 并返回 event */
function fireKeyDown(init: KeyboardEventInit): KeyboardEvent {
  const ev = new KeyboardEvent("keydown", { bubbles: true, cancelable: true, ...init });
  window.dispatchEvent(ev);
  return ev;
}

describe("installReloadBlocker", () => {
  beforeEach(() => {
    __resetReloadBlockerForTests();
  });
  afterEach(() => {
    __resetReloadBlockerForTests();
  });

  it("install returns a cleanup function", () => {
    const cleanup = installReloadBlocker();
    expect(typeof cleanup).toBe("function");
  });

  it("install twice returns same cleanup (no double-install)", () => {
    const a = installReloadBlocker();
    const b = installReloadBlocker();
    expect(a).toBe(b);
  });

  it("contextmenu on document is preventDefaulted and not propagated", () => {
    installReloadBlocker();
    const child = document.createElement("div");
    document.body.appendChild(child);
    const spy = vi.fn();
    child.addEventListener("contextmenu", spy);
    const ev = fireContextMenu(child);
    expect(ev.defaultPrevented).toBe(true);
    expect(spy).not.toHaveBeenCalled();
    document.body.removeChild(child);
  });

  it("cleanup restores contextmenu propagation", () => {
    const cleanup = installReloadBlocker();
    cleanup();
    const child = document.createElement("div");
    document.body.appendChild(child);
    const spy = vi.fn();
    child.addEventListener("contextmenu", spy);
    const ev = fireContextMenu(child);
    expect(ev.defaultPrevented).toBe(false);
    expect(spy).toHaveBeenCalled();
    document.body.removeChild(child);
  });

  it("Cmd+R is preventDefaulted", () => {
    installReloadBlocker();
    const ev = fireKeyDown({ key: "r", metaKey: true });
    expect(ev.defaultPrevented).toBe(true);
  });

  it("Shift+Cmd+R is preventDefaulted", () => {
    installReloadBlocker();
    const ev = fireKeyDown({ key: "r", metaKey: true, shiftKey: true });
    expect(ev.defaultPrevented).toBe(true);
  });

  it("F5 (no modifier) is preventDefaulted", () => {
    installReloadBlocker();
    const ev = fireKeyDown({ key: "F5" });
    expect(ev.defaultPrevented).toBe(true);
  });

  it("Ctrl+R is NOT preventDefaulted (preserves shell reverse-i-search)", () => {
    // round-118 contract: Ctrl+letter passes through to PTY. In
    // zsh/bash/fish, Ctrl+R is reverse-i-search — src/lib/terminalKeys.ts
    // maps it to 0x12. The reloadBlocker MUST NOT block it.
    installReloadBlocker();
    const ev = fireKeyDown({ key: "r", ctrlKey: true });
    expect(ev.defaultPrevented).toBe(false);
  });

  it("Shift+Cmd+R with uppercase 'R' key (real browser) is preventDefaulted", () => {
    // Real browsers: Shift+letter sets e.key to uppercase. Blocklist
    // entries are written in canonical lowercase; isReloadKey must
    // normalize letter keys before comparing.
    installReloadBlocker();
    const ev = fireKeyDown({ key: "R", metaKey: true, shiftKey: true });
    expect(ev.defaultPrevented).toBe(true);
  });

  it("Caps Lock + Cmd+R (also uppercase 'R') is preventDefaulted", () => {
    // Caps Lock + letter also produces uppercase 'R'. Same
    // normalization path as Shift+Cmd+R.
    installReloadBlocker();
    const ev = fireKeyDown({ key: "R", metaKey: true });
    expect(ev.defaultPrevented).toBe(true);
  });

  it("Cmd+T is NOT preventDefaulted (false-positive guard)", () => {
    installReloadBlocker();
    const ev = fireKeyDown({ key: "t", metaKey: true });
    expect(ev.defaultPrevented).toBe(false);
  });

  it("plain 'a' key is NOT preventDefaulted", () => {
    installReloadBlocker();
    const ev = fireKeyDown({ key: "a" });
    expect(ev.defaultPrevented).toBe(false);
  });

  it("Cmd+A is NOT preventDefaulted (key 'a' not in blocklist)", () => {
    installReloadBlocker();
    const ev = fireKeyDown({ key: "a", metaKey: true });
    expect(ev.defaultPrevented).toBe(false);
  });

  it("reload keydown does NOT fire sibling window-capture listener (via stopImmediatePropagation)", () => {
    installReloadBlocker();
    const spy = vi.fn();
    window.addEventListener("keydown", spy, { capture: true });
    fireKeyDown({ key: "r", metaKey: true });
    expect(spy).not.toHaveBeenCalled();
    window.removeEventListener("keydown", spy, { capture: true });
  });

  it("cleanup followed by re-install re-enables blocking (installed flag resets)", () => {
    const cleanup1 = installReloadBlocker();
    const child = document.createElement("div");
    document.body.appendChild(child);
    let received = 0;
    child.addEventListener("contextmenu", () => received++);

    // 1st install blocks
    fireContextMenu(child);
    expect(received).toBe(0);

    // cleanup unblocks
    cleanup1();
    fireContextMenu(child);
    expect(received).toBe(1);

    // re-install blocks again (no stale installed=true)
    const cleanup2 = installReloadBlocker();
    expect(cleanup2).not.toBe(cleanup1); // fresh closure
    fireContextMenu(child);
    expect(received).toBe(1); // still 1 — not incremented

    cleanup2();
    document.body.removeChild(child);
  });

  it("cleanup also restores keydown propagation (not just contextmenu)", () => {
    const cleanup = installReloadBlocker();
    cleanup();
    const ev = fireKeyDown({ key: "r", metaKey: true });
    expect(ev.defaultPrevented).toBe(false);
  });

  it("Shift+F5 is NOT preventDefaulted (blocklist exact-match, no variants)", () => {
    installReloadBlocker();
    const ev = fireKeyDown({ key: "F5", shiftKey: true });
    expect(ev.defaultPrevented).toBe(false);
  });

  it("Ctrl+F5 is NOT preventDefaulted (blocklist exact-match, no variants)", () => {
    installReloadBlocker();
    const ev = fireKeyDown({ key: "F5", ctrlKey: true });
    expect(ev.defaultPrevented).toBe(false);
  });

  it("Cmd+F5 is NOT preventDefaulted (blocklist exact-match, no variants)", () => {
    installReloadBlocker();
    const ev = fireKeyDown({ key: "F5", metaKey: true });
    expect(ev.defaultPrevented).toBe(false);
  });

  it("auto-repeat keydown for reload (e.repeat=true) is also preventDefaulted", () => {
    installReloadBlocker();
    const ev = fireKeyDown({ key: "r", metaKey: true, repeat: true });
    expect(ev.defaultPrevented).toBe(true);
    // Lock-in: we chose to block every repeat (harmless: preventDefault on
    // repeat does nothing additional, and skip-on-repeat would add code
    // without benefit). Future change to skip-on-repeat must update this test.
  });
});
