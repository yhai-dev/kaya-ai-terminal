// 模型网关 Phase 1(T13,2026-10-13):gateway.ts 纯函数测试。
// 六命令的 wire 形状回归在 tauri-wrappers.test.ts(T9),这里只覆盖
// validateTokenMapEntries —— 与 Rust validate_token_map 同口径的前端拦截
// (truth 非空单行、token alphabet [A-Za-z0-9._@-],§16-E4)。

import { describe, it, expect } from "vitest";
import { GATEWAY_TOKEN_RE, validateTokenMapEntries } from "../gateway";

describe("GATEWAY_TOKEN_RE (§16-E4 alphabet)", () => {
  it("接受字母数字与 . _ @ -", () => {
    for (const ok of ["person-a", "user.name_1", "a@b", "A0_-@.", "x"]) {
      expect(GATEWAY_TOKEN_RE.test(ok)).toBe(true);
    }
  });

  it("拒绝空串 / 空白 / 中文 / 换行 / PEM 折行", () => {
    for (const bad of ["", "has space", "令牌", "ab\ncd", "ab\rcd", "sk+key=", "a/b"]) {
      expect(GATEWAY_TOKEN_RE.test(bad)).toBe(false);
    }
  });
});

describe("validateTokenMapEntries", () => {
  it("合法输入:truth trim 后返回,token 原样保留", () => {
    expect(
      validateTokenMapEntries([
        { truth: "  张伟  ", token: "person-a" },
        { truth: "ACME Corp", token: "org-1" },
      ]),
    ).toEqual([
      { truth: "张伟", token: "person-a" },
      { truth: "ACME Corp", token: "org-1" },
    ]);
  });

  it("空表合法(清空令牌表)", () => {
    expect(validateTokenMapEntries([])).toEqual([]);
  });

  it("truth 全空白 → null", () => {
    expect(validateTokenMapEntries([{ truth: "   ", token: "person-a" }])).toBeNull();
  });

  it("truth 跨行 → null(多行真值无法 JSON-escape-safe 还原)", () => {
    expect(validateTokenMapEntries([{ truth: "张\n伟", token: "person-a" }])).toBeNull();
  });

  it("token 非法 alphabet → null", () => {
    expect(validateTokenMapEntries([{ truth: "张伟", token: "person a" }])).toBeNull();
    expect(validateTokenMapEntries([{ truth: "张伟", token: "" }])).toBeNull();
  });

  it("任一行非法整体拒绝(不部分提交)", () => {
    expect(
      validateTokenMapEntries([
        { truth: "张伟", token: "person-a" },
        { truth: "", token: "person-b" },
      ]),
    ).toBeNull();
  });
});
