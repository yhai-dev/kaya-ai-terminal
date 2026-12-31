# kaya-cli

A headless Linux/macOS CLI for the kaya LLM agent. The same Rust
core (`kaya-core`) that powers the Tauri desktop app, driven by
a pure-stdio REPL.

## Install

```bash
# From source (most reliable, no published crate yet)
cargo install --path crates/kaya-cli --bin kaya

# From a git clone
git clone https://github.com/yhai-dev/kaya-ai-terminal
cd kaya-ai-terminal
cargo install --path crates/kaya-cli --bin kaya

# Or use the pre-built release tarball + install.sh
# (default repo is yhai-dev/kaya-ai-terminal, set
# YUNHOU_REPO=your-org/kaya-ai-terminal for forks)
curl -fsSL https://raw.githubusercontent.com/yhai-dev/kaya-ai-terminal/main/install.sh | sh

# Build a release binary without installing
cargo build --release -p kaya-cli
cp target/release/kaya /usr/local/bin/
```

## Requirements

- **macOS**: ships with zsh by default.
- **Linux**: requires `zsh` to be installed for `probe_env` and the LLM's `run_shell` tool. Install via `apt install zsh` (Debian/Ubuntu) or `yum install zsh` (RHEL/Fedora). The kaya-cli itself runs without zsh (it falls back to `$SHELL` then `/bin/bash`), but the LLM's tool calls will fail without zsh available.

## Usage

```bash
# First-time setup — interactive wizard (picks provider / model /
# base_url / api_key for you):
kaya init

# Or set the api_key by hand and edit the rest later:
kaya config set llm.api_key sk-...

# Start the REPL (default subcommand)
kaya
> 你好
你好！...

# One-shot
kaya run "fix the failing test"

# Inspect / change config
kaya config show
kaya config get llm.model
kaya config path    # `where` only exists at the top level (prints config file path), not under `config`
```

The `install.sh` script bootstraps a commented config template at
`$HOME/.kaya/config.toml` on first install — `kaya init`
reads / overwrites that file. See
[`config.example.toml`](./config.example.toml) for the full template.

## Configuration

Config file location is unified across platforms to
`$HOME/.kaya/config.toml` — the same directory that
already hosts `audit/` / `conversations/` / `debug/` for the desktop
app. Previously the CLI followed XDG / macOS conventions
(`~/.config/kaya/config.toml` / `~/Library/Application Support/kaya/config.toml`),
which split the user's config from their data across two paths.
The 2026-06-22 unification puts everything under one tree, matching
the desktop app's `~/.kaya/` trust root.

Use `kaya config path` to print the resolved config file path on the
current host. (`kaya where` at the top level also prints this — both
work.) Pass `--config <path>` to point at a non-default file.

Example:

```toml
[llm]
api_key = "sk-..."
model = "deepseek-v4-flash"  # CLI default; the Tauri app agrees (post-v13)
thinking = false
scrub_level = "aggressive"  # round-54 (2026-06-25) default; valid values: aggressive | balanced | strict (matches frontend + Rust ScrubLevel)

[run_shell]
cwd = "~/work"
timeout_secs = 8
output_cap_bytes = 102400
shell = "/bin/zsh"  # optional; defaults to $SHELL
```

## Composition with tmux

The CLI is a pure-stdio program. Use tmux (or your terminal
emulator's native split) to manage layout:

```
$ tmux new -s dev
# Ctrl-b % to split horizontally

# Left pane: kaya
$ kaya

# Right pane: your shell
$ zsh
```

The CLI does **not** share a PTY with the user's shell. The user
runs their own shell in another tmux pane; the agent runs in
*its* pane.

## Flags

Global flags (apply to every subcommand):

- `--no-color` — strip ANSI codes (also respects the `NO_COLOR` env)
- `--show-reasoning` — print reasoning deltas inline (default: hidden)
- `--config <path>` — use a non-default config file
- `--version` / `--help`

## Keyboard shortcuts

In the REPL:

- `Ctrl+C` — abort current turn (first press), exit (second press)
- `Ctrl+D` — exit
- `\` at end of line — continue input on next line
- `↑` / `↓` — recall history
- `Enter` — submit

## Subcommands

| Subcommand | Purpose |
|---|---|
| `kaya` / `kaya chat` | Interactive REPL (default) |
| `kaya init` | Interactive first-time setup wizard |
| `kaya run <prompt>` | One-shot turn and exit |
| `kaya config show` | Print effective config as TOML |
| `kaya config get <key>` | Print a single dotted key |
| `kaya config set <key> <value>` | Set a value (string in v1) |
| `kaya config unset <key>` | Remove a key |
| `kaya config path` | Print the resolved config file path |
| `kaya where` | Same as `config path` |

## What this is NOT

`kaya-cli` is **not** a TUI. It does not draw panes, render images,
implement terminal multiplexing, ship a built-in shell, or wire
tool calls into your interactive shell. Use `tmux` / `iTerm2` /
`GNOME Terminal` for that. Audit and debug inspection live in the
desktop app's Settings UI today — the CLI focuses on driving the
agent loop from a terminal.

## License

Source-Available under the [Elastic License 2.0 (ELv2)](../../LICENSE).
