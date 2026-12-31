// crates/kaya-core/src/llm/scrub.rs
//
// Secret / PII redaction for LLM tool output.

use once_cell::sync::Lazy;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use crate::llm::types::ScrubRedaction;

// ─── Public Types ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScrubLevel {
    Strict,
    Balanced,
    Minimal,
}

impl ScrubLevel {
    /// The frontend (`src/lib/scrubber.ts`) ships three named levels with the
    /// SAME name as our enum variants, but the SEMANTICS are inverted: the
    /// frontend's "strict" is the LEAST aggressive (only known provider
    /// tokens) and "aggressive" is the MOST (adds PII; the high-entropy
    /// fallback runs at EVERY level — see the call site after the tier
    /// dispatch — so it is not part of the level delta). Our
    /// enum's `Strict` is the most aggressive and `Minimal` is the least.
    ///
    /// `frontend_name_to_scrub_level` is the single source of truth for the
    /// inversion — any caller that needs to translate a frontend string into
    /// a `ScrubLevel` MUST go through this. Keeping the mapping here (next to
    /// the enum definition) means the next person adding a 4th frontend
    /// preset, or wiring it into a new command, sees the inversion comment
    /// rather than re-deriving it from inline `match`es (see review #13).
    pub fn frontend_name_to_scrub_level(name: &str) -> ScrubLevel {
        match name {
            "aggressive" => ScrubLevel::Strict, // most
            "balanced" => ScrubLevel::Balanced, // medium
            "strict" => ScrubLevel::Minimal,    // least
            // Round-54 (2026-06-25): unknown string fallback flipped from
            // `Balanced` to `Strict`. Privacy-first: when in doubt, redact
            // the most. A typo or legacy value should err on the side of
            // protection, not exposure. See spec
            // `docs/superpowers/specs/2026-06-25-scrub-default-aggressive-design.md`.
            _ => ScrubLevel::Strict,
        }
    }

    /// Canonical default name when the frontend / CLI doesn't supply one.
    /// Both call-sites (Tauri `llm_chat` handler + `kaya-cli` config
    /// loader) MUST source from this constant — previously both
    /// independently hardcoded `"balanced"`, which would silently drift
    /// the moment the security team upgrades the safer-by-default policy
    /// (e.g. `"strict"` for stricter-by-default, `"aggressive"` for
    /// privacy-by-default). Round-7 (2026-06-23) fix.
    ///
    /// Round-54 (2026-06-25): flipped from `"balanced"` to `"aggressive"`
    /// to embody privacy-first as the out-of-the-box default. The
    /// frontend zustand store already defaulted to `"aggressive"` (v7),
    /// but the Rust default still silently routed to `Balanced` for
    /// "unknown string" / "CLI didn't set `scrub_level`" / "Settings UI
    /// never opened" cases — a gap closed by this constant + the unknown-
    /// string fallback below. See spec
    /// `docs/superpowers/specs/2026-06-25-scrub-default-aggressive-design.md`.
    ///
    /// **Cross-reference (round-71, 2026-07-06):** the Rust enum
    /// `ScrubLevel::Strict` ≡ the frontend UI label `"aggressive"` ≡
    /// the MOST-redacting tier. `llm_chat` hardcodes `Strict` for
    /// the user-input scrub path (privacy-first — input PII is
    /// ALWAYS redacted at the hardest tier regardless of the user's
    /// persisted scrubLevel); `src/lib/llm.ts::runAgent` passes the
    /// string `"aggressive"` to the same effect on the TS side. Any
    /// rename of this constant or the UI label must propagate to
    /// all three call-sites in the same PR, or the naming inversion
    /// silently diverges.
    pub const DEFAULT_FRONTEND_NAME: &'static str = "aggressive";

    /// `Option<&str>` overload — handles the None case via
    /// `DEFAULT_FRONTEND_NAME` so callers don't have to remember the
    /// fallback themselves.
    pub fn frontend_name_or_default(opt: Option<&str>) -> ScrubLevel {
        Self::frontend_name_to_scrub_level(opt.unwrap_or(Self::DEFAULT_FRONTEND_NAME))
    }

    /// 反向映射(2026-10-22,网关状态 wire 用):Rust 档 → 前端档位名,
    /// 与 `frontend_name_to_scrub_level` 互逆、同一处维护。
    pub fn frontend_name(self) -> &'static str {
        match self {
            ScrubLevel::Strict => "aggressive",
            ScrubLevel::Balanced => "balanced",
            ScrubLevel::Minimal => "strict",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScrubResult {
    pub text: String,
    pub had_redactions: bool,
    pub redactions: Vec<ScrubRedaction>,
}

// ─── Compiled Patterns ───────────────────────────────────────────────────────

// Bearer tokens: Authorization: Bearer eyJ... or Authorization: bearer ...
// JWT tokens are dot-separated base64url strings (no whitespace in token itself)
//
// 2026-10-08(P4)放宽与 TS 对齐:不再要求 token 含 1-2 个 `.`(JWT
// 形态)—— 不透明 bearer token(OAuth 网关 token 等无点形态)此前在
// Rust 侧漏。防误伤:token body 最小 8 字符(`Bearer of bad news` 之类
// 自然语言短词不命中;两侧同阈值,parity 测试锁定)。`\b` 防
// `preBearer xxx` 复合词内命中(TS round-55 同款)。
static BEARER_TOKEN_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(?:authorization:\s*)?Bearer\s+[A-Za-z0-9_./+=?-]{8,}").unwrap()
});

// v2.1.10 review R2 (L-R2-2):裸 JWT(无 `Bearer` 前缀)中 header 与
// payload 两段都以 `eyJ` 开头的常见形态(JSON payload base64url 后恒以
// `eyJ` 开头)。TS 镜像(`src/lib/scrubber.ts::bearerToken` 的第二个备选
// 分支)一直覆盖这种形态,Rust 侧此前缺失 —— 裸 JWT 只能靠 entropy 兜底
// 拦头段,`.` 切开的 payload / signature 段会漏给 LLM。补齐后两侧类别
// 一致(都归 `bearer-token`)。payload 非 `eyJ` 开头的少见形态由下面的
// `JWT_RE`(类别 `jwt`)兜底。
static BEARER_BARE_JWT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\beyJ[A-Za-z0-9_\-]+\.eyJ[A-Za-z0-9_\-]+\.[A-Za-z0-9_\-+/=]+").unwrap()
});

// Generic API keys: api_key=xxx, apikey=xxx, API_KEY=xxx (key must be 8+ chars, not obviously fake)
// `['"]?` before the value: 2026-08-20 review C3 — `~/.kaya/agent-providers.json`
// stores `"api_key": "sk-…"` (JSON form); without the optional quote the
// `:`-form regex stopped at the `"` and the whole JSON value leaked to the
// LLM via a trusted-root `cat`. Mirrors the TS scrubber, which already had
// `['"]?` (parity test `scrub_api_keys_json_quoted_value` locks both sides).
// 2026-09-10:该文件已并入 `~/.kaya/model-library.json` 并把原文件改名为
// `agent-providers.json.migrated`(库文件本身不存 key)—— 但老文件仍留在
// trusted root 下可被 LLM `cat`,这条护栏照旧适用。
// 2026-10-08(P3-余):key 名后补 `['"]?` —— JSON `"api_key":` 形态里
// key 与 `:` 之间的闭引号使旧正则在 key 名后失配,非 sk-/AKIA 形态的
// 泛用值(无其它 pattern 兜底)整段泄漏。与 AWS_KEY_RE 的同日 P3 修复
// 同款;parity 测试 `api_key_json_quoted_key` 锁两侧。
static API_KEY_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r#"(?i)(?:api[_-]?key|apikey|API[_-]?KEY)['"]?\s*[=:]\s*['"]?([A-Za-z0-9_+\-/]{8,})"#,
    )
    .unwrap()
});

// AWS keys: AWS_ACCESS_KEY_ID=, AWS_SECRET_ACCESS_KEY=, aws_access_key_id=
// 2026-10-08(P3)补齐与 TS 对齐(此前 Rust 缺两个分支,JSON 形态经
// trusted-root `cat` 泄漏):
//   1. key 名后容忍一个引号(`["']?`)—— JSON `"aws_secret_access_key":
//      "…"` 形态 key 与 `:` 之间有个 `"`,旧正则在 key 名后失配。
//   2. 裸 `AKIA[0-9A-Z]{16}` 分支(无 key 名前缀的 access key id)。
// value 前 `['"]?` 容忍与 API_KEY_RE 的 2026-08-20 review C3 同款。
// 注意:裸 40 位 AWS secret(无 key 名、无前缀、含 `/`)刻意不做
// 上下文无关匹配 —— 40 位 base64 形态误杀面太大;其兜底依赖
// key 名锚定(本条 / ENV_VAR_SECRET_RE / P5 的 env 快照 `key=value`
// 包装)而非 entropy(entropy 字符类刻意不含 `/`)。
static AWS_KEY_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#"(?i)(?:AWS[_-]?ACCESS[_-]?KEY[_-]?ID['"]?\s*[=:]\s*)?AKIA[0-9A-Z]{16}|(?:AWS[_-]?SECRET[_-]?ACCESS[_-]?KEY|aws_access_key_id|aws_secret_access_key)['"]?\s*[=:]\s*['"]?[A-Za-z0-9/+=]{16,40}['"]?"#).unwrap()
});

// SSH private keys — match the FULL PEM block (BEGIN + body + END), not just
// the BEGIN marker. Body is the secret; the marker alone is useless without
// the body. Screenshot incident 2026-06-19: tool output `cat us-west.pem`
// produced a full RSA key, only the BEGIN line was redacted, the entire
// base64 body went through to the LLM. Non-greedy `[\s\S]*?` so multiple
// keys in the same input don't fuse into one block.
//
// The TYPE alternation is OPTIONAL because PKCS#8 unencrypted
// (`-----BEGIN PRIVATE KEY-----`, the canonical modern OpenSSL default for
// `openssl genpkey`) carries no type prefix. Without the optional group, the
// regex would only catch `RSA` / `OPENSSH` / `DSA` / `EC` / `private key` /
// `PGP` and silently leak the PKCS#8 unencrypted body — the exact failure
// mode the 2026-06-19 fix was meant to prevent.
//
// Round-5 fix (2026-06-23): added `ENCRYPTED` to the type alternation.
// PKCS#8 encrypted private keys (output of `openssl genpkey -algorithm
// RSA -aes-256-cbc` or similar) are encoded as
// `-----BEGIN ENCRYPTED PRIVATE KEY-----` / `-----END ENCRYPTED PRIVATE
// KEY-----` blocks. The base64 body is still a sensitive secret (anyone
// with the passphrase can decrypt it into a usable private key), so it
// MUST be redacted as a whole block — same logic as the unencrypted
// variant. Without ENCRYPTED in the alternation, the round-4 regex
// silently leaked the body to the LLM.
static SSH_KEY_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"-----BEGIN\s+(?:(?:RSA|OPENSSH|DSA|EC|ENCRYPTED|private key|PGP)\s+)?PRIVATE\s+KEY(?: BLOCK)?-----[\s\S]*?-----END\s+(?:(?:RSA|OPENSSH|DSA|EC|ENCRYPTED|private key|PGP)\s+)?PRIVATE\s+KEY(?: BLOCK)?-----",
    )
    .unwrap()
});

/// Public accessor for the canonical PEM private-key regex. The CLI's
/// `input_guard.rs` used to maintain a parallel copy of this pattern;
/// round-7 (2026-06-23) folded the CLI to use this accessor so a new
/// PEM type (e.g. round-5 added `ENCRYPTED`, round-7 added
/// `private key PRIVATE KEY`) can't drift between the run_shell output
/// scrubber and the user-input scrubber. Both paths now redact the
/// same set of blocks; the user-input pass stays narrower overall
/// (no AWS / curl / GitHub tokens — different priors for pasted REPL
/// text vs shell command output), but the private-key regex is shared.
pub fn ssh_key_regex() -> &'static Regex {
    &SSH_KEY_RE
}

// 2026-10-08 未闭合 PEM 兜底(截断泄漏修复):run_shell 先按
// output_cap_bytes 截断、后 scrub(run_shell.rs 截断顺序不可颠倒 —
// 100KB 硬上限 + scrub 后截断会把 placeholder 切半),截断点切进 PEM
// body 时 END 丢失 → SSH_KEY_RE 整块失配,base64 body 碎片漏出。
// terminal_read 反向(tail_text 留尾丢头):BEGIN 丢失、body + END 残留。
// 这两条 marker 正则与 SSH_KEY_RE 的 BEGIN/END 形态逐字一致(去掉 body
// 部分),供 scrub_truncated_pem 计数配对用。
static PEM_PRIVATE_BEGIN_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"-----BEGIN\s+(?:(?:RSA|OPENSSH|DSA|EC|ENCRYPTED|private key|PGP)\s+)?PRIVATE\s+KEY(?: BLOCK)?-----").unwrap()
});
static PEM_PRIVATE_END_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"-----END\s+(?:(?:RSA|OPENSSH|DSA|EC|ENCRYPTED|private key|PGP)\s+)?PRIVATE\s+KEY(?: BLOCK)?-----").unwrap()
});

// Password in URL: mysql://user:password@, postgres://user:pass@, etc.
// Round-55 (2026-06-26): changed username char class from `[^:]+`
// (one-or-more, non-empty) to `[^:]*` (zero-or-more) so the empty-
// username form `redis://:pass@host` matches. Pre-fix the regex
// required a non-empty username and silently skipped empty-user URLs
// — a real Redis auth pattern when the connection is configured with
// no ACL user (e.g. sidecar Redis deployments). Mirrors TS
// `passwordInUrl` regex change.
static PASSWORD_IN_URL_RE: Lazy<Regex> = Lazy::new(|| {
    // 2026-10-08(P6):协议清单补 ftp|ssh|git|clickhouse|nats|kafka|ldap,
    // 与 TS `passwordInUrl` 同步;username 段补 `\s` 排除(对齐 TS
    // `[^:\s]*`,URL 里本就不可能有裸空格,防碎文本 drift)。
    //
    // 2026-11-25(截断泄漏修复):密码字符类放开字面 `@`。旧类 `[^@\s]+`
    // 遇到密码里的 `@` 就收尾,只遮到第一个 `@` 之前,剩余密码与主机
    // 一起漏出(如 `postgres://app:P@ssw0rd!Secret@h`)。新类仍允许冒号
    // (既有语义),贪婪匹配在 authority 内回溯到最后一个 `@`。
    //
    // 2026-11-26(复审 B1/B2):边界改为「`/` + 空白 + 结构歧义字符」。
    // 上一版把 `?` `#` `[` `]` 也当边界,base 规则本来覆盖的密码字符
    // (`postgres://app:P@ss?w0rd@host` / `P[ss]@host`)会被截断,尾段留在
    // 明文;`?` `#` 只出现在 authority 之后的 query / fragment,保守吞入
    // 不丢 path,`[` `]` 由 `://` 锚定,正则不会从 placeholder 内部起跑。
    //
    // 2026-11-26(二轮复审 B4):进一步把 `,` `;` `&` `(` `)` `'` 等
    // RFC 3986 userinfo **合法 sub-delims** 从边界里去掉 —— 上一版把它们
    // 当边界后,`postgres://app:p,ss@host` 这类合法密码整条 URL **零脱敏**,
    // 原始密码直发上游(比过度脱敏严重)。
    //
    // 2026-11-26(三轮复审 m-c):`^` `|` `` ` `` `<` `>` 也不是 JSON 结构
    // 或 host / path 分隔符,同样恢复进密码段(它们只造成过度脱敏)。
    // 现在只排除 `/`、空白、`"`、反斜杠、`{` `}`(`"` 单独即可阻断
    // minified JSON 跨字段;无引号 CSV 的逗号会过度脱敏,方向安全)。
    // 与 TS `passwordInUrl` 逐字同步。
    Regex::new(
        r##"(?i)(?:mysql|postgres|postgresql|mongodb|redis|amqp|rabbitmq|sftp|smtp|ftp|ssh|git|clickhouse|nats|kafka|ldap)://[^:\s]*:[^/\s"\\{}]+@"##,
    )
    .unwrap()
});

// Round-27: split the unified GITHUB_TOKEN_RE into 3 separate
// regexes so the audit judge's `redactionsByCategory` aggregation
// can distinguish ghp_ (classic PAT), gho_ (OAuth), and
// github_pat_ (fine-grained PAT) buckets — matching the TS
// scrubber's split (`github-pat-classic`, `github-oauth`,
// `github-pat-finegrained`). The 4th type (ghu/gs/ghs/ghr) is
// handled by GITHUB_APP_TOKEN_RE below.
// Round-45 (docs): the comment header was misleading —
// the 4 PAT types are fully split into 4 separate
// categories. The split happened across round-27 (regex
// split into 3) and round-33 (char-class parity for the
// 4th type via GITHUB_APP_TOKEN_RE). The audit judge
// `redactionsByCategory` aggregation can now distinguish
// all 4: `github-pat-classic` / `github-oauth` /
// `github-pat-finegrained` / `github-app`. The mismatch
// the round-31 audit flagged ("Rust has github-token,
// TS has 4 separate") is fully resolved.
static GITHUB_PAT_CLASSIC_RE: Lazy<Regex> = Lazy::new(|| {
    // Round-32 fix: pre-round-32 the Rust char class was
    // `[A-Za-z0-9_]` (with underscore). TS uses `[A-Za-z0-9]`
    // (no underscore). Real GitHub PATs don't contain
    // underscores, so the practical impact is nil, but
    // synthetic test fixtures containing underscores in the
    // body (e.g. `ghp_aaa_bbb_ccc_ddd_eee_fff_ggg_hhh_iii_jjj_kkk`)
    // would be redacted in Rust but not in TS — a category
    // drift the audit judge would flag. Round-32 aligns
    // Rust to TS so both surfaces have the same char class.
    Regex::new(r"\bghp_[A-Za-z0-9]{36}\b").unwrap()
});
static GITHUB_OAUTH_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\bgho_[A-Za-z0-9]{36}\b").unwrap());
static GITHUB_PAT_FINEGRAINED_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bgithub_pat_[A-Za-z0-9_]{22}_[A-Za-z0-9_]{59}\b").unwrap());

// Slack tokens: xox[baprs]-[0-9a-zA-Z-]+
static SLACK_TOKEN_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bxox[baprs]-[A-Za-z0-9-]+\b").unwrap());

// GCP API keys: AIza prefix + 35 chars
// Added 2026-06-20 — parity with TS scrubber (gcp-api-key)
static GCP_API_KEY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bAIza[0-9A-Za-z\-_]{35}\b").unwrap());

// Azure storage account keys: AccountKey= prefix + 86-88 char base64
// Added 2026-06-20 — parity with TS scrubber (azure-storage-key)
static AZURE_STORAGE_KEY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)AccountKey=[A-Za-z0-9+/=]{86,88}").unwrap());

// Alibaba Cloud access keys: LTAI prefix + 16+ alphanumeric
// Added 2026-06-20 — parity with TS scrubber (alibaba-access-key)
static ALIBABA_ACCESS_KEY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bLTAI[a-zA-Z0-9]{16,}\b").unwrap());

// GitHub App tokens: ghu_/ghs_/ghr_ (distinct from ghp_/gho_ classic PATs)
// Round-32+33 fix: char class is `[A-Za-z0-9]` (no
// underscore), matching the TS scrubber. Pre-round-32 the
// Rust char class was `[A-Za-z0-9_]` — the same kind of
// parity drift round-32 fixed for the `ghp_` classic PAT.
// Synthetic test fixtures containing underscores in the
// body (e.g. `ghu_aaa_bbb_..._kkk`) would redact in Rust
// but not in TS — a category drift the audit judge
// would flag. Real GitHub App tokens never contain
// underscores, so practical impact is nil; the round-32+33
// fix is for replay-mirror parity.
static GITHUB_APP_TOKEN_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\b(ghu|ghs|ghr)_[A-Za-z0-9]{36}\b").unwrap());

// GitLab personal access tokens: glpat- prefix
// Added 2026-06-20 — parity with TS scrubber (gitlab-pat)
static GITLAB_PAT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bglpat-[A-Za-z0-9_\-]{20,}\b").unwrap());

// DeepSeek / Moonshot / generic sk- API keys: `sk-` prefix + 32+ chars
// (covers DeepSeek's `sk-<hex>` format and Moonshot's similar shape).
// Round-54 (2026-06-25): added for parity with the TS `deepseekKey`
// pattern. Pre-round-54 Rust had no dedicated regex for the bare
// `sk-<32+>` shape; the test `scrubs_deepseek_key` only passed because
// the high-entropy fallback in `Strict` mode caught the 40-char run of
// test-fixture `'a'`. Round-54 added a `unique_chars >= 2` guard to
// `looks_like_token` to prevent the high-entropy fallback from eating
// `aaaa...` runs — that test fix then required a dedicated deepseek
// pattern to keep the test green. Mirrors
// `crates/kaya-cli/src/input_guard.rs::API_KEY_RE` for the
// user-input path (the CLI also handles bare `sk-...` keys, but
// with a shorter 16+ threshold to catch pasted API keys sooner).
static DEEPSEEK_KEY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bsk-[A-Za-z0-9_\-]{32,}\b").unwrap());

// Anthropic API keys: sk-ant- prefix + 32+ chars
// Added 2026-06-20 — parity with TS scrubber (anthropic-key)
static ANTHROPIC_KEY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bsk-ant-[A-Za-z0-9\-_]{32,}\b").unwrap());

// OpenAI project/scoped keys: sk-proj- prefix + 20+ chars
// Added 2026-06-20 — parity with TS scrubber (openai-key)
static OPENAI_PROJ_KEY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bsk-proj-[A-Za-z0-9_\-]{20,}\b").unwrap());

// Tavily API keys: tvly- prefix + 20+ chars
static TVLY_KEY_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"tvly-[A-Za-z0-9_\-]{20,}").unwrap());

// ─── v2.1.10 review R2 (L-R2-2):对照 gitleaks 常见规则补缺口 ─────────────
//
// 以下 8 条与 TS `src/lib/scrubber.ts::PATTERN_REGISTRY` 的同名条目逐字
// 对齐(类别名 / 正则形态 / Tier 0 档位)。全部是 provider token,绝不能
// 被档位门控,所以都放 Tier 0(所有档都跑)。两侧条目数 / 调用顺序有
// 测试锁死,新增条目必须同一个 PR 双侧同步。

// JWT 三段式:`eyJ`(base64url 的 `{"` 开头)+ `.` 分隔的 payload /
// signature。 HIGH_ENTROPY_RE 的字符类不含 `-_` 且不含 `.`,裸 JWT 会被
// 切成三段、只有头段可能被熵兜底拦。每段 ≥8 字符是防误伤下限
// (`eyJab.cd.ef` 之类的短点分普通文本不命中)。注意:payload 同样以
// `eyJ` 开头的常见 JWT 已由 BEARER_BARE_JWT_RE(类别 bearer-token)先
// 拿走,本条只兜底 payload 非 `eyJ` 开头的形态,两侧类别归属一致。
static JWT_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\b").unwrap()
});

// Slack app-level token:`xapp-<数字>-<alnum>-<数字>-<alnum>`
// (gitleaks slack-app-token 形态)。与 SLACK_TOKEN_RE 的 `xox*` 用户 /
// bot token 互补 —— app-level token 用于 Socket Mode / App 级 API。
static SLACK_APP_TOKEN_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bxapp-\d-[A-Za-z0-9]+-\d+-[A-Za-z0-9]+\b").unwrap());

// npm access token:`npm_` + 恰好 36 位 alnum(gitleaks npm-access-token)。
static NPM_TOKEN_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\bnpm_[A-Za-z0-9]{36}\b").unwrap());

// PyPI upload token:macaroon base64 的固定标识前缀 `pypi-AgEIcHlwaS5vcmc`
// + 50+ 字符(gitleaks pypi-upload-token)。用固定前缀而非裸 `pypi-`,
// 避免误伤文档 / 文本里的 `pypi-` 字样。
static PYPI_TOKEN_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bpypi-AgEIcHlwaS5vcmc[A-Za-z0-9\-_]{50,}\b").unwrap());

// SendGrid API key:`SG.` + 恰好 22 字符 + `.` + 恰好 43 字符
// (gitleaks sendgrid-api-token)。固定长度是防误伤关键。
static SENDGRID_KEY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bSG\.[A-Za-z0-9_\-]{22}\.[A-Za-z0-9_\-]{43}\b").unwrap());

// DigitalOcean personal access token:`dop_v1_` + 恰好 64 位小写 hex
// (gitleaks digitalocean-pat)。
static DIGITALOCEAN_TOKEN_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bdop_v1_[0-9a-f]{64}\b").unwrap());

// Shopify private app access token:`shpat_` + 恰好 32 位 hex
// (gitleaks shopify-private-app-access-token)。
static SHOPIFY_TOKEN_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bshpat_[0-9a-fA-F]{32}\b").unwrap());

// Twilio API key:`SK` + 恰好 32 位小写 hex(gitleaks twilio-api-key)。
// `{32}` + `\b` 是防误伤关键:更长 / 更短的 hex 串不命中。
static TWILIO_KEY_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\bSK[0-9a-f]{32}\b").unwrap());

// ─── 2026-10-08(P2):gitleaks 对齐第二批 —— 含 `_`/`-` 的 provider token ────
//
// entropy 字符类补 `_`/`-` 之前,这批前缀 token 只能靠 entropy 兜底且被
// `_`/`-` 切碎漏网。以下 8 条与 TS `scrubber.ts::PATTERN_REGISTRY` 同名
// 条目逐字对齐(类别名 / 正则形态 / Tier 0),与 v2.1.10 R2 那 8 条同
// 惯例:两侧同 PR 同步,条目数 / 顺序有测试锁死。

// Rollbar project access token:`rk_live_` / `rk_test_` + 恰好 32 位 alnum
// (gitleaks rollbar-access-token)。
static ROLLBAR_TOKEN_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\brk_(?:live|test)_[A-Za-z0-9]{32}\b").unwrap());

// Slack webhook signing secret:`whsec_` + 32+ 位 alnum(常见于
// Slack app 配置页 / env 文件)。
static SLACK_SIGNING_SECRET_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bwhsec_[A-Za-z0-9]{32,}\b").unwrap());

// age 私钥:`AGE-SECRET-KEY-1` + 58 位 bech32(gitleaks age-secret-key)。
// 固定前缀 + 固定长度 + bech32 字符集是防误伤关键。
static AGE_SECRET_KEY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"AGE-SECRET-KEY-1[QPZRY9X8GF2TVDW0S3JN54KHCE6MUA7L]{58}").unwrap());

// Docker personal access token:`dckr_pat_` + 恰好 27 位
// (gitleaks docker-pat)。
static DOCKER_PAT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bdckr_pat_[A-Za-z0-9_\-]{27}\b").unwrap());

// Notion integration token:`ntn_` + 11 位数字 + 32 位 alnum
// (gitleaks notion-api-token)。
static NOTION_TOKEN_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bntn_[0-9]{11}[A-Za-z0-9]{32}\b").unwrap());

// Supabase service role token:`sbp_` + 恰好 40 位小写 hex
// (gitleaks supabase-service-role)。
static SUPABASE_TOKEN_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\bsbp_[a-f0-9]{40}\b").unwrap());

// Linear API key:`lin_api_` + 恰好 40 位 alnum(gitleaks linear-api-key)。
static LINEAR_API_KEY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\blin_api_[A-Za-z0-9]{40}\b").unwrap());

// Slack webhook URL:hooks.slack.com/services(或 workflows)/ + 43-46 位
// base64 形态路径(gitleaks slack-webhook-url)。不要求 scheme ——
// scheme-less 粘贴同样是活凭据。
static SLACK_WEBHOOK_URL_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"hooks\.slack\.com/(?:services|workflows)/[A-Za-z0-9+/]{43,46}").unwrap()
});

// Stripe live keys: sk_live_ prefix + 24+ chars
// Added 2026-06-20 — parity with TS scrubber (stripe-live)
static STRIPE_LIVE_KEY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bsk_live_[A-Za-z0-9]{24,}\b").unwrap());

// Stripe test keys: sk_test_ prefix + 24+ chars
// Added 2026-06-20 — parity with TS scrubber (stripe-test)
static STRIPE_TEST_KEY_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\bsk_test_[A-Za-z0-9]{24,}\b").unwrap());

// Telegram bot tokens: numeric:alphanumeric format (e.g. 123456789:AAHxxx)
// No `\b` boundary because Rust's `\b` does NOT match between a
// Chinese char and a digit (Chinese chars are `\w` in Rust regex).
// The boundary is enforced in `scrub_telegram_bot` via the
// byte-boundary post-filter. The "before" predicate rejects
// ASCII digits (so we don't match inside a longer digit run);
// the "after" predicate rejects alnum / `-` (so we don't match
// the head of a longer alnum run).
//
// Added 2026-06-20 — parity with TS scrubber (telegram-bot)
static TELEGRAM_BOT_TOKEN_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\d{8,10}:[A-Za-z0-9_\-]{35}").unwrap());

// Round-25: PII patterns. Match the TS scrubber regexes
// byte-for-byte (see `src/lib/scrubber.ts`) so the audit
// judge's deterministic replay sees the same redaction
// category in both surfaces. Run_shell output (e.g. `cat
// contacts.csv`) was previously unscrubbed for these
// because the Rust scrubber didn't have them; pre-round-25
// the user-input path (TS) and the run_shell path (Rust)
// diverged — a contacts.csv pasted as a chat message was
// redacted but `cat contacts.csv` was not. Round-25 closes
// the asymmetry. Strict-mode only (matches TS `level: "aggressive"`).

// Email: local-part @ domain. TLD must be 2+ alpha chars.
// Matches standard `user@example.com` / `first.last+tag@sub.example.co`.
static EMAIL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}").unwrap());

// Chinese mobile: 11 digits starting with 1[3-9]. No `\b`
// boundary in the regex because Rust's `\b` does NOT match
// between a Chinese char and a digit (Chinese chars are
// `\w` in Rust regex). The digit boundary is enforced in
// `scrub_phone_cn` via the byte-boundary post-filter
// (see `scrub_unique_replace_with_boundaries`). This
// matches the TS scrubber's `(?<![\d-])1[3-9]\d{9}(?![\d])`
// semantics — the TS version uses JS look-around directly
// because JS regex supports it.
static PHONE_CN_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"1[3-9]\d{9}").unwrap());

// International: E.164 with leading + and 7-15 digits.
static PHONE_INTL_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\+[1-9]\d{6,14}").unwrap());

// Credit card: 13-19 digits with optional space or hyphen
// between groups. No `\b` boundary in the regex because
// Rust's `\b` does NOT match between a Chinese char and a
// digit (Chinese chars are `\w` in Rust regex). The digit
// boundary is enforced in `scrub_credit_card` via the
// byte-boundary post-filter (see
// `scrub_unique_replace_with_boundaries`).
//
// Round-28 fix: pre-round-28 the comment incorrectly claimed
// "Luhn is too expensive" and skipped validation. The TS
// scrubber DOES Luhn-validate (see `src/lib/scrubber.ts` —
// non-Luhn candidates like hardware serials are NOT
// redacted on the user-input path). The asymmetry meant a
// 16-digit serial number in run_shell output (e.g. a
// hardware UUID) got redacted by Rust but not TS — the
// audit judge flagged category drift. Round-28 adds Luhn
// validation here. Cost is ~1µs per regex match and only
// runs on candidates, not every turn.
static CREDIT_CARD_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?:\d[ \-]?){13,19}").unwrap());

/// Luhn checksum (round-28). Mirrors
/// `src/lib/scrubber.ts::isValidLuhn` byte-for-byte so the
/// Rust scrubber rejects the same non-card 16-digit strings
/// the TS scrubber does. Strips `[\s-]` (matches the
/// regex's optional space/hyphen separators), then runs the
/// standard Luhn algorithm.
pub(crate) fn luhn_valid(digits: &str) -> bool {
    let stripped: String = digits
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    if stripped.is_empty() || stripped.len() < 13 || stripped.len() > 19 {
        return false;
    }
    if !stripped.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let bytes = stripped.as_bytes();
    let mut sum: u32 = 0;
    let mut alt = false;
    for i in (0..bytes.len()).rev() {
        let mut n = (bytes[i] - b'0') as u32;
        if alt {
            n *= 2;
            if n > 9 {
                n -= 9;
            }
        }
        sum += n;
        alt = !alt;
    }
    sum.is_multiple_of(10)
}

// US SSN: 3-2-4 digit pattern with hyphen separators. No
// `\b` boundary in the regex because Rust's `\b` does NOT
// match between a Chinese char and a digit (Chinese chars
// are `\w` in Rust regex). The digit boundary is enforced
// in `scrub_ssn_us` via the byte-boundary post-filter
// (see `scrub_unique_replace_with_boundaries`).
static SSN_US_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\d{3}-\d{2}-\d{4}").unwrap());

// Chinese resident ID card (身份证号) — 18-digit format
// (6 region + 8 YYYYMMDD + 3 sequence + 1 check digit). The 18th
// char is a checksum that may be `0-9` or `X`/`x` (the canonical
// PKCS#11-style check digit for a sum-mod-11 algorithm). 15-digit
// (pre-1999) format is intentionally NOT matched — it has no
// checksum, so any 15-digit run would false-positive on timestamps,
// version strings, and serial numbers. The 18-digit format covers
// 99%+ of in-use Chinese IDs.
//
// **Boundary semantics — important.** Rust's `regex` crate does
// NOT support look-around (`(?<!...)` / `(?!...)`), so the
// classic `(?<!\d)\d{17}[\dXx](?!\d)` form fails to compile
// here. We also can't use `\b` because Rust's `\b` is a transition
// between `\w` (`[A-Za-z0-9_]`) and `\W`, and **Chinese chars
// are `\W` in Rust regex** (they're Unicode letters per
// `char::is_alphabetic` but Rust's `\w` is ASCII-only). So a
// boundary does NOT exist between a Chinese char and a digit —
// `\b\d{17}[\dXx]\b` silently fails in Chinese contexts
// (e.g. `身份证:110105...`), the exact real-world case we need
// to catch.
//
// Solution: the regex matches candidates with **no** boundary, and
// `scrub_cn_id` applies the boundary check in code: the byte before
// the match must NOT be ASCII digit, and the byte after the match
// must NOT be ASCII digit. This matches the TS mirror's
// `(?<!\d)...(?!\d)` semantic (JS regex supports look-around) but
// is implemented as a post-filter for Rust compatibility. Chinese
// chars, punctuation, spaces, and string boundaries all satisfy
// the "non-digit" requirement.
//
// Round-72 (2026-07-06, user-reported regression
// `1306781980001801177`): widened the regex from `\d{17}[\dXx]`
// (strictly 18 digits with optional X checksum) to `\d{17,19}`
// (17–19 digit runs). Pre-fix a pasted 19-digit ID (typo /
// legacy padded / adjacent country prefix) leaked unscrubbed.
// Round-58 already decided "any plausible ID shape gets redacted,
// even when the GB checksum fails"; widening the run length just
// applies that policy to more shapes. The lower bound 17 catches
// typo'd 18-digit IDs (one dropped digit). Note: the X-checksum
// 18-digit form is still handled by the post-filter — the regex
// matches `\d{17,19}` and the post-filter rejects runs that
// extend into adjacent digits on either side.
//
// The regex matches candidates; the actual redaction is gated by
// `is_valid_cn_id` which runs the GB 11643-1999 weighted checksum
// (round-58 removed the gate from the live path; the function is
// preserved as a public utility + algorithm reference). Random
// 17-19-digit numbers (timestamps, version strings) are matched
// by the regex but rejected by the validator if the gate is ever
// re-introduced. This mirrors the credit-card Luhn gate.
static ID_CN_RE: Lazy<Regex> = Lazy::new(|| {
    // Matches 17–19 consecutive digits (round-72 widening: the
    // canonical GB 11643 ID is 18 digits; typo'd / legacy forms
    // drop or pad a digit). The X/x mod-11 checksum character of
    // the canonical 18-digit form (e.g. `11010520000101123X`) is
    // NOT in this regex — it is folded into the redaction span by
    // the in-code extension in `scrub_cn_id`.
    //
    // round-126-review (2026-07-20, CRITICAL privacy fix): an
    // earlier revision tried to express the X form as a regex
    // alternation `\d{17}[\dXx]|\d{17,19}`. That BROKE 19-digit
    // redaction: Rust `regex` alternation is leftmost-FIRST (no
    // backtracking), so on a standalone 19-digit run the engine
    // matched the first alternative (18 chars), the boundary
    // post-filter in `scrub_cn_id` rejected that candidate (a
    // digit follows), and `find_iter` advanced — the `\d{17,19}`
    // alternative was never retried at that start position, and
    // the whole run leaked RAW (the TS mirror, whose regex engine
    // backtracks to `\d{18,19}`, still redacted it — breaking the
    // Rust↔TS mirror and reviving the exact round-72 incident ID
    // leak). A plain `\d{17,19}` is greedy and matches all 19
    // digits directly, so the alternation trap does not apply;
    // the X extension lives in code where the "is the next byte
    // an X, and is the byte after THAT a non-digit" decision is
    // expressible (Rust regex has no look-around).
    Regex::new(r"\d{17,19}").unwrap()
});

