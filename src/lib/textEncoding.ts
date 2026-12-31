// round-115: shared UTF-8 decoder for the PTY hot path.
//
// Previously `osc7Scanner.ts` and `terminalTabs.ts` each declared their own
// `const UTF8_DECODER = new TextDecoder("utf-8", { fatal: false })` at
// module scope. Both configs were identical, so any future flag flip (e.g.
// `fatal: true` to surface CJK/emoji corruption as a hard error, or
// `ignoreBOM: true` for some legacy shell preamble) had to be patched in
// two places — and the cross-reference comment in osc7Scanner.ts
// explicitly called out the drift risk.
//
// Centralising the decoder here makes the config live in exactly one
// place. The `fatal: false` choice matches the prior ad-hoc declarations
// — terminal output routinely contains invalid UTF-8 (e.g. partial
// multi-byte chars at chunk boundaries, or binary noise from `cat
// binary-file`), and `fatal: true` would throw on the first such byte,
// killing the entire router path. U+FFFD replacement keeps the stream
// flowing at the cost of one substitution char per bad sequence.

export const UTF8_DECODER = new TextDecoder("utf-8", { fatal: false });

// Shared UTF-8 encoder for the OSC 7 percent-decode path. `TextEncoder`
// is stateless and thread-confined to the JS main thread, so a single
// module-level instance is safe to reuse. Encoding a whole JS string at
// once is the ONLY correct way to serialize supplementary-plane
// characters (emoji, CJK Ext-B) — encoding a lone UTF-16 surrogate code
// unit produces U+FFFD replacement bytes instead of the intended
// 4-byte sequence.
export const UTF8_ENCODER = new TextEncoder();