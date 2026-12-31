import { describe, it, expect, beforeEach } from "vitest";
import { invokeMock } from "../../test/setup";
import {
  agentProtocol,
  protocolEndpointUsable,
  agentsInstallRuntime,
  agentsList,
  agentsModelBind,
  agentsModelUnbind,
  agentsUninstall,
  disabledEndpointFor,
  resolveEndpoint,
} from "../agents";
import type { ModelProvider, ProviderModel } from "../modelLibrary";

// 2026-10-16(供应商分层 Task 11):形状换 v2 —— ModelProvider(端点不带
// model)+ ProviderModel(protocols 归属 / enabled)。无 api_key —— key 在
// keychain,resolveEndpoint 不再返回它。
const dualProvider: ModelProvider = {
  id: "p_aaaa0001",
  name: "Kimi Coding Plan",
  chat: {
    base_url: "https://api.kimi.com/coding/v1",
    reasoning_model: null,
    thinking: "auto",
    max_context_messages: null,
  },
  anthropic: { base_url: "https://api.kimi.com/coding" },
  openai: { base_url: "https://api.kimi.com/coding/v1" },
  models: [{ id: "kimi-for-coding" }],
};
const dualModel: ProviderModel = dualProvider.models[0];

beforeEach(() => {
  invokeMock.mockReset();
});

describe("agentsList", () => {
  it("invokes agents_list with no args and returns the result", async () => {
    const fixture = { agents: [], warnings: [] };
    invokeMock.mockResolvedValueOnce(fixture);
    const result = await agentsList();
    // setup.ts 的 invoke mock 是 `(cmd, args) => invokeMock(cmd, args)` —
    // 无参 command 第二参显式为 undefined（同 probeEnv/getAppInfo 的
    // singleton 例外写法，见 tauri-wrappers.test.ts）。
    expect(invokeMock).toHaveBeenCalledWith("agents_list", undefined);
    expect(result).toEqual(fixture);
  });
});

describe("agentsUninstall", () => {
  // 2026-08-27:wire 回归 —— camelCase 参数名(Tauri 2 默认转换)与命令名锁死。
  it("invokes agents_uninstall with agentId", async () => {
    invokeMock.mockResolvedValueOnce({
      agent_id: "claude-code",
      method: "npm",
      command: "npm uninstall -g @anthropic-ai/claude-code",
    });
    await agentsUninstall("claude-code");
    expect(invokeMock).toHaveBeenCalledWith("agents_uninstall", { agentId: "claude-code" });
  });
});

describe("agentsInstallRuntime", () => {
  // 2026-09-12:nvm 多版本分叉的一键修复 —— 顶层参数名 camelCase
  // (tauri-macros 默认映射),命令名 / 参数形状漂移 = 修复按钮静默失效。
  it("invokes agents_install_runtime with agentId", async () => {
    invokeMock.mockResolvedValueOnce({
      agent_id: "claude-code",
      method: "npm",
      command: "/nvm/v24/bin/npm install -g @anthropic-ai/claude-code",
    });
    await agentsInstallRuntime("claude-code");
    expect(invokeMock).toHaveBeenCalledWith("agents_install_runtime", {
      agentId: "claude-code",
    });
  });
});

describe("agentsModelBind", () => {
  // 2026-09-10 agent 配置归属收敛 §3.4:前端只传「选哪条 provider 的哪个
  // 模型」——base_url / model / api_key 全由 Rust 从库 + keychain 解析,
  // 不再跨越 IPC。顶层参数名是 camelCase(tauri-macros 2.x 默认把 Rust 的
  // agent_id / provider_id / model_id 映射成 agentId / providerId /
  // modelId,与 agents_model_config_get 同款)。
  // 2026-10-16(Task 6/7):入参从 entryId 换 {providerId, modelId}。
  it("invokes agents_model_bind with agentId + providerId + modelId and returns status + warnings", async () => {
    const status = {
      supported: true,
      base_url: "http://127.0.0.1:19737",
      model: "kaya/deepseek",
      has_api_key: true,
      config_path: "/Users/u/.claude/settings.json",
      entry_id: "p_ab12cd34",
      model_id: "deepseek-v4-flash",
      entry_key_present: true,
    };
    // 2026-10-07 review P2:wire 形状是 `{ status, warnings }`。
    invokeMock.mockResolvedValueOnce({ status, warnings: [] });
    const result = await agentsModelBind("claude-code", "p_ab12cd34", "deepseek-v4-flash");
    expect(invokeMock).toHaveBeenCalledWith("agents_model_bind", {
      agentId: "claude-code",
      providerId: "p_ab12cd34",
      modelId: "deepseek-v4-flash",
    });
    expect(result).toEqual({ status, warnings: [] });
  });
});