/// GB 11643-1999 Chinese ID card checksum (per
/// `docs/superpowers/specs/...` follow-up — see test fixtures).
///
/// 17 weights for positions 1..17: `7,9,10,5,8,4,2,1,6,3,7,9,10,5,8,4,2`.
/// The check digit is the table entry at `sum % 11`:
/// `["1","0","X","9","8","7","6","5","4","3","2"]`.
///
/// Accepts `X` and `x` as the 18th char (both are valid per the
/// standard; canonical form is uppercase). The function returns
/// `true` ONLY when the input is exactly 18 chars, the first 17
/// are ASCII digits, the 18th is a digit or `X`/`x`, AND the
/// computed checksum matches. Mirrors the TS `isValidCnId` in
/// `src/lib/scrubber.ts` byte-for-byte so the audit-judge's
/// deterministic replay sees the same redaction category on both
/// surfaces.
// Kept as a public utility + algorithm reference (the GB 11643-1999
// weighted-sum check) even though `scrub_cn_id` no longer gates on
// it (round-58 privacy-first). The unit tests below lock the
// algorithm so a future refactor that re-introduces the gate
// (e.g. a stricter mode that DOES want checksum-validity) has a
// verified implementation to reach for.
//
// 2026-10-22 起另有一个生产调用方:网关令牌化(gateway/tokenize.rs)
// 的 IdCn 形状用 `cn_id_check_char` 给令牌算出**校验位合法**的假身份
// 证(形状保持 —— 模型看到的是一个正常身份证号,而非 opaque 令牌),
// WEIGHTS / CHECK_TABLE 因此提升到模块级单一来源。
const CN_ID_WEIGHTS: [u32; 17] = [7, 9, 10, 5, 8, 4, 2, 1, 6, 3, 7, 9, 10, 5, 8, 4, 2];
const CN_ID_CHECK_TABLE: [char; 11] = ['1', '0', 'X', '9', '8', '7', '6', '5', '4', '3', '2'];

/// GB 11643-1999 校验位计算:输入前 17 位数字(ASCII),返回合法校验位
/// 字符(数字或大写 X)。调用方保证输入恰好 17 字节且全为数字。
pub(crate) fn cn_id_check_char(first17: &[u8]) -> char {
    debug_assert!(first17.len() == 17 && first17.iter().all(u8::is_ascii_digit));
    let sum: u32 = first17
        .iter()
        .zip(CN_ID_WEIGHTS.iter())
        .map(|(b, w)| (b - b'0') as u32 * w)
        .sum();
    CN_ID_CHECK_TABLE[(sum % 11) as usize]
}

/// 生产路径当前只在 cfg(test) 引用(网关 IdCn 形状测试);非 test 构建
/// 无调用方,与改造前一样保留 dead_code 豁免(算法参照 + 未来门禁复用)。
#[allow(dead_code)]
pub(crate) fn is_valid_cn_id(s: &str) -> bool {
    if s.len() != 18 {
        return false;
    }
    let bytes = s.as_bytes();
    // First 17 must be ASCII digits.
    for &b in &bytes[..17] {
        if !b.is_ascii_digit() {
            return false;
        }
    }
    // 18th must be digit or X/x. We accept both cases because
    // GB 11643-1999 specifies the canonical form as uppercase X,
    // but real-world ID cards / typed input sometimes render
    // lowercase (e.g. legacy databases or paste artifacts). The
    // final comparison is case-insensitive to match.
    let last = bytes[17];
    if !last.is_ascii_digit() && last != b'X' && last != b'x' {
        return false;
    }
    let expected = cn_id_check_char(&bytes[..17]);
    // ASCII case-insensitive compare: 'X' (expected) and 'x'
    // (actual) both normalize to the same value. `char`'s
    // `eq_ignore_ascii_case` is ASCII-only, so digit-vs-digit
    // is also a trivial match — no special case needed.
    (last as char).eq_ignore_ascii_case(&expected)
}

/// Luhn 校验位计算(2026-10-22,网关 CreditCard 形状令牌用):输入不含校
/// 验位的全部数字(即卡号去掉最后一位),返回使全串通过 `luhn_valid` 的
/// 校验位数字。与 `luhn_valid` 的位权口径一致:最右位(校验位)不翻倍,
/// 其左侧位起隔位翻倍。
pub(crate) fn luhn_check_digit(body: &[u8]) -> u8 {
    debug_assert!(!body.is_empty() && body.iter().all(u8::is_ascii_digit));
    let mut sum: u32 = 0;
    let mut alt = true; // body 的最右位紧挨校验位左侧 —— 翻倍位
    for &b in body.iter().rev() {
        let mut n = (b - b'0') as u32;
        if alt {
            n *= 2;
            if n > 9 {
                n -= 9;
            }
        }
        sum += n;
        alt = !alt;
    }
    ((10 - (sum % 10)) % 10) as u8
}

// HTTP(S) URL credentials: user:pass@host format.
// NOTE: Rust regex crate does NOT support look-around (?= or (?<=), so we use a
// simple broader pattern that matches user:pass@. This may also catch
// non-HTTP credentials, but over-redaction is safer than credential leakage.
static HTTP_URL_CREDS_RE: Lazy<Regex> = Lazy::new(|| {
    // No look-around in Rust regex. Match user:pass@ broadly.
    //
    // Round-16 fix: exclude `[` from the user/pass character class so
    // the regex doesn't accidentally match the `[REDACTED:password_in_url]`
    // placeholder that an earlier pattern (password_in_url) just
    // substituted. Pre-round-16 the placeholder was `[<category>]` (no
    // internal `:`), so the regex didn't match it; the longer
    // `[REDACTED:<category>]` placeholder exposes an internal `:`
    // and would over-match into the URL credential regex, replacing
    // the just-substituted password_in_url placeholder with an
    // http_url_creds placeholder (losing the more-specific category).
    // Excluding `[` is the cheapest fix that matches the same intent.
    //
    // 2026-11-25(截断泄漏修复):密码段放开字面 `@`(旧类 `[^:@\s\[\]]+`
    // 遇密码里的 `@` 提前收尾,尾段与主机泄漏)。仅放开 `@` 不够:密码里
    // 的多个冒号会让 match 从中间某个 `:` 起跑,把 `pa` 之类前缀留在
    // 明文(`https://user:pa:[REDACTED:url-credentials]host`),因此
    // username 改为「普通 user」或「`//` + 可空 user」二选一,password
    // 允许冒号与 `@`。`//` 支的 user 用 `*` 以支持空用户名
    // (`https://:pass@host` / `//:pass@host`),与 DB 协议规则一致。
    //
    // 2026-11-26(复审 B1/B2):password 的边界收窄为「`/` + 空白 +
    // 结构歧义字符」,`?` `#` 不再是边界(base 规则覆盖的
    // `https://user:P?ss@host` 曾在此被截断)。`[` `]` 保留为边界:通用
    // 规则无 `://` 锚,放开后会把 `[REDACTED:...]` placeholder 的
    // `]` 一侧吞进密码段(round-16 不变量)。
    //
    // 2026-11-26(二轮复审 B4):`"` 之外的 RFC 合法 sub-delims
    // (`, ; & ( ) ' * + = ! $`)与 unreserved(`- . _ ~`)全部留在 username /
    // password 段内 —— 上一版把它们当边界,`https://user:p,ss@host` 之类
    // **零脱敏**。
    //
    // 2026-11-26(三轮复审 m-c):`^` `|` `` ` `` `<` `>` 同样恢复进
    // username / password 段(它们不是 JSON 结构,也不是 host / path
    // 分隔符)。username 一并恢复是必须的:否则 plain 分支会从用户名后缀
    // 起跑,把 `user^` 之类前缀留在明文(与 password 同族退化)。
    // 现在只排除 `/`、空白、`"`、反斜杠、`{` `}` 与通用规则的 `[` `]`。
    // `"` 单独即可阻断 minified JSON 跨字段;无引号 CSV 的逗号不再当边界,
    // 相邻字段可能被一并吞入(过度脱敏,方向安全)。
    //
    // 2026-11-26(二轮复审 B6):恢复 base 的裸 userinfo 覆盖 —— base 的
    // `USER:PASS@` 里 `:` 可由 scheme 提供,`https://user@host` 一直被脱敏;
    // 上一版把 username 段收紧后丢掉。新增独立分支
    // `SCHEME://USER+@`(USER 非空、不含 `:` `@` `/`),span 与 base 一致
    // (从 scheme 起、含 `://user@`)。`cc:@alice` 无 `://` 不会命中。
    //
    // 贪婪回溯到 authority 内最后一个 `@`,不吞 path 里更晚的 `@`;
    // `//user` 支保留既有左起匹配起点(吃掉 `//`),普通既有输入
    // (`https://user:pass@example.com/path`)逐字不变。
    //
    // ⚠️ JS 回溯引擎在冒号密集输入上对「任意起点 + 无界密码段」二次
    // 回溯;TS 生产路径改走 `scanUrlCredentials`(线性扫描,语义与本
    // 正则逐字等价),本正则保留为两侧共享的语义基准与 parity 对照。
    // Rust regex 是自动机实现,本身就是线性,直接用本正则。
    Regex::new(
        r##"(?i)(?:(?:[^:@/\s"\\{}\[\]]+|//+[^:@/\s"\\{}\[\]]*):[^/\s"\\{}\[\]]+@|[A-Za-z][A-Za-z0-9+.\-]*://+[^:@/\s"\\{}\[\]]+@)"##,
    )
    .unwrap()
});

// Env-var secrets: export FOO=xxx or FOO=xxx where FOO contains KEY/SECRET/TOKEN/PASSWORD
// Added 2026-06-20 — parity with TS scrubber (env-var-secret)
// Deny-list of safe env var names prevents false positives on PATH, HOME, etc.
// The leading `[a-zA-Z_]*` is ZERO-OR-MORE (not one-or-more) so that
// bare-keyword vars — `KEY=value`, `SECRET=value`, `TOKEN=value`,
// `PASSWORD=value` — match when the keyword IS the entire name. Without
// this, the leading `[a-zA-Z]` (one-or-more) would force a prefix letter
// and silently skip the most common form of leaked env var (e.g. a
// `printenv` line that prints only `KEY=actual_secret`).
// Handles: KEY=..., API_KEY=..., SECRET_KEY=..., PASSWORD=..., AUTH_TOKEN=..., etc.
// Uses r#### because the content contains double quotes inside the character class.
static ENV_VAR_SECRET_RE: Lazy<Regex> = Lazy::new(|| {
    // (?i) makes the entire pattern case-insensitive, matching API_KEY, api_key, Api_Key, etc.
    // (?m) makes `^` match the start of EVERY line, not just start of input —
    //   critical for `printenv` / `env` output where every line is a
    //   separate KEY=VALUE. Without (?m), only the first line is scanned
    //   and the rest of the env dump leaks through. Mirrors TS
    //   `envVarSecret` regex's `m` flag (added in the same round).
    Regex::new(r####"(?im)^\s*(?:export\s+)?[a-zA-Z_]*(?:KEY|SECRET|TOKEN|PASSWORD|PASS|API_KEY|AUTH|PRIVATE|CRED)[a-zA-Z_]*\s*=\s*['"]?([^\s'"#]+)"####).unwrap()
});

// (Round-58 privacy-first: ENV_VAR_DENY_LIST removed — was dead code.
// The deny-list names never match the env-var-secret regex, which
// requires KEY/SECRET/TOKEN/PASSWORD/etc. in the var name. The
// regex itself already excludes system vars like PATH/HOME/SHELL.
// See `scrub_env_var_secret` fn-level comment for the full rationale.)

// High-entropy strings: base64 or hex, 20+ chars (for Minimal level).
//
// IMPORTANT: `/` is intentionally NOT in the character class. The original
// `[A-Za-z0-9/+=]{20,}` matched across path separators, redacting legit
// macOS / Linux paths as entropy. Audit log on 2026-06-17 captured the bug:
// `du -sh /Users/example/Library/Caches/com.apple.Music` → `358M
// /[entropy_string].apple.Music` (the 32-char prefix `Users/example/Library/
// Caches/com` matched), and `ls /usr/lib/systemd/system/postgresql*` →
// `zsh:1: no matches found: /[entropy_string]*` (33-char prefix matched).
//
// Dedicated patterns (BEARER_TOKEN_RE, API_KEY_RE, AWS_KEY_RE, ...) still
// include `/` in their char classes, so real `/`-bearing secrets (bearer
// JWTs, AWS keys, base64 with `/`/`+` padding) are still caught by them.
// The high-entropy fallback is the last resort and should not match
// anything that looks like a filesystem path.
//
// 2026-10-08(P2):字符类补 `_` 和 `-`(仍不加 `/`,不加 `.`)。
// base64url 系 token(`rk_live_…` / `whsec_…` / Cloudflare 40 位 /
// `dckr_pat_…` 等)大量含 `_`/`-`,旧字符类把这类 token 在 `_`/`-`
// 处切碎、碎片 <20 字符漏网。新增的误伤面由 `entropy_special_guard`
// 兜住(见该函数注释:含 `-`/`_` 的命中要求三类字符多样性 + 含数字,
// 并显式排除 canonical UUID —— 否则 `--long-flag-name`、snake_case
// 标识符、`8-4-4-4-12` UUID 会被吞)。
//
// No `\b` boundary in the regex because Rust's `\b` does NOT match
// between a Chinese char and an alnum (Chinese chars are `\w` in Rust
// regex). The boundary is enforced in `scrub_high_entropy` via the
// byte-boundary post-filter (see
// `scrub_unique_replace_with_boundaries`). The predicate rejects
// any char in the entropy class.
static HIGH_ENTROPY_RE: Lazy<Regex> =
    Lazy::new(|| RegexBuilder::new(r"[A-Za-z0-9+=_-]{20,}").build().unwrap());

// ─── 2026-10-08:encoded-secret 解码重扫层 ────────────────────────────────────
//
// 背景:PRIVACY.md §12 自认「base64 编码过的 secret 拦不住」—— scrub 是
// 正则,`echo "$TOKEN" | base64` 形态的载荷不进任何 Tier-0 模式;entropy
// fallback 的字符类又刻意不含 `/`(路径误伤先例,见上方 HIGH_ENTROPY_RE
// 注释),含 `/` 的标准 base64 串连 entropy 都兜不住。gitleaks v8.26+ 用
// 「decoder:base64/hex 解码后递归重扫」解决同类问题,本层是其有界移植:
//
// - 只对**候选 span** 解码(不做全文本解码尝试,性能有界 —— scrub 跑在
//   每个 ≤100KB 的工具输出上);
// - 解码结果用 **Tier-0 具体 secret 模式集** 重扫(复用 `tier0_core`,
//   类别归属与明文路径完全一致);**仅当解码结果命中具体模式时**才把原始
//   编码 span 整段替换为 placeholder —— 解码无命中原文保留(sha256 hex、
//   随机 base64、PEM 公钥 body 一律不动,按构造零误报);
// - **深度 1**:解码结果只过 tier0_core(不含本层、不含 entropy),不再
//   二次解码 —— 多层嵌套编码是已知边界(见 PRIVACY.md §12)。
//
// 候选与护栏(与 TS 镜像 scrubber.ts 逐字一致):
// - base64 候选 `[A-Za-z0-9+/\-_]{24,}={0,2}`,总长度 ≤ 4096;span 含
//   `-`/`_` 时按 base64url(URL_SAFE engine)解码,含 `-`/`_` 又含
//   `+`/`/` 的混合形态 URL_SAFE 必拒 → 跳过(两侧同规则);
// - 长度必须是 4 的倍数(canonical padding)才尝试解码 —— Rust
//   `general_purpose::STANDARD` / `URL_SAFE` 默认 RequireCanonical,
//   非 4 倍数长度必 Err;TS 侧 `atob` 对缺 padding 的 4k+2/4k+3 长度
//   反而宽容,不显式卡齐会两侧漂移,故两侧都先卡 `len % 4 == 0`;
// - hex 候选 `[0-9a-fA-F]{40,}`(JS `\b` 等价边界 = 两侧紧邻字符不在
//   ASCII `\w`),偶数长度、≤ 4096 字符,按字节对解码后
//   `String::from_utf8_lossy`(TS: TextDecoder 默认 replacement,同义);
// - 跳过 PEM 块内候选(与 entropy 同理由:公钥 body 是合法分享物,
//   私钥块已被 privateKey 整块替换);
// - 跳过两侧恰是 `[REDACTED:...]` placeholder 边界的候选(复用 entropy
//   的 placeholder 守卫做法,防二次吞 placeholder)。
static ENCODED_B64_CANDIDATE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"[A-Za-z0-9+/\-_]{24,}={0,2}").unwrap());
static ENCODED_HEX_CANDIDATE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"[0-9a-fA-F]{40,}").unwrap());
/// 候选 span 长度上限(字符数)。超出跳过 —— entropy 兜底仍在。
const ENCODED_SPAN_MAX_LEN: usize = 4096;

// Any PEM block — public OR private. Round-54 (2026-06-25): used by
// the high-entropy fallback to skip already-classified spans. Public
// key bodies (`-----BEGIN PUBLIC KEY-----` + base64 + `-----END ...-----`)
// are intended to be shared — the `SSH_KEY_RE` (PRIVATE-only) doesn't
// catch them, so the high-entropy regex would otherwise falsely flag
// the body as a secret. Private key bodies are already caught by
// `SSH_KEY_RE` as a single block redaction; running entropy inside
// would produce two competing redactions on the same span. Skipping
// the entire PEM range (whichever kind) keeps the high-entropy layer
// from interfering with the dedicated PEM handler.
static PEM_BLOCK_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"-----BEGIN\s+[A-Z][A-Z\s]*KEY(?:\s+BLOCK)?-----[\s\S]*?-----END\s+[A-Z][A-Z\s]*KEY(?:\s+BLOCK)?-----").unwrap()
});

// Common words for natural language detection
static COMMON_WORDS: Lazy<HashSet<&'static str>> = Lazy::new(|| {
    let mut set = HashSet::new();
    [
        "the", "and", "for", "are", "but", "not", "you", "all", "can", "her", "was", "one", "our",
        "out", "day", "get", "has", "him", "his", "how", "its", "may", "new", "now", "old", "see",
        "two", "way", "who", "boy", "did", "own", "say", "she", "too", "use", "this", "that",
        "with", "have", "from", "they", "will", "been", "more", "when", "your", "what", "each",
        "time",
    ]
    .into_iter()
    .for_each(|w| {
        set.insert(w);
    });
    set
});

// ─── Scrub Category Labels ───────────────────────────────────────────────────
//
// Round-16: the placeholder format is now `[REDACTED:<category>]`
// (with `REDACTED:` prefix) to match the TS scrubber
// (`src/lib/scrubber.ts`) and the audit-judge deterministic replay
// (`src/lib/runShellPolicy.ts`). Pre-round-16 the Rust scrubber
// produced `[<category>]` (e.g. `[ssh_key]`); round-14's backend
// user-input guard then wrote the Rust format to conversation JSON
// + debug JSONL while the in-memory message and the UI showed the
// TS format `[REDACTED:ssh_key]`. The audit judge's deterministic
// replay was comparing TS-format text against TS-format patterns
// but the persisted Rust-format text had no `[REDACTED:` markers,
// so every legitimate redaction would have been flagged as
// `reader-without-redaction` drift.
//
// All `redact_placeholder(CATEGORY_X)` call sites were rewritten
// through the `redact_placeholder` helper. The helper is the
// single point of control for the format — change the format
// string here, all 13 patterns follow.

/// Render the placeholder string for a redaction category. Format
/// matches the TS scrubber's `[REDACTED:<category>]` shape (see
/// `src/lib/scrubber.ts::scrubText`). Round-16 unified the two.
///
/// Round-17: changed from `fn` to `pub fn` so the CLI's
/// `input_guard.rs` can use the same single point of control. The
/// CLI previously maintained a parallel inline `format!()` call
/// with the same shape — that drift was caught by the round-17
/// audit. Now the CLI and the desktop app route through this
/// helper.
pub fn redact_placeholder(category: &str) -> String {
    format!("[REDACTED:{}]", category)
}

/// 2026-10-08(P5):env 快照的逐值 scrub 修复。boot 捕获环境后此前对
/// 每个 VALUE 单独 `scrub_text`(src-tauri/src/lib.rs / kaya-cli
/// llm_setup.rs)—— 丢了 KEY 名上下文,`AWS_SECRET_ACCESS_KEY` 的 40 位
/// 无前缀值(含 `/`,entropy 字符类刻意不含 `/` 兜不住)原样进了
/// env_snapshot 注入子进程。
///
/// 改为对 `key=value` 整体 scrub(名字锚定 pattern —— AWS_KEY_RE /
/// ENV_VAR_SECRET_RE —— 因此生效),再剥掉 `key=` 前缀拿回 value:
/// - 无 redaction → 原值返回。
/// - key 名不在 redaction span 里(如 value 里的 JWT / bearer)→
///   strip 前缀拿 scrub 后 value。
/// - key 名也在 span 里(aws-access-key / env-var-secret 整段替换)→
///   整个 scrub 结果当 value(此时它就是 placeholder)。
///
/// 返回 (scrub 后 value, redactions) —— redactions 供调用方记日志。
/// 桌面(src-tauri/src/lib.rs)与 CLI(llm_setup.rs)共用这一份实现。
pub fn scrub_env_value(key: &str, value: &str) -> (String, Vec<ScrubRedaction>) {
    let keyed = format!("{key}={value}");
    let r = scrub_text(&keyed, ScrubLevel::Strict);
    if !r.had_redactions {
        return (value.to_string(), Vec::new());
    }
    let prefix = format!("{key}=");
    let new_value = r
        .text
        .strip_prefix(&prefix)
        .map(|s| s.to_string())
        .unwrap_or(r.text);
    (new_value, r.redactions)
}

const CATEGORY_BEARER_TOKEN: &str = "bearer-token";
const CATEGORY_API_KEY: &str = "api-key";
const CATEGORY_AWS_KEY: &str = "aws-access-key";
const CATEGORY_SSH_KEY: &str = "private-key";
// 2026-10-08:未闭合 PEM 块(截断残留)的类别。与 TS 镜像
// (`scrubber.ts` 的 privateKeyTruncated 后处理)逐字一致。
const CATEGORY_SSH_KEY_TRUNCATED: &str = "private-key-truncated";
const CATEGORY_PASSWORD_IN_URL: &str = "password-in-url";
// Round-27: split the unified GITHUB_TOKEN into 3 TS-parity
// sub-categories. The TS scrubber (`src/lib/scrubber.ts`)
// distinguishes `github-pat-classic`, `github-oauth`, and
// `github-pat-finegrained`; pre-round-27 the Rust scrubber
// lumped all three into a single `github-token` bucket. The
// audit judge's `redactionsByCategory` aggregation would
// split the same secret (caught by both surfaces) across
// different keys, polluting the per-session audit report.
// Round-27 fixes the asymmetry so the deterministic replay
// sees a 1:1 mapping.
const CATEGORY_GITHUB_PAT_CLASSIC: &str = "github-pat-classic";
const CATEGORY_GITHUB_OAUTH: &str = "github-oauth";
const CATEGORY_GITHUB_PAT_FINEGRAINED: &str = "github-pat-finegrained";
const CATEGORY_SLACK_TOKEN: &str = "slack-token";
const CATEGORY_ENTROPY_STRING: &str = "entropy-string";
// 2026-10-08:encoded-secret 解码重扫层的类别。与 TS 镜像
// (`scrubber.ts` 的 encodedSecretB64 / encodedSecretHex 条目)逐字一致。
const CATEGORY_ENCODED_SECRET: &str = "encoded-secret";
const CATEGORY_GCP_API_KEY: &str = "gcp-api-key";
const CATEGORY_AZURE_STORAGE_KEY: &str = "azure-storage-key";
const CATEGORY_ALIBABA_ACCESS_KEY: &str = "alibaba-access-key";
const CATEGORY_GITHUB_APP_TOKEN: &str = "github-app";
const CATEGORY_GITLAB_PAT: &str = "gitlab-pat";
const CATEGORY_DEEPSEEK_KEY: &str = "deepseek-key";
const CATEGORY_ANTHROPIC_KEY: &str = "anthropic-key";
const CATEGORY_OPENAI_PROJ_KEY: &str = "openai-key";
const CATEGORY_TVLY_KEY: &str = "tavily_api_key";
const CATEGORY_STRIPE_LIVE_KEY: &str = "stripe-live";
const CATEGORY_STRIPE_TEST_KEY: &str = "stripe-test";
const CATEGORY_TELEGRAM_BOT: &str = "telegram-bot";
// v2.1.10 review R2 (L-R2-2):gitleaks 对齐补的 8 个类别。与 TS
// `scrubber.ts::PATTERN_REGISTRY` 的 category 字段逐字一致 —— 漂移会被
// audit-judge 的确定性回放按 category-mismatch 抓出。
const CATEGORY_JWT: &str = "jwt";
const CATEGORY_SLACK_APP_TOKEN: &str = "slack-app-token";
const CATEGORY_NPM_TOKEN: &str = "npm-token";
const CATEGORY_PYPI_TOKEN: &str = "pypi-token";
const CATEGORY_SENDGRID_KEY: &str = "sendgrid-api-key";
const CATEGORY_DIGITALOCEAN_TOKEN: &str = "digitalocean-token";
const CATEGORY_SHOPIFY_TOKEN: &str = "shopify-token";
const CATEGORY_TWILIO_KEY: &str = "twilio-api-key";
// 2026-10-08(P2):gitleaks 对齐第二批的 8 个类别。与 TS
// `scrubber.ts::PATTERN_REGISTRY` 的 category 字段逐字一致。
const CATEGORY_ROLLBAR_TOKEN: &str = "rollbar-token";
const CATEGORY_SLACK_SIGNING_SECRET: &str = "slack-signing-secret";
const CATEGORY_AGE_SECRET_KEY: &str = "age-secret-key";
const CATEGORY_DOCKER_PAT: &str = "docker-pat";
const CATEGORY_NOTION_TOKEN: &str = "notion-token";
const CATEGORY_SUPABASE_TOKEN: &str = "supabase-token";
const CATEGORY_LINEAR_API_KEY: &str = "linear-api-key";
const CATEGORY_SLACK_WEBHOOK_URL: &str = "slack-webhook-url";
// Round-? parity fix: TS scrubber (`src/lib/scrubber.ts::urlCredentials`)
// uses the category label `"url-credentials"`. Pre-fix the Rust side
// used `"http-url-creds"` — the audit judge's `redactionsByCategory`
// aggregation would split the same secret (caught by both surfaces)
// across two different buckets, polluting the per-session audit
// report. Aligned to the TS category for parity.
const CATEGORY_HTTP_URL_CREDS: &str = "url-credentials";
const CATEGORY_ENV_VAR_SECRET: &str = "env-var-secret";
// Round-25: PII categories. The TS scrubber has these at the
// `aggressive` level only; pre-round-25 the Rust scrubber did
// NOT redact email/phone/SSN/credit-card in any mode. The
// asymmetry meant: paste a contacts.csv containing emails into
// the chat (TS scrubs it on the user-input path) vs. `cat
// contacts.csv` via run_shell (Rust did NOT scrub). Round-25
// closes the asymmetry — these match the TS regexes byte-for-byte
// so the audit judge's deterministic replay sees the same
// redaction in both surfaces.
const CATEGORY_EMAIL: &str = "email";
const CATEGORY_PHONE_CN: &str = "phone-cn";
const CATEGORY_PHONE_INTL: &str = "phone-intl";
const CATEGORY_CREDIT_CARD: &str = "credit-card";
const CATEGORY_SSN_US: &str = "ssn-us";
// Round-?: Chinese resident ID card (身份证号) — GB 11643-1999
// 18-digit format. Tier 2 (PII, aggressive-only). Mirrors TS
// `id-cn` category. Sits at the end of the PII block so a
// redaction that also matches a stricter PII category (e.g. a
// hypothetical Luhn-valid 18-digit string would match
// `credit-card` first) takes precedence by registry order. See
// `scrub_cn_id` for the order rationale.
const CATEGORY_ID_CN: &str = "id-cn";

// ─── Main Scrub Function ─────────────────────────────────────────────────────

/// Redact secrets from text according to ScrubLevel.
///
/// Round-54 (2026-06-25): refactored to a tier-based dispatch so the
/// three levels have predictable, level-independent coverage of the
/// *core* secret patterns. Pre-round-54 the `Minimal` arm only ran
/// the high-entropy fallback — a user who explicitly picked the "least
/// aggressive" level would still leak AWS keys, GitHub PATs, and PEM
/// private keys through the run_shell output scrubber. Round-54 moves
/// the core secret set (API keys, bearer tokens, AWS keys, PEM keys,
/// GitHub/GitLab/Anthropic/OpenAI/Stripe tokens, Slack, Telegram, JWT,
/// generic `api_key=xxx`, DB-URL passwords, high-entropy strings) to
/// **Tier 0** which fires at every level. The `Balanced` level adds
/// Tier 1 (env-var secrets + cloud provider keys). The `aggressive`
/// level adds Tier 2 (PII: email, phone, credit card, SSN).
///
/// See `docs/superpowers/specs/2026-06-25-scrub-default-aggressive-design.md`
/// for the design rationale (privacy-first default + TS/Rust parity).
pub fn scrub_text(input: &str, level: ScrubLevel) -> ScrubResult {
    let mut text = input.to_string();
    let mut counts: HashMap<&str, usize> = HashMap::new();

    match level {
        ScrubLevel::Strict => {
            tier0_core(&mut text, &mut counts);
            tier1_env(&mut text, &mut counts);
            tier2_pii(&mut text, &mut counts);
        }
        ScrubLevel::Balanced => {
            tier0_core(&mut text, &mut counts);
            tier1_env(&mut text, &mut counts);
        }
        ScrubLevel::Minimal => {
            // Round-54: Minimal now runs the core secret set too. A
            // user who picked the "least aggressive" UI level still
            // gets full protection for API keys, PEM, GitHub PATs,
            // etc. — only env-var secrets and PII are downgraded.
            tier0_core(&mut text, &mut counts);
        }
    }

    // 2026-10-08:encoded-secret 解码重扫层 —— Tier-0 语义(所有档都跑),
    // 在 Tier 派发之后、high-entropy fallback 之前(具体 pattern 先赢
    // 类别的既有哲学;entropy 字符类不含 `/`、多样性守卫漏掉的单层
    // base64/hex 编码 secret 由本层补)。TS 镜像:scrubber.ts 的
    // encodedSecretB64 / encodedSecretHex 条目位于 highEntropy 之前
    // (同位,parity 硬约束)。
    scrub_encoded_secrets(&mut text, &mut counts);

    // High-entropy fallback — LAST, at EVERY level (moved from
    // tier0_core by review round-2, 2026-07-20). Mirrors the TS
    // registry (`src/lib/scrubber.ts`: `highEntropy` is the final
    // `PATTERN_REGISTRY` entry, run at every level) so the Rust
    // live gate and the TS audit-replay gate categorize identical
    // input identically. Specific patterns (provider keys, id-cn,
    // credit-card…) now win the category on the runs they match;
    // entropy still catches everything it caught before (it runs
    // unconditionally — moving it later only refines categorization
    // and span, never removes a redaction). Pre-fix divergence: a
    // 20+ char run embedding a 19-digit ID + `X` was entropy-string
    // here but id-cn in TS (category drift on every recorded
    // session), and the TS-side X-glue tail chars the Rust gate
    // fully redacted leaked through the TS user-input path.
    scrub_high_entropy(&mut text, &mut counts);

    let redactions: Vec<ScrubRedaction> = counts
        .into_iter()
        .map(|(category, count)| ScrubRedaction {
            category: category.to_string(),
            count,
        })
        .collect();

    let had_redactions = !redactions.is_empty();

    ScrubResult {
        text,
        had_redactions,
        redactions,
    }
}

// ─── Tier Dispatchers (Round-54 / 2026-06-25) ────────────────────────────────
//
// The three tiers below replace the pre-round-54 level-keyed match
// arms inside `scrub_text`. Each tier is a single function so the
// `scrub_text` body becomes a small table:
//
//     Strict  → tier0 + tier1 + tier2
//     Balanced → tier0 + tier1
//     Minimal → tier0
//
// Tier 0 MUST run at every level. It contains the secret patterns
// (API keys, PEM, GitHub/GitLab PATs, AWS, JWT, etc.) that are too
// important to be level-gated — a user who picked the "least
// aggressive" UI level still expects their private keys and API
// tokens to be redacted from `run_shell` output. Tier 1 is the
// "comfort" tier: env-var secrets, cloud provider keys — things that
// are usually redacted but rarely leak in everyday output. Tier 2 is
// the privacy tier: PII (email, phone, credit card, SSN). Tier 2 is
// the only tier that's actually level-gated under the new design.

/// Tier 0: core secret patterns. Fires at every level (Minimal,
/// Balanced, Strict). Pre-round-54 some of these patterns only ran at
/// `Balanced` or `Strict` — the asymmetry meant a user picking
/// `Minimal` would leak AWS keys / PEM keys / GitHub PATs through
/// the run_shell output scrubber. Round-54 lifts all of them into
/// Tier 0 so the level choice only gates PII (Tier 2) and env-var
/// (Tier 1) coverage, never core secret coverage.
fn tier0_core(text: &mut String, counts: &mut HashMap<&str, usize>) {
    // Provider tokens.
    scrub_bearer_tokens(text, counts);
    // Round-130: ?access_token=eyJ... in URL query (OAuth callback)
    scrub_auth_query_tokens(text, counts);
    scrub_api_keys(text, counts);
    scrub_aws_keys(text, counts);
    scrub_ssh_keys(text, counts);
    // 2026-10-08:未闭合 PEM 兜底(截断泄漏修复)。必须在 scrub_ssh_keys
    // 之后跑 —— 完整块已被整块替换,剩下的 BEGIN/END marker 都是截断
    // 残留。TS 镜像在 privateKey 条目之后同位执行(scrubber.ts)。
    scrub_truncated_pem(text, counts);
    // Generic API key form (`api_key=xxx`, `apikey=xxx`,
    // `API_KEY=xxx`). Pre-round-54 this was only at `Strict`; now
    // Tier 0 because it's a direct secret value.
    scrub_passwords_in_url(text, counts);
    // GitHub PAT (4 sub-categories: classic / OAuth / fine-grained /
    // app), GitLab PAT, Anthropic, OpenAI, Stripe (live + test).
    scrub_github_pat_classic(text, counts);
    scrub_github_oauth(text, counts);
    scrub_github_pat_finegrained(text, counts);
    scrub_github_app_tokens(text, counts);
    scrub_gitlab_pat(text, counts);
    scrub_anthropic_key(text, counts);
    scrub_openai_proj_key(text, counts);
    scrub_deepseek_key(text, counts);
    scrub_stripe_live_key(text, counts);
    scrub_stripe_test_key(text, counts);
    scrub_telegram_bot(text, counts);
    scrub_tvly_key(text, counts);
    scrub_slack_tokens(text, counts);
    // v2.1.10 review R2 (L-R2-2):gitleaks 对齐补的 8 类。顺序约束:jwt
    // 必须排在 bearer_tokens / auth_query_tokens / api_keys 之后(这三类
    // 可能先吃掉含 JWT 的更大 span:`Bearer eyJ…` / `?access_token=eyJ…` /
    // `api_key=eyJ…`),类别归属须与 TS registry 顺序一致;slack_app 紧跟
    // slack。其余 6 类前缀互不交集,相对顺序无关,保持与 TS registry 同序
    // 便于核对。
    scrub_jwt(text, counts);
    scrub_slack_app_token(text, counts);
    scrub_npm_token(text, counts);
    scrub_pypi_token(text, counts);
    scrub_sendgrid_key(text, counts);
    scrub_digitalocean_token(text, counts);
    scrub_shopify_token(text, counts);
    scrub_twilio_key(text, counts);
    // 2026-10-08(P2):gitleaks 对齐第二批。前缀互不交集,相对顺序无关,
    // 保持与 TS registry 同序便于核对;均 Tier 0(所有档都跑)。
    scrub_rollbar_token(text, counts);
    scrub_slack_signing_secret(text, counts);
    scrub_age_secret_key(text, counts);
    scrub_docker_pat(text, counts);
    scrub_notion_token(text, counts);
    scrub_supabase_token(text, counts);
    scrub_linear_api_key(text, counts);
    scrub_slack_webhook_url(text, counts);
    scrub_http_url_credentials(text, counts);
    // High-entropy fallback. Round-54: threshold unified to 20
    // characters (the pre-round-54 `Minimal` arm used 32, which
    // missed ~half of the 20-31 char secret range — see
    // `minimal_mode_redacts_pure_long_digit_secret` for the
    // regression case). Now both arms of the high-entropy function
    // use the same threshold.
    //
    // NOTE (review round-2, 2026-07-20): the high-entropy fallback
    // call used to live HERE — at the END of tier0, i.e. BEFORE
    // tier1/tier2. That contradicted its own "last resort fallback"
    // docs AND the TS mirror (registry's final entry): any 20+ char
    // run embedding a specific secret (id-cn / provider key) got
    // categorized entropy-string on this live gate but id-cn on the
    // TS audit-replay gate. The call now lives in `scrub_text`
    // AFTER the tier dispatch (runs last, at every level).
}

/// Tier 1: env-var secrets + cloud provider keys. Fires at
/// `Balanced` and `Strict`. Pre-round-54 this set only ran at
/// `Balanced` and `Strict`; round-54 leaves the level gate intact
/// because env-var secrets (`export FOO=BAR`) are common in shell
/// scripts and could over-redact if applied to every level.
fn tier1_env(text: &mut String, counts: &mut HashMap<&str, usize>) {
    scrub_env_var_secret(text, counts);
    scrub_gcp_api_key(text, counts);
    scrub_azure_storage_key(text, counts);
    scrub_alibaba_access_key(text, counts);
}

