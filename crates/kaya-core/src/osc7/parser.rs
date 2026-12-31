//! Byte-level OSC 7 escape sequence scanner.
//!
//! OSC 7 (`\e]7;file://host<PATH>\a`) is the standard escape sequence
//! Terminal.app / iTerm2 use to track the shell's working directory.
//! zsh emits it from `precmd` and `chpwd_functions`. We scan raw PTY
//! bytes (not lossy-decoded Strings) so multi-byte UTF-8 sequences
//! don't interfere with the ASCII sentinel — same invariant as
//! `pty_tauri::find_subseq` (round-92).
//!
//! round-114 (P1-1): the previous implementation used `Vec<u8>` +
//! repeated `drain(..n)` to skip past consumed OSC 7 sequences. Each
//! `Vec::drain(..n)` is O(n) (memcpy the tail forward), so under
//! sustained high-rate chunks the per-chunk cost grew with residual
//! size. The new implementation uses `VecDeque<u8>` — `pop_front`
//! is O(1), and `extend` appends in amortized O(1) per element.
//! Net: zero-copy draining of the head when a complete sequence is
//! matched, and bounded trim cost on the cap path.
//!
//! round-115 note — DEAD PRODUCTION CODE / parity mirror:
//! This module has no production callers in the desktop app
//! (`src-tauri/`) or the CLI (`crates/kaya-cli/`). The live OSC 7
//! scanner is the JS `Osc7Scanner` (`src/lib/osc7Scanner.ts`), fed
//! from `shell:output` chunks by the frontend router. We keep the
//! Rust mirror compiled and tested for two reasons:
//!   1. **Parity lock-in** — the JS scanner is the live path; the
//!      Rust mirror's tests exercise edge cases (cross-chunk splits,
//!      percent-encoding, terminator variants) that the JS test suite
//!      covers equivalently. Both implementations must agree on the
//!      wire format because future tooling (e.g. a CLI replay tool)
//!      may consume the same `osc7::parser` API.
//!   2. **Future migration path** — if we ever move OSC 7 detection
//!      to the Rust side (emit `shell:osc7_path:{session_id, path}`
//!      from the dispatcher instead of frontend), this parser is
//!      ready and tested.
//!
//! Until either path is taken, expect `pub fn find_osc7_sentinel`
//! and friends to be unused in production. DO NOT remove this module
//! without first confirming (a) the JS parity tests still pass and
//! (b) no downstream tool re-introduces a Rust caller. The cargo
//! tests in `#[cfg(test)] mod tests` below are the regression guard.

use std::collections::VecDeque;

/// Locate `\x1b]7;` in a byte slice. Returns the offset of the `7`,
/// or None if absent.
pub fn find_osc7_sentinel(bytes: &[u8]) -> Option<usize> {
    find_subseq(bytes, b"\x1b]7;")
}

/// Locate the OSC 7 terminator (`\x07` BEL or `\x1b\\` ST) starting at
/// `from`. Returns the offset and byte length of the terminator, or None.
fn find_osc7_terminator(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    let n = bytes.len();
    let mut i = from;
    while i < n {
        if bytes[i] == 0x07 {
            return Some((i, 1)); // BEL: 1 byte
        }
        if bytes[i] == 0x1b && i + 1 < n && bytes[i + 1] == b'\\' {
            return Some((i, 2)); // ST: 2 bytes
        }
        i += 1;
    }
    None
}

/// Decode an OSC 7 payload (everything between `\e]7;` and the
/// terminator) into a (host, path) tuple. Path is URL-decoded.
pub fn parse_osc7_payload(payload: &[u8]) -> Option<(String, String)> {
    let s = std::str::from_utf8(payload).ok()?;
    let url = s.strip_prefix("file://")?;
    let (host, path) = match url.split_once('/') {
        Some((h, "")) => (h.to_string(), String::new()),
        Some((h, p)) => (h.to_string(), format!("/{}", p)),
        None => (url.to_string(), String::new()),
    };
    let decoded_path = normalize_osc7_path(percent_decode(&path));
    Some((host, decoded_path))
}