describe("agentProtocol", () => {
  it("maps agents to their protocol", () => {
    expect(agentProtocol("claude-code")).toBe("anthropic");
    expect(agentProtocol("kimi-code")).toBe("openai");
    expect(agentProtocol("opencode")).toBe("openai");
    expect(agentProtocol("codex")).toBe("openai");
    expect(agentProtocol("some-gui-tool")).toBeNull();
  });
});

describe("resolveEndpoint", () => {
  it("resolves the endpoint matching the agent protocol(v2:model 取自 ProviderModel)", () => {
    expect(resolveEndpoint(dualProvider, dualModel, "claude-code")).toEqual({
      base_url: "https://api.kimi.com/coding",
      model: "kimi-for-coding",
    });
    expect(resolveEndpoint(dualProvider, dualModel, "codex")).toEqual({
      base_url: "https://api.kimi.com/coding/v1",
      model: "kimi-for-coding",
    });
  });
  it("returns null when the provider lacks the agent's endpoint side", () => {
    const onlyOpenai: ModelProvider = { ...dualProvider, anthropic: null };
    expect(resolveEndpoint(onlyOpenai, dualModel, "claude-code")).toBeNull();
    expect(resolveEndpoint(onlyOpenai, dualModel, "kimi-code")).not.toBeNull();
  });
  // 2026-09-10 实施中修订:openai 端点缺失时回退 chat 端点 —— 「在
  // Settings 里配一次模型」的 provider 也能直接服务 kimi-code / opencode /
  // codex(chat 端点本身就是 OpenAI 兼容 chat-completions 语义);
  // anthropic 侧不回退(协议不通)。
  it("falls back to the chat endpoint for openai-protocol agents", () => {
    const chatOnly: ModelProvider = {
      id: "p_bbbb0002",
      name: "DeepSeek 直连",
      chat: {
        base_url: "https://api.deepseek.com/v1",
        reasoning_model: null,
        thinking: "auto",
        max_context_messages: null,
      },
      anthropic: null,
      openai: null,
      models: [{ id: "deepseek-v4-flash" }],
    };
    const m = chatOnly.models[0];
    const expected = {
      base_url: "https://api.deepseek.com/v1",
      model: "deepseek-v4-flash",
    };
    expect(resolveEndpoint(chatOnly, m, "kimi-code")).toEqual(expected);
    expect(resolveEndpoint(chatOnly, m, "opencode")).toEqual(expected);
    expect(resolveEndpoint(chatOnly, m, "codex")).toEqual(expected);
    // anthropic 协议不回退:claude-code 仍判为「无端点」
    expect(resolveEndpoint(chatOnly, m, "claude-code")).toBeNull();
  });
  it("prefers the dedicated openai endpoint over the chat fallback", () => {
    const both: ModelProvider = {
      ...dualProvider,
      chat: {
        base_url: "https://chat.example/v1",
        reasoning_model: null,
        thinking: "off",
        max_context_messages: null,
      },
    };
    expect(resolveEndpoint(both, dualModel, "codex")).toEqual({
      base_url: "https://api.kimi.com/coding/v1",
      model: "kimi-for-coding",
    });
  });
  it("treats an incomplete chat endpoint as no fallback", () => {
    const brokenChat: ModelProvider = {
      ...dualProvider,
      chat: {
        base_url: "",
        reasoning_model: null,
        thinking: "auto",
        max_context_messages: null,
      },
      openai: null,
    };
    expect(resolveEndpoint(brokenChat, dualModel, "codex")).toBeNull();
  });
  // n2(2026-09-10 复审修复):返回值按 Rust 比对口径 trim —— 库文件被手工
  // 加了空格时,未 trim 会让「Rust 认为一致」而 UI 一直显示 drift。
  it("trims the resolved endpoint (与 Rust 的 trim 比对同口径)", () => {
    const spaced: ModelProvider = {
      ...dualProvider,
      anthropic: { base_url: "  https://api.kimi.com/coding  " },
      openai: { base_url: " https://api.kimi.com/coding/v1 " },
      models: [{ id: " kimi-for-coding " }],
    };
    expect(resolveEndpoint(spaced, spaced.models[0], "claude-code")).toEqual({
      base_url: "https://api.kimi.com/coding",
      model: "kimi-for-coding",
    });
    expect(resolveEndpoint(spaced, spaced.models[0], "codex")).toEqual({
      base_url: "https://api.kimi.com/coding/v1",
      model: "kimi-for-coding",
    });
  });
  it("returns null for incomplete endpoints and unknown agents", () => {
    // chat 显式置 null:dualProvider 自带 chat 切片,不置 null 的话 codex
    // 会走 openai 缺失 → chat 回退,不再是「不可解析」用例。
    const broken: ModelProvider = {
      ...dualProvider,
      chat: null,
      openai: { base_url: "" },
    };
    expect(resolveEndpoint(broken, dualModel, "codex")).toBeNull();
    expect(resolveEndpoint(dualProvider, dualModel, "my-agent")).toBeNull();
  });

  // 2026-11-21(Responses→Chat Task 2):codex 的解析走
  // `gateway_protocol_slice` OpenAiResponses 分支镜像 —— 显式
  // `responses_via_chat=true` 把入站 Responses 改向 Chat 切片(即便原生
  // Responses 端点在);无 Chat 切片时**没有切片**(不得偷偷回原生)。
  it("codex:responses_via_chat 强制改向 Chat 切片;强制但无 Chat → null", () => {
    // 原生 Responses(wire=responses)+ 独立 chat 切片,显式强制 → chat URL。
    const responsesWithChat: ModelProvider = {
      id: "p_resp0001",
      name: "Resp",
      chat: {
        base_url: "https://chat.example/v1",
        reasoning_model: null,
        thinking: "off",
        max_context_messages: null,
      },
      anthropic: null,
      openai: { base_url: "https://api.resp.example/v1", wire: "responses" },
      models: [{ id: "m", responses_via_chat: true }],
    };
    expect(resolveEndpoint(responsesWithChat, responsesWithChat.models[0]!, "codex")).toEqual({
      base_url: "https://chat.example/v1",
      model: "m",
    });
    // 未强制:原生优先,仍是 openai URL。
    const unflagged: ModelProvider = {
      ...responsesWithChat,
      models: [{ id: "m" }],
    };
    expect(resolveEndpoint(unflagged, unflagged.models[0]!, "codex")).toEqual({
      base_url: "https://api.resp.example/v1",
      model: "m",
    });
    // 强制但无 Chat 切片(openai wire=responses 且 chat 缺失 → Chat 基底
    // 为空)→ 无切片(null),不得偷偷回原生。
    const forcedNoChat: ModelProvider = {
      id: "p_resp0002",
      name: "NoChat",
      chat: null,
      anthropic: null,
      openai: { base_url: "https://api.resp.example/v1", wire: "responses" },
      models: [{ id: "m", responses_via_chat: true }],
    };
    expect(resolveEndpoint(forcedNoChat, forcedNoChat.models[0]!, "codex")).toBeNull();
  });

  // 2026-09-18(E53/E52b):停用切片(`enabled: false`)视同缺席 —— 与 Rust
  // `agent_model_sync::usable_v2` / `resolved_endpoint` 同口径。
  it("treats disabled endpoints as absent (E53/E52b)", () => {
    // anthropic 停用:claude-code 不可解析(无回退)。
    const anthropicOff: ModelProvider = {
      ...dualProvider,
      anthropic: { base_url: "https://api.kimi.com/coding", enabled: false },
    };
    expect(resolveEndpoint(anthropicOff, dualModel, "claude-code")).toBeNull();
    // openai 停用:openai 协议回退 chat(chat 启用时仍可用)。
    const openaiOff: ModelProvider = {
      ...dualProvider,
      openai: { base_url: "https://api.kimi.com/coding/v1", enabled: false },
      chat: {
        base_url: "https://chat.example/v1",
        reasoning_model: null,
        thinking: "off",
        max_context_messages: null,
      },
    };
    expect(resolveEndpoint(openaiOff, dualModel, "kimi-code")).toEqual({
      base_url: "https://chat.example/v1",
      model: "kimi-for-coding",
    });
    // chat 也停用 → 彻底不可解析。
    const bothOff: ModelProvider = {
      ...openaiOff,
      chat: { ...openaiOff.chat!, enabled: false },
    };
    expect(resolveEndpoint(bothOff, dualModel, "kimi-code")).toBeNull();
  });

  // 2026-10-16(v2):模型级闸 —— protocols 不覆盖该协议 / 模型停用 → null
  // (与 Rust `model_protocol_covers` / `model_provider_model_disabled`
  // 绑定校验同口径)。
  it("model-level gates: protocols coverage and enabled flag", () => {
    // protocols 仅 anthropic:openai 族不可解析(即使端点可用)
    const anthropicOnly: ProviderModel = { id: "kimi-for-coding", protocols: ["anthropic"] };
    expect(resolveEndpoint(dualProvider, anthropicOnly, "claude-code")).not.toBeNull();
    expect(resolveEndpoint(dualProvider, anthropicOnly, "kimi-code")).toBeNull();
    // protocols 仅 chat:openai 族可用(chat 归属被 openai 接受),chat 侧同样可用
    const chatOnlyModel: ProviderModel = { id: "kimi-for-coding", protocols: ["chat"] };
    expect(resolveEndpoint(dualProvider, chatOnlyModel, "kimi-code")).not.toBeNull();
    // 模型停用 → 一律不可解析
    const disabled: ProviderModel = { id: "kimi-for-coding", enabled: false };
    expect(resolveEndpoint(dualProvider, disabled, "claude-code")).toBeNull();
    expect(resolveEndpoint(dualProvider, disabled, "kimi-code")).toBeNull();
  });
});

