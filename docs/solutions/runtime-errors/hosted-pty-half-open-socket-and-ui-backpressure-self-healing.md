---
title: Hosted PTY Half-Open Socket Zombie, Dual-Sided UI Backpressure Detachment, and Self-Healing Recovery
date: 2027-01-02
category: runtime-errors
module: terminal-input-and-hosted-pty
problem_type: runtime_error
component: service_layer
related_components:
  - frontend
  - messaging
symptoms:
  - "All terminal tabs appear completely frozen and stop echoing typed characters while Kaya is running, recovering immediately when the Kaya frontend restarts without restarting kaya-pty-host"
  - "Typed keystrokes still reach the underlying shell stdin over WriteInput RPCs while zero OutputChunk events arrive on the frontend xterm tabs"
  - "Switching back to Kaya after macOS App Nap, WebKit MemoryPressure, or an interrupted IME composition can leave terminal tabs silent or swallowing non-ASCII keys"
root_cause: concurrency
resolution_type: code_fix
severity: critical
tags:
  - terminal
  - pty-host
  - uds-transport
  - backpressure
  - flow-credit
  - self-healing
  - ime
  - webview-throttling
---

# Hosted PTY Half-Open Socket Zombie, Dual-Sided UI Backpressure Detachment, and Self-Healing Recovery

## Problem

During multi-tab agentic terminal workloads (`kaya-pty-host` daemon hosting multiple concurrent TUI sessions) or after macOS background WebView throttling / WebKit `MemoryPressure`, every terminal tab in Kaya could simultaneously lose all live terminal output and keystroke echo while the underlying shells remained alive. Restarting the Kaya desktop frontend immediately restored all tabs without restarting `kaya-pty-host`.

## Symptoms

- All terminal tabs appear frozen (`无法输入任何信息`): keystrokes produce zero visual feedback, even though `WriteInput` control RPCs still deliver bytes to the hosted PTY stdin (`blind typing`).
- `kaya-pty-host` stays alive with healthy `shell_pid` children, and restarting `Kaya.app` immediately reattaches and renders every session's latest screen state.
- After window blur / macOS Space switch during an active CJK IME composition, `isComposingRef` could remain latched `true` without receiving `compositionend`, causing subsequent keystrokes to be swallowed.

## What Didn't Work

- **Treating `mpsc::TrySendError::Full` or `WRITE_TIMEOUT` on the daemon UDS writer as a per-session `detach_ui` without closing the socket or isolating per-session burst quotas**:
  1. When `kaya-pty-host`'s UDS writer thread exited on a 10-second `WRITE_TIMEOUT` (`crates/kaya-pty-host/src/server.rs`) without calling `stream.shutdown(Shutdown::Both)`, the server reader loop and the `src-tauri` `HostConn` reader stayed open on a **half-open Unix domain socket**: `WriteInput` RPCs kept succeeding while `HostEvent::OutputChunk` frames were permanently dead until app restart.
  2. Sharing the entire `EVENT_QUEUE_CAP` (`1024`) across all hosted panes without a per-session inflight cap meant one noisy TUI burst could fill the connection event channel and cause `make_ui_sink` to detach innocent sibling tabs on the same `HostConn`.
- **Destructively calling `HostedUiDispatcher::detach()` (`ParserCreditLedger::close_session`) when `on_output_chunk` overflowed**:
  - When macOS throttled the background WebView so `shell_output_ack` paused, `HostedUiDispatcher::push_output` (`HOSTED_UI_CHANNEL_BOUND = 256` in `src-tauri/src/pty_tauri/hosted_ui.rs`) returned `false` and `on_output_chunk` permanently dropped `p.ui`, closed the `ParserCreditLedger` session, and sent `DetachUi` — with **no recovery trigger** when the WebView resumed or the user typed/focused the window.

## Solution

The pending fix on this branch hardens all four layers of the hosted PTY output/input pipeline so backpressure and UDS stalls degrade non-destructively and self-heal automatically:

1. **Daemon Half-Open Socket Elimination & Per-Session Burst Resync (`crates/kaya-pty-host/src/{ipc,server,server_dispatch,session,vt_state}.rs`, `src-tauri/src/pty_host_client/transport.rs`)**:
   - Both client and server UDS frame writers enforce `SO_SNDTIMEO` (`10s` default) and retry `EINTR` while bounding total wall-clock wait; when `kaya-pty-host`'s connection writer loop exits on error or timeout, it explicitly calls `stream.shutdown(Shutdown::Both)` so the client `HostConn` immediately observes EOF instead of lingering half-open.
   - Added `ConnUiGate` (`PER_SESSION_EVENT_CAP = 256` per session inside `EVENT_QUEUE_CAP = 1024`). When a single session exceeds its 256-frame share, it sets `overflow_dirty = true` without evicting sibling sessions or detaching its UI slot; once `after_writer_event` drains that session's inflight count to `0`, `try_flush_resync` atomically emits a lossless `VtState::sync_screen_chunk` (`\x1b[?1049h` / `\x1b[?1049l` + `screen.state_formatted()`) with sequence fencing (`min_live_seq`) so stale frames never overwrite the resync snapshot.

