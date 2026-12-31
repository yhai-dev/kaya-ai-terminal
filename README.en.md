# kaya

> **The AI terminal built for AI developers**

[中文](./README.md) · [User Guide](./docs/PRODUCT.md) · [Privacy & Security](./docs/PRIVACY.en.md) · [Security Policy](./SECURITY.md) · [Contributing](./CONTRIBUTING.md)

> **Source-Available License (ELv2)**: This repository is licensed under the **[Elastic License 2.0 (ELv2)](./LICENSE)**. You may inspect, modify, and build Kaya from source, subject to the ELv2 limitations (no offering Kaya as a managed service and no circumventing license or access-control features). Trademarks are governed by [TRADEMARKS.md](./TRADEMARKS.md); third-party attributions live in [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md).

Kaya is an AI terminal for AI developers running on your own Mac. Built on top of a full native terminal (`zsh` on macOS), it integrates four core capabilities—**model management, coding-agent management, a local security gateway, and an AI brain**—in one workspace. Every tab owns an independent PTY so you can run and coordinate Claude Code, Codex, OpenCode, and Kimi Code in parallel.

## Core Capabilities & Full Terminal

| Capability | Summary |
|---|---|
| **Models & Providers** | Unified two-level model library (provider → model, 200+ catalog entries) supporting BYOK API keys, provider OAuth, custom OpenAI-compatible endpoints, and local Ollama; credentials stay in the OS keychain |
| **Coding-Agent Management** | Install, configure, and update Claude Code / Codex / OpenCode / Kimi Code; run agents in parallel tabs and coordinate via `@` or `/agents` |
| **Local Security Gateway** | Always-on internal loopback listener for Kaya chat and related model calls (zero direct fallback on failure); opt-in external coding-agent access with reversible outbound scrubbing and local protection logs |
| **AI Brain** | Explains commands, errors, and plans using terminal context; with Coding mode enabled and explicit per-tab approval, sends instructions to supported coding agents and coordinates handoffs |

**A full terminal is the foundation**: native `zsh`, shell profiles, aliases, tabs, split panes, Tab Overview, and macOS background terminal persistence (`kaya-pty-host`). See the [User Guide](./docs/PRODUCT.md) for full documentation and [docs/PRIVACY.en.md](./docs/PRIVACY.en.md) for the five-stage privacy architecture.

## Official Downloads

Signed and notarized **macOS Universal (Apple silicon + Intel)** installers are available from the official download pages:

- International: [yhai.dev/download](https://yhai.dev/download)
- China: [www.yunhouai.com/download](https://www.yunhouai.com/download)

> Starting with upcoming tagged releases, signed installers will also be mirrored to [GitHub Releases](https://github.com/yhai-dev/kaya-ai-terminal/releases).

Desktop Chat requires an official account and an active subscription or trial; plain terminal tabs remain available standalone.

## Building from Source & Development

### Prerequisites

- **Node.js 20+** (use `npm ci`, **not** `npm install` or `pnpm`)
- **Rust toolchain**: pinned in [`rust-toolchain.toml`](./rust-toolchain.toml) (`1.96.0`, including `rustfmt` and `clippy`)
- **macOS desktop builds**: Xcode Command Line Tools for Tauri 2 and native helpers

### Setup & Run

```bash
git clone https://github.com/yhai-dev/kaya-ai-terminal.git
cd kaya-ai-terminal

# Disable corepack so npm ci uses package-lock.json directly
corepack disable
npm ci

# (Optional) Fetch third-party coding-agent doc snapshots locally (gitignored, embedded on next build)
node scripts/fetch-agent-docs.mjs

# Start isolated dev mode (per-checkout profile HOME, ports, identifier, and keychain namespace)
npm run tauri:dev
```

### Verification & Build Commands

```bash
npx tsc --noEmit               # Frontend TypeScript typecheck
npm test                       # Node script tests + Vitest unit/integration suite
npm run test:e2e               # Playwright E2E (mock Tauri + mock LLM)
cargo fmt --all -- --check     # Rust formatting check
cargo test --workspace         # Full Rust workspace tests
npm run tauri build            # Local single-arch Tauri build check (unsigned)
```

### Headless CLI (`kaya-cli`)

`kaya-cli` is the headless terminal interface (Linux / macOS) sharing `kaya-core`. Install from source:

```bash
cargo install --path crates/kaya-cli
```

See [crates/kaya-cli/README.md](./crates/kaya-cli/README.md) for subcommands and configuration details.

## Repository Layout

```text
kaya-ai-terminal/
├── src/                      # React 19 + TypeScript + Vite frontend
├── src-tauri/                # Tauri 2 desktop host shell (IPC, auth, updater, menus)
├── crates/
│   ├── kaya-core/            # Tauri-free core: LLM loop, scrubbing pipeline, gateway, PTY, audit
│   ├── kaya-cli/             # Headless CLI (`kaya`)
│   ├── kaya-pty-protocol/    # Managed PTY host IPC protocol
│   ├── kaya-pty-host/        # macOS background PTY persistence daemon
│   └── kaya-agent-observer/  # Native coding-agent observation helper
├── docs/
│   ├── PRODUCT.md            # Bilingual user guide
│   ├── PRIVACY.md            # Privacy & security architecture (Chinese)
│   ├── PRIVACY.en.md         # Privacy & security architecture (English)
│   └── agents/*/INDEX.md     # Original Kaya agent indexes (snapshots fetched locally on demand)
└── tests/e2e/                # Playwright E2E suite
```

## Security & Contributing

- **Security vulnerabilities**: Do not open public issues for security bugs. Follow [SECURITY.md](./SECURITY.md).
- **Contributing**: Please read [CONTRIBUTING.md](./CONTRIBUTING.md) (including setup, tests, and the Contributor License Agreement) before opening a pull request.
- **License & Trademarks**: [LICENSE](./LICENSE) · [TRADEMARKS.md](./TRADEMARKS.md) · [THIRD_PARTY_NOTICES.md](./THIRD_PARTY_NOTICES.md)