// 2026-09-18(E52b):「端点存在但被停用」与「从未配置」的区分 —— 面板据此
// 给「重新启用」的可行动提示而不是泛泛的「没有端点」。
describe("disabledEndpointFor", () => {
  it("按 agent 协议指出被停用的切片;从未配置 / 未知 agent → null", () => {
    // anthropic 协议:anthropic 停用 → "anthropic"
    const anthropicOff: ModelProvider = {
      ...dualProvider,
      anthropic: { ...dualProvider.anthropic!, enabled: false },
    };
    expect(disabledEndpointFor(anthropicOff, "claude-code")).toBe("anthropic");
    // anthropic 从未配置 → null(面板走 noEndpoint)
    expect(disabledEndpointFor({ ...dualProvider, anthropic: null }, "claude-code")).toBeNull();
    // openai 协议:openai 停用 → "openai"(chat 回退是否可用由调用方判定)
    const openaiOff: ModelProvider = {
      ...dualProvider,
      openai: { ...dualProvider.openai!, enabled: false },
    };
    expect(disabledEndpointFor(openaiOff, "kimi-code")).toBe("openai");
    expect(disabledEndpointFor(openaiOff, "codex")).toBe("openai");
    // openai 缺失时看回退源 chat:chat 停用 → "chat"
    const chatOnlyOff: ModelProvider = {
      id: "p_bbbb0002",
      name: "ChatOnly",
      chat: {
        base_url: "https://api.deepseek.com/v1",
        reasoning_model: null,
        thinking: "auto",
        max_context_messages: null,
        enabled: false,
      },
      anthropic: null,
      openai: null,
      models: [{ id: "deepseek-v4-flash" }],
    };
    expect(disabledEndpointFor(chatOnlyOff, "kimi-code")).toBe("chat");
    // 全部启用 / 未知 agent → null
    expect(disabledEndpointFor(dualProvider, "kimi-code")).toBeNull();
    expect(disabledEndpointFor(dualProvider, "my-agent")).toBeNull();
  });
});

describe("agentsModelUnbind", () => {
  it("invokes agents_model_unbind with agentId and returns the providers", async () => {
    const providers: ModelProvider[] = [];
    invokeMock.mockResolvedValueOnce(providers);
    await expect(agentsModelUnbind("codex")).resolves.toBe(providers);
    expect(invokeMock).toHaveBeenCalledWith("agents_model_unbind", { agentId: "codex" });
  });
});

it("protocolEndpointUsable distinguishes endpoint absence from model protocol coverage", () => {
  const p = { ...dualProvider, models: [{ id: "m", protocols: ["chat"] }] };
  expect(protocolEndpointUsable(p, "claude-code")).toBe(true);
  expect(protocolEndpointUsable({ ...p, anthropic: null }, "claude-code")).toBe(false);
  expect(protocolEndpointUsable({ ...p, openai: null }, "kimi-code")).toBe(true);
  expect(protocolEndpointUsable({ ...p, openai: null, chat: null }, "kimi-code")).toBe(false);
  expect(protocolEndpointUsable(p, "unknown")).toBe(false);
});
