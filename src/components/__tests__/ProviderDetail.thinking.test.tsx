// ProviderDetail 模型行「思考」复选框(2026-10-22 review F6)——
// 组件级回归锁:
//   1. 勾选态跟随 Rust 算出的有效值 `effective_thinking`(控件状态必须
//      与实际行为一致);
//   2. 勾选 / 取消勾选写的是**显式声明** `thinking: true / false` ——
//      取消勾选要能表达否定(压过目录 reasoning 蒸馏),此前只写
//      capabilities,取消后目录兜底又把结论推回「支持」。
//
// 组件是纯展示件(草稿状态由壳持有),故直接渲染 ProviderDetail,
// onDraftChange 用受控 state 接住草稿。

import { describe, it, expect, beforeEach } from "vitest";
import { render, screen, fireEvent } from "@testing-library/react";
import { useState } from "react";
import { ProviderDetail } from "../settings/models/ProviderDetail";
import type { ProviderDraft } from "../settings/models/providerDraft";
import { invokeMock } from "../../test/setup";
import { __resetOAuthStatesForTests } from "../../lib/oauthStates";

function draft(overrides: Partial<ProviderDraft> = {}): ProviderDraft {
  return {
    id: "p_test0001",
    name: "Test Provider",
    apiKey: "",
    authKind: "api_key",
    preset_id: null,
    chat: {
      base_url: "https://api.example.com/v1",
      reasoning_model: null,
      thinking: "auto",
      max_context_messages: 50,
    },
    anthropic: null,
    openai: null,
    models: [{ id: "m1", enabled: true, vision: "auto" }],
    ...overrides,
  };
}

/** 受控渲染:草稿由组件外的 state 持有,便于断言回写结果。 */
function renderDetail(initial: ProviderDraft = draft()) {
  const seen: ProviderDraft[] = [];
  function Harness() {
    const [state, setState] = useState<ProviderDraft>(initial);
    return (
      <ProviderDetail
        draft={state}
        saving={false}
        fetching={false}
        showKey={false}
        modelsFetchedAt={null}
        modelsFetchError={null}
        oauthStatus={null}
        oauthBusy={false}
        oauthNeedsSave={false}
        existsInLibrary={true}
        paidAccess={true}
        builtinThinkingAvailable={true}
        onDraftChange={(next) => {
          seen.push(next);
          setState(next);
        }}
        onAuthKindChange={() => {}}
        onApiKeyEdit={() => {}}
        onToggleShowKey={() => {}}
        onRefreshModels={() => {}}
        onOAuthLogin={() => {}}
        onOAuthCancel={() => {}}
        onOAuthLogout={() => {}}
        onSave={() => {}}
        onDelete={() => {}}
      />
    );
  }
  const utils = render(<Harness />);
  return { ...utils, seen };
}

function thinkingBox(i = 0): HTMLInputElement {
  return screen.getByTestId(`settings-model-thinking-${i}`) as HTMLInputElement;
}

beforeEach(() => {
  invokeMock.mockReset();
  __resetOAuthStatesForTests();
  invokeMock.mockImplementation(() => Promise.resolve(undefined));
});

