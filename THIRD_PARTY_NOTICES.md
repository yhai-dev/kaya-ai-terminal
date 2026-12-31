# Third-Party Notices and License Attributions

This software incorporates or relies on third-party open-source packages, metadata snapshots, and tooling. Each component remains subject to its respective license.

An audit of the locked dependency graphs (`Cargo.lock`: 724 crates; `package-lock.json`: 808 packages) confirms **zero GPL or AGPL production dependencies**.

## Embedded Metadata & Patched Packages

### 1. models.dev Provider Catalog
- **Used in:** `crates/kaya-core/data/provider_catalog.json`
- **Source:** [https://models.dev](https://models.dev) / [anomalyco/models.dev](https://github.com/anomalyco/models.dev)
- **License:** MIT License

```text
MIT License

Copyright (c) 2025 models.dev

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

### 2. LiteLLM Model Vision Capability Metadata
- **Used in:** `src/lib/data/litellmVision.json` (generated via `scripts/fetch-litellm-vision.mjs`)
- **Source:** [BerriAI/litellm](https://github.com/BerriAI/litellm) (`model_prices_and_context_window.json`, outside `litellm/enterprise/`)
- **License:** MIT License

```text
MIT License

Copyright (c) 2023 Berri AI

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

### 3. xterm.js (`@xterm/*`) with Runtime Patches
- **Packages:** `@xterm/xterm`, `@xterm/addon-fit`, `@xterm/addon-webgl`, `@xterm/headless`
- **Source:** [xtermjs/xterm.js](https://github.com/xtermjs/xterm.js)
- **License:** MIT License
- **Modification Notice:** This repository applies deterministic postinstall bugfix patches to `@xterm/xterm` and `@xterm/addon-webgl` via `scripts/patch-xterm.mjs` (covering buffer resize viewport invariants, scrollback follow/trim behavior, and WebGL atlas page cleanup).

```text
Copyright (c) 2017-2019, The xterm.js authors (https://github.com/xtermjs/xterm.js)
Copyright (c) 2014-2016, SourceLair Private Company (https://www.sourcelair.com)
Copyright (c) 2012-2013, Christopher Jeffrey (https://github.com/chjj/)

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

### 4. mcp-tauri-automation (Development / Test Only)
- **Used in:** `package.json` `devDependencies` (pinned commit `c34ceb2d5874f965e433cd12421098f5756c07c8`; not bundled into production desktop binaries)
- **Source:** [Radek44/mcp-tauri-automation](https://github.com/Radek44/mcp-tauri-automation)
- **License:** MIT License

## Weak-Copyleft and Notable Locked Dependencies

### Mozilla Public License 2.0 (`MPL-2.0`) Rust Crates
The following transitive Rust crates are licensed under `MPL-2.0` (file-level weak copyleft; unmodified upstream sources are available from crates.io and their upstream repositories):

| Crate | Version | License | Upstream Repository |
|---|---|---|---|
| `cssparser` | `0.36.0` | `MPL-2.0` | https://github.com/servo/rust-cssparser |
| `cssparser-macros` | `0.6.1` | `MPL-2.0` | https://github.com/servo/rust-cssparser |
| `dtoa-short` | `0.3.5` | `MPL-2.0` | https://github.com/upsuper/dtoa-short |
| `option-ext` | `0.2.0` | `MPL-2.0` | https://github.com/soc/option-ext |
| `selectors` | `0.36.1` | `MPL-2.0` | https://github.com/servo/stylo |

### Boost Software License 1.0 (`BSL-1.0`) & Multi-Licensed Crates

| Crate | Version | SPDX Expression | Elected License / Notes | Upstream Repository |
|---|---|---|---|---|
| `clipboard-win` | `5.4.1` | `BSL-1.0` | `BSL-1.0` (Windows target only) | https://github.com/DoumanAsh/clipboard-win |
| `error-code` | `3.3.2` | `BSL-1.0` | `BSL-1.0` | https://github.com/DoumanAsh/error-code |
| `ryu` | `1.0.23` | `Apache-2.0 OR BSL-1.0` | `Apache-2.0` | https://github.com/dtolnay/ryu |
| `r-efi` | `5.3.0`, `6.0.0` | `MIT OR Apache-2.0 OR LGPL-2.1-or-later` | `MIT` / `Apache-2.0` | https://github.com/r-efi/r-efi |

### Dual-Licensed npm Dev Dependencies

| Package | Version | SPDX Expression | Elected License / Notes |
|---|---|---|---|
| `jszip` | `3.10.2` | `MIT OR GPL-3.0-or-later` | `MIT` (development/test transitive dependency only; not bundled into production binaries) |

### Community Data License Agreement - Permissive - Version 2.0 (`CDLA-Permissive-2.0`) Rust Crates
The following locked Rust crates embed Mozilla WebPKI TLS root certificate data (used by `crates/kaya-core/src/net/proxy_ws.rs` and `tokio-tungstenite`) under `CDLA-Permissive-2.0`:

| Crate | Version | SPDX Expression | Upstream Repository |
|---|---|---|---|
| `webpki-root-certs` | `1.0.8` | `CDLA-Permissive-2.0` | https://github.com/rustls/webpki-roots |
| `webpki-roots` | `0.26.11` | `CDLA-Permissive-2.0` | https://github.com/rustls/webpki-roots |
| `webpki-roots` | `1.0.8` | `CDLA-Permissive-2.0` | https://github.com/rustls/webpki-roots |

```text
Community Data License Agreement - Permissive - Version 2.0

This is the Community Data License Agreement - Permissive, Version 2.0 (the "agreement"). Data Provider(s) and Data Recipient(s) agree as follows:

1. Provision of the Data

1.1. A Data Recipient may use, modify, and share the Data made available by Data Provider(s) under this agreement if that Data Recipient follows the terms of this agreement.

1.2. This agreement does not impose any restriction on a Data Recipient's use, modification, or sharing of any portions of the Data that are in the public domain or that may be used, modified, or shared under any other legal exception or limitation.

2. Conditions for Sharing Data

2.1. A Data Recipient may share Data, with or without modifications, so long as the Data Recipient makes available the text of this agreement with the shared Data.

3. No Restrictions on Results

3.1. This agreement does not impose any restriction or obligations with respect to the use, modification, or sharing of Results.

4. No Warranty; Limitation of Liability

4.1. All Data Recipients receive the Data subject to the following terms:

THE DATA IS PROVIDED ON AN "AS IS" BASIS, WITHOUT REPRESENTATIONS, WARRANTIES OR CONDITIONS OF ANY KIND, EITHER EXPRESS OR IMPLIED INCLUDING, WITHOUT LIMITATION, ANY WARRANTIES OR CONDITIONS OF TITLE, NON-INFRINGEMENT, MERCHANTABILITY OR FITNESS FOR A PARTICULAR PURPOSE.

NO DATA PROVIDER SHALL HAVE ANY LIABILITY FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING WITHOUT LIMITATION LOST PROFITS), HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE DATA OR RESULTS, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGES.

5. Definitions

5.1. "Data" means the material received by a Data Recipient under this agreement.

5.2. "Data Provider" means any person who is the source of Data provided under this agreement and in reliance on a Data Recipient's agreement to its terms.

5.3. "Data Recipient" means any person who receives Data directly or indirectly from a Data Provider and agrees to the terms of this agreement.

5.4. "Results" means any outcome obtained by computational analysis of Data, including for example machine learning models and models' insights.
```

## Full Dependency Inventory

Beyond the notices listed above, remaining locked Rust and JavaScript dependencies use permissive open-source and data licenses (such as `MIT`, `Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Unicode-3.0`, `Zlib`, `0BSD`, `CC0-1.0`, and `Unlicense`). The authoritative dependency inventory and exact versions are recorded in `Cargo.lock` and `package-lock.json`.
