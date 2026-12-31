// round-114 REV-7: cap the messageId map at MAX_MESSAGE_IDS to bound
// memory under pathological upstream floods. The accumulator is
// drained by `flush()` (called from `llmEventListener` after a turn
// completes) and `clear()` (called at the start of the next turn).
// Normal traffic: 1~12 messageIds per turn (MAX_TOOL_STEPS=12 in
// the Rust agent loop, see crates/kaya-core/src/llm/agent.rs).
// The cap is 1024 — generous headroom for tool-call-heavy turns,
// but bounded so a buggy upstream (LLM sending reasoning_delta for
// stale messageIds across turn boundaries, or a different
// rustMsgIdToStoreId collision) cannot grow this Map indefinitely.
//
// Overflow policy: drop the EARLIEST inserted messageId (FIFO,
// matching the OSC 7 residual cap in osc7Scanner.ts::append which
// drops oldest bytes via copyWithin). Rationale: each entry's
// accumulated text is what we'd lose on overflow; the most-recent
// entries are the ones still in active use by the LLM stream, so
// keeping them is more useful for the eventual flush().
//
// Note: in practice flush() runs at the end of every turn
// (chat_finished event) and clear() resets the map, so the cap
// never fires in healthy operation. This is a defense-in-depth
// guard against the abnormal case where upstream emits thousands
// of unique messageIds without ever firing chat_finished.
const MAX_MESSAGE_IDS = 1024;

export class ReasoningAccumulator {
  private readonly chunksByMessageId = new Map<string, string[]>();

  get size(): number {
    return this.chunksByMessageId.size;
  }

  append(messageId: string, delta: string | undefined): void {
    if (!delta) return;
    const chunks = this.chunksByMessageId.get(messageId);
    if (chunks) {
      chunks.push(delta);
      return;
    }
    // round-114 REV-7: enforce cap. Insertion order in Map is the
    // insertion order of KEYS, so the first iterator key is the
    // earliest-inserted messageId. Drop it (and its accumulated
    // chunks) to make room.
    if (this.chunksByMessageId.size >= MAX_MESSAGE_IDS) {
      const oldest = this.chunksByMessageId.keys().next().value;
      if (oldest !== undefined) {
        this.chunksByMessageId.delete(oldest);
      }
    }
    this.chunksByMessageId.set(messageId, [delta]);
  }

  flush(): string | undefined {
    if (this.chunksByMessageId.size === 0) return undefined;
    const text = Array.from(this.chunksByMessageId.values())
      .map((chunks) => chunks.join(""))
      .join("\n");
    return text.length > 0 ? text : undefined;
  }

  clear(): void {
    this.chunksByMessageId.clear();
  }
}