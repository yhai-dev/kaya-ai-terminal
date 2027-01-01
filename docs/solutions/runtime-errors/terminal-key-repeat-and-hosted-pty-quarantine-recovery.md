---
title: Synthetic Key-Repeat Runaway, IME Manual Ctrl+C Swallow, and Hosted PTY Permanent Quarantine
problem_type: runtime-errors
module: terminal-input-and-hosted-pty
tags:
  - terminal
  - key-repeat
  - ime
  - ctrl-c
  - pty-host
  - uds-transport
  - quarantine
  - lock-order
---

# Synthetic Key-Repeat Runaway, IME Manual Ctrl+C Swallow, and Hosted PTY Permanent Quarantine

## Symptoms

1. **Infinite repeated letter output in terminal (`astrrrrrrrrrrrrr...`)**: Typing in a terminal pane could trigger an unstoppable stream of repeated characters until the pane or app was closed.
2. **Hosted `agy` / TUI pane permanently stuck in `write_domain_busy:isolated` even after `Ctrl+C`**: Multiple panes hosted on the same live `kaya-pty-host` daemon refused all input with a prompt to press `Ctrl+C` to continue, yet pressing `Ctrl+C` failed repeatedly. Closing and reopening the Kaya frontend immediately restored input on the exact same surviving daemon sessions.

## Non-Obvious Root Causes & Invariants

### 1. Frontend Synthetic Key-Repeat Leak & Event Containment (`src/lib/keyRepeat.ts`, `src/components/Terminal.tsx`)
- **Synchronous `stopAll()` inside `initialTimeoutId`**: `KeyRepeatManager.start()` called `this.write(key)` inside the `initialTimeoutId` callback and then unconditionally created `this.repeatIntervalId = setInterval(...)`. If `this.write(key)` synchronously called `stopAll()` (for example due to blur/focus loss, modal open, or IME transition), `start()` leaked an orphaned `setInterval` that fired forever because `stopAll()` had already cleared `initialTimeoutId`.
  - **Rule**: Capture `const scheduledInitial = this.initialTimeoutId;` and verify `this.initialTimeoutId !== scheduledInitial` AFTER `this.write(key)` before creating `setInterval`.
- **Silent guard early-returns kept intervals alive**: Guard checks inside `Terminal.tsx`'s `KeyRepeatManager` write callback (`isModalOpen`, `imState !== "idle"`, `activeElement !== overlay`, `document.hidden`, `!document.hasFocus()`, hidden ancestor) previously executed bare `return` without calling `keyRepeat.stopAll()`. On macOS, `Meta+Tab` / `Meta+C` / `contextmenu` / `paste` / IME transitions also suppress `keyup` for the held letter key.
  - **Rule**: Every guard rejection and `writeToPty` failure must call `keyRepeat.stopAll()`, and lifecycle/interrupt events (`Meta` keyup, `visibilitychange`, `pagehide`, `mousedown`, `contextmenu`, `compositionupdate`/`compositionend`, non-`insertText` `beforeinput`) must stop repeat.
- **Capture-phase `paste` trap**: `container.addEventListener("paste", handlePaste, true)` runs in capture phase BEFORE the child `overlay` element and calls `e.stopPropagation()`. Attaching a stop-repeat `paste` listener to `overlay` misses every paste; it must be registered on `window` in capture phase.