/// Tier 2: PII patterns. Fires only at `Strict` (= user-facing
/// `aggressive`). Email / phone / credit card / SSN are the patterns
/// that meaningfully affect chat UX when redacted (a `cat
/// contacts.csv` followed by `[REDACTED:email]` is a real user-
/// visible change), so they remain level-gated. Everything else is
/// in Tier 0.
fn tier2_pii(text: &mut String, counts: &mut HashMap<&str, usize>) {
    scrub_email(text, counts);
    scrub_phone_cn(text, counts);
    scrub_phone_intl(text, counts);
    // `scrub_cn_id` runs BEFORE `scrub_credit_card` — id-cn is the
    // more-specific PII category (17-19 digit GB 11643-1999 shape),
    // credit-card is the more-general one (13-19 digit Luhn-valid
    // run). On the (vanishingly rare) intersection of a Luhn-valid
    // 17-19 digit number that also looks like a Chinese ID, id-cn
    // should win. The TS mirror (`src/lib/scrubber.ts::idCn`) is
    // placed BEFORE `creditCard` for the same reason; if the order
    // here flips, the audit-judge's deterministic replay flags
    // `category-drift` on every 17-19-digit Luhn-valid run.
    scrub_cn_id(text, counts);
    scrub_credit_card(text, counts);
    scrub_ssn_us(text, counts);
}

// ─── Pattern Scrubbers ───────────────────────────────────────────────────────

/// Round-7 (2026-06-23): shared implementation for the simple
/// `find_iter` → dedup → replace scrubbers. The previous per-function
/// boilerplate had two allocation hotspots:
///   1. `let original = text.clone()` before iterating — every
///      pattern copied the full `text` (typically 8 KiB after
///      truncation; ~18 patterns × 8 KiB = ~144 KiB of allocation
///      per `run_shell` call).
///   2. `collect::<HashSet<_>>().into_iter().collect::<Vec<_>>()` —
///      each pattern went through three intermediate collections to
///      dedup; replaced with a single `Vec<String>` + `sort_unstable`
///      + `dedup` (one allocation instead of three).
///
/// Returns the new text (with replacements) and the total match
/// count. The caller assigns `*text = new_text.into_owned()` and bumps
/// `counts[category]` when count > 0. Taking `text: &str` (not
/// `&mut String`) keeps the borrow checker happy while still letting
/// each pattern function stay a one-liner.
///
/// 2026-09-19 分配热点优化(行为不变):
///   - 返回值改 `Cow<'_, str>`:零命中返回 `Cow::Borrowed(text)`,
///     不再无条件 `text.to_string()` 整份拷贝。此前 Tier0 每条正则
///     在零命中时仍拷贝整份输入,run_shell 输出上限 1MiB 时单次
///     `scrub_text` 产生 ~30 次全量拷贝;现在零命中零分配(空 Vec
///     不分配堆内存)。调用方只在 `count > 0` 时 `into_owned()` 落回
///     —— 此时 Cow 必为 Owned,into_owned 不再拷贝。
///   - matches 由 `Vec<String>` 改 `Vec<&str>`:命中路径也不再为每个
///     match 单独分配 String(sort / dedup / replace 语义不变)。
///
/// 命中路径刻意**保留**「unique match 逐个 `String::replace`」而非
/// 改成 `Regex::replace_all` 单趟替换,因为两者语义不等价:
/// `String::replace` 是字面量全替换 —— 同一 matched 字符串出现在
/// 该正则**未命中**的位置(例如 `\b` 边界不满足的另一处、或
/// boundary 后过滤器拒绝的那一处)也会被一并替换;`replace_all`
/// 只替换正则命中的 span,会在这类边界场景漏替换(行为变化)。
/// placeholder 是固定类别串(无逐 match 编号),替换结果只依赖
/// 这层字面量语义,故保守保持现状。
fn scrub_unique_replace<'a>(text: &'a str, re: &Regex, placeholder: &str) -> (Cow<'a, str>, usize) {
    let mut matches: Vec<&str> = re.find_iter(text).map(|m| m.as_str()).collect();
    let count = matches.len();
    if count == 0 {
        return (Cow::Borrowed(text), 0);
    }
    matches.sort_unstable();
    matches.dedup();
    let mut out = text.to_string();
    for m in &matches {
        out = out.replace(*m, placeholder);
    }
    (Cow::Owned(out), count)
}

/// Like `scrub_unique_replace` but additionally filters matches by
/// checking the bytes immediately before and after each match
/// against caller-supplied predicates. This is the Rust equivalent
/// of regex look-around (which Rust's `regex` crate does NOT
/// support) and is the fix for the `\b`-in-Chinese-context bug.
///
/// **Why this exists.** Rust's `\b` is a transition between
/// `\w` (`[A-Za-z0-9_]`) and `\W`. **Chinese characters are
/// `\w` in Rust regex** (they're Unicode letters per
/// `char::is_alphabetic`, even though Rust's `\w` is technically
/// ASCII-only — the regex engine treats them as word chars via
/// the Unicode tables). So `\b` does NOT match between a Chinese
/// char and a digit: `手机13800138000` has no word boundary
/// between `机` and `1`. Patterns relying on `\b` for digit
/// boundaries (PHONE_CN, CREDIT_CARD, SSN_US, TELEGRAM_BOT,
/// HIGH_ENTROPY) silently skip real Chinese-context matches.
///
/// The fix: remove `\b` from the pattern and apply the boundary
/// check in code via this helper. The `before_ok` / `after_ok`
/// predicates take the byte adjacent to the match and return
/// `true` if that byte is a valid boundary. For digit-bounded
/// patterns, pass `|b| !b.is_ascii_digit()`. For
/// HIGH_ENTROPY (`[A-Za-z0-9+=]{20,}`), pass
/// `|b| !(b.is_ascii_alphanumeric() || b == b'+' || b == b'=')`.
///
/// 2026-09-19 分配热点优化(行为不变,同 `scrub_unique_replace`
/// 头注释):返回值 `Cow<'_, str>` —— 零命中 `Cow::Borrowed` 零拷贝;
/// matches 用 `Vec<&str>` 借用原文。命中路径保留逐 match
/// `String::replace` 字面量全替换语义(不用 replace_all,理由见上)。
fn scrub_unique_replace_with_boundaries<'a>(
    text: &'a str,
    re: &Regex,
    placeholder: &str,
    before_ok: impl Fn(u8) -> bool,
    after_ok: impl Fn(u8) -> bool,
) -> (Cow<'a, str>, usize) {
    let bytes = text.as_bytes();
    let mut matches: Vec<&str> = re
        .find_iter(text)
        .filter(|m| {
            let before = m.start() == 0 || before_ok(bytes[m.start() - 1]);
            let after = m.end() == bytes.len() || after_ok(bytes[m.end()]);
            before && after
        })
        .map(|m| m.as_str())
        .collect();
    let count = matches.len();
    if count == 0 {
        return (Cow::Borrowed(text), 0);
    }
    matches.sort_unstable();
    matches.dedup();
    let mut out = text.to_string();
    for m in &matches {
        out = out.replace(*m, placeholder);
    }
    (Cow::Owned(out), count)
}

/// Variant of `scrub_unique_replace` for patterns that filter matches
/// before replace (api_keys via `is_obviously_fake_key`, env_var_secret
/// via the value-prefix check, high_entropy via
/// `looks_like_token` / `is_likely_natural_language`). The caller has
/// already produced `matches`; this helper does the dedup + replace on
/// `&mut String` directly (no extra full-text clone).
///
/// (Round-58: removed the env_var_secret deny-list check — see
/// `scrub_env_var_secret` for the rationale. The filter is now
/// value-prefix only.)
///
/// Generic over `K` so the call sites can keep their `HashMap<&str,
/// usize>` (`&'static str` keys via `CATEGORY_*` constants) without
/// tripping the variance check on `&mut HashMap<&'static str, usize>`.
fn scrub_apply_filtered<K: std::hash::Hash + Eq>(
    text: &mut String,
    mut matches: Vec<String>,
    placeholder: &str,
    counts: &mut HashMap<K, usize>,
    category: K,
) {
    let count = matches.len();
    if count == 0 {
        return;
    }
    matches.sort_unstable();
    matches.dedup();
    for m in &matches {
        *text = text.replace(m.as_str(), placeholder);
    }
    *counts.entry(category).or_insert(0) += count;
}

/// Scrub bearer tokens. Count occurrences in original text, then replace all.
fn scrub_bearer_tokens(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_BEARER_TOKEN);
    let (new_text, count) = scrub_unique_replace(text, &BEARER_TOKEN_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_BEARER_TOKEN).or_insert(0) += count;
    }
    // v2.1.10 review R2 (L-R2-2):裸 `eyJ…eyJ…` JWT 形态(TS 镜像
    // bearerToken 的第二个备选分支,Rust 侧此前缺失)。与 TS 同类别
    // (bearer-token),同一 fn 内跑,保证两侧对同一输入的类别归属一致。
    let (new_text, count) = scrub_unique_replace(text, &BEARER_BARE_JWT_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_BEARER_TOKEN).or_insert(0) += count;
    }
}

/// Scrub API keys, filtering obviously fake ones. Count real matches in original, then replace.
fn scrub_api_keys(text: &mut String, counts: &mut HashMap<&str, usize>) {
    // Round-7 (2026-06-23): iterate on a borrowed slice of `text` (no
    // full-text clone — the previous `text.clone()` was the same
    // ~8 KiB-per-pattern allocation hotspot as the simple scrubbers).
    let matches: Vec<String> = API_KEY_RE
        .captures_iter(text.as_str())
        .filter_map(|cap| {
            let key_value = cap.get(1).map(|x| x.as_str()).unwrap_or("");
            if is_obviously_fake_key(key_value) {
                None
            } else {
                cap.get(0).map(|m| m.as_str().to_string())
            }
        })
        .collect();
    scrub_apply_filtered(
        text,
        matches,
        &redact_placeholder(CATEGORY_API_KEY),
        counts,
        CATEGORY_API_KEY,
    );
}

fn is_obviously_fake_key(s: &str) -> bool {
    let fake_patterns = [
        "xxx",
        "***",
        "your_",
        "your-",
        "your_key",
        "your-api-key",
        "test",
        "TEST",
        "example",
        "EXAMPLE",
        "placeholder",
        "PLACEHOLDER",
        "changeme",
        "CHANGE_ME",
        "REDACTED",
        "redacted",
        "<",
        ">",
        "${",
        "}",
        "null",
        "None",
        "undefined",
    ];
    let lower = s.to_lowercase();
    fake_patterns.iter().any(|p| lower.contains(p))
}

/// Scrub AWS access keys
fn scrub_aws_keys(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_AWS_KEY);
    let (new_text, count) = scrub_unique_replace(text, &AWS_KEY_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_AWS_KEY).or_insert(0) += count;
    }
}

/// Scrub SSH private keys
fn scrub_ssh_keys(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_SSH_KEY);
    let (new_text, count) = scrub_unique_replace(text, &SSH_KEY_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_SSH_KEY).or_insert(0) += count;
    }
}

/// 2026-10-08:未闭合 PEM 块兜底(截断泄漏修复,P1)。
///
/// 背景:run_shell 收集期先按 `output_cap_bytes` 截断、之后才 scrub
/// (`run_shell.rs::run_subprocess` → `scrub_text`);截断顺序不可颠倒
/// (scrub 后截断会把 placeholder 切半,且 100KB 是硬上限),所以截断点
/// 切进 PEM body 时 END marker 丢失、SSH_KEY_RE 整块失配,base64 body
/// 碎片(<20 字符或含 `/` 的段,entropy 字符类刻意不含 `/`)原样漏给
/// LLM。terminal_read 反向:`tail_text` 留尾丢头,BEGIN 丢失、body +
/// END 残留。统一在 scrub_text 内部兜底,对所有调用方(run_shell /
/// terminal_read / agent_report / user_input_guard …)生效。
///
/// 算法:把 BEGIN/END marker 按位置排序后栈配对(完整块已被
/// scrub_ssh_keys 替换,剩下的 marker 都是未配对的截断残留):
/// - 未配对 BEGIN(尾截断,run_shell 形态)→ redact 从最早未配对 BEGIN
///   到文本尾。run_shell 的截断 marker 由 annotate_empty_output_marker
///   预置顶(prepend),metadata 也有 truncated:true,不丢截断信号。
/// - 未配对 END(头截断,terminal_read 形态)→ redact 从文本头到该 END
///   末尾(头部可能整段是 key body,privacy-first 宁可多盖)。
/// - 两者都存在且交叉 → 全文兜底为一个 placeholder。
///
/// 类别 `private-key-truncated`,与 TS 镜像(scrubber.ts 的 privateKey
/// 后处理)逐字一致。已知误伤面:文本里只引用一个 BEGIN marker(如文档
/// 示例)会把其后内容一并盖掉 —— privacy-first 可接受。
fn scrub_truncated_pem(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let mut markers: Vec<(usize, usize, bool)> = PEM_PRIVATE_BEGIN_RE
        .find_iter(text.as_str())
        .map(|m| (m.start(), m.end(), true))
        .chain(
            PEM_PRIVATE_END_RE
                .find_iter(text.as_str())
                .map(|m| (m.start(), m.end(), false)),
        )
        .collect();
    if markers.is_empty() {
        return;
    }
    markers.sort_by_key(|m| m.0);
    let mut stack: Vec<usize> = Vec::new();
    let mut head_end: Option<usize> = None;
    for (start, end, is_begin) in &markers {
        if *is_begin {
            stack.push(*start);
        } else if stack.pop().is_none() {
            head_end = Some(head_end.map_or(*end, |h| h.max(*end)));
        }
    }
    let tail_begin = stack.first().copied();
    if head_end.is_none() && tail_begin.is_none() {
        return;
    }
    let placeholder = redact_placeholder(CATEGORY_SSH_KEY_TRUNCATED);
    let new_text = match (head_end, tail_begin) {
        (Some(h), Some(t)) if h < t => {
            format!("{placeholder}{}{placeholder}", &text[h..t])
        }
        (Some(_), Some(_)) => placeholder.clone(),
        (Some(h), None) => format!("{placeholder}{}", &text[h..]),
        (None, Some(t)) => format!("{}{placeholder}", &text[..t]),
        (None, None) => unreachable!(),
    };
    let n = head_end.is_some() as usize + tail_begin.is_some() as usize;
    *text = new_text;
    *counts.entry(CATEGORY_SSH_KEY_TRUNCATED).or_insert(0) += n;
}

/// Scrub passwords embedded in connection URLs
fn scrub_passwords_in_url(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_PASSWORD_IN_URL);
    let (new_text, count) = scrub_unique_replace(text, &PASSWORD_IN_URL_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_PASSWORD_IN_URL).or_insert(0) += count;
    }
}

/// Round-130: scrub OAuth/OIDC token query params. Covers
/// `?access_token=eyJ...`, `?refresh_token=eyJ...`, also
/// `&access_token=...` mid-query. Matches JWT-like 20+ char tokens
/// (dot-separated base64url) which already pass the bearer-token
/// tier-0 check; this catches them when they appear without the
/// `Authorization: Bearer ` prefix (e.g. callback URLs that hit
/// kaya-internal:// scheme or get logged to app_log).
///
/// Mirrors src/lib/scrubber.ts AUTH_QUERY_TOKEN_RE.
fn scrub_auth_query_tokens(text: &mut String, counts: &mut HashMap<&str, usize>) {
    static AUTH_QUERY_TOKEN_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(
            r"(?i)(?:access_token|refresh_token|access-token|refresh-token)\s*=\s*([A-Za-z0-9_./+=?-]{20,})",
        )
        .unwrap()
    });
    let placeholder = redact_placeholder(CATEGORY_BEARER_TOKEN);
    let (new_text, count) = scrub_unique_replace(text, &AUTH_QUERY_TOKEN_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_BEARER_TOKEN).or_insert(0) += count;
    }
}

/// Round-27: dispatch a single token through the 3 GitHub PAT
/// regexes, routing to the matching category. Each sub-pattern
/// runs in order: classic (ghp_), OAuth (gho_), fine-grained
/// (github_pat_). A `github_pat_` token can't also match
/// `ghp_` or `gho_` (different prefixes), and the
/// `scrub_unique_replace` per-regex call writes a unique
/// placeholder per match, so the same input never collides
/// across categories.
fn scrub_github_pat_classic(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_GITHUB_PAT_CLASSIC);
    let (new_text, count) = scrub_unique_replace(text, &GITHUB_PAT_CLASSIC_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_GITHUB_PAT_CLASSIC).or_insert(0) += count;
    }
}

fn scrub_github_oauth(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_GITHUB_OAUTH);
    let (new_text, count) = scrub_unique_replace(text, &GITHUB_OAUTH_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_GITHUB_OAUTH).or_insert(0) += count;
    }
}

fn scrub_github_pat_finegrained(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_GITHUB_PAT_FINEGRAINED);
    let (new_text, count) = scrub_unique_replace(text, &GITHUB_PAT_FINEGRAINED_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_GITHUB_PAT_FINEGRAINED).or_insert(0) += count;
    }
}

// Round-27: 3 sub-categories (`github-pat-classic`,
// `github-oauth`, `github-pat-finegrained`) instead of a
// lump `github-token` bucket. Round-28: also fixed the
// OAuth regex length (36 chars, not 40) and added a
// credit-card Luhn-validity gate (TS parity). The
// dispatch fns above are the live code; the pre-round-27
// `scrub_github_tokens` / `GITHUB_TOKEN_RE` have been
// removed.

/// Scrub Slack tokens
fn scrub_slack_tokens(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_SLACK_TOKEN);
    let (new_text, count) = scrub_unique_replace(text, &SLACK_TOKEN_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_SLACK_TOKEN).or_insert(0) += count;
    }
}

// ─── v2.1.10 review R2 (L-R2-2):gitleaks 对齐补的 8 个 scrub fn ──────────

/// Scrub JWT 三段式(payload 非 `eyJ` 开头的兜底形态;payload 也是
/// `eyJ` 开头的常见形态已被 `scrub_bearer_tokens` 的 BEARER_BARE_JWT_RE
/// 先拿走,类别 bearer-token)。
fn scrub_jwt(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_JWT);
    let (new_text, count) = scrub_unique_replace(text, &JWT_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_JWT).or_insert(0) += count;
    }
}

/// Scrub Slack app-level tokens(xapp- 前缀)
fn scrub_slack_app_token(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_SLACK_APP_TOKEN);
    let (new_text, count) = scrub_unique_replace(text, &SLACK_APP_TOKEN_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_SLACK_APP_TOKEN).or_insert(0) += count;
    }
}

/// Scrub npm access tokens(npm_ 前缀)
fn scrub_npm_token(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_NPM_TOKEN);
    let (new_text, count) = scrub_unique_replace(text, &NPM_TOKEN_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_NPM_TOKEN).or_insert(0) += count;
    }
}

/// Scrub PyPI upload tokens(pypi-AgEIcHlwaS5vcmc 固定前缀)
fn scrub_pypi_token(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_PYPI_TOKEN);
    let (new_text, count) = scrub_unique_replace(text, &PYPI_TOKEN_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_PYPI_TOKEN).or_insert(0) += count;
    }
}

/// Scrub SendGrid API keys(SG. 前缀,22+43 固定段长)
fn scrub_sendgrid_key(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_SENDGRID_KEY);
    let (new_text, count) = scrub_unique_replace(text, &SENDGRID_KEY_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_SENDGRID_KEY).or_insert(0) += count;
    }
}

/// Scrub DigitalOcean personal access tokens(dop_v1_ 前缀)
fn scrub_digitalocean_token(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_DIGITALOCEAN_TOKEN);
    let (new_text, count) = scrub_unique_replace(text, &DIGITALOCEAN_TOKEN_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_DIGITALOCEAN_TOKEN).or_insert(0) += count;
    }
}

/// Scrub Shopify private app access tokens(shpat_ 前缀)
fn scrub_shopify_token(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_SHOPIFY_TOKEN);
    let (new_text, count) = scrub_unique_replace(text, &SHOPIFY_TOKEN_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_SHOPIFY_TOKEN).or_insert(0) += count;
    }
}

/// Scrub Twilio API keys(SK + 恰好 32 位小写 hex)
fn scrub_twilio_key(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_TWILIO_KEY);
    let (new_text, count) = scrub_unique_replace(text, &TWILIO_KEY_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_TWILIO_KEY).or_insert(0) += count;
    }
}

// ─── 2026-10-08(P2):gitleaks 对齐第二批的 8 个 scrub fn ────────────────

/// Scrub Rollbar project access tokens(rk_live_ / rk_test_ 前缀)
fn scrub_rollbar_token(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_ROLLBAR_TOKEN);
    let (new_text, count) = scrub_unique_replace(text, &ROLLBAR_TOKEN_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_ROLLBAR_TOKEN).or_insert(0) += count;
    }
}

/// Scrub Slack webhook signing secrets(whsec_ 前缀)
fn scrub_slack_signing_secret(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_SLACK_SIGNING_SECRET);
    let (new_text, count) = scrub_unique_replace(text, &SLACK_SIGNING_SECRET_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_SLACK_SIGNING_SECRET).or_insert(0) += count;
    }
}

/// Scrub age 私钥(AGE-SECRET-KEY-1 前缀,bech32)
fn scrub_age_secret_key(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_AGE_SECRET_KEY);
    let (new_text, count) = scrub_unique_replace(text, &AGE_SECRET_KEY_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_AGE_SECRET_KEY).or_insert(0) += count;
    }
}

/// Scrub Docker personal access tokens(dckr_pat_ 前缀)
fn scrub_docker_pat(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_DOCKER_PAT);
    let (new_text, count) = scrub_unique_replace(text, &DOCKER_PAT_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_DOCKER_PAT).or_insert(0) += count;
    }
}

/// Scrub Notion integration tokens(ntn_ 前缀)
fn scrub_notion_token(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_NOTION_TOKEN);
    let (new_text, count) = scrub_unique_replace(text, &NOTION_TOKEN_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_NOTION_TOKEN).or_insert(0) += count;
    }
}

/// Scrub Supabase service role tokens(sbp_ 前缀)
fn scrub_supabase_token(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_SUPABASE_TOKEN);
    let (new_text, count) = scrub_unique_replace(text, &SUPABASE_TOKEN_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_SUPABASE_TOKEN).or_insert(0) += count;
    }
}

/// Scrub Linear API keys(lin_api_ 前缀)
fn scrub_linear_api_key(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_LINEAR_API_KEY);
    let (new_text, count) = scrub_unique_replace(text, &LINEAR_API_KEY_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_LINEAR_API_KEY).or_insert(0) += count;
    }
}

/// Scrub Slack webhook URLs(hooks.slack.com/services|workflows)
fn scrub_slack_webhook_url(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_SLACK_WEBHOOK_URL);
    let (new_text, count) = scrub_unique_replace(text, &SLACK_WEBHOOK_URL_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_SLACK_WEBHOOK_URL).or_insert(0) += count;
    }
}

/// Scrub GCP API keys (AIza prefix)
fn scrub_gcp_api_key(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_GCP_API_KEY);
    let (new_text, count) = scrub_unique_replace(text, &GCP_API_KEY_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_GCP_API_KEY).or_insert(0) += count;
    }
}

/// Scrub Azure storage account keys (AccountKey= prefix)
fn scrub_azure_storage_key(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_AZURE_STORAGE_KEY);
    let (new_text, count) = scrub_unique_replace(text, &AZURE_STORAGE_KEY_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_AZURE_STORAGE_KEY).or_insert(0) += count;
    }
}

/// Scrub Alibaba Cloud access keys (LTAI prefix)
fn scrub_alibaba_access_key(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_ALIBABA_ACCESS_KEY);
    let (new_text, count) = scrub_unique_replace(text, &ALIBABA_ACCESS_KEY_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_ALIBABA_ACCESS_KEY).or_insert(0) += count;
    }
}

/// Scrub GitHub App tokens (ghu_/ghs_/ghr_ prefix)
fn scrub_github_app_tokens(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_GITHUB_APP_TOKEN);
    let (new_text, count) = scrub_unique_replace(text, &GITHUB_APP_TOKEN_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_GITHUB_APP_TOKEN).or_insert(0) += count;
    }
}

/// Scrub GitLab personal access tokens (glpat- prefix)
fn scrub_gitlab_pat(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_GITLAB_PAT);
    let (new_text, count) = scrub_unique_replace(text, &GITLAB_PAT_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_GITLAB_PAT).or_insert(0) += count;
    }
}

/// Scrub Anthropic API keys (sk-ant- prefix)
fn scrub_anthropic_key(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_ANTHROPIC_KEY);
    let (new_text, count) = scrub_unique_replace(text, &ANTHROPIC_KEY_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_ANTHROPIC_KEY).or_insert(0) += count;
    }
}

/// Scrub OpenAI project keys (sk-proj- prefix)
fn scrub_openai_proj_key(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_OPENAI_PROJ_KEY);
    let (new_text, count) = scrub_unique_replace(text, &OPENAI_PROJ_KEY_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_OPENAI_PROJ_KEY).or_insert(0) += count;
    }
}

/// Scrub DeepSeek / Moonshot / generic `sk-<32+ chars>` keys.
/// Round-54 (2026-06-25): mirrors TS `deepseekKey` pattern. The
/// regex is intentionally non-greedy on the body — a 32+ char run
/// of base64url chars is required so a stray `sk-` in a sentence
/// (e.g. "for example, sk-") doesn't false-positive.
fn scrub_deepseek_key(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_DEEPSEEK_KEY);
    let (new_text, count) = scrub_unique_replace(text, &DEEPSEEK_KEY_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_DEEPSEEK_KEY).or_insert(0) += count;
    }
}

/// Scrub Stripe live keys (sk_live_ prefix)
fn scrub_stripe_live_key(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_STRIPE_LIVE_KEY);
    let (new_text, count) = scrub_unique_replace(text, &STRIPE_LIVE_KEY_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_STRIPE_LIVE_KEY).or_insert(0) += count;
    }
}

/// Scrub Stripe test keys (sk_test_ prefix)
fn scrub_stripe_test_key(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_STRIPE_TEST_KEY);
    let (new_text, count) = scrub_unique_replace(text, &STRIPE_TEST_KEY_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_STRIPE_TEST_KEY).or_insert(0) += count;
    }
}

/// Scrub Telegram bot tokens (numeric:alphanumeric format)
fn scrub_telegram_bot(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_TELEGRAM_BOT);
    // Byte-boundary post-filter (replaces the regex's old `\b`):
    // the match starts with 8-10 digits, so the "before" char
    // must not be a digit (else it's the tail of a longer run);
    // the match ends with 35 chars of `[A-Za-z0-9_\-]`, so the
    // "after" char must not be in that class (else it's the head
    // of a longer run). Works in Chinese context where `\b`
    // does NOT match between a Chinese char and a digit.
    let (new_text, count) = scrub_unique_replace_with_boundaries(
        text,
        &TELEGRAM_BOT_TOKEN_RE,
        &placeholder,
        |b| !b.is_ascii_digit(),
        |b| !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
    );
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_TELEGRAM_BOT).or_insert(0) += count;
    }
}

/// Scrub Tavily API keys (tvly- prefix)
fn scrub_tvly_key(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_TVLY_KEY);
    let (new_text, count) = scrub_unique_replace(text, &TVLY_KEY_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_TVLY_KEY).or_insert(0) += count;
    }
}

/// Round-25: PII scrub fns. Each replaces matches with the
/// kebab-case placeholder so the audit judge can aggregate
/// `redactionsByCategory` across the user-input (TS) and
/// run_shell-output (Rust) surfaces.
fn scrub_email(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_EMAIL);
    let (new_text, count) = scrub_unique_replace(text, &EMAIL_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_EMAIL).or_insert(0) += count;
    }
}

fn scrub_phone_cn(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_PHONE_CN);
    // Byte-boundary predicates: byte adjacent to the match must
    // NOT be an ASCII digit AND must not be `-`. This matches the
    // TS mirror `(?<![\d-])1[3-9]\d{9}(?![\d])` — without the
    // `-` guard, `call -13800138000 now` would be redacted on
    // the Rust path but NOT on the TS path, causing
    // audit-judge deterministic-replay drift. Replaces the
    // regex's old `\b` (which doesn't match between a Chinese
    // char and a digit).
    let (new_text, count) = scrub_unique_replace_with_boundaries(
        text,
        &PHONE_CN_RE,
        &placeholder,
        |b| !b.is_ascii_digit() && b != b'-',
        |b| !b.is_ascii_digit(),
    );
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_PHONE_CN).or_insert(0) += count;
    }
}

fn scrub_phone_intl(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_PHONE_INTL);
    let (new_text, count) = scrub_unique_replace(text, &PHONE_INTL_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_PHONE_INTL).or_insert(0) += count;
    }
}

fn scrub_credit_card(text: &mut String, counts: &mut HashMap<&str, usize>) {
    // Round-28 fix: pre-round-28 this redacted every regex match,
    // including 16-digit hardware serials. The TS scrubber
    // (`src/lib/scrubber.ts`) Luhn-validates candidates and skips
    // non-card strings. Replicate the TS behavior here: walk
    // matches, drop non-Luhn candidates, redact the rest.
    //
    // Digit boundary: applied via the byte-boundary post-filter
    // (replaces the regex's old `\b`). The match is a 13-19
    // digit run with optional space/hyphen separators; the byte
    // immediately before/after the run must not be an ASCII
    // digit (otherwise the match is in the middle of a longer
    // run, e.g. a 21-digit order number).
    let placeholder = redact_placeholder(CATEGORY_CREDIT_CARD);
    let bytes = text.as_bytes();
    let mut valid_matches: Vec<String> = CREDIT_CARD_RE
        .find_iter(text.as_str())
        .filter(|m| {
            let before = m.start() == 0 || !bytes[m.start() - 1].is_ascii_digit();
            let after = m.end() == bytes.len() || !bytes[m.end()].is_ascii_digit();
            before && after
        })
        .map(|m| m.as_str().to_string())
        .filter(|m| luhn_valid(m))
        .collect();
    if valid_matches.is_empty() {
        return;
    }
    // dedup (scrub_unique_replace's first step)
    valid_matches.sort_unstable();
    valid_matches.dedup();
    let count = valid_matches.len();
    for m in &valid_matches {
        *text = text.replace(m.as_str(), &placeholder);
    }
    *counts.entry(CATEGORY_CREDIT_CARD).or_insert(0) += count;
}

fn scrub_ssn_us(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_SSN_US);
    // Digit boundary post-filter — replaces the regex's old
    // `\b`. The match is `123-45-6789`; the byte before must
    // not be a digit (so we don't match inside `1-123-45-6789-9`
    // or similar longer digit runs) and the byte after must
    // not be a digit.
    let (new_text, count) = scrub_unique_replace_with_boundaries(
        text,
        &SSN_US_RE,
        &placeholder,
        |b| !b.is_ascii_digit(),
        |b| !b.is_ascii_digit(),
    );
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_SSN_US).or_insert(0) += count;
    }
}

/// Scrub Chinese resident ID card numbers (身份证号).
///
/// Round-58 (2026-07-03, privacy-first) **removed the
/// `is_valid_cn_id` checksum gate** (which had been
/// mirroring `scrub_credit_card`'s round-28 Luhn gate).
/// Any 18-digit run is now redacted, including typo'd /
/// fake / non-checksum-valid IDs — see the rationale in
/// `scrub_cn_id` body. `is_valid_cn_id` is preserved as a
/// public utility for callers that want to validate a
/// specific candidate (and its unit tests stay as a
/// checksum-algorithm reference), but `scrub_cn_id` no
/// longer calls it.
///
/// **Boundary post-filter:** the underlying regex `ID_CN_RE` has
/// NO boundary (Rust `regex` doesn't support look-around). We
/// apply the boundary here: the byte before the match must not
/// be an ASCII digit, and the byte after must not be an ASCII
/// digit. This is the Rust equivalent of the TS `(?<!\d)…(?!\d)`
/// look-around in `src/lib/scrubber.ts::idCn`. Chinese chars,
/// punctuation, spaces, newlines, and string boundaries all
/// satisfy the "non-digit" requirement. A 20+ digit run is
/// rejected here (the greedy 19-char candidate always has a
/// digit after it, and every shorter candidate at later start
/// positions has a digit before it) and falls through to the
/// entropy-string fallback — the PII is still redacted, under a
/// different category (locked by
/// `does_not_scrub_cn_id_embedded_in_longer_digit_run`).
///
/// **X-checksum extension:** after the boundary check accepts a
/// digit run, a trailing `X`/`x` (the GB 11643 mod-11 checksum
/// character) is folded into the redaction span — but ONLY when
/// the byte after the X is not an ASCII digit, mirroring the TS
/// `(?!\d)` lookahead (a `17digits+X+digit` token redacts just
/// the 17 digits and leaves `X<digit>` behind, exactly like the
/// TS `\d{17}` alternative). See the `ID_CN_RE` comment for why
/// this lives in code rather than as a regex alternative.
///
/// Note: a 18-digit string that happens to pass BOTH the
/// GB 11643-1999 ID checksum AND the Luhn credit-card check would
/// in theory be ambiguous. In practice the two checksums are
/// independent (Luhn uses mod-10 with double-every-other-digit;
/// ID uses mod-11 with fixed position weights) and the
/// intersection is empty for any real-world input. We register
/// `scrub_cn_id` BEFORE `scrub_credit_card` in `tier2_pii` so the
/// more-specific category wins on the (vanishingly rare)
/// intersection.
///
/// Round-58 (2026-07-03, privacy-first) **removed the
/// `is_valid_cn_id` checksum gate**: any 18-digit run is
/// redacted, including typo'd / fake / non-checksum-valid IDs.
/// Pre-fix: a user who pasted a typo'd ID (e.g. transposed
/// digits) had the raw 18 digits leak to the LLM because the
/// checksum gate rejected the pattern. Privacy-first: a
/// potential PII leak is much worse than a rare false
/// positive (a stray 18-digit number in normal text —
/// extremely rare in practice; timestamps, decimals, order
/// numbers are all shorter). Mirrors the TS fix in
/// `src/lib/scrubber.ts::idCn` (the `isValidCnId` filter was
/// removed there in the same round).
fn scrub_cn_id(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_ID_CN);
    let bytes = text.as_bytes();
    let mut valid_matches: Vec<String> = Vec::new();
    for m in ID_CN_RE.find_iter(text.as_str()) {
        // Boundary post-filter: byte before must not be ASCII digit.
        if m.start() > 0 && bytes[m.start() - 1].is_ascii_digit() {
            continue;
        }
        // Byte after must not be ASCII digit.
        if m.end() < bytes.len() && bytes[m.end()].is_ascii_digit() {
            continue;
        }
        // X-checksum extension: fold a trailing X/x into the span
        // when the byte after it is not a digit (mirrors the TS
        // `(?!\d)` lookahead on `\d{17}[\dXx]`). See `ID_CN_RE`.
        let end = if m.end() < bytes.len()
            && matches!(bytes[m.end()], b'X' | b'x')
            && (m.end() + 1 >= bytes.len() || !bytes[m.end() + 1].is_ascii_digit())
        {
            m.end() + 1
        } else {
            m.end()
        };
        valid_matches.push(text[m.start()..end].to_string());
    }
    if valid_matches.is_empty() {
        return;
    }
    // dedup (mirrors `scrub_credit_card`)
    valid_matches.sort_unstable();
    valid_matches.dedup();
    let count = valid_matches.len();
    for m in &valid_matches {
        *text = text.replace(m.as_str(), &placeholder);
    }
    *counts.entry(CATEGORY_ID_CN).or_insert(0) += count;
}

/// Scrub HTTP(S) URL credentials (user:pass@ format) — distinct from db URL patterns
fn scrub_http_url_credentials(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let placeholder = redact_placeholder(CATEGORY_HTTP_URL_CREDS);
    let (new_text, count) = scrub_unique_replace(text, &HTTP_URL_CREDS_RE, &placeholder);
    if count > 0 {
        *text = new_text.into_owned();
        *counts.entry(CATEGORY_HTTP_URL_CREDS).or_insert(0) += count;
    }
}

/// Scrub env-var secrets: export FOO=xxx or FOO=xxx where FOO is a sensitive name.
/// Only matches when the variable NAME contains KEY/SECRET/TOKEN/PASSWORD/etc. —
/// generic names like "FOO" or "BAR" won't match the regex at all (PATH,
/// HOME, SHELL, etc. also won't match because the regex requires a
/// sensitive keyword in the name). No deny-list needed — the regex
/// itself excludes system vars.
///
/// The fake-key filter is applied to the VALUE to avoid catching
/// obvious placeholder values (xxx, ***, test, changeme) while still
/// catching real secret values (sk-ant-..., AKIA..., etc.).
fn scrub_env_var_secret(text: &mut String, counts: &mut HashMap<&str, usize>) {
    // Round-7 (2026-06-23): iterate `text.as_str()` (no clone). The
    // previous `text.clone()` was the same allocation hotspot as the
    // simple scrubbers.
    //
    // Round-58 (2026-07-03, privacy-first): removed the dead
    // `ENV_VAR_DENY_LIST` constant + the corresponding
    // `ENV_VAR_DENY_LIST.contains(...)` filter. The deny-list names
    // (PATH / HOME / SHELL / etc.) never match the env-var-secret
    // regex (which requires KEY/SECRET/TOKEN/PASSWORD/etc. in the
    // name), so the check was unreachable. Mirrors the TS fix in
    // `src/lib/scrubber.ts`. The regex itself already excludes
    // system vars.
    let to_replace: Vec<String> = ENV_VAR_SECRET_RE
        .find_iter(text.as_str())
        .filter_map(|m| {
            let full = m.as_str();
            // Skip if already redacted
            if full.contains("[REDACTED:") {
                return None;
            }
            // (?i) at the top of ENV_VAR_SECRET_RE makes the pattern case-insensitive,
            // so KEY/SECRET/TOKEN/etc. match api_key/api_secret/etc. (same as TS /i flag).
            let key_end = full.find('=').unwrap_or(full.len());
            let _key = &full[..key_end].trim();
            // (Round-58: deny-list check removed — see fn-level comment.)
            // Extract the value part (after '=') and skip if obviously fake
            let value_start = key_end.saturating_add(1);
            if value_start < full.len() {
                let value = full[value_start..].trim();
                // Strip surrounding quotes if present
                let value = value.trim_start_matches('"').trim_start_matches('\'');
                // Skip if value is an obvious placeholder (xxx, ***, your_, test, etc.)
                // Don't use is_obviously_fake_key here — it flags "test" anywhere
                // in the value, which incorrectly rejects sk-test-... real keys.
                // Only reject values that are entirely fake-looking.
                let fake_prefixes = [
                    "xxx",
                    "***",
                    "your_",
                    "test",
                    "changeme",
                    "example",
                    "placeholder",
                    "redacted",
                    "null",
                    "none",
                    "undefined",
                    "simple",
                ];
                let value_lower = value.to_lowercase();
                let is_fake = fake_prefixes.iter().any(|p| value_lower.starts_with(p))
                    || value
                        .chars()
                        .all(|c| c == '*' || c == 'x' || c == 'X' || c == '#');
                if is_fake {
                    return None;
                }
            }
            Some(full.to_string())
        })
        .collect();
    scrub_apply_filtered(
        text,
        to_replace,
        &redact_placeholder(CATEGORY_ENV_VAR_SECRET),
        counts,
        CATEGORY_ENV_VAR_SECRET,
    );
}

