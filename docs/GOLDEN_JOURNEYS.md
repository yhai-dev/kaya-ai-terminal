# Golden Journeys — Kaya AI Terminal

> Permanent release-blocking golden smoke journeys executed against real packaged/compiled artifacts during `/ship-release` 4D verification (`S01..S05`).

### S01: Desktop Cold Launch, Main Workspace & Version Identity

- **Scope**: Cold-launch Kaya desktop app in an isolated profile `HOME`, verify main window mounts with interactive terminal + AI workspace chrome, zero startup console/runtime errors, and About/AppInfo matches target SemVer (`vX.Y.Z`).
- **Persistence**: Hard reload or fresh app restart against the same isolated `HOME` preserves workspace readiness and exact version identity.
- **Boundary**: Opening navigation/about views and clicking disabled or repeated navigation actions never throws uncaught exceptions or panics.

### S02: Interactive Terminal Session, Key-Repeat Safety & IME Manual Ctrl+C

- **Scope**: Run real shell commands inside an interactive terminal pane, verify live PTY output rendering, confirm synthetic key-repeat does not run away on key/focus transitions, and verify manual `Ctrl+C` works cleanly during IME/terminal interaction.
- **Persistence**: Reload/restart restores active terminal session continuity and tab/pane state without losing workspace integrity.
- **Boundary**: Empty input submission, invalid command exit codes, and rapid repeated key/interrupt input are handled without UI freeze or process panic.

### S03: Multi-Tab / Overview & Settings Configuration Persistence

- **Scope**: Create and switch workspace tabs (including Tab Overview view), open Settings (Terminal, Models, Agents, Privacy/Output Protection, About), and modify a persisted user preference (e.g., terminal/locale/UI setting).
- **Persistence**: Hard reload or app restart reads back the exact saved setting value from isolated storage without reverting to defaults.
- **Boundary**: Empty/out-of-range setting inputs and rapid tab/settings switches are rejected or clamped safely without errors.

### S04: Managed PTY Host Persistence & Live Reconnect Recovery

- **Scope**: Exercise the compiled `kaya-pty-host` daemon and client protocol end-to-end: create a hosted PTY session, send bounded input writes across frame boundaries, disconnect client transport while keeping the host alive, then auto-reconnect and reattach to observe live output and clean exit/EOF reconciliation.
- **Persistence**: Fresh client attachment after disconnect reads back live session identity, scrollback/replay continuity, and clean exit state.
- **Boundary**: Oversized/invalid frames, disconnected write attempts, and malformed control requests fail safely or recover without daemon panic.

### S05: Headless CLI (`kaya`) Cold Run, Config Persistence & Privacy Guard

- **Scope**: Execute the compiled `kaya` CLI binary in a clean sandbox `HOME`, verify `--version` / `--help`, persist configuration via `kaya config set` / `get`, and exercise CLI command execution and privacy scrubbing guards.
- **Persistence**: Re-running `kaya config` in a fresh process against the same sandbox `HOME` returns the exact persisted configuration.
- **Boundary**: Invalid subcommands, unknown config keys, and empty arguments exit non-zero cleanly with actionable errors and zero panics.
