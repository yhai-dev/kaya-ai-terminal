//
// 端到端 secret scrubber —— 在 LLM 拿到 run_shell 输出前过一道。
//
// Round-54 (2026-06-25) 三层 tier 设计:
//   - Tier 0 (level: "strict",所有档都跑):核心 secret —— API key /
//     private key / GitHub PAT / Slack / JWT / env-var 通用模式
//     / DB URL password / high-entropy
//   - Tier 1 (level: "balanced",balanced + aggressive 跑):env-var
//     secret + 云厂商 key (GCP / Azure / Alibaba)
//   - Tier 2 (level: "aggressive",只 aggressive 跑):PII ——
//     email / phone / credit card / SSN
//
// pre-round-54:核心 secret 散落在 strict / balanced / 三档,TS 和
// Rust 在不同档位下覆盖度不一致;round-54 统一把"绝不能漏的"放
// Tier 0(所有档都跑),"PII 才是真正档位敏感的"放 Tier 2。
//
// replacement 用 type-tagged:[REDACTED:<category>] 而非 [REDACTED],
// 让 LLM 知道"丢了什么类型",仍能继续推理。
//
// 已知 trade-off:
//   - regex-based 有 false negative(base64-encoded / 自定义格式漏)
//   - 这不是 primary defense —— primary defense 是 runShellPolicy 黑白名单
//   - 这是 defense-in-depth,让真正进 LLM 的字符串不带敏感模式

export type ScrubLevel = "strict" | "balanced" | "aggressive";

export interface ScrubRedaction {
  category: string;
  count: number;
}

export interface ScrubResult {
  text: string;
  redactions: ScrubRedaction[];
  hadRedactions: boolean;
}

export interface PatternDef {
  category: string;
  regex: RegExp;
  /** level 包含本 category 才启用 */
  level: ScrubLevel;
  /**
   * Optional runtime filter. Return `false` to skip this match
   * (preserves the original text). Used by the high-entropy pattern
   * to skip PEM-block spans, by the api-key pattern to drop
   * obviously-fake values, and so on. Round-54 introduced this
   * hook to support the parity-with-Rust requirements (PEM skip,
   * Luhn check, fake-key filter) without hardcoding the
   * category-specific logic in the main loop.
   */
  filter?: (match: string, offset: number, source: string) => boolean;
  /**
   * 2026-11-26:线性扫描替代 `regex`。存在时 `scrubText` /
   * `decodedHitsTier0` 用扫描器产出 span,不再跑 JS 回溯正则 —— JS 对
   * 「任意起点 + 无界尾部段」在冒号密集输入上二次回溯(见
   * `urlCredentials`)。扫描器的语义必须与同条目 `regex` 逐字等价
   * (`scrubber.test.ts` 的 parity 用例锁定)。
   */
  scan?: (text: string) => UrlCredentialScan;
}

export interface UrlCredentialSpan {
  start: number;
  end: number;
}

/**
 * 线性扫描结果。`work` 是扫描器实际访问的字符次数(含 `RegExp.exec`
 * 找 run 的推进量),测试用它锁定「工作量随输入长度线性」这一不变量。
 * 它是**排除新增二次回溯的代理指标**,不宣称总字符成本严格 ≤8n
 *(本次扫描之外的规则开销不计入);回溯实现会二次增长。
 */
export interface UrlCredentialScan {
  spans: UrlCredentialSpan[];
  work: number;
}

