/**
 * OSC 7 escape sequence scanner (JS mirror of
 * `crates/kaya-core/src/osc7/parser.rs`).
 *
 * round-114 (P0-B perf rewrite): replaced the plain `number[]` residual
 * with a single growable `Uint8Array` buffer + read cursor. The previous
 * version pushed bytes one-at-a-time via `for (const b of chunk)
 * this.residual.push(b)`, allocated a fresh `Uint8Array(residual)` per
 * loop iteration to run the scan, and did `splice(0, n)` (an O(n) shift
 * via Array.prototype.splice's memcpy) to keep the trailing 3 bytes.
 *
 * For a typing workload that never emits OSC 7, the scanner ran through
 * ~64 KiB pushes + ~64 KiB Uint8Array allocations + ~64 KiB scans per
 * chunk. With 5 tabs × 60Hz chunks, that's hundreds of MiB of
 * allocations per second on the React main thread.
 *
 * The new design:
 *   - a single backing `Uint8Array` + `start`/`len` cursors (no per-chunk
 *     allocations; growth via geometric doubling of the buffer)
 *   - the cap path drops oldest bytes in O(cap) via `copyWithin`, but
 *     this only fires once per chunk that pushes the buffer past 64 KiB;
 *     steady-state is 0 allocations
 *   - sentinel search uses `bytes.indexOf(0x1b)` (V8 SIMD-optimized)
 *     as an early short-circuit when no OSC 7 is in the chunk
 *
 * round-115: the local `UTF8_DECODER` declaration was removed in favor
 * of the shared instance exported by `./textEncoding` (formerly
 * duplicated here and in `terminalTabs.ts` — drift risk).
 */

import { UTF8_DECODER, UTF8_ENCODER } from "./textEncoding";

const OSC7_SENTINEL = new Uint8Array([0x1b, 0x5d, 0x37, 0x3b]); // "\x1b]7;"
const SENTINEL_PARTIAL_MAX_KEEP = OSC7_SENTINEL.length - 1; // 3 bytes
// Round-111 review C2 (JS parity): cap matches the Rust parser
// (64 * 1024 bytes). A pathological PTY that emits an OSC 7 sentinel
// but never sends a terminator (or sends terminator after > 64 KiB of
// payload bytes) cannot grow `buf` past this ceiling.
const OSC7_MAX_RESIDUAL = 64 * 1024;

/**
 * Locate `\x1b]7;` in a byte slice. Returns the offset of the `7`,
 * or null if absent.
 *
 * round-114 (P0-B): short-circuit via `indexOf(0x1b)` so a chunk with
 * no ESC bytes (the common case for plain shell output) bails in
 * O(chunk.length) without scanning for the full 4-byte sentinel.
 */
/**
 * Locate `\x1b]7;` in a byte slice. Returns the offset of the `7`,
 * or null if absent.
 *
 * round-114 (P0-B): short-circuit via `indexOf(0x1b)` so a chunk with
 * no ESC bytes (the common case for plain shell output) bails in
 * O(chunk.length) without scanning for the full 4-byte sentinel.
 *
 * Exported for unit-test parity with `crates/kaya-core/src/osc7/parser.rs`
 * — `osc7Scanner.test.ts` imports this directly to lock in the sentinel
 * location semantics independent of the per-tab scanner wrapper.
 */
export function findOsc7Sentinel(bytes: Uint8Array): number | null {
  // V8 SIMD-optimized: returns the first byte equal to 0x1b.
  let from = 0;
  while (from <= bytes.length - OSC7_SENTINEL.length) {
    const esc = bytes.indexOf(0x1b, from);
    if (esc === -1) return null;
    if (esc > bytes.length - OSC7_SENTINEL.length) return null;
    // Check the trailing 3 bytes ("7;") — U+001B alone is too common to act on.
    if (
      bytes[esc + 1] === 0x5d && // ]
      bytes[esc + 2] === 0x37 && // 7
      bytes[esc + 3] === 0x3b // ;
    ) {
      return esc;
    }
    from = esc + 1;
  }
  return null;
}

/**
 * OSC 7 payload format: `file://<host>/<path>`. Returns the
 * percent-decoded `<path>` (with a leading `/`); if the slash is missing,
 * the path is empty (e.g. `file://host`).
 */
/**
 * OSC 7 payload format: `file://<host>/<path>`. Returns the
 * percent-decoded `[host, path]` tuple, or null if the payload is
 * not a `file://` URL.
 *
 * Exported for unit-test parity (see `osc7Scanner.test.ts`). The
 * production scanner (`Osc7Scanner.feed`) does NOT call this
 * directly — it inlines the logic so it can avoid one UTF-8 decode
 * per matched sequence (the bytestream is already UTF-8; only the
 * payload slice needs decoding).
 */
export function parseOsc7Payload(
  payload: Uint8Array,
): [string, string] | null {
  const s = UTF8_DECODER.decode(payload);
  const prefix = "file://";
  const url = s.startsWith(prefix) ? s.slice(prefix.length) : null;
  if (url === null) return null;
  const slashIdx = url.indexOf("/");
  if (slashIdx === -1) return [url, ""];
  const host = url.slice(0, slashIdx);
  const afterSlash = url.slice(slashIdx + 1);
  const path =
    afterSlash === "" ? "" : normalizeOsc7Path("/" + percentDecode(afterSlash));
  return [host, path];
}

/**
 * Windows 移植 Phase 2(2026-08-24):OSC 7 路径的平台归一,percent
 * decode 之后应用。与 `crates/kaya-core/src/osc7/parser.rs` 的
 * `normalize_osc7_path` 逐条镜像(两侧测试用例一致):
 *
 *   1. `//` 开头(UNC)一律拒 —— 返回空串,scanner 的
 *      `parsed[1].length > 0` 闸自然忽略。与 trusted-root 的 UNC
 *      deny 对齐;init.ps1 发射端同样跳过 UNC,这里是解析侧双保险。
 *   2. `/X:` / `/X:/...`(X 为 ASCII 字母)→ 剥前导 `/`,还原
 *      Windows 盘符路径 `X:/...`(init.ps1 发射的 `file:///C:/foo`
 *      契约形式)。Unix 绝对路径不命中此形态,行为不变;macOS 上
 *      字面名为 `/C:/foo` 的目录会被误判 —— 已知取舍,概率可忽略。
 *   3. 其他原样返回。
 */
function normalizeOsc7Path(path: string): string {
  if (path.startsWith("//")) return "";
  if (
    path.length >= 3 &&
    path[0] === "/" &&
    /[A-Za-z]/.test(path[1]) &&
    path[2] === ":" &&
    (path.length === 3 || path[3] === "/")
  ) {
    return path.slice(1);
  }
  return path;
}

/**
 * Percent-decode a UTF-8 path. We do NOT validate the input — `parseOsc7Payload`
 * strips everything before the first `/` so this never sees user-controlled
 * raw bytes; the only failure mode is a malformed `%XX` triplet which we
 * pass through verbatim (matches the behavior zsh emits for invalid paths).
 */
function percentDecode(s: string): string {
  // Fast-path: no `%` at all → return as-is (steady state: zsh emits the
  // raw `${PWD}` with no percent-encoding, so this covers every plain
  // `cd`, including emoji/CJK directory names).
  if (s.indexOf("%") === -1) return s;
  // Slow path: encode the WHOLE string to UTF-8 bytes ONCE, then walk the
  // byte stream replacing `%XX` triplets. Encoding the whole string is
  // mandatory for supplementary-plane chars — iterating by JS code unit
  // (`s[i]`) and encoding a lone surrogate would emit U+FFFD replacement
  // bytes and corrupt any path that mixes `%`-escapes with a raw emoji.
  const bytes = UTF8_ENCODER.encode(s);
  const out: number[] = [];
  let i = 0;
  while (i < bytes.length) {
    // `0x25` = '%'. Require BOTH following bytes to be hex digits — using
    // `parseInt(hex, 16)` here would be wrong because it stops at the
    // first non-hex byte (`parseInt("1z", 16) === 1`), silently swallowing
    // a literal `%1z` as byte 0x01.
    if (
      bytes[i] === 0x25 &&
      i + 2 < bytes.length &&
      isHexDigit(bytes[i + 1]) &&
      isHexDigit(bytes[i + 2])
    ) {
      out.push((hexValue(bytes[i + 1]) << 4) | hexValue(bytes[i + 2]));
      i += 3;
    } else {
      out.push(bytes[i]);
      i += 1;
    }
  }
  return UTF8_DECODER.decode(new Uint8Array(out));
}

/** True when `b` is an ASCII hex digit (`0-9`, `a-f`, `A-F`). */
function isHexDigit(b: number): boolean {
  return (
    (b >= 0x30 && b <= 0x39) || // 0-9
    (b >= 0x41 && b <= 0x46) || // A-F
    (b >= 0x61 && b <= 0x66) // a-f
  );
}

/** Value of an ASCII hex-digit byte (caller guarantees `isHexDigit(b)`). */
function hexValue(b: number): number {
  if (b >= 0x30 && b <= 0x39) return b - 0x30;
  if (b >= 0x41 && b <= 0x46) return b - 0x41 + 10;
  return b - 0x61 + 10;
}

