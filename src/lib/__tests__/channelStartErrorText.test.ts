// channelStartErrorText(2026-09-06 建立)行为测试 —— 2026-11-09 收紧:
// 不再把所有 entitlement 一律映射成登录提示,而是复用 auth.ts 的
// entitlementFriendlyText 分流:
//   - "entitlement: not logged in" → 登录提示(gate.loginRequired);
//   - "entitlement: subscription required (feature=builtin_chat, …)"
//     → 内置模型订阅提示(gate.builtinRequiresSubscription;IM 启动门禁
//     自 2026-11-09 起对内置路由补了 builtin_chat 付费门,这条文案是
//     用户实际会看到的);
//   - 其他错误 → channel.startFailed 原文。
import { describe, it, expect } from "vitest";
import { setTestLocale } from "../../test/setup";
import { channelStartErrorText } from "../channelClient";

describe("channelStartErrorText", () => {
  it("entitlement: not logged in → 登录提示", () => {
    setTestLocale("zh-CN");
    expect(channelStartErrorText(new Error("entitlement: not logged in"))).toBe(
      "请先登录 yunhou 账号再使用 AI 对话",
    );
  });

  it("entitlement: builtin_chat 订阅缺失 → 内置模型订阅提示(不是登录提示)", () => {
    setTestLocale("zh-CN");
    const text = channelStartErrorText(
      new Error(
        "entitlement: subscription required (feature=builtin_chat, plan=Monthly, status=Expired)",
      ),
    );
    expect(text).toContain("内置模型需要有效订阅");
    expect(text).not.toContain("请先登录");
  });

  it("非 entitlement 错误 → startFailed 带原文", () => {
    setTestLocale("zh-CN");
    expect(channelStartErrorText(new Error("keychain missing"))).toBe(
      "启动失败:keychain missing",
    );
  });

  it("R1-7: 本地化网关与供应商哨兵 (zh-CN / en)", () => {
    const cases = [
      { sentinel: "gateway_unavailable", zhHint: "网关", enHint: "gateway" },
      { sentinel: "gateway_owner_blocked:dev", zhHint: "dev", enHint: "dev" },
      { sentinel: "chatgpt_subscription_unqualified", zhHint: "ChatGPT", enHint: "ChatGPT" },
      { sentinel: "model_unsupported", zhHint: "不受支持", enHint: "unsupported" },
      { sentinel: "credential_missing", zhHint: "凭据", enHint: "credentials" },
    ] as const;

    for (const locale of ["zh-CN", "en"] as const) {
      setTestLocale(locale);
      for (const c of cases) {
        const hint = locale === "zh-CN" ? c.zhHint : c.enHint;
        for (const input of [c.sentinel, new Error(c.sentinel)]) {
          const text = channelStartErrorText(input);
          expect(text).not.toContain(
            c.sentinel.includes(":") ? c.sentinel.split(":")[0] : c.sentinel,
          );
          expect(text).not.toContain("agents.errors.");
          expect(text.toLowerCase()).toContain(hint.toLowerCase());
          expect(text).toContain(locale === "zh-CN" ? "启动失败:" : "Failed to start:");
        }
      }
    }
    setTestLocale("zh-CN");
  });
});