// 通用 url-credentials 的「密码段 / segment」字符类,与
// `PATTERN_REGISTRY.urlCredentials.regex` 的密码段逐字一致:只排除
// `/`、空白、`"`、反斜杠、`{` `}` 与通用规则的 `[` `]`。其余 userinfo
// 合法字符(含全部 RFC sub-delims / unreserved 与 `^ | ` < >`)留在段内
// (B4/m-c:当边界会让合法密码整条 URL 零脱敏)。
const URL_CRED_SEGMENT_RUN = /[^\/\s"\\{}\[\]]+/g;
const CHAR_COLON = 58;
const CHAR_AT = 64;
const CHAR_SLASH = 47;

function isUrlCredUserChar(code: number): boolean {
  return code !== CHAR_COLON && code !== CHAR_AT;
}

function isAsciiLetter(code: number): boolean {
  return (code >= 0x41 && code <= 0x5a) || (code >= 0x61 && code <= 0x7a);
}

function isSchemeChar(code: number): boolean {
  return (
    isAsciiLetter(code) ||
    (code >= 0x30 && code <= 0x39) ||
    code === 0x2b /* + */ ||
    code === 0x2d /* - */ ||
    code === 0x2e /* . */
  );
}

/**
 * 2026-11-26:通用 URL 凭据规则的线性扫描器。语义与
 * `PATTERN_REGISTRY.urlCredentials.regex` 逐字等价:
 *   `(?:(?:USER+|//+USER*):PASS+@ | SCHEME://+USER+@)`
 * - 按「密码段字符类」切出互不重叠的 run(单次 `exec`,无回溯);
 * - plain / `//` 支路的命中终点是该 run 内最后一个 `@`(密码段贪婪),所以
 *   匹配后整段跳过不会漏;裸 userinfo 支路(B6)终点是 USER 段后的第一个
 *   `@`,同一 run 余下部分可能还有命中,故从 `@+1` 继续扫描;
 * - `PASS+` 至少一字符:终结符 `@` 本身不能再当密码字符(空密码 `cc:@alice`
 *   必须不命中,B5);
 * - 裸 userinfo 支路起点是 scheme 的首字母,span 覆盖 `scheme://USER@`
 *   (与 base 一致)。
 * 总访问量 O(n)(含 `exec` 找 run 的推进量),不存在随输入增长的重扫。
 */
export function scanUrlCredentials(text: string): UrlCredentialScan {
  const spans: UrlCredentialSpan[] = [];
  let work = 0;
  const n = text.length;
  const run = new RegExp(URL_CRED_SEGMENT_RUN.source, "g");
  let pos = 0;
  while (pos < n) {
    run.lastIndex = pos;
    const m = run.exec(text);
    if (!m) break;
    const segStart = m.index;
    const segEnd = segStart + m[0].length;
    // `segStart - pos` 是 `exec` 为找 run 推进掉的字符数(m4:计入总成本,
    // 使 `work` 反映「扫描过多少字符」,而不只是段内比较次数)。
    work += segStart - pos + m[0].length;

    let slashStart = -1;
    if (
      segStart >= 2 &&
      text.charCodeAt(segStart - 1) === CHAR_SLASH &&
      text.charCodeAt(segStart - 2) === CHAR_SLASH
    ) {
      slashStart = segStart - 1;
      while (slashStart > 0 && text.charCodeAt(slashStart - 1) === CHAR_SLASH) {
        slashStart--;
        work++;
      }

      // 裸 userinfo(B6):`SCHEME://USER+@`。起点是 scheme 的首字母,比
      // `//` 支路更早,先判。
      // 至少一个 scheme 字符 + `:`(单字母 scheme 如 `a://u@h` 也要覆盖)。
      if (slashStart >= 2 && text.charCodeAt(slashStart - 1) === CHAR_COLON) {
        const schemeColon = slashStart - 1;
        let schemeStart = schemeColon;
        while (schemeStart > 0 && isSchemeChar(text.charCodeAt(schemeStart - 1))) {
          schemeStart--;
          work++;
        }
        let letter = -1;
        for (let q = schemeStart; q < schemeColon; q++) {
          work++;
          if (isAsciiLetter(text.charCodeAt(q))) {
            letter = q;
            break;
          }
        }
        if (letter >= 0) {
          let j = segStart;
          while (j < segEnd && isUrlCredUserChar(text.charCodeAt(j))) {
            j++;
            work++;
          }
          if (j > segStart && j < segEnd && text.charCodeAt(j) === CHAR_AT) {
            spans.push({ start: letter, end: j + 1 });
            pos = j + 1;
            continue;
          }
        }
      }
    }

    // `//` + 可空 user + `:`:起点在 run 之前(斜杠不属于任何 run)。
    if (slashStart >= 0) {
      let colon = -1;
      for (let j = segStart; j < segEnd; j++) {
        work++;
        const ch = text.charCodeAt(j);
        if (ch === CHAR_COLON) {
          colon = j;
          break;
        }
        // `@` 在第一个 `:` 之前出现 → `//` 支路 NULLABLE user 段到不了 `:`
        if (ch === CHAR_AT) break;
      }
      if (colon >= 0) {
        let lastAt = -1;
        for (let j = colon + 1; j < segEnd; j++) {
          work++;
          if (text.charCodeAt(j) === CHAR_AT) lastAt = j;
        }
        // 至少一字符密码:`@` 自身不能既当密码又当终结符。
        if (lastAt >= colon + 2) {
          spans.push({ start: slashStart, end: lastAt + 1 });
          pos = lastAt + 1;
          continue;
        }
      }
    }

    // plain 支路:整段最后一个 `@` 决定终点。
    let lastAt = -1;
    for (let j = segStart; j < segEnd; j++) {
      work++;
      if (text.charCodeAt(j) === CHAR_AT) lastAt = j;
    }
    if (lastAt < 0) {
      pos = segEnd;
      continue;
    }
    let matchedEnd = -1;
    for (let j = segStart + 1; j < segEnd; j++) {
      if (text.charCodeAt(j) !== CHAR_COLON) continue;
      const prev = text.charCodeAt(j - 1);
      if (prev === CHAR_COLON || prev === CHAR_AT) continue;
      if (lastAt >= j + 2) {
        let start = j - 1;
        while (start > segStart && isUrlCredUserChar(text.charCodeAt(start - 1))) {
          start--;
          work++;
        }
        spans.push({ start, end: lastAt + 1 });
        matchedEnd = lastAt + 1;
      }
      break;
    }
    // 无命中必须整段推进(否则 `exec` 会重复找同一 run)。
    pos = matchedEnd >= 0 ? matchedEnd : segEnd;
  }
  return { spans, work };
}

/**
 * 2026-11-26(m3):把扫描器 span 应用到文本,并按 span 调用 `filter`
 * (与 regex 路径同语义)。扫描条目不得静默绕过 filter —— 上一版
 * `p.scan` 分支直接替换全部 span,若未来给带 scan 的条目加 filter 会失效。
 *
 * `@internal` 导出的唯一目的是让该语义有直接回归测试;生产入口仍是
 * `scrubText` / `decodedHitsTier0`,不构成稳定对外 API(m-3)。
 */
export function applyScanRedactions(
  text: string,
  p: PatternDef,
): { text: string; count: number } {
  if (!p.scan) return { text, count: 0 };
  const { spans } = p.scan(text);
  if (spans.length === 0) return { text, count: 0 };
  let next = "";
  let pos = 0;
  let count = 0;
  for (const span of spans) {
    const raw = text.slice(span.start, span.end);
    if (p.filter && !p.filter(raw, span.start, text)) continue;
    next += text.slice(pos, span.start) + `[REDACTED:${p.category}]`;
    pos = span.end;
    count++;
  }
  if (count === 0) return { text, count: 0 };
  next += text.slice(pos);
  return { text: next, count };
}

export const PATTERN_REGISTRY: Record<string, PatternDef> = {
  // Tier 0: provider tokens —— all levels fire.
  awsAccessKey: {
    category: "aws-access-key",
    // Round-55 (2026-06-26): matches ALL of:
    //   1. Bare `AKIA[16 chars]` access-key form.
    //   2. `AWS_ACCESS_KEY_ID=AKIA...` / `aws_access_key_id=AKIA...` /
    //      `AWS-SECRET-ACCESS-KEY=...` / `aws_secret_access_key=...`
    //      prefixed form (with optional quotes/colons/equals).
    //   3. `AWS_SECRET_ACCESS_KEY=<40-char base64>` form (real secret
    //      keys — no AKIA prefix; values are 40 chars in `[A-Za-z0-9/+=]`).
    // Pre-round-55 the TS regex only matched form (1) + form (2) for
    // AKIA-prefixed values; AWS_SECRET_ACCESS_KEY values leaked through
    // the TS scrubber. Mirrors `AWS_KEY_RE` in
    // `crates/kaya-core/src/llm/scrub.rs`.
    //
    // 2026-10-08(P3):key 名后补 `["']?` 容忍 —— JSON 形态
    // `"aws_secret_access_key": "…"` 的 key 与 `:` 之间有个 `"`,
    // 旧正则(两侧)都在 key 名后失配;value 的 40 位含 `/` 形态
    // entropy 兜不住(字符类刻意不含 `/`)。与 Rust 同 PR 双侧补齐。
    regex: /(?:AWS[_-]?ACCESS[_-]?KEY[_-]?ID["']?\s*[=:]\s*)?AKIA[0-9A-Z]{16}|(?:AWS[_-]?SECRET[_-]?ACCESS[_-]?KEY|aws_access_key_id|aws_secret_access_key)["']?\s*[=:]\s*['"]?[A-Za-z0-9\/+=]{16,40}['"]?/i,
    level: "strict",
  },
  bearerToken: {
    category: "bearer-token",
    // Round-54: merged the pre-round-54 `jwt` entry (bare
    // `eyJ...eyJ...` form) with the `Authorization: Bearer ...`
    // form. Single category name `bearer-token` matches the Rust
    // mirror.
    //
    // Round-55 (2026-06-26): added `\b` word boundary before
    // `[Bb]earer`. Pre-fix the regex matched inside compound words
    // like `preBearer xyz` or `myBearer xyz` — the `[Bb]earer\s+...`
    // would happily skip the `pre`/`my` prefix and redact the tail
    // as `[REDACTED:bearer-token]`. Word boundary prevents this.
    //
    // 2026-10-08(P4):Rust 侧原本要求 token 含 1-2 个 `.`(JWT
    // 形态),不透明 bearer token(OAuth 网关 token)漏;两侧统一为
    // 无点要求 + body 最小 8 字符(`Bearer of bad news` 之类自然
    // 语言短词不命中)。parity 测试锁定。
    //
    // 2026-10-09 review round-2(MINOR-4):Rust BEARER_TOKEN_RE 带
    // `(?i)`("BEARER" / "AUTHORIZATION" 任意大小写都命中),TS 此前
    // 只有 `[Bb]earer` / `[Aa]uthorization` 二态 —— "BEARER <opaque>"
    // Rust redact、TS 回放漏(decision drift)。改为逐字母大小写类,
    // 与 (?i) 同口径;不加全正则 `i` flag —— 右侧 `eyJ` JWT 分支在
    // Rust(BEARER_BARE_JWT_RE,无 (?i))是大小写敏感的,全正则 i
    // 会把 "EYJ…" 也吞了造成反向漂移。
    regex: /\b(?:[Aa][Uu][Tt][Hh][Oo][Rr][Ii][Zz][Aa][Tt][Ii][Oo][Nn]:\s*)?[Bb][Ee][Aa][Rr][Ee][Rr]\s+[A-Za-z0-9_\-./+=?]{8,}|\beyJ[A-Za-z0-9_\-]+\.eyJ[A-Za-z0-9_\-]+\.[A-Za-z0-9_\-+/=]+/,
    level: "strict",
  },
  githubPatClassic: {
    category: "github-pat-classic",
    // Round-55 (2026-06-26): added `\b` boundaries to match Rust
    // `GITHUB_PAT_CLASSIC_RE`. Pre-fix `Xghp_<36 chars>X` (e.g.
    // wrapped in code-fence brackets) was redacted by TS but not
    // Rust — category drift on the audit-judge replay.
    regex: /\bghp_[A-Za-z0-9]{36}\b/,
    level: "strict",
  },
  githubPatFinegrained: {
    category: "github-pat-finegrained",
    // Round-55 (2026-06-26): added `\b` boundaries and aligned the
    // second body char class to `[A-Za-z0-9_]` (matching Rust).
    // Pre-fix TS second body was `[A-Za-z0-9]` (no underscore) —
    // round-32 had fixed Rust to match TS, but the parity story
    // needs to be Rust-first per the audit-judge's deterministic
    // replay.
    regex: /\bgithub_pat_[A-Za-z0-9_]{22}_[A-Za-z0-9_]{59}\b/,
    level: "strict",
  },
  githubOauth: {
    category: "github-oauth",
    // Round-55 (2026-06-26): added `\b` boundaries to match Rust
    // `GITHUB_OAUTH_RE`.
    regex: /\bgho_[A-Za-z0-9]{36}\b/,
    level: "strict",
  },
  githubApp: {
    category: "github-app",
    // Round-55 (2026-06-26): added `\b` boundaries to match Rust
    // `GITHUB_APP_TOKEN_RE`.
    regex: /\b(ghu|ghs|ghr)_[A-Za-z0-9]{36}\b/,
    level: "strict",
  },
  gitlabPat: {
    category: "gitlab-pat",
    // Round-55 (2026-06-26): added `\b` boundaries to match Rust
    // `GITLAB_PAT_RE`.
    regex: /\bglpat-[A-Za-z0-9_\-]{20,}\b/,
    level: "strict",
  },
  anthropicKey: {
    category: "anthropic-key",
    // Round-55 (2026-06-26): added `\b` boundaries to match Rust
    // `ANTHROPIC_KEY_RE`.
    regex: /\bsk-ant-[A-Za-z0-9\-_]{32,}\b/,
    level: "strict",
  },
  // Round-55 (2026-06-26): narrowed openaiKey to require the `sk-proj-`
  // prefix (real OpenAI project-scoped key shape). Pre-fix the regex
  // was `/sk-(proj-)?[A-Za-z0-9]{20,}/` — the optional `(proj-)?` made
  // it match ANY `sk-` key with 20+ chars, including DeepSeek keys
  // (`sk-` + 32+ chars). Since openaiKey was registered BEFORE
  // deepseekKey, the `openai-key` category shadowed `deepseek-key` on
  // every DeepSeek-shaped input — the secret WAS scrubbed, but the
  // category label was wrong (audit-judge deterministic replay would
  // see `openai-key` vs Rust's `deepseek-key` → category drift).
  // Mirrors Rust `OPENAI_PROJ_KEY_RE` which has always required
  // `sk-proj-`.
  openaiKey: { category: "openai-key", regex: /\bsk-proj-[A-Za-z0-9_\-]{20,}\b/, level: "strict" },
  // DeepSeek / Moonshot / generic `sk-<32+ chars>` keys. MUST come
  // AFTER `anthropicKey` (which has the more-specific `sk-ant-`
  // prefix) and AFTER `openaiKey` (which requires `sk-proj-`). Bare
  // `sk-` keys with 32+ chars land here. Tier 0 — fires at every
  // level.
  deepseekKey: {
    category: "deepseek-key",
    // Round-55 (2026-06-26): added `\b` boundaries and `_`/`-` chars
    // to match Rust `DEEPSEEK_KEY_RE` exactly. Tier 0 means this
    // fires at every level — pre-fix the TS regex would let a 32+
    // char `sk-` key with internal `-` (e.g. a UUID-style token) or
    // trailing punctuation slip through. Mirrors
    // `crates/kaya-core/src/llm/scrub.rs::DEEPSEEK_KEY_RE`.
    regex: /\bsk-[A-Za-z0-9_\-]{32,}\b/,
    level: "strict",
  },
  stripeLive: {
    category: "stripe-live",
    // Round-55 (2026-06-26): added `\b` boundaries to match Rust
    // `STRIPE_LIVE_KEY_RE`.
    regex: /\bsk_live_[0-9a-zA-Z]{24,}\b/,
    level: "strict",
  },
  stripeTest: {
    category: "stripe-test",
    // Round-55 (2026-06-26): added `\b` boundaries to match Rust
    // `STRIPE_TEST_KEY_RE`.
    regex: /\bsk_test_[0-9a-zA-Z]{24,}\b/,
    level: "strict",
  },
  tavilyKey: {
    category: "tavily_api_key",
    // Tavily API keys: tvly- prefix + 20+ alphanumeric/dash/underscore chars.
    // Matches Rust `TVLY_KEY_RE` exactly.
    regex: /tvly-[A-Za-z0-9_\-]{20,}/,
    level: "strict",
  },
  slackToken: {
    category: "slack-token",
    // Round-55 (2026-06-26): three parity fixes vs Rust:
    //   1. Char class `[aboprs]` → `[baprs]` — TS previously
    //      matched `xoxo-...` (no such Slack token type) while
    //      Rust correctly excluded it.
    //   2. Char class for body `[0-9a-zA-Z\-]` → `[A-Za-z0-9-]`
    //      (matches Rust; functionally identical).
    //   3. Upper bound `{10,48}` → unbounded `+` (matches Rust).
    //   4. Added `\b` boundaries on both sides.
    regex: /\bxox[baprs]-[A-Za-z0-9-]+\b/,
    level: "strict",
  },
  // Round-19: added `\b` boundaries to match the Rust mirror at
  // `scrub.rs::TELEGRAM_BOT_RE`. Without boundaries the TS scrubber
  // would over-match a longer numeric string (e.g. a 15-digit
  // number followed by a colon and 35 chars would trigger a false
  // positive). The Rust regex has had `\b` since round-5; the TS
  // regex was the only one without it.
  //
  // The `\b` form was replaced with explicit look-around in
  // round-? (see the \b-in-Chinese-context fix): JS `\b` has the
  // same ASCII-only `\w` semantics as Rust, so it does NOT match
  // between a Chinese char and a digit. The look-around is
  // digit-only on the start side and alnum/- on the end side,
  // matching the Rust post-filter (`scrub_unique_replace_with_
  // boundaries` in `scrub.rs`).
  telegramBot: {
    category: "telegram-bot",
    regex: /(?<!\d)\d{8,10}:[A-Za-z0-9_\-]{35}(?![A-Za-z0-9_\-])/,
    level: "strict",
  },
  privateKey: {
    category: "private-key",
    // Match the FULL PEM block (BEGIN line + body + END line), not just the
    // BEGIN marker. The body is the secret — if the regex only matches the
    // BEGIN line, the actual key material (long base64) leaks to the LLM
    // and is shown in the chat UI. Screenshot incident 2026-06-19: user
    // pasted a full RSA key, the marker was redacted, but the entire
    // base64 body went through. Non-greedy body match so multiple keys in
    // the same input don't fuse into one block.
    // The `s` flag (dotAll) lets `.` match newlines, so a single-line
    // replacement can capture the multi-line body.
    //
    // The TYPE alternation is OPTIONAL because PKCS#8 unencrypted
    // (`-----BEGIN PRIVATE KEY-----`, the canonical modern OpenSSL default
    // for `openssl genpkey`) carries no type prefix. The optional group is
    // applied to BOTH BEGIN and END independently — PKCS#8 with a missing
    // or mismatched type still gets caught. The Rust mirror in
    // `crates/kaya-core/src/llm/scrub.rs::SSH_KEY_RE` has the same shape.
    regex: /-----BEGIN ((?:RSA|OPENSSH|DSA|EC|ENCRYPTED|private key|PGP) )?PRIVATE KEY( BLOCK)?-----[\s\S]*?-----END ((?:RSA|OPENSSH|DSA|EC|ENCRYPTED|private key|PGP) )?PRIVATE KEY( BLOCK)?-----/,
    level: "strict",
  },
  // Tier 0: generic API key (`api_key=xxx`). Round-54: moved from
  // Rust-only to TS as well, with `filter` skipping obviously-fake
  // values like `xxx` / `***` / `changeme` / `null` / `undefined`.
  apiKey: {
    category: "api-key",
    // Matches `api_key=xxx`, `apikey=xxx`, `API_KEY=xxx` (case-insensitive
    // via the [Aa][Pp][Ii] form, since JS regex literal `/.../i` works
    // but we want a clean per-char form for documentation clarity).
    // 8+ chars of value to avoid false-positives on short placeholders.
    // 2026-10-08(P3-余):key 名后补 `['"]?` —— JSON `"api_key": "…"`
    // 形态 key 与 `:` 之间的闭引号使旧正则失配。与 Rust API_KEY_RE
    // 同步(parity 测试 `api_key_json_quoted_key` 锁两侧)。
    regex: /[Aa][Pp][Ii][_-]?[Kk][Ee][Yy]['"]?\s*[=:]\s*['"]?([A-Za-z0-9_+\-/]{8,})/,
    level: "strict",
    filter: (match) => !isObviouslyFakeKey(extractValue(match)),
  },
  // Tier 0: DB URL password. Round-54: mirrors Rust's
  // `PASSWORD_IN_URL_RE`. The pattern matches schemes like
  // `mysql://user:pass@` / `postgres://...` / `mongodb://...` etc.
  // The replacement preserves the scheme and host, so the LLM
  // still sees a meaningful URL.
  //
  // Round-55 (2026-06-26): changed username char class from
  // `[^:\s]+` (one-or-more, non-empty) to `[^:\s]*` (zero-or-more)
  // so the empty-username form `redis://:pass@host` matches. Pre-fix
  // the regex required a non-empty username and silently skipped
  // empty-user URLs — a real Redis auth pattern when the connection
  // is configured with no ACL user. Mirrors the Rust change in
  // `crates/kaya-core/src/llm/scrub.rs::PASSWORD_IN_URL_RE`.
  passwordInUrl: {
    category: "password-in-url",
    // 2026-10-08(P6):协议清单补 ftp|ssh|git|clickhouse|nats|kafka|ldap,
    // 与 Rust `PASSWORD_IN_URL_RE` 同步。
    // 2026-11-25(截断泄漏修复):密码字符类放开字面 `@`。旧类 `[^@\s]+`
    // 遇密码里的 `@` 就收尾,只遮到第一个 `@` 之前,剩余密码与主机一起
    // 漏出。新类仍允许冒号,贪婪匹配在 authority 内回溯到最后一个 `@`。
    // 2026-11-26(复审 B1/B2):边界改为「`/` + 空白 + 结构歧义字符」。
    // 上一版把 `?` `#` `[` `]` 也当边界,base 本来覆盖的密码字符
    // (`postgres://app:P@ss?w0rd@host` / `P[ss]@host`)会被截断留下尾段;
    // `?` `#` 只在 authority 之后的 query / fragment,保守吞入不丢 path,
    // `[` `]` 由 `://` 锚定,正则不会从 placeholder 内部起跑。
    // 2026-11-26(二轮复审 B4):`"` 之外的 RFC 3986 userinfo 合法
    // sub-delims(`! $ & ' ( ) * + , ; =`)与 unreserved(`- . _ ~`)全部
    // 留在密码段 —— 上一版把 `,` `;` `&` `(` `)` `'` 当边界后,
    // `postgres://app:p,ss@host` 这类合法密码整条 URL **零脱敏**。
    // 2026-11-26(三轮复审 m-c):`^` `|` `` ` `` `<` `>` 同样恢复进段内
    //(它们不是 JSON 结构,也不是 host / path 分隔符)。现在只排除
    // `/`、空白、`"`、反斜杠、`{` `}`(`"` 单独即可阻断 minified JSON;
    // 无引号 CSV 的逗号会过度脱敏,方向安全)。`/` 仍是 authority 边界
    //(未编码 `/` 的畸形密码与有效 path 本质不可区分)。
    // 与 Rust `PASSWORD_IN_URL_RE` 逐字同步。
    regex: /(?:mysql|postgres|postgresql|mongodb|redis|amqp|rabbitmq|sftp|smtp|ftp|ssh|git|clickhouse|nats|kafka|ldap):\/\/[^:\s]*:[^\/\s"\\{}]+@/i,
    level: "strict",
  },
  // Round-130 (kaya 登录/订阅接入): OAuth/OIDC token query params。
  // 覆盖 ?access_token=eyJ... / &refresh_token=... 这种 URL query 形式
  // （OAuth callback 落在 app_log 或审计会被抓）。Mirrors Rust
  // `crates/kaya-core/src/llm/scrub.rs::scrub_auth_query_tokens`。
  // 20+ 字符阈值防短查询参数误伤（如 ?access_token=short）。
  authQueryToken: {
    category: "bearer-token",
    regex: /(?:access_token|refresh_token|access-token|refresh-token)\s*=\s*([A-Za-z0-9_./+=?-]{20,})/i,
    level: "strict",
  },
  // ── v2.1.10 review R2(L-R2-2):对照 gitleaks 常见规则补缺口 ──
  // 以下 8 条与 Rust `crates/kaya-core/src/llm/scrub.rs` 逐字对齐
  // (类别名 / 正则形态 / Tier 0 档位 = "strict"),audit-judge 确定性
  // 回放要求两侧同输入同类别。顺序约束(与 Rust tier0_core 一致):
  // jwt 必须排在 bearerToken / authQueryToken / apiKey 之后 —— 这三类
  // 可能先吃掉含 JWT 的更大 span(`Bearer eyJ…`、`?access_token=eyJ…`、
  // `api_key=eyJ…`);其余条目前缀互不交集,相对顺序无关。
  jwt: {
    category: "jwt",
    // JWT 三段式:header 恒以 `eyJ`(base64url 的 `{"`)开头。此前裸
    // JWT 只靠 high-entropy 兜底,但熵字符类不含 `-_` 和 `.`,三段被
    // 切开后只有头段可能被拦,payload / signature 段会漏。每段 ≥8
    // 字符是防误伤下限(`eyJab.cd.ef` 之类短点分文本不命中)。注意:
    // payload 同样以 `eyJ` 开头的常见形态由上面 bearerToken 的裸
    // `eyJ…eyJ…` 备选分支先拿走(类别 bearer-token,两侧一致),本条
    // 只兜底 payload 非 `eyJ` 开头的形态。
    regex: /\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\b/,
    level: "strict",
  },
  slackAppToken: {
    category: "slack-app-token",
    // Slack app-level token(xapp-…,gitleaks slack-app-token 形态),
    // 与 slackToken 的 `xox*` 用户 / bot token 互补。
    regex: /\bxapp-\d-[A-Za-z0-9]+-\d+-[A-Za-z0-9]+\b/,
    level: "strict",
  },
  npmToken: {
    category: "npm-token",
    // npm access token:`npm_` + 恰好 36 位 alnum(gitleaks
    // npm-access-token)。
    regex: /\bnpm_[A-Za-z0-9]{36}\b/,
    level: "strict",
  },
  pypiToken: {
    category: "pypi-token",
    // PyPI upload token:macaroon base64 固定标识前缀
    // `pypi-AgEIcHlwaS5vcmc` + 50+ 字符(gitleaks pypi-upload-token)。
    // 用固定前缀而非裸 `pypi-`,避免误伤文档里的 `pypi-` 字样。
    regex: /\bpypi-AgEIcHlwaS5vcmc[A-Za-z0-9\-_]{50,}\b/,
    level: "strict",
  },
  sendgridKey: {
    category: "sendgrid-api-key",
    // SendGrid API key:`SG.` + 恰好 22 字符 + `.` + 恰好 43 字符
    // (gitleaks sendgrid-api-token)。固定长度是防误伤关键。
    regex: /\bSG\.[A-Za-z0-9_\-]{22}\.[A-Za-z0-9_\-]{43}\b/,
    level: "strict",
  },
  digitaloceanToken: {
    category: "digitalocean-token",
    // DigitalOcean PAT:`dop_v1_` + 恰好 64 位小写 hex(gitleaks
    // digitalocean-pat)。
    regex: /\bdop_v1_[0-9a-f]{64}\b/,
    level: "strict",
  },
  shopifyToken: {
    category: "shopify-token",
    // Shopify private app access token:`shpat_` + 恰好 32 位 hex
    // (gitleaks shopify-private-app-access-token)。
    regex: /\bshpat_[0-9a-fA-F]{32}\b/,
    level: "strict",
  },
  twilioKey: {
    category: "twilio-api-key",
    // Twilio API key:`SK` + 恰好 32 位小写 hex(gitleaks
    // twilio-api-key)。`{32}` + `\b` 是防误伤关键。
    regex: /\bSK[0-9a-f]{32}\b/,
    level: "strict",
  },
  // ── 2026-10-08(P2):gitleaks 对齐第二批 —— 含 `_`/`-` 的 provider token ──
  // 以下 8 条与 Rust `crates/kaya-core/src/llm/scrub.rs` 逐字对齐(类别名 /
  // 正则形态 / Tier 0 档位 = "strict"),惯例同 v2.1.10 R2:两侧同 PR
  // 同步。entropy 字符类补 `_`/`-` 之前这批 token 会被切碎漏网。
  rollbarToken: {
    category: "rollbar-token",
    // Rollbar project access token:`rk_live_` / `rk_test_` + 恰好 32 位
    // alnum(gitleaks rollbar-access-token)。
    regex: /\brk_(?:live|test)_[A-Za-z0-9]{32}\b/,
    level: "strict",
  },
  slackSigningSecret: {
    category: "slack-signing-secret",
    // Slack webhook signing secret:`whsec_` + 32+ 位 alnum。
    regex: /\bwhsec_[A-Za-z0-9]{32,}\b/,
    level: "strict",
  },
  ageSecretKey: {
    category: "age-secret-key",
    // age 私钥:`AGE-SECRET-KEY-1` + 58 位 bech32(gitleaks
    // age-secret-key)。固定前缀 + 长度 + bech32 字符集防误伤。
    regex: /AGE-SECRET-KEY-1[QPZRY9X8GF2TVDW0S3JN54KHCE6MUA7L]{58}/,
    level: "strict",
  },
  dockerPat: {
    category: "docker-pat",
    // Docker personal access token:`dckr_pat_` + 恰好 27 位
    // (gitleaks docker-pat)。
    regex: /\bdckr_pat_[A-Za-z0-9_\-]{27}\b/,
    level: "strict",
  },
  notionToken: {
    category: "notion-token",
    // Notion integration token:`ntn_` + 11 位数字 + 32 位 alnum
    // (gitleaks notion-api-token)。
    regex: /\bntn_[0-9]{11}[A-Za-z0-9]{32}\b/,
    level: "strict",
  },
  supabaseToken: {
    category: "supabase-token",
    // Supabase service role token:`sbp_` + 恰好 40 位小写 hex
    // (gitleaks supabase-service-role)。
    regex: /\bsbp_[a-f0-9]{40}\b/,
    level: "strict",
  },
  linearApiKey: {
    category: "linear-api-key",
    // Linear API key:`lin_api_` + 恰好 40 位 alnum(gitleaks
    // linear-api-key)。
    regex: /\blin_api_[A-Za-z0-9]{40}\b/,
    level: "strict",
  },
  slackWebhookUrl: {
    category: "slack-webhook-url",
    // Slack webhook URL(gitleaks slack-webhook-url)。不要求 scheme ——
    // scheme-less 粘贴同样是活凭据。
    regex: /hooks\.slack\.com\/(?:services|workflows)\/[A-Za-z0-9+/]{43,46}/,
    level: "strict",
  },
  // 2026-10-08(P6):与 Rust `HTTP_URL_CREDS_RE` 统一到「任意 scheme 的
  // user:pass@」口径(Rust 侧一直更宽,TS 此前仅 http(s),audit 回放
  // 会对同一输入给出不同类别)。注意 span 语义与 Rust 逐字一致:username
  // 为「普通 user(不含 `:`/`@`/空白/`[`/`]`/`/`/分隔符)或 `//` + 可空
  // user」二选一 —— 后者保留既有左起匹配起点,吃掉 `//`(`https://u:p@h`
  // → 命中 `//u:p@`),并允许空用户名(`https://:pass@host`);两侧同形,
  // trailing `@` 进 span(Rust 如此)。password 段(2026-11-25 起)允许
  // 冒号与字面 `@`;2026-11-26(复审 B1/B2)边界改为「`/` + 空白 +
  // userinfo 非法字符」,`?` `#` 不再是边界(base 覆盖的 `P?ss` 曾被截断),
  // `[` `]` 保留(通用规则无 `://` 锚,放开会把 placeholder 的 `]` 一侧
  // 吞进密码段),分隔符 `"` `'` `` ` `` `<` `>` `,` `;` `{` `}` `(` `)`
  // `|` `&` 同时进 username / password,避免跨字段吞到相邻 `@`。位置从
  // privateKey 后挪到 tier0 末尾(passwordInUrl 之后):mysql:// 等已知
  // scheme 先归 password-in-url,与 Rust tier0_core 顺序一致。
  urlCredentials: {
    category: "url-credentials",
    // 2026-11-25(截断泄漏修复):密码段放开字面 `@`,username 改为「普通
    // user」或「`//` + 可空 user」二选一。只放开 `@` 不够:密码里的多个
    // 冒号会让 match 从中间某个 `:` 起跑,把 `pa` 之类前缀留在明文
    //(`https://user:pa:[REDACTED:url-credentials]host`)。`//` 支的
    // user 用 `*` 以支持空用户名(`https://:pass@host` / `//:pass@host`)。
    // 2026-11-26(复审 B1/B2):password 边界改为「`/` + 空白 + 结构歧义
    // 字符」,`?` `#` 不再是边界;`[` `]` 保留为边界(防 placeholder 一侧
    // 被吞)。2026-11-26(二轮复审 B4):`"` 之外的合法 sub-delims /
    // unreserved 留在 username / password 段内(只排除 userinfo 非法 /
    // 结构歧义字符),否则含 `,` `&` `(` `)` `;` `'` 的合法密码零脱敏。
    // 2026-11-26(三轮复审 m-c):`^` `|` `` ` `` `<` `>` 同样恢复进
    // username / password 段(username 同族不恢复会让 plain 分支从
    // 用户名后缀起跑、留下前缀);现在只排除 `/`、空白、`"`、反斜杠、
    // `{` `}` 与 `[` `]`。
    // 2026-11-26(二轮复审 B6):新增裸 userinfo 分支 `SCHEME://USER+@`,
    // 恢复 base 对 `https://user@host` 的覆盖(span 从 scheme 起),无
    // `://` 的 `cc:@alice` 与空密码不命中。
    // 与 Rust `HTTP_URL_CREDS_RE` 逐字同步。
    //
    // ⚠️ JS 回溯引擎在冒号密集输入上对「任意起点 + 无界密码段」二次回溯
    //(86 KB → ~3 s,128 KB → ~5.8 s);`scrubText` / `decodedHitsTier0`
    // 的生产路径改走 `scanUrlCredentials`(线性扫描,语义与本正则逐字
    // 等价,见 parity 测试)。本正则保留为两侧共享的语义基准与 parity
    // 对照;Rust regex 是自动机实现,本身线性,直接使用本正则。
    regex: /(?:(?:[^:@\/\s"\\{}\[\]]+|\/\/+[^:@\/\s"\\{}\[\]]*):[^\/\s"\\{}\[\]]+@|[A-Za-z][A-Za-z0-9+.\-]*:\/\/+[^:@\/\s"\\{}\[\]]+@)/i,
    level: "strict",
    scan: scanUrlCredentials,
  },
  // Tier 1: env-var secrets + cloud provider keys.
  gcpApiKey: {
    category: "gcp-api-key",
    // Round-55 (2026-06-26): added `\b` boundaries to match Rust
    // `GCP_API_KEY_RE`.
    regex: /\bAIza[0-9A-Za-z\-_]{35}\b/,
    level: "balanced",
  },
  azureStorageKey: {
    category: "azure-storage-key",
    // AccountKey= 前缀 + 88-char base64
    // Round-55 (2026-06-26): added `/i` flag to match Rust's
    // `(?i)`. Pre-fix lowercase `accountkey=` (common in
    // `kubectl get secrets -o yaml` and `.azure/*.env` files)
    // leaked through the TS scrubber while Rust matched.
    regex: /AccountKey=["']?[A-Za-z0-9+/=]{86,88}["']?/i,
    level: "balanced",
  },
  alibabaAccessKey: {
    category: "alibaba-access-key",
    // Round-55 (2026-06-26): added `\b` boundaries to match Rust
    // `ALIBABA_ACCESS_KEY_RE`.
    regex: /\bLTAI[a-zA-Z0-9]{16,}\b/,
    level: "balanced",
  },
  envVarSecret: {
    category: "env-var-secret",
    // 匹配 export FOO=BAR 形式;FOO 含 KEY/SECRET/TOKEN/PASSWORD/PASS/API_KEY/AUTH/PRIVATE/CRED
    // case-insensitive via /i flag;negative filter 在 scrubText 主循环里检查
    // Round-55 (2026-06-26): added `m` flag so `^` matches the start of
    // EVERY line, not just the start of input. Without `m`, the regex
    // silently skipped every line after the first in a `printenv` /
    // `env` dump (the most common way env vars leak). Pre-fix input
    // "PATH=/usr/bin\nAPI_KEY=sk_live_x\nHOME=/root" redacted nothing
    // — the entire dump flowed to the LLM. Mirrors Rust
    // `ENV_VAR_SECRET_RE`'s `(?m)` flag (added in the same round).
    regex: /^\s*(export\s+)?[A-Z_]*(KEY|SECRET|TOKEN|PASSWORD|PASS|API_KEY|AUTH|PRIVATE|CRED)[A-Z_]*\s*=\s*['"]?([^\s'"#]+)/im,
    level: "balanced",
  },
  // Tier 2: PII.
  email: {
    category: "email",
    regex: /[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}/,
    level: "aggressive",
  },
  phoneCn: {
    category: "phone-cn",
    // look-around 避免与长数字串误判
    regex: /(?<![\d-])1[3-9]\d{9}(?![\d])/,
    level: "aggressive",
  },
  phoneIntl: {
    category: "phone-intl",
    regex: /\+[1-9]\d{6,14}/,
    level: "aggressive",
  },
  // Chinese resident ID card (身份证号) — GB 11643-1999 canonical
  // form is 18 digits (6 位行政区划 + 8 位 YYYYMMDD + 3 位顺序码 +
  // 1 位校验码). The regex matches 17–19 digits: 17 catches typo'd
  // 18-digit IDs that drop a digit, 18 is the canonical form, 19
  // catches a stray prefix digit (e.g. a Chinese phone prefix
  // `+86` pasted adjacent to an ID) and old-form IDs with leading
  // zeros that get padded to 19 in some legacy databases. 15-digit
  // pre-1999 format is NOT matched — would false-positive on
  // timestamps. The boundary uses `(?<!\d)…(?!\d)` (NOT `\b`):
  // `\b` in JS is a transition between `\w` (`[A-Za-z0-9_]`) and
  // `\W`, so a boundary does NOT exist between a Chinese char
  // (which is `\W` here) and a digit. We need the boundary to be
  // defined by **digit-ness**, not by Rust's `is_alphabetic`
  // semantics, so the ID matches in Chinese contexts (e.g.
  // `身份证:...`).
  //
  // Tier 2 — fires only at `aggressive`. Placed BEFORE `creditCard`
  // so a hypothetical intersection (Luhn-valid 18-digit string that
  // also passes the GB 11643-1999 ID checksum) categorizes as
  // `id-cn` rather than `credit-card` (the more-specific PII
  // category wins).
  //
  // Round-58 (2026-07-03, privacy-first) **removed the
  // `isValidCnId` checksum filter**: any 18-digit run is
  // redacted, including typo'd / fake / non-checksum-valid IDs.
  // Pre-fix: a user who pasted a typo'd ID (e.g. transposed
  // digits) had the raw 18 digits leak to the LLM because the
  // checksum gate rejected the pattern. Privacy-first: a
  // potential PII leak is much worse than a rare false positive
  // (a stray 18-digit number in normal text — extremely rare in
  // practice; timestamps, decimals, order numbers are all
  // shorter). Mirrors the Rust fix in
  // `crates/kaya-core/src/llm/scrub.rs::scrub_cn_id` (the
  // `is_valid_cn_id` gate was removed there in the same round).
  //
  // Round-72 (2026-07-06, user-reported regression 1306781980001801177):
  // widened the digit run from strictly 18 to 17–19. Pre-fix a
  // pasted 19-digit ID (e.g. an accidental extra digit, an old
  // 19-digit form, or an ID pasted next to a country prefix)
  // leaked unscrubbed. Round-58 already decided "any plausible
  // ID shape gets redacted"; extending the run just makes that
  // decision apply to more shapes. The 17-lower-bound catches
  // typo'd 18-digit IDs (dropped digit). Mirrors the Rust fix in
  // `crates/kaya-core/src/llm/scrub.rs::CN_ID_RE` in the same
  // round.
  idCn: {
    category: "id-cn",
    // Three cases (one regex, three alternatives via non-capturing groups):
    //   - 18-digit canonical: 17 digits + 1 digit/X checksum
    //   - 19-digit form: 17 digits + 1 digit/X + 1 extra digit (legacy
    //     padded, country-prefix adjacent, or accidental extra)
    //   - 17-digit typo: a dropped digit on the canonical 18-digit
    //     form (still plausible PII, redact even though structurally
    //     invalid). Matches `\d{17}` standalone (the optional X /
    //     extra digit groups above are zero-width in this branch).
    // Note `\d{17,19}` alone would NOT match the canonical X-checksum
    // form (`11010520000101123X`), so we keep the explicit X branch.
    //
    // review round-2 (2026-07-20): added the LEADING alternative
    // `\d{17,19}[Xx]` — 17-19 digits with a trailing X/x (the `(?!\d)`
    // at the end rejects X-followed-by-digit, same as the Rust
    // code-level X extension in `scrub_cn_id`). Pre-fix TS left the
    // X (and glued tail) in the clear on shapes like `18digits+X` /
    // `19digits+X` while the Rust gate redacted the whole span —
    // mirror drift leaking 1-3 chars through the user-input path.
    regex: /(?<!\d)(?:\d{17,19}[Xx]|\d{17}[\dXx]|\d{18,19}|\d{17})(?!\d)/,
    level: "aggressive",
  },
  creditCard: {
    category: "credit-card",
    // `\b` was replaced with explicit look-around because JS
    // `\b` (like Rust `\b`) has ASCII-only `\w` semantics —
    // no boundary between a Chinese char and a digit. The
    // look-around matches the Rust post-filter in
    // `scrub_credit_card` (see `scrub_unique_replace_with_
    // boundaries` in `scrub.rs`).
    regex: /(?<!\d)(?:\d[ \-]?){13,19}(?!\d)/,
    level: "aggressive",
  },
  ssnUs: {
    category: "ssn-us",
    // `\b` replaced with `(?<!\d)…(?!\d)` because JS `\b`
    // (like Rust `\b`) has ASCII-only `\w` semantics — no
    // boundary between a Chinese char and a digit. Matches
    // the Rust post-filter in `scrub_ssn_us`.
    regex: /(?<!\d)\d{3}-\d{2}-\d{4}(?!\d)/,
    level: "aggressive",
  },
  // ── 2026-10-08:encoded-secret 解码重扫层(Tier-0 语义,所有档都跑)──
  // 镜像 Rust `scrub.rs::scrub_encoded_secrets`(设计注释见该函数上方块
  // 注释):对 base64 / hex 形态候选 span 解码后用 Tier-0 具体模式集重扫,
  // 仅当解码结果命中才把原始编码 span 整段替换为 `[REDACTED:encoded-secret]`;
  // 解码无命中原文保留(sha256 hex / 随机 base64 / PEM 公钥 body 按构造
  // 零误报)。深度 1(decodedHitsTier0 不含本层与 entropy)。位置:highEntropy
  // 之前(同 Rust 调用位 —— Tier 派发后、entropy fallback 前,parity 硬约束)。
  encodedSecretB64: {
    category: "encoded-secret",
    // 候选 `[A-Za-z0-9+/_-]{24,}={0,2}`(极大匹配,类内无需额外边界)。
    regex: /[A-Za-z0-9+/\-_]{24,}={0,2}/,
    level: "strict",
    filter: (match, offset, source) => {
      if (match.length > 4096) return false; // 超上限跳过,entropy 兜底仍在
      // placeholder 边界守卫(与 highEntropy 同款,镜像 Rust)
      if (
        offset >= "[REDACTED:".length &&
        source.startsWith("[REDACTED:", offset - "[REDACTED:".length) &&
        source[offset + match.length] === "]"
      ) {
        return false;
      }
      if (isInsidePemBlock(source, offset, offset + match.length)) return false;
      const decoded = decodeBase64Candidate(match);
      return decoded !== null && decodedHitsTier0(decoded);
    },
  },
  encodedSecretHex: {
    category: "encoded-secret",
    // `\b` 是 ASCII `\w` 边界 —— 与 Rust 侧手动 byte 过滤
    // (`!is_ascii_word`)同义(中文邻接两侧行为一致:JS `\b` 视中文为
    // 非 \w → 有边界;Rust 手动检查非 ASCII `\w` → 有边界)。
    regex: /\b[0-9a-fA-F]{40,}\b/,
    level: "strict",
    filter: (match, offset, source) => {
      if (match.length > 4096 || match.length % 2 !== 0) return false;
      if (
        offset >= "[REDACTED:".length &&
        source.startsWith("[REDACTED:", offset - "[REDACTED:".length) &&
        source[offset + match.length] === "]"
      ) {
        return false;
      }
      if (isInsidePemBlock(source, offset, offset + match.length)) return false;
      const decoded = decodeHexCandidate(match);
      return decoded !== null && decodedHitsTier0(decoded);
    },
  },
  // Tier 0 fallback: high-entropy. Round-54: must be the LAST
  // pattern in the registry so it runs after all specific
  // patterns. Otherwise a base64-looking value that happens to
  // belong to a known provider (e.g. the 86-A `AccountKey=`
  // azure blob, or the body of a `LTAI...` Alibaba key) gets
  // reclassified as `entropy-string` before the specific
  // pattern has a chance to match. The `filter` enforces the
  // three Rust conditions: looks_like_token (mixed class), not
  // natural language, and not inside any PEM block. The PEM
  // skip mirrors the round-54 Rust change — public key bodies
  // are meant to be shared, and private key bodies are already
  // caught by `privateKey` as a single block.
  highEntropy: {
    category: "entropy-string",
    // `\b` replaced with explicit look-around matching the
    // entropy class (`[A-Za-z0-9+=_-]`). The Rust mirror's
    // post-filter uses the same predicate. JS `\b` has
    // ASCII-only `\w` semantics — no boundary between a
    // Chinese char and a letter/digit — so the explicit
    // look-around is required for Chinese-context
    // correctness.
    //
    // 2026-10-08(P2):字符类补 `_`/`-`(仍不加 `/`,不加 `.`)——
    // base64url 系 token(rk_live_ / whsec_ / Cloudflare / dckr_pat_
    // 等)含 `_`/`-`,旧类把它们切碎成 <20 字符碎片漏网。误伤面由
    // filter 里的 entropySpecialGuard 兜住:含 `-`/`_` 的命中要求
    // 三类字符多样性 + 含数字,并显式排除 canonical UUID(否则
    // `--long-flag` / snake_case 标识符 / 8-4-4-4-12 UUID 会被吞)。
    regex: /(?<![A-Za-z0-9+=_-])[A-Za-z0-9+=_-]{20,}(?![A-Za-z0-9+=_-])/,
    level: "strict",
    filter: (match, offset, source) => {
      if (!looksLikeToken(match)) return false;
      if (isLikelyNaturalLanguage(match)) return false;
      if (!entropySpecialGuard(match)) return false;
      // 2026-10-08(P2 连带修复):`[REDACTED:<category>]` placeholder 内的
      // 类别名(如 `private-key-truncated`,21 字符、base64_ratio≈0.905)
      // 在字符类扩到 `-`/`_` 后会自身命中 entropy,把 placeholder 二次吞掉
      // 成 `[REDACTED:[REDACTED:entropy-string]]`。命中串两侧恰是
      // placeholder 边界时跳过。镜像 Rust scrub_high_entropy 同款守卫。
      if (
        offset >= "[REDACTED:".length &&
        source.startsWith("[REDACTED:", offset - "[REDACTED:".length) &&
        source[offset + match.length] === "]"
      ) {
        return false;
      }
      if (isInsidePemBlock(source, offset, offset + match.length)) return false;
      return true;
    },
  },
};

// 2026-10-08(P2):entropy 字符类扩到 `_`/`-` 后的误伤守卫。只在命中
// 串含 `-`/`_` 时收紧(不含时行为与旧版一致):canonical UUID 显式放行;否则要求三类字符多样性
// (upper/lower/digit/special ≥3)且含数字 —— 杀掉
// `--long-flag-name`(lower+dash=2 类)与 snake_case 标识符
// (lower+`_`=2 类)误伤。镜像 Rust `entropy_special_guard`。
function entropySpecialGuard(s: string): boolean {
  if (!s.includes("-") && !s.includes("_")) return true;
  if (isCanonicalUuid(s)) return false;
  const hasUpper = /[A-Z]/.test(s);
  const hasLower = /[a-z]/.test(s);
  const hasDigit = /[0-9]/.test(s);
  const hasSpecial = /[^A-Za-z0-9]/.test(s);
  const classes = (hasUpper ? 1 : 0) + (hasLower ? 1 : 0) + (hasDigit ? 1 : 0) + (hasSpecial ? 1 : 0);
  return classes >= 3 && hasDigit;
}

// canonical UUID 形态:`8-4-4-4-12` 全 hex、固定位置 `-`。
// 镜像 Rust `is_canonical_uuid`。
function isCanonicalUuid(s: string): boolean {
  return /^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$/.test(s);
}

// ─── 2026-10-08:encoded-secret 解码重扫层的解码助手 ──────────────────────────
// 与 Rust `scrub.rs::decode_base64_candidate` / `decode_hex_candidate` /
// `decoded_hits_tier0` 逐字对齐(宽容度规则必须一致,否则同输入两侧不同类别)。

/**
 * 解码 base64 / base64url 候选 span。镜像 Rust `decode_base64_candidate`:
 * - 长度必须是 4 的倍数(canonical padding)—— Rust `general_purpose`
 *   STANDARD/URL_SAFE 默认 RequireCanonical,非 4 倍数必 Err;`atob` 对
 *   缺 padding 的 4k+2/4k+3 长度反而宽容,不显式卡齐会两侧漂移;
 * - span 含 `-`/`_` 按 base64url 解码(混含 `+`/`/` → URL_SAFE 必拒,
 *   两侧同规则返回 null);
 * - 非法字符 / atob throw → null(跳过该候选);
 * - 字节经 TextDecoder(fatal:false,默认 U+FFFD replacement)成串 ——
 *   与 Rust `String::from_utf8_lossy` 同义。
 */
export function decodeBase64Candidate(span: string): string | null {
  if (span.length % 4 !== 0) return null;
  const urlSafe = span.includes("-") || span.includes("_");
  if (urlSafe && (span.includes("+") || span.includes("/"))) return null;
  const std = urlSafe ? span.replace(/-/g, "+").replace(/_/g, "/") : span;
  try {
    const bin = atob(std);
    const bytes = Uint8Array.from(bin, (c) => c.charCodeAt(0));
    return new TextDecoder("utf-8", { fatal: false }).decode(bytes);
  } catch {
    return null;
  }
}

/**
 * 解码 hex 候选 span(调用方已保证偶数长度)。字节对解码 +
 * TextDecoder(fatal:false) —— 与 Rust `decode_hex_candidate`
 * (`from_utf8_lossy`)同义。
 */
export function decodeHexCandidate(span: string): string | null {
  if (span.length % 2 !== 0) return null;
  const bytes = new Uint8Array(span.length / 2);
  for (let i = 0; i < span.length; i += 2) {
    bytes[i / 2] = parseInt(span.slice(i, i + 2), 16);
  }
  return new TextDecoder("utf-8", { fatal: false }).decode(bytes);
}

/**
 * 解码结果是否命中 Tier-0 具体 secret 模式集。镜像 Rust
 * `decoded_hits_tier0`(复用 tier0_core 本身):跑全部 level="strict"
 * 条目 —— **排除** highEntropy 与 encodedSecret*(深度 1:解码结果不
 * 二次解码、也不过 entropy),文本被改动即命中。privateKey 的截断 PEM
 * 兜底(scrubTruncatedPemBlocks)与主循环同位执行。
 */
export function decodedHitsTier0(decoded: string): boolean {
  let out = decoded;
  for (const p of Object.values(PATTERN_REGISTRY)) {
    if (p.level !== "strict") continue;
    if (p.category === "entropy-string" || p.category === "encoded-secret") continue;
    if (p.scan) {
      if (applyScanRedactions(decoded, p).count > 0) return true;
      continue;
    }
    const flags = p.regex.flags.includes("g") ? p.regex.flags : p.regex.flags + "g";
    const re = new RegExp(p.regex.source, flags);
    out = out.replace(re, (match: string, ...rest: unknown[]) => {
      const offset = rest[rest.length - 2] as number;
      const source = rest[rest.length - 1] as string;
      if (p.filter && !p.filter(match, offset, source)) return match;
      return "\0REDACTED\0";
    });
    if (p.category === "private-key") {
      const t = scrubTruncatedPemBlocks(out);
      if (t.count > 0) out = t.text;
    }
  }
  return out !== decoded;
}

// 2026-10-08(P1):未闭合 PEM 块的 BEGIN/END marker(形态与 privateKey
// 正则的 BEGIN/END 部分逐字一致,去掉 body)。供 scrubTruncatedPemBlocks
// 配对计数用。
const PEM_PRIVATE_BEGIN_RE =
  /-----BEGIN ((?:RSA|OPENSSH|DSA|EC|ENCRYPTED|private key|PGP) )?PRIVATE KEY( BLOCK)?-----/g;
const PEM_PRIVATE_END_RE =
  /-----END ((?:RSA|OPENSSH|DSA|EC|ENCRYPTED|private key|PGP) )?PRIVATE KEY( BLOCK)?-----/g;

/**
 * 2026-10-08(P1):未闭合 PEM 块兜底(截断泄漏修复)。镜像 Rust
 * `scrub.rs::scrub_truncated_pem`(栈配对语义逐字对齐)。
 *
 * 背景:run_shell 先按 output_cap_bytes 截断、后 scrub(顺序不可颠倒),
 * 截断点切进 PEM body 时 END 丢失 → privateKey 整块失配,base64 body
 * 碎片漏出;terminal_read 反向(tail 留尾丢头),BEGIN 丢失、body +
 * END 残留。统一在 scrubText 内兜底,对所有调用方生效。
 *
 * - 未配对 BEGIN(尾截断)→ redact 从最早未配对 BEGIN 到文本尾;
 * - 未配对 END(头截断)→ redact 从文本头到该 END 末尾;
 * - 两者都存在且交叉 → 全文兜底为一个 placeholder。
 * 完整 PEM 块已由 privateKey 条目先整块替换,这里只看到截断残留。
 */
export function scrubTruncatedPemBlocks(text: string): { text: string; count: number } {
  const markers: { start: number; end: number; isBegin: boolean }[] = [];
  for (const [re, isBegin] of [
    [PEM_PRIVATE_BEGIN_RE, true],
    [PEM_PRIVATE_END_RE, false],
  ] as const) {
    re.lastIndex = 0;
    let m: RegExpExecArray | null;
    while ((m = re.exec(text)) !== null) {
      markers.push({ start: m.index, end: m.index + m[0].length, isBegin });
    }
  }
  if (markers.length === 0) return { text, count: 0 };
  markers.sort((a, b) => a.start - b.start);
  const stack: number[] = [];
  let headEnd: number | null = null;
  for (const mk of markers) {
    if (mk.isBegin) stack.push(mk.start);
    else if (stack.pop() === undefined) headEnd = headEnd === null ? mk.end : Math.max(headEnd, mk.end);
  }
  const tailBegin = stack.length > 0 ? stack[0] : null;
  if (headEnd === null && tailBegin === null) return { text, count: 0 };
  const placeholder = "[REDACTED:private-key-truncated]";
  if (headEnd !== null && tailBegin !== null) {
    if (headEnd < tailBegin) {
      return { text: placeholder + text.slice(headEnd, tailBegin) + placeholder, count: 2 };
    }
    return { text: placeholder, count: 2 };
  }
  if (headEnd !== null) return { text: placeholder + text.slice(headEnd), count: 1 };
  return { text: text.slice(0, tailBegin as number) + placeholder, count: 1 };
}

// Round-54: PEM block regex used by `highEntropy.filter` to skip
// already-classified spans. Public key bodies are intended to be
// shared; private key bodies are caught by `privateKey` as a single
// block redaction. Either way, the high-entropy fallback must not
// fire inside a PEM range.
const PEM_BLOCK_RE = /-----BEGIN\s+[A-Z][A-Z\s]*KEY(?:\s+BLOCK)?-----[\s\S]*?-----END\s+[A-Z][A-Z\s]*KEY(?:\s+BLOCK)?-----/g;

/**
 * Returns true if `[start, end)` is entirely contained in any
 * PEM block span in `source`. Used by the high-entropy filter
 * to skip already-handled ranges. Round-54 (2026-06-25).
 * Exported for direct unit tests of the line-432 dead branch.
 */
export function isInsidePemBlock(source: string, start: number, end: number): boolean {
  PEM_BLOCK_RE.lastIndex = 0;
  let m: RegExpExecArray | null;
  while ((m = PEM_BLOCK_RE.exec(source)) !== null) {
    if (start >= m.index && end <= m.index + m[0].length) return true;
    // PEM_BLOCK_RE 总是非零宽度(`-----BEGIN...` + body + `-----END...` 至少
    // 吃掉 BEGIN/END 两行),不需要 zero-width lastIndex++ 守卫。
  }
  return false;
}

/**
 * Mirrors Rust `is_obviously_fake_key` (used by `apiKey.filter`).
 * Drop matches whose value is a placeholder (xxx / *** / test /
 * example / changeme / null / undefined / etc.). Round-54.
 * Exported for direct unit tests of the placeholder-pattern branches.
 */
export function isObviouslyFakeKey(value: string): boolean {
  const fakePatterns = [
    "xxx", "***", "your_", "your-", "your_key", "your-api-key",
    "test", "example", "placeholder", "changeme",
    "redacted", "null", "none", "undefined",
  ];
  const lower = value.toLowerCase();
  return fakePatterns.some((p) => lower.includes(p));
}

/**
 * Extract the value segment of an `api_key=value` match.
 *
 * 注意:历史版本里这里有 `"..."` / `'...'` quote strip 分支,但因为
 * apiKey 正则的 `['"]?` 只会吃一个开引号不会吃闭引号,
 * 实际 match 里不会出现 paired quotes,所以 strip 分支死代码。
 * 删除让覆盖率更清晰(test 也覆盖不到)。
 *
 * Exported for direct unit tests of the no-separator defensive branch.
 */
export function extractValue(match: string): string {
  const idx = match.search(/[=:]/);
  if (idx < 0) return match;
  return match.slice(idx + 1).trim();
}

/** Mirrors Rust `looks_like_token`. */
/**
 * Mirrors Rust `looks_like_token`. Exported for unit tests — production
 * callers go through `scrubText`'s high-entropy pattern filter, which
 * only matches `[A-Za-z0-9+=]{20,}` so `hasSpecial` is always false on
 * the live path. Direct unit tests verify the special-char branch
 * (line 478) by passing strings the regex itself would reject.
 */
export function looksLikeToken(s: string): boolean {
  const hasUpper = /[A-Z]/.test(s);
  const hasLower = /[a-z]/.test(s);
  const hasDigit = /[0-9]/.test(s);
  const hasSpecial = /[^A-Za-z0-9]/.test(s);
  let classCount = 0;
  if (hasUpper) classCount++;
  if (hasLower) classCount++;
  if (hasDigit) classCount++;
  if (hasSpecial) classCount++;

  const base64Chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=";
  const base64Ratio =
    [...s].filter((c) => base64Chars.includes(c)).length / s.length;
  const pureLongDigit = s.length >= 20 && /^[0-9]+$/.test(s);

  // Round-54: require at least 2 unique chars for the
  // base64-ratio fast-path. A 5000-char run of `'a'` has
  // `base64Ratio == 1.0` but isn't actually high-entropy
  // (one character repeated is the lowest-entropy possible
  // string). Without this guard the high-entropy fallback
  // would redact a `paste 5000 'a's` as `[REDACTED:entropy-string]`,
  // shrinking the user input below the 32 KiB truncate cap and
  // silently breaking truncation. Mirrors the round-54 Rust
  // change in `crates/kaya-core/src/llm/scrub.rs::looks_like_token`.
  const uniqueChars = new Set(s).size;
  const hasCharDiversity = uniqueChars >= 2;

  return (
    classCount >= 2 || (base64Ratio > 0.9 && hasCharDiversity) || pureLongDigit
  );
}

/**
 * Mirrors Rust `is_likely_natural_language`. Exported for unit tests —
 * the high-entropy regex `[A-Za-z0-9+=]{20,}` excludes spaces/tabs,
 * so the live path never hits the `/[\s\t]/.test(s) return true` line.
 * Direct tests cover both branches: space-less strings go through
 * common-words check; spaced strings return early.
 */
export function isLikelyNaturalLanguage(s: string): boolean {
  if (/[\s\t]/.test(s)) return true;
  const commonWords = [
    "the", "and", "for", "are", "but", "not", "you", "all", "can",
    "her", "was", "one", "our", "out", "day", "get", "has", "him",
    "his", "how", "its", "may", "new", "now", "old", "see", "two",
    "way", "who", "boy", "did", "own", "say", "she", "too", "use",
    "this", "that", "with", "have", "from", "they", "will", "been",
    "more", "when", "your", "what", "each", "time",
  ];
  const lower = s.toLowerCase();
  const hits = commonWords.filter((w) => lower.includes(w)).length;
  return hits >= 2;
}

/** Luhn 校验 —— credit card 候选必须通过才视为真卡号 */
function isValidLuhn(digits: string): boolean {
  const d = digits.replace(/[\s-]/g, "");
  if (!/^\d+$/.test(d)) return false;
  let sum = 0;
  let alt = false;
  for (let i = d.length - 1; i >= 0; i--) {
    let n = Number(d[i]);
    if (alt) {
      n *= 2;
      if (n > 9) n -= 9;
    }
    sum += n;
    alt = !alt;
  }
  return sum % 10 === 0;
}

/**
 * GB 11643-1999 Chinese resident ID card checksum. Mirrors
 * `is_valid_cn_id` in `crates/kaya-core/src/llm/scrub.rs` byte-for-
 * byte so the audit-judge's deterministic replay sees the same
 * redaction category on both surfaces. Weights: 7,9,10,5,8,4,2,1,
 * 6,3,7,9,10,5,8,4,2. Check digit table indexed by `sum % 11`:
 * `["1","0","X","9","8","7","6","5","4","3","2"]`. Returns
 * `true` ONLY when the input is exactly 18 chars, the first 17 are
 * ASCII digits, the 18th is a digit or `X`/`x`, AND the computed
 * checksum matches (case-insensitive on the X branch).
 *
 * **Public utility** (exported as `isValidCnIdChecksum`): the
 * `idCn` pattern in `PATTERN_REGISTRY` no longer uses this as a
 * filter (round-58 privacy-first — typo'd / fake IDs must redact
 * even when the checksum fails), but the function is preserved
 * for callers that want to validate a specific candidate (e.g. an
 * admin tool that needs to know "is this a structurally valid ID
 * BEFORE we let it through" — different threat model from the
 * default-redact stance). Direct unit tests in
 * `scrubber.test.ts::isValidCnIdChecksum` lock the GB 11643-1999
 * algorithm so a future refactor that breaks the weights, table,
 * or X-branch fails loudly.
 */
export function isValidCnIdChecksum(s: string): boolean {
  if (s.length !== 18) return false;
  const weights = [7, 9, 10, 5, 8, 4, 2, 1, 6, 3, 7, 9, 10, 5, 8, 4, 2];
  const table = ["1", "0", "X", "9", "8", "7", "6", "5", "4", "3", "2"];
  // First 17 must be ASCII digits (code points 48..=57).
  for (let i = 0; i < 17; i++) {
    const c = s.charCodeAt(i);
    if (c < 48 || c > 57) return false;
  }
  // 18th must be digit or X/x (both cases accepted; canonical
  // form is uppercase but lowercase appears in legacy data).
  const last = s[17];
  if (!/[0-9Xx]/.test(last)) return false;
  let sum = 0;
  for (let i = 0; i < 17; i++) {
    sum += (s.charCodeAt(i) - 48) * weights[i];
  }
  // Case-insensitive compare so 'X' and 'x' both validate.
  return last.toUpperCase() === table[sum % 11];
}

export function scrubText(text: string, opts?: { level?: ScrubLevel }): ScrubResult {
  const level = opts?.level ?? "aggressive";
  const enabled = Object.values(PATTERN_REGISTRY).filter((p) => isLevelEnabled(p.level, level));

  let out = text;
  const counts = new Map<string, number>();

  for (const p of enabled) {
    if (p.scan) {
      // 线性扫描路径(见 PatternDef.scan):span 与同条目 regex 等价,
      // filter 按 span 应用(不静默绕过)。
      const applied = applyScanRedactions(out, p);
      if (applied.count > 0) {
        out = applied.text;
        counts.set(p.category, (counts.get(p.category) ?? 0) + applied.count);
      }
      continue;
    }
    const flags = p.regex.flags.includes("g") ? p.regex.flags : p.regex.flags + "g";
    const globalRegex = new RegExp(p.regex.source, flags);
    out = out.replace(globalRegex, (match: string, ...rest: unknown[]) => {
      // `replace` callback receives: match, ...captures, offset, source.
      const offset = rest[rest.length - 2] as number;
      const source = rest[rest.length - 1] as string;

      // env-var-secret 的 negative filter:跳过已被 redact 的占位符,
      // 避免 round-trip 时被 env-var-secret 二次吞掉
      // (例: key=AKIA... → [REDACTED:aws-access-key],然后 env-var-secret 看到
      //  key=[REDACTED:...] 觉得又是个 secret)
      if (p.category === "env-var-secret") {
        if (match.includes("[REDACTED:")) return match;
      }
      // credit-card Luhn validation
      if (p.category === "credit-card" && !isValidLuhn(match)) {
        return match;
      }
      // Round-54: optional per-pattern filter. Used by
      // highEntropy (PEM skip + looks_like_token + !natural_language)
      // and apiKey (fake-key skip).
      if (p.filter && !p.filter(match, offset, source)) {
        return match;
      }
      counts.set(p.category, (counts.get(p.category) ?? 0) + 1);
      return `[REDACTED:${p.category}]`;
    });

    // 2026-10-08(P1):未闭合 PEM 兜底,紧跟 privateKey(完整块已替换,
    // 剩余 marker 都是截断残留),且在 highEntropy 之前(否则 body 碎片
    // 先被 entropy 按行吃掉,类别与 Rust 侧漂移)。镜像 Rust
    // tier0_core 里 scrub_ssh_keys → scrub_truncated_pem 的顺序。
    if (p.category === "private-key") {
      const t = scrubTruncatedPemBlocks(out);
      if (t.count > 0) {
        out = t.text;
        counts.set("private-key-truncated", (counts.get("private-key-truncated") ?? 0) + t.count);
      }
    }
  }

  const redactions = Array.from(counts.entries())
    .map(([category, count]) => ({ category, count }))
    .sort((a, b) => a.category.localeCompare(b.category));

  return {
    text: out,
    redactions,
    hadRedactions: redactions.length > 0,
  };
}

function isLevelEnabled(pLevel: ScrubLevel, active: ScrubLevel): boolean {
  const order: Record<ScrubLevel, number> = { strict: 1, balanced: 2, aggressive: 3 };
  return order[pLevel] <= order[active];
}