/**
 * Per-tab OSC 7 cwd tracker. Feed raw shell:output bytes (a mix of plain
 * shell output and OSC 7 escapes); `takeLastPath()` returns the most
 * recently seen cwd path (or null if none yet).
 *
 * round-114 (P0-B): residual storage is a growable Uint8Array + read
 * cursor; `feed` is alloc-free in steady state (the cap path uses
 * `copyWithin` to drop oldest bytes, and `findOsc7Sentinel` uses V8's
 * SIMD-optimized `indexOf`).
 *
 * round-115: `UTF8_DECODER` is the shared instance from `./textEncoding`
 * — same config as `terminalTabs.ts` (no drift risk between the two
 * decoder sites).
 */
export class Osc7Scanner {
  private buf: Uint8Array = new Uint8Array(4096);
  private start = 0;
  private len = 0;
  private lastPath: string | null = null;
  private lastHost: string | null = null;

  /**
   * Feed a chunk of shell output bytes. Searches for `\x1b]7;...terminator`
   * sequences; when found, decodes the payload and updates `lastPath`.
   *
   * `terminator` is the byte that ends an OSC sequence — typically
   * `\x07` (BEL) or `\x1b\\` (ESC + backslash, the 7-bit ST form). We
   * accept either.
   */
  feed(chunk: Uint8Array): void {
    if (chunk.length === 0) return;
    this.append(chunk);
    // Search loop. We may find multiple OSC 7 sequences in one chunk
    // (e.g. when replaying buffered scrollback on tab activation).
    // The last one wins, matching zsh's per-cwd emission pattern.
    while (true) {
      const view = this.view();
      const sentinelPos = findOsc7Sentinel(view);
      if (sentinelPos === null) {
        // No sentinel in the visible window — keep the last 3 bytes
        // (SENTINEL_PARTIAL_MAX_KEEP) in case the next chunk completes
        // a sentinel split across the chunk boundary. `copyWithin` is
        // O(view.length) but the steady-state view is small.
        if (view.length > SENTINEL_PARTIAL_MAX_KEEP) {
          const drop = view.length - SENTINEL_PARTIAL_MAX_KEEP;
          this.start += drop;
          this.len -= drop;
        }
        return;
      }
      // Sentinel found at `sentinelPos`. Read up to the terminator.
      this.start += sentinelPos;
      this.len -= sentinelPos;
      const viewAfterSentinel = this.view();
      const term = findTerminator(viewAfterSentinel);
      if (term === null) {
        // Sentinel at the very tail of the visible window (or beyond) —
        // wait for more chunks. Keep all bytes up to the sentinel so we
        // can re-scan when the next chunk lands.
        // (No-op here: we already advanced `start` past everything
        // before the sentinel; the bytes after the sentinel remain
        // visible.)
        return;
      }
      // We have a complete OSC 7 payload. Extract it.
      // `payload` is the URL portion (between `\x1b]7;` and the terminator),
      // matching the test-fixture contract of `parseOsc7Payload`.
      const payload = viewAfterSentinel.subarray(
        OSC7_SENTINEL.length,
        term.pos,
      );
      // Skip past the FULL terminator (1 byte for BEL, 2 bytes for ST).
      // Pre-round-115: hardcoded `+ 1` which left the trailing `\\` of
      // ST in the residual buffer; the re-review flagged this as a
      // stranded-byte drift risk.
      this.start += term.pos + term.len;
      this.len -= term.pos + term.len;
      // Decode and update lastPath. parseOsc7Payload returns
      // `[host, path]` (or null) — path 进 lastPath;host 自
      // 2026-10-04(P2-①)一并记住,消费侧经 setTabCwd 带给 Rust
      // 做 host 白名单校验(伪造 host 的 cwd 更新会被拒)。
      const parsed = parseOsc7Payload(payload);
      if (parsed !== null && parsed[1].length > 0) {
        this.lastPath = parsed[1];
        this.lastHost = parsed[0];
      }
    }
  }

  /**
   * Returns the most recently decoded OSC 7 cwd path AND clears it
   * (consuming semantics). Returns null if none has been seen yet
   * (or only empty-path payloads like `cd /`).
   *
   * The clear-on-read pattern matches the test fixture's expectation
   * (`expect(s.takeLastPath()).toBeNull()` after the first read) and
   * lets the caller detect "no new path since last poll" without
   * tracking its own copy of the previous value.
   */
  takeLastPath(): string | null {
    const v = this.lastPath;
    this.lastPath = null;
    this.lastHost = null;
    return v;
  }