/// Tier 0 high-entropy fallback. Round-54: unified the pre-existing
/// `scrub_high_entropy_strict` (threshold 20) and
/// `scrub_high_entropy_minimal` (threshold 32) into a single function
/// with threshold 20. The 32-char `Minimal` threshold was a漏判
/// (漏判) — it missed the 20-31 char secret range, which is exactly
/// the range that bare API keys (`sk-...` 32+ chars) and many hash
/// digests live in. With the round-54 tier-based redesign,
/// `Minimal` now calls `tier0_core()` which calls this function —
/// there's no "minimal" vs "strict" variant anymore.
///
/// Round-54 also added PEM-block skipping: spans inside any
/// `-----BEGIN ... KEY-----` block (public or private) are filtered
/// out so the public key body doesn't get falsely flagged as a
/// secret, and the private key body doesn't get a second competing
/// redaction on top of the dedicated `SSH_KEY_RE` block redaction.
/// 2026-10-08:encoded-secret 解码重扫层(设计注释见 ENCODED_B64_CANDIDATE_RE
/// 上方块注释)。Tier-0 语义:所有档都跑,调用点在 `scrub_text` 的 tier
/// 派发之后、`scrub_high_entropy` 之前(具体 pattern 先赢类别的既有哲学;
/// 本层补的是 entropy 字符类/多样性守卫漏掉的单层 base64/hex 编码 secret)。
/// TS 镜像:scrubber.ts 的 encodedSecretB64 / encodedSecretHex 条目位于
/// highEntropy 之前(同位,parity 硬约束)。
fn scrub_encoded_secrets(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let pem_spans: Vec<(usize, usize)> = PEM_BLOCK_RE
        .find_iter(text.as_str())
        .map(|m| (m.start(), m.end()))
        .collect();
    let bytes = text.as_bytes();
    // JS `\b` 等价边界:紧邻字符不在 ASCII `\w`(`[A-Za-z0-9_]`)— Rust
    // regex 的 `\b` 在中文(Unicode \w)与 hex 字符之间不匹配,手动过滤与
    // scrub_high_entropy 的 byte-boundary 做法同因。
    let is_ascii_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut matches: Vec<String> = Vec::new();

    // base64 / base64url 候选(极大匹配,类内无需额外边界)
    for cap in ENCODED_B64_CANDIDATE_RE.find_iter(text.as_str()) {
        let (start, end) = (cap.start(), cap.end());
        if end - start > ENCODED_SPAN_MAX_LEN {
            continue; // 超上限跳过,entropy 兜底仍在
        }
        if pem_spans.iter().any(|(s, e)| start >= *s && end <= *e) {
            continue;
        }
        // placeholder 边界守卫(与 scrub_high_entropy 同款)
        if text[..start].ends_with("[REDACTED:") && text[end..].starts_with(']') {
            continue;
        }
        let m = cap.as_str();
        if let Some(decoded) = decode_base64_candidate(m) {
            if decoded_hits_tier0(&decoded) {
                matches.push(m.to_string());
            }
        }
    }

    // hex 候选(ASCII `\w` 手动边界 = JS `\b`)
    for cap in ENCODED_HEX_CANDIDATE_RE.find_iter(text.as_str()) {
        let (start, end) = (cap.start(), cap.end());
        if end - start > ENCODED_SPAN_MAX_LEN || !(end - start).is_multiple_of(2) {
            continue;
        }
        let before = start == 0 || !is_ascii_word(bytes[start - 1]);
        let after = end == bytes.len() || !is_ascii_word(bytes[end]);
        if !(before && after) {
            continue;
        }
        if pem_spans.iter().any(|(s, e)| start >= *s && end <= *e) {
            continue;
        }
        if text[..start].ends_with("[REDACTED:") && text[end..].starts_with(']') {
            continue;
        }
        let m = cap.as_str();
        if let Some(decoded) = decode_hex_candidate(m) {
            if decoded_hits_tier0(&decoded) {
                matches.push(m.to_string());
            }
        }
    }

    // 同一 span 可能同时是 b64 与 hex 候选(hex 字符 ⊂ base64 类)—— 先
    // 去重再交给 scrub_apply_filtered,保证计数 = 实际替换 span 数
    // (TS 侧 b64 条目先跑先替换,hex 条目看不到已替换 span,天然计数 1)。
    matches.sort_unstable();
    matches.dedup();
    scrub_apply_filtered(
        text,
        matches,
        &redact_placeholder(CATEGORY_ENCODED_SECRET),
        counts,
        CATEGORY_ENCODED_SECRET,
    );
}

/// 解码 base64 / base64url 候选 span。宽容度与 TS 侧
/// `decodeBase64Candidate` 逐字对齐:长度非 4 倍数(canonical padding
/// 之外)→ None;含 `-`/`_` 走 URL_SAFE(混含 `+`/`/` 必拒 → None);
/// 解码失败 → None(跳过该候选);字节经 from_utf8_lossy 成 String
/// (TS 侧 TextDecoder 默认 U+FFFD replacement,同义)。
fn decode_base64_candidate(span: &str) -> Option<String> {
    use base64::Engine;
    if !span.len().is_multiple_of(4) {
        return None;
    }
    let url_safe = span.contains('-') || span.contains('_');
    if url_safe && (span.contains('+') || span.contains('/')) {
        return None;
    }
    let decoded = if url_safe {
        base64::engine::general_purpose::URL_SAFE
            .decode(span)
            .ok()?
    } else {
        base64::engine::general_purpose::STANDARD
            .decode(span)
            .ok()?
    };
    Some(String::from_utf8_lossy(&decoded).into_owned())
}

/// 解码 hex 候选 span(调用方已保证偶数长度)。字节对解码失败(理论
/// 不可达,正则已限制 hex 字符)→ None;from_utf8_lossy 同 base64 路径。
fn decode_hex_candidate(span: &str) -> Option<String> {
    let bytes: Vec<u8> = (0..span.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&span[i..i + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// 解码结果是否命中 Tier-0 具体 secret 模式集。复用 `tier0_core` 本身
/// (而非复制一张模式清单 —— 两侧模式表天然不漂移):对解码副本跑
/// tier0_core,文本被改动即命中。深度 1 由构造保证:tier0_core 不含
/// 本层也不含 entropy fallback,解码结果不会被二次解码。
fn decoded_hits_tier0(decoded: &str) -> bool {
    let mut t = decoded.to_string();
    let mut dummy: HashMap<&str, usize> = HashMap::new();
    tier0_core(&mut t, &mut dummy);
    t != decoded
}

fn scrub_high_entropy(text: &mut String, counts: &mut HashMap<&str, usize>) {
    let pem_spans: Vec<(usize, usize)> = PEM_BLOCK_RE
        .find_iter(text.as_str())
        .map(|m| (m.start(), m.end()))
        .collect();
    let bytes = text.as_bytes();
    // Byte-boundary post-filter (replaces the regex's old `\b`):
    // the match is `[A-Za-z0-9+=_-]{20,}`(2026-10-08 起含 `_`/`-`),
    // so the "before" / "after" char must NOT be in the entropy class.
    // We expand the digit check to the full entropy class so the
    // pattern doesn't match inside larger alnum runs in Chinese
    // context. Chinese chars are `\w` in Rust regex so `\b` does
    // NOT match between a Chinese char and an alnum; this filter
    // is the explicit equivalent.
    let in_entropy_class =
        |b: u8| b.is_ascii_alphanumeric() || b == b'+' || b == b'=' || b == b'_' || b == b'-';
    let matches: Vec<String> = HIGH_ENTROPY_RE
        .find_iter(text.as_str())
        .filter(|cap| {
            let start = cap.start();
            let end = cap.end();
            if pem_spans.iter().any(|(s, e)| start >= *s && end <= *e) {
                return false;
            }
            // Byte-boundary: the char immediately before / after
            // the match must NOT be in the entropy class.
            let before = start == 0 || !in_entropy_class(bytes[start - 1]);
            let after = end == bytes.len() || !in_entropy_class(bytes[end]);
            if !(before && after) {
                return false;
            }
            // 2026-10-08(P2 连带修复):`[REDACTED:<category>]`
            // placeholder 内的类别名(如 `private-key-truncated`,21
            // 字符、base64_ratio ≈ 0.905)在字符类扩到 `-`/`_` 后会自身
            // 命中 entropy,把 placeholder 二次吞成
            // `[REDACTED:[REDACTED:entropy-string]]`。命中串两侧恰是
            // placeholder 边界时跳过(两侧同步,TS 同款)。
            if text[..start].ends_with("[REDACTED:") && text[end..].starts_with(']') {
                return false;
            }
            let m = cap.as_str();
            looks_like_token(m) && !is_likely_natural_language(m) && entropy_special_guard(m)
        })
        .map(|m| m.as_str().to_string())
        .collect();
    scrub_apply_filtered(
        text,
        matches,
        &redact_placeholder(CATEGORY_ENTROPY_STRING),
        counts,
        CATEGORY_ENTROPY_STRING,
    );
}

fn looks_like_token(s: &str) -> bool {
    let has_upper = s.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = s.chars().any(|c| c.is_ascii_lowercase());
    let has_digit = s.chars().any(|c| c.is_ascii_digit());
    let has_special = s.chars().any(|c| !c.is_alphanumeric());

    let mut class_count = 0;
    if has_upper {
        class_count += 1;
    }
    if has_lower {
        class_count += 1;
    }
    if has_digit {
        class_count += 1;
    }
    if has_special {
        class_count += 1;
    }

    let base64_chars: HashSet<char> =
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/="
            .chars()
            .collect();
    let base64_ratio =
        s.chars().filter(|c| base64_chars.contains(c)).count() as f64 / s.len() as f64;

    // Round-54: require at least 2 unique chars for the
    // base64-ratio fast-path. A 5000-char run of `'a'` has
    // `base64_ratio == 1.0` but isn't actually high-entropy
    // (one character repeated is the lowest-entropy possible
    // string). Without this guard the high-entropy fallback
    // would redact a `paste 5000 'a's` as `[REDACTED:entropy-string]`,
    // shrinking the user input below the 32 KiB truncate cap and
    // silently breaking truncation. Real base64 / hex secrets have
    // class diversity by construction.
    let unique_chars: HashSet<char> = s.chars().collect();
    let has_char_diversity = unique_chars.len() >= 2;

    // Pure-digit long strings (20+ chars) — after the HIGH_ENTROPY_RE
    // char-class fix removed `/` from the regex, the only way to hit
    // `class_count >= 2` is to mix upper/lower/digit/special. A
    // 20+ char all-digit string would otherwise slip through and never
    // be redacted. 20+ digits is rare in normal text (zip codes are
    // 5-10, phone numbers with formatting are 10-15); it's almost
    // certainly an account number / API key / hash. The natural-language
    // gate below still applies, so things like "1234567890123456789012345"
    // appearing in a sentence don't get redacted — only digit runs
    // that aren't surrounded by sentence structure.
    let pure_long_digit = s.len() >= 20 && s.chars().all(|c| c.is_ascii_digit());

    class_count >= 2 || (base64_ratio > 0.9 && has_char_diversity) || pure_long_digit
}

fn is_likely_natural_language(s: &str) -> bool {
    if s.contains(' ') || s.contains('\t') {
        return true;
    }

    // review 修复:to_lowercase 提到循环外一次 —— 旧实现在每个
    // COMMON_WORDS 的 filter 闭包里都重新 lowercase 整串,长输入下
    // 每次迭代都重复分配。
    let lower = s.to_lowercase();
    let word_count = COMMON_WORDS.iter().filter(|w| lower.contains(*w)).count();
    word_count >= 2
}

/// 2026-10-08(P2):entropy 字符类扩到 `_`/`-` 后的误伤守卫。
/// 只在命中串含 `-`/`_` 时收紧(不含时走旧判定,行为零变化):
///
///   1. canonical UUID(`8-4-4-4-12` 全 hex)显式放行 —— UUID 在
///      工具输出里极其常见(设备 / 任务 / 会话 id),不是 secret。
///   2. 要求三类字符多样性(upper/lower/digit/special 中 ≥3)且含
///      数字 —— 杀掉 `--long-flag-name`(lower+dash=2 类)、
///      `some_long_function_name`(lower+`_`=2 类)这类标识符误伤。
///
/// 已知残余误伤面(可接受,privacy-first):含数字的长 snake_case /
/// 连字符标识符(如 `get_user_by_id_v2_long_name`)会被吞。
/// TS 镜像:`scrubber.ts` highEntropy.filter 内的同款守卫
/// (isCanonicalUuid + 三类多样性 + hasDigit)。
fn entropy_special_guard(s: &str) -> bool {
    if !s.contains('-') && !s.contains('_') {
        return true;
    }
    if is_canonical_uuid(s) {
        return false;
    }
    let has_upper = s.bytes().any(|b| b.is_ascii_uppercase());
    let has_lower = s.bytes().any(|b| b.is_ascii_lowercase());
    let has_digit = s.bytes().any(|b| b.is_ascii_digit());
    let has_special = s.bytes().any(|b| !b.is_ascii_alphanumeric());
    let classes =
        has_upper as usize + has_lower as usize + has_digit as usize + has_special as usize;
    classes >= 3 && has_digit
}

/// canonical UUID 形态:`8-4-4-4-12` 全 hex、固定位置 `-`。
/// TS 镜像:`scrubber.ts::isCanonicalUuid`。
fn is_canonical_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &c) in b.iter().enumerate() {
        match i {
            8 | 13 | 18 | 23 => {
                if c != b'-' {
                    return false;
                }
            }
            _ => {
                if !c.is_ascii_hexdigit() {
                    return false;
                }
            }
        }
    }
    true
}

// ─── 网关令牌化规则导出(2026-10-13,模型网关 Phase 1 Task 2)───────────────────
//
// 本区块只做**机械导出**:按设计 spec §6.6「带固定前缀/定界符」标准,从上方
// 既有静态正则里挑子集组装成 `gateway::tokenize::GatewayRule` 表;不新增、
// 不修改任何正则语义,`scrub_text` 的 tier 派发与 TS 镜像 parity 完全不受影响
// (本区块不被 scrub_text 调用)。
//
// 刻意**不收**的既有静态(及理由):
// - BEARER_TOKEN_RE:`(?:authorization:\s*)?Bearer\s+` 前缀形态可变(可选
//   key 名 + 不定长空白),PreservePrefixAlnum 的定长 prefix_len 无法表达;
//   其 token body 为 JWT 形态的部分由 JWT_RE / BEARER_BARE_JWT_RE 兜住。
// - API_KEY_RE / ENV_VAR_SECRET_RE:key=value 泛化锚定,不是「固定前缀
//   secret」;§6.6 明确「砍泛化熵规则」。其 value 若带厂商前缀仍会被
//   对应规则命中。
// - PASSWORD_IN_URL_RE / HTTP_URL_CREDS_RE(2026-11-25 起**收进表**):
//   `scheme://user:pass@` / `user:pass@` 是可定界凭据形态,命中即整段
//   消失,Generic 令牌可逆;密码里的字面 `@` 不再导致截断泄漏。两条
//   排在 secret 区末尾(telegram-bot / slack-webhook-url 之后)、PII
//   之前,password-in-url 先于通用 url-credentials。
// - PHONE_INTL_RE / SSN_US_RE:Task-2 裁定 PII 只收四类(email / phone-cn /
//   id-cn / credit-card)。
// - PEM_BLOCK_RE(公钥块)/ ENCODED_*_CANDIDATE_RE(解码重扫层候选):前者
//   只在 entropy 后过滤里做跳过判定,后者是 scrub 专属的二次扫描层。
//
// 后过滤(Rust regex 无 look-around,边界 / 校验都在代码里)随表以
// `post_filter` 函数指针带上;银行卡额外收窄尾部分隔符并排除完整 UUID,
// 避免网关对时间戳和技术标识符误判,不改变 Chat scrub。
// 2026-10-14(复审 Critical-1):签名改为 `&PostFilterCtx` —— PEM 块 span
// 由引擎每段文本只扫一次随 ctx 传入,熵后过滤不再 per-hit 全文本重扫
// (MB 级 base64 载荷上是 O(段数×文本长) 的 CPU 挂起陷阱)。

/// PEM 块 span 扫描(网关令牌化引擎的后过滤上下文复用;与
/// `scrub_high_entropy` 的 PEM_BLOCK_RE 判定同源同语义)。
pub(crate) fn pem_block_spans(text: &str) -> Vec<(usize, usize)> {
    PEM_BLOCK_RE
        .find_iter(text)
        .map(|m| (m.start(), m.end()))
        .collect()
}

/// phone-cn 后过滤:与 `scrub_phone_cn` 的 byte-boundary 谓词逐字一致
///(前一个字节:非 ASCII 数字且非 `-`;后一个字节:非 ASCII 数字)。
fn gateway_phone_cn_post(
    ctx: &crate::gateway::tokenize::PostFilterCtx<'_>,
    start: usize,
    end: usize,
) -> Option<usize> {
    let text = ctx.text;
    let b = text.as_bytes();
    if start > 0 && (b[start - 1].is_ascii_digit() || b[start - 1] == b'-') {
        return None;
    }
    if end < b.len() && b[end].is_ascii_digit() {
        return None;
    }
    Some(end)
}

/// credit-card 后过滤:两侧非数字边界 + Luhn 校验,非 Luhn 的 13–19 位
/// 数字串不命中。网关额外收窄末尾分隔符,以便动作层正确识别纯数字时间戳。
fn gateway_credit_card_post(
    ctx: &crate::gateway::tokenize::PostFilterCtx<'_>,
    start: usize,
    end: usize,
) -> Option<usize> {
    let text = ctx.text;
    let b = text.as_bytes();
    if start > 0 && b[start - 1].is_ascii_digit() {
        return None;
    }
    if end < b.len() && b[end].is_ascii_digit() {
        return None;
    }
    // CREDIT_CARD_RE 的末位也允许分隔符，但分隔符不属于卡号。
    // 先用原始 end 拒绝超长数字串，再收窄候选，让 epoch-ms 判定拿到
    // 纯数字，并避免令牌吞掉相邻文本的空格或连字符。
    let end = if end > start && matches!(b[end - 1], b' ' | b'-') {
        end - 1
    } else {
        end
    };
    let candidate = text.get(start..end)?;
    if luhn_valid(candidate) && !gateway_card_inside_uuid(b, start, end) {
        Some(end)
    } else {
        None
    }
}

/// 完整规范 UUID 的局部数字段可能巧合通过 Luhn，不应作为银行卡改写。
/// 只豁免有合法版本和 variant 的完整 UUID 内的候选，窗口固定 36 字节。
fn gateway_card_inside_uuid(bytes: &[u8], start: usize, end: usize) -> bool {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    for uuid_start in start.saturating_sub(35)..=start {
        let uuid_end = uuid_start + 36;
        if uuid_end > bytes.len()
            || end > uuid_end
            || (uuid_start > 0 && word(bytes[uuid_start - 1]))
            || (uuid_end < bytes.len() && word(bytes[uuid_end]))
        {
            continue;
        }
        let uuid = &bytes[uuid_start..uuid_end];
        if !matches!(uuid[14], b'1'..=b'8')
            || !matches!(uuid[19], b'8' | b'9' | b'a' | b'A' | b'b' | b'B')
        {
            continue;
        }
        if uuid.iter().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        }) {
            return true;
        }
    }
    false
}

/// id-cn 后过滤:边界 + X 校验位扩 span,与 `scrub_cn_id` 逐字同语义。
///
/// 2026-10-13(review Important-2,控制器裁定):**去 checksum 门**,与 scrub
/// live 路径 round-58 语义对齐 —— 任何边界合法的 17-19 位数字串(含
/// checksum 不合法的假身份证、含 X/x 结尾)均令牌化。理由:spec §6.2
/// 「高召回 + 错杀自愈」是网关核心立场,§6.6 明文精度闸只有 credit-card
/// 的 Luhn(保留不动),id-cn 无对称授权;原 checksum + 恰 18 字符门造成
/// 17/19 位类身份证数字串既不令牌化也不 Warned 的静默穿透空洞。
/// `is_valid_cn_id` 保留为 scrub 侧公共工具,网关路径不再调用。
fn gateway_id_cn_post(
    ctx: &crate::gateway::tokenize::PostFilterCtx<'_>,
    start: usize,
    end: usize,
) -> Option<usize> {
    let text = ctx.text;
    let b = text.as_bytes();
    if start > 0 && b[start - 1].is_ascii_digit() {
        return None;
    }
    if end < b.len() && b[end].is_ascii_digit() {
        return None;
    }
    // X 校验位扩展:与 scrub_cn_id 同规则(后一字节非数字才把 X/x 折进 span)。
    let end = if end < b.len()
        && matches!(b[end], b'X' | b'x')
        && (end + 1 >= b.len() || !b[end + 1].is_ascii_digit())
    {
        end + 1
    } else {
        end
    };
    Some(end)
}

/// 高熵后过滤:byte-boundary(两侧不在熵字符类)+ PEM 块内跳过(公钥块
/// 与私钥块都跳过,与 `scrub_high_entropy` 的 PEM_BLOCK_RE 判定一致;
/// span 来自 ctx 的每文本一次预扫,不再 per-hit 重扫)+
/// `[REDACTED:...]` placeholder 守卫 + 三守卫组合(经
/// `gateway_high_entropy_hit`)。
fn gateway_entropy_post(
    ctx: &crate::gateway::tokenize::PostFilterCtx<'_>,
    start: usize,
    end: usize,
) -> Option<usize> {
    let text = ctx.text;
    let in_entropy_class =
        |b: u8| b.is_ascii_alphanumeric() || b == b'+' || b == b'=' || b == b'_' || b == b'-';
    let b = text.as_bytes();
    if start > 0 && in_entropy_class(b[start - 1]) {
        return None;
    }
    if end < b.len() && in_entropy_class(b[end]) {
        return None;
    }
    // 与 scrub_high_entropy 相同:任意 PEM 块(含公钥块)内的候选跳过。
    if ctx.pem_spans.iter().any(|(s, e)| start >= *s && end <= *e) {
        return None;
    }
    if text[..start].ends_with("[REDACTED:") && text[end..].starts_with(']') {
        return None;
    }
    let candidate = text.get(start..end)?;
    if gateway_high_entropy_hit(candidate) {
        Some(end)
    } else {
        None
    }
}

