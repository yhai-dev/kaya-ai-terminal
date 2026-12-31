import { describe, it, expect } from "vitest";
import { firstLine, sanitizeTerminalTitle } from "../text";

describe("firstLine", () => {
  it("returns empty for null/undefined/empty", () => {
    expect(firstLine(undefined, 10)).toEqual({ text: "", truncated: false });
    expect(firstLine(null, 10)).toEqual({ text: "", truncated: false });
    expect(firstLine("", 10)).toEqual({ text: "", truncated: false });
  });

  it("returns single line as-is when shorter than max", () => {
    expect(firstLine("hello", 10)).toEqual({ text: "hello", truncated: false });
  });

  it("truncates with ellipsis when longer than max", () => {
    const r = firstLine("hello world this is long", 10);
    expect(r.text).toBe("hello worl…");
    expect(r.truncated).toBe(true);
  });

  it("returns only first line when input has newlines", () => {
    const r = firstLine("first\nsecond\nthird", 100);
    expect(r.text).toBe("first");
    expect(r.truncated).toBe(true);
  });

  it("max=0 returns empty text with truncation true for non-empty input", () => {
    expect(firstLine("a", 0)).toEqual({ text: "…", truncated: true });
  });

  it("exact-max length is NOT truncated", () => {
    expect(firstLine("hello", 5)).toEqual({ text: "hello", truncated: false });
  });

  it("does not split a surrogate pair (emoji) at the truncation boundary (review regression)", () => {
    // pre-fix:`slice(0, max)` 落在 emoji 的 high/low surrogate 中间时
    // 切出 lone surrogate,渲染显示 �。修复后若截断点的前一个 code
    // unit 是 high surrogate,则多取一位凑完整 emoji。
    // "😀" 是 2 code units。max=1 会落在 pair 中间 → 应取满 2。
    const r = firstLine("😀😀😀", 1);
    expect(r.text).toBe("😀…");
    expect(r.truncated).toBe(true);
    // 无 lone surrogate:对结果做 UTF-8 编码不抛错
    expect(() => new TextEncoder().encode(r.text)).not.toThrow();
  });
});
describe("sanitizeTerminalTitle(2026-09-06 OSC 标题清洗)", () => {
  it("null/undefined/空串 → 空串(兜底标题由调用方决定)", () => {
    expect(sanitizeTerminalTitle(undefined)).toBe("");
    expect(sanitizeTerminalTitle(null)).toBe("");
    expect(sanitizeTerminalTitle("")).toBe("");
  });

  it("普通标题原样通过", () => {
    expect(sanitizeTerminalTitle("vim")).toBe("vim");
    expect(sanitizeTerminalTitle("user@host: ~/project")).toBe("user@host: ~/project");
  });

  it("剥控制字符与 OSC 残渣(ESC / BEL / ST / DEL / C1)", () => {
    // OSC 序列被截断/异常终止时,xterm onTitleChange 给出的 title 可能带残渣
    expect(sanitizeTerminalTitle("vim\x07")).toBe("vim");
    expect(sanitizeTerminalTitle("\x1b]0;vim\x9c")).toBe("]0;vim");
    expect(sanitizeTerminalTitle("a\x00b\x7fc\x9cd")).toBe("abcd");
  });

  it("连续空白(含 \\t \\n \\r)折叠为单空格并 trim", () => {
    expect(sanitizeTerminalTitle("  vim   --foo  ")).toBe("vim --foo");
    expect(sanitizeTerminalTitle("line1\n\tline2\r\nline3")).toBe("line1 line2 line3");
    expect(sanitizeTerminalTitle(" \t\n ")).toBe("");
  });

  it("超长截断到 60 字符加省略号", () => {
    const long = "x".repeat(100);
    const r = sanitizeTerminalTitle(long);
    expect(r).toBe("x".repeat(60) + "…");
  });

  it("默认上限内不截断;自定义 max 生效", () => {
    expect(sanitizeTerminalTitle("y".repeat(60))).toBe("y".repeat(60));
    expect(sanitizeTerminalTitle("hello world", 5)).toBe("hello…");
  });

  it("截断点不切半个 surrogate pair(emoji 完整保留)", () => {
    const s = "😀".repeat(40); // 80 code units
    const r = sanitizeTerminalTitle(s, 61); // 61 落在第 31 个 emoji 的 pair 中间
    expect(r).toBe("😀".repeat(31) + "…");
    expect(() => new TextEncoder().encode(r)).not.toThrow();
  });

  it("事故样本:kimi-code 的 [image] 占位摘要被压到上限内", () => {
    const dirty =
      "[image]，[image]，[image]，[image]，[image]，[image]，[image]，[image]，[image]，[image]，[i";
    const r = sanitizeTerminalTitle(dirty);
    expect(r.length).toBeLessThanOrEqual(62); // 60 + "…"(截断点可能凑 surrogate)
    expect(r.endsWith("…")).toBe(true);
  });
});
