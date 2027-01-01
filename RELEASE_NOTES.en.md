# Release Notes

> User-facing release notes in descending version order. Chinese edition: `RELEASE_NOTES.md`.
> Note: Official signed and notarized Kaya desktop installers are published for macOS Universal (Apple silicon + Intel).

## v4.0.0-rc.3 (2027-01-01)

**🐛 Fixes**

- **Terminal key-repeat runaway & IME manual `Ctrl+C`**. Prevented synthetic key-repeat loops from running away across focus and input state transitions, enabled manual `Ctrl+C` interruption during active IME composition, and aligned Windows selection copy with IME manual `Ctrl+C` detection.
- **Background PTY host (`kaya-pty-host`) write bounds & live auto-reconnect**. Bounded PTY writes, preserved framing across mid-frame IPC read slices, reset clean GUI rotation high-water marks, and added automatic live host reconnection on `WriteInput` with active pane reattachment, EOF emission for disconnect-exited panes, and pending orphan reconciliation.

## v4.0.0-rc.2 (2026-12-30)

**✨ New**

- **Public source-available release (ELv2)**. The Kaya desktop app, core engine, and CLI source code are now publicly available under the Elastic License 2.0 (ELv2) at [yhai-dev/kaya-ai-terminal](https://github.com/yhai-dev/kaya-ai-terminal).
- **Background terminal persistence enabled by default on macOS**. Quitting normally (⌘Q or closing the window), restarting, or upgrading Kaya keeps running terminals, fullscreen TUIs, and coding agents alive in a local background host and automatically reattaches live screens and scrollback on relaunch; closing an individual tab or pane explicitly terminates that session.
- **Quit and Stop All Terminals (⌥⌘Q) & background terminal controls**. Adds **Quit and Stop All Terminals** (⌥⌘Q) to the app menu, plus a **Background terminal persistence** section in Settings → Language & terminal to inspect status and active sessions, retry degraded connections, or stop all background terminals after confirmation.
- **Tab overview & live split-pane thumbnails**. Browse live read-only thumbnails of every tab and split pane in one view, filter by project, live Agent state, or keyword, and mask all previews with **Hide previews** while screen-sharing.
- **Create project or standalone terminals from overview**. Launch standalone terminals or project/worktree coding agents directly from Tab overview with optional unsent initial task drafts (never sent automatically).

**🚀 Improvements**

- **International domain switched to yhai.dev**. Updated international sign-in, update, usage, and website links to `yhai.dev`.
