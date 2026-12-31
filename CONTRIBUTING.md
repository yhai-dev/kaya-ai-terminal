# Contributing to Kaya

Thank you for your interest in contributing to Kaya (`yhai-dev/kaya-ai-terminal`).

## Local Development Setup

### Prerequisites
- **Node.js 20+** (use `npm ci` exclusively; do not use `npm install` or `pnpm`)
- **Rust 1.96.0+** (`rustup` with `rustfmt` and `clippy`)
- **Platform build tools** required by [Tauri v2](https://v2.tauri.app/start/prerequisites/)

### Install Dependencies & Run
```bash
npm ci
```

Run the desktop app in isolated dev mode:
```bash
npm run tauri:dev
```

For local desktop development without a configured staging auth backend, you can compile with the default-OFF `mock-auth` feature (for example `cargo check -p kaya --features mock-auth`), or authenticate via manual token paste in Settings → Account → Advanced.

### Optional: Build-Time Agent Reference Docs
This repository tracks only Kaya's 4 original `docs/agents/*/INDEX.md` files (third-party documentation snapshots are gitignored). If you want local builds to embed additional upstream reference pages, run:
```bash
node scripts/fetch-agent-docs.mjs
```

### Verification Commands
Before opening a pull request, run the relevant verification suites:
```bash
npx tsc --noEmit
npm test
cargo fmt --all -- --check
cargo test --workspace -- --test-threads=4
npm run test:e2e
node scripts/check-public-hygiene.mjs
```

## Pull Request Guidelines
- Keep PRs focused and scoped; include unit or regression tests for behavior changes.
- Any change to the privacy scrubbing/policy pipeline must keep Rust (`crates/kaya-core/src/llm/{policy,safety,scrub,user_input_guard}.rs`) and TypeScript (`src/lib/{runShellPolicy,safety,scrubber,userInputGuard}.ts`) implementations synchronized and update `docs/PRIVACY.md` / `docs/PRIVACY.en.md`.
- Never commit secrets, certificates, signing keys, personal home directory paths, or scraped third-party documentation snapshots.

## Contributor License Agreement (CLA)

By submitting a pull request, patch, or other contribution ("Contribution") to this repository, you agree to the following Inbound Contributor License Agreement with **Beijing Yunhou Intelligent Technology Co., Ltd.** ("Yunhou"):

1. **Copyright License:** You grant Yunhou and recipients of software distributed by Yunhou a perpetual, worldwide, non-exclusive, no-charge, royalty-free, irrevocable copyright license to reproduce, prepare derivative works of, publicly display, publicly perform, sublicense, and distribute your Contributions and such derivative works, including under the [Elastic License 2.0 (ELv2)](./LICENSE) and any commercial or alternative license offered by Yunhou.
2. **Patent License:** You grant Yunhou and recipients of software distributed by Yunhou a perpetual, worldwide, non-exclusive, no-charge, royalty-free, irrevocable patent license to make, have made, use, offer to sell, sell, import, and otherwise transfer the Work, where such license applies only to those patent claims licensable by you that are necessarily infringed by your Contribution(s) alone or by combination of your Contribution(s) with the Work to which such Contribution(s) was submitted.
3. **Authority & Originality:** You represent that you are legally entitled to grant the above licenses. If your employer(s) has rights to intellectual property that you create that includes your Contributions, you represent that you have received permission to make Contributions on behalf of that employer, or that your employer has waived such rights for your Contributions. You represent that each of your Contributions is your original creation (or clearly identifies any third-party work and its license).
4. **No Warranty:** You provide your Contributions on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
