// ProviderDetail 的 ChatGPT 订阅**固定协议契约**只读块(2026-10-28)——
//
// 背景:OpenAI ChatGPT 订阅的唯一上游是
// `https://chatgpt.com/backend-api/codex/responses`,四家 Agent 各走一条
// 协议(Codex 原生 Responses;Kimi Code / OpenCode Chat→Responses;
// Claude Code Anthropic→Responses)。这三个端点与协议由订阅契约固定,
// 设置页**不得**把它们渲染成可编辑 / 可停用的控件(改坏了整条接入就废了)。
//
// 组件级回归锁:
//   1. ChatGPT 条目渲染只读契约块(上游 + 协议映射说明);
//   2. 三家 base URL / 启用开关 / openai wire 控件**不渲染**;
//   3. 只读化**不得**把草稿里的端点数据删掉(草稿仍要照常保存 —— 契约由
//      Rust 写盘漏斗规范,前端不复制 canonical URL);
//   4. 其它 provider 的端点编辑面完全不变(不被牵连)。

import { describe, it, expect, beforeEach } from "vitest";
import { render, screen } from "@testing-library/react";
import { useState, type ComponentProps } from "react";
import { ProviderDetail } from "../settings/models/ProviderDetail";
import type { ProviderDraft } from "../settings/models/providerDraft";
import { invokeMock } from "../../test/setup";
import { __resetOAuthStatesForTests } from "../../lib/oauthStates";

type ProviderDetailProps = ComponentProps<typeof ProviderDetail>;
import {
  __resetProviderCatalogCacheForTests,
  __setProviderCatalogCacheForTests,
} from "../../lib/providerCatalog";

const CHATGPT_UPSTREAM = "https://chatgpt.com/backend-api/codex";

function draft(overrides: Partial<ProviderDraft> = {}): ProviderDraft {
  return {
    id: "p_cgpt0001",
    name: "OpenAI ChatGPT",
    apiKey: "",
    authKind: "oauth",
    preset_id: "openai-chatgpt",
    chat: {
      base_url: CHATGPT_UPSTREAM,
      reasoning_model: null,
      thinking: "auto",
      max_context_messages: 50,
    },
    anthropic: { base_url: CHATGPT_UPSTREAM },
    openai: {
      base_url: CHATGPT_UPSTREAM,
      wire: "responses",
    },
    models: [{ id: "gpt-6.1-sol", enabled: true, vision: "auto" }],
    ...overrides,
  };
}

/** 受控渲染:草稿由组件外的 state 持有(纯展示组件)。
 *
 *  `overrides` 供少数用例覆盖其它 props(如「上次获取失败」/ OAuth 已登录),
 *  默认值与生产壳层一致。 */
function renderDetail(
  initial: ProviderDraft = draft(),
  overrides: Partial<ProviderDetailProps> = {},
) {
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
        {...overrides}
      />
    );
  }
  const utils = render(<Harness />);
  return { ...utils, seen };
}

beforeEach(() => {
  invokeMock.mockReset();
  __resetOAuthStatesForTests();
  __resetProviderCatalogCacheForTests();
  // 目录**同步**注入(模块级共享缓存):组件首帧即可读到 canonical 端点,
  // 不会在测试体内引发异步重渲染(act 警告的来源)。冷启动路径由 e2e 覆盖。
  __setProviderCatalogCacheForTests([
    {
      id: "openai-chatgpt",
      upstream_flavor: "chatgpt_responses",
      name: "OpenAI ChatGPT 订阅(Codex)",
      family: "openai",
      api: CHATGPT_UPSTREAM,
      endpoints: {
        chat: { base_url: CHATGPT_UPSTREAM },
        anthropic: { base_url: CHATGPT_UPSTREAM },
        openai: { base_url: CHATGPT_UPSTREAM, wire: "responses" },
      },
      models: [],
      auth_kinds: ["oauth"],
      hidden: false,
    },
  ]);
  invokeMock.mockImplementation(() => Promise.resolve(undefined));
});