2. **Generation-Isolated Suspendable Credit Ledger & Proactive UDS Reconnect (`crates/kaya-core/src/pty/{dispatcher,parser_credit}.rs`, `src-tauri/src/pty_host_client/{conn,manager}.rs`, `src-tauri/src/pty_tauri/{hosted,hosted_lifecycle}.rs`)**:
   - Added `CreditGate::SuspendableLedger` and `ParserCreditLedger::{begin_dispatcher_generation, suspend_generation, reserve_for_generation, close_session_if_generation}`. Suspending an overflowed dispatcher generation reclaims its outstanding frame/byte credits and wakes the old worker thread to exit with **zero bogus `"eof"`**, while preserving the session's monotonic `next_seq` and active `consumer`.
   - `HostConn` invokes an `on_disconnect` callback whenever its UDS reader exits without `explicit_close`, spawning a deduplicated `pty-host-reconn` worker (`Mutex<HashMap<HostId, bool>>` tracking mid-reconnect secondary drops and `attaching_ui` transient hold-offs across `[25, 80, 200]` ms backoffs) to re-dial the surviving `kaya-pty-host` and reattach active/suspended UIs automatically. `resize_hosted_pane` also drops `ui_rpc_lock` before calling `reconnect_live_host_and_reattach_ui` to avoid self-deadlock.

3. **Non-Destructive `SuspendedUiState` Lifecycle & 5-Way Auto-Heal (`src-tauri/src/pty_tauri/{hosted,hosted_events,hosted_lifecycle,hosted_attach,hosted_reattach,hosted_ui}.rs`, `src-tauri/src/{pty_tauri,lib}.rs`)**:
   - On client channel overflow in `on_output_chunk`, `HostedRuntimeInner::suspended_ui` records `SuspendedUiState` atomically under `core.inner` (`HostedUiDispatcher::detach_preserving_ledger_seq`), preserving `HostedPaneGuiState::LiveGui(gui_sid)` ownership across `detach_ui_by_gui_session_id`, `close_hosted_session` (`GuiOnly`), `try_reattach_existing`, `shutdown_all`, and real `SessionExited` (which emits `"eof"` off `core.inner` lock and closes the ledger session).
   - `heal_suspended_pane` reattaches `AttachUi` on the **same `gui_session_id`** via five deduplicated triggers:
     1. `shell_output_ack` / `shell_output_reset` -> `notify_gui_consumer_ready` (lock-free `suspended_count == 0` fast path, `PASSIVE_HEAL_COOLDOWN = 250ms` anti-thrash guard);
     2. `make_hosted_writer_for_core` pre-`WriteInput` active heal so the first typed keystroke echoes;
     3. `resize_hosted_pane` pre-`Resize` active heal;
     4. `tauri::WindowEvent::Focused(true)` -> `heal_hosted_on_focus`;
     5. `reattach_active_ui_panes_for_host` after UDS reconnect.

4. **Frontend Blur / Visibility IME State Reset (`src/components/Terminal.tsx`)**:
   - Added `window` `blur` / `pagehide` and `document` `visibilitychange` (`document.hidden`) listeners that reset `isComposingRef.current = false`, clear `pendingCompositionEndReset` timers, and flush `releasePostCompositionKeyGate()` so an OS-aborted CJK composition can never wedge keyboard input.

## Why This Works

A detached PTY daemon splits terminal state across three asynchronous boundaries: `(1) PTY -> kaya-pty-host UDS writer`, `(2) UDS -> src-tauri HostedUiDispatcher`, and `(3) src-tauri -> WebView xterm parser credits`. Any backpressure Shedding mechanism that tears down an output link (`DetachUi` or channel drop) **must pair every shed transition with (a) full-duplex failure symmetry on sockets (`shutdown(Shutdown::Both)`), (b) preserved frontend session identity + monotonic credit sequence numbers, and (c) both passive (consumer ACK / window focus) and active (`WriteInput` / `Resize`) reattachment triggers**.

## Prevention

- **Never leave a multiplexed RPC+Event socket half-open**: if the server event-writer thread terminates on timeout or error while the RPC reader thread stays open, always call `shutdown(Shutdown::Both)` so clients fail over immediately rather than accepting blind writes with dead output.
- **Never call `ParserCreditLedger::close_session` on temporary UI backpressure**: `close_session` wipes `next_seq` and `consumer`, breaking subsequent frontend `shell_output_ack` calls for a still-mounted xterm tab; use `suspend_generation` + `begin_dispatcher_generation` on the same `gui_session_id` instead, and call `detach_preserving_ledger_seq` (not `detach`) if a staged self-heal dispatcher rolls back while the tab remains suspended.
- **Respect `ui_rpc_lock -> connect_gate -> history_seq -> core.inner` lock order during self-healing**: always reconnect a disconnected `HostConn` *before* acquiring a pane's `ui_rpc_lock`, because `reconnect_live_host_and_reattach_ui` acquires `ui_rpc_lock` across every live/suspended pane on that host.

## Related Issues

- `docs/solutions/runtime-errors/terminal-key-repeat-and-hosted-pty-quarantine-recovery.md` — companion invariants covering `HostConn` UDS framing, `PaneWriteDomain` input quarantine, and `Terminal.tsx` IME `Ctrl+C` handling.