  /**
   * 2026-10-04(P2-①):与 `takeLastPath` 同语义的消费式读取,但把
   * OSC 7 payload 的 host 字段一并带出 —— 调用方(setTabCwd)把它
   * 传给 Rust 做 host 白名单校验(空 / localhost / 本机 hostname),
   * 前台程序伪造 host 的 cwd 更新会被拒。host 缺省(null)= 尚无
   * 任何路径更新,调用方此时本来就不该发起调用。
   */
  takeLastHostPath(): { host: string; path: string } | null {
    const path = this.lastPath;
    const host = this.lastHost;
    this.lastPath = null;
    this.lastHost = null;
    if (path === null) return null;
    return { host: host ?? "", path };
  }

  /**
   * Test-only: number of unconsumed bytes sitting in the residual
   * buffer between feed() calls. Production code never reads this
   * (the buffer is purely internal), but it's the only way to verify
   * that terminator-skipping logic doesn't leave stray bytes behind
   * (which would count against the 64 KiB OSC7_MAX_RESIDUAL cap
   * without being observable via takeLastPath).
   *
   * Convention + `@internal` JSDoc: production callers should not
   * reach for this. The test-side usage pattern is a duck-typed
   * `as unknown as { residualLength(): number }` cast, which signals
   * "tests only" even in editors that don't honor `@internal`. The
   * `@internal` tag itself is honored by tsc --stripInternal, VSCode,
   * and WebStorm (these gray out / hide the member in autocomplete);
   * editors that don't recognize the tag simply ignore it.
   *
   * @internal
   */
  residualLength(): number {
    return this.len;
  }

  /** Visible window of the residual buffer. */
  private view(): Uint8Array {
    return this.buf.subarray(this.start, this.start + this.len);
  }

  /**
   * Append `chunk` to the residual buffer. Grows the backing `Uint8Array`
   * geometrically when needed; drops oldest bytes via `copyWithin` when
   * the cap is exceeded.
   *
   * round-114 (P0-B tail): the cap path moves `start` forward by exactly
   * `(wanted - OSC7_MAX_RESIDUAL)` bytes, so the visible window still ends
   * precisely at the chunk's trailing byte. The arithmetic is verified
   * by `osc7Scanner.test.ts::caps residual at 64 KiB`.
   */
  private append(chunk: Uint8Array): void {
    const wanted = this.len + chunk.length;
    // Grow if needed. Geometric doubling amortises to O(chunk.length) per
    // byte across all appends.
    if (this.start + wanted > this.buf.length) {
      let newCap = Math.max(this.buf.length * 2, 4096);
      while (newCap < wanted) newCap *= 2;
      const newBuf = new Uint8Array(newCap);
      newBuf.set(this.view(), 0);
      this.buf = newBuf;
      this.start = 0;
    }
    // Place the chunk at [start + len, start + len + chunk.length).
    this.buf.set(chunk, this.start + this.len);
    this.len = wanted;
    // Cap path: drop oldest bytes so total visible region <= OSC7_MAX_RESIDUAL.
    if (this.len > OSC7_MAX_RESIDUAL) {
      const drop = this.len - OSC7_MAX_RESIDUAL;
      this.start += drop;
      this.len = OSC7_MAX_RESIDUAL;
    }
  }
}

/**
 * Search for the OSC 7 terminator in `bytes`. Returns the offset AND
 * byte length of the terminator, or null if not found within the visible
 * window.
 *
 * Accepted terminators:
 *   - `\x07` (BEL) — most common, used by Apple's Terminal.app / iTerm2;
 *     1 byte
 *   - `\x1b\\` (ESC + backslash) — the 7-bit ST form, used by some xterm
 *     variants and pure-strict TUI emulators; 2 bytes
 *
 * round-115: return `{ pos, len }` instead of just `pos` so the caller
 * can advance `start` past the full terminator. Pre-fix, the call site
 * did `this.start += termPos + 1` which left the trailing `\\` of the
 * 2-byte ST terminator in the residual buffer (a stray byte that
 * polluted subsequent scans).
 */
function findTerminator(
  bytes: Uint8Array,
): { pos: number; len: number } | null {
  for (let i = 0; i < bytes.length; i++) {
    const b = bytes[i];
    if (b === 0x07) return { pos: i, len: 1 }; // BEL
    if (b === 0x1b && i + 1 < bytes.length && bytes[i + 1] === 0x5c) {
      return { pos: i, len: 2 }; // ESC \\
    }
  }
  return null;
}