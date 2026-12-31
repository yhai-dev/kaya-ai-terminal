# e2e tests

Playwright runs against a **Vite dev server on an independent loopback port allocated for each run**, not the packaged Tauri app. Tauri commands and events are mocked through `helpers/tauri-shim.ts`, which injects a `window.__TAURI_INTERNALS__` stub before the page loads — `@tauri-apps/api`'s `invoke()` / `listen()` go through it transparently.

## Run

```bash
npm run test:e2e            # mock LLM + mock Tauri (default, no network, no .env needed)
npm run test:e2e:live       # mock Tauri but hit the real LLM in .env (consumes API quota)
```

The webServer in `playwright.config.ts` boots `npm run dev` automatically on its allocated port and never reuses an existing server, so parallel worktrees cannot accidentally test another checkout's code.

## What's covered

**31 spec files** (round-118, 2026-07-14). The Tauri shim
(`tests/e2e/helpers/tauri-shim.ts`) registers 20+ invoke handlers; every
Tauri command the frontend calls has direct e2e coverage.

### Core chat flow

- `chat.spec.ts` — text streaming, tool call render,
  dangerous command deny paths (policy + safety).
- `chat-session.spec.ts` — `<NewSessionButton>`
  aborts in-flight turn + resets conversation id so
  the next turn creates a fresh Rust conv.
- `chat-stop.spec.ts` — Esc / ⏹ button + IME-safe Enter
  submit.
- `cot.spec.ts` — reasoning capture into
  `Message.reasoning` + audit JSONL, `thinking=false`
  drops reasoning deltas, collapsible `ReasoningBlock`,
  `reasoningModel` empty → fallback warn.
- `user-input-guard.spec.ts` — user-input scrub+truncate
  pipeline at `runAgent` entry; locks `originalBytes`
  reflects RAW input bytes (not post-scrub) and the
  PEM-private-key whole-block redaction (round-19
  screenshot incident).
- `llm-abort.spec.ts` — `llm_abort` wire shape +
  snake_case `conversation_id` regression guard
  (round-39).
- `llm-tool-use-discipline.spec.ts` — round-117 dual
  ceiling (11 tool-bearing + 1 final = 12 base requests,
  12 accepted tool calls cap) + final-synthesis retry.
