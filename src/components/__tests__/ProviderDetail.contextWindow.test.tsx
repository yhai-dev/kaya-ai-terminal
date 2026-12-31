// ProviderDetail 模型级「上下文窗口」编辑(2026-10-21 上下文窗口修复)
// —— 组件级回归锁:
//   1. 输入框显示**精确 token 数**;旁边的徽标给 K/M 人类可读形态;
//   2. 失焦 / 回车才提交(不在每次按键时写草稿 —— 中间态 "1" 不得落成
//      1 token,review I3);
//   3. 支持 K/M 后缀(1024 进制)与纯 token 数;< 1K / 不可解析 → 拒绝,
//      保留上一次的有效值;
//   4. 清空 = 未知(留空 → 下游回退缺省常量)。
//
// 组件是纯展示件(草稿状态由壳持有),故直接渲染 ProviderDetail,
// onDraftChange 用受控 state 接住草稿。

import { describe, it, expect, beforeEach } from "vitest";
import { render, screen, fireEvent, act } from "@testing-library/react";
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

/** 受控渲染:草稿由组件外的 state 持有,便于断言回写结果;
 *  `replace` 供测试外部重建草稿(模拟在线抓取落定的 rebase)。 */
function renderDetail(initial: ProviderDraft = draft()) {
  const seen: ProviderDraft[] = [];
  let replaceImpl: ((d: ProviderDraft) => void) | null = null;
  function Harness() {
    const [state, setState] = useState<ProviderDraft>(initial);
    replaceImpl = setState;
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
  return { ...utils, seen, replace: (d: ProviderDraft) => replaceImpl?.(d) };
}

function ctxInput(i = 0): HTMLInputElement {
  return screen.getByTestId(`settings-model-context-${i}`) as HTMLInputElement;
}

beforeEach(() => {
  invokeMock.mockReset();
  __resetOAuthStatesForTests();
  invokeMock.mockImplementation(() => Promise.resolve(undefined));
});

describe("ProviderDetail 上下文窗口编辑(2026-10-21)", () => {
  it("已有窗口值:输入框显示精确 token 数,徽标显示人类可读形态(1M)", () => {
    renderDetail(
      draft({
        models: [
          { id: "m1", enabled: true, vision: "auto", context_window: 1048576 },
        ],
      }),
    );
    expect(ctxInput().value).toBe("1048576");
    expect(
      screen.getByTestId("settings-model-context-readout-0").textContent,
    ).toBe("1M");
  });

  it("键入只在失焦时提交:中间态不得落成 1 token(review I3)", () => {
    const { seen } = renderDetail();
    const input = ctxInput();
    // 逐字键入 "1M":每次 change 只写编辑期文本,不动草稿。
    fireEvent.change(input, { target: { value: "1" } });
    expect(seen.at(-1)).toBeUndefined();
    fireEvent.change(input, { target: { value: "1M" } });
    expect(seen.at(-1)).toBeUndefined();
    // 失焦才提交。
    fireEvent.blur(input);
    expect(seen.at(-1)?.models[0]?.context_window).toBe(1048576);
  });

  it("256K / 纯 token 数:失焦后写回对应 token 数", () => {
    const { seen } = renderDetail();
    const input = ctxInput();
    fireEvent.change(input, { target: { value: "256K" } });
    fireEvent.blur(input);
    expect(seen.at(-1)?.models[0]?.context_window).toBe(262144);
  });

  it("< 1K 的裸数字被拒绝(保留上一次的有效值,review I3 防呆)", () => {
    const { seen } = renderDetail(
      draft({
        models: [
          { id: "m1", enabled: true, vision: "auto", context_window: 1048576 },
        ],
      }),
    );
    const input = ctxInput();
    fireEvent.change(input, { target: { value: "256" } });
    fireEvent.blur(input);
    expect(seen.at(-1)).toBeUndefined();
    expect(ctxInput().value).toBe("1048576");
  });

  it("不可解析的输入被拒绝,失焦后回弹成上一次的有效值", () => {
    const { seen } = renderDetail(
      draft({
        models: [
          { id: "m1", enabled: true, vision: "auto", context_window: 1048576 },
        ],
      }),
    );
    const input = ctxInput();
    fireEvent.change(input, { target: { value: "abc" } });
    fireEvent.blur(input);
    expect(seen.at(-1)).toBeUndefined();
    expect(ctxInput().value).toBe("1048576");
  });

  it("清空 = 未知(草稿写 null → 落库不写该键)", () => {
    const { seen } = renderDetail(
      draft({
        models: [
          { id: "m1", enabled: true, vision: "auto", context_window: 1048576 },
        ],
      }),
    );
    const input = ctxInput();
    fireEvent.change(input, { target: { value: "" } });
    fireEvent.blur(input);
    expect(seen.at(-1)?.models[0]?.context_window).toBe(null);
  });

  it("键入与失焦之间草稿被重建(行 id 变化)→ 陈旧编辑被丢弃,不落别的模型(review N1)", () => {
    const { seen, replace } = renderDetail(
      draft({ models: [{ id: "m1", enabled: true, vision: "auto" }] }),
    );
    const input = ctxInput();
    // 键入 "1M"(编辑期文本记下 forId = "m1"),尚未提交。
    fireEvent.change(input, { target: { value: "1M" } });
    expect(seen.at(-1)).toBeUndefined();
    // 草稿被外部重建:行 0 变成别的模型(模拟在线抓取落定 rebase)。
    act(() =>
      replace(draft({ models: [{ id: "m2", enabled: true, vision: "auto" }] })),
    );
    fireEvent.blur(input);
    // 陈旧编辑被丢弃:不得提交,也不得落到 m2 上。
    expect(seen.at(-1)).toBeUndefined();
    expect(ctxInput().value).toBe("");
  });
});