/// 2026-10-04(仓库 review P2-①):OSC 7 host 字段可信判定。
///
/// 背景:任何前台程序都能输出 `\e]7;file://fake-host/真实路径\a`
/// 伪造 tab 的 cwd(显示层欺骗 + 新 pane 继承目录被牵引;无代码执行
/// 面 —— 路径本身另有 set_tab_cwd 的存在性校验)。消费侧(Rust
/// `set_tab_cwd`)据此拒掉 host 不可信的更新。
///
/// 可信集合(大小写不敏感):
///   - 空 host(init.ps1 的 `file:///C:/...` 契约形式)
///   - `localhost` / `localhost.localdomain`
///   - 本机 hostname(`machine`,来自 gethostname —— zsh `$HOST` /
///     bash `$HOSTNAME` 与 init.ps1 都源于它);双方各取首段(`.` 前)
///     互容,吸收 `foo` vs `foo.local` 的形态差。
/// `machine` 取不到(None)时只放空 host / localhost:宁可在 hostname
/// 探测失败的机器上退回「只信空 host」,也不放开任意 host。
pub fn osc7_host_acceptable(host: &str, machine: Option<&str>) -> bool {
    let h = host.trim().to_ascii_lowercase();
    if h.is_empty() || h == "localhost" || h == "localhost.localdomain" {
        return true;
    }
    let Some(m) = machine else { return false };
    let m = m.trim().to_ascii_lowercase();
    if m.is_empty() {
        return false;
    }
    if h == m {
        return true;
    }
    // 短名互容:hostname 与 OSC 7 host 一个带域后缀一个不带时放行。
    let h_short = h.split('.').next().unwrap_or(&h);
    let m_short = m.split('.').next().unwrap_or(&m);
    !h_short.is_empty() && h_short == m_short
}

/// 本机 hostname(进程级缓存;gethostname 是幂等查询)。
/// unix 走 libc::gethostname(kaya-core 既有依赖);Windows 走 sysinfo
/// (Windows-only 依赖,前台 agent 识别同用)—— 与 zsh `$HOST` /
/// bash `$HOSTNAME` 同源,OSC 7 发射端的 host 字段因此可比。
///
/// 缓存可自愈(2026-10-04,独立评审 I4):hostname 会随网络切换 /
/// DHCP 漂移(实测开发机就是 DHCP 指派);`refresh_machine_hostname`
/// 供调用方在缓存值判定不可信时重读一次并更新缓存,避免「换网络后
/// cwd 跟踪被误拒到重启」。
pub fn machine_hostname() -> Option<String> {
    if let Ok(g) = HOSTNAME.read() {
        if let Some(cached) = g.clone() {
            return cached;
        }
    }
    refresh_machine_hostname()
}

/// 绕过缓存重读 gethostname 并更新缓存(见 `machine_hostname` 的
/// I4 自愈说明)。
pub fn refresh_machine_hostname() -> Option<String> {
    let fresh = hostname_impl();
    if let Ok(mut g) = HOSTNAME.write() {
        *g = Some(fresh.clone());
    }
    fresh
}

/// 外层 None = 尚未探测;Some(None) = 探测过但失败。
static HOSTNAME: std::sync::RwLock<Option<Option<String>>> = std::sync::RwLock::new(None);

