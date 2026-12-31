/** 授权补回合的代际只由操作引用与待补发条目保活，绝不复用缺省代号。 */
export type ResumeGeneration = { invalidatedBy?: "cancelled" | "session" | "superseded" };
export class ResumeGenerations {
  private entries = new Map<string, { current: ResumeGeneration; refs: number; tokens: Set<ResumeGeneration> }>();
  constructor(private readonly pending: (key: string) => boolean) {}
  private entry(key: string) {
    let entry = this.entries.get(key);
    if (!entry) {
      const current: ResumeGeneration = {};
      entry = { current, refs: 0, tokens: new Set([current]) };
      this.entries.set(key, entry);
    }
    return entry;
  }
  get(key: string): ResumeGeneration { return this.entry(key).current; }
  isCurrent(key: string, token: ResumeGeneration): boolean {
    return !token.invalidatedBy && this.entries.get(key)?.current === token;
  }
  advance(key: string, reason: NonNullable<ResumeGeneration["invalidatedBy"]> = "superseded"): ResumeGeneration {
    const entry = this.entry(key);
    for (const token of entry.tokens) {
      // 后来的撤销必须同样压住曾因切会话失效、但尚未返回的操作。
      if (!token.invalidatedBy || reason === "cancelled") token.invalidatedBy = reason;
    }
    entry.current = {};
    entry.tokens.add(entry.current);
    this.collect(key);
    return entry.current;
  }
  retain(key: string): () => void {
    const entry = this.entry(key);
    entry.refs++;
    return () => { entry.refs--; this.collect(key); };
  }
  async track<T>(key: string, operation: () => Promise<T>): Promise<T> {
    const release = this.retain(key);
    try { return await operation(); } finally { release(); }
  }
  collect(key: string): void {
    const entry = this.entries.get(key);
    if (entry && entry.refs === 0) {
      if (!this.pending(key)) this.entries.delete(key);
      else { entry.tokens.clear(); entry.tokens.add(entry.current); }
    }
  }
  keys(): IterableIterator<string> { return this.entries.keys(); }
  clear(): void {
    for (const entry of this.entries.values()) for (const token of entry.tokens) token.invalidatedBy = "cancelled";
    this.entries.clear();
  }
  get size(): number { return this.entries.size; }
}
