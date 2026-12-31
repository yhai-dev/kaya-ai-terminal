// 测试基座的 i18n mock 必须与**生产 i18next** 同一套命名空间语义
// (2026-11-06 fix round 2)。
//
// 背景:`i18n.exists(key)` 在真实 i18next 里查的是**全局实例的
// defaultNS**(生产是 `common`,见 `src/lib/i18n.ts`),而
// `useTranslation("chat")` 的命名空间**不影响**它。旧 mock 却按 hook 的
// 命名空间判断 → 键放在 `chat` 时**测试绿、生产不显示**(运行时配置弹窗的
// 「当前权限读不到」说明就是这样分叉的)。
//
// 本文件钉住三件事:
// - 生产形态(不带 ns)→ 查 defaultNS,`chat` 里的键**不命中**;
// - 显式 `ns: "chat"` → 命中;
// - `chat:` 前缀 → 命中;
// - defaultNS(common)里的键 → 不带 ns 也命中。
import { describe, it, expect } from "vitest";
import { useTranslation } from "react-i18next";

describe("i18n mock 的命名空间语义(对齐真实 i18next)", () => {
  const { i18n } = useTranslation("chat");

  it("不带 ns 时查 defaultNS(common)—— chat 里的键不命中(生产形态)", () => {
    // 键在 chat.json 里。
    expect(
      i18n.exists("runtimeConfig.agentCurrentValueNote.codex"),
    ).toBe(false);
    // common.json 里的键不带 ns 就命中。
    expect(i18n.exists("ok")).toBe(true);
  });

  it("显式 ns: \"chat\" 命中 chat 里的键", () => {
    expect(
      i18n.exists("runtimeConfig.agentCurrentValueNote.codex", {
        ns: "chat",
      }),
    ).toBe(true);
  });

  it("chat: 前缀命中(真实 i18next 的 nsSeparator 语义)", () => {
    expect(
      i18n.exists("chat:runtimeConfig.agentCurrentValueNote.codex"),
    ).toBe(true);
  });

  it("未知命名空间不命中", () => {
    expect(
      i18n.exists("runtimeConfig.agentCurrentValueNote.codex", {
        ns: "no-such-ns",
      }),
    ).toBe(false);
  });
});
