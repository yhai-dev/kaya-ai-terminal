---
title: "AGY OSC 7501 Status Missing in Tab Bar and Dropped Across Hosted PTY Session Rotation"
date: 2027-01-02
category: runtime-errors
module: terminal-tabs-and-agy-status
problem_type: runtime_error
component: frontend
symptoms:
  - "Terminal top Tab bar (TabStrip) never showed orange waiting badge or localized status tooltip when AGY blocked on tool permission or user confirmation"
  - "Surviving hosted PTY sessions running AGY lost agyState after Kaya desktop hot-reattach until AGY emitted another OSC 7501 transition"
  - "Immediate agent_status_snapshot triggered by agent_appeared raced ahead of PtyState::reconcile_agy_status and observed agy_status as null"
root_cause: async_timing
resolution_type: code_fix
severity: high
tags:
  - antigravity-cli
  - osc-7501
  - tab-strip
  - pty-host
  - hot-reattach
  - watcher-ordering
---

# AGY OSC 7501 Status Missing in Tab Bar and Dropped Across Hosted PTY Session Rotation

## Problem

Unlike collaborative agents (such as Codex or Claude Code) whose status flows through `ObservationFeed` and `tui:interaction` screen polling, local Antigravity CLI (`antigravity-cli`, `isTerminalOnlyAgent`) reports turn states exclusively via closed-enum OSC 7501 (`idle | working | waiting | done | error`, where `state=blocked` for permission review or user confirmation maps to `waiting`). Four cross-layer gaps prevented AGY status and review/confirmation badges from rendering in the Terminal top Tab bar (`TabStrip`) and caused `agyState` to drop across watcher ticks and hosted PTY hot-reattach.

## Symptoms

- Running `agy` in a Terminal Tab showed no status tooltip or orange waiting indicator (`tab-waiting-badge`) on `TabStrip` even when AGY was blocked waiting for tool approval or user confirmation.
- On macOS hosted PTY (`kaya-pty-host`) hot-reattach, surviving AGY tabs lost `agyState` in `TabStrip`, `TabOverviewStatus`, and `AgentsSidebar` until AGY changed state again.
- Newly started AGY sessions (`including agy --no-server` or `agy --server`) could miss initial `agy_status` on the first `agent_appeared` snapshot or miss interactive CLI classification.

## What Didn't Work

- **Subscribing globally to `setPaneSessionId` inside `src/lib/runningAgents.ts` to auto-fetch `agentStatusSnapshot`**: Rejected because dozens of unit tests mutate `setPaneSessionId` synchronously with unmocked IPC stubs or strict `invokeMock` call-count assertions; firing implicit background IPC on every `setPaneSessionId` call breaks test isolation.
- **Forwarding OSC 7501 `msg=` or `title=` free text across IPC**: Rejected because `crates/kaya-core/src/pty/agy_status.rs` enforces a security boundary where only the closed `AgyTurnStatus` enum leaves the parser (`NoWire` invariant).
- **Letting `AgentStatusEntry.state` carry `"waiting"` or `"idle"` for `antigravity-cli`**: Rejected because terminal-only agents must keep collaborative `RunningAgentInfo.state === "running"` so AGY never enters `PendingDecisionsDrawer` or `handoffDispatch` idle queues.

## Solution

1. **Pre-emit watcher reconciliation & wire-state normalization (`src-tauri/src/interaction_watch_tauri.rs`, `src-tauri/src/pty_tauri/agy_status.rs`)**:
   - Run `PtyState::reconcile_agy_status` *before* emitting lifecycle `InteractionEvent`s (`agent_appeared` / `agent_exited`) in `spawn_interaction_watcher`, then publish reconciled statuses into `AgentStateRegistry` (`publish_reconciled_agy_statuses`) immediately after `RegistrySink` applies `agent_appeared` and before async cross-device `.await` calls.
   - Normalize `AgentStatusEntry.state` to `"running"` for `ANTIGRAVITY_CLI_ID` in `agent_status_entries_from_registry` (matching `agent_status_entries`) and in frontend `upsertFromEntry` (`src/lib/runningAgents.ts`).