describe("ProviderDetail 模型行「思考」(2026-10-22 review F6)", () => {
  it("勾选态跟随 Rust 算出的有效值 effective_thinking", () => {
    renderDetail(
      draft({
        models: [
          { id: "m1", enabled: true, vision: "auto", effective_thinking: true },
          { id: "m2", enabled: true, vision: "auto", effective_thinking: false },
          { id: "m3", enabled: true, vision: "auto" },
        ],
      }),
    );
    expect(thinkingBox(0).checked).toBe(true);
    expect(thinkingBox(1).checked).toBe(false);
    // 旧数据没有该字段 → 未勾选(不猜)。
    expect(thinkingBox(2).checked).toBe(false);
  });

  it("勾选 → 写显式声明 thinking: true", () => {
    const { seen } = renderDetail(
      draft({
        models: [{ id: "m1", enabled: true, vision: "auto", effective_thinking: false }],
      }),
    );
    fireEvent.click(thinkingBox(0));
    expect(seen.at(-1)?.models[0]?.thinking).toBe(true);
  });

  it("取消勾选 → 写显式声明 thinking: false(能表达否定,不是删 capabilities)", () => {
    const { seen } = renderDetail(
      draft({
        models: [
          {
            id: "m1",
            enabled: true,
            vision: "auto",
            capabilities: ["thinking"],
            effective_thinking: true,
          },
        ],
      }),
    );
    fireEvent.click(thinkingBox(0));
    expect(seen.at(-1)?.models[0]?.thinking).toBe(false);
  });

  it("显式声明在场时勾选态取显式声明(草稿态自洽,不显示陈旧的有效值)", () => {
    // Rust 的优先级链:显式声明 > capabilities > 目录蒸馏 —— 显式声明
    // 在场时有效值必然等于它,草稿里出现「显式 false + 陈旧有效值 true」
    // 时不能显示成勾选(控件状态与实际行为相反)。
    renderDetail(
      draft({
        models: [
          {
            id: "m1",
            enabled: true,
            vision: "auto",
            thinking: false,
            effective_thinking: true,
          },
        ],
      }),
    );
    expect(thinkingBox(0).checked).toBe(false);
  });

  // 2026-10-22(review S2-7):复选框是二态的 —— 勾 / 取消分别写
  // thinking: true / false,一旦有过显式声明就再也回不到「未声明(按目录
  // 自动判断)」。误点一次取消即把该模型永久显式标为「不支持思考」,压过
  // 目录蒸馏且不可逆 —— 给三态留一个出口。
  //
  // 本轮补:「清除声明」原先只摘 `thinking` 键 → `capabilities` 里的思考
  // 词条(preset 实例化 / 在线发现预填的目录 reasoning 投影)还在,有效值
  // 仍由 capabilities 决定 = true → 复选框立刻又显示勾选,按钮是死的。
  // 现在三步一起做:摘 `thinking` 键 + 摘 capabilities 思考词条 + 把本地
  // `effective_thinking` 清成「未知」。
  it("「清除声明」→ 行上不再有 thinking 键,复选框回到未勾选 + 跟随目录", () => {
    const { seen } = renderDetail(
      draft({
        models: [
          {
            id: "m1",
            enabled: true,
            vision: "auto",
            thinking: false,
            effective_thinking: true,
          },
        ],
      }),
    );
    fireEvent.click(screen.getByTestId("settings-model-thinking-clear-0"));
    const row = seen.at(-1)?.models[0];
    expect(row).toBeDefined();
    // 键被**摘掉**(不是写成 undefined)—— 落库漏斗与草稿判脏都按
    // 「键在不在」走。
    expect("thinking" in (row ?? {})).toBe(false);
    // 本地有效值一并清成「未知」:未保存时复选框不该显示陈旧的勾选
    // (保存后 Rust 回读会按目录填回真实值)。
    expect("effective_thinking" in (row ?? {})).toBe(false);
    expect(thinkingBox(0).checked).toBe(false);
    // 「跟随目录」提示出现(行上已无显式声明)。
    expect(screen.getByTestId("settings-model-thinking-auto-0")).toBeTruthy();
  });

  it("「清除声明」→ 同时摘掉 capabilities 里的思考词条(其它词条保留)", () => {
    const { seen } = renderDetail(
      draft({
        models: [
          {
            id: "m1",
            enabled: true,
            vision: "auto",
            thinking: true,
            // 目录 reasoning 投影 + 旧版本用户手勾出来的词条 + 无关词条
            capabilities: ["thinking", "always_thinking", "image_in", "tool_use"],
            effective_thinking: true,
          },
        ],
      }),
    );
    fireEvent.click(screen.getByTestId("settings-model-thinking-clear-0"));
    const row = seen.at(-1)?.models[0];
    expect(row).toBeDefined();
    // 两个思考词条都被摘掉 —— 否则有效值仍由 capabilities 决定 = true,
    // 复选框立刻又显示勾选,按钮看起来毫无反应。
    expect(row?.capabilities ?? []).not.toContain("thinking");
    expect(row?.capabilities ?? []).not.toContain("always_thinking");
    // 其它词条保持不动(merge 语义,不是整数组替换)。
    expect(row?.capabilities).toEqual(["image_in", "tool_use"]);
  });

  it("「清除声明」→ capabilities 只剩思考词条时整个键被摘掉", () => {
    const { seen } = renderDetail(
      draft({
        models: [
          {
            id: "m1",
            enabled: true,
            vision: "auto",
            thinking: true,
            capabilities: ["thinking"],
            effective_thinking: true,
          },
        ],
      }),
    );
    fireEvent.click(screen.getByTestId("settings-model-thinking-clear-0"));
    const row = seen.at(-1)?.models[0];
    // 空数组不落盘(与 Rust serde skip 同口径)→ 键整个不在。
    expect("capabilities" in (row ?? {})).toBe(false);
  });

  it("没有显式声明时「清除声明」控件不出现(三态的第三态无需出口)", () => {
    renderDetail(
      draft({ models: [{ id: "m1", enabled: true, vision: "auto" }] }),
    );
    expect(screen.queryByTestId("settings-model-thinking-clear-0")).toBeNull();
  });
});