### 2. IME `Process` / `keyCode === 229` vs Manual `Ctrl+C` and Windows Selection Copy (`src/lib/terminalKeys.ts`, `src/lib/imeState.ts`, `src/lib/platform.ts`)
- When a CJK IME is active (even while composing or idle), browsers frequently emit `Ctrl+C` as `{ key: "Process", code: "KeyC", keyCode: 229, ctrlKey: true }`. Both the `e.keyCode === 229` early-return in `Terminal.tsx` and the `composing` swallow in `imeState.ts` dropped it, making manual `Ctrl+C` quarantine recovery impossible while an IME was active.
- **Windows clipboard coupling**: Bypassing `229` / `composing` for `isManualCtrlCEvent(e)` MUST also update `windowsClipboardCombo()` in `src/lib/platform.ts` to delegate `Ctrl+C` detection to `isManualCtrlCEvent(e)`. Otherwise, on Windows with text selected and CJK IME active, `Ctrl+C` would skip selection copy and inject `\x03` (`manual_cancel: true`) into the PTY.
- **Non-QWERTY layout preservation**: `isManualCtrlCEvent(e)` only falls back to `e.code === "KeyC"` when `e.key` is NOT another single ASCII letter (so Dvorak physical `KeyC` = `Ctrl+J` is never misclassified as `Ctrl+C`).

### 3. Shared `HostConn` UDS Disconnects & Permanent Domain Quarantine (`crates/kaya-pty-host/`, `src-tauri/src/pty_host_client/`, `src-tauri/src/pty_tauri/`)
- **Mid-frame `SO_RCVTIMEO` tore down live UDS**: Both server (`200ms`) and client (`250ms`) set `SO_RCVTIMEO` to poll shutdown flags between frames. Previously `recv_exact_cmsg` returned `IoFatal` on ANY mid-frame `WouldBlock | TimedOut`, killing the shared `HostConn` for all panes on that host if a large frame crossed a slice boundary.
  - **Rule**: Keep idle-boundary (`allow_eof && offset == 0`) `WouldBlock | TimedOut` returning `HostErrorCode::Timeout`, but once the first byte of a frame arrives, wait via `poll(POLLIN)` against a shared per-frame `FRAME_BODY_TIMEOUT` (10s). If that deadline expires mid-frame, return `HostErrorCode::IoFatal` — NEVER `Timeout` (callers treat `Timeout` as `continue` and would desynchronize frame boundaries).
- **Unbounded `write_pty` starved shared RPC**: `pty_os::wait_writable` previously called `poll(..., -1)`. One stalled slave PTY blocked `WriteInput` past the 5s `DEFAULT_RPC_TIMEOUT`, forcing `HostConn::rpc` to call `kill_pipe()` and disconnect every pane sharing that daemon.
  - **Rule**: Keep `PTY_WRITE_TIMEOUT` (`3500ms`) strictly below client `DEFAULT_RPC_TIMEOUT` (`5000ms`) so a stalled pane fails cleanly with `Timeout` without killing the shared UDS.
- **Live-host auto-reconnect invariants**:
  1. **Lock order (`ui_rpc_lock -> connect_gate -> history_seq -> core.inner`)**: `reconnect_live_host_and_reattach_ui` MUST release `connect_gate` BEFORE acquiring per-pane `ui_rpc_lock` for `AttachUi`, and ONLY the single caller whose `reconnect_live_host` returned `newly_connected == true` re-attaches active UI panes.
  2. **Early `SessionExited` tombstone protection**: `PtyHostManager::reconnect_live_host` MUST hold `g.connecting = true` via `ConnectingGuard` while dialing `self.dial(...)`; otherwise an early `SessionExited` delivered on the new connection's event thread can be evicted by `prune_dead()` before the connection is installed into `primary`/`draining`.
  3. **Fail-closed guards**: Never reconnect when `g.is_stopping()`, `g.cleared_hosts.contains(host_id)`, or the daemon is absent from live `registry.json` (preserving `Degraded` semantics when the host genuinely exited).
- **Clean same-domain GUI rotation high-water reset**: Rotating a pane to a new non-placeholder GUI `session_id` on the same `PaneWriteDomain` restarts frontend `seq` at `0`. `reset_input_sequence_for_session_rotation()` clears `input_high_water = None` ONLY when `!quarantined && in_flight == 0 && user_queue.is_empty()` — preserving quarantine and high-water whenever a domain is isolated or busy.