2. **Coalesced hosted PTY hot-reattach refresh (`src/lib/runningAgents.ts`, `src/components/Terminal.tsx`)**:
   - Export microtask-coalesced `scheduleRunningAgentStatusRefresh()` from `src/lib/runningAgents.ts` and invoke it in `src/components/Terminal.tsx` specifically when a hosted `reattached` session lands its GUI `session_id` in Zustand (`if (reattached)` after `landed` verification).
3. **Terminal top Tab bar & Tab list parity (`src/components/TabStrip.tsx`, `src/components/AgentsSidebar.tsx`, `src/components/TabOverviewStatus.tsx`)**:
   - Derive session-verified `paneAgyState(paneId)` in `TabStrip.tsx`, feed `paneAgyState(pid) === "waiting"` into `waitingPaneId` (enabling `tab-waiting-badge` and split-pane click-to-focus), render localized `chat:antigravityState.*` in `tabTitle` without emitting `"unknown"` when `agyState` is absent, and treat live `RunningAgent` instances on `activePane` as foreground (`●`).
   - Derive `AgentsSidebar` card container state from `a.agyState`, add `.agents-pill--error` (`src/components/AgentsSidebar.css`), add `data-tone="error"` in `src/components/TabOverviewStatus.tsx` / `src/components/TabOverviewStatus.css`, and recognize `--no-server` / `--server` boolean flags in `antigravity_interactive_args` (`crates/kaya-core/src/agents/running.rs`).

## Why This Works

- **Eliminates the `agent_appeared` -> `agent_status_snapshot` race**: Because `PtyState::reconcile_agy_status` publishes into `AgyDisplay` before `TauriEventSink` emits `agent_appeared`, the WebView's immediate `agent_status_snapshot` IPC reads the already-reconciled `AgyStatus` in the same tick.
- **Bridges hosted PTY session-ID rotation (`hosted-bg-<uuid>` -> `hosted-<gui-uuid>`)**: Phase-1 background rehydration attaches surviving hosted panes under a temporary `hosted-bg-*` session ID while frontend `pane.sessionId` is still `""`. Coalescing a single `agent_status_snapshot` refresh once `Terminal.tsx` lands the real GUI `session_id` hydrates `agy_status` under matching `session_id` even when `AgyDisplay` does not re-emit an unchanged `(owner, state)` tuple.
- **Preserves the terminal-only collaborative boundary**: Keeping `RunningAgentInfo.state === "running"` while driving `TabStrip`, `AgentsSidebar`, and `TabOverviewStatus` strictly from session-matched `agyState` gives full UI visibility for AGY permission/confirmation blocks without leaking terminal-only sessions into collaborative chat drawers.

## Prevention

- Whenever an agent bypasses `ObservationFeed` (`isTerminalOnlyAgent`), check every UI consumer of `paneObservableState` (`TabStrip`, `TabOverviewStatus`, `AgentsSidebar`) to ensure it reads `RunningAgentInfo.agyState` directly rather than assuming `tui:interaction` `waiting` events exist.
- In unit tests for `antigravity-cli`, drive waiting states via `agy_status` / `applyAgyStatus` rather than synthetic `handleInteractionEvent({ kind: "waiting" })` calls, which production `InteractionWatcher::poll` and `App.tsx` never emit for terminal-only agents.
- When backend state splits across `AgentStateRegistry` and `PtyState` (`agy_display`), reconcile `PtyState` before emitting lifecycle events that trigger immediate frontend snapshot queries.

## Related Issues

- [terminal-key-repeat-and-hosted-pty-quarantine-recovery.md](terminal-key-repeat-and-hosted-pty-quarantine-recovery.md)
