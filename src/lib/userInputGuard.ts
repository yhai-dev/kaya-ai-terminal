// src/lib/userInputGuard.ts
//
// 用户输入的截断 + 脱敏 pipeline。两条规则:
//   1. scrub 先,truncate 后 —— 否则 secret 可能恰好骑在截断边界上被切一半泄漏
//   2. 截断单位是 UTF-8 字节数,不是字符数;binary search 找最长前缀,保证
//      不切半个汉字 / emoji,也对 LLM token 预算大致线性

import type { ScrubLevel, ScrubRedaction } from "./scrubber";
import { scrubText } from "./scrubber";

/** 32 KiB hard cap on user input to LLM. (v1.2.3: 4096 → 65536 → 32768.) */
export const USER_INPUT_MAX_BYTES = 32768;

export interface TruncateResult {
  text: string;
  wasTruncated: boolean;
  finalBytes: number;
  originalBytes: number;
}

export interface GuardedUserInput {
  text: string;
  wasTruncated: boolean;
  finalBytes: number;
  postScrubBytes: number;
  originalBytes: number;
  truncationNotice: string | null;
  redactions: ScrubRedaction[];
}

const _encoder = new TextEncoder();

/**
 * 按 UTF-8 字节数截断 JS 字符串。binary-search 走 code point(避免 emoji
 * surrogate pair 被切一半),binary-search 走 string index 等价于 BMP 字符。
 * 单 TextEncoder 模块级复用。
 */
export function truncateToUtf8Bytes(
  text: string,
  maxBytes: number,
): TruncateResult {
  const originalBytes = _encoder.encode(text).length;
  if (originalBytes <= maxBytes) {
    return { text, wasTruncated: false, finalBytes: originalBytes, originalBytes };
  }

  // 用 code-point 索引迭代:emoji 是 surrogate pair,按 UTF-16 切会切半个。
  // 预计算每个 code point 在 string 上的起始索引,这样 binary-search 命中后
  // 仍能用 slice(0, idx) 切出 JS 字符串,不用分配 N 个小字符串。
  const cpStarts: number[] = [];
  for (let i = 0; i < text.length; ) {
    cpStarts.push(i);
    const cp = text.codePointAt(i)!;
    i += cp > 0xffff ? 2 : 1;
  }

  let lo = 0;
  let hi = cpStarts.length;
  while (hi - lo > 1) {
    // mid is always in [lo, hi) → always in [0, cpStarts.length) →
    // cpStarts[mid] is always defined. The defensive fallback to
    // text.length was dead code (the binary-search invariant prevents
    // mid from equaling cpStarts.length). Removed for clarity.
    const mid = (lo + hi) >>> 1;
    const endIdx = cpStarts[mid];
    const bytes = _encoder.encode(text.slice(0, endIdx)).length;
    if (bytes <= maxBytes) {
      lo = mid;
    } else {
      hi = mid;
    }
  }

  // post-loop: lo is the largest index such that text.slice(0, cpStarts[lo])
  // fits in maxBytes. hi = lo + 1 and hi <= cpStarts.length (loop guard
  // `hi - lo > 1` exits when hi = lo + 1, and lo is always in
  // [0, cpStarts.length) since the loop never lets lo reach hi).
  const endIdx = cpStarts[lo];
  const out = text.slice(0, endIdx);
  return {
    text: out,
    wasTruncated: true,
    finalBytes: _encoder.encode(out).length,
    originalBytes,
  };
}

function formatKiB(bytes: number): string {
  return (bytes / 1024).toFixed(1) + " KiB";
}

export function applyUserInputGuard(
  text: string,
  // Default to "aggressive" (round-71 privacy-first): input PII is
  // ALWAYS redacted at the hardest tier regardless of the caller's
  // scrubLevel setting. See docs/superpowers/specs/2026-07-06-...
  // round-71 + userInputGuard.test.ts "default level is aggressive"
  // lock. Production callers (llm.ts) pass "aggressive" explicitly;
  // the default here is a safety net so a future caller that forgets
  // the arg doesn't accidentally downgrade to "balanced" or "strict".
  level: ScrubLevel = "aggressive",
): GuardedUserInput {
  // originalBytes 是用户原始输入的 UTF-8 字节数,语义上"原 N KiB"指向
  // 这个值。注意 t.originalBytes (来自 truncateToUtf8Bytes) 是 **scrub 后**
  // 的字节数,因为 truncate 拿到的是 scrubbed.text。两个值在无 scrub 命中时
  // 相等,但有 scrub 命中时不同 —— spec §2.1 要求 originalBytes 是 raw input
  // 字节数,所以这里独立计算一次。
  const originalBytes = _encoder.encode(text).length;

  // Step 1: scrub first. Scrubbed text replaces secret spans with
  // [REDACTED:<category>] placeholders; placeholders are intentionally
  // shorter than the secrets they replace, so post-scrub bytes ≤ original
  // bytes. If truncate happens to land on a placeholder boundary, the
  // placeholder is either kept whole or absent — never split.
  const scrubbed = scrubText(text, { level });
  const postScrubBytes = _encoder.encode(scrubbed.text).length;

  // Step 2: truncate to the byte cap (no-op if already under).
  const t = truncateToUtf8Bytes(scrubbed.text, USER_INPUT_MAX_BYTES);

  let truncationNotice: string | null = null;
  if (t.wasTruncated) {
    // spec §2.1: "原 N KiB" 必须反映 raw user input 字节数(本函数的局部
    // originalBytes),**不能**用 t.originalBytes —— 那是 scrub 后字节数
    // (因为 truncate 拿到的是 scrubbed.text)。"scrubs first, then
    // truncates" 顺序下两者在无 scrub 命中时相等,有 scrub 命中时
    // originalBytes ≥ postScrubBytes (placeholder 通常比 secret 短),
    // 用错会让用户看到 "原 4.9 KiB" 而非 "原 5.0 KiB"。回归测试
    // `originalBytes reflects RAW input bytes` 锁这条不变量。
    truncationNotice =
      `已截断: 原 ${formatKiB(originalBytes)} → ${formatKiB(t.finalBytes)} ` +
      `(超出 ${formatKiB(originalBytes - t.finalBytes)})`;
  }

  return {
    text: t.text,
    wasTruncated: t.wasTruncated,
    finalBytes: t.finalBytes,
    postScrubBytes,
    originalBytes,
    truncationNotice,
    redactions: scrubbed.redactions,
  };
}