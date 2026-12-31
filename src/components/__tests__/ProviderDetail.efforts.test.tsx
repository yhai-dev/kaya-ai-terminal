// ProviderDetail 模型行「思考档位」+「能力」(2026-10-24)组件级回归锁:
//   1. 档位 chip 组只在思考能力有效时出现;勾选态取**有效档位**
//      (显式声明 → 目录蒸馏,即 `effective_thinking_efforts`);
//   2. 点 chip 把当前生效集合固化成**显式声明** `thinking_efforts`(按词表
//      定序),取消到空 = 回到「按目录自动判断」;默认档必须在集合内;
//   3. 能力:video_in / audio_in 可勾写 `capabilities`;图片 / 工具是派生
//      只读(与服务端 `projection_capabilities` 同一条派生规则)。

import { describe, it, expect, beforeEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { useState } from "react";
import { ProviderDetail } from "../settings/models/ProviderDetail";
import type { ProviderDraft } from "../settings/models/providerDraft";
import { invokeMock } from "../../test/setup";
import { __resetOAuthStatesForTests } from "../../lib/oauthStates";
import {
  __resetProviderCatalogCacheForTests,
  __setProviderCatalogCacheForTests,
} from "../../lib/providerCatalog";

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

beforeEach(() => {
  invokeMock.mockReset();
  invokeMock.mockImplementation(() => Promise.resolve(undefined));
  __resetOAuthStatesForTests();
  __setProviderCatalogCacheForTests([]);
});

describe("ProviderDetail 模型行「思考档位」", () => {
  it("思考能力无效 → 不渲染档位控件(不去声明模型不认的档位)", () => {
    renderDetail(
      draft({
        models: [
          { id: "m1", enabled: true, vision: "auto", effective_thinking: false },
        ],
      }),
    );
    expect(screen.queryByTestId("settings-model-efforts-label-0")).toBeNull();
  });

  it("未声明时 chip 勾选态取有效档位(目录蒸馏),并显示「按目录自动判断」", () => {
    __setProviderCatalogCacheForTests([{ id: "catalog-test", name: "Test", family: "openai", api: draft().chat?.base_url ?? null, endpoints: {}, auth_kinds: ["api_key"], hidden: false, models: [{id: "m1", thinking_efforts: ["low", "high", "max"]}] }]);
    renderDetail(
      draft({
        models: [
          {
            id: "m1",
            enabled: true,
            vision: "auto",
            effective_thinking: true,
            effective_thinking_efforts: ["low", "high", "max"],
          },
        ],
      }),
    );
    expect(
      (screen.getByTestId("settings-model-effort-0-low") as HTMLButtonElement).getAttribute(
        "aria-pressed",
      ),
    ).toBe("true");
    expect(
      (screen.getByTestId("settings-model-effort-0-medium") as HTMLButtonElement).getAttribute(
        "aria-pressed",
      ),
    ).toBe("false");
    expect(screen.getByTestId("settings-model-efforts-auto-0")).toBeTruthy();
  });

  it("点 chip → 把生效集合固化成显式声明(按词表定序)", () => {
    __setProviderCatalogCacheForTests([{ id: "catalog-test", name: "Test", family: "openai", api: draft().chat?.base_url ?? null, endpoints: {}, auth_kinds: ["api_key"], hidden: false, models: [{id: "m1", thinking_efforts: ["high", "low"]}] }]);
    const { seen } = renderDetail(
      draft({
        models: [
          {
            id: "m1",
            enabled: true,
            vision: "auto",
            effective_thinking: true,
            effective_thinking_efforts: ["high", "low"],
          },
        ],
      }),
    );
    fireEvent.click(screen.getByTestId("settings-model-effort-0-medium"));
    expect(seen.at(-1)?.models[0]?.thinking_efforts).toEqual(["low", "medium", "high"]);
  });

  it("取消到空 → thinking_efforts 空表(回到按目录自动判断)", () => {
    const { seen } = renderDetail(
      draft({
        models: [
          {
            id: "m1",
            enabled: true,
            vision: "auto",
            effective_thinking: true,
            thinking_efforts: ["high"],
          },
        ],
      }),
    );
    fireEvent.click(screen.getByTestId("settings-model-effort-0-high"));
    expect(seen.at(-1)?.models[0]?.thinking_efforts).toEqual([]);
  });

  it("选默认档 → 固化成档位集合 + 写 thinking_default", () => {
    __setProviderCatalogCacheForTests([{ id: "catalog-test", name: "Test", family: "openai", api: draft().chat?.base_url ?? null, endpoints: {}, auth_kinds: ["api_key"], hidden: false, models: [{id: "m1", thinking_efforts: ["low", "high"]}] }]);
    const { seen } = renderDetail(
      draft({
        models: [
          {
            id: "m1",
            enabled: true,
            vision: "auto",
            effective_thinking: true,
            effective_thinking_efforts: ["low", "high"],
          },
        ],
      }),
    );
    fireEvent.change(screen.getByTestId("settings-model-effort-default-0"), {
      target: { value: "high" },
    });
    const row = seen.at(-1)?.models[0];
    expect(row?.thinking_efforts).toEqual(["low", "high"]);
    expect(row?.thinking_default).toBe("high");
  });
});

describe("ProviderDetail 模型行「能力」", () => {
  it("勾选视频输入 → 写 capabilities(video_in),并按词表定序", () => {
    const { seen } = renderDetail(
      draft({
        models: [{ id: "m1", enabled: true, vision: "auto" }],
      }),
    );
    fireEvent.click(screen.getByTestId("settings-model-capability-video-0"));
    expect(seen.at(-1)?.models[0]?.capabilities).toEqual(["video_in"]);
  });

  it("已声明视频 → 取消勾选后从 capabilities 移除", () => {
    const { seen } = renderDetail(
      draft({
        models: [
          {
            id: "m1",
            enabled: true,
            vision: "auto",
            capabilities: ["video_in", "audio_in"],
          },
        ],
      }),
    );
    fireEvent.click(screen.getByTestId("settings-model-capability-video-0"));
    expect(seen.at(-1)?.models[0]?.capabilities).toEqual(["audio_in"]);
  });

  it("图片能力是派生只读:vision=on 时勾选且不可编辑", () => {
    renderDetail(
      draft({
        models: [{ id: "m1", enabled: true, vision: "on" }],
      }),
    );
    const boxes = screen
      .getAllByRole("checkbox")
      .filter((el) => (el as HTMLInputElement).disabled);
    expect(boxes.length).toBeGreaterThanOrEqual(2); // 图片 + 工具调用
    expect(boxes.some((el) => (el as HTMLInputElement).checked)).toBe(true);
  });

  it("无 preset 时也加载目录,自动视觉解释使用同一份有效能力", async () => {
    __resetProviderCatalogCacheForTests();
    invokeMock.mockImplementation(async (cmd) => {
      if (cmd === "provider_catalog_list") {
        return [
          {
            id: "acme",
            name: "Acme",
            family: "openai",
            api: draft().chat?.base_url ?? null,
            endpoints: { chat: { base_url: "https://api.example.com/v1" } },
            models: [{ id: "gpt-4o", input_modalities: ["text"] }],
            auth_kinds: ["api_key"],
            hidden: false,
          },
        ];
      }
      return undefined;
    });
    renderDetail(draft({ models: [{ id: "gpt-4o", enabled: true, vision: "auto" }] }));
    await waitFor(() => {
      expect(screen.getByTestId("settings-model-vision-resolved-0").textContent).toBe(
        "自动判定:不支持",
      );
    });
  });
});

describe("ProviderDetail 清除思考声明", () => {
  it("同时清除显式布尔、档位、默认档与思考能力词条", () => {
    const { seen } = renderDetail(
      draft({
        models: [
          {
            id: "reasoner",
            enabled: true,
            vision: "auto",
            thinking: true,
            capabilities: ["thinking", "video_in"],
            thinking_efforts: ["low", "high"],
            thinking_default: "high",
            effective_thinking: true,
            effective_thinking_efforts: ["low", "high"],
          },
        ],
      }),
    );
    fireEvent.click(screen.getByTestId("settings-model-thinking-clear-0"));
    const row = seen.at(-1)?.models[0]!;
    expect(row.thinking).toBeUndefined();
    expect(row.thinking_efforts).toBeUndefined();
    expect(row.thinking_default).toBeUndefined();
    expect(row.effective_thinking_efforts).toBeUndefined();
    expect(row.capabilities).toEqual(["video_in"]);
  });
});


describe("minor Task4 草稿目录重算", () => {
  it("真实库有效副本不能在取消最后显式 chip 后复活", () => {
    __setProviderCatalogCacheForTests([{
      id: "test-preset", name: "Test", family: "openai", api: null,
      endpoints: {}, auth_kinds: ["api_key"], hidden: false,
      models: [{ id: "test-model", thinking_efforts: ["low", "medium"] }],
    }]);
    renderDetail(draft({ preset_id: "test-preset", models: [{
      id: "test-model", enabled: true, vision: "auto", thinking: true, thinking_efforts: ["high"],
      effective_thinking_efforts: ["high"],
    }] }));
    fireEvent.click(screen.getByTestId("settings-model-effort-0-high"));
    expect(screen.getByTestId("settings-model-effort-0-high").getAttribute("aria-pressed")).toBe("false");
    expect(screen.getByTestId("settings-model-effort-0-low").getAttribute("aria-pressed")).toBe("true");
  });
  it("只有档位或默认档声明也可清除", () => {
    renderDetail(draft({ models: [{ id: "test-model", enabled: true, vision: "auto", thinking_efforts: ["high"], thinking_default: "high" }] }));
    fireEvent.click(screen.getByTestId("settings-model-thinking-clear-0"));
    expect(screen.queryByTestId("settings-model-thinking-clear-0")).toBeNull();
  });
});