describe("ProviderDetail ChatGPT 订阅契约(只读)", () => {
  it("渲染只读契约块:上游 + 三家协议映射说明", () => {
    renderDetail();
    const panel = screen.getByTestId("settings-chatgpt-contract");
    expect(panel.textContent).toContain("ChatGPT");
    // 上游端点(目录 canonical 值)。
    expect(screen.getByTestId("settings-chatgpt-upstream").textContent).toBe(
      CHATGPT_UPSTREAM,
    );
    // 三家 agent 的协议映射说明。
    expect(panel.textContent).toContain("Codex");
    expect(panel.textContent).toContain("Responses");
    expect(panel.textContent).toContain("Kimi Code");
    expect(panel.textContent).toContain("OpenCode");
    expect(panel.textContent).toContain("Claude Code");
    expect(panel.textContent).toContain("Anthropic");
  });

  it("不再渲染三家可编辑 / 可停用的端点控件", () => {
    renderDetail();
    expect(screen.queryByTestId("settings-base-url")).toBeNull();
    expect(screen.queryByTestId("settings-anthropic-base-url")).toBeNull();
    expect(screen.queryByTestId("settings-openai-base-url")).toBeNull();
    expect(screen.queryByTestId("settings-chat-enabled")).toBeNull();
    expect(screen.queryByTestId("settings-anthropic-enabled")).toBeNull();
    expect(screen.queryByTestId("settings-openai-enabled")).toBeNull();
    expect(screen.queryByTestId("settings-openai-wire")).toBeNull();
  });

  // 2026-11-21(Responses→Chat Task 2):ChatGPT 订阅的入站 Responses 恒走
  // 原生(固定契约),模型行的「Responses 经 Chat 转发」开关不渲染 ——
  // 即使未规范化的草稿/库行带了偏好键,UI 也不显示、保存侧由 Rust 复位。
  it("ChatGPT 模型行不渲染「Responses 经 Chat 转发」开关(即便行上有偏好键)", () => {
    renderDetail(draft({ models: [{ id: "gpt-6.1-sol", enabled: true, vision: "auto", responses_via_chat: true }] }));
    expect(screen.queryByTestId("settings-model-responses-via-chat-0")).toBeNull();
  });

  it("只读化不删草稿里的端点数据(草稿仍照常保存,契约由 Rust 规范)", () => {
    const { seen } = renderDetail();
    // 只读化是**渲染层**的事:组件不应因为隐藏控件而改写草稿。
    expect(seen).toHaveLength(0);
    // 保存入口仍在(用户仍能保存 —— 保存走壳侧,草稿数据不被 UI 删掉)。
    expect(screen.getByTestId("settings-detail-save")).toBeTruthy();
  });

  it("其它 provider 的端点编辑面不受影响", () => {
    renderDetail(
      draft({
        id: "p_plain001",
        name: "DeepSeek",
        preset_id: "deepseek",
        authKind: "api_key",
      }),
    );
    // 非 ChatGPT 条目没有契约块(目录冷启动后仍没有)。
    expect(screen.queryByTestId("settings-chatgpt-contract")).toBeNull();
    expect(screen.getByTestId("settings-base-url")).toBeTruthy();
    expect(screen.getByTestId("settings-anthropic-enabled")).toBeTruthy();
    expect(screen.getByTestId("settings-openai-enabled")).toBeTruthy();
    expect(screen.getByTestId("settings-openai-wire")).toBeTruthy();
  });

  // 2026-10-28(review M2):oauth-only 判定不能只靠目录缓存 —— ChatGPT 订阅
  // 的认证方式固定为 OAuth,目录缓存冷启动 / 加载失败时必须同样没有
  // `api_key` 选项(否则用户能切到一个永远登录不了的形态;Rust 写盘漏斗
  // 另有哨兵兜底)。
  it("目录缓存缺失时 oauth-only 仍不提供 api_key 选项", () => {
    __resetProviderCatalogCacheForTests(); // 未加载不能当成已确认无契约
    renderDetail();
    const select = screen.getByTestId("settings-auth-kind") as HTMLSelectElement;
    const values = Array.from(select.options).map((option) => option.value);
    expect(values).not.toContain("api_key");
    expect(values).toContain("oauth");
  });

  // 2026-10-28(复审 Important #2 / Minor #10):static-only 条目的模型面
  // **没有在线端点** —— 「测试连接」与「刷新模型」都必须零网络,且给的是
  // 中性说明(「模型来自内置目录」),不是假失败(网络不可达 / HTTP 404 /
  // 上次获取失败 / 目录快照可能滞后)。
  it("测试连接对 static-only 条目禁用并给中性说明(OAuth 已登录也不探)", () => {
    renderDetail(
      draft(),
      {
        oauthStatus: {
          provider_id: "p_cgpt0001",
          state: "authorized",
          user_code: null,
          verification_url: null,
          error: null,
        },
      },
    );
    const btn = screen.getByTestId(
      "settings-test-connection",
    ) as HTMLButtonElement;
    expect(btn.disabled).toBe(true);
    const hint = screen.getByTestId("settings-test-connection-result");
    expect(hint.textContent).toContain("内置目录");
    expect(hint.textContent).not.toContain("网络");
    expect(hint.textContent).not.toContain("HTTP");
  });

  it("static-only 条目无在线发现入口:状态行说明内置目录,不显示假失败", () => {
    // 历史库里可能残留一条 static-only 的 fetch error(旧版写过)——
    // 详情页不得把它当失败展示。
    renderDetail(draft(), {
      modelsFetchError: "model_fetch_static_catalog_only",
    });
    expect(screen.queryByTestId("settings-models-discover")).toBeNull();
    const status = screen.getByTestId("settings-models-fetched").textContent ?? "";
    expect(status).toContain("内置目录");
    expect(status).not.toContain("上次获取失败");
    expect(status).not.toContain("尚未获取");
    // 「目录快照,可能滞后」对编译期静态目录是假信息 → 不渲染。
    expect(screen.queryByTestId("settings-models-catalog-fallback")).toBeNull();
  });
});

it("冷启动先显示目录占位,落定后只显示 canonical URL", async () => {
  __resetProviderCatalogCacheForTests();
  let finish!: (rows: unknown[]) => void;
  invokeMock.mockImplementation((cmd) => cmd === "provider_catalog_list"
    ? new Promise((resolve) => { finish = resolve; }) : Promise.resolve(undefined));
  renderDetail();
  expect(screen.getByTestId("settings-catalog-loading").textContent).toContain("加载");
  expect(screen.queryByTestId("settings-openai-base-url")).toBeNull();
  finish([{ id: "openai-chatgpt", upstream_flavor: "chatgpt_responses", name: "Test", family: "openai", api: CHATGPT_UPSTREAM, endpoints: { openai: { base_url: CHATGPT_UPSTREAM } }, models: [], auth_kinds: ["oauth"], hidden: false }]);
  expect((await screen.findByTestId("settings-chatgpt-upstream")).textContent).toBe(CHATGPT_UPSTREAM);
});