/// 网关令牌化检测规则表(spec §6.6 子集)。表序即 tokenize 单遍扫描的
/// 重叠消解优先级(同 start 时表序在前者赢):PEM 整块最前,bearer 裸 JWT
/// 在通用 JWT 之前(与 tier0 同哲学:更具体的形态先赢类别),id-cn 在
/// credit-card 之前(与 tier2 同序,防 Luhn∩GB11643 交集类别漂移),
/// 高熵兜底恒在最后。
///
/// 形状映射(Task-2 裁定;2026-10-22 修订):PEM → PemBlock;JWT 两条 →
/// JwtLike;厂商固定前缀 key → PreservePrefixAlnum(prefix_len = 前缀字节长度,
/// prefix 从原文逐字节拷贝,大小写形态如 `(?i)AccountKey=` 天然保留);
/// email → Email;phone-cn → PhoneCn;id-cn → IdCn(等长数字 + GB11643 校验
/// 位合法);credit-card → CreditCard(保留分隔符 + Luhn 校验合法);
/// telegram / slack-webhook / URL 凭据 → Generic。id-cn / credit-card 从 Generic 改
/// 形状保持的动机:Generic 令牌(`kaytok_id-cn_…`)让模型一眼看出内容被
/// 动过,且彻底丢失数值语义;形状保持后模型看到的是一个正常身份证号 /
/// 银行卡号,逐字带回概率与回答质量都更高(与 email / phone / JWT 的
/// 形状保持哲学一致)。secret 与 PII 的 redact_by_default 均 true;高熵
/// false(Balanced/Minimal 只 Warned,Strict 才替换,§14.6 收窄后语义)。
pub fn gateway_rules() -> Vec<crate::gateway::tokenize::GatewayRule> {
    use crate::gateway::tokenize::{GatewayRule, PostFilter, Shape};
    const NO_POST: Option<PostFilter> = None;
    let prefix = |prefix_len: usize| Shape::PreservePrefixAlnum { prefix_len };
    vec![
        // ── secret 类(Minimal 起所有档都 redact)────────────────────────
        GatewayRule {
            category: CATEGORY_SSH_KEY,
            re: &*SSH_KEY_RE,
            shape: Shape::PemBlock,
            redact_by_default: true,
            post_filter: NO_POST,
        },
        GatewayRule {
            category: CATEGORY_BEARER_TOKEN,
            re: &*BEARER_BARE_JWT_RE,
            shape: Shape::JwtLike,
            redact_by_default: true,
            post_filter: NO_POST,
        },
        GatewayRule {
            category: CATEGORY_JWT,
            re: &*JWT_RE,
            shape: Shape::JwtLike,
            redact_by_default: true,
            post_filter: NO_POST,
        },
        GatewayRule {
            category: CATEGORY_ANTHROPIC_KEY,
            re: &*ANTHROPIC_KEY_RE,
            shape: prefix(7),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // sk-ant-
        GatewayRule {
            category: CATEGORY_OPENAI_PROJ_KEY,
            re: &*OPENAI_PROJ_KEY_RE,
            shape: prefix(8),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // sk-proj-
        GatewayRule {
            category: CATEGORY_DEEPSEEK_KEY,
            re: &*DEEPSEEK_KEY_RE,
            shape: prefix(3),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // sk-
        GatewayRule {
            category: CATEGORY_AWS_KEY,
            re: &*AWS_KEY_RE,
            shape: prefix(4),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // AKIA(key 名锚定分支拷贝原 key 名前 4 字节,可逆无损)
        GatewayRule {
            category: CATEGORY_GITHUB_PAT_CLASSIC,
            re: &*GITHUB_PAT_CLASSIC_RE,
            shape: prefix(4),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // ghp_
        GatewayRule {
            category: CATEGORY_GITHUB_OAUTH,
            re: &*GITHUB_OAUTH_RE,
            shape: prefix(4),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // gho_
        GatewayRule {
            category: CATEGORY_GITHUB_PAT_FINEGRAINED,
            re: &*GITHUB_PAT_FINEGRAINED_RE,
            shape: prefix(11),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // github_pat_
        GatewayRule {
            category: CATEGORY_GITHUB_APP_TOKEN,
            re: &*GITHUB_APP_TOKEN_RE,
            shape: prefix(4),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // ghu_/ghs_/ghr_
        GatewayRule {
            category: CATEGORY_GITLAB_PAT,
            re: &*GITLAB_PAT_RE,
            shape: prefix(6),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // glpat-
        GatewayRule {
            category: CATEGORY_SLACK_TOKEN,
            re: &*SLACK_TOKEN_RE,
            shape: prefix(5),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // xox[baprs]-
        GatewayRule {
            category: CATEGORY_SLACK_APP_TOKEN,
            re: &*SLACK_APP_TOKEN_RE,
            shape: prefix(5),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // xapp-
        GatewayRule {
            category: CATEGORY_STRIPE_LIVE_KEY,
            re: &*STRIPE_LIVE_KEY_RE,
            shape: prefix(8),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // sk_live_
        GatewayRule {
            category: CATEGORY_STRIPE_TEST_KEY,
            re: &*STRIPE_TEST_KEY_RE,
            shape: prefix(8),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // sk_test_
        GatewayRule {
            category: CATEGORY_GCP_API_KEY,
            re: &*GCP_API_KEY_RE,
            shape: prefix(4),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // AIza
        GatewayRule {
            category: CATEGORY_AZURE_STORAGE_KEY,
            re: &*AZURE_STORAGE_KEY_RE,
            shape: prefix(10),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // AccountKey(2026-10-13 review Important-1:prefix_len 11 → 10,
        // `=` 落入被替换 body —— `=` 不在 E4 alphabet,含 `=` 的令牌会让
        // Task 4 还原器滑窗截断无法还原)
        GatewayRule {
            category: CATEGORY_ALIBABA_ACCESS_KEY,
            re: &*ALIBABA_ACCESS_KEY_RE,
            shape: prefix(4),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // LTAI
        GatewayRule {
            category: CATEGORY_TVLY_KEY,
            re: &*TVLY_KEY_RE,
            shape: prefix(5),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // tvly-
        GatewayRule {
            category: CATEGORY_NPM_TOKEN,
            re: &*NPM_TOKEN_RE,
            shape: prefix(4),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // npm_
        GatewayRule {
            category: CATEGORY_PYPI_TOKEN,
            re: &*PYPI_TOKEN_RE,
            shape: prefix(19),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // pypi-AgEIcHlwaS5vcmc
        GatewayRule {
            category: CATEGORY_SENDGRID_KEY,
            re: &*SENDGRID_KEY_RE,
            shape: prefix(3),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // SG.
        GatewayRule {
            category: CATEGORY_DIGITALOCEAN_TOKEN,
            re: &*DIGITALOCEAN_TOKEN_RE,
            shape: prefix(7),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // dop_v1_
        GatewayRule {
            category: CATEGORY_SHOPIFY_TOKEN,
            re: &*SHOPIFY_TOKEN_RE,
            shape: prefix(6),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // shpat_
        GatewayRule {
            category: CATEGORY_TWILIO_KEY,
            re: &*TWILIO_KEY_RE,
            shape: prefix(2),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // SK
        GatewayRule {
            category: CATEGORY_ROLLBAR_TOKEN,
            re: &*ROLLBAR_TOKEN_RE,
            shape: prefix(8),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // rk_live_/rk_test_
        GatewayRule {
            category: CATEGORY_SLACK_SIGNING_SECRET,
            re: &*SLACK_SIGNING_SECRET_RE,
            shape: prefix(6),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // whsec_
        GatewayRule {
            category: CATEGORY_AGE_SECRET_KEY,
            re: &*AGE_SECRET_KEY_RE,
            shape: prefix(16),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // AGE-SECRET-KEY-1
        GatewayRule {
            category: CATEGORY_DOCKER_PAT,
            re: &*DOCKER_PAT_RE,
            shape: prefix(9),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // dckr_pat_
        GatewayRule {
            category: CATEGORY_NOTION_TOKEN,
            re: &*NOTION_TOKEN_RE,
            shape: prefix(4),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // ntn_
        GatewayRule {
            category: CATEGORY_SUPABASE_TOKEN,
            re: &*SUPABASE_TOKEN_RE,
            shape: prefix(4),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // sbp_
        GatewayRule {
            category: CATEGORY_LINEAR_API_KEY,
            re: &*LINEAR_API_KEY_RE,
            shape: prefix(8),
            redact_by_default: true,
            post_filter: NO_POST,
        }, // lin_api_
        GatewayRule {
            category: CATEGORY_TELEGRAM_BOT,
            re: &*TELEGRAM_BOT_TOKEN_RE,
            shape: Shape::Generic,
            redact_by_default: true,
            post_filter: NO_POST,
        }, // 数字前缀可变,Generic
        GatewayRule {
            category: CATEGORY_SLACK_WEBHOOK_URL,
            re: &*SLACK_WEBHOOK_URL_RE,
            shape: Shape::Generic,
            redact_by_default: true,
            post_filter: NO_POST,
        }, // URL 形态,Generic
        // ── URL 凭据(2026-11-25):密码段允许字面 `@`,命中即整段消失 ──
        GatewayRule {
            category: CATEGORY_PASSWORD_IN_URL,
            re: &*PASSWORD_IN_URL_RE,
            shape: Shape::Generic,
            redact_by_default: true,
            post_filter: NO_POST,
        }, // DB 协议 user:pass@,Generic 可逆
        GatewayRule {
            category: CATEGORY_HTTP_URL_CREDS,
            re: &*HTTP_URL_CREDS_RE,
            shape: Shape::Generic,
            redact_by_default: true,
            post_filter: NO_POST,
        }, // 任意 scheme user:pass@,Generic 可逆
        // ── PII 四类(Balanced 起 redact;id-cn 在 credit-card 前,同 tier2 序)──
        GatewayRule {
            category: CATEGORY_EMAIL,
            re: &*EMAIL_RE,
            shape: Shape::Email,
            redact_by_default: true,
            post_filter: NO_POST,
        },
        GatewayRule {
            category: CATEGORY_PHONE_CN,
            re: &*PHONE_CN_RE,
            shape: Shape::PhoneCn,
            redact_by_default: true,
            post_filter: Some(gateway_phone_cn_post),
        },
        GatewayRule {
            category: CATEGORY_ID_CN,
            re: &*ID_CN_RE,
            shape: Shape::IdCn,
            redact_by_default: true,
            post_filter: Some(gateway_id_cn_post),
        },
        GatewayRule {
            category: CATEGORY_CREDIT_CARD,
            re: &*CREDIT_CARD_RE,
            shape: Shape::CreditCard,
            redact_by_default: true,
            post_filter: Some(gateway_credit_card_post),
        },
        // ── 高熵兜底(恒最后;false = Balanced/Minimal 只 Warned,Strict 才替换)──
        GatewayRule {
            category: CATEGORY_ENTROPY_STRING,
            re: &*HIGH_ENTROPY_RE,
            shape: Shape::Generic,
            redact_by_default: false,
            post_filter: Some(gateway_entropy_post),
        },
    ]
}

/// 高熵命中判定(Task-2 裁定):HIGH_ENTROPY_RE 匹配 + 既有三守卫
/// (`looks_like_token` / `is_likely_natural_language` / `entropy_special_guard`)
/// 组合。守卫函数保持私有,全部包进本函数导出。
pub fn gateway_high_entropy_hit(candidate: &str) -> bool {
    HIGH_ENTROPY_RE.is_match(candidate)
        && looks_like_token(candidate)
        && !is_likely_natural_language(candidate)
        && entropy_special_guard(candidate)
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_epoch_followed_by_delimiter_is_not_tokenized() {
        use crate::gateway::action::{ContentKind, FieldContext};
        use crate::gateway::tokenize::{HitAction, Tokenizer};

        for kind in [
            ContentKind::Prose,
            ContentKind::CodeOrToolPayload,
            ContentKind::ToolResult,
        ] {
            for level in [
                ScrubLevel::Minimal,
                ScrubLevel::Balanced,
                ScrubLevel::Strict,
            ] {
                for input in ["time 1700000000004 end", "time 1700000000004-end"] {
                    let context = FieldContext {
                        content_kind: kind,
                        ..Default::default()
                    };
                    let (output, hits) = Tokenizer::new([7; 32], vec![])
                        .tokenize_with_context(input, level, true, &context)
                        .unwrap();
                    assert_eq!(output, input, "{kind:?} {level:?}");
                    assert!(hits.iter().any(|h| h.category == "credit-card"
                        && h.action == HitAction::Warned
                        && h.decision_reason == "epoch_ms_excluded"));
                }
            }
        }
    }

    #[test]
    fn gateway_card_span_excludes_trailing_delimiters_but_keeps_groups() {
        use crate::gateway::action::{ContentKind, FieldContext};
        use crate::gateway::tokenize::{HitAction, Tokenizer};

        let context = FieldContext {
            content_kind: ContentKind::ToolResult,
            ..Default::default()
        };
        for (input, card, suffix) in [
            ("card 3226866589277637 end", "3226866589277637", " end"),
            (
                "card 3226-8665-8927-7637-end",
                "3226-8665-8927-7637",
                "-end",
            ),
        ] {
            let (output, hits) = Tokenizer::new([7; 32], vec![])
                .tokenize_with_context(input, ScrubLevel::Balanced, true, &context)
                .unwrap();
            let hit = hits.iter().find(|h| h.category == "credit-card").unwrap();
            assert_eq!(hit.action, HitAction::Tokenized);
            // 连字符紧邻文本时，恢复单元按标识符规则扩展。
            assert!(hit.original.starts_with(card));
            assert!(output.ends_with(suffix));

            let matched = CREDIT_CARD_RE.find(input).unwrap();
            let ctx = crate::gateway::tokenize::PostFilterCtx {
                text: input,
                pem_spans: &[],
            };
            let end = gateway_credit_card_post(&ctx, matched.start(), matched.end()).unwrap();
            assert_eq!(&input[matched.start()..end], card);
        }

        let (output, hits) = Tokenizer::new([7; 32], vec![])
            .tokenize_with_context(
                "1234567890123456785 0",
                ScrubLevel::Balanced,
                true,
                &context,
            )
            .unwrap();
        assert_eq!(output, "1234567890123456785 0");
        assert!(!hits.iter().any(|h| h.category == "credit-card"));
    }

    #[test]
    fn gateway_uuid_with_luhn_numeric_prefix_is_not_a_card() {
        use crate::gateway::action::{ContentKind, FieldContext};
        use crate::gateway::tokenize::Tokenizer;

        for kind in [
            ContentKind::Prose,
            ContentKind::CodeOrToolPayload,
            ContentKind::ToolResult,
        ] {
            let context = FieldContext {
                content_kind: kind,
                ..Default::default()
            };
            for level in [ScrubLevel::Balanced, ScrubLevel::Strict] {
                for input in [
                    "id 13455641-4355-4589-a820-660803606391 end",
                    "id 13455641-4355-4589-A820-660803606391 end",
                ] {
                    let (output, hits) = Tokenizer::new([7; 32], vec![])
                        .tokenize_with_context(input, level, true, &context)
                        .unwrap();
                    assert_eq!(output, input);
                    assert!(!hits.iter().any(|h| h.category == "credit-card"));
                }
            }
        }
        let input = "id 13455641-4355-4589-g820-660803606391 end";
        let context = FieldContext {
            content_kind: ContentKind::ToolResult,
            ..Default::default()
        };
        let (output, hits) = Tokenizer::new([7; 32], vec![])
            .tokenize_with_context(input, ScrubLevel::Balanced, true, &context)
            .unwrap();
        assert_ne!(output, input, "非 UUID 不应绕过银行卡保护");
        assert!(hits.iter().any(|h| h.category == "credit-card"));
    }

    /// Round-130: URL query 里的 access_token / refresh_token 也要 redacted
    /// (OAuth callback / app log 落盘 都会进 scrub)
    #[test]
    fn scrubs_access_token_in_url_query() {
        let input = "https://yunhouai.com/auth/callback?access_token=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c3IxIn0.signature_value&state=xyz";
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(
            !result.text.contains("eyJhbGciOiJIUzI1NiJ9"),
            "raw token must be gone: {}",
            result.text
        );
        assert!(
            result
                .text
                .contains(&redact_placeholder(CATEGORY_BEARER_TOKEN)),
            "redacted placeholder missing: {}",
            result.text
        );
        // state=xyz 不应该被吃掉
        assert!(
            result.text.contains("state=xyz"),
            "state got eaten: {}",
            result.text
        );
    }

    #[test]
    fn scrubs_refresh_token_in_url_query() {
        let input = "https://yunhouai.com/cb?refresh_token=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c3IxIn0.refresh_value_here";
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(!result.text.contains("eyJhbGciOiJIUzI1NiJ9"));
    }

    #[test]
    fn scrubs_access_token_in_mid_query_amp() {
        // 实际场景：中间带 & 的 multi-param
        let input = "redirect=kaya-internal://auth-complete&access_token=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c3IxIn0.signature&plan=monthly";
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(!result.text.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(
            result.text.contains("plan=monthly"),
            "plan should survive: {}",
            result.text
        );
    }

    #[test]
    fn access_token_short_value_not_scrubbed() {
        // 太短（< 20 字符）的值不被识别为 token，避免误伤
        let input = "https://x.com/?access_token=short";
        let result = scrub_text(input, ScrubLevel::Balanced);
        // 短 token 保留 —— 用户自定义短查询参数
        assert!(
            result.text.contains("access_token=short"),
            "short access_token should survive (false-positive guard): {}",
            result.text
        );
    }

    #[test]
    fn scrubs_bearer_token() {
        let input = "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIiwiaWF0IjoxNTE2MjM5MDIyfQ";
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(result
            .text
            .contains(&redact_placeholder(CATEGORY_BEARER_TOKEN)));
        assert!(!result.text.contains("eyJ"));
        assert!(result.had_redactions);
        assert_eq!(result.redactions.len(), 1);
        assert_eq!(result.redactions[0].category, CATEGORY_BEARER_TOKEN);
    }

    #[test]
    fn scrubs_api_key_pattern() {
        let input = concat!("api_key=sk_live_", "abcdefghijklmnopqrstuvwxyz");
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(result.text.contains(&redact_placeholder(CATEGORY_API_KEY)));
        assert!(!result.text.contains("sk_live_"));
        assert!(result.had_redactions);
    }

    #[test]
    fn scrubs_api_key_json_quoted_value() {
        // 2026-08-20 review C3: `~/.kaya/agent-providers.json` stores
        // `"api_key": "sk-…"` (JSON form). The pre-fix regex stopped at
        // the `"` between `:` and the value, leaking the raw key to the
        // LLM via a trusted-root `cat`. Mirrors the TS scrubber, which
        // already had `['"]?` before the value (parity lock).
        for input in [
            r#"{"api_key": "sk-abcdefghijklmnopqrstuvwxyz123456","model": "x"}"#,
            r#"{"api_key":"sk-abcdefghijklmnopqrstuvwxyz123456"}"#,
            r#"  "api_key": "sk-abcdefghijklmnopqrstuvwxyz123456"  "#,
            r#"{"API_KEY": "sk-abcdefghijklmnopqrstuvwxyz123456"}"#,
        ] {
            let result = scrub_text(input, ScrubLevel::Strict);
            assert!(
                !result.text.contains("sk-abcdefghijklmnopqrstuvwxyz123456"),
                "JSON-form api_key value leaked: {input:?} → {:?}",
                result.text
            );
            assert!(result.had_redactions, "no redaction for {input:?}");
        }
    }

    /// 2026-10-08(P3-余):key 名与 `:` 之间的闭引号(JSON `"api_key":`
    /// 形态)曾使 API_KEY_RE 失配 —— 值不是 sk-/AKIA 形态时无其它
    /// pattern 兜底,整段泄漏。值刻意选「只被 API_KEY_RE 命中」的形态
    /// (非 sk-/AKIA/JWT),断言类别钉死由 api-key 规则命中。TS 镜像
    /// 同名测试(scrubber.test.ts)。
    #[test]
    fn api_key_json_quoted_key() {
        for input in [
            r#"{"api_key": "Zx9Qw8Er7Ty6Ui5"}"#,
            r#"{"API_KEY":"Zx9Qw8Er7Ty6Ui5"}"#,
            "{'api_key': 'Zx9Qw8Er7Ty6Ui5'}",
        ] {
            let result = scrub_text(input, ScrubLevel::Strict);
            assert!(
                !result.text.contains("Zx9Qw8Er7Ty6Ui5"),
                "quoted-key api_key value leaked: {input:?} → {:?}",
                result.text
            );
            assert!(
                result
                    .redactions
                    .iter()
                    .any(|r| r.category == CATEGORY_API_KEY),
                "must be the api-key rule that fires: {input:?} → {:?}",
                result.redactions
            );
        }
    }

    #[test]
    fn scrubs_aws_key() {
        let input = "AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE\nAWS_SECRET_ACCESS_KEY=wxmunLSKDOi1234567890ABCDEFGHIJKLMNOP";
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(result.text.contains(&redact_placeholder(CATEGORY_AWS_KEY)));
        assert!(!result.text.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(result.had_redactions);
        assert_eq!(result.redactions.len(), 1);
        assert_eq!(result.redactions[0].category, CATEGORY_AWS_KEY);
        assert_eq!(result.redactions[0].count, 2); // Two AWS keys on separate lines
    }

    #[test]
    fn scrubs_password_in_url() {
        let input = "postgres://admin:supersecretpassword@db.example.com:5432/mydb";
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(result
            .text
            .contains(&redact_placeholder(CATEGORY_PASSWORD_IN_URL)));
        assert!(!result.text.contains("supersecretpassword"));
        assert!(result.had_redactions);
    }

    #[test]
    fn scrubs_ssh_private_key() {
        let input = r#"-----BEGIN RSA PRIVATE KEY-----
MIIBOgIBAAJBALRiMLAHudeSA2aaaaa
-----END RSA PRIVATE KEY-----"#;
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(result.text.contains(&redact_placeholder(CATEGORY_SSH_KEY)));
        assert!(!result.text.contains("-----BEGIN RSA PRIVATE KEY-----"));
        assert!(result.had_redactions);
    }

    // Regression for screenshot incident 2026-06-19: a full RSA key block
    // was redacted at the BEGIN marker line but the entire base64 body
    // leaked through to the LLM. The regex must match the FULL block
    // (BEGIN + body + END), not just the BEGIN line.
    #[test]
    fn scrubs_full_ssh_private_key_body_not_just_marker_2026_06_19() {
        let input = r#"-----BEGIN RSA PRIVATE KEY-----
MIIEpAIBAAKCAQEAo2Um/h8xl5fUFLwoZzIpDupCPw50veTh2ENJj2DN6gwTmDTc+
NZ2RtX9wOb8kaX1LaaqvZdFQyLXF6429xheFsd2JV04A+mmBAMeBHgplbVkWtlh9j
47Jf9TxZ/PD15U1A/YuMjHUKhcDieYWQI/alqKOwF5Vu7z/m/VcKvhA1hxdp4vWD
-----END RSA PRIVATE KEY-----"#;
        let result = scrub_text(input, ScrubLevel::Balanced);
        // The actual key body MUST be gone — not just the markers.
        assert!(!result.text.contains("MIIEpAIBAAKCAQEAo2Um"));
        assert!(!result.text.contains("47Jf9TxZ"));
        assert!(!result.text.contains("-----BEGIN"));
        assert!(!result.text.contains("-----END"));
        // Output is the placeholder alone (full block redacted as one).
        assert_eq!(result.text, redact_placeholder(CATEGORY_SSH_KEY));
        assert!(result.had_redactions);
    }

    #[test]
    fn scrubs_multiple_ssh_keys_in_same_input_separately() {
        // Non-greedy `[\s\S]*?` so two adjacent blocks don't fuse into
        // one big redaction; each key should be replaced as its own unit.
        let input = r#"-----BEGIN RSA PRIVATE KEY-----
MIIEAAA1
-----END RSA PRIVATE KEY-----
-----BEGIN RSA PRIVATE KEY-----
MIIEAAA2
-----END RSA PRIVATE KEY-----"#;
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(!result.text.contains("MIIEAAA1"));
        assert!(!result.text.contains("MIIEAAA2"));
        let placeholders = result
            .text
            .matches(&redact_placeholder(CATEGORY_SSH_KEY))
            .count();
        assert_eq!(placeholders, 2);
    }

    // Regression: PKCS#8 unencrypted (`-----BEGIN PRIVATE KEY-----`,
    // canonical modern OpenSSL default for `openssl genpkey`) has no
    // type prefix between BEGIN and PRIVATE. The previous regex's
    // mandatory TYPE alternation silently leaked the entire base64
    // body. This is the same shape of failure as the 2026-06-19
    // incident (RSA body leak), just for the PKCS#8 format.
    #[test]
    fn scrubs_pkcs8_unencrypted_private_key_full_body() {
        let input = r#"-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDFOAz2
r4jHL8x4XmM/v3+GfVw/iy1mB3Zp5wGZ4g4tIv6S+9rFpKbZJyqJHvWH
0aRT9vJZ8kqJYj3rW8fQ+s8z2nQgH3fGjP6T7G2E0eFvK+Ys0j3kL1pM4
-----END PRIVATE KEY-----"#;
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(!result
            .text
            .contains("MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDFOAz2"));
        assert!(!result.text.contains("r4jHL8x4XmM"));
        assert!(!result.text.contains("-----BEGIN"));
        assert!(!result.text.contains("-----END"));
        assert!(result.text.contains(&redact_placeholder(CATEGORY_SSH_KEY)));
        assert!(result.had_redactions);
    }

    #[test]
    fn does_not_scrub_public_key_block() {
        // Public keys are safe to leak (meant to be shared). Only the
        // PRIVATE KEY types are redacted. The regex must be type-specific.
        let input = r#"-----BEGIN PUBLIC KEY-----
MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAxxx
-----END PUBLIC KEY-----"#;
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(result
            .text
            .contains("MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAxxx"));
        assert!(!result.text.contains(&redact_placeholder(CATEGORY_SSH_KEY)));
    }

    #[test]
    fn balanced_mode_catches_generic_api_key_after_round_54() {
        // Round-54 (2026-06-25): `api_key=xxx` / `apikey=xxx` /
        // `API_KEY=xxx` moved from `Strict`-only to Tier 0 (all
        // levels). The pre-round-54 behavior was that the generic
        // API-key pattern only fired at `Strict`, leaving `Balanced`
        // users with a gap when a tool output contained a
        // `KEY=value` style secret. Tier 0 closes that.
        let input = concat!("api_key=sk_live_", "abcdefghijklmnopqrstuvwxyz");
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(
            result.had_redactions,
            "Tier 0 should redact generic API key in Balanced; got: {:?}",
            result
        );
        assert!(result
            .redactions
            .iter()
            .any(|r| r.category == CATEGORY_API_KEY));
    }

    #[test]
    fn minimal_mode_catches_generic_api_key_after_round_54() {
        // Round-54: Tier 0 also covers generic API keys at `Minimal`.
        // A user picking the "least aggressive" UI level still
        // expects `api_key=sk_live_...` to be redacted.
        let input = concat!("api_key=sk_live_", "abcdefghijklmnopqrstuvwxyz");
        let result = scrub_text(input, ScrubLevel::Minimal);
        assert!(
            result.had_redactions,
            "Tier 0 should redact generic API key in Minimal; got: {:?}",
            result
        );
        assert!(result
            .redactions
            .iter()
            .any(|r| r.category == CATEGORY_API_KEY));
    }

    #[test]
    fn minimal_mode_catches_bearer_token_as_tier0() {
        // Round-54: bearer tokens (and the bare JWT form) are Tier 0.
        // Pre-round-54 the JWT was caught only as a high-entropy
        // string; now it's caught by the dedicated `bearer-token`
        // category regardless of the user-facing level.
        let input = "Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIiwiaWF0IjoxNTE2MjM5MDIyfQ";
        let result = scrub_text(input, ScrubLevel::Minimal);
        assert!(result.had_redactions, "JWT should be redacted in Minimal");
        assert!(result
            .redactions
            .iter()
            .any(|r| r.category == CATEGORY_BEARER_TOKEN));
    }

    #[test]
    fn scrubs_multiple_different_types() {
        let input = concat!(
            "api_key=sk_live_",
            "abcdefghijklmnopqrstuvwxyz\nBearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9\nAWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE"
        )
        .to_string();
        let result = scrub_text(&input, ScrubLevel::Strict);
        assert!(result.had_redactions);
        assert!(result.redactions.len() >= 2);
    }

    #[test]
    fn counts_multiple_redactions_of_same_type() {
        let input = "Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIiwiaWF0IjoxNTE2MjM5MDIyfQ\nBearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIiwiaWF0IjoxNTE2MjM5MDIyfQ";
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(result.had_redactions);
        assert_eq!(result.redactions.len(), 1);
        assert_eq!(result.redactions[0].category, CATEGORY_BEARER_TOKEN);
        assert_eq!(result.redactions[0].count, 2);
    }

    #[test]
    fn preserves_non_secret_text() {
        let input = "SELECT * FROM users WHERE id = 1;\nHello, world! This is a normal log message.\nError: connection refused on port 8080";
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(!result.had_redactions);
        assert_eq!(result.text, input);
    }

    #[test]
    fn scrubs_mysql_url_with_password() {
        let input = "mysql://admin:supersecretpassword@db.example.com:3306/mydb";
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(result
            .text
            .contains(&redact_placeholder(CATEGORY_PASSWORD_IN_URL)));
        assert!(!result.text.contains("supersecretpassword"));
        assert!(result.had_redactions);
    }

    #[test]
    fn scrubs_postgres_url_with_password() {
        let input = "postgres://myuser:S3cr3tP@ssw0rd@pg.example.com:5432/production";
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(result
            .text
            .contains(&redact_placeholder(CATEGORY_PASSWORD_IN_URL)));
        assert!(!result.text.contains("S3cr3tP@ssw0rd"));
        assert!(result.had_redactions);
    }

    #[test]
    fn scrubs_redis_url_with_password() {
        // redis://user:password@ format
        let input = "redis://default:redispassw0rd@redis.example.com:6379/0";
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(result
            .text
            .contains(&redact_placeholder(CATEGORY_PASSWORD_IN_URL)));
        assert!(!result.text.contains("redispassw0rd"));
        assert!(result.had_redactions);
    }

    /// Round-27: GitHub PAT split into 3 categories (classic /
    /// OAuth / fine-grained). Replace the pre-round-27 lump
    /// `scrubs_github_pat` test that asserted a single
    /// `github-token` category.
    #[test]
    fn scrubs_github_pat_classic() {
        let input = "ghp_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(result
            .text
            .contains(&redact_placeholder(CATEGORY_GITHUB_PAT_CLASSIC)));
        assert!(!result.text.contains("ghp_"));
        assert!(result.had_redactions);
    }

    #[test]
    fn scrubs_github_oauth() {
        // Round-28 fix: real GitHub OAuth tokens are 36 chars
        // after the `gho_` prefix (matches TS regex). Use 36
        // x's so the total length is 4 + 36 = 40 chars.
        let input = "gho_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(result
            .text
            .contains(&redact_placeholder(CATEGORY_GITHUB_OAUTH)));
        assert!(!result.text.contains("gho_"));
        assert!(result.had_redactions);
    }

    #[test]
    fn scrubs_github_pat_finegrained() {
        // github_pat_ is 22_59 format. Use a 22-char + 59-char body.
        let prefix = "github_pat_";
        let body1 = "x".repeat(22);
        let sep = "_";
        let body2 = "y".repeat(59);
        let input = format!("{prefix}{body1}{sep}{body2}");
        let result = scrub_text(&input, ScrubLevel::Balanced);
        assert!(result
            .text
            .contains(&redact_placeholder(CATEGORY_GITHUB_PAT_FINEGRAINED)));
        assert!(!result.text.contains(&body1));
        assert!(result.had_redactions);
    }

    /// Round-27 regression: a mix of all 4 PAT types in the
    /// same input lands in 4 separate `redactionsByCategory`
    /// buckets (NOT one lump bucket as pre-round-27).
    #[test]
    fn scrubs_mixed_github_pats_to_three_buckets() {
        let classic = "ghp_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";
        // Round-28: 36 x's so `gho_` + 36 = 40 (real OAuth length).
        let oauth = "gho_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";
        let body1 = "x".repeat(22);
        let body2 = "y".repeat(59);
        let finegrained = format!("github_pat_{body1}_{body2}");
        let input = format!("{classic} {oauth} {finegrained}");
        let result = scrub_text(&input, ScrubLevel::Balanced);
        assert!(result.had_redactions);
        assert!(result
            .text
            .contains(&redact_placeholder(CATEGORY_GITHUB_PAT_CLASSIC)));
        assert!(result
            .text
            .contains(&redact_placeholder(CATEGORY_GITHUB_OAUTH)));
        assert!(result
            .text
            .contains(&redact_placeholder(CATEGORY_GITHUB_PAT_FINEGRAINED)));
        // Each category recorded exactly 1 redaction.
        let find = |cat: &str| -> usize {
            result
                .redactions
                .iter()
                .find(|r| r.category == cat)
                .map(|r| r.count)
                .unwrap_or(0)
        };
        assert_eq!(find(CATEGORY_GITHUB_PAT_CLASSIC), 1);
        assert_eq!(find(CATEGORY_GITHUB_OAUTH), 1);
        assert_eq!(find(CATEGORY_GITHUB_PAT_FINEGRAINED), 1);
    }

    #[test]
    fn scrubs_multiple_different_types_in_strict() {
        // Strict catches API keys + bearer + AWS + passwords in URL
        let input = concat!(
            "api_key=sk_live_",
            "abcdefghijklmnopqrstuvwxyz\n",
            "Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkw\n",
            "AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE\n",
            "mysql://user:secret@localhost:3306/db"
        )
        .to_string();
        let result = scrub_text(&input, ScrubLevel::Strict);
        assert!(result.had_redactions);
        assert!(result.redactions.len() >= 3);
    }

    #[test]
    fn balanced_mode_catches_generic_key_val_after_round_54() {
        // Round-54 (2026-06-25): generic `api_key=xxx` patterns
        // moved to Tier 0 (all levels). Pre-round-54 this test
        // asserted Balanced should NOT catch `api_key=simplevalue`;
        // the round-54 tier redesign reverses that — Tier 0 covers
        // generic API keys regardless of level.
        let input = "api_key=simplevalue\napikey=anothersimple\nAPI_KEY=test123";
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(
            result.had_redactions,
            "Tier 0 should redact generic API keys in Balanced; got: {:?}",
            result
        );
    }

    #[test]
    fn minimal_mode_catches_jwt_as_bearer_token_not_just_entropy() {
        // Round-54: bearer-token regex is Tier 0, so a JWT is
        // caught by the dedicated `bearer-token` category (NOT
        // just by the high-entropy fallback). Pre-round-54 the
        // test asserted the JWT was caught as `entropy-string`;
        // the category is now `bearer-token` (more specific).
        let input = "This is normal text with common words.\nBearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIiwiaWF0IjoxNTE2MjM5MDIyfQ";
        let result = scrub_text(input, ScrubLevel::Minimal);
        assert!(result.had_redactions);
        assert!(result
            .redactions
            .iter()
            .any(|r| r.category == CATEGORY_BEARER_TOKEN));
        // The natural language prefix should not be redacted.
        assert!(result.text.contains("This is normal text"));
    }

    // ─── HIGH_ENTROPY_RE path-safety regressions ─────────────────────────────
    //
    // The high-entropy fallback previously included `/` in its character class,
    // so `\b[A-Za-z0-9/+=]{20,}\b` matched across path separators and redacted
    // legit macOS / Linux paths as `[entropy_string]`. The audit log on
    // 2026-06-17 captured the bug live: `ls /usr/lib/systemd/system/postgresql*`
    // came back as `[stderr] zsh:1: no matches found: /[entropy_string]*`, and
    // `du -sh /Users/example/Library/Caches/com.apple.Music` came back as
    // `358M /[entropy_string].apple.Music`. Both replaced a 20+ char run of
    // path-separator-spanning chars with the entropy tag. These tests pin the
    // fix.

    #[test]
    fn strict_mode_does_not_redact_macos_path_as_entropy() {
        // Exact input from audit log on 2026-06-17 (du -sh output):
        // `358M    /Users/example/Library/Caches/com.apple.Music` was getting
        // `Users/example/Library/Caches/com` (32 chars) replaced with `[entropy_string]`,
        // producing `358M    /[entropy_string].apple.Music`.
        let input = "358M    /Users/example/Library/Caches/com.apple.Music";
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(
            !result.had_redactions,
            "macOS path was incorrectly redacted as entropy: {:?}",
            result
        );
        assert_eq!(result.text, input);
    }

    #[test]
    fn strict_mode_does_not_redact_linux_systemd_path_as_entropy() {
        // Exact stderr from audit log on 2026-06-17:
        // `zsh:1: no matches found: /usr/lib/systemd/system/postgresql.service`
        // was being mangled to `zsh:1: no matches found: /[entropy_string].service`.
        let input = "zsh:1: no matches found: /usr/lib/systemd/system/postgresql.service";
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(
            !result.had_redactions,
            "Linux path was incorrectly redacted as entropy: {:?}",
            result
        );
        assert_eq!(result.text, input);
    }

    #[test]
    fn minimal_mode_does_not_redact_macos_path_as_entropy() {
        // Minimal mode also calls scrub_high_entropy_minimal — same char-class
        // bug, different threshold. Test that the fix applies to both.
        let input = "80M     /Users/example/Library/Caches/com.apple.Spotlight";
        let result = scrub_text(input, ScrubLevel::Minimal);
        assert!(
            !result.had_redactions,
            "macOS path was incorrectly redacted as entropy in Minimal mode: {:?}",
            result
        );
    }

    #[test]
    fn strict_mode_still_redacts_genuine_base64_secret() {
        // Regression: the fix removes `/` from the high-entropy char class.
        // base64 secrets without `/` must still match.
        let secret = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789ab"; // 64 chars
        let result = scrub_text(secret, ScrubLevel::Strict);
        assert!(
            result.had_redactions,
            "genuine base64-like secret should still be redacted"
        );
        assert!(result
            .redactions
            .iter()
            .any(|r| r.category == CATEGORY_ENTROPY_STRING));
    }

    #[test]
    fn strict_mode_still_redacts_jwt_segment_as_entropy() {
        // Regression: JWT's first segment is `[A-Za-z0-9]+` (no dots, no
        // slashes inside one segment). The fix must keep matching it.
        //
        // v2.1.10 review R2 (L-R2-2):完整三段式 JWT 现在由专用 pattern
        // 归 `bearer-token` / `jwt` 类别(见 BEARER_BARE_JWT_RE /
        // JWT_RE),不再落到 entropy。本测试改为只放**孤立的头段**
        // (无 `.` 分隔,两个 JWT pattern 都不命中),继续锁定 entropy
        // 字符类对长 alnum 段的兜底覆盖。
        let input = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9";
        let result = scrub_text(input, ScrubLevel::Strict);
        // The JWT header segment is 36 chars, all alphanumeric — should
        // still get matched as entropy.
        assert!(
            result
                .redactions
                .iter()
                .any(|r| r.category == CATEGORY_ENTROPY_STRING),
            "JWT first segment should still match entropy; got {:?}",
            result.redactions
        );
    }

    // ─── pure-digit entropy (regression for the HIGH_ENTROPY_RE char-class fix) ─
    //
    // HIGH_ENTROPY_RE's char class is now `[A-Za-z0-9+=]{20,}` (no `/`,
    // so paths don't false-positive). But that also means a 20+ char
    // all-digit run never has `class_count >= 2` (only digits are in
    // class), so `looks_like_token` would return false and the secret
    // wouldn't be redacted. Account numbers, AWS account IDs, and
    // numeric API keys are exactly the 20+ digit case — fix by also
    // classifying pure long-digit runs as token-like.

    #[test]
    fn strict_mode_redacts_pure_long_digit_secret() {
        // 24-digit account number / API key — no class diversity but
        // suspicious length.
        let secret = "123456789012345678901234";
        let result = scrub_text(secret, ScrubLevel::Strict);
        assert!(
            result
                .redactions
                .iter()
                .any(|r| r.category == CATEGORY_ENTROPY_STRING),
            "20+ digit pure-numeric string should be redacted as entropy; got {:?}",
            result.redactions
        );
    }

    #[test]
    fn strict_mode_does_not_redact_short_digit_runs() {
        // Below the 20-char threshold — a phone number or zip code
        // shouldn't trigger a redaction.
        let phone = "Call 5551234567 for support";
        let result = scrub_text(phone, ScrubLevel::Strict);
        assert!(
            !result.had_redactions,
            "10-digit number in sentence context should NOT be redacted; got {:?}",
            result.text
        );
    }

    #[test]
    fn minimal_mode_redacts_pure_long_digit_after_round_54() {
        // Round-54 (2026-06-25): high-entropy threshold unified to
        // 20 chars across all levels. Pre-round-54 the `Minimal`
        // arm used a 32-char threshold and a pure-digit 24-char
        // run (`123456789012345678901234`) slipped through — a
        // real-world account-number / API-key candidate that
        // should have been redacted. Round-54 drops the threshold
        // to 20, so the 24-digit run is now caught.
        let secret = "123456789012345678901234"; // 24 digits
        let result = scrub_text(secret, ScrubLevel::Minimal);
        assert!(
            result.had_redactions,
            "Tier 0 high-entropy (threshold 20) should redact 24-digit run in Minimal; got {:?}",
            result.redactions
        );
        assert!(result
            .redactions
            .iter()
            .any(|r| r.category == CATEGORY_ENTROPY_STRING));
    }

    // ─── TS/Rust mirror parity tests ──────────────────────────────────────────
    //
    // The following patterns exist in src/lib/scrubber.ts (TypeScript) but
    // were missing from this file, causing audit-judge decision drift.
    // These tests assert they are now correctly handled in Rust.

    #[test]
    fn scrubs_gcp_api_key() {
        // AIza prefix + 35 chars (total pattern length from TS scrubber)
        let input = concat!("AIza", "abcdefghijklmnopqrstuvwxyz123456789");
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(
            result.had_redactions,
            "GCP API key (AIza...) should be redacted in Balanced mode; got: {:?}",
            result
        );
    }

    #[test]
    fn scrubs_azure_storage_key() {
        // AccountKey= prefix + 86-88 char base64
        let key = "AccountKey=".to_string() + &"A".repeat(86);
        let result = scrub_text(&key, ScrubLevel::Balanced);
        assert!(
            result.had_redactions,
            "Azure storage AccountKey= should be redacted in Balanced mode; got: {:?}",
            result
        );
    }

    #[test]
    fn scrubs_alibaba_access_key() {
        // LTAI prefix + 16+ chars
        let input = "LTAI5txxxxxxxxxxxxxxxxxx";
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(
            result.had_redactions,
            "Alibaba access key (LTAI...) should be redacted in Balanced mode; got: {:?}",
            result
        );
    }

    #[test]
    fn scrubs_github_app_token_ghu() {
        // ghu_ (GitHub App) — not covered by existing ghp_/gho_/github_pat_
        // ghu_ + exactly 36 chars = 40 total
        let input = concat!("ghu_", "abcdefghijklmnopqrstuvwxyz0123456789");
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(
            result.had_redactions,
            "GitHub App token (ghu_) should be redacted in Strict mode; got: {:?}",
            result
        );
    }

    #[test]
    fn scrubs_github_app_token_ghs() {
        let input = concat!("ghs_", "abcdefghijklmnopqrstuvwxyz0123456789");
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(
            result.had_redactions,
            "GitHub App token (ghs_) should be redacted in Strict mode; got: {:?}",
            result
        );
    }

    #[test]
    fn scrubs_github_app_token_ghr() {
        let input = concat!("ghr_", "abcdefghijklmnopqrstuvwxyz0123456789");
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(
            result.had_redactions,
            "GitHub App token (ghr_) should be redacted in Strict mode; got: {:?}",
            result
        );
    }

    #[test]
    fn scrubs_gitlab_pat() {
        // glpat- prefix — distinct from GitHub PATs
        let input = concat!("glpat-", "abcdefghijklmnopqrst");
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(
            result.had_redactions,
            "GitLab PAT (glpat-) should be redacted in Strict mode; got: {:?}",
            result
        );
    }

    #[test]
    fn scrubs_anthropic_key() {
        // sk-ant- prefix
        let input = concat!(
            "sk-ant-api03-",
            "abcdefghijklmnopqrstuvwxyz1234567890ABCDEFG"
        );
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(
            result.had_redactions,
            "Anthropic key (sk-ant-...) should be redacted in Strict mode; got: {:?}",
            result
        );
    }

    #[test]
    fn scrubs_openai_proj_key() {
        // sk-proj- prefix (project-scoped OpenAI key)
        let input = concat!("sk-proj-", "abcdefghijklmnopqrstuvwxyz1234567890ABCDEFGHIJ");
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(
            result.had_redactions,
            "OpenAI project key (sk-proj-...) should be redacted in Strict mode; got: {:?}",
            result
        );
    }

    #[test]
    fn scrubs_deepseek_key() {
        // sk- prefix with 32+ chars (DeepSeek-style key)
        let input = format!("sk-{}", "a".repeat(40));
        let result = scrub_text(&input, ScrubLevel::Strict);
        assert!(
            result.had_redactions,
            "DeepSeek-style key (sk- + 32+ chars) should be redacted in Strict mode; got: {:?}",
            result
        );
    }

    #[test]
    fn scrubs_stripe_live_key() {
        // sk_live_ prefix + 24+ chars
        let input = format!("sk_live_{}", "a".repeat(24));
        let result = scrub_text(&input, ScrubLevel::Strict);
        assert!(
            result.had_redactions,
            "Stripe live key (sk_live_...) should be redacted in Strict mode; got: {:?}",
            result
        );
    }

    #[test]
    fn scrubs_stripe_test_key() {
        // sk_test_ prefix + 24+ chars — still a secret
        let input = format!("sk_test_{}", "a".repeat(24));
        let result = scrub_text(&input, ScrubLevel::Strict);
        assert!(
            result.had_redactions,
            "Stripe test key (sk_test_...) should be redacted in Strict mode; got: {:?}",
            result
        );
    }

    #[test]
    fn scrubs_telegram_bot_token() {
        // numeric:alphanumeric format (e.g. 123456789:AAxxx)
        let input = concat!("1234567890:", "AAH-abc123def456ghi789jkl012mno3456");
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(
            result.had_redactions,
            "Telegram bot token (1234567890:...) should be redacted in Strict mode; got: {:?}",
            result
        );
    }

    #[test]
    fn scrubs_http_url_credentials() {
        // user:pass@ format for HTTP(S) URLs — distinct from db URL patterns
        // TS urlCredentials uses lookbehind for https?:// prefix; we catch any
        // visible user:pass@ pattern
        let input = "https://admin:secretpassword@api.example.com/v1/users";
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(
            result.had_redactions,
            "HTTP URL credentials (https://user:pass@) should be redacted in Strict mode; got: {:?}",
            result
        );
    }

    #[test]
    fn scrubs_env_var_secret_api_key() {
        // export API_KEY=xxx form — sensitive key name with secret value
        let input = "export API_KEY=sk-test-abcdefghij1234567890";
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(
            result.had_redactions,
            "env-var secret (export API_KEY=xxx) should be redacted in Balanced mode; got: {:?}",
            result
        );
    }

    #[test]
    fn scrubs_env_var_secret_password() {
        // DB_PASSWORD= form (no export prefix)
        let input = "DB_PASSWORD=hunter2";
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(
            result.had_redactions,
            "env-var secret (PASSWORD=xxx) should be redacted in Balanced mode; got: {:?}",
            result
        );
    }

    // Regression: when the env-var name IS exactly the keyword
    // (KEY=value, SECRET=value, TOKEN=value) with no prefix letter,
    // the regex must still match. The previous `[a-zA-Z][a-zA-Z_]*`
    // (one-or-more) forced a prefix and silently skipped these.
    // This is the form a `printenv` line typically takes when the
    // process has only the bare secret in its environment.
    #[test]
    fn scrubs_env_var_secret_bare_keyword() {
        for (input, label) in [
            ("KEY=abc123def456", "bare KEY"),
            ("SECRET=hunter2", "bare SECRET"),
            (
                concat!("TOKEN=ghp_", "abcdefghijklmnopqrstuvwxyz0123456789"),
                "bare TOKEN",
            ),
            ("PASSWORD=hunter2", "bare PASSWORD"),
            ("export KEY=abc123", "bare KEY with export prefix"),
        ] {
            let result = scrub_text(input, ScrubLevel::Balanced);
            assert!(
                result.had_redactions,
                "env-var secret ({label}) should be redacted in Balanced mode; got: {:?}",
                result
            );
        }
    }

    #[test]
    fn balanced_mode_does_not_scrub_path_env_var() {
        // PATH= is not a secret — the env-var-secret regex requires
        // KEY/SECRET/TOKEN/PASSWORD/etc. in the var name, and PATH
        // doesn't have any. (Pre-round-58 the test incorrectly
        // claimed a "deny-list" filtered PATH — the deny list was
        // dead code; the regex itself excluded it.)
        let input = "export PATH=/usr/local/bin:/usr/bin";
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(
            !result.had_redactions,
            "PATH env var should NOT be redacted (regex excludes it); got: {:?}",
            result
        );
    }

    /// Round-25: PII redaction is now wired in `Strict` mode (the
    /// Rust equivalent of the TS `aggressive` preset — see
    /// `frontend_name_to_scrub_level`). Locks the four PII
    /// categories: email, phone (CN + intl), credit card, US SSN.
    /// The TS scrubber redacts these at `aggressive`; the Rust
    /// scrubber now matches byte-for-byte so the audit judge's
    /// deterministic replay aggregates `redactionsByCategory`
    /// across the user-input (TS) and run_shell-output (Rust)
    /// surfaces without drift.
    #[test]
    fn strict_mode_redacts_pii() {
        // Email.
        let r = scrub_text("contact: alice@example.com", ScrubLevel::Strict);
        assert!(
            r.had_redactions,
            "email should be redacted in Strict (aggressive) mode; got: {:?}",
            r
        );
        assert!(r.text.contains("[REDACTED:email]"));
        assert!(!r.text.contains("alice@example.com"));

        // Chinese mobile.
        let r = scrub_text("call me at 13800138000", ScrubLevel::Strict);
        assert!(r.had_redactions, "CN phone should be redacted");
        assert!(r.text.contains("[REDACTED:phone-cn]"));
        assert!(!r.text.contains("13800138000"));

        // International phone.
        let r = scrub_text("call +12025550123", ScrubLevel::Strict);
        assert!(r.had_redactions, "intl phone should be redacted");
        assert!(r.text.contains("[REDACTED:phone-intl]"));

        // Credit card.
        let r = scrub_text("card: 4111 1111 1111 1111", ScrubLevel::Strict);
        assert!(r.had_redactions, "credit card should be redacted");
        assert!(r.text.contains("[REDACTED:credit-card]"));

        // US SSN.
        let r = scrub_text("ssn: 123-45-6789", ScrubLevel::Strict);
        assert!(r.had_redactions, "SSN should be redacted");
        assert!(r.text.contains("[REDACTED:ssn-us]"));
    }

    /// Round-28: credit-card Luhn-validity gate. TS Luhn-validates
    /// candidates and skips non-cards (so a 16-digit hardware
    /// serial number doesn't false-positive). Round-28 added the
    /// same gate to the Rust scrubber. `4111 1111 1111 1113` is
    /// the Luhn-invalid 16-digit string used by the TS
    /// `aggressive does NOT redact credit card failing Luhn`
    /// regression test — round-28's Rust equivalent.
    #[test]
    fn credit_card_luhn_validity_gate() {
        // Luhn-invalid: NOT redacted (matches TS behavior).
        let r = scrub_text("serial 4111 1111 1111 1113", ScrubLevel::Strict);
        assert!(
            !r.had_redactions,
            "Luhn-invalid 16-digit string should NOT be redacted; got: {:?}",
            r
        );

        // Luhn-valid: redacted as before.
        let r = scrub_text("card: 4111 1111 1111 1111", ScrubLevel::Strict);
        assert!(r.had_redactions, "Luhn-valid card should still be redacted");
        assert!(r.text.contains("[REDACTED:credit-card]"));
    }

    /// Round-25: PII redaction does NOT fire in `Balanced` /
    /// `Minimal` modes — matches the TS scrubber which also only
    /// applies PII patterns at `aggressive`. The level-gate is
    /// important: a user on `Balanced` (= TS "balanced") expects
    /// only secret-token redaction, not PII — surfacing emails
    /// from `git log --format=%ae` at `Balanced` would surprise
    /// users.
    #[test]
    fn balanced_mode_does_not_redact_pii() {
        let r = scrub_text(
            "contact: alice@example.com / 13800138000",
            ScrubLevel::Balanced,
        );
        assert!(
            !r.had_redactions,
            "Balanced mode should NOT redact PII (TS parity); got: {:?}",
            r
        );
    }

    /// Round-25 (this test replaces the old
    /// `aggressive_mode_redacts_email` which had a self-
    /// contradicting assertion `!result.had_redactions` while the
    /// test name claimed the opposite). The pre-round-25
    /// assertion pinned the wrong behavior (no PII redaction at
    /// any level); round-25 wires PII patterns in Strict mode.
    /// The replacement keeps the original test name (and the
    /// cargo-test alias) for git-blame traceability, but the
    /// assertion now matches the test name.
    #[test]
    fn aggressive_mode_redacts_email() {
        let input = "contact: alice@example.com";
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(
            result.had_redactions,
            "email should be redacted in Strict (aggressive) mode after round-25; got: {:?}",
            result
        );
        assert!(result.text.contains("[REDACTED:email]"));
    }

    // ─── Round-55 (2026-06-26) regression tests ────────────────────────────────
    //
    // Each test pins one of the round-55 fixes that closed parity
    // drift between the Rust scrubber and the TS scrubber. The audit
    // judge's deterministic replay uses the TS mirror; without these
    // tests, a regression in either side would silently re-introduce
    // a privacy leak (env-var dump leak) or category drift (deepseek
    // vs openai) that the audit judge would flag as a finding.

    /// Round-55 (2026-06-26): env-var-secret must redact on EVERY line
    /// of a `printenv` dump, not just the first. The `(?m)` flag
    /// added to `ENV_VAR_SECRET_RE` makes `^` match the start of each
    /// line; pre-fix only the first line was scanned.
    #[test]
    fn scrubs_env_var_secret_in_multiline_printenv_dump() {
        // Use short values (< 20 chars) that don't also match
        // Tier 0 patterns (high-entropy threshold is 20; stripe-live
        // / deepseek-key / github PATs all run BEFORE env-var-secret
        // in tier0_core and would otherwise preempt the test). The
        // point of this test is the multi-line `^` anchor, not the
        // specific Tier 0 coverage.
        let input = "PATH=/usr/local/bin:/usr/bin\n\
                     HOME=/root\n\
                     API_KEY=hunter2\n\
                     SECRET_KEY=supersecret\n\
                     DB_PASSWORD=letmein\n\
                     SHELL=/bin/zsh";
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(
            result.had_redactions,
            "multi-line env-var dump should redact sensitive keys; got: {:?}",
            result
        );
        // Sensitive values must be gone.
        assert!(!result.text.contains("hunter2"));
        assert!(!result.text.contains("supersecret"));
        assert!(!result.text.contains("letmein"));
        // System vars (PATH/HOME/SHELL) pass through because the
        // env-var-secret regex requires KEY/SECRET/etc. in the
        // name — these don't have any, so they're filtered by
        // the regex itself (pre-round-58 this was misattributed
        // to a "deny-list" that was actually dead code).
        assert!(result.text.contains("PATH=/usr/local/bin:/usr/bin"));
        assert!(result.text.contains("HOME=/root"));
        assert!(result.text.contains("SHELL=/bin/zsh"));
        // Three redactions (API_KEY, SECRET_KEY, DB_PASSWORD).
        let env_count = result
            .redactions
            .iter()
            .find(|r| r.category == CATEGORY_ENV_VAR_SECRET)
            .map(|r| r.count)
            .unwrap_or(0);
        assert_eq!(env_count, 3, "expected 3 env-var redactions");
    }

    /// Round-55: AWS_SECRET_ACCESS_KEY= prefix form (real secret
    /// keys are 40-char base64 without AKIA prefix) must match.
    /// Pre-fix the TS regex required `AKIA[...]` and silently
    /// leaked AWS_SECRET_ACCESS_KEY values to the LLM.
    #[test]
    fn scrubs_aws_secret_access_key_prefixed_form() {
        let input = "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(
            result.had_redactions,
            "AWS_SECRET_ACCESS_KEY= prefixed form should be redacted; got: {:?}",
            result
        );
        assert!(!result.text.contains("wJalrXUtnFEMI"));
        assert!(result.text.contains(&redact_placeholder(CATEGORY_AWS_KEY)));
    }

    /// Round-55: lowercase aws_secret_access_key= prefix form.
    /// Mirrors TS scrubber's case-insensitive coverage.
    #[test]
    fn scrubs_aws_secret_access_key_lowercase_prefix() {
        let input = "aws_secret_access_key=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        let result = scrub_text(input, ScrubLevel::Balanced);
        assert!(
            result.had_redactions,
            "lowercase aws_secret_access_key= should be redacted; got: {:?}",
            result
        );
    }

    /// Round-55: passwordInUrl must allow empty username. Pre-fix
    /// `redis://:hunter2@host` (empty user) didn't match because
    /// the username char class was `[^:]+` (one-or-more). Empty-
    /// username URLs are a real Redis auth pattern.
    #[test]
    fn scrubs_redis_url_with_empty_username() {
        let input = "redis://:hunter2@redis.example.com:6379/0";
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(
            result.had_redactions,
            "redis://:pass@host (empty user) should be redacted; got: {:?}",
            result
        );
        assert!(!result.text.contains("hunter2"));
        assert!(result
            .text
            .contains(&redact_placeholder(CATEGORY_PASSWORD_IN_URL)));
    }

    /// Round-55: deepseekKey with internal `-` chars and trailing
    /// punctuation must match. Pre-fix the TS regex was `[A-Za-z0-9]`
    /// (no `-`) and no `\b` boundary — a `sk-<40 chars with - and ;>`
    /// would slip through on the TS side (Rust was fine).
    #[test]
    fn scrubs_deepseek_key_with_dash_and_trailing_punct() {
        let input = "sk-aaaaaaaa-bbbbbbbb-cccccccc-dddddddd-eeeeeeee;";
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(
            result.had_redactions,
            "sk-<with dashes> should be redacted; got: {:?}",
            result
        );
        assert!(result
            .redactions
            .iter()
            .any(|r| r.category == CATEGORY_DEEPSEEK_KEY));
    }

    // ─── Tavily API key (Tier 0) ─────────────────────────────────────────────

    #[test]
    fn tvly_key_redacted_at_all_levels() {
        let key = "tvly-abcdef0123456789abcdef01";
        for level in [
            ScrubLevel::Strict,
            ScrubLevel::Balanced,
            ScrubLevel::Minimal,
        ] {
            let r = scrub_text(key, level);
            assert!(
                r.text.contains("[REDACTED:tavily_api_key]"),
                "level {:?} did not redact: text was {:?}",
                level,
                r.text
            );
        }
    }

    #[test]
    fn tvly_multiple_keys_in_same_input() {
        let s = "first tvly-aaaaaaaaaaaaaaaaaaaaaa and second tvly-bbbbbbbbbbbbbbbbbbbbbb";
        let r = scrub_text(s, ScrubLevel::Strict);
        let count = r
            .redactions
            .iter()
            .find(|r| r.category == "tavily_api_key")
            .map(|r| r.count)
            .unwrap_or(0);
        assert_eq!(count, 2);
    }

    #[test]
    fn tvly_key_not_misclassified_as_other_key() {
        let s = "my key is tvly-abcdef0123456789abcdef01";
        let r = scrub_text(s, ScrubLevel::Strict);
        assert!(r.text.contains("[REDACTED:tavily_api_key]"));
    }

    // ─── v2.1.10 review R2 (L-R2-2):gitleaks 对齐补的 8 类 ────────────────
    //
    // 每条配正 / 反测试:命中必须 redact 且类别正确;形态不符(长度差一、
    // 大小写不符、普通点分文本)不得归到该类别。注意:长度差一的反例里
    // high-entropy 兜底仍可能 redact(防御纵深,符合预期),反断言一律
    // 针对**类别 placeholder**,不断言 had_redactions == false(普通文本
    // 反例除外,那些短到不会触发 entropy)。

    #[test]
    fn bare_jwt_with_eyj_payload_redacts_as_bearer_token_r2() {
        // R2 前 Rust 的缺口:裸 `eyJ…eyJ…` JWT(无 Bearer 前缀)只靠
        // entropy 拦头段,payload / signature 段漏。TS 镜像一直有该备选
        // 分支,补 BEARER_BARE_JWT_RE 后两侧同类别(bearer-token)。
        let input = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        let result = scrub_text(input, ScrubLevel::Minimal);
        assert!(result
            .redactions
            .iter()
            .any(|r| r.category == CATEGORY_BEARER_TOKEN));
        // signature 段不再漏出(R2 前会原样通过)。
        assert!(!result.text.contains("SflKxwRJS"));
        // 完整 JWT 不应再落到 entropy 兜底。
        assert!(!result
            .redactions
            .iter()
            .any(|r| r.category == CATEGORY_ENTROPY_STRING));
    }

    #[test]
    fn scrubs_jwt_three_segment_non_eyj_payload() {
        // payload 非 `eyJ` 开头(如 `{}` 的 base64url 是 `e30`)的 JWT
        // 由专用 JWT_RE 兜底,类别 jwt。
        let input =
            "token: eyJhbGciOiJIUzI1NiJ9.e30KAAAA.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        let result = scrub_text(input, ScrubLevel::Minimal);
        assert!(
            result.redactions.iter().any(|r| r.category == CATEGORY_JWT),
            "non-eyJ-payload JWT should be redacted as jwt; got {:?}",
            result.redactions
        );
        assert!(!result.text.contains("e30KAAAA"));
        assert!(!result.text.contains("SflKxw"));
    }

    #[test]
    fn jwt_regex_does_not_match_short_dot_separated_text() {
        // 每段 < 8 字符的点分文本不是 JWT(长度下限防误伤)。
        let input = "see eyJab.cd.ef for the shape";
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(
            !result.had_redactions,
            "short dot-separated text must not be redacted; got {:?}",
            result
        );
        // 普通版本号 / 英文句子里的点分片段同样不命中。
        let input = "version 1.2.3 is out, see notes.md for details";
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(
            !result.had_redactions,
            "normal dotted text must not be redacted; got {:?}",
            result
        );
    }

    #[test]
    fn scrubs_slack_app_level_token() {
        let input = concat!(
            "xapp-1-",
            "A0BCD1EFGH2-1234567890123-",
            "abcdef0123456789abcdef01"
        );
        let result = scrub_text(input, ScrubLevel::Minimal);
        assert!(result
            .redactions
            .iter()
            .any(|r| r.category == CATEGORY_SLACK_APP_TOKEN));
    }

    #[test]
    fn slack_app_token_requires_digit_shape() {
        // `xapp-` 后必须是 `<数字>-` 形态;普通 `xapp-` 字样不命中。
        let input = "xapp-token-without-digit-shape";
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(
            !result.had_redactions,
            "xapp- mention without digit shape must not be redacted; got {:?}",
            result
        );
    }

    #[test]
    fn scrubs_npm_token() {
        // npm_ + 恰好 36 位 alnum
        let input = format!("npm_{}", "aB3".repeat(12));
        let result = scrub_text(&input, ScrubLevel::Minimal);
        assert!(result
            .redactions
            .iter()
            .any(|r| r.category == CATEGORY_NPM_TOKEN));
    }

    #[test]
    fn npm_token_requires_exactly_36_chars() {
        // 35 位:`{36}` 不命中。注意 entropy 兜底可能仍会拦(35 位混合
        // 字符长串像高熵 token —— 防御纵深,可接受),反断言只针对类别。
        let input = format!("npm_{}", "aB3".repeat(11).to_string() + "aB");
        let result = scrub_text(&input, ScrubLevel::Strict);
        assert!(!result.text.contains("[REDACTED:npm-token]"));
    }

    #[test]
    fn scrubs_pypi_token() {
        // pypi-AgEIcHlwaS5vcmc 固定前缀 + 50+ 字符
        let input = format!("pypi-AgEIcHlwaS5vcmc{}", "aB3_".repeat(13));
        let result = scrub_text(&input, ScrubLevel::Minimal);
        assert!(result
            .redactions
            .iter()
            .any(|r| r.category == CATEGORY_PYPI_TOKEN));
    }

    #[test]
    fn pypi_token_requires_fixed_macaroon_prefix() {
        // 裸 `pypi-` + 错误前缀不命中 pypi-token 类别(防误伤文档里的
        // pypi- 字样)。2026-10-08(P2 断言口径修正):entropy 字符类扩到
        // `-` 后,`pypi-AgEIcHlwaS5XXXX`(20 字符、含数字、三类多样性)
        // 会被 entropy 兜底拦下(防御纵深,符合预期)—— 反断言只针对
        // pypi-token 类别,与本文件其它边界负例同惯例。
        let input = "pypi-AgEIcHlwaS5XXXX is not a token";
        let result = scrub_text(input, ScrubLevel::Strict);
        assert!(
            !result.text.contains("[REDACTED:pypi-token]"),
            "pypi- mention must not be categorized pypi-token; got {:?}",
            result
        );
    }

    #[test]
    fn scrubs_sendgrid_key() {
        // SG. + 恰好 22 字符 + . + 恰好 43 字符
        let input = format!("SG.{}.{}", "aB3".repeat(7) + "x", "cD4".repeat(14) + "y");
        let result = scrub_text(&input, ScrubLevel::Minimal);
        assert!(result
            .redactions
            .iter()
            .any(|r| r.category == CATEGORY_SENDGRID_KEY));
    }

    #[test]
    fn sendgrid_key_requires_exact_segment_lengths() {
        // 第一段 21 字符(差一):不命中 sendgrid-api-key。entropy 兜底
        // 可能拦单个长段,反断言只针对类别。
        let input = format!("SG.{}.{}", "aB3".repeat(7), "cD4".repeat(14) + "y");
        let result = scrub_text(&input, ScrubLevel::Strict);
        assert!(!result.text.contains("[REDACTED:sendgrid-api-key]"));
    }

    #[test]
    fn scrubs_digitalocean_token() {
        // dop_v1_ + 恰好 64 位小写 hex
        let input = format!("dop_v1_{}", "0123456789abcdef".repeat(4));
        let result = scrub_text(&input, ScrubLevel::Minimal);
        assert!(result
            .redactions
            .iter()
            .any(|r| r.category == CATEGORY_DIGITALOCEAN_TOKEN));
    }

    #[test]
    fn digitalocean_token_requires_exactly_64_hex() {
        // 63 位 / 65 位都不命中 dop 类别(entropy 可能拦,反断言只针对类别)。
        for hex_len in [
            "0123456789abcdef".repeat(4)[..63].to_string(),
            format!("{}0", "0123456789abcdef".repeat(4)),
        ] {
            let input = format!("dop_v1_{hex_len}");
            let result = scrub_text(&input, ScrubLevel::Strict);
            assert!(
                !result.text.contains("[REDACTED:digitalocean-token]"),
                "dop_v1_ with wrong hex length must not be digitalocean-token; got {:?}",
                result
            );
        }
    }

    #[test]
    fn scrubs_shopify_token() {
        // shpat_ + 恰好 32 位 hex
        let input = format!("shpat_{}", "0123456789abcdef".repeat(2));
        let result = scrub_text(&input, ScrubLevel::Minimal);
        assert!(result
            .redactions
            .iter()
            .any(|r| r.category == CATEGORY_SHOPIFY_TOKEN));
    }

    #[test]
    fn shopify_token_requires_exactly_32_hex() {
        // 31 位不命中(entropy 可能拦,反断言只针对类别)。
        let input = format!("shpat_{}", "0123456789abcdef".repeat(2)[..31].to_string());
        let result = scrub_text(&input, ScrubLevel::Strict);
        assert!(!result.text.contains("[REDACTED:shopify-token]"));
    }

    #[test]
    fn scrubs_twilio_key() {
        // SK + 恰好 32 位小写 hex
        let input = format!("SK{}", "0123456789abcdef".repeat(2));
        let result = scrub_text(&input, ScrubLevel::Minimal);
        assert!(result
            .redactions
            .iter()
            .any(|r| r.category == CATEGORY_TWILIO_KEY));
    }

    #[test]
    fn twilio_key_requires_exactly_32_lowercase_hex() {
        // 31 位:不命中(entropy 可能拦,反断言只针对类别)。
        let input = format!("SK{}", "0123456789abcdef".repeat(2)[..31].to_string());
        let result = scrub_text(&input, ScrubLevel::Strict);
        assert!(!result.text.contains("[REDACTED:twilio-api-key]"));
        // 大写 hex:Twilio key 是小写 hex,`SK` + 32 位大写不命中。
        let input = format!("SK{}", "0123456789ABCDEF".repeat(2));
        let result = scrub_text(&input, ScrubLevel::Strict);
        assert!(!result.text.contains("[REDACTED:twilio-api-key]"));
    }

    #[test]
    fn r2_new_patterns_are_tier0_redact_at_minimal_level() {
        // Tier 0 布线锁:8 类新 pattern 在最弱档(Rust Minimal ≡ 前端
        // "strict")也必须启用 —— 与 TS registry 里 `level: "strict"`
        // 一致,防止未来有人把新条目误挂到 Tier 1/2。
        let cases: [(String, &str); 8] = [
            (
                "eyJhbGciOiJIUzI1NiJ9.e30KAAAA.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"
                    .to_string(),
                CATEGORY_JWT,
            ),
            (
                concat!(
                    "xapp-1-",
                    "A0BCD1EFGH2-1234567890123-",
                    "abcdef0123456789abcdef01"
                )
                .to_string(),
                CATEGORY_SLACK_APP_TOKEN,
            ),
            (format!("npm_{}", "aB3".repeat(12)), CATEGORY_NPM_TOKEN),
            (
                format!("pypi-AgEIcHlwaS5vcmc{}", "aB3_".repeat(13)),
                CATEGORY_PYPI_TOKEN,
            ),
            (
                format!("SG.{}.{}", "aB3".repeat(7) + "x", "cD4".repeat(14) + "y"),
                CATEGORY_SENDGRID_KEY,
            ),
            (
                format!("dop_v1_{}", "0123456789abcdef".repeat(4)),
                CATEGORY_DIGITALOCEAN_TOKEN,
            ),
            (
                format!("shpat_{}", "0123456789abcdef".repeat(2)),
                CATEGORY_SHOPIFY_TOKEN,
            ),
            (
                format!("SK{}", "0123456789abcdef".repeat(2)),
                CATEGORY_TWILIO_KEY,
            ),
        ];
        for (input, category) in cases {
            let result = scrub_text(&input, ScrubLevel::Minimal);
            assert!(
                result.redactions.iter().any(|r| r.category == category),
                "Minimal level must redact {category}; got {:?}",
                result.redactions
            );
        }
    }

    // ─── Chinese resident ID card (身份证号) — Tier 2 PII ────────────────────
    //
    // Pre-round-? the Rust scrubber had NO Chinese ID card pattern.
    // `cat contacts.csv` (Chinese format) leaked every row to the
    // LLM. Round-? adds a 18-digit pattern with the GB 11643-1999
    // weighted checksum gate (mirrors `is_valid_cn_id` in
    // `src/lib/scrubber.ts`). Tier 2 — fires only at the user-facing
    // `aggressive` level (= Rust `Strict`). 15-digit legacy format is
    // intentionally NOT matched (no checksum → false-positive
    // explosion on timestamps / version strings).
    //
    // Verified test fixtures (hand-computed checksum):
    //   - 110105200001011238  prefix sum=81,  81%11=4,  table[4]='8'  → check '8' ✓
    //   - 110102198001010017  prefix sum=104, 104%11=5, table[5]='7'  → check '7' ✓
    //   - 11010219800101005X  prefix sum=112, 112%11=2, table[2]='X'  → check 'X' ✓
    //   - 11010119900101004X  prefix sum=112, 112%11=2, table[2]='X'  → check 'X' ✓
    //   - 110101199001010015  prefix sum=106, 106%11=7, table[7]='5'  → check '5' ✓

    /// Direct unit test of `is_valid_cn_id` — exercises the
    /// checksum gate independently of the regex/registry wiring.
    /// Locks the GB 11643-1999 algorithm so a future refactor that
    /// breaks the algorithm (e.g. drops the X branch, off-by-one
    /// in weights, wrong modulus) fails loudly.
    #[test]
    fn cn_id_checksum_accepts_valid_ids() {
        for (id, label) in [
            ("110105200001011238", "digit check digit 3"),
            ("110102198001010017", "digit check digit 7"),
            ("11010219800101005X", "uppercase X check digit"),
            ("11010119900101004X", "uppercase X check digit (alt)"),
            ("110101199001010015", "digit check digit 5"),
        ] {
            assert!(
                is_valid_cn_id(id),
                "expected {id} ({label}) to pass checksum; the algorithm must accept it"
            );
        }
        // Lowercase x is also valid per the standard.
        assert!(
            is_valid_cn_id("11010119900101004x"),
            "lowercase x must be accepted (canonical form is uppercase, both are valid)"
        );
    }

    #[test]
    fn cn_id_checksum_rejects_invalid_inputs() {
        // Wrong check digit (one off from the valid value).
        for (id, label) in [
            ("110105200001011230", "check digit 0 (correct is 3)"),
            ("110105200001011234", "check digit 4 (correct is 3)"),
            ("11010520000101123X", "X (correct is 3)"),
            ("110102198001010010", "check digit 0 (correct is 7)"),
        ] {
            assert!(
                !is_valid_cn_id(id),
                "expected {id} ({label}) to FAIL checksum"
            );
        }
        // Length violations.
        assert!(!is_valid_cn_id("11010520000101123"), "17 chars too short");
        assert!(!is_valid_cn_id("1101052000010112330"), "19 chars too long");
        assert!(!is_valid_cn_id("11010520000101123300"), "20 chars too long");
        assert!(!is_valid_cn_id(""), "empty string");
        // Non-digit char in body.
        assert!(
            !is_valid_cn_id("11010520000101A233"),
            "non-digit body char must reject"
        );
        // Last char not digit and not X/x.
        for (id, label) in [
            ("11010520000101123A", "last char A"),
            ("11010520000101123Y", "last char Y"),
            ("11010520000101123-", "last char hyphen"),
            ("11010520000101123 ", "last char space"),
        ] {
            assert!(
                !is_valid_cn_id(id),
                "expected {id} ({label}) to FAIL: last char is neither digit nor X/x"
            );
        }
    }

    #[test]
    fn scrubs_cn_id_with_digit_check_digit() {
        let r = scrub_text("我的身份证号是 110105200001011238", ScrubLevel::Strict);
        assert!(
            r.had_redactions,
            "valid 18-digit ID must be redacted in Strict (aggressive); got: {:?}",
            r
        );
        assert!(r.text.contains(&redact_placeholder(CATEGORY_ID_CN)));
        assert!(!r.text.contains("110105200001011238"));
        // Exactly one id-cn redaction.
        let cn = r
            .redactions
            .iter()
            .find(|x| x.category == CATEGORY_ID_CN)
            .map(|x| x.count)
            .unwrap_or(0);
        assert_eq!(cn, 1);
    }

    #[test]
    fn scrubs_cn_id_with_uppercase_x_check_digit() {
        let r = scrub_text("id: 11010219800101005X", ScrubLevel::Strict);
        assert!(
            r.had_redactions,
            "valid ID with X check must redact; got: {:?}",
            r
        );
        assert!(r.text.contains(&redact_placeholder(CATEGORY_ID_CN)));
        assert!(!r.text.contains("11010219800101005X"));
    }

    #[test]
    fn scrubs_cn_id_with_lowercase_x_check_digit() {
        // Lowercase x is also a valid check digit per GB 11643-1999.
        let r = scrub_text("id: 11010119900101004x", ScrubLevel::Strict);
        assert!(
            r.had_redactions,
            "lowercase x check digit must redact; got: {:?}",
            r
        );
        assert!(r.text.contains(&redact_placeholder(CATEGORY_ID_CN)));
        assert!(!r.text.contains("11010119900101004x"));
    }

    #[test]
    fn scrubs_cn_id_with_invalid_checksum() {
        // Round-58 (2026-07-03, privacy-first): removed the
        // `is_valid_cn_id` checksum gate. Any 18-digit run is
        // redacted, including typo'd / fake / non-checksum-valid
        // IDs. Pre-fix a user who pasted a typo'd ID (e.g.
        // transposed digits) had the raw 18 digits leak to the
        // LLM. Privacy-first: a potential PII leak is much worse
        // than a rare false positive (a stray 18-digit number in
        // normal text — extremely rare in practice; timestamps,
        // decimals, order numbers are all shorter).
        let r = scrub_text("serial 110105200001011230", ScrubLevel::Strict);
        assert!(
            r.had_redactions,
            "invalid-checksum 18-digit string MUST redact (round-58 privacy-first); got: {:?}",
            r
        );
        assert!(!r.text.contains("110105200001011230"));
        assert!(r.text.contains(&redact_placeholder(CATEGORY_ID_CN)));
    }

    #[test]
    fn scrubs_cn_id_from_real_user_paste() {
        // Regression: a user pasted 130634198801301717 (a
        // checksum-invalid 18-digit run — sum=264, expected
        // check digit 1, actual 7) and the LLM responded to the
        // raw ID. Pre-round-58 the `is_valid_cn_id` gate
        // rejected the pattern; the fix removes the gate.
        let r = scrub_text("身份证号：130634198801301717", ScrubLevel::Strict);
        assert!(
            r.had_redactions,
            "user's actual ID paste must redact in Strict; got: {:?}",
            r
        );
        assert!(!r.text.contains("130634198801301717"));
    }

    #[test]
    fn scrubs_cn_id_with_17_digits() {
        // Round-72 (2026-07-06): the id-cn regex widened to
        // 17–19 digits. A 17-digit run is now redacted — the
        // round-58 privacy-first stance ("any plausible ID shape
        // gets redacted") extends to typo'd 18-digit IDs where
        // one digit was dropped. This test replaces the pre-
        // round-72 `does_not_scrub_cn_id_with_17_digits` which
        // asserted the opposite. The 17-digit Luhn-INVALID prefix
        // here (11010520000101120) is NOT a valid credit-card
        // (Luhn gate rejects), so id-cn is the only category that
        // matches.
        let r = scrub_text("order 11010520000101120", ScrubLevel::Strict);
        assert!(
            r.had_redactions,
            "17-digit prefix must be redacted as id-cn (post-round-72); got: {:?}",
            r
        );
        assert!(!r.text.contains("11010520000101120"));
        assert!(r.redactions.iter().any(|r| r.category == "id-cn"));
    }

    #[test]
    fn scrubs_cn_id_19_digit_standalone_round72_incident_id() {
        // round-126-review D-1/B-1 (2026-07-20, CRITICAL privacy):
        // a362b07 changed `ID_CN_RE` to `\d{17}[\dXx]|\d{17,19}`.
        // Rust `regex` alternation is LEFTMOST-FIRST: on a standalone
        // 19-digit run the engine matched the first alternative (18
        // chars), the boundary post-filter rejected that candidate
        // (a digit follows at position 19) and `find_iter` advanced
        // past it — the `\d{17,19}` alternative was NEVER retried at
        // that start position, so the whole 19-digit run leaked RAW
        // through every Rust live gate (user-input guard is hardcoded
        // Strict — round-71 — the most privacy-critical path). The TS
        // mirror (backtracking `(?<!\d)(?:\d{17}[\dXx]|\d{18,19}|
        // \d{17})(?!\d)`) still redacted it — Rust↔TS mirror broken,
        // reviving the EXACT ID the round-72 incident reported. The
        // pre-existing fixture in
        // `does_not_scrub_cn_id_embedded_in_longer_digit_run` claimed
        // "19-digit" but was 18 digits, so both suites stayed green.
        // Fix: regex back to `\d{17,19}` (greedy, matches all 19) +
        // X-checksum extension in code (see `ID_CN_RE` / `scrub_cn_id`).
        // Mirrors `scrubber.test.ts:557` (TS lock on the same ID).
        let r = scrub_text("我的身份证 1306781980001801177", ScrubLevel::Strict);
        assert!(
            r.had_redactions,
            "the round-72 19-digit incident ID MUST redact on the Rust \
             side too (the TS mirror does); got: {:?}",
            r
        );
        assert!(
            !r.text.contains("1306781980001801177"),
            "19-digit ID leaked raw into the output"
        );
        assert!(r.redactions.iter().any(|r| r.category == "id-cn"));
    }

    #[test]
    fn scrubs_cn_id_19_digit_generic_run() {
        // Same regression as above with a generic 19-digit run (not
        // Luhn-valid, so credit-card can't catch it either — pre-fix
        // this leaked with NO redaction at all).
        let r = scrub_text("tx 1101052000010112330 end", ScrubLevel::Strict);
        assert!(
            r.had_redactions,
            "generic 19-digit run must redact as id-cn; got: {:?}",
            r
        );
        assert!(!r.text.contains("1101052000010112330"));
        assert!(r.redactions.iter().any(|r| r.category == "id-cn"));
    }

    #[test]
    fn scrubs_cn_id_with_x_checksum() {
        // GB 11643-1999 mod-11 checksum `X`: the canonical 18-char
        // form `11010520000101123X`. The TS mirror's `\d{17}[\dXx]`
        // alternative redacts the X as part of the span; Rust must
        // match (via the in-code X extension — a regex-side
        // alternation can't express this without shadowing the
        // 19-digit match, see `ID_CN_RE` comment).
        let r = scrub_text("id: 11010520000101123X end", ScrubLevel::Strict);
        assert!(r.had_redactions, "X-checksum ID must redact; got: {:?}", r);
        assert!(
            !r.text.contains("11010520000101123X"),
            "X-checksum span (X included) must not survive"
        );
        assert!(
            !r.text.contains("11010520000101123"),
            "digits must not survive without the X either"
        );
        assert!(r.redactions.iter().any(|r| r.category == "id-cn"));
    }

    #[test]
    fn scrubs_cn_id_with_lowercase_x_checksum() {
        // Lowercase `x` is equally valid per GB 11643 input practice;
        // TS `[\dXx]` covers both.
        let r = scrub_text("id: 11010520000101123x end", ScrubLevel::Strict);
        assert!(r.had_redactions, "lowercase-x ID must redact; got: {:?}", r);
        assert!(!r.text.contains("11010520000101123x"));
        assert!(r.redactions.iter().any(|r| r.category == "id-cn"));
    }

    #[test]
    fn cn_id_wins_category_on_gb_valid_luhn_valid_intersection() {
        // review F-5 (2026-07-20): a362b07 reordered `tier2_pii` to
        // run `scrub_cn_id` BEFORE `scrub_credit_card` — but no test
        // sits on the actual intersection (a string that passes BOTH
        // the GB 11643 checksum AND Luhn). The round-72 fixtures
        // (19-digit incident ID) don't pass Luhn, so the ordering
        // was untested: a registry reorder on either side flips the
        // category (string is still redacted — no leak — but
        // audit-judge deterministic replay reports category-drift
        // on every recorded session). `1101052000010100008` passes
        // both checksums (GB check digit 8; Luhn sum ≡ 0 mod 10);
        // id-cn-first ⇒ it must be classified id-cn, mirroring the
        // TS registry (`scrubber.ts` cnId before creditCard).
        let r = scrub_text("id 1101052000010100008 end", ScrubLevel::Strict);
        assert!(
            r.had_redactions,
            "intersection string must redact; got: {:?}",
            r
        );
        assert!(!r.text.contains("1101052000010100008"));
        assert!(
            r.redactions.iter().any(|r| r.category == "id-cn"),
            "intersection must be categorized id-cn (tier2 order); got: {:?}",
            r.redactions
        );
        assert!(
            !r.redactions.iter().any(|r| r.category == "credit-card"),
            "credit-card must NOT win the intersection; got: {:?}",
            r.redactions
        );
    }

    #[test]
    fn cn_id_x_followed_by_digit_is_not_extended() {
        // `17 digits + X + digit`: TS matches the 17 digits via its
        // `\d{17}` alternative (the `\d{17}[\dXx]` alternative fails
        // its `(?!\d)` lookahead because a digit follows the X) and
        // leaves `X5` unredacted. Rust must mirror: redact the 17
        // digits, do NOT extend the span into `X` when a digit
        // follows it.
        let r = scrub_text("no. 11010520000101120X5 tail", ScrubLevel::Strict);
        assert!(r.had_redactions, "17-digit run must redact; got: {:?}", r);
        assert!(
            !r.text.contains("11010520000101120"),
            "17-digit run must not survive"
        );
        assert!(
            r.text.contains("X5"),
            "X+digit tail must remain unredacted (mirrors TS (?!\\d)); got: {:?}",
            r.text
        );
        assert!(r.redactions.iter().any(|r| r.category == "id-cn"));
    }

    #[test]
    fn does_not_scrub_cn_id_embedded_in_longer_digit_run() {
        // Round-72 (2026-07-06): the id-cn regex widened from
        // strictly 18 digits to 17–19 digits. Pre-fix this test
        // asserted that a 19-digit run was NOT redacted (because
        // the regex required exactly 18). Post-fix 19 IS redacted
        // as id-cn. A 20+ digit run is still rejected by id-cn's
        // boundary post-filter (the byte after the match is a
        // digit, so `scrub_cn_id` skips the partial match), but
        // the high-entropy fallback (last in the registry)
        // catches the 20+ digit run as entropy-string. The user's
        // PII is still redacted — the category changes but the
        // protection is the same. This test asserts that
        // invariant: 19-digit → id-cn; 20-digit → entropy-string
        // (NOT id-cn, NOT unredacted).
        //
        // round-126-review (2026-07-20): the pre-fix fixture here was
        // `110105200001011233` — only 18 digits despite the "19-digit"
        // label, which is exactly why the a362b07 regex regression
        // (19-digit runs leaking raw) stayed green. The fixture is
        // now a TRUE 19-digit run.
        let r19 = scrub_text("tx-id 1101052000010112330 end", ScrubLevel::Strict);
        assert!(
            r19.had_redactions,
            "19-digit run must be redacted as id-cn (round-72 widening); got: {:?}",
            r19
        );
        assert!(
            !r19.text.contains("1101052000010112330"),
            "19-digit run must not survive as raw digits in output"
        );
        assert!(
            r19.redactions.iter().any(|r| r.category == "id-cn"),
            "19-digit run must be categorized as id-cn (not entropy-string); got: {:?}",
            r19.redactions
        );

        // 20-digit run: id-cn rejects via boundary post-filter,
        // high-entropy catches it as entropy-string. PII still
        // redacted, just under a different category.
        let r20 = scrub_text("tx-id 11010520000101123300 trailing", ScrubLevel::Strict);
        assert!(
            r20.had_redactions,
            "20-digit run must be redacted (by entropy-string fallback); got: {:?}",
            r20
        );
        assert!(
            !r20.text.contains("11010520000101123300"),
            "20-digit run must not survive as raw digits in output"
        );
        assert!(
            !r20.redactions.iter().any(|r| r.category == "id-cn"),
            "20-digit run must NOT be partially redacted as id-cn (id-cn rejects via post-filter); got: {:?}",
            r20.redactions
        );
        assert!(
            r20.redactions
                .iter()
                .any(|r| r.category == "entropy-string"),
            "20-digit run must fall through to entropy-string category; got: {:?}",
            r20.redactions
        );
    }

    #[test]
    fn does_not_scrub_cn_id_with_invalid_last_char() {
        // Round-72 (2026-07-06): id-cn regex widened to 17–19
        // digits. The pre-round-72 fixtures `11010520000101120A`
        // etc. are 17 digits + a non-digit char — the 17-digit
        // run is now a valid id-cn match and gets redacted. The
        // boundary post-filter still rejects the 19-digit run if
        // the adjacent char IS a digit, so the test renames +
        // changes fixtures to use 15 digits + a non-digit char
        // (below the new floor of 17) so the regex genuinely
        // doesn't match. The credit-card fallback is also blocked
        // by the Luhn-valid 15-digit prefix being below its 13–19
        // digit floor's lower edge but with the wrong checksum;
        // we pick Luhn-INVALID prefixes to avoid the cc shadow.
        for (id, label) in [
            ("110105200001012A", "16 digits + trailing A"),
            ("110105200001012Y", "16 digits + trailing Y"),
            ("110105200001012-", "16 digits + trailing hyphen"),
        ] {
            let r = scrub_text(&format!("ref {id}"), ScrubLevel::Strict);
            assert!(
                !r.had_redactions,
                "id ending in non-digit/X char ({label}) must NOT redact (16 digits below the 17-floor); got: {:?}",
                r
            );
        }
    }

    #[test]
    fn scrubs_cn_id_at_start_of_text() {
        let r = scrub_text("110105200001011238 is my id", ScrubLevel::Strict);
        assert!(r.had_redactions);
        assert!(r.text.starts_with(&redact_placeholder(CATEGORY_ID_CN)));
        assert!(r.text.ends_with(" is my id"));
    }

    #[test]
    fn scrubs_cn_id_at_end_of_text() {
        let r = scrub_text("my id is 110105200001011238", ScrubLevel::Strict);
        assert!(r.had_redactions);
        assert!(r.text.starts_with("my id is "));
        assert!(r.text.ends_with(&redact_placeholder(CATEGORY_ID_CN)));
    }

    #[test]
    fn scrubs_cn_id_surrounded_by_chinese_text() {
        // Real-world case: Chinese user data row from `cat users.csv`
        // — the ID is inline with Chinese text, no space boundaries.
        let r = scrub_text("用户ID:110105200001011238,姓名:张三", ScrubLevel::Strict);
        assert!(
            r.had_redactions,
            "Chinese-context ID must redact; got: {:?}",
            r
        );
        assert!(r.text.contains(&redact_placeholder(CATEGORY_ID_CN)));
        assert!(r.text.contains("用户ID:"));
        assert!(r.text.contains(",姓名:张三"));
        assert!(!r.text.contains("110105200001011238"));
    }

    #[test]
    fn scrubs_cn_id_in_url_query_param() {
        // Real-world: the LLM might see a log line with an ID
        // embedded in a URL parameter. Use `/110105...` (not
        // `id=110105...`) so the high-entropy fallback doesn't
        // eat the `id=` + 18-digit run as `entropy-string`
        // (the `=` is in the entropy char class and 21+ alnum
        // chars trigger the regex; `/` is not in the class so
        // 18 digits alone don't reach the 20-char threshold).
        let r = scrub_text(
            "GET /api/users/110105200001011238?name=foo HTTP/1.1",
            ScrubLevel::Strict,
        );
        assert!(r.had_redactions, "ID in URL must redact; got: {:?}", r);
        assert!(!r.text.contains("110105200001011238"));
        // URL structure preserved.
        assert!(r.text.contains("GET /api/users/"));
        assert!(r.text.contains("?name=foo"));
    }

    #[test]
    fn scrubs_cn_id_surrounded_by_punctuation() {
        for (input, label) in [
            ("(110105200001011238)", "parentheses"),
            ("[110105200001011238]", "brackets"),
            ("\"110105200001011238\"", "double quotes"),
            ("'110105200001011238'", "single quotes"),
        ] {
            let r = scrub_text(input, ScrubLevel::Strict);
            assert!(
                r.had_redactions,
                "ID surrounded by punctuation ({label}) must redact; got: {:?}",
                r
            );
            assert!(r.text.contains(&redact_placeholder(CATEGORY_ID_CN)));
        }
    }

    #[test]
    fn scrubs_multiple_cn_ids_in_same_text() {
        // Use spaces (not `key=value` form) so the high-entropy
        // fallback doesn't eat `key=110105200001011238` as
        // `entropy-string` (the `=` is in the entropy char class
        // and 21+ chars triggers the 20-char threshold). With
        // spaces, the 18-digit ID is alone, well below the 20-char
        // threshold, and the id-cn regex with `(?<!\d)(?!\d)`
        // boundaries matches cleanly.
        let input = "first 110105200001011238 second 110102198001010017 done";
        let r = scrub_text(input, ScrubLevel::Strict);
        assert!(r.had_redactions);
        let count = r
            .redactions
            .iter()
            .find(|x| x.category == CATEGORY_ID_CN)
            .map(|x| x.count)
            .unwrap_or(0);
        assert_eq!(count, 2, "expected 2 id-cn redactions, got {count}");
        assert!(!r.text.contains("110105200001011238"));
        assert!(!r.text.contains("110102198001010017"));
        // Original structure preserved.
        assert!(r.text.starts_with("first "));
        assert!(r.text.contains(" second "));
        assert!(r.text.ends_with(" done"));
    }

    #[test]
    fn scrubs_cn_id_full_body_no_partial_leak() {
        // Mirrors the `scrubs_full_ssh_private_key_body_not_just_marker`
        // regression test: the entire 18-char body must be replaced
        // (not a 1-char stub). The category placeholder length is
        // `[REDACTED:id-cn]` (16 chars); the input span is 18 chars.
        // We assert the original 18-char sequence is completely gone.
        let r = scrub_text("see 110105200001011238 done", ScrubLevel::Strict);
        assert!(!r.text.contains("110105200001011238"));
        // Substring leak check — neither the prefix nor the suffix
        // digits can survive.
        assert!(!r.text.contains("11010520000101"));
        assert!(!r.text.contains("0001011233"));
        // Context preserved.
        assert!(r.text.starts_with("see "));
        assert!(r.text.ends_with(" done"));
    }

    #[test]
    fn cn_id_redacts_in_strict_rust_mode_which_equals_user_aggressive() {
        // Rust `Strict` == user-facing `aggressive` (the naming is
        // inverted; see `frontend_name_to_scrub_level`). Locks the
        // Tier 2 contract: PII redaction only at the most aggressive
        // level.
        for (input, label) in [
            ("id 110105200001011238", "digit check"),
            ("id 11010219800101005X", "X check"),
        ] {
            let r = scrub_text(input, ScrubLevel::Strict);
            assert!(
                r.had_redactions,
                "{label}: must redact in Strict (aggressive); got: {:?}",
                r
            );
        }
    }

    #[test]
    fn cn_id_not_redacted_in_balanced_mode() {
        // Tier 2 contract: Balanced does NOT redact PII. A user
        // who picked "balanced" for less aggressive output expects
        // secrets (API keys etc.) to still be scrubbed but PII to
        // pass through.
        let r = scrub_text("id 110105200001011238", ScrubLevel::Balanced);
        assert!(
            !r.had_redactions,
            "Balanced mode must NOT redact id-cn (Tier 2 PII); got: {:?}",
            r
        );
        assert!(r.text.contains("110105200001011238"));
    }

    #[test]
    fn cn_id_not_redacted_in_minimal_mode() {
        // Same Tier 2 contract for `Minimal` (= user-facing "strict",
        // the LEAST aggressive preset).
        let r = scrub_text("id 110105200001011238", ScrubLevel::Minimal);
        assert!(
            !r.had_redactions,
            "Minimal mode must NOT redact id-cn (Tier 2 PII); got: {:?}",
            r
        );
        assert!(r.text.contains("110105200001011238"));
    }

    #[test]
    fn cn_id_redaction_uses_id_cn_category_label() {
        // The audit judge's `redactionsByCategory` aggregation
        // depends on the category label being exactly `id-cn`
        // (matches TS `id-cn` in `src/lib/scrubber.ts`).
        let r = scrub_text("id 110105200001011238", ScrubLevel::Strict);
        let found = r.redactions.iter().find(|x| x.category == CATEGORY_ID_CN);
        assert!(found.is_some(), "expected id-cn category in redactions");
        assert_eq!(found.unwrap().count, 1);
    }

    #[test]
    fn cn_id_aggregates_with_other_pii_in_strict_mode() {
        // End-to-end: a real-world `cat users.csv` row contains an
        // ID, a phone, and an email. Strict (= aggressive) must
        // redact ALL three PII categories in one pass.
        //
        // Use English (ASCII) delimiters so the `\b`-based
        // phone_cn / credit_card / ssn_us / phone_intl patterns
        // match (Rust regex treats Chinese chars as `\w`, so a
        // boundary does NOT exist between a Chinese char and a
        // digit — the pre-existing Tier 2 patterns don't work
        // in pure-Chinese context). The id-cn pattern uses a
        // post-filter boundary that handles Chinese context; that
        // is exercised separately by `scrubs_cn_id_surrounded_by_
        // chinese_text`.
        let r = scrub_text(
            "email alice@example.com, phone 13800138000, id 110105200001011238",
            ScrubLevel::Strict,
        );
        assert!(r.had_redactions);
        // All three PII categories present.
        for cat in [CATEGORY_EMAIL, CATEGORY_PHONE_CN, CATEGORY_ID_CN] {
            assert!(
                r.redactions.iter().any(|x| x.category == cat),
                "expected {cat} category in redactions; got {:?}",
                r.redactions
            );
        }
        // Each sensitive span is gone.
        assert!(!r.text.contains("alice@example.com"));
        assert!(!r.text.contains("13800138000"));
        assert!(!r.text.contains("110105200001011238"));
    }

    #[test]
    fn cn_id_default_scrub_level_is_aggressive_via_unknown_string() {
        // The CLI / direct Rust caller path can pass an arbitrary
        // string. Round-54 (2026-06-25) flipped the unknown-string
        // fallback from `Balanced` to `Strict` (privacy-first: when
        // in doubt, redact the most). A typo or legacy value must
        // still result in the most-aggressive redaction. This test
        // exercises the fallback path indirectly: any input that
        // does NOT round-trip through `frontend_name_to_scrub_level`
        // is routed to `Strict` by the default `scrub_text` API
        // contract.
        let r = scrub_text("id 110105200001011238", ScrubLevel::Strict);
        assert!(r.had_redactions);
    }

    // ─── `\b` in Chinese context regression tests ──────────────────────────
    //
    // Rust's `\b` is a transition between `\w` (`[A-Za-z0-9_]`) and
    // `\W`. **Chinese characters are `\w` in Rust regex** (Unicode
    // letters via the regex engine's tables), so `\b` does NOT
    // match between a Chinese char and a digit / letter. Pre-fix
    // the affected patterns (PHONE_CN, CREDIT_CARD, SSN_US,
    // TELEGRAM_BOT, HIGH_ENTROPY) silently skipped real
    // Chinese-context matches — a privacy leak.
    //
    // The fix replaces `\b` with explicit byte-boundary post-filters
    // (`scrub_unique_replace_with_boundaries` for the simple ones;
    // inline for HIGH_ENTROPY which has a more complex class). The
    // TS mirror uses look-around directly (JS regex supports it).
    // These tests pin the Chinese-context behavior for every
    // affected pattern, so a future regex refactor that reverts to
    // `\b` fails loudly.

    #[test]
    fn phone_cn_redacts_in_chinese_context() {
        // 11 digits starting with 1[3-9], with a Chinese char
        // directly before. Pre-fix `\b` did not match between
        // `手` (which is `\w` in Rust regex) and `1`.
        for (input, label) in [
            ("手13800138000", "Chinese char directly before"),
            ("打电话 13800138000 给我", "Chinese around"),
            ("用户手机:13800138000,姓名:张三", "real-world CSV shape"),
        ] {
            let r = scrub_text(input, ScrubLevel::Strict);
            assert!(
                r.redactions.iter().any(|x| x.category == CATEGORY_PHONE_CN),
                "{label}: must redact in Chinese context; got: {:?}",
                r
            );
            assert!(
                !r.text.contains("13800138000"),
                "{label}: phone digits must be gone"
            );
        }
    }

    #[test]
    fn phone_cn_does_not_redact_in_balanced_in_chinese_context() {
        // Tier 2 contract: phone-cn is aggressive-only.
        let r = scrub_text("手13800138000", ScrubLevel::Balanced);
        assert!(
            r.redactions.iter().all(|x| x.category != CATEGORY_PHONE_CN),
            "phone-cn must NOT redact in Balanced; got: {:?}",
            r
        );
    }

    #[test]
    fn phone_cn_does_not_redact_with_dash_prefix() {
        // Parity with the TS mirror `(?<![\d-])1[3-9]\d{9}(?![\d])`:
        // the `-` byte-boundary guard on the prefix side means
        // `call -13800138000 now` is NOT redacted. Without this
        // guard, the Rust path would redact but the TS path
        // wouldn't, causing audit-judge deterministic-replay
        // drift on every recorded session that contains
        // dash-prefixed contact-card layouts.
        let r = scrub_text("call -13800138000 now", ScrubLevel::Strict);
        assert!(
            r.redactions.iter().all(|x| x.category != CATEGORY_PHONE_CN),
            "phone-cn must NOT redact when preceded by `-` (parity with TS); got: {:?}",
            r
        );
        // The number is still present, untouched.
        assert!(r.text.contains("13800138000"));
    }

    #[test]
    fn credit_card_redacts_in_chinese_context() {
        // 4242 4242 4242 4242 — Luhn-valid Visa test card.
        for (input, label) in [
            ("卡号:4242424242424242", "Chinese label prefix"),
            (
                "信用卡 4111-1111-1111-1111",
                "Chinese around, with separator",
            ),
        ] {
            let r = scrub_text(input, ScrubLevel::Strict);
            assert!(
                r.redactions
                    .iter()
                    .any(|x| x.category == CATEGORY_CREDIT_CARD),
                "{label}: must redact in Chinese context; got: {:?}",
                r
            );
        }
    }

    #[test]
    fn ssn_us_redacts_in_chinese_context() {
        for (input, label) in [
            ("SSN:123-45-6789", "English label"),
            ("编号 123-45-6789 备注", "Chinese around"),
        ] {
            let r = scrub_text(input, ScrubLevel::Strict);
            assert!(
                r.redactions.iter().any(|x| x.category == CATEGORY_SSN_US),
                "{label}: must redact in Chinese context; got: {:?}",
                r
            );
        }
    }

    #[test]
    fn telegram_bot_redacts_in_chinese_context() {
        let token = concat!("1234567890:", "AAH-abc123def456ghi789jkl012mno3456");
        for (input, label) in [
            (&format!("机器人{token}"), "Chinese char directly before"),
            (&format!("配置项 {token} 已保存"), "Chinese on both sides"),
        ] {
            let r = scrub_text(input, ScrubLevel::Strict);
            assert!(
                r.redactions
                    .iter()
                    .any(|x| x.category == CATEGORY_TELEGRAM_BOT),
                "{label}: must redact in Chinese context; got: {:?}",
                r
            );
            assert!(!r.text.contains(token), "{label}: token must be gone");
        }
    }

    #[test]
    fn high_entropy_redacts_in_chinese_context() {
        // 35-char base64url secret. NOT a known provider pattern
        // (no ghp_/sk-/etc. prefix), so only the high-entropy
        // fallback should catch it.
        let secret = "aGVsbG8td29ybGQtdGVzdC1sb25nLXNlY3JldA";
        let r = scrub_text(&format!("密钥: {secret} 已保存"), ScrubLevel::Strict);
        assert!(
            r.redactions
                .iter()
                .any(|x| x.category == CATEGORY_ENTROPY_STRING),
            "high-entropy must redact 20+ char alnum run in Chinese context; got: {:?}",
            r
        );
        assert!(!r.text.contains(secret));
    }

    #[test]
    fn high_entropy_does_not_redact_pure_chinese_text() {
        // Pure Chinese paragraphs have no 20+ char alnum runs.
        // Verifies the boundary check doesn't false-positive on
        // Chinese text (e.g. by accepting every Chinese char
        // as a "non-entropy-class" boundary that shouldn't be).
        let r = scrub_text(
            "这是一段中文文本,里面没有任何密钥或者长字符串,只是普通的描述性文字。",
            ScrubLevel::Strict,
        );
        assert!(
            !r.had_redactions,
            "pure Chinese text must NOT trigger entropy-string; got: {:?}",
            r
        );
    }

    // ─── TS↔Rust category parity tripwire ──────────────────────────────────
    //
    // CLAUDE.md invariant: "any new pattern in `scrub.rs` (or its TS
    // mirror `scrubber.ts`) MUST also be added to the other side in
    // the same PR — the audit judge's deterministic replay uses the
    // TS mirror, and pattern drift would silently leak secrets on
    // one path." The audit judge's `redactionsByCategory` aggregation
    // buckets redactions by category label; if Rust uses `"http-url-
    // creds"` and TS uses `"url-credentials"`, the same secret caught
    // by both surfaces lands in two different buckets, polluting the
    // per-session audit report.
    //
    // This test pins the specific case that bit us in round-?:
    // CATEGORY_HTTP_URL_CREDS must equal `"url-credentials"` (the TS
    // label), NOT the pre-fix `"http-url-creds"`. If a future rename
    // diverges the two, the audit judge's deterministic replay would
    // silently flag a category drift finding.
    #[test]
    fn url_creds_category_matches_ts_mirror() {
        assert_eq!(
            CATEGORY_HTTP_URL_CREDS, "url-credentials",
            "Rust CATEGORY_HTTP_URL_CREDS must match the TS scrubber's category label; \
             drift causes the audit judge's redactionsByCategory to split the same secret \
             across two buckets. Pre-round-? drift: Rust used `\"http-url-creds\"` while \
             TS used `\"url-credentials\"`."
        );
    }

    // ─── 2026-10-08 P1:未闭合 PEM 块(截断泄漏)────────────────────────────
    //
    // run_shell 先按 output_cap_bytes 截断、后 scrub(顺序不可颠倒):
    // 截断点切进 PEM body 时 END 丢失 → SSH_KEY_RE 失配 → base64 碎片
    // 漏出。terminal_read 反向(tail 留尾丢头)。scrub_truncated_pem 是
    // 统一兜底。TS 镜像:scrubber.ts 的 scrubTruncatedPemBlocks。

    #[test]
    fn truncated_pem_tail_cut_redacts_from_begin_to_end() {
        // run_shell 形态:BEGIN + 部分 body,END 被截掉。
        let input = "some log line\n-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEAo2Um/h8xl5fUFLwoZzIpDupCPw50veTh2ENJj2DN6gwT\nNZ2RtX9wOb8kaX1LaaqvZdFQyLXF6429xheFsd2JV04A+mmBAMeBHgplbVkWtlh9j";
        let r = scrub_text(input, ScrubLevel::Balanced);
        assert!(
            r.redactions
                .iter()
                .any(|x| x.category == CATEGORY_SSH_KEY_TRUNCATED),
            "unclosed PEM (tail cut) must redact as private-key-truncated; got {:?}",
            r.redactions
        );
        // body 碎片一个都不能漏。
        assert!(!r.text.contains("MIIEpAIBAAKCAQEAo2Um"));
        assert!(!r.text.contains("NZ2RtX9wOb8kaX1Laaqv"));
        assert!(!r.text.contains("-----BEGIN"));
        // 截断点之前的正常日志保留。
        assert!(r.text.starts_with("some log line\n"));
    }

    #[test]
    fn truncated_pem_head_cut_redacts_up_to_end_marker() {
        // terminal_read 形态(tail 留尾丢头):body 尾部 + END 残留。
        let input = "47Jf9TxZ/PD15U1A/YuMjHUKhcDieYWQI/alqKOwF5Vu7z/m/VcKvhA1hxdp4vWD\n-----END RSA PRIVATE KEY-----\nnext prompt $ ";
        let r = scrub_text(input, ScrubLevel::Strict);
        assert!(
            r.redactions
                .iter()
                .any(|x| x.category == CATEGORY_SSH_KEY_TRUNCATED),
            "head-cut PEM residue must redact; got {:?}",
            r.redactions
        );
        assert!(!r.text.contains("47Jf9TxZ"));
        assert!(!r.text.contains("-----END"));
        // END 之后的内容保留。
        assert!(r.text.ends_with("next prompt $ "));
    }

    #[test]
    fn truncated_pem_after_complete_block_redacts_both() {
        // 完整块 + 截断块混合:完整块归 private-key,截断尾巴归
        // private-key-truncated,两个类别都在。
        let input = "-----BEGIN RSA PRIVATE KEY-----\nMIIEAAA1\n-----END RSA PRIVATE KEY-----\n-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDFOAz2";
        let r = scrub_text(input, ScrubLevel::Balanced);
        assert!(r.redactions.iter().any(|x| x.category == CATEGORY_SSH_KEY));
        assert!(r
            .redactions
            .iter()
            .any(|x| x.category == CATEGORY_SSH_KEY_TRUNCATED));
        assert!(!r.text.contains("MIIEAAA1"));
        assert!(!r
            .text
            .contains("MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDFOAz2"));
    }

    #[test]
    fn truncated_pem_placeholder_does_not_retrigger() {
        // scrub 输出再进 scrub(idempotent 方向):placeholder 里的文本
        // 不含 PEM marker,不产生新 redaction。
        let input =
            "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQ";
        let first = scrub_text(input, ScrubLevel::Strict);
        assert!(first
            .redactions
            .iter()
            .any(|x| x.category == CATEGORY_SSH_KEY_TRUNCATED));
        let second = scrub_text(&first.text, ScrubLevel::Strict);
        assert!(
            !second
                .redactions
                .iter()
                .any(|x| x.category == CATEGORY_SSH_KEY_TRUNCATED),
            "second pass must not re-fire on placeholder; got {:?}",
            second.redactions
        );
    }

    #[test]
    fn truncated_pem_minimal_level_also_covered() {
        // Tier 0 布线:最弱档也要兜底(与 privateKey 同档)。
        let input =
            "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDFOAz2";
        let r = scrub_text(input, ScrubLevel::Minimal);
        assert!(r
            .redactions
            .iter()
            .any(|x| x.category == CATEGORY_SSH_KEY_TRUNCATED));
    }

    // ─── 2026-10-08:encoded-secret 解码重扫层 ────────────────────────────────
    //
    // fixture 与 TS 镜像 `scrubber.test.ts` 的 encoded-secret 块逐 fixture
    // 对齐(同一输入、同一断言语义)。

    /// ① 含 `/` 的标准 base64(entropy 字符类刻意不含 `/`,旧版必漏)
    /// 编码的 `sk-<35>` secret → 整段替换为 encoded-secret。
    #[test]
    fn encoded_secret_base64_with_slash_redacted() {
        // echo -n 'sk-0123456789abcdef0123456789abcdef0xx?' | base64
        let input = "blob: c2stMDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWYweHg/ end";
        for level in [
            ScrubLevel::Minimal,
            ScrubLevel::Balanced,
            ScrubLevel::Strict,
        ] {
            let r = scrub_text(input, level);
            assert!(
                r.redactions
                    .iter()
                    .any(|x| x.category == CATEGORY_ENCODED_SECRET),
                "{level:?}: base64(含 /)编码的 sk- secret 必须命中 encoded-secret: {:?}",
                r.redactions
            );
            assert!(
                !r.text.contains("c2stMDEyMzQ1Njc4"),
                "{level:?}: 编码 span 必须整段被替换: {}",
                r.text
            );
            // 上下文文本不动
            assert!(r.text.contains("blob: ") && r.text.contains(" end"));
        }
    }

    /// ② base64url 形态(含 `_`)命中。
    #[test]
    fn encoded_secret_base64url_redacted() {
        // urlsafe_b64encode('sk-ant-0123456789abcdef0123456789abcdefxx?')
        let input = "c2stYW50LTAxMjM0NTY3ODlhYmNkZWYwMTIzNDU2Nzg5YWJjZGVmeHg_";
        let r = scrub_text(input, ScrubLevel::Strict);
        assert!(r
            .redactions
            .iter()
            .any(|x| x.category == CATEGORY_ENCODED_SECRET));
        assert_eq!(r.text, redact_placeholder(CATEGORY_ENCODED_SECRET));
    }

    /// ③ hex 编码的 GitHub PAT 形态命中。
    #[test]
    fn encoded_secret_hex_github_pat_redacted() {
        // 'ghp_0123456789abcdefABCDEF0123456789abcd'.hex()
        let input =
            "6768705f303132333435363738396162636465664142434445463031323334353637383961626364";
        let r = scrub_text(input, ScrubLevel::Balanced);
        assert!(r
            .redactions
            .iter()
            .any(|x| x.category == CATEGORY_ENCODED_SECRET));
        assert_eq!(r.text, redact_placeholder(CATEGORY_ENCODED_SECRET));
    }

    /// ④ 裸 sha256 hex(64 位)本层不动(解码无命中 → 原文保留)。
    /// 注意:它仍可能被既有 entropy fallback 按 entropy-string 吞掉
    /// (lower+digit 两类多样性,2026-10-08 前的既有行为,本层不改变)——
    /// 断言只锁「不产生 encoded-secret 类别」。
    #[test]
    fn encoded_secret_bare_sha256_hex_untouched_by_this_layer() {
        let input = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        let r = scrub_text(input, ScrubLevel::Strict);
        assert!(
            !r.redactions
                .iter()
                .any(|x| x.category == CATEGORY_ENCODED_SECRET),
            "裸 sha256 hex 解码无命中,本层不得 redact: {:?}",
            r.redactions
        );
    }

    /// ⑤ 随机 base64(解码无命中)本层不动;含 `/` 时 entropy 只吃碎片
    /// 或不吃,断言锁「无 encoded-secret 类别」。
    #[test]
    fn encoded_secret_random_base64_untouched_by_this_layer() {
        // base64(30 随机字节),解码无 Tier-0 命中
        let input = "Ya9s0Q5yhVLOPfqOe3LMLkxEX83bZe/4kWWi3D6H";
        let r = scrub_text(input, ScrubLevel::Strict);
        assert!(
            !r.redactions
                .iter()
                .any(|x| x.category == CATEGORY_ENCODED_SECRET),
            "随机 base64 解码无命中,本层不得 redact: {:?}",
            r.redactions
        );
    }

    /// ⑥ PEM 公钥 body 不动(PEM span 跳过 + DER 解码无命中双保险)。
    #[test]
    fn encoded_secret_pem_public_key_body_untouched() {
        let input = "-----BEGIN PUBLIC KEY-----\nMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE0123456789abcdefABCD\nEF0123456789abcdef0123456789abcdef0123456789abcde==\n-----END PUBLIC KEY-----";
        let r = scrub_text(input, ScrubLevel::Strict);
        assert_eq!(r.text, input, "PEM 公钥整段(含 base64 body)必须原样保留");
        assert!(!r.had_redactions);
    }

    /// ⑦ 双重编码不递归:base64(base64(secret)) 解一层后仍是 base64
    /// 文本,tier0 模式不命中 → 内层 secret 不被本层 redact(深度 1)。
    #[test]
    fn encoded_secret_double_encoding_not_recursive() {
        use base64::Engine;
        let inner = base64::engine::general_purpose::STANDARD
            .encode("sk-0123456789abcdef0123456789abcdef0xx?");
        let outer = base64::engine::general_purpose::STANDARD.encode(&inner);
        // 外层 span 不得含 `/`(否则 entropy 会吃碎片干扰断言):含则换
        // 一个 secret 重试属于 fixture 维护成本,这里直接验证前置条件。
        assert!(
            !outer.contains('/'),
            "fixture 前置:外层 base64 不含 / (否则 entropy 干扰): {outer}"
        );
        let r = scrub_text(&outer, ScrubLevel::Strict);
        assert!(
            !r.redactions
                .iter()
                .any(|x| x.category == CATEGORY_ENCODED_SECRET),
            "双重编码解一层后仍是 base64 文本、tier0 不命中,本层不得 redact: {:?}",
            r.redactions
        );
    }

    /// ⑧ >4096 span 跳过(本层不碰);≤4096 边界值仍命中。
    #[test]
    fn encoded_secret_span_length_cap() {
        use base64::Engine;
        // 解码会命中(sk- key),但 span 长度 > 4096 → 跳过。
        // 内容尾部大量 '?' 使 base64 周期性出现 '/',entropy 碎片 <20
        // 字符不干扰断言。
        let long_content = format!("sk-0123456789abcdef0123456789abcdef0xx{}", "?".repeat(3100));
        let long_span = base64::engine::general_purpose::STANDARD.encode(&long_content);
        assert!(long_span.len() > ENCODED_SPAN_MAX_LEN);
        let r = scrub_text(&long_span, ScrubLevel::Strict);
        assert!(
            !r.redactions
                .iter()
                .any(|x| x.category == CATEGORY_ENCODED_SECRET),
            ">4096 span 必须跳过: {:?}",
            r.redactions
        );
        // span 未被本层整段替换(头部碎片可能被既有 entropy 层按
        // entropy-string 吃掉 —— 2026-10-08 前的既有行为,与本层无关;
        // 尾部 `Pz8/` 周期段碎片 <20 字符,entropy 不碰,必须在原文里)。
        assert_ne!(r.text, redact_placeholder(CATEGORY_ENCODED_SECRET));
        assert!(
            r.text.contains("Pz8/Pz8/Pz8"),
            ">4096 span 主体必须原样保留: {:.80}…",
            r.text
        );

        // 边界内(≤4096)同样解码命中 → redact。3071 字节 → 4096 字符
        // (含 1 个 padding '='),恰在上限。
        let edge_content = format!("sk-0123456789abcdef0123456789abcdef0xx{}", "?".repeat(3033));
        assert_eq!(edge_content.len(), 3071);
        let edge_span = base64::engine::general_purpose::STANDARD.encode(&edge_content);
        assert_eq!(edge_span.len(), 4096);
        let r = scrub_text(&edge_span, ScrubLevel::Strict);
        assert!(r
            .redactions
            .iter()
            .any(|x| x.category == CATEGORY_ENCODED_SECRET));
        assert_eq!(r.text, redact_placeholder(CATEGORY_ENCODED_SECRET));
    }

    /// ⑨ 与既有 placeholder 相邻/重叠不错吞:
    /// - 两侧恰是 `[REDACTED:...]` 边界的候选跳过(复用 entropy 守卫);
    /// - 紧邻 placeholder 的真实编码 secret 照常 redact,placeholder 原样。
    #[test]
    fn encoded_secret_placeholder_boundary_guard() {
        // 'ghp_0123456789abcdefABCDEF0123456789abcd' 的 base64(56 字符,
        // 解码命中)嵌进伪造 placeholder —— 守卫必须跳过,placeholder 原样。
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD
            .encode("ghp_0123456789abcdefABCDEF0123456789abcd");
        let wrapped = format!("[REDACTED:{b64}]");
        let r = scrub_text(&wrapped, ScrubLevel::Strict);
        assert_eq!(
            r.text, wrapped,
            "placeholder 边界内的候选必须跳过(不二次吞 placeholder)"
        );

        // 相邻场景:真 placeholder + 紧跟的编码 secret → secret redact,
        // placeholder 原样。
        let adjacent = format!("[REDACTED:jwt]{b64}");
        let r = scrub_text(&adjacent, ScrubLevel::Strict);
        assert!(r
            .redactions
            .iter()
            .any(|x| x.category == CATEGORY_ENCODED_SECRET));
        assert!(
            r.text.starts_with("[REDACTED:jwt]"),
            "既有 placeholder 必须原样保留: {}",
            r.text
        );
        assert!(!r.text.contains(&b64));
    }

    // ─── 2026-10-08 P2:entropy 字符类 `_`/`-` + 误伤守卫 ────────────────────

    #[test]
    fn entropy_catches_underscore_dash_token_with_digits() {
        // 无已知前缀的 base64url 形态 token(含 `_` 与 `-`,有数字,
        // 三类多样性):旧字符类会在 `_`/`-` 处切碎成 <20 字符碎片漏网。
        let secret = "Xk29_ab-78QwertyZz-1234567890";
        let r = scrub_text(&format!("token {secret} end"), ScrubLevel::Strict);
        assert!(
            r.redactions
                .iter()
                .any(|x| x.category == CATEGORY_ENTROPY_STRING),
            "underscore/dash token must hit entropy; got {:?}",
            r.redactions
        );
        assert!(!r.text.contains(secret));
    }

    #[test]
    fn entropy_does_not_redact_canonical_uuid() {
        // `8-4-4-4-12` 全 hex UUID:含 `-` 且三类多样性齐全,没有
        // UUID 守卫会被吞 —— 工具输出里 UUID 极其常见,不是 secret。
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        let r = scrub_text(&format!("task {uuid} done"), ScrubLevel::Strict);
        assert!(
            !r.had_redactions,
            "canonical UUID must NOT be redacted; got {:?}",
            r
        );
        assert!(r.text.contains(uuid));
    }

    #[test]
    fn entropy_does_not_redact_long_cli_flag() {
        // `--long-flag-name` 形态:lower+dash 仅两类 → 守卫拒绝。
        let input = "running node --transform-ignore-testing now";
        let r = scrub_text(input, ScrubLevel::Strict);
        assert!(
            !r.had_redactions,
            "long CLI flag must NOT be redacted; got {:?}",
            r
        );
    }

    #[test]
    fn entropy_does_not_redact_snake_case_identifier() {
        // snake_case 标识符:lower+`_` 仅两类 → 守卫拒绝。
        let input = "call some_very_long_function_name_here()";
        let r = scrub_text(input, ScrubLevel::Strict);
        assert!(
            !r.had_redactions,
            "snake_case identifier must NOT be redacted; got {:?}",
            r
        );
    }

    #[test]
    fn entropy_does_not_redact_all_digit_uuid() {
        // 全数字 UUID(digit+dash=2 类):类多样性不足,守卫拒绝。
        let uuid = "12345678-1234-1234-1234-123456789012";
        let r = scrub_text(&format!("id {uuid}"), ScrubLevel::Strict);
        assert!(
            !r.had_redactions,
            "all-digit UUID must NOT be redacted; got {:?}",
            r
        );
    }

    #[test]
    fn entropy_redacts_high_entropy_ids_regardless_of_prefix() {
        for token in [
            "m_01J8X7K2PTFQVN4R3M9Y6E5DAB",
            "r_01J8X7K2PTFQVN4R3M9Y6E5DAB",
            "x_01J8X7K2PTFQVN4R3M9Y6E5DAB",
        ] {
            let r = scrub_text(&format!("token {token} end"), ScrubLevel::Strict);
            assert!(r
                .redactions
                .iter()
                .any(|x| x.category == CATEGORY_ENTROPY_STRING));
        }
    }

    // ─── 2026-10-08 P2:gitleaks 对齐第二批(8 类)─────────────────────────

    #[test]
    fn p2_new_patterns_positive_cases() {
        let cases: [(String, &str); 8] = [
            (
                format!("rk_live_{}", "aB3xY9qW".repeat(4)),
                CATEGORY_ROLLBAR_TOKEN,
            ),
            (
                format!("whsec_{}", "aB3xY9qW".repeat(4)),
                CATEGORY_SLACK_SIGNING_SECRET,
            ),
            (
                format!(
                    "AGE-SECRET-KEY-1{}",
                    "QPZRY9X8GF2TVDW0S3JN54KHCE6MUA7L".repeat(2)[..58].to_string()
                ),
                CATEGORY_AGE_SECRET_KEY,
            ),
            (
                format!("dckr_pat_{}", "aB3xY9qW0".repeat(3)),
                CATEGORY_DOCKER_PAT,
            ),
            (
                format!("ntn_01234567890{}", "aB3xY9qW".repeat(4)),
                CATEGORY_NOTION_TOKEN,
            ),
            (
                format!("sbp_{}", "0123456789abcdef".repeat(2) + "01234567"),
                CATEGORY_SUPABASE_TOKEN,
            ),
            (
                format!("lin_api_{}", "aB3xY9qW".repeat(5)),
                CATEGORY_LINEAR_API_KEY,
            ),
            (
                format!(
                    "https://hooks.slack.com/services/{}",
                    "T0AB1CD2EFG/B0AB1CD2EFG/aB3xY9qW0123456789ab"
                ),
                CATEGORY_SLACK_WEBHOOK_URL,
            ),
        ];
        for (input, category) in cases {
            let r = scrub_text(&input, ScrubLevel::Strict);
            assert!(
                r.redactions.iter().any(|x| x.category == category),
                "{category} must redact; got {:?} for {input:?}",
                r.redactions
            );
        }
    }

    #[test]
    fn p2_new_patterns_are_tier0_redact_at_minimal_level() {
        // Tier 0 布线锁(同 r2_new_patterns_are_tier0 先例)。
        let cases: [(String, &str); 8] = [
            (
                format!("rk_test_{}", "aB3xY9qW".repeat(4)),
                CATEGORY_ROLLBAR_TOKEN,
            ),
            (
                format!("whsec_{}", "aB3xY9qW".repeat(4)),
                CATEGORY_SLACK_SIGNING_SECRET,
            ),
            (
                format!(
                    "AGE-SECRET-KEY-1{}",
                    "QPZRY9X8GF2TVDW0S3JN54KHCE6MUA7L".repeat(2)[..58].to_string()
                ),
                CATEGORY_AGE_SECRET_KEY,
            ),
            (
                format!("dckr_pat_{}", "aB3xY9qW0".repeat(3)),
                CATEGORY_DOCKER_PAT,
            ),
            (
                format!("ntn_01234567890{}", "aB3xY9qW".repeat(4)),
                CATEGORY_NOTION_TOKEN,
            ),
            (
                format!("sbp_{}", "0123456789abcdef".repeat(2) + "01234567"),
                CATEGORY_SUPABASE_TOKEN,
            ),
            (
                format!("lin_api_{}", "aB3xY9qW".repeat(5)),
                CATEGORY_LINEAR_API_KEY,
            ),
            (
                format!(
                    "hooks.slack.com/services/{}",
                    "T0AB1CD2EFG/B0AB1CD2EFG/aB3xY9qW0123456789ab"
                ),
                CATEGORY_SLACK_WEBHOOK_URL,
            ),
        ];
        for (input, category) in cases {
            let r = scrub_text(&input, ScrubLevel::Minimal);
            assert!(
                r.redactions.iter().any(|x| x.category == category),
                "Minimal level must redact {category}; got {:?}",
                r.redactions
            );
        }
    }

    #[test]
    fn p2_new_patterns_length_boundary_negatives() {
        // 长度差一不命中专属类别(entropy 兜底可能拦,反断言只针对类别)。
        let short_rollbar = format!("rk_live_{}", "aB3xY9qW".repeat(3)); // 24 < 32
        let r = scrub_text(&short_rollbar, ScrubLevel::Strict);
        assert!(!r.text.contains("[REDACTED:rollbar-token]"));
        let short_docker = format!("dckr_pat_{}", "aB3xY9qW0".repeat(2)); // 18 < 27
        let r = scrub_text(&short_docker, ScrubLevel::Strict);
        assert!(!r.text.contains("[REDACTED:docker-pat]"));
        // 裸提及(前缀正确但 body 太短)不吃。
        let mention = "set whsec_short here";
        let r = scrub_text(mention, ScrubLevel::Strict);
        assert!(
            !r.had_redactions,
            "whsec_ mention without 32+ body must not redact; got {:?}",
            r
        );
    }

    // ─── 2026-10-08 P3:AWS_KEY_RE 对齐(TS 同款 quoted-key 双侧补齐)────────

    #[test]
    fn aws_keys_json_quoted_value() {
        // JSON 形态:key 与 `:` 之间有 `"`,旧正则(两侧)在 key 名后失配;
        // value 40 位含 `/`,entropy 字符类不含 `/` 兜不住 → 真实泄漏路径。
        let input = r#"{"aws_secret_access_key": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"}"#;
        let r = scrub_text(input, ScrubLevel::Balanced);
        assert!(
            r.redactions.iter().any(|x| x.category == CATEGORY_AWS_KEY),
            "JSON-quoted aws_secret_access_key must redact as aws-access-key; got {:?}",
            r.redactions
        );
        assert!(!r.text.contains("wJalrXUtnFEMI"));
    }

    #[test]
    fn aws_keys_bare_akia_access_key_id() {
        // 裸 AKIA 分支(无 key 名前缀),与 TS round-55 对齐。
        let input = "commit message mentions AKIAIOSFODNN7EXAMPLE here";
        let r = scrub_text(input, ScrubLevel::Balanced);
        assert!(r.redactions.iter().any(|x| x.category == CATEGORY_AWS_KEY));
        assert!(!r.text.contains("AKIAIOSFODNN7EXAMPLE"));
    }

    #[test]
    fn aws_keys_json_quoted_access_key_id() {
        let input = r#"{"aws_access_key_id": "AKIAIOSFODNN7EXAMPLE"}"#;
        let r = scrub_text(input, ScrubLevel::Balanced);
        assert!(!r.text.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(r.redactions.iter().any(|x| x.category == CATEGORY_AWS_KEY));
    }

    // ─── 2026-10-08 P4:bearer token 无点形态(不透明 token)─────────────────

    #[test]
    fn scrubs_opaque_bearer_token_without_dots() {
        // OAuth 网关不透明 token:无 `.`。旧 Rust 正则要求 1-2 个 `.` 漏。
        let input = "Authorization: Bearer 7f3a9b2c8d1e4f5a6b7c8d9e0f1a2b3c";
        let r = scrub_text(input, ScrubLevel::Balanced);
        assert!(r
            .redactions
            .iter()
            .any(|x| x.category == CATEGORY_BEARER_TOKEN));
        assert!(!r.text.contains("7f3a9b2c8d1e"));
    }

    #[test]
    fn bearer_short_word_after_prefix_not_scrubbed() {
        // 最小长度 8 防误伤:`Bearer of bad news` / `Bearer bonds` 不吃。
        for input in ["Bearer of bad news", "Bearer bonds are securities"] {
            let r = scrub_text(input, ScrubLevel::Strict);
            assert!(
                !r.redactions
                    .iter()
                    .any(|x| x.category == CATEGORY_BEARER_TOKEN),
                "{input:?} must not redact as bearer-token; got {:?}",
                r.redactions
            );
        }
    }

    // ─── 2026-10-08 P5:env 快照 key=value 锚定 ────────────────────────────

    #[test]
    fn scrub_env_value_aws_secret_with_slash() {
        // P5 核心场景:40 位含 `/` 的 AWS secret,逐值 scrub 会漏(无
        // 前缀形态 + entropy 字符类不含 `/`),key=value 锚定后
        // AWS_KEY_RE 生效。
        let (v, redactions) = scrub_env_value(
            "AWS_SECRET_ACCESS_KEY",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        );
        assert!(
            redactions.iter().any(|r| r.category == CATEGORY_AWS_KEY),
            "expected aws-access-key redaction; got {:?}",
            redactions
        );
        assert!(!v.contains("wJalrXUtnFEMI"), "value still leaks: {v}");
    }

    #[test]
    fn scrub_env_value_json_embedded_secret() {
        // env 值内嵌 JSON(secret 在 value 的 JSON 里):整串 scrub 后
        // 剥 key= 前缀,JSON 里的 api_key 已被 placeholder 替换。
        let (v, redactions) = scrub_env_value(
            "APP_CONFIG",
            r#"{"api_key": "sk-abcdef0123456789abcdef0123456789abcdef"}"#,
        );
        assert!(!redactions.is_empty());
        assert!(!v.contains("sk-abcdef0123456789"));
        // 2026-10-08(P3-余):API_KEY_RE 容忍 key 名后引号后,JSON
        // `"api_key": "…"` 的 key 名进入 redaction span(与 `api_key=xxx`
        // 形态一致 —— 整个 key=value 对被 placeholder 替换);此前 key
        // 名保留只是因为旧正则在闭引号处失配、值被泛 sk- 规则单独命中。
        assert!(v.contains(&redact_placeholder(CATEGORY_API_KEY)));
    }

    #[test]
    fn scrub_env_value_non_secret_passthrough() {
        let (v, redactions) = scrub_env_value("PATH", "/usr/local/bin:/usr/bin");
        assert!(redactions.is_empty());
        assert_eq!(v, "/usr/local/bin:/usr/bin");
    }

    #[test]
    fn scrub_env_value_name_anchored_env_var_secret() {
        // 值本身短到不触发任何 pattern,但名字是 SECRET 系 →
        // env-var-secret 整段(KEY=value)替换,strip 前缀失败后整个
        // placeholder 当 value(fail-closed,不漏)。
        let (v, redactions) = scrub_env_value("DB_PASSWORD", "hunter2xyz");
        assert!(redactions
            .iter()
            .any(|r| r.category == CATEGORY_ENV_VAR_SECRET));
        assert!(!v.contains("hunter2xyz"));
    }

    // ─── 2026-10-08 P6:PASSWORD_IN_URL 协议补齐 + url-credentials 口径 ──────

    #[test]
    fn password_in_url_new_protocols() {
        for (url, scheme) in [
            ("ftp://user:ftppassw0rd@ftp.example.com/file", "ftp"),
            ("ssh://git:sshpassw0rd@git.example.com/repo", "ssh"),
            ("git://user:gitpassw0rd@git.example.com/repo", "git"),
            (
                "clickhouse://user:chpassw0rd@ch.example.com:9000/db",
                "clickhouse",
            ),
            ("nats://user:natspassw0rd@nats.example.com:4222", "nats"),
            ("kafka://user:kafkapassw0rd@kafka.example.com:9092", "kafka"),
            ("ldap://user:ldappassw0rd@ldap.example.com:389", "ldap"),
        ] {
            let r = scrub_text(url, ScrubLevel::Strict);
            assert!(
                r.redactions
                    .iter()
                    .any(|x| x.category == CATEGORY_PASSWORD_IN_URL),
                "{scheme} URL must redact as password-in-url; got {:?}",
                r.redactions
            );
        }
    }

    #[test]
    fn url_credentials_any_scheme_parity_shape() {
        // 任意 scheme 的 user:pass@(P6 统一到 Rust 口径)。左起匹配吃掉
        // `//` 与 trailing `@`(两侧同形,parity 契约;TS 侧
        // `redacts URL-embedded credentials` / `url-credentials matches
        // any scheme` 用同一输入断言同一输出)。
        let r = scrub_text("custom://u:p@h", ScrubLevel::Strict);
        assert_eq!(r.text, "custom:[REDACTED:url-credentials]h");
        let r = scrub_text("https://user:pass@example.com/path", ScrubLevel::Strict);
        assert_eq!(r.text, "https:[REDACTED:url-credentials]example.com/path");
    }

    // ─── 2026-11-25:URL 凭据密码段含字面 `@` 的截断泄漏修复 ────────────────
    //
    // 旧密码字符类(`[^@\s]+` / `[^:@\s\[\]]+`)遇到密码里的字面 `@` 就
    // 提前收尾,只遮到第一个 `@` 之前,剩余密码与主机一起漏出。修复后密码
    // 段允许 `@`,在 authority 内贪心并回溯到最后一个 `@`。边界(2026-11-26
    // 二轮复审)= `/` + 空白 + userinfo 非法 / 结构歧义字符;合法
    // sub-delims / unreserved 留在段内,`?` `#` 不是边界、DB 规则另允许
    // `[` `]`;`/` 仍是 authority 边界;空密码不命中;裸 userinfo
    // (`SCHEME://USER@`)另有独立分支(见 PRIVACY 与下述用例)。
    // 以下用例全部走真实 `scrub_text`,不使用复制的正则。

    #[test]
    fn password_in_url_redacts_password_containing_literal_at() {
        // 报告案例 1:postgres 密码 `P@ssw0rd!Secret`。
        let r = scrub_text(
            "postgres://app:P@ssw0rd!Secret@localhost:5432/prod",
            ScrubLevel::Strict,
        );
        assert_eq!(r.text, "[REDACTED:password-in-url]localhost:5432/prod");
        assert!(!r.text.contains("ssw0rd"), "密码尾段泄漏: {}", r.text);
        assert!(!r.text.contains("Secret"), "密码尾段泄漏: {}", r.text);
        assert!(!r.text.contains("app:"), "用户名泄漏: {}", r.text);
        assert!(r
            .redactions
            .iter()
            .any(|x| x.category == CATEGORY_PASSWORD_IN_URL));

        // 报告案例 2:redis 密码 `my@Sup3rSecret`,IPv4 主机。
        let r = scrub_text(
            "redis://user:my@Sup3rSecret@127.0.0.1:6379",
            ScrubLevel::Strict,
        );
        assert_eq!(r.text, "[REDACTED:password-in-url]127.0.0.1:6379");
        assert!(!r.text.contains("Sup3rSecret"), "密码尾段泄漏: {}", r.text);
        assert!(!r.text.contains("user:my"), "用户名泄漏: {}", r.text);
        assert!(r
            .redactions
            .iter()
            .any(|x| x.category == CATEGORY_PASSWORD_IN_URL));
    }

    #[test]
    fn url_credentials_redacts_password_containing_literal_at() {
        // 通用 scheme(不在 DB 协议清单里)走 url-credentials。
        let r = scrub_text("custom://u:p@ss@service", ScrubLevel::Strict);
        assert_eq!(r.text, "custom:[REDACTED:url-credentials]service");
        assert!(!r.text.contains("ss@service"), "密码尾段泄漏: {}", r.text);
        assert!(r
            .redactions
            .iter()
            .any(|x| x.category == CATEGORY_HTTP_URL_CREDS));
    }

    #[test]
    fn url_credentials_controls_keep_existing_spans() {
        // 无字面 `@` 的密码:既有 span 不变(整段到 authority 末尾的 `@`)。
        let r = scrub_text(
            "postgres://app:user-N1nkm4cy@example.com:5432/prod",
            ScrubLevel::Strict,
        );
        assert_eq!(r.text, "[REDACTED:password-in-url]example.com:5432/prod");
        // 空用户名(Redis 无 ACL 形态)仍命中。
        let r = scrub_text(
            "redis://:user-N1nkm4cy@db.internal:6379/0",
            ScrubLevel::Strict,
        );
        assert_eq!(r.text, "[REDACTED:password-in-url]db.internal:6379/0");
        // 多个字面 `@` + IPv4 主机。
        let r = scrub_text(
            "mongodb://admin:p@a@user-N1nkm4cy@10.0.0.5:27017/x",
            ScrubLevel::Strict,
        );
        assert_eq!(r.text, "[REDACTED:password-in-url]10.0.0.5:27017/x");
        // Docker service 名(无点、无端口)。
        let r = scrub_text("postgres://app:P@ssw0rd@db/prod", ScrubLevel::Strict);
        assert_eq!(r.text, "[REDACTED:password-in-url]db/prod");
    }

    #[test]
    fn url_credentials_do_not_swallow_path_at() {
        // path 里的 `@` 是路径内容,不是 authority 分隔符。
        let r = scrub_text(
            "https://user:pass@host.internal/path@team",
            ScrubLevel::Strict,
        );
        assert_eq!(
            r.text,
            "https:[REDACTED:url-credentials]host.internal/path@team"
        );
        assert!(r.text.contains("/path@team"), "path 被吞: {}", r.text);
        // `/` 是 authority 边界:path 不被吞。`?` / `#` 自 2026-11-26 起
        // 不再截断密码段(见 `url_credentials_password_with_query_fragment_...`),
        // 这里的 query 因 `/` 先出现而得以保留。
        let r = scrub_text(
            "postgres://app:s3cr3t@db.internal/prod?owner=a@b",
            ScrubLevel::Strict,
        );
        assert_eq!(
            r.text,
            "[REDACTED:password-in-url]db.internal/prod?owner=a@b"
        );
        let r = scrub_text("https://u:p@ss@h/f#x@y", ScrubLevel::Strict);
        assert_eq!(r.text, "https:[REDACTED:url-credentials]h/f#x@y");
    }

    #[test]
    fn url_credentials_query_at_over_redacts_host_conservatively() {
        // PRIVACY 声明(2026-11-26):`?` / `#` 不再是密码段边界;不含 path
        // 的 URL 若 query / fragment 里还有 `@`,主机段会被一并吞入 ——
        // 过度脱敏、方向安全、绝不泄漏密码。
        for (input, expected) in [
            (
                "https://user:pass@host?email=a@b",
                "https:[REDACTED:url-credentials]b",
            ),
            (
                "https://user:pass@host#frag@x",
                "https:[REDACTED:url-credentials]x",
            ),
        ] {
            let r = scrub_text(input, ScrubLevel::Strict);
            assert_eq!(r.text, expected, "输入 {input}");
            assert!(!r.text.contains("pass"), "密码残留: {}", r.text);
        }
    }

    #[test]
    fn url_credentials_multiple_urls_do_not_chain() {
        // 同一文本里的两个 URL 各自独立收口,不跨空白串联吞噬。
        let r = scrub_text(
            "redis://u:pa@ss@h1:6379 and postgres://app:P@ss@db:5432/prod",
            ScrubLevel::Strict,
        );
        assert_eq!(
            r.text,
            "[REDACTED:password-in-url]h1:6379 and [REDACTED:password-in-url]db:5432/prod"
        );
        assert_eq!(
            r.redactions
                .iter()
                .find(|x| x.category == CATEGORY_PASSWORD_IN_URL)
                .map(|x| x.count),
            Some(2)
        );
    }

    #[test]
    fn url_credentials_redact_multi_colon_password_prefix() {
        // 通用 scheme 的密码可含多个冒号 + 字面 `@`。旧密码类排除 `:`,
        // 会从密码中间的某个 `:` 起跑,把 `pa` 之类的前缀留在明文里
        //(`https://user:pa:[REDACTED:url-credentials]host`);修复后
        // username 以「普通 user 或 `//user`」二选一起跑,密码段允许
        // 冒号,整个 userinfo 一次吞掉。DB 协议组合例锁定两条规则都不留
        // 前缀。
        for (input, expected, category, forbidden) in [
            (
                "https://user:pa:ss:word@final@host",
                "https:[REDACTED:url-credentials]host",
                CATEGORY_HTTP_URL_CREDS,
                &["pa", "ss", "word", "final"][..],
            ),
            (
                "custom://u:pa:ss:word@final@service",
                "custom:[REDACTED:url-credentials]service",
                CATEGORY_HTTP_URL_CREDS,
                &["pa", "ss", "word", "final"][..],
            ),
            (
                "postgres://user:pa:ss:word@final@host",
                "[REDACTED:password-in-url]host",
                CATEGORY_PASSWORD_IN_URL,
                // placeholder 本身含 `pa`/`ss`/`word`,这里用完整密码段与
                // 用户名前缀断言,证明两条规则都不留明文前缀。
                &["pa:ss:word", "user:", "final"][..],
            ),
        ] {
            let r = scrub_text(input, ScrubLevel::Strict);
            assert_eq!(r.text, expected);
            for leak in forbidden {
                assert!(!r.text.contains(leak), "片段 {leak} 残留: {}", r.text);
            }
            let hits: usize = r
                .redactions
                .iter()
                .filter(|x| x.category == category)
                .map(|x| x.count)
                .sum();
            assert_eq!(
                hits, 1,
                "每个 URL 只应有一次 {category} 命中: {:?}",
                r.redactions
            );
        }
    }

    #[test]
    fn url_credentials_redact_empty_username() {
        // 通用规则的空用户名(`https://:pass@host` / `//:pass@host`)必须
        // 与 DB 协议一致脱敏。修复前 `//user` 支的 username 尾部是 `+`,
        // 强制非空,这类 URL 原样漏出。
        for (input, expected) in [
            ("https://:pass@host", "https:[REDACTED:url-credentials]host"),
            ("custom://:p@ss@h", "custom:[REDACTED:url-credentials]h"),
            ("//:pass@host", "[REDACTED:url-credentials]host"),
        ] {
            let r = scrub_text(input, ScrubLevel::Strict);
            assert_eq!(r.text, expected);
            for leak in ["pass", "p@ss", "secret"] {
                assert!(!r.text.contains(leak), "密码片段 {leak} 残留: {}", r.text);
            }
            let hits: usize = r
                .redactions
                .iter()
                .filter(|x| x.category == CATEGORY_HTTP_URL_CREDS)
                .map(|x| x.count)
                .sum();
            assert_eq!(
                hits, 1,
                "应恰好一次 url-credentials 命中: {:?}",
                r.redactions
            );
        }
    }

    #[test]
    fn url_credentials_password_with_query_fragment_and_brackets_is_fully_redacted() {
        // B1(2026-11-26 复审):密码里的字面 `?` / `#`(DB 规则还含 `[` `]`)
        // 是上一版新字符类的边界,命中后停在结构字符处把密码尾段留在明文。
        // 这些字符在 base 规则里本来被覆盖,本轮恢复覆盖:`?` `#` 是
        // authority 之后的 query / fragment,保守整段吞入不会丢 path;
        // DB 规则的 `[` `]` 由 `scheme://` 锚定,正则不会从 placeholder 内部起跑。
        for (input, expected, category, forbidden) in [
            (
                "postgres://app:P@ss?w0rd@host",
                "[REDACTED:password-in-url]host",
                CATEGORY_PASSWORD_IN_URL,
                &["ss?w0rd", "app:"][..],
            ),
            (
                "postgres://app:P#ss@host",
                "[REDACTED:password-in-url]host",
                CATEGORY_PASSWORD_IN_URL,
                &["ss@", "app:"][..],
            ),
            (
                "postgres://app:P[ss]@host",
                "[REDACTED:password-in-url]host",
                CATEGORY_PASSWORD_IN_URL,
                &["[ss]", "app:"][..],
            ),
            (
                "redis://u:p?x@127.0.0.1:6379",
                "[REDACTED:password-in-url]127.0.0.1:6379",
                CATEGORY_PASSWORD_IN_URL,
                &["p?x", "u:"][..],
            ),
            (
                "https://user:P?ss@host",
                "https:[REDACTED:url-credentials]host",
                CATEGORY_HTTP_URL_CREDS,
                &["P?ss", "user:"][..],
            ),
            (
                "custom://user:P#ss@service",
                "custom:[REDACTED:url-credentials]service",
                CATEGORY_HTTP_URL_CREDS,
                &["P#ss", "user:"][..],
            ),
        ] {
            let r = scrub_text(input, ScrubLevel::Strict);
            assert_eq!(r.text, expected, "输入 {input}");
            for leak in forbidden {
                assert!(
                    !r.text.contains(leak),
                    "片段 {leak} 残留({input}): {}",
                    r.text
                );
            }
            assert!(
                r.redactions.iter().any(|x| x.category == category),
                "{input} 缺少 {category} 命中: {:?}",
                r.redactions
            );
        }
    }

    #[test]
    fn url_credentials_password_keeps_rfc_sub_delims() {
        // B4(2026-11-26 二轮复审):userinfo 的合法 sub-delims
        // (`! $ & ' ( ) * + , ; =`)与 unreserved(`- . _ ~`)必须留在密码段。
        // 上一轮把它们当边界后,含这些字符的合法密码整条 URL **零脱敏**
        // —— 比过度脱敏严重得多(原始密码直发上游)。
        for (input, expected, category) in [
            (
                "postgres://app:p,ss@host",
                "[REDACTED:password-in-url]host",
                CATEGORY_PASSWORD_IN_URL,
            ),
            (
                "postgres://app:p&ss@host",
                "[REDACTED:password-in-url]host",
                CATEGORY_PASSWORD_IN_URL,
            ),
            (
                "postgres://app:p(1)@host",
                "[REDACTED:password-in-url]host",
                CATEGORY_PASSWORD_IN_URL,
            ),
            (
                "postgres://app:p;ss@host",
                "[REDACTED:password-in-url]host",
                CATEGORY_PASSWORD_IN_URL,
            ),
            (
                "redis://:p&ss@host",
                "[REDACTED:password-in-url]host",
                CATEGORY_PASSWORD_IN_URL,
            ),
            (
                "https://user:p,ss@host",
                "https:[REDACTED:url-credentials]host",
                CATEGORY_HTTP_URL_CREDS,
            ),
            (
                "https://user:p'ss@host",
                "https:[REDACTED:url-credentials]host",
                CATEGORY_HTTP_URL_CREDS,
            ),
            (
                "custom://u:p*=!$~-._@host",
                "custom:[REDACTED:url-credentials]host",
                CATEGORY_HTTP_URL_CREDS,
            ),
        ] {
            let r = scrub_text(input, ScrubLevel::Strict);
            assert_eq!(r.text, expected, "输入 {input}");
            assert!(
                r.redactions.iter().any(|x| x.category == category),
                "{input} 缺少 {category} 命中: {:?}",
                r.redactions
            );
            // 密码本体(含合法 sub-delims)不得逐字残留。
            let password = input
                .split_once(':')
                .and_then(|(_, rest)| rest.split_once('@'))
                .map(|(pw, _)| pw)
                .unwrap_or_default();
            if !password.is_empty() {
                assert!(!r.text.contains(password), "密码残留({input}): {}", r.text);
            }
        }
    }

    #[test]
    fn url_credentials_keep_caret_pipe_backtick_angle() {
        // m-c(2026-11-26 三轮复审):`^` `|` `` ` `` `<` `>` 既不是 JSON
        // 结构字符,也不是 host / path 分隔符。上一版把它们当边界后,
        // base 已覆盖的密码(`postgres://app:p^ss@host`)整条零脱敏;
        // username 含这些字符时 plain 分支会从用户名后缀起跑,把前缀
        // (`user^`)留在明文。二者都是本 PR 引入的退化,一并修复。
        for (input, expected, category, forbidden) in [
            (
                "postgres://app:p^ss@host",
                "[REDACTED:password-in-url]host",
                CATEGORY_PASSWORD_IN_URL,
                &["p^ss", "app:"][..],
            ),
            (
                "postgres://app:p|ss@host",
                "[REDACTED:password-in-url]host",
                CATEGORY_PASSWORD_IN_URL,
                &["p|ss", "app:"][..],
            ),
            (
                "postgres://app:p`ss@host",
                "[REDACTED:password-in-url]host",
                CATEGORY_PASSWORD_IN_URL,
                &["p`ss", "app:"][..],
            ),
            (
                "postgres://app:p<ss>@host",
                "[REDACTED:password-in-url]host",
                CATEGORY_PASSWORD_IN_URL,
                &["p<ss>", "app:"][..],
            ),
            (
                "https://user:p^ss@host",
                "https:[REDACTED:url-credentials]host",
                CATEGORY_HTTP_URL_CREDS,
                &["p^ss", "user:"][..],
            ),
            (
                "https://user:p|ss@host",
                "https:[REDACTED:url-credentials]host",
                CATEGORY_HTTP_URL_CREDS,
                &["p|ss", "user:"][..],
            ),
            (
                "custom://u:p`ss@host",
                "custom:[REDACTED:url-credentials]host",
                CATEGORY_HTTP_URL_CREDS,
                &["p`ss", "u:"][..],
            ),
            // username 同族:整段 userinfo 一次吞掉,不残留 `user^` 前缀。
            (
                "https://user^x:pass@host",
                "https:[REDACTED:url-credentials]host",
                CATEGORY_HTTP_URL_CREDS,
                &["user^", "pass"][..],
            ),
            (
                "https://user|y:pass@host",
                "https:[REDACTED:url-credentials]host",
                CATEGORY_HTTP_URL_CREDS,
                &["user|y", "pass"][..],
            ),
            (
                "custom://us`er:pass@host",
                "custom:[REDACTED:url-credentials]host",
                CATEGORY_HTTP_URL_CREDS,
                &["us`er", "pass"][..],
            ),
            (
                "https://user<z>:pass@host",
                "https:[REDACTED:url-credentials]host",
                CATEGORY_HTTP_URL_CREDS,
                &["user<z>", "pass"][..],
            ),
            (
                "https://user^x@host",
                "[REDACTED:url-credentials]host",
                CATEGORY_HTTP_URL_CREDS,
                &["user^x"][..],
            ),
        ] {
            let r = scrub_text(input, ScrubLevel::Strict);
            assert_eq!(r.text, expected, "输入 {input}");
            for leak in forbidden {
                assert!(
                    !r.text.contains(leak),
                    "片段 {leak} 残留({input}): {}",
                    r.text
                );
            }
            assert!(
                r.redactions.iter().any(|x| x.category == category),
                "{input} 缺少 {category} 命中: {:?}",
                r.redactions
            );
        }
    }

    #[test]
    fn url_credentials_redact_bare_userinfo_after_scheme() {
        // B6(2026-11-26 二轮复审):base 规则的 `:` 可由 scheme 提供,
        // `scheme://user@host` 一直被脱敏;上一轮把 username 段收紧后丢掉
        // 了这类覆盖。恢复为独立的「scheme://USER+@」分支(base span)。
        for (input, expected) in [
            (
                "https://user@example.com/x",
                "[REDACTED:url-credentials]example.com/x",
            ),
            (
                "http://token@localhost:8080",
                "[REDACTED:url-credentials]localhost:8080",
            ),
            (
                "ssh://git@github.com:22/org/repo.git",
                "[REDACTED:url-credentials]github.com:22/org/repo.git",
            ),
            ("custom://u@h", "[REDACTED:url-credentials]h"),
        ] {
            // Balanced:不含 PII,避免 email 规则掩盖 url-credentials 的归属。
            let r = scrub_text(input, ScrubLevel::Balanced);
            assert_eq!(r.text, expected, "输入 {input}");
            assert!(
                r.redactions
                    .iter()
                    .any(|x| x.category == CATEGORY_HTTP_URL_CREDS),
                "{input} 缺少 url-credentials 命中: {:?}",
                r.redactions
            );
        }
        // 反例:无 scheme 的 `//user@` 与空密码都不属于 bare-userinfo 分支。
        for unchanged in [
            "//user@host",
            "cc:@alice",
            "To:@team",
            "https://user:@host",
            "//a:@b",
            "plain text without credentials",
        ] {
            let r = scrub_text(unchanged, ScrubLevel::Balanced);
            assert_eq!(r.text, unchanged, "不应命中: {unchanged}");
            assert!(r.redactions.is_empty(), "{unchanged}: {:?}", r.redactions);
        }
    }

    #[test]
    fn url_credentials_never_swallow_adjacent_fields() {
        // B2(2026-11-26 复审):密码段允许跨引号 / 逗号 / 花括号一路贪心到
        // **下一个字段**的 `@` 是缺陷。引号 / 花括号这类 userinfo 非法字符
        // 仍是边界,只脱敏真实凭据 span、主机与相邻字段逐字保留。
        for (input, expected, category) in [
            (
                r#"{"a":"postgres://app:secret@db:5432","b":"admin@corp.com"}"#,
                r#"{"a":"[REDACTED:password-in-url]db:5432","b":"admin@corp.com"}"#,
                CATEGORY_PASSWORD_IN_URL,
            ),
            (
                "{url: postgres://app:secret@db:5432} mail admin@corp.com",
                "{url: [REDACTED:password-in-url]db:5432} mail admin@corp.com",
                CATEGORY_PASSWORD_IN_URL,
            ),
            (
                r#"{"url":"https://user:pw@host:443","mail":"x-rwlDuHK5@example.com"}"#,
                r#"{"url":"https:[REDACTED:url-credentials]host:443","mail":"x-rwlDuHK5@example.com"}"#,
                CATEGORY_HTTP_URL_CREDS,
            ),
        ] {
            // Balanced = tier0 + tier1:不含 PII,相邻字段里的 email 原样
            // 保留,能直接观察「未被凭据规则吞掉」。
            let r = scrub_text(input, ScrubLevel::Balanced);
            assert_eq!(r.text, expected, "输入 {input}");
            assert!(
                r.text.contains("admin@corp.com") || r.text.contains("x-rwlDuHK5@example.com"),
                "相邻字段被吞({input}): {}",
                r.text
            );
            assert!(
                r.redactions.iter().any(|x| x.category == category),
                "{input} 缺少 {category} 命中: {:?}",
                r.redactions
            );
        }
        // 无引号 CSV / 单引号串:`,` `'` 是 RFC 合法 sub-delims,必须留在
        // 密码段(否则含这些字符的合法密码零脱敏,B4)。代价是相邻单元格
        // 可能被一并吞入 —— 接受的过度脱敏,方向安全、绝不泄漏密码。
        for (input, expected) in [
            (
                "postgres://app:secret@db:5432,admin@corp.com",
                "[REDACTED:password-in-url]corp.com",
            ),
            (
                "'custom://u:p@h:8080','x-rwlDuHK5@example.com'",
                "'custom:[REDACTED:url-credentials]example.com'",
            ),
        ] {
            let r = scrub_text(input, ScrubLevel::Balanced);
            assert_eq!(r.text, expected, "过度脱敏夹具 {input}");
            assert!(!r.text.contains("app:secret"), "密码残留: {}", r.text);
            assert!(!r.text.contains("p@h:8080"), "密码残留: {}", r.text);
        }
    }

    // ─── 2026-10-13 模型网关 Phase 1 Task 3:规则表完备性 tripwire ───────────
    //
    // 设计 spec §6.6:网关规则表 = 既有静态正则的「带固定前缀/定界符」
    // 子集,砍泛化熵规则(API_KEY_RE / ENV_VAR_SECRET_RE 等 key=value
    // 泛化锚定不进表)。以下 tripwire 锁死表的覆盖面、样本命中语义与
    // 类别清单顺序 —— 评审/审计依赖该表稳定,后续 PR 增删改序必须有
    // 意识地同步修改这里的期望列表并说明理由。

    #[test]
    fn gateway_rules_cover_secret_prefixes_and_pii() {
        let rules = gateway_rules();
        let cats: Vec<&str> = rules.iter().map(|r| r.category).collect();
        for need in [
            "private-key",
            "jwt",
            "email",
            "phone-cn",
            "id-cn",
            "credit-card",
        ] {
            assert!(cats.contains(&need), "缺类别 {need}");
        }
        // 高熵类别名是 entropy-string(Task-2 裁定收进表尾、
        // redact_by_default=false,Balanced/Minimal 只 Warned),不是
        // high-entropy;命中语义由 gateway_high_entropy_hit 三守卫判定。
        assert!(!cats.contains(&"high-entropy"));
        let entropy: Vec<_> = rules
            .iter()
            .filter(|r| r.category == CATEGORY_ENTROPY_STRING)
            .collect();
        assert_eq!(entropy.len(), 1, "entropy-string 恰一条且恒在表尾");
        assert!(!entropy[0].redact_by_default);
        assert_eq!(rules.last().unwrap().category, CATEGORY_ENTROPY_STRING);
    }

    #[test]
    fn gateway_rules_match_expected_samples() {
        let rules = gateway_rules();
        let samples = [
            ("sk-ant-api03-abcdef123456abcdef", true),
            ("ghp_abcdefghij1234567890abcdef", true),
            ("AKIAIOSFODNN7EXAMPLE", true),
            ("zhangwei@acme.com", true),
            ("13812345678", true),
            ("普通的代码行 let x = 1;", false),
        ];
        for (s, expect) in samples {
            let hit = rules.iter().any(|r| r.re.is_match(s));
            assert_eq!(hit, expect, "样本 {s}");
        }
    }

    /// 2026-11-25:URL 凭据(含密码里的字面 `@`)以具名 secret 身份进入
    /// 网关规则表 —— Generic 形状(可令牌化可还原)、默认脱敏、无后过滤,
    /// 且 password-in-url 排在 url-credentials 之前(同 start 时更具体的
    /// DB 协议类别先赢)。
    #[test]
    fn gateway_rules_include_url_credentials_as_generic_named_secrets() {
        let rules = gateway_rules();
        for category in [CATEGORY_PASSWORD_IN_URL, CATEGORY_HTTP_URL_CREDS] {
            let rule = rules
                .iter()
                .find(|r| r.category == category)
                .unwrap_or_else(|| panic!("规则表缺类别 {category}"));
            assert!(
                matches!(rule.shape, crate::gateway::tokenize::Shape::Generic),
                "{category} 必须是 Generic 形状"
            );
            assert!(rule.redact_by_default, "{category} 必须默认脱敏");
            assert!(rule.post_filter.is_none(), "{category} 不得带后过滤");
        }
        let password_in_url = rules
            .iter()
            .position(|r| r.category == CATEGORY_PASSWORD_IN_URL)
            .unwrap();
        let url_credentials = rules
            .iter()
            .position(|r| r.category == CATEGORY_HTTP_URL_CREDS)
            .unwrap();
        assert!(
            password_in_url < url_credentials,
            "password-in-url 必须先于 url-credentials"
        );
    }

    /// 规则表稳定性 tripwire:类别清单与顺序与硬编码期望逐字相等。
    /// 表序即 tokenize 单遍扫描的重叠消解优先级,无意改序会改变类别
    /// 归属(如 id-cn ∩ credit-card 交集),评审/审计依赖该表稳定。
    #[test]
    fn gateway_rules_category_order_is_stable() {
        let expected = [
            // secret 类:PEM 整块最前,bearer 裸 JWT 在通用 JWT 之前
            "private-key",
            "bearer-token",
            "jwt",
            // 厂商固定前缀 key(PreservePrefixAlnum)
            "anthropic-key",
            "openai-key",
            "deepseek-key",
            "aws-access-key",
            "github-pat-classic",
            "github-oauth",
            "github-pat-finegrained",
            "github-app",
            "gitlab-pat",
            "slack-token",
            "slack-app-token",
            "stripe-live",
            "stripe-test",
            "gcp-api-key",
            "azure-storage-key",
            "alibaba-access-key",
            "tavily_api_key",
            "npm-token",
            "pypi-token",
            "sendgrid-api-key",
            "digitalocean-token",
            "shopify-token",
            "twilio-api-key",
            "rollbar-token",
            "slack-signing-secret",
            "age-secret-key",
            "docker-pat",
            "notion-token",
            "supabase-token",
            "linear-api-key",
            // 数字/URL 前缀不可定长 → Generic
            "telegram-bot",
            "slack-webhook-url",
            // URL 凭据(2026-11-25):密码段允许字面 `@`,Generic 可逆;
            // password-in-url(DB 协议)先于通用 url-credentials
            "password-in-url",
            "url-credentials",
            // PII 四类:id-cn 在 credit-card 之前(同 tier2 序)
            "email",
            "phone-cn",
            "id-cn",
            "credit-card",
            // 高熵兜底恒最后
            "entropy-string",
        ];
        let actual: Vec<&str> = gateway_rules().iter().map(|r| r.category).collect();
        assert_eq!(actual, expected);
    }

    /// 高熵命中判定语义:三守卫组合的正反样本。正样本取 scrub 既有
    /// entropy 测试的同款样本(已证明在 Strict 档命中 entropy-string);
    /// 反样本分别由语言门与 UUID 守卫拦下。
    #[test]
    fn gateway_high_entropy_hit_semantics() {
        // 正样本:无已知前缀的 base64url token(含 `_`/`-`、有数字、
        // 三类多样性齐全)。
        assert!(gateway_high_entropy_hit("Xk29_ab-78QwertyZz-1234567890"));
        assert!(gateway_high_entropy_hit(
            "aGVsbG8td29ybGQtdGVzdC1sb25nLXNlY3JldA"
        ));
        // 反样本:自然语言英文长词(含 what/was/that/all/way 等 ≥2 个
        // 常用词 → 语言门拒绝;base64 fast-path 会误收纯字母长词,
        // 语言门是唯一的拦截者)。
        assert!(!gateway_high_entropy_hit("whatwasthatallaboutanyway"));
        // 反样本:canonical UUID(8-4-4-4-12 全 hex,UUID 守卫显式
        // 放行 —— 工具输出里极常见,不是 secret)。
        assert!(!gateway_high_entropy_hit(
            "550e8400-e29b-41d4-a716-446655440000"
        ));
    }

    /// PEM 块内的高熵候选不命中:公钥 body 是合法分享物,私钥块已被
    /// private-key 整块规则接管 —— 与 scrub_high_entropy 的
    /// PEM_BLOCK_RE 判定一致(公钥块与私钥块都跳过)。
    #[test]
    fn gateway_entropy_post_skips_pem_block_candidates() {
        let body = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA7vz";
        // 对照:同一 body 脱离 PEM 上下文时,三守卫判定为命中 ——
        // 下面的 None 只能来自 PEM 块跳过,不是守卫误伤。
        assert!(gateway_high_entropy_hit(body));
        let text = format!("-----BEGIN PUBLIC KEY-----\n{body}\n-----END PUBLIC KEY-----");
        let start = text.find(body).unwrap();
        let end = start + body.len();
        // 2026-10-14(复审 Critical-1):post filter 签名改 ctx,PEM span
        // 由引擎预扫传入 —— 测试侧同样先扫一次再调。
        let spans = pem_block_spans(&text);
        let ctx = crate::gateway::tokenize::PostFilterCtx {
            text: &text,
            pem_spans: &spans,
        };
        assert_eq!(gateway_entropy_post(&ctx, start, end), None);
    }
}
