# Project Context — Kaya (`yhai-dev/kaya-ai-terminal`)

> Authoritative architecture, toolchain, invariant, and hygiene reference distilled from `README.en.md`, `CONTRIBUTING.md`, `Cargo.toml`, `src-tauri/Cargo.toml`, `package.json`, `.github/workflows/ci.yml`, `.github/workflows/desktop-release.yml`, and `scripts/check-public-hygiene.mjs`.

## 1. Product & Architecture Overview

Kaya is an AI terminal for AI developers built on **React 19 + TypeScript + Vite** (frontend) and **Tauri 2 + Rust** (desktop host & workspace crates), licensed under **Elastic License 2.0 (ELv2)**.

```text
kaya-ai-terminal/
├── src/                      # React 19 + TypeScript + Vite frontend (xterm.js, Zustand, AI SDK, i18next)
├── src-tauri/                # Tauri 2 desktop host shell (IPC, OS keychain auth, updater, menus, deep-link)
├── crates/
│   ├── kaya-core/            # Tauri-free core: LLM loop, scrubbing pipeline, local security gateway, PTY, audit
│   ├── kaya-cli/             # Headless CLI (`kaya`) sharing kaya-core
│   ├── kaya-pty-protocol/    # Managed PTY host IPC protocol
│   ├── kaya-pty-host/        # macOS background PTY persistence daemon
│   └── kaya-agent-observer/  # Native coding-agent observation helper
├── scripts/                  # Build helpers, public hygiene gate, isolated dev/verify harnesses, test resource lock
├── tests/                    # Playwright E2E suite (`tests/e2e/`) and live scenarios (`tests/live/`)
└── docs/
    ├── PRODUCT.md            # Bilingual user guide
    ├── PRIVACY.md / .en.md   # Five-stage privacy & security architecture
    └── agents/*/INDEX.md     # Only these 4 original agent index files may be tracked
```

## 2. Toolchain & Local Development Rules

- **Node.js 20+**: Always install dependencies with `corepack disable && npm ci`. Never run `npm install` or `pnpm` (the lockfile source of truth is `package-lock.json`, and `postinstall` runs `node scripts/patch-xterm.mjs`).
- **Rust toolchain**: Pinned by `rust-toolchain.toml` (includes `rustfmt` and `clippy`).
- **Isolated desktop dev**: Run `npm run tauri:dev` (uses `scripts/tauri-dev-isolated.mjs` with isolated profile HOME, ports, app identifier, and keychain namespace). Avoid `tauri:dev:shared` alongside a production installation.
- **Dev feature gates**: `mock-auth` and `isolated-test` in `src-tauri/Cargo.toml` are **default OFF** and must never leak into release builds.
- **Optional agent reference snapshots**: `node scripts/fetch-agent-docs.mjs` fetches third-party docs into gitignored local paths only; never commit fetched snapshots.

## 3. Critical Invariants & Landmines

1. **Dual-Stack Privacy Pipeline Synchronization**:
   Any change to the privacy scrubbing/policy pipeline **must** keep Rust (`crates/kaya-core/src/llm/{policy,safety,scrub,user_input_guard}.rs`) and TypeScript (`src/lib/{runShellPolicy,safety,scrubber,userInputGuard}.ts`) strictly synchronized, and update `docs/PRIVACY.md` and `docs/PRIVACY.en.md`.
2. **5-File App Version Synchronization**:
   CI (`ci.yml` and `desktop-release.yml`) enforces strict version equality across:
   - `package.json`
   - `src-tauri/Cargo.toml`
   - `src-tauri/tauri.conf.json`
   - `src-tauri/tauri.intl.conf.json`
   - `src-tauri/tauri.intl.dev.conf.json`
   (Note: root `Cargo.toml` `[workspace.package]` has its own workspace crate version distinct from the desktop app version; follow `scripts/release-channels.mjs` closed-set release channel rules for `v*` tags.)
3. **Public Repository Hygiene (`node scripts/check-public-hygiene.mjs --strict`)**:
   - **No symlinks** anywhere in the tracked git tree.
   - **No forbidden key/cert extensions** (`.p12`, `.pem`, `.key`, `.cer`, `.p8`, `.mobileprovision`, `.keystore`, `.jks`).
   - **No personal macOS home paths**, non-placeholder Apple Developer ID CNs, cloud desktop instance IDs, local bogon emails, hardcoded internal staging hostnames, or unfilled public contact placeholders.
   - **No tracked files under `docs/agents/`** outside the 4 whitelisted `docs/agents/{claude-code,codex,kimi-code,opencode}/INDEX.md` files, and no scraped `<!-- source:` headers.
   - **No forbidden workflow directives** in `.github/workflows/` (no self-hosted runners, no `pull_request_target`, no signing cert secret names).
4. **Tauri Capabilities & Security Boundaries**:
   - `src-tauri/capabilities/` maintains a strict 5-permission tripwire; native plugins (`tauri-plugin-deep-link`, `tauri-plugin-updater`, `tauri-plugin-single-instance`, optional `tauri-plugin-wdio-webdriver`) are driven from Rust commands without expanding frontend IPC capabilities.
   - Local Security Gateway is fail-closed (zero direct fallback on failure); credentials remain in the OS keychain (`keyring`).
   - `src-tauri/src/lib.rs` explicitly installs the `ring` crypto provider for `rustls` at startup because workspace dependencies pull both `ring` and `aws-lc-rs`.
5. **Test Execution Gotchas**:
   - `kaya-cli` tests read stdin behavior and must be invoked with `< /dev/null` (`cargo test --locked -p kaya-cli -- --test-threads=2 < /dev/null`).
   - Frontend/Rust/E2E test scripts coordinate via `scripts/with-test-resource.mjs` resource locking to avoid overloading local machines.
   - `src-tauri` builds on macOS (`macos-15` in CI); Ubuntu PR runners run hygiene, TypeScript, script tests, Vitest, and Playwright E2E.

## 4. CI & Release Coordination

- **Existing CI (`.github/workflows/ci.yml`) & Shared Contract Routing (`.contract-paths`)**: Restricts PR triggers to `[opened, synchronize, reopened, ready_for_review]` (+ `merge_group`), skips non-bottom stack/draft PRs, routes `Frontend & Scripts` (production `build` + `build:intl`, deduplicated against `agent-pr-verify.yml`), `Playwright E2E` (`ubuntu-24.04`), and `Rust (macOS)` (`macos-15`) by changed subsystem while always preserving required status check job names, and declares `crates/kaya-pty-protocol/` + `src-tauri/capabilities/` in `.contract-paths` so contract PRs route directly to `tier=heavy` on open.
- **Release Anchor (`.github/workflows/desktop-release.yml`)**: Triggered on `push: tags: ["v*"]`. Verifies strict hygiene, 5-file version sync, and `scripts/release-channels.mjs`, then creates the GitHub Release anchor (`external-deploy` policy; local direct asset upload disabled). Official signed & notarized macOS Universal DMGs are built and attached separately by the external deployment pipeline.