- `llm-turn-identity.spec.ts` — 回合身份透传(2026-10-25,
  PR #131 Task 4):mock `llm_chat` 把前端上行的
  `turn_id` / `inline_optimize_attempt_id` 透传到同会话的全部
  回合类事件(`turn_origin = desktop`),断言查
  `__YH_E2E__.getEmittedLlmEvents()`(wire)而不是只看 UI;
  含「换轮换身份」、无 llm_chat 的 legacy 无身份路径,以及
  IM 手工 fixture 自带来源不被改写。

### Live mode (skipped by default; `TEST_MODE=live` to enable)

- `deepseek-integration.spec.ts` — 3 baseline smoke
  tests against the real DeepSeek endpoint via `.env`.
- `chat-live.spec.ts` — **round-118 (2026-07-14)**
  12-test full matrix: M-1 / L-1 / D-1 / L-3a / L-3b /
  L-3c / L-4 / E-1 / W-5 / W-3 / W-6 / L-5. Real
  DeepSeek + Tavily API. W-3 / W-6 skip if
  `TAVILY_API_KEY` is missing from `.env`. Verifies
  round-118 BLOCKED_BASES prompt + cheat-sheet
  effectiveness end-to-end (LLM first tool_call
  avoids echo/printf). 12/12 passing.

### Tauri command wire shape

- `audit.spec.ts` — Settings → Audit tab empty state,
  session list, evaluate-button read-session call.
- `audit-write-report.spec.ts` — `audit_write_report`
  wire shape (session_id + report payload) + the
  path-traversal regression guard (round-15
  `validate_session_id`).
- `debug-capture.spec.ts` — 5 `debug_*` Tauri commands
  (write_turn, list_sessions, list_turns, read_turn,
  purge_all) + the `{ args: { ... } }` wire shape.
  Round-15 `validate_session_id` covered.
- `singletons.spec.ts` — 4 singleton Tauri commands
  (round-40): `close_shell_session` (bare primitive),
  `resize_shell` (wrapped), `get_home_dir` (no args),
  `llm_new_conversation` (no args).
- `persist-error-banner.spec.ts` — `llm_last_persist_error`
  banner UI + escalation-only (round-31) +
  cold-start re-show guard (round-38).

### Terminal / multi-tab

- `terminal.spec.ts` — xterm safe pass-through, Settings
  reactivity, shell disconnect/reconnect.
- `tabs.spec.ts` — multi-tab terminal lifecycle
  (round-75 / round-89 / round-91).
- `ime-overlay.spec.ts` — IME overlay keyboard input
  (29 chromium tests; macOS WKWebView untested in CI,
  see warning in CLAUDE.md; Phase 3b 起 WKWebView 特有
  workaround 按 isMacPlatform() 门控,e2e 宿主在 macOS
  上 UA 判定为 macos,断言的仍是 macOS 形态)。
- `terminal-pty-cols.spec.ts` — PTY cols at boot match
  measured cols (round-100 D1).
- `terminal-unicode.spec.ts` — Unicode / emoji / ZWJ
  rendering through xterm.
- `terminal-resize-clear.spec.ts` — resize clears
  scrollback.
- `reconnect-trigger.spec.ts` — dead shell reconnect.
- `scrollback-persistence.spec.ts` — per-tab scrollback
  log persistence (round-89 / round-91 strip).
- `cwd-restoration.spec.ts` — per-tab cwd via OSC 7
  (round-111).
- `history-persistence.spec.ts` — per-tab HISTFILE
  (round-111).
- `font-size-hotkey.spec.ts` / `font-change-clear.spec.ts` —
  terminal font hotkeys (round-98).
- `drag-storm-stabilize.spec.ts` — drag-storm
  stabilization regression.

### Settings + App-level

- `layout.spec.ts` — topbar layout (round-91: CwdBar
  removed).
- `search-providers.spec.ts` — Tavily `search_set_config`
  / `search_test_connection` / `tavily_search` /
  `tavily_extract` wire shape (mock; live tests in
  `chat-live.spec.ts` W-3 / W-6).
- `adaptation-probe.spec.ts` — runtime adaptation
  probe.
- `about.spec.ts` — 关于弹窗 / 检查更新弹窗(系统菜单
  `emitMenuAction` 驱动,About 极简 hero + UpdateDialog 状态机)。

## Not covered (out of scope)

- Real PTY (impossible in headless browser).
- Real Tauri window startup (requires WebDriver; brittle on macOS).
- Real LLM streaming (use `:live` if you must, but flaky by nature).

## Adding a test

1. Always call `installTauriShim(page)` in `beforeEach` — without it, `invoke()` rejects.
2. Pre-seed `localStorage` with an `apiKey` so the chat doesn't refuse to send.
3. Drive shell events via `window.__YH_E2E__.sendShellOutput`.
4. Drive LLM events via `window.__YH_E2E__.emitLlmEvent` (Rust `LlmEvent` payloads).

### App hotkeys in specs (platform-aware)

App-level hotkey presses must go through `helpers/hotkey.ts` — never
write `ControlOrMeta+*` for an app chord (on win32 runners it resolves
to bare Ctrl, which the Windows flavor deliberately passes through to
the PTY instead of triggering any app hotkey):

- `appChord(key)` — macOS → `Meta+{key}`; Windows → `Control+Shift+{key}`.
  Use physical key names: `KeyT` / `KeyW` / `KeyD`, **`Digit{N}`** for
  number keys (Windows reads `e.code` since Shift+digit gives symbol
  `e.key`), and `Equal` / `Minus` / `BracketLeft` / `BracketRight` for
  symbols. `appChord(key, { shift: true })` is the ⌘⇧ variant (no-op on
  Windows — shift is already part of the base chord).
- `appAltChord(key)` — the ⌘⌥ combos (pane navigation / TabStrip
  reorder): macOS → `Meta+Alt+{key}`; Windows → `Control+Alt+{key}`.
- Semantic (non-chord) presses stay literal: bare `Control+c` PTY
  pass-through tests, the OS paste shortcut (`ControlOrMeta+v`), etc.
  When the *expected behavior itself* differs by platform (e.g. bare
  Ctrl+C with no xterm selection writes `\x03` under the Windows
  flavor but nothing under macOS), branch the assertion on
  `IS_WINDOWS_HOST`.

## Running Real Integration Tests

**WARNING:** These tests call the real DeepSeek API and consume quota.

```bash
# 1. Ensure your .env has DEEPSEEK_API_KEY set correctly
# 2. Start the full app
npm run tauri dev

# 3. In another terminal, run integration tests
npm run test:e2e:live -- tests/e2e/deepseek-integration.spec.ts --reporter=line
```