#[cfg(unix)]
fn hostname_impl() -> Option<String> {
    let mut buf = [0u8; 256];
    // gethostname(2):成功返回 0,buf 写入 NUL 结尾的 hostname。
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let s = String::from_utf8_lossy(&buf[..len]).into_owned();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

#[cfg(windows)]
fn hostname_impl() -> Option<String> {
    sysinfo::System::host_name()
}

/// Windows 移植 Phase 2(2026-08-24):OSC 7 路径的平台归一,percent
/// decode 之后应用。规则(与 `src/lib/osc7Scanner.ts` 的同名逻辑
/// 逐条镜像,两侧测试用例一致):
///
///   1. `//` 开头(UNC,如 `file:////server/share` 解析出的
///      `//server/share`)一律拒 —— 返回空串,scanner 的
///      `!path.is_empty()` 闸自然忽略。与 trusted-root 的 UNC deny
///      对齐(见 policy.rs `is_path_in_trusted_root_for` 规则 3);
///      kaya 的 init.ps1 发射端也跳过 UNC,这里是解析侧双保险。
///   2. `/X:` 或 `/X:/...` 形态(X 为 ASCII 字母)→ 剥掉前导 `/`,
///      还原 Windows 盘符路径 `X:/...`。这是 init.ps1 发射的
///      `file:///C:/foo` 契约形式。Unix 绝对路径(`/Users/x`)
///      不可能命中此形态(`/` 后第二字符不是 `:`),行为不变;
///      macOS 上字面名为 `/C:/foo` 的目录会被误判为盘符路径 —
///      已知取舍,发生概率可忽略。
///   3. 其他原样返回。
fn normalize_osc7_path(path: String) -> String {
    if path.starts_with("//") {
        return String::new();
    }
    let b = path.as_bytes();
    if b.len() >= 3
        && b[0] == b'/'
        && b[1].is_ascii_alphabetic()
        && b[2] == b':'
        && (b.len() == 3 || b[3] == b'/')
    {
        return path[1..].to_string();
    }
    path
}

/// Percent-decode a URL-encoded path. Handles `%XX` hex pairs and
/// passes through everything else verbatim.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Byte-slice equivalent of `str::find`. Returns the offset of the
/// first occurrence of `needle` in `haystack`, or None if not present.
fn find_subseq(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// State for scanning PTY bytes for OSC 7 across chunk boundaries.
/// Use `feed(&[u8])` to push bytes; `take_last_path()` returns the
/// most recent decoded path since the last call.
#[derive(Default)]
pub struct Osc7Scanner {
    /// Bytes since the last incomplete sentinel. Cleared once the
    /// terminator is found OR a new sentinel arrives.
    ///
    /// round-114 (P1-1): switched from `Vec<u8>` to `VecDeque<u8>` so
    /// we can drop the head in O(1) when a complete OSC 7 sequence
    /// is consumed (pre-P1-1: `Vec::drain(..n)` was O(n) — memcpy
    /// the tail forward on every matched sequence).
    residual: VecDeque<u8>,
    /// Most recent successfully decoded path. None until a complete
    /// sequence has been seen.
    last_path: Option<String>,
}

impl Osc7Scanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk of PTY bytes. Updates `last_path` if a complete
    /// OSC 7 sequence is found.
    pub fn feed(&mut self, chunk: &[u8]) {
        self.residual.extend(chunk.iter().copied());
        // Round-111 review C2: bound the residual buffer so an
        // unterminated `\x1b]7;...` sequence cannot grow it without
        // limit. Real OSC 7 payloads are < 8 KiB (typical Unix cwd
        // paths); use 64 KiB as a hard ceiling.
        //
        // round-114 (P1-1): VecDeque::pop_front is O(1), so dropping
        // the oldest bytes past the cap doesn't touch the tail.
        const MAX_RESIDUAL: usize = 64 * 1024;
        while self.residual.len() > MAX_RESIDUAL {
            self.residual.pop_front();
        }
        // Length of the OSC 7 sentinel `\x1b]7;`. After the prefix
        // is drained (below), the sentinel sits at residual offset 0
        // and the payload starts at this constant offset.
        const SENTINEL_LEN: usize = 4;
        loop {
            // round-114 (P1-1) wrap-around correctness: coalesce the
            // deque into one contiguous slice BEFORE scanning.
            // VecDeque's internal buffer is circular; after enough
            // `pop_front`s the head can be ahead of the tail in the
            // underlying storage, splitting the live bytes across two
            // physical ranges that `as_slices` returns as
            // `(front, back)`. Without `make_contiguous`, scanning
            // `.0` alone would miss any sentinel sitting in `.1` —
            // the exact bug round-114 introduced by switching from
            // `Vec<u8>` (always contiguous) to `VecDeque<u8>`.
            //
            // Cost: one O(len) memcpy when the deque is already
            // contiguous in its storage (the common case — a no-op
            // memcpy in practice). Pay it once per iteration rather
            // than only after a sentinel is found (the pre-fix
            // order), which was too late to rescue the search.
            self.residual.make_contiguous();
            let buf: &[u8] = self.residual.as_slices().0;
            let Some(sentinel_pos) = find_osc7_sentinel(buf) else {
                // The sentinel is 4 bytes; keep last 3 so a future chunk's
                // first byte can complete the pattern.
                while self.residual.len() > 3 {
                    self.residual.pop_front();
                }
                return;
            };
            // IMPORTANT (round-114 parity with pre-P1-1): drain the
            // PREFIX (bytes before the sentinel) first. Once the
            // prefix is gone, the sentinel sits at residual offset 0
            // and the payload starts at the constant offset 4.
            //
            // We do NOT yet pop the sentinel itself — if the
            // terminator search returns None (the sequence is split
            // across chunks), we return with the sentinel preserved
            // so a subsequent feed can complete the match. This
            // mirrors the pre-P1-1 `Vec::drain(..sentinel_pos)`
            // followed by a `return` on no-terminator.
            //
            // After these pop_front's the deque may again be in a
            // wrapped state; the loop will re-coalesce via
            // make_contiguous() on its next iteration.
            for _ in 0..sentinel_pos {
                self.residual.pop_front();
            }
            // Re-coalesce after the prefix drain so the next
            // iteration's sentinel search sees the full live region
            // in a single slice. Cheaper than scanning two slices.
            self.residual.make_contiguous();
            let buf: &[u8] = self.residual.as_slices().0;
            // If buf is shorter than the sentinel itself, wait for
            // more chunks (sentinel was at the very tail of the
            // previous feed).
            if buf.len() < SENTINEL_LEN {
                return;
            }
            let term = find_osc7_terminator(buf, SENTINEL_LEN);
            let Some((term_pos, term_len)) = term else {
                return;
            };
            // We have a complete sequence: payload is buf[4..term_pos],
            // and `term_pos + term_len` is the absolute drop count.
            let payload = &buf[SENTINEL_LEN..term_pos];
            let parsed = parse_osc7_payload(payload);
            let drop_count = term_pos + term_len;
            for _ in 0..drop_count {
                self.residual.pop_front();
            }
            if let Some((_host, path)) = parsed {
                if !path.is_empty() {
                    self.last_path = Some(path);
                }
            }
        }
    }

    /// Returns the most recent decoded path since the last call to
    /// `take_last_path()`, then resets the cached value.
    pub fn take_last_path(&mut self) -> Option<String> {
        self.last_path.take()
    }

    /// Returns the most recent decoded path without consuming it.
    pub fn last_path(&self) -> Option<&str> {
        self.last_path.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_osc7_sentinel_returns_offset_when_present() {
        let bytes = b"hello\x1b]7;file://host/foo\x07world";
        assert_eq!(find_osc7_sentinel(bytes), Some(5));
    }

    #[test]
    fn find_osc7_sentinel_returns_none_when_absent() {
        let bytes = b"hello world";
        assert_eq!(find_osc7_sentinel(bytes), None);
    }

    #[test]
    fn find_osc7_sentinel_handles_empty_input() {
        assert_eq!(find_osc7_sentinel(b""), None);
    }

    #[test]
    fn parse_osc7_payload_extracts_path() {
        let payload = b"file://host/Users/me/projects";
        let (host, path) = parse_osc7_payload(payload).unwrap();
        assert_eq!(host, "host");
        assert_eq!(path, "/Users/me/projects");
    }

    #[test]
    fn parse_osc7_payload_decodes_percent_encoded_chars() {
        let payload = b"file://host/Users/me/My%20Projects";
        let (_host, path) = parse_osc7_payload(payload).unwrap();
        assert_eq!(path, "/Users/me/My Projects");
    }

    #[test]
    fn parse_osc7_payload_handles_unicode_path() {
        let payload = b"file://host/%E4%B8%AD%E6%96%87";
        let (_host, path) = parse_osc7_payload(payload).unwrap();
        assert_eq!(path, "/中文");
    }

    #[test]
    fn parse_osc7_payload_returns_none_when_no_file_prefix() {
        let payload = b"http://host/foo";
        assert!(parse_osc7_payload(payload).is_none());
    }

    // ── Windows 移植 Phase 2(2026-08-24):盘符 / UNC 形态 ──
    // 与 src/lib/osc7Scanner.test.ts 的同名用例逐条镜像。

    #[test]
    fn parse_osc7_payload_windows_drive_letter_strips_leading_slash() {
        // init.ps1 发射的契约形式 `file:///C:/foo` → `C:/foo`。
        let payload = b"file:///C:/Users/me/projects";
        let (host, path) = parse_osc7_payload(payload).unwrap();
        assert_eq!(host, "");
        assert_eq!(path, "C:/Users/me/projects");
    }

    // ── 2026-10-04(P2-①):OSC 7 host 可信判定 ──

    #[test]
    fn osc7_host_acceptable_matrix() {
        // 空 host(init.ps1 契约)与 localhost 恒可信,无需 machine。
        for h in ["", "localhost", "LOCALHOST", "localhost.localdomain"] {
            assert!(osc7_host_acceptable(h, None), "host {h:?} must pass");
        }
        // 本机 hostname:精确 / 大小写 / 短名互容(双方各取首段)。
        for (h, m) in [
            ("jacks-mac", "jacks-mac"),
            ("Jacks-Mac", "jacks-mac"),
            ("jacks-mac.local", "jacks-mac"),
            ("jacks-mac", "jacks-mac.local"),
            ("jacks-mac.lan", "jacks-mac.local"),
        ] {
            assert!(
                osc7_host_acceptable(h, Some(m)),
                "host {h:?} vs machine {m:?} must pass"
            );
        }
        // 伪造 host 一律拒;machine 探测失败(None)时非空非 localhost 全拒。
        assert!(!osc7_host_acceptable("evil.com", Some("jacks-mac")));
        assert!(!osc7_host_acceptable("evil.com", None));
        assert!(!osc7_host_acceptable("jacks-mac2", Some("jacks-mac")));
        assert!(!osc7_host_acceptable("host", Some("")));
    }

    /// I4(2026-10-04):缓存自愈 —— 稳定机器上 refresh 与缓存读一致;
    /// 真实 hostname 必须被接受(gethostname 与 zsh $HOST 同源)。
    #[test]
    fn machine_hostname_refresh_consistent_and_accepted() {
        let cached = machine_hostname();
        let fresh = refresh_machine_hostname();
        assert_eq!(cached, fresh, "refresh must converge with the cache");
        if let Some(h) = cached {
            assert!(osc7_host_acceptable(&h, Some(&h)));
        }
    }

    #[test]
    fn parse_osc7_payload_windows_drive_letter_decodes_percent_encoding() {
        // 空格 → %20;盘符段不编码,路径段按 EscapeDataString 编码。
        let payload = b"file:///D:/My%20Projects/%E4%B8%AD%E6%96%87";
        let (_host, path) = parse_osc7_payload(payload).unwrap();
        assert_eq!(path, "D:/My Projects/中文");
    }

    #[test]
    fn parse_osc7_payload_windows_drive_root_only() {
        let payload = b"file:///C:";
        let (_host, path) = parse_osc7_payload(payload).unwrap();
        assert_eq!(path, "C:");
        let payload = b"file:///C:/";
        let (_host, path) = parse_osc7_payload(payload).unwrap();
        assert_eq!(path, "C:/");
    }

    #[test]
    fn parse_osc7_payload_unc_path_is_rejected() {
        // UNC(\\server\share → 归一后 //server/share)一律拒,与
        // trusted-root 的 UNC deny 对齐。scanner 侧空 path 被忽略。
        let payload = b"file:////server/share";
        let (_host, path) = parse_osc7_payload(payload).unwrap();
        assert_eq!(path, "");
    }

    #[test]
    fn parse_osc7_payload_unix_absolute_path_unchanged() {
        // 零回归锁定:Unix 绝对路径不受盘符规则影响。
        let payload = b"file://macbook/Users/me/projects";
        let (host, path) = parse_osc7_payload(payload).unwrap();
        assert_eq!(host, "macbook");
        assert_eq!(path, "/Users/me/projects");
    }

    #[test]
    fn osc7_scanner_decodes_complete_sequence_in_one_chunk() {
        let mut s = Osc7Scanner::new();
        s.feed(b"\x1b]7;file://host/foo\x07");
        assert_eq!(s.take_last_path(), Some("/foo".to_string()));
        assert_eq!(s.take_last_path(), None);
    }

    #[test]
    fn osc7_scanner_handles_split_sentinel_across_chunks() {
        let mut s = Osc7Scanner::new();
        s.feed(b"\x1b");
        assert_eq!(s.take_last_path(), None);
        s.feed(b"]7;file://host/foo\x07");
        assert_eq!(s.take_last_path(), Some("/foo".to_string()));
    }

    #[test]
    fn osc7_scanner_handles_3byte_partial_sentinel_across_chunks() {
        let mut s = Osc7Scanner::new();
        s.feed(b"\x1b]7"); // 3-byte partial prefix of the 4-byte sentinel
        assert_eq!(s.take_last_path(), None);
        s.feed(b";file://host/foo\x07");
        assert_eq!(s.take_last_path(), Some("/foo".to_string()));
    }

    #[test]
    fn osc7_scanner_handles_split_payload_across_chunks() {
        let mut s = Osc7Scanner::new();
        s.feed(b"\x1b]7;file://host/Use");
        assert_eq!(s.take_last_path(), None);
        s.feed(b"rs/me/foo\x07");
        assert_eq!(s.take_last_path(), Some("/Users/me/foo".to_string()));
    }

    #[test]
    fn osc7_scanner_keeps_last_path_when_multiple_in_one_chunk() {
        let mut s = Osc7Scanner::new();
        s.feed(b"\x1b]7;file://host/first\x07middle\x1b]7;file://host/second\x07");
        assert_eq!(s.take_last_path(), Some("/second".to_string()));
    }

    #[test]
    fn osc7_scanner_discards_incomplete_on_new_sentinel() {
        let mut s = Osc7Scanner::new();
        s.feed(b"\x1b]7;file://host/inc");
        s.feed(b"omplete\x07more\x1b]7;file://host/done\x07");
        assert_eq!(s.take_last_path(), Some("/done".to_string()));
    }

    #[test]
    fn osc7_scanner_handles_st_terminator() {
        let mut s = Osc7Scanner::new();
        s.feed(b"\x1b]7;file://host/foo\x1b\\");
        assert_eq!(s.take_last_path(), Some("/foo".to_string()));
    }

    #[test]
    fn osc7_scanner_st_terminator_does_not_leak_backslash_in_residual() {
        let mut s = Osc7Scanner::new();
        s.feed(b"\x1b]7;file://host/foo\x1b\\");
        assert_eq!(s.take_last_path(), Some("/foo".to_string()));
        // round-114 review fix: restore the residual-empty assertion that
        // the P1-1 Vec→VecDeque refactor accidentally removed (the test
        // accesses the private `residual` field directly from the same
        // `mod tests`; VecDeque has `is_empty()`, so the original
        // invariant is still expressible). The VecDeque pop_front loop
        // must drain everything past `term_pos + term_len` so the next
        // chunk's sentinel search starts from a clean state.
        assert!(s.residual.is_empty());

        // Feed a normal sequence — the residual must not contain the
        // stray backslash from the previous ST terminator.
        s.feed(b"after\x1b]7;file://host/bar\x07");
        assert_eq!(s.take_last_path(), Some("/bar".to_string()));
    }

    #[test]
    fn osc7_scanner_does_not_match_osc0_or_osc2_sentinels() {
        let mut s = Osc7Scanner::new();
        s.feed(b"\x1b]0;hello\x07");
        assert_eq!(s.take_last_path(), None);
        s.feed(b"\x1b]2;hello\x07");
        assert_eq!(s.take_last_path(), None);
    }

    #[test]
    fn osc7_scanner_ignores_empty_path() {
        let mut s = Osc7Scanner::new();
        s.feed(b"\x1b]7;file://host/\x07");
        assert_eq!(s.take_last_path(), None);
    }

    #[test]
    fn osc7_scanner_handles_chunk_with_only_partial_sentinel_at_end() {
        let mut s = Osc7Scanner::new();
        s.feed(b"some text \x1b]");
        assert_eq!(s.take_last_path(), None);
        s.feed(b"7;file://host/foo\x07");
        assert_eq!(s.take_last_path(), Some("/foo".to_string()));
    }

    // round-114 (P1-1) wrap-around regression guard: a previous
    // OSC 7 sequence drained via `pop_front` advances the deque's
    // head, and a subsequent `feed()` whose bytes push the tail
    // past the underlying-buffer end leaves the deque in a wrapped
    // state (head + len > cap). `as_slices()` then returns two
    // physical slices; the pre-fix code scanned only `.0` and
    // missed sentinels in `.1`. This test reproduces the wrap by
    // exhausting the deque past a few internal reallocations, then
    // verifying that the OSC 7 in the wrapped tail is still
    // decoded. The scanner's default VecDeque cap grows
    // geometrically during `extend`; we trigger wrap by feeding
    // enough bytes to force multiple grow cycles, then draining
    // enough sequences to advance head well past the original
    // allocation.
    #[test]
    fn osc7_scanner_decodes_sentinel_in_wrapped_tail() {
        let mut s = Osc7Scanner::new();
        // Phase 1: feed + drain a large chunk so the deque grows.
        // VecDeque grows by doubling; we feed a 4 KiB blob with no
        // OSC 7, then a sequence to drain the head.
        let big: Vec<u8> = (0..4096).map(|i| (i % 250 + 1) as u8).collect();
        s.feed(&big);
        s.feed(b"\x1b]7;file://host/prime\x07");
        assert_eq!(s.take_last_path(), Some("/prime".to_string()));

        // Phase 2: feed another large chunk whose bytes wrap past
        // the internal buffer end. The OSC 7 sentinel is at the
        // tail of this second chunk; before the round-114 fix the
        // scan would miss it because the deque is in a wrapped
        // state at function entry.
        let mut second: Vec<u8> = (0..8192).map(|i| (i % 250 + 1) as u8).collect();
        second.extend_from_slice(b"\x1b]7;file://host/wrapped\x07");
        s.feed(&second);
        assert_eq!(
            s.take_last_path(),
            Some("/wrapped".to_string()),
            "OSC 7 in wrapped tail was lost — make_contiguous() must run before the sentinel search"
        );
    }
}
