// SettingsModels 供应商分层 UI 测试(2026-10-16 模型供应商分层重构
// Task 12,重写)—— 左栏供应商列表 + 右栏详情(认证 / 协议端点 / 模型列表
// 三区)+ 目录选择器(PresetPicker)的组件级覆盖:
//   - 目录选择器添加 OpenCode Go → 详情出现预填端点与模型(source:"auto",
//     preset_id 定格),输 key 保存走 model_library_upsert;
//   - 改 key / 清 key 走 upsert 的 apiKey / clearApiKey 参数;
//   - 删除 provider 走 ConfirmDialog(askConfirm → resolveConfirm);
//   - 模型行增删 / enabled / vision 三态;脏草稿切换确认闸。
// 状态卡(状态点 / 绑定标签)与用量行接线在 SettingsModels.statusCard /
// SettingsModels.usage 两个文件,这里不重复。

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { createRef } from "react";
import { SettingsModels, type SettingsModelsHandle } from "../SettingsModels";
import { ModelSwitcher } from "../ModelSwitcher";
import { runAgent } from "../../lib/llm";
import { getDraftLeave, resolveDraftLeave } from "../../lib/navigationDrafts";
import { useStore, builtinModelProfile, type ModelProfile } from "../../lib/store";
import { subscribeToasts, clearAllToasts, type Toast } from "../../lib/toast";
import { acquireLegacyChatSource, releaseLegacyChatSource } from "../../lib/secrets";
import { migrateChatProfilesToLibrary } from "../../lib/modelProfiles";
import { useAuth } from "../../lib/auth";
import { __resetAgentsCacheForTests } from "../../lib/agentsCache";
import { __resetModelUsageForTests } from "../../lib/modelUsage";
import { getCurrentConfirm, resolveConfirm } from "../../lib/confirmDialog";
import { invokeMock } from "../../test/setup";
import {
  providersToProfiles,
  profileToProvider,
  type ModelProvider,
  type ModelProviderEdit,
} from "../../lib/modelLibrary";
import type { CatalogProvider } from "../../lib/providerCatalog";

/** 既有库 provider(chat 单切片 + 单模型)。 */
const PROVIDER_DS: ModelProvider = {
  id: "p_aaaa0001",
  name: "DeepSeek 官方",
  chat: {
    base_url: "https://api.deepseek.com/v1",
    reasoning_model: null,
    thinking: "off",
    max_context_messages: 50,
  },
  anthropic: null,
  openai: null,
  models: [{ id: "deepseek-flash" }],
};

/** 目录 fixture:featured 排序键小在前;opencode-go 是 Task 12 的
 *  关键新增入口(协议端点 + 模型快照全部来自目录)。 */
const CATALOG: CatalogProvider[] = [
  {
    id: "openai-chatgpt", name: "ChatGPT", family: "openai",
    upstream_flavor: "chatgpt_responses",
    api: "https://chatgpt.com/backend-api/codex",
    endpoints: { openai: { base_url: "https://chatgpt.com/backend-api/codex", wire: "responses" } },
    models: [{ id: "old" }, { id: "gpt-6.2-sol", thinking: true }, { id: "gpt-6.2-astra", thinking: true }], auth_kinds: ["oauth"], hidden: false,
    oauth: { flow: "browser_loopback", coming: false },
  },
  {
    id: "opencode-go",
    name: "OpenCode Go",
    family: "openai",
    api: "https://opencode.ai/inference/go/openai/v1",
    endpoints: {
      chat: { base_url: "https://opencode.ai/inference/go/openai/v1" },
      openai: { base_url: "https://opencode.ai/inference/go/openai/v1" },
    },
    models: [
      { id: "kimi-k3", vision: true, thinking: true },
      { id: "glm-5.3" },
    ],
    auth_kinds: ["api_key"],
    hidden: false,
  },
  {
    id: "deepseek",
    name: "DeepSeek",
    family: "openai",
    api: "https://api.deepseek.com/v1",
    endpoints: {
      chat: { base_url: "https://api.deepseek.com/v1" },
      anthropic: { base_url: "https://api.deepseek.com/anthropic" },
      openai: { base_url: "https://api.deepseek.com/v1", wire: "both" },
    },
    models: [{ id: "deepseek-flash" }],
    featured: 10,
    auth_kinds: ["api_key"],
    hidden: false,
  },
  {
    id: "zz-last",
    name: "ZZ Last",
    family: "openai",
    api: "https://zz.example.com/v1",
    endpoints: { chat: { base_url: "https://zz.example.com/v1" } },
    models: [],
    featured: 1,
    auth_kinds: ["api_key"],
    hidden: false,
  },
];

interface UpsertCall {
  provider: ModelProvider & { preset_id?: string | null };
  apiKey: string | null;
  clearApiKey: boolean;
  edit: ModelProviderEdit;
}

function upsertCalls(): UpsertCall[] {
  return invokeMock.mock.calls
    .filter(([cmd]) => cmd === "model_library_upsert")
    .map(([, args]) => args as UpsertCall);
}

/** 模拟 Rust 读路径:库文件不落 `effective_thinking`,列表 / upsert 返回
 *  时按「显式声明 > capabilities 思考词条 > 目录蒸馏」填有效值(review
 *  B2 的回归测试依赖它 —— 前端回灌草稿必须取重读后的库镜像)。mock 只
 *  模拟前两层,mock 目录蒸馏不在本函数职责内。 */
function withEffectiveThinking(p: ModelProvider): ModelProvider {
  return {
    ...p,
    models: p.models.map((m) => ({
      ...m,
      effective_thinking:
        m.thinking ??
        (m.capabilities?.some(
          (c) => c === "thinking" || c === "always_thinking",
        ) ??
          false),
    })),
  };
}

/** 默认 IPC:库列表 / 总览 / 目录 / upsert(回显传入的 provider)。
 *  库内容用可变的 current —— delete / upsert 后 list 重读要与之一致。 */
function mockIpc(providers: ModelProvider[] = [PROVIDER_DS]) {
  let current = [...providers];
  const records = new Map<string, { revision: string; excluded_model_ids: string[] }>();
  const record = (id: string) => records.get(id) ?? { revision: "legacy-v2", excluded_model_ids: [] };
  let revision = 0;
  invokeMock.mockImplementation((cmd: string, args?: unknown) => {
    if (cmd === "model_library_list") {
      return Promise.resolve(current.map(withEffectiveThinking));
    }
    if (cmd === "model_library_editor_get") {
      const id = (args as { providerId: string }).providerId;
      const p = current.find((row) => row.id === id);
      return p ? Promise.resolve({ provider: withEffectiveThinking(p), ...record(id) }) : Promise.reject("model_provider_edit_conflict");
    }
    if (cmd === "model_library_overview") {
      return Promise.resolve({ bindings: {}, key_present: {} });
    }
    if (cmd === "agents_list") return Promise.resolve({ agents: [], warnings: [] });
    if (cmd === "provider_catalog_list") return Promise.resolve(CATALOG);
    if (cmd === "provider_catalog_contracts") return Promise.resolve(CATALOG.flatMap((p) =>
      p.upstream_flavor ? [{ id: p.id, upstream_flavor: p.upstream_flavor }] : []));
    if (cmd === "model_library_upsert") {
      const { provider: p, edit } = args as UpsertCall;
      const old = current.find((row) => row.id === p.id);
      const meta = record(p.id);
      if (edit.kind === "create" ? !!old : !old || edit.expected_revision !== meta.revision) return Promise.reject("model_provider_edit_conflict");
      const ids = new Set(p.models.map((m) => m.id));
      const restored = edit.kind === "update" ? edit.restore_model_ids : [];
      if (meta.excluded_model_ids.some((id) => ids.has(id) && !restored.includes(id))) return Promise.reject("model_provider_restore_required");
      records.set(p.id, { revision: `revision-${++revision}`, excluded_model_ids: [...new Set([...meta.excluded_model_ids,
        ...old?.models.map((m) => m.id) ?? []])].filter((id) => !ids.has(id)).sort() });
      const stored = { ...p, auth_kind: p.auth_kind ?? old?.auth_kind, id: p.id || "p_new00001" };
      current = [...current.filter((x) => x.id !== stored.id), stored];
      return Promise.resolve({
        providers: current.map(withEffectiveThinking),
        warnings: [],
      });
    }
    if (cmd === "model_library_delete") {
      const { id, expectedRevision } = args as { id: string; expectedRevision: string };
      if (expectedRevision !== record(id).revision) return Promise.reject("model_provider_edit_conflict");
      records.delete(id);
      current = current.filter((x) => x.id !== id);
      return Promise.resolve(current);
    }
    return Promise.resolve(undefined);
  });
}

beforeEach(() => {
  localStorage.clear();
  __resetAgentsCacheForTests();
  __resetModelUsageForTests();
  useStore.setState({
    modelProfiles: [builtinModelProfile()],
    modelLibraryProviders: [PROVIDER_DS],
    activeModelId: "builtin",
    removedChatModelId: null,
  });
  useAuth.setState({ snapshot: null, settled: true });
  invokeMock.mockReset();
  mockIpc();
});

afterEach(() => {
  // 悬挂的确认框(取消路径用例不消费)会污染下一个用例。
  if (getCurrentConfirm()) resolveConfirm(false);
  resolveDraftLeave("continue");
});

describe("SettingsModels 分层 UI(Task 12)", () => {
  it("左栏渲染内置 + 库供应商行(名称 + 模型数 + key 状态点)", async () => {
    render(<SettingsModels />);
    expect(await screen.findByTestId("settings-profile-item-builtin")).toBeTruthy();
    const row = await screen.findByTestId("settings-profile-item-p_aaaa0001");
    expect(row.textContent).toContain("DeepSeek 官方");
    // 模型数徽标(1 个模型)
    const count = await screen.findByTestId("settings-entry-models-p_aaaa0001");
    expect(count.textContent).toContain("1");
    // key 状态点:overview key_present 缺省 false → 灰点
    const dot = await screen.findByTestId("settings-entry-status-p_aaaa0001");
    await waitFor(() => expect(dot.className).toContain("status-dot--off"));
  });

  it("目录选择器:featured 排序在前 + 搜索过滤;选中 OpenCode Go 即实例化(端点 / 模型预填,preset_id 定格),保存走 upsert", async () => {
    render(<SettingsModels />);
    // 「+ 添加供应商」入口打开目录选择器
    fireEvent.click(await screen.findByTestId("settings-profile-add"));
    const picker = await screen.findByTestId("settings-preset-picker");
    // featured 排序:zz-last(featured=1)排在 deepseek(featured=10)与
    // opencode-go(无 featured)之前。目录条目经 invoke 异步加载,picker
    // 容器先出现、条目后到——必须等落定再读(CI 慢 runner 上直接读拿到 [])。
    let items: (string | null)[] = [];
    await waitFor(() => {
      items = Array.from(
        picker.querySelectorAll("[data-testid^='settings-preset-item-']"),
      ).map((el) => el.getAttribute("data-testid"));
      expect(items).toEqual([
        "settings-preset-item-zz-last",
        "settings-preset-item-deepseek",
        "settings-preset-item-openai-chatgpt",
        "settings-preset-item-opencode-go",
      ]);
    });
    // 搜索全目录:按名称 / id 过滤
    fireEvent.change(screen.getByTestId("settings-preset-search"), {
      target: { value: "opencode" },
    });
    expect(screen.queryByTestId("settings-preset-item-opencode-go")).toBeTruthy();
    expect(screen.queryByTestId("settings-preset-item-deepseek")).toBeNull();
    // 选中即实例化:详情三区出现预填内容
    fireEvent.click(screen.getByTestId("settings-preset-item-opencode-go"));
    expect(screen.queryByTestId("settings-preset-picker")).toBeNull();
    const name = (await screen.findByTestId("settings-profile-name")) as HTMLInputElement;
    expect(name.value).toBe("OpenCode Go");
    const chatUrl = screen.getByTestId("settings-base-url") as HTMLInputElement;
    expect(chatUrl.value).toBe("https://opencode.ai/inference/go/openai/v1");
    const openaiUrl = screen.getByTestId("settings-openai-base-url") as HTMLInputElement;
    expect(openaiUrl.value).toBe("https://opencode.ai/inference/go/openai/v1");
    // 目录模型快照预填:source 徽标 auto;vision:true → 「支持」,缺省 → 「自动」
    const m0 = screen.getByTestId("settings-model-id-0") as HTMLInputElement;
    const m1 = screen.getByTestId("settings-model-id-1") as HTMLInputElement;
    expect(m0.value).toBe("kimi-k3");
    expect(m1.value).toBe("glm-5.3");
    expect((screen.getByTestId("settings-model-vision-0") as HTMLSelectElement).value).toBe("on");
    expect((screen.getByTestId("settings-model-vision-1") as HTMLSelectElement).value).toBe("auto");
    // 目录 thinking:true → 思考声明勾选(2026-10-22);glm-5.3 无该键 → 未勾。
    expect(
      (screen.getByTestId("settings-model-thinking-0") as HTMLInputElement).checked,
    ).toBe(true);
    expect(
      (screen.getByTestId("settings-model-thinking-1") as HTMLInputElement).checked,
    ).toBe(false);
    expect(screen.getByTestId("settings-model-source-0").textContent).toBeTruthy();
    // 输 key 保存 → upsert:preset_id 定格、models 带 source:"auto"
    fireEvent.change(screen.getByTestId("settings-api-key"), {
      target: { value: "sk-go" },
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    const calls = upsertCalls();
    expect(calls.length).toBe(1);
    expect(calls[0]!.apiKey).toBe("sk-go");
    expect(calls[0]!.clearApiKey).toBe(false);
    expect(calls[0]!.provider.preset_id).toBe("opencode-go");
    expect(calls[0]!.provider.chat?.base_url).toBe("https://opencode.ai/inference/go/openai/v1");
    expect(calls[0]!.provider.openai?.base_url).toBe("https://opencode.ai/inference/go/openai/v1");
    expect(calls[0]!.provider.models).toEqual([
      { id: "kimi-k3", vision: "on", source: "auto", capabilities: ["thinking"] },
      { id: "glm-5.3", source: "auto" },
    ]);
  });

  // 2026-10-22 review B2:保存成功后草稿回灌必须取**重读后的库镜像**
  // (Rust 读路径填好的 effective_thinking),不能取归一化载荷 —— 后者按
  // 写库口径剥掉了计算字段,目录 thinking:true 的预设会在保存瞬间把
  // 「思考」复选框翻成未勾选(与系统实际行为相反),切走再切回才恢复。
  it.each([false, true])("保存后「思考」勾选态不回退(库重读失败=%s)", async (readFails) => {
    render(<SettingsModels />);
    fireEvent.click(await screen.findByTestId("settings-profile-add"));
    await screen.findByTestId("settings-preset-picker");
    await waitFor(() =>
      expect(screen.queryByTestId("settings-preset-item-opencode-go")).toBeTruthy(),
    );
    fireEvent.click(screen.getByTestId("settings-preset-item-opencode-go"));
    const box = (await screen.findByTestId(
      "settings-model-thinking-0",
    )) as HTMLInputElement;
    // 目录 thinking:true → 新建草稿即勾选。
    expect(box.checked).toBe(true);

    fireEvent.change(screen.getByTestId("settings-api-key"), {
      target: { value: "sk-go" },
    });
    if (readFails) {
      const implementation = invokeMock.getMockImplementation()!;
      invokeMock.mockImplementation((cmd: string, args?: unknown) =>
        cmd === "model_library_list"
          ? Promise.reject(new Error("synthetic read failure"))
          : implementation(cmd, args),
      );
    }
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    // 回灌后勾选态保持(draft 从库镜像重建,库里带 Rust 算出的有效值)。
    await waitFor(() =>
      expect(
        (screen.getByTestId("settings-model-thinking-0") as HTMLInputElement).checked,
      ).toBe(true),
    );
    expect(
      (screen.getByTestId("settings-model-thinking-1") as HTMLInputElement).checked,
    ).toBe(false);
  });

  it("模型行「思考」勾选写显式声明 thinking(取消写 false —— 能表达否定)", async () => {
    render(<SettingsModels />);
    await act(async () => {
      fireEvent.click(await screen.findByTestId("settings-profile-item-p_aaaa0001"));
    });
    // 初始:fixture 模型无有效值 → 未勾选。
    const box = (await screen.findByTestId(
      "settings-model-thinking-0",
    )) as HTMLInputElement;
    expect(box.checked).toBe(false);
    // 勾选 → 保存 → upsert 带显式声明 thinking: true。
    fireEvent.click(box);
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    let calls = upsertCalls();
    expect(calls).toHaveLength(1);
    expect(calls[0]!.provider.models[0]!.thinking).toBe(true);
    // 再取消 → 保存 → upsert 带 thinking: false(显式否定,压过目录蒸馏)。
    fireEvent.click(
      (await screen.findByTestId("settings-model-thinking-0")) as HTMLInputElement,
    );
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    calls = upsertCalls();
    expect(calls).toHaveLength(2);
    expect(calls[1]!.provider.models[0]!.thinking).toBe(false);
    // effective_thinking 是计算字段:不回写给 Rust。
    expect("effective_thinking" in (calls[1]!.provider.models[0] ?? {})).toBe(false);
  });

  // 2026-10-22(本轮补):「清除声明」原先只摘 `thinking` 键 → 行上
  // `capabilities` 里的思考词条(目录 reasoning 投影)还在,有效值仍由
  // capabilities 决定 = true → 复选框立刻又显示勾选,按钮是死的。
  // 现在三步一起做:摘键 + 摘 capabilities 思考词条 + 本地有效值清成未知。
  it("「清除声明」→ upsert 载荷无 thinking / 无 effective_thinking,capabilities 摘掉思考词条", async () => {
    const provider: ModelProvider = {
      id: "p_bbbb0002",
      name: "Kimi",
      chat: {
        base_url: "https://api.kimi.com/coding/v1",
        reasoning_model: null,
        thinking: "off",
        max_context_messages: 50,
      },
      anthropic: null,
      openai: null,
      models: [
        {
          id: "kimi-for-coding",
          // 目录 reasoning 投影 + 无关词条(必须保持不动)
          capabilities: ["thinking", "image_in"],
          effective_thinking: true,
        },
      ],
    };
    mockIpc([provider]);
    useStore.setState({ modelLibraryProviders: [provider] });
    render(<SettingsModels />);
    await act(async () => {
      fireEvent.click(await screen.findByTestId("settings-profile-item-p_bbbb0002"));
    });
    // 库回读的有效值 = true → 复选框勾选。
    const box = (await screen.findByTestId(
      "settings-model-thinking-0",
    )) as HTMLInputElement;
    expect(box.checked).toBe(true);
    // 取消勾选 → 显式否定(thinking: false)—— 「清除声明」出口出现。
    fireEvent.click(box);
    expect(
      (await screen.findByTestId("settings-model-thinking-clear-0")) as HTMLElement,
    ).toBeTruthy();
    // 「清除声明」→ 回到未声明:键摘掉 + capabilities 思考词条摘掉 +
    // 本地有效值清成未知(复选框回到未勾选 + 跟随目录提示)。
    fireEvent.click(screen.getByTestId("settings-model-thinking-clear-0"));
    expect(
      ((await screen.findByTestId("settings-model-thinking-0")) as HTMLInputElement)
        .checked,
    ).toBe(false);
    expect(await screen.findByTestId("settings-model-thinking-auto-0")).toBeTruthy();
    // 保存 → upsert 载荷:无 thinking / 无 effective_thinking,capabilities
    // 只剩无关词条。
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    const calls = upsertCalls();
    expect(calls).toHaveLength(1);
    const row = calls[0]!.provider.models[0] ?? {};
    expect("thinking" in row).toBe(false);
    expect("effective_thinking" in row).toBe(false);
    expect(row.capabilities).toEqual(["image_in"]);
  });

  it("改 key 走 upsert 的 apiKey 参数;清空 key 走 clearApiKey", async () => {
    render(<SettingsModels />);
    await act(async () => {
      fireEvent.click(await screen.findByTestId("settings-profile-item-p_aaaa0001"));
    });
    fireEvent.change(screen.getByTestId("settings-api-key"), {
      target: { value: "sk-new" },
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    let calls = upsertCalls();
    expect(calls.length).toBe(1);
    expect(calls[0]!.provider.id).toBe("p_aaaa0001");
    expect(calls[0]!.apiKey).toBe("sk-new");
    expect(calls[0]!.clearApiKey).toBe(false);

    // 清空 key → 同一 provider 再次保存:clearApiKey = true,apiKey = null
    fireEvent.change(screen.getByTestId("settings-api-key"), {
      target: { value: "" },
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    calls = upsertCalls();
    expect(calls.length).toBe(2);
    expect(calls[1]!.apiKey).toBeNull();
    expect(calls[1]!.clearApiKey).toBe(true);
  });

  it("删除 provider 走 ConfirmDialog:确认后 model_library_delete 并摘行;取消不动", async () => {
    render(<SettingsModels />);
    await act(async () => {
      fireEvent.click(await screen.findByTestId("settings-profile-item-p_aaaa0001"));
    });
    // 取消:不删
    fireEvent.click(screen.getByTestId("settings-detail-delete"));
    expect(getCurrentConfirm()).toBeTruthy();
    await act(async () => {
      resolveConfirm(false);
    });
    expect(
      invokeMock.mock.calls.filter(([cmd]) => cmd === "model_library_delete"),
    ).toHaveLength(0);
    expect(screen.getByTestId("settings-profile-item-p_aaaa0001")).toBeTruthy();

    // 确认:删除 + 列表重读后行消失
    fireEvent.click(screen.getByTestId("settings-detail-delete"));
    expect(getCurrentConfirm()).toBeTruthy();
    await act(async () => {
      resolveConfirm(true);
    });
    await waitFor(() => {
      expect(
        invokeMock.mock.calls.filter(
          ([cmd, args]) =>
            cmd === "model_library_delete" &&
            (args as { id: string }).id === "p_aaaa0001",
        ),
      ).toHaveLength(1);
    });
    await waitFor(() =>
      expect(screen.queryByTestId("settings-profile-item-p_aaaa0001")).toBeNull(),
    );
  });

  it("删除当前 Codex provider 后发布明确移除状态，无自动切换或重读失败", async () => {
    const toasts: Toast[] = [];
    clearAllToasts();
    const unsubscribe = subscribeToasts((list) => toasts.push(...list));
    try {
      render(<SettingsModels />);
      await act(async () => {
        fireEvent.click(await screen.findByTestId("settings-profile-item-p_aaaa0001"));
      });
      const id = "p_aaaa0001:deepseek-flash";
      const profiles = providersToProfiles([PROVIDER_DS]);
      await act(async () => {
        useStore.setState({ modelProfiles: [builtinModelProfile(), ...profiles], });
        useStore.getState().setActiveModel(id, "fixture-key");
      });
      expect(useStore.getState().activeModelId).toBe(id);
      fireEvent.click(screen.getByTestId("settings-detail-delete"));
      await act(async () => resolveConfirm(true));
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "model_library_delete")).toHaveLength(1);
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "codex_runtime_prepare_switch")).toEqual([]);
      expect(screen.queryByTestId("settings-profile-item-p_aaaa0001")).toBeNull();
      expect(useStore.getState()).toMatchObject({ removedChatModelId: id, });
      expect(toasts.filter((toast) => toast.kind === "warning")).toEqual([]);
    } finally {
      unsubscribe();
      useStore.setState({ activeModelId: "builtin" });
    }
  });

  it("保存删除同供应商的当前 Codex 模型后等用户明确选模型", async () => {
    const provider = { ...PROVIDER_DS, models: [{ id: "deepseek-flash" }, { id: "keep" }] };
    mockIpc([provider]);
    useStore.setState({ modelLibraryProviders: [provider] });
    render(<SettingsModels />);
    await act(async () => {
      fireEvent.click(await screen.findByTestId("settings-profile-item-p_aaaa0001"));
    });
    const id = "p_aaaa0001:deepseek-flash";
    await act(async () => {
      useStore.setState({
        modelProfiles: [builtinModelProfile(), ...providersToProfiles([provider])],

      });
      useStore.getState().setActiveModel(id, "fixture-key");
    });
    try {
      fireEvent.click(screen.getByTestId("settings-model-delete-0"));
      await act(async () => { fireEvent.click(screen.getByTestId("settings-detail-save")); });
      expect(upsertCalls().at(-1)?.provider.models.map((model) => model.id)).toEqual(["keep"]);
      expect(useStore.getState()).toMatchObject({ activeModelId: id, removedChatModelId: id });
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "codex_runtime_prepare_switch")).toEqual([]);
    } finally {
      useStore.setState({ activeModelId: "builtin" });
    }
  });

  it("删除提交后 List 失败，无法切回原生、重选旧模型或派发", async () => {
    const provider = { ...PROVIDER_DS, models: [{ id: "deepseek-flash" }, { id: "keep" }] };
    mockIpc([provider]);
    const backend = invokeMock.getMockImplementation()!;
    let deleted = false;
    let failedLists = 0;
    invokeMock.mockImplementation(async (command, args) => {
      if (command === "model_library_list" && deleted) {
        failedLists++;
        throw "list unavailable";
      }
      if (command === "codex_runtime_prepare_switch") return {
        conversation_id: "native-after-removal", summary_redactions: 0,
      };
      if (command === "secret_get") return "fixture-key";
      const result = await backend(command, args);
      if (command === "model_library_upsert") deleted = true;
      return result;
    });
    const id = "p_aaaa0001:deepseek-flash";
    useStore.setState({
      modelLibraryProviders: [provider], modelProfiles: [builtinModelProfile(), ...providersToProfiles([provider])],

    });
    useStore.getState().setActiveModel(id, "fixture-key");

    const settings = render(<SettingsModels />);
    try {
      await act(async () => {
        fireEvent.click(await screen.findByTestId("settings-profile-item-p_aaaa0001"));
      });
      fireEvent.click(screen.getByTestId("settings-model-delete-0"));
      await act(async () => { fireEvent.click(screen.getByTestId("settings-detail-save")); });
      expect(upsertCalls().at(-1)?.provider.models.map((model) => model.id)).toEqual(["keep"]);
      expect(failedLists).toBe(1);
      expect(useStore.getState().removedChatModelId).toBe(id);
      settings.unmount();

      render(<ModelSwitcher onOpen={() => {}} onOpenSettings={() => {}} />);
      const toggle = screen.getByTestId("model-switcher-btn");
      fireEvent.click(toggle);
      expect(screen.getByRole("status")).toHaveTextContent("所选模型已移除");
      expect(screen.queryByRole("menuitem", { name: /Kaya 原生/ })).toBeNull();
      const stale = screen.queryByTestId(`model-item-${id}`);
      if (stale) await act(async () => fireEvent.click(stale));
      await act(async () => { await runAgent({ userText: "检查删除后的选择" }); });
      expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "llm_new_conversation" || cmd === "llm_chat")).toEqual([]);
      expect(useStore.getState().removedChatModelId).toBe(id);
      expect(toggle).toHaveAccessibleName(/所选模型已移除/);
      expect(stale).toBeNull();
    } finally {
      useStore.setState({ llmStreaming: false, currentConversationId: "", activeModelId: "builtin" });
    }
  });

  it("模型列表行级编辑:加行 / 改 id / 停用 / vision 三态 / 删行,保存payload 如实反映", async () => {
    render(<SettingsModels />);
    await act(async () => {
      fireEvent.click(await screen.findByTestId("settings-profile-item-p_aaaa0001"));
    });
    // 既有模型行预填
    expect(
      (screen.getByTestId("settings-model-id-0") as HTMLInputElement).value,
    ).toBe("deepseek-flash");
    // 加一行手写模型
    fireEvent.click(screen.getByTestId("settings-model-add"));
    fireEvent.change(screen.getByTestId("settings-model-id-1"), {
      target: { value: "deepseek-v4-pro" },
    });
    // 停用第一行 + 第二行声明支持图片输入
    fireEvent.click(screen.getByTestId("settings-model-enabled-0"));
    fireEvent.change(screen.getByTestId("settings-model-vision-1"), {
      target: { value: "on" },
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    const calls = upsertCalls();
    expect(calls.length).toBe(1);
    expect(calls[0]!.provider.models).toEqual([
      { id: "deepseek-flash", enabled: false },
      { id: "deepseek-v4-pro", vision: "on" },
    ]);

    // 删行:删掉第二行后保存只剩第一行
    fireEvent.click(screen.getByTestId("settings-model-delete-1"));
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    const calls2 = upsertCalls();
    expect(calls2[1]!.provider.models).toEqual([
      { id: "deepseek-flash", enabled: false },
    ]);
  });

  // 2026-10-17 review C1:目录里大量供应商的模型 id 含混合大小写
  // (`MiniMax-M2.5` / `DeepSeek-V4-Flash` / `meta-llama/Llama-3.3-…`),上游
  // 大小写敏感 —— v1 的「一律 toLowerCase」会把目录预填 id 静默改写落库,
  // 上游 model-not-found 且无从排查。v2 起 source === "auto"(目录快照)
  // 的行以目录为权威,仅 trim、不做大小写归一;手工录入行保留 v1 口径。
  it("目录预填(auto 行)的混合大小写 id 保存后逐字节原样落库;手工补录行仍按 v1 归一", async () => {
    const autoProvider: ModelProvider = {
      ...PROVIDER_DS,
      // chat base_url 不命中 minimax|siliconflow 豁免 —— 保住大小写的唯一
      // 依据就是 source:"auto",锁住「按行来源分流」而非「按端点豁免」。
      models: [{ id: "DeepSeek-V4-Flash", source: "auto" }],
    };
    useStore.setState({ modelLibraryProviders: [autoProvider] });
    mockIpc([autoProvider]);
    render(<SettingsModels />);
    await act(async () => {
      fireEvent.click(await screen.findByTestId("settings-profile-item-p_aaaa0001"));
    });
    expect(
      (screen.getByTestId("settings-model-id-0") as HTMLInputElement).value,
    ).toBe("DeepSeek-V4-Flash");
    // 对照组:同 provider 手工补录的行仍走 trim + 小写归一(v1 口径不变)
    fireEvent.click(screen.getByTestId("settings-model-add"));
    fireEvent.change(screen.getByTestId("settings-model-id-1"), {
      target: { value: "GPT-4O" },
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    const calls = upsertCalls();
    expect(calls.length).toBe(1);
    expect(calls[0]!.provider.models).toEqual([
      { id: "DeepSeek-V4-Flash", source: "auto" },
      { id: "gpt-4o" },
    ]);
  });

  it("遗留手工混合大小写 ID 仍按保存计划口径识别为草稿内现有行", async () => {
    const legacyMixedCase: ModelProvider = {
      ...PROVIDER_DS,
      models: [{ id: "GPT-4O" }],
    };
    useStore.setState({ modelLibraryProviders: [legacyMixedCase] });
    mockIpc([legacyMixedCase]);
    render(<SettingsModels />);
    await act(async () => {
      fireEvent.click(await screen.findByTestId("settings-profile-item-p_aaaa0001"));
    });
    expect(screen.queryByTestId("settings-models-removed")).toBeNull();
  });

  it("遗留手工混合大小写 ID 已绑定时:保存归一化将改写精确 ID,仍必须提示解绑风险", async () => {
    const legacyMixedCase: ModelProvider = {
      ...PROVIDER_DS,
      models: [{ id: "GPT-4O" }],
    };
    useStore.setState({ modelLibraryProviders: [legacyMixedCase] });
    mockIpc([legacyMixedCase]);
    const base = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((cmd: string, args?: unknown) => {
      if (cmd === "model_library_overview") {
        return Promise.resolve({
          bindings: {
            "claude-code": {
              provider_id: legacyMixedCase.id,
              model_id: "GPT-4O",
              via_gateway: true,
            },
          },
          key_present: {},
        });
      }
      return base(cmd, args);
    });
    render(<SettingsModels />);
    await act(async () => {
      fireEvent.click(await screen.findByTestId("settings-profile-item-p_aaaa0001"));
    });
    // 草稿保存计划里仍存在对应模型行(gpt-4o),故不列入「已移除」区;
    // 但精确已保存 ID("GPT-4O")不在保存计划内,必须触发绑定移除告警。
    expect(screen.queryByTestId("settings-models-removed")).toBeNull();
    expect(screen.getByTestId("settings-model-bound-removal")).toBeInTheDocument();

    // 对照:若改为保留大小写的 MiniMax 端点,保存计划保留精确 ID "GPT-4O",告警消失。
    fireEvent.change(screen.getByTestId("settings-base-url"), {
      target: { value: "https://api.minimax.chat/v1" },
    });
    expect(screen.queryByTestId("settings-model-bound-removal")).toBeNull();
  });

  it("协议端点区:停用 chat 切片保存带 enabled:false;全端点停用拒绝保存", async () => {
    render(<SettingsModels />);
    await act(async () => {
      fireEvent.click(await screen.findByTestId("settings-profile-item-p_aaaa0001"));
    });
    fireEvent.click(screen.getByTestId("settings-chat-enabled"));
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    // 全部端点停用 → 不落库(无 upsert 调用)
    expect(upsertCalls()).toHaveLength(0);
    // 重新启用 chat 后再停用它并启用 openai(填 URL)→ 可保存,
    // chat 切片带 enabled:false 原值保留
    fireEvent.click(screen.getByTestId("settings-chat-enabled"));
    fireEvent.click(screen.getByTestId("settings-openai-enabled"));
    fireEvent.change(screen.getByTestId("settings-openai-base-url"), {
      target: { value: "https://api.deepseek.com/v1" },
    });
    fireEvent.click(screen.getByTestId("settings-chat-enabled"));
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    const calls = upsertCalls();
    expect(calls.length).toBe(1);
    expect(calls[0]!.provider.chat?.enabled).toBe(false);
    expect(calls[0]!.provider.chat?.base_url).toBe("https://api.deepseek.com/v1");
    expect(calls[0]!.provider.openai?.base_url).toBe("https://api.deepseek.com/v1");
  });

  it("脏草稿切换选中行:弹确认,取消保留草稿;确认才切换", async () => {
    const second: ModelProvider = {
      ...PROVIDER_DS,
      id: "p_bbbb0002",
      name: "另一家",
    };
    useStore.setState({ modelLibraryProviders: [PROVIDER_DS, second] });
    mockIpc([PROVIDER_DS, second]);
    render(<SettingsModels />);
    await act(async () => {
      fireEvent.click(await screen.findByTestId("settings-profile-item-p_aaaa0001"));
    });
    fireEvent.change(screen.getByTestId("settings-profile-name"), {
      target: { value: "改过的名字" },
    });
    fireEvent.click(screen.getByTestId("settings-profile-item-p_bbbb0002"));
    expect(getDraftLeave()).toBeTruthy();
    // 取消:留在原草稿
    await act(async () => {
      resolveDraftLeave("continue");
    });
    expect(
      (screen.getByTestId("settings-profile-name") as HTMLInputElement).value,
    ).toBe("改过的名字");
    // 再点,确认:切到另一家
    fireEvent.click(screen.getByTestId("settings-profile-item-p_bbbb0002"));
    await act(async () => {
      resolveDraftLeave("discard");
    });
    await waitFor(() =>
      expect(
        (screen.getByTestId("settings-profile-name") as HTMLInputElement).value,
      ).toBe("另一家"),
    );
  });

  it("内置条目:详情只暴露 thinking / 最大上下文,无删除按钮", async () => {
    render(<SettingsModels />);
    await act(async () => {
      fireEvent.click(await screen.findByTestId("settings-profile-item-builtin"));
    });
    expect(await screen.findByTestId("settings-thinking")).toBeTruthy();
    expect(screen.getByTestId("settings-builtin-hint")).toBeTruthy();
    expect(screen.queryByTestId("settings-detail-delete")).toBeNull();
    expect(screen.queryByTestId("settings-api-key")).toBeNull();
  });

  // ── PR#105 review I-3(2026-10-17):保存不得静默切换当前模型,乐观更新
  //    不得丢其他模型镜像 ───────────────────────────────────────────────

  /** 双模型 provider(chat 单切片,两条模型都可投影)。 */
  const TWO_MODEL: ModelProvider = {
    ...PROVIDER_DS,
    models: [{ id: "deepseek-flash" }, { id: "deepseek-pro" }],
  };

  /** 双模型 seeded 状态:第二个模型是当前生效模型。 */
  function seedTwoModelActiveSecond() {
    invokeMock.mockReset();
    mockIpc([TWO_MODEL]);
    useStore.setState({
      modelLibraryProviders: [TWO_MODEL],
      modelProfiles: [builtinModelProfile(), ...providersToProfiles([TWO_MODEL])],
      activeModelId: "p_aaaa0001:deepseek-pro",
    });
  }

  /** 驱动一次「只改名称」的保存。 */
  async function saveRenamed() {
    render(<SettingsModels />);
    await act(async () => {
      fireEvent.click(await screen.findByTestId("settings-profile-item-p_aaaa0001"));
    });
    fireEvent.change(screen.getByTestId("settings-profile-name"), {
      target: { value: "DeepSeek 改名" },
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
  }

  it("只改名称保存:生效中的第二模型保持 active,不切回第一个可投影模型", async () => {
    seedTwoModelActiveSecond();
    await saveRenamed();
    expect(upsertCalls()).toHaveLength(1);
    const st = useStore.getState();
    expect(st.activeModelId).toBe("p_aaaa0001:deepseek-pro");
    const ids = st.modelProfiles.map((p) => p.id);
    expect(ids).toContain("p_aaaa0001:deepseek-flash");
    expect(ids).toContain("p_aaaa0001:deepseek-pro");
  });

  it("已有供应商自动回填非空 key 后只改名,不把回填值当显式重存", async () => {
    const baseMock = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((cmd, args) => cmd === "secret_get"
      ? Promise.resolve("key-from-backfill") : baseMock(cmd, args));
    render(<SettingsModels />);
    await openEntry("settings-profile-item-p_aaaa0001");
    await waitFor(() => expect(screen.getByTestId("settings-api-key")).toHaveValue("key-from-backfill"));
    fireEvent.change(screen.getByTestId("settings-profile-name"), { target: { value: "只改名称" } });
    await act(async () => { fireEvent.click(screen.getByTestId("settings-detail-save")); });
    expect(upsertCalls()).toHaveLength(1);
    expect(upsertCalls()[0]!.apiKey).toBeNull();
    expect(upsertCalls()[0]!.clearApiKey).toBe(false);
  });

  it("保存后库重读失败:保留最后可信镜像，禁用同草稿重复提交", async () => {
    seedTwoModelActiveSecond();
    // 重读失败注入:upsert 成功后 model_library_list 开始报错
    // 失败时只保留最后一次权威 List，不发布写回包。
    let upserted = false;
    let current = [TWO_MODEL];
    invokeMock.mockImplementation((cmd: string, args?: unknown) => {
      if (cmd === "model_library_editor_get") return Promise.resolve({ provider: withEffectiveThinking(current[0]), revision: "legacy-v2", excluded_model_ids: [] });
      if (cmd === "model_library_list") {
        return upserted ? Promise.reject(new Error("boom")) : Promise.resolve(current);
      }
      if (cmd === "model_library_overview") {
        return Promise.resolve({ bindings: {}, key_present: {} });
      }
      if (cmd === "agents_list") return Promise.resolve({ agents: [], warnings: [] });
      if (cmd === "model_library_upsert") {
        upserted = true;
        const p = (args as UpsertCall).provider;
        current = [{ ...p, id: p.id || "p_new00001" }];
        return Promise.resolve({ providers: current, warnings: [] });
      }
      return Promise.resolve(undefined);
    });
    await saveRenamed();
    const st = useStore.getState();
    expect(st.activeModelId).toBe("p_aaaa0001:deepseek-pro");
    const ids = st.modelProfiles.map((p) => p.id);
    expect(ids).toContain("p_aaaa0001:deepseek-flash");
    expect(ids).toContain("p_aaaa0001:deepseek-pro");
    expect(st.modelProfiles.find((p) => p.id === "p_aaaa0001:deepseek-pro")?.name).toBe(TWO_MODEL.name);
    expect(screen.getByTestId("model-editor-reload-required")).toHaveTextContent(/已保存/);
    expect(screen.getByTestId("settings-detail-save")).toBeDisabled();
  });
});

// ───────────────────────────────────────────────────────────────────────
// Phase 2 Task 3(2026-10-17):在线模型发现 —— 三处触发(手动刷新 / 保存
// 非空新 key 后 / 首次打开未抓取 provider)、刷新 UI(in-flight 禁用、最近
// 获取时间、固定错误码本地化、目录快照提示)与草稿竞态(在途编辑保留、
// 迟到的别家结果不写当前草稿)。fetch 命令一律挂起由用例手动落定 —— 在途
// 窗口与迟到结果都要可控(时序敏感处不写绝对墙钟断言)。
// ───────────────────────────────────────────────────────────────────────

/** 已抓取过(fetched_at 非空)的 provider:打开详情不触发「首次自动抓」。 */
const PROVIDER_FETCHED: ModelProvider = {
  ...PROVIDER_DS,
  models_fetched_at: "2026-10-16T00:00:00Z",
};

interface PendingFetch {
  providerId: string;
  resolve: (v: unknown) => void;
  reject: (e: unknown) => void;
}

/** 本文件内挂起的 fetch 队列(fetchCalls 与落定都按这条队列索引)。 */
let pendingFetches: PendingFetch[] = [];

/** mockIpc 之上接管 `model_library_fetch_models`:每次调用挂起,用例手动
 *  resolve / reject;其余命令照走 mockIpc(其闭包里的列表随之更新)。 */
function mockIpcDeferredFetch(providers: ModelProvider[] = [PROVIDER_DS]) {
  mockIpc(providers);
  const base = invokeMock.getMockImplementation();
  invokeMock.mockImplementation((cmd: string, args?: unknown) => {
    if (cmd === "model_library_fetch_models") {
      return new Promise((resolve, reject) => {
        pendingFetches.push({
          providerId: (args as { providerId: string }).providerId,
          resolve,
          reject,
        });
      });
    }
    return base ? base(cmd, args) : Promise.resolve(undefined);
  });
}

function fetchCalls(): string[] {
  return invokeMock.mock.calls
    .filter(([cmd]) => cmd === "model_library_fetch_models")
    .map(([, args]) => (args as { providerId: string }).providerId);
}

function online(model_ids: string[], skipped_secret_ids = 0) {
  return { provider_id: PROVIDER_FETCHED.id, revision: "legacy-v2", status: "online", model_ids,
    fetched_at: "2026-11-22T00:00:00Z", error: null, skipped_secret_ids };
}

async function settleFetch(index: number, outcome: unknown) {
  await act(async () => { pendingFetches[index]!.resolve(outcome); });
}

async function openEntry(testId: string) {
  await act(async () => { fireEvent.click(await screen.findByTestId(testId)); });
}

async function saveEditor() {
  await act(async () => { fireEvent.click(screen.getByTestId("settings-detail-save")); });
}

describe("显式模型候选与编辑快照", () => {
  beforeEach(() => { pendingFetches = []; });
  it("上一页的发现回包不能复活新页面已删除并保存的订阅模型", async () => {
    const chatgpt: ModelProvider = {
      id: "p_aaaa0002", name: "订阅", chat: null, anthropic: null,
      openai: { base_url: "https://chatgpt.com/backend-api/codex", wire: "responses" },
      preset_id: "openai-chatgpt", auth_kind: "oauth",
      models: [{ id: "keep" }, { id: "old" }],
    };
    useStore.setState({ modelLibraryProviders: [PROVIDER_FETCHED, chatgpt] });
    mockIpcDeferredFetch([PROVIDER_FETCHED, chatgpt]);
    const a = render(<SettingsModels />);
    await openEntry("settings-profile-item-p_aaaa0001");
    fireEvent.click(screen.getByTestId("settings-models-discover"));
    await waitFor(() => expect(fetchCalls()).toEqual([PROVIDER_FETCHED.id]));
    a.unmount();

    const b = render(<SettingsModels />);
    await openEntry("settings-profile-item-p_aaaa0002");
    fireEvent.click(screen.getByTestId("settings-model-delete-1"));
    await act(async () => { fireEvent.click(screen.getByTestId("settings-detail-save")); });
    await waitFor(() => expect(upsertCalls().at(-1)?.provider.models.map((m) => m.id)).toEqual(["keep"]));
    await settleFetch(0, online(["old", "new"]));
    b.unmount();

    render(<SettingsModels />);
    await openEntry("settings-profile-item-p_aaaa0002");
    fireEvent.change(screen.getByTestId("settings-profile-name"), { target: { value: "订阅 renamed" } });
    await act(async () => { fireEvent.click(screen.getByTestId("settings-detail-save")); });
    await waitFor(() => expect(upsertCalls().at(-1)?.provider.name).toBe("订阅 renamed"));
    expect(upsertCalls().at(-1)?.provider.models.map((m) => m.id)).toEqual(["keep"]);
    expect(useStore.getState().modelLibraryProviders.find((p) => p.id === chatgpt.id)?.models.map((m) => m.id)).toEqual(["keep"]);
  });

  it("显式查找不写库，选入草稿也不生效，只有保存才更新镜像", async () => {
    mockIpcDeferredFetch();
    render(<SettingsModels />);
    await openEntry("settings-profile-item-p_aaaa0001");
    expect(fetchCalls()).toEqual([]);
    fireEvent.click(screen.getByTestId("settings-models-discover"));
    expect(screen.getByTestId("settings-models-discover")).toBeDisabled();
    await settleFetch(0, online(["new"], 2));
    expect(screen.getByTestId("settings-models-skipped-secret-ids")).toHaveTextContent("2");
    fireEvent.click(screen.getByRole("checkbox", { name: "new" }));
    fireEvent.click(screen.getByTestId("settings-model-candidates-add"));
    expect(screen.getByTestId("settings-model-id-1")).toHaveValue("new");
    expect(upsertCalls()).toEqual([]);
    expect(useStore.getState().modelLibraryProviders[0].models.map((m) => m.id)).toEqual(["deepseek-flash"]);
    await saveEditor();
    expect(upsertCalls().at(-1)?.provider.models.map((m) => m.id)).toEqual(["deepseek-flash", "new"]);
    expect(fetchCalls()).toEqual([PROVIDER_DS.id]);
  });

  it("在线候选不重复列出精确已保存的遗留混合大小写 ID,且保存仍保持 v1 归一规则", async () => {
    const legacyMixedCase: ModelProvider = {
      ...PROVIDER_FETCHED,
      models: [{ id: "GPT-4O" }],
    };
    useStore.setState({ modelLibraryProviders: [legacyMixedCase] });
    mockIpcDeferredFetch([legacyMixedCase]);
    render(<SettingsModels />);
    await openEntry("settings-profile-item-p_aaaa0001");
    expect(screen.queryByTestId("settings-models-removed")).toBeNull();

    fireEvent.click(screen.getByTestId("settings-models-discover"));
    await settleFetch(0, online(["GPT-4O", "gpt-4o", "deepseek-chat"]));

    expect(screen.queryByRole("checkbox", { name: "GPT-4O" })).toBeNull();
    expect(screen.queryByRole("checkbox", { name: "gpt-4o" })).toBeNull();
    fireEvent.click(screen.getByRole("checkbox", { name: "deepseek-chat" }));
    fireEvent.click(screen.getByTestId("settings-model-candidates-add"));

    await saveEditor();
    expect(upsertCalls().at(-1)?.provider.models).toEqual([
      { id: "gpt-4o" },
      { id: "deepseek-chat", source: "auto" },
    ]);
  });

  it("端点或 Key 未保存时不允许发现，保存不自动查找", async () => {
    mockIpcDeferredFetch();
    render(<SettingsModels />);
    await openEntry("settings-profile-item-p_aaaa0001");
    fireEvent.change(screen.getByTestId("settings-api-key"), { target: { value: "synthetic-key" } });
    expect(screen.getByTestId("settings-models-discover")).toBeDisabled();
    await saveEditor();
    expect(fetchCalls()).toEqual([]);
    expect(screen.getByTestId("settings-models-discover")).toBeEnabled();
  });

  it("在线失败只显示原因，未保存改名和原模型保持", async () => {
    mockIpcDeferredFetch();
    render(<SettingsModels />);
    await openEntry("settings-profile-item-p_aaaa0001");
    fireEvent.change(screen.getByTestId("settings-profile-name"), { target: { value: "draft" } });
    fireEvent.click(screen.getByTestId("settings-models-discover"));
    await settleFetch(0, { ...online([]), status: "failed", error: "model_fetch_network", fetched_at: null });
    expect(screen.getByTestId("settings-models-fetched")).toHaveTextContent(/网络/);
    expect(screen.getByTestId("settings-profile-name")).toHaveValue("draft");
    expect(screen.getByTestId("settings-model-id-0")).toHaveValue("deepseek-flash");
    expect(upsertCalls()).toEqual([]);
  });

  it("既有订阅只展示目录：移除的模型不在普通候选，GPT‑6.2 显式选入后才保存", async () => {
    const p: ModelProvider = { ...PROVIDER_DS, preset_id: "openai-chatgpt", auth_kind: "oauth", models: [{ id: "keep" }, { id: "old" }] };
    useStore.setState({ modelLibraryProviders: [p] });
    mockIpcDeferredFetch([p]);
    const first = render(<SettingsModels />);
    await openEntry("settings-profile-item-p_aaaa0001");
    expect(screen.queryByTestId("settings-models-discover")).toBeNull();
    fireEvent.click(screen.getByTestId("settings-model-delete-1"));
    await saveEditor();
    first.unmount();
    render(<SettingsModels />);
    await openEntry("settings-profile-item-p_aaaa0001");
    fireEvent.click(await screen.findByTestId("settings-models-add-from-catalog"));
    const picker = within(screen.getByTestId("settings-model-candidates"));
    expect(picker.queryByRole("checkbox", { name: "old" })).toBeNull();
    expect(picker.getByRole("checkbox", { name: "gpt-6.2-astra" })).toBeEnabled();
    fireEvent.click(picker.getByRole("checkbox", { name: "gpt-6.2-sol" }));
    fireEvent.click(picker.getByTestId("settings-model-candidates-add"));
    expect(upsertCalls()).toHaveLength(1);
    await saveEditor();
    expect(upsertCalls()[1]?.provider.models.map((m) => m.id)).toEqual(["keep", "gpt-6.2-sol"]);
    const removed = within(screen.getByTestId("settings-models-removed"));
    fireEvent.click(removed.getByText("已移除"));
    fireEvent.click(removed.getByRole("button", { name: "重新添加" }));
    await saveEditor();
    expect(upsertCalls().at(-1)?.edit).toMatchObject({ kind: "update", restore_model_ids: ["old"] });
    expect(upsertCalls().at(-1)?.provider.models.map((m) => m.id)).toEqual(["keep", "gpt-6.2-sol", "old"]);
    expect(fetchCalls()).toEqual([]);
  });

  it("冲突保留草稿，并禁止同版本重复提交", async () => {
    const base = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((cmd, args) => cmd === "model_library_upsert" ? Promise.reject("model_provider_edit_conflict") : base(cmd, args));
    render(<SettingsModels />);
    await openEntry("settings-profile-item-p_aaaa0001");
    fireEvent.change(screen.getByTestId("settings-profile-name"), { target: { value: "my unsaved name" } });
    await saveEditor();
    expect(screen.getByTestId("settings-profile-name")).toHaveValue("my unsaved name");
    expect(screen.getByTestId("settings-detail-save")).toBeDisabled();
    expect(screen.getByTestId("model-editor-reload")).toBeEnabled();
  });
});

interface PendingUpsert {
  run: () => unknown;
  resolve: (value: unknown) => void;
  reject: (error: unknown) => void;
}

let pendingUpserts: PendingUpsert[] = [];

/** upsert 挂起期间不写 mock 库;settle 时才调用原实现,让保存后的库重读
 *  与真实 IPC 一样看到本次写入。 */
function mockIpcDeferredUpsert(providers: ModelProvider[]) {
  mockIpc(providers);
  const base = invokeMock.getMockImplementation();
  invokeMock.mockImplementation((cmd: string, args?: unknown) => {
    if (cmd === "model_library_upsert") {
      return new Promise((resolve, reject) => {
        pendingUpserts.push({
          run: () => (base ? base(cmd, args) : Promise.resolve(undefined)),
          resolve,
          reject,
        });
      });
    }
    return base ? base(cmd, args) : Promise.resolve(undefined);
  });
}

async function settleUpsert(index: number) {
  const pending = pendingUpserts[index]!;
  await act(async () => {
    try {
      pending.resolve(await pending.run());
    } catch (error) {
      pending.reject(error);
    }
  });
}

describe("保存中的编辑器竞态", () => {
  beforeEach(() => {
    pendingUpserts = [];
  });

  it("保存未完成时拒绝切换对象和新增，输入保持只读", async () => {
    const b = { ...PROVIDER_FETCHED, id: "p_bbbb0002", name: "B 家" };
    useStore.setState({ modelLibraryProviders: [PROVIDER_FETCHED, b] });
    mockIpcDeferredUpsert([PROVIDER_FETCHED, b]);
    render(<SettingsModels />);
    await openEntry("settings-profile-item-p_aaaa0001");
    fireEvent.change(screen.getByTestId("settings-profile-name"), { target: { value: "A-saved" } });
    await act(async () => fireEvent.click(screen.getByTestId("settings-detail-save")));
    fireEvent.click(screen.getByTestId("settings-profile-item-p_bbbb0002"));
    fireEvent.click(screen.getByTestId("settings-profile-add"));
    expect(getDraftLeave()).toBeNull();
    expect(screen.queryByTestId("settings-preset-picker")).toBeNull();
    expect(screen.getByTestId("settings-profile-name")).toBeDisabled();
    expect(screen.getByTestId("settings-profile-name")).toHaveValue("A-saved");
    await settleUpsert(0);
    await openEntry("settings-profile-item-p_bbbb0002");
    expect(screen.getByTestId("settings-profile-name")).toHaveValue("B 家");
  });

  it("凭据回填未知时可保存元数据，不写或清凭据", async () => {
    const base = invokeMock.getMockImplementation();
    invokeMock.mockImplementation((cmd: string, args?: unknown) => {
      if (cmd === "secret_get") return Promise.reject(new Error("locked"));
      return base!(cmd, args);
    });
    const ref = createRef<SettingsModelsHandle>();
    render(<SettingsModels ref={ref} />);
    await openEntry("settings-profile-item-p_aaaa0001");
    fireEvent.change(screen.getByTestId("settings-profile-name"), { target: { value: "A-saved" } });
    let result: unknown;
    await act(async () => { result = await ref.current!.save(); });
    expect(result).toBe(false);
    expect(upsertCalls()[0]?.clearApiKey).toBe(false);
    expect(upsertCalls()[0]?.apiKey).toBeNull();
    expect(screen.getByTestId("settings-profile-name")).toHaveValue("A-saved");
    expect(ref.current!.isDirty()).toBe(false);
  });

  it("模型编辑器没有决策控制和用量页，可按 provider 目标打开", async () => {
    render(<SettingsModels target={{ providerId: "p_aaaa0001", modelId: "deepseek-flash" }} />);
    expect(await screen.findByTestId("settings-profile-name")).toHaveValue("DeepSeek 官方");
    expect(screen.queryByTestId("settings-decision-layer")).toBeNull();
    expect(screen.queryByTestId("settings-models-view-usage")).toBeNull();
  });

  it("A 保存完成后才允许切到 B，B 的草稿和保存目标互不混淆", async () => {
    const a: ModelProvider = { ...PROVIDER_FETCHED, name: "A 家" };
    const b: ModelProvider = {
      ...PROVIDER_FETCHED,
      id: "p_bbbb0002",
      name: "B 家",
      models: [{ id: "b0" }],
    };
    useStore.setState({ modelLibraryProviders: [a, b] });
    mockIpcDeferredUpsert([a, b]);
    render(<SettingsModels />);
    await openEntry("settings-profile-item-p_aaaa0001");

    fireEvent.change(screen.getByTestId("settings-profile-name"), {
      target: { value: "A-saved" },
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    expect(upsertCalls()).toHaveLength(1);
    expect(upsertCalls()[0]?.provider.id).toBe("p_aaaa0001");

    fireEvent.click(screen.getByTestId("settings-profile-item-p_bbbb0002"));
    expect(getDraftLeave()).toBeNull();
    expect(screen.getByTestId("settings-profile-name")).toHaveValue("A-saved");
    await settleUpsert(0);
    fireEvent.click(screen.getByTestId("settings-profile-item-p_bbbb0002"));
    await waitFor(() =>
      expect(
        (screen.getByTestId("settings-profile-name") as HTMLInputElement).value,
      ).toBe("B 家"),
    );
    fireEvent.change(screen.getByTestId("settings-profile-name"), {
      target: { value: "B-unsaved" },
    });
    fireEvent.change(screen.getByTestId("settings-model-id-0"), {
      target: { value: "b-draft" },
    });

    expect(screen.getByDisplayValue("B-unsaved")).toBeInTheDocument();
    expect(screen.getByDisplayValue("b-draft")).toBeInTheDocument();

    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    expect(upsertCalls()).toHaveLength(2);
    expect(upsertCalls()[1]?.provider.id).toBe("p_bbbb0002");
    expect(upsertCalls()[1]?.provider.name).toBe("B-unsaved");
    expect(upsertCalls()[1]?.provider.models.map((m) => m.id)).toEqual(["b-draft"]);
    await settleUpsert(1);
  });

  it("A 保存后经 B 再回到 A，第二份 A 草稿仍有离开保护", async () => {
    const a: ModelProvider = { ...PROVIDER_FETCHED, name: "A 家" };
    const b: ModelProvider = {
      ...PROVIDER_FETCHED,
      id: "p_bbbb0002",
      name: "B 家",
      models: [{ id: "b0" }],
    };
    useStore.setState({ modelLibraryProviders: [a, b] });
    mockIpcDeferredUpsert([a, b]);
    render(<SettingsModels />);
    await openEntry("settings-profile-item-p_aaaa0001");

    fireEvent.change(screen.getByTestId("settings-profile-name"), {
      target: { value: "A-first-save" },
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    expect(upsertCalls()).toHaveLength(1);

    fireEvent.click(screen.getByTestId("settings-profile-item-p_bbbb0002"));
    expect(getDraftLeave()).toBeNull();
    expect(screen.getByTestId("settings-profile-name")).toHaveValue("A-first-save");
    await settleUpsert(0);
    fireEvent.click(screen.getByTestId("settings-profile-item-p_bbbb0002"));
    await waitFor(() =>
      expect(
        (screen.getByTestId("settings-profile-name") as HTMLInputElement).value,
      ).toBe("B 家"),
    );
    fireEvent.click(screen.getByTestId("settings-profile-item-p_aaaa0001"));
    await waitFor(() =>
      expect(
        (screen.getByTestId("settings-profile-name") as HTMLInputElement).value,
      ).toBe("A-first-save"),
    );
    fireEvent.change(screen.getByTestId("settings-profile-name"), {
      target: { value: "A-second-unsaved" },
    });
    fireEvent.change(screen.getByTestId("settings-model-id-0"), {
      target: { value: "a-second-draft" },
    });

    expect(screen.getByDisplayValue("A-second-unsaved")).toBeInTheDocument();
    expect(screen.getByDisplayValue("a-second-draft")).toBeInTheDocument();

    fireEvent.click(screen.getByTestId("settings-profile-item-p_bbbb0002"));
    expect(getDraftLeave()).toBeTruthy();
    await act(async () => {
      resolveDraftLeave("continue");
    });
    expect(screen.getByDisplayValue("A-second-unsaved")).toBeInTheDocument();

    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    expect(upsertCalls()).toHaveLength(2);
    expect(upsertCalls()[1]?.provider.id).toBe("p_aaaa0001");
    expect(upsertCalls()[1]?.provider.name).toBe("A-second-unsaved");
    expect(upsertCalls()[1]?.provider.models.map((m) => m.id)).toEqual(["a-second-draft"]);
    await settleUpsert(1);
  });
});

// ── PR #203 终审修复(2026-11-23)────────────────────────────────────
// 恢复「用户确认删除尚未上推的旧 Chat BYOK 条目」时的本条 m_ 专属凭据清理,
// 并与同一 renderer 的迁移 / 显式保存 / 复制前移互斥。全部 synthetic fixture,
// 不接触真实 keychain。

/** 未上推的旧 chat 条目(id 形态 m_ + 8 小写 hex)。 */
const LEGACY_M: ModelProfile = {
  id: "m_aaaa0001",
  kind: "byok",
  name: "旧 DeepSeek",
  baseUrl: "https://api.deepseek.com/v1",
  model: "deepseek-chat",
  reasoningModel: "deepseek-chat",
  thinking: false,
  maxContextMessages: 50,
  legacyKeyFallback: true,
};

function seedLegacyEntry(keychain: Map<string, string>, profile: ModelProfile = LEGACY_M) {
  keychain.set(`llm_api_key_${profile.id}`, "sk-own");
  keychain.set("llm_api_key", "sk-shared"); // 旧共享键:任何路径都不得碰
  keychain.set("llm_api_key_p_aaaa0001", "sk-p"); // 别家 p_ 键:不得碰
  useStore.setState({
    modelLibraryProviders: [profileToProvider(profile)],
    modelProfiles: [builtinModelProfile(), profile],
    legacyChatProfiles: [profile],
  });
}

/** 在默认 mockIpc 之上叠加 Map 假 keychain;failDeleteKeys 非空时这些
 *  key 的 secret_delete 拒绝(模拟 keychain 写失败,可后续清除重试)。 */
function mockIpcWithKeychain(keychain: Map<string, string>, failDeleteKeys?: Set<string>) {
  mockIpc();
  const base = invokeMock.getMockImplementation()!;
  invokeMock.mockImplementation((cmd: string, args?: unknown) => {
    const a = (args ?? {}) as { key?: string; value?: string };
    if (cmd === "secret_get") return Promise.resolve(keychain.get(a.key!) ?? null);
    if (cmd === "secret_set") {
      keychain.set(a.key!, a.value!);
      return Promise.resolve(undefined);
    }
    if (cmd === "secret_delete") {
      if (failDeleteKeys?.has(a.key!)) return Promise.reject(new Error("keychain deny (synthetic)"));
      keychain.delete(a.key!);
      return Promise.resolve(undefined);
    }
    return base(cmd, args);
  });
}

function secretDeleteCalls(): string[] {
  return invokeMock.mock.calls
    .filter(([cmd]) => cmd === "secret_delete")
    .map(([, args]) => (args as { key: string }).key);
}

async function confirmDeleteCurrentEntry() {
  fireEvent.click(screen.getByTestId("settings-detail-delete"));
  expect(getCurrentConfirm()).toBeTruthy();
  await act(async () => {
    resolveConfirm(true);
  });
}

describe("SettingsModels 旧 m_ 条目删除与凭据清理(PR #203)", () => {
  beforeEach(() => {
    clearAllToasts();
  });

  it("取消删除:零 secret_delete,条目与专属 key 原样保留", async () => {
    const keychain = new Map<string, string>();
    seedLegacyEntry(keychain);
    mockIpcWithKeychain(keychain);
    render(<SettingsModels />);
    await openEntry("settings-profile-item-m_aaaa0001");
    fireEvent.click(screen.getByTestId("settings-detail-delete"));
    expect(getCurrentConfirm()).toBeTruthy();
    await act(async () => {
      resolveConfirm(false);
    });
    expect(secretDeleteCalls()).toHaveLength(0);
    expect(useStore.getState().legacyChatProfiles).toHaveLength(1);
    expect(keychain.get("llm_api_key_m_aaaa0001")).toBe("sk-own");
  });

  it("确认删除:只删本条 m_ 专属 key(共享旧键 / 别家 p_ 键不动),成功才摘条目,行消失", async () => {
    const keychain = new Map<string, string>();
    seedLegacyEntry(keychain);
    mockIpcWithKeychain(keychain);
    render(<SettingsModels />);
    await openEntry("settings-profile-item-m_aaaa0001");
    await confirmDeleteCurrentEntry();
    await waitFor(() => {
      expect(useStore.getState().legacyChatProfiles).toEqual([]);
    });
    // 恰好一次、且只删本条 m_ 专属 key
    expect(secretDeleteCalls()).toEqual(["llm_api_key_m_aaaa0001"]);
    expect(keychain.get("llm_api_key_m_aaaa0001")).toBeUndefined();
    expect(keychain.get("llm_api_key")).toBe("sk-shared");
    expect(keychain.get("llm_api_key_p_aaaa0001")).toBe("sk-p");
    // 镜像重读后行消失
    await waitFor(() => {
      expect(screen.queryByTestId("settings-profile-item-m_aaaa0001")).toBeNull();
    });
  });

  it("keychain 拒绝:保留旧条目 + 可见错误,解除后可重试成功(不吞错误假报删除)", async () => {
    const toasts: Toast[] = [];
    const unsubscribe = subscribeToasts((list) => {
      toasts.push(...list);
    });
    const keychain = new Map<string, string>();
    seedLegacyEntry(keychain);
    const failDeleteKeys = new Set<string>(["llm_api_key_m_aaaa0001"]);
    mockIpcWithKeychain(keychain, failDeleteKeys);
    render(<SettingsModels />);
    await openEntry("settings-profile-item-m_aaaa0001");
    await confirmDeleteCurrentEntry();
    await waitFor(() => {
      expect(toasts.some((t) => t.kind === "warning")).toBe(true);
    });
    // 条目保留、key 未动 —— 没有假报删除
    expect(useStore.getState().legacyChatProfiles).toHaveLength(1);
    expect(keychain.get("llm_api_key_m_aaaa0001")).toBe("sk-own");
    // 用户重试(keychain 恢复):同一入口再次确认 → 成功摘除
    failDeleteKeys.clear();
    await confirmDeleteCurrentEntry();
    await waitFor(() => {
      expect(useStore.getState().legacyChatProfiles).toEqual([]);
    });
    expect(secretDeleteCalls()).toEqual([
      "llm_api_key_m_aaaa0001",
      "llm_api_key_m_aaaa0001",
    ]);
    unsubscribe();
    clearAllToasts();
  });

  it("已保存 provider 的删除被版本拒绝:零 secret_delete,不碰任何凭据", async () => {
    const keychain = new Map<string, string>();
    keychain.set("llm_api_key_p_aaaa0001", "sk-p");
    mockIpcWithKeychain(keychain);
    // 已保存条目:model_library_delete 恒版本冲突(stale/并发保存后)
    const base = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((cmd: string, args?: unknown) =>
      cmd === "model_library_delete"
        ? Promise.reject("model_provider_edit_conflict")
        : base(cmd, args),
    );
    render(<SettingsModels />);
    await openEntry("settings-profile-item-p_aaaa0001");
    await confirmDeleteCurrentEntry();
    // 冲突提示可见;陈旧删除绝不回退通用删 key —— 任何凭据都不碰
    expect(screen.getByTestId("model-editor-reload-required")).toBeTruthy();
    expect(secretDeleteCalls()).toHaveLength(0);
    expect(keychain.get("llm_api_key_p_aaaa0001")).toBe("sk-p");
    expect(useStore.getState().modelLibraryProviders).toHaveLength(1);
  });

  it("非法历史 id:拒绝清理,不当任意通用 key,条目保留", async () => {
    const keychain = new Map<string, string>();
    const weird: ModelProfile = { ...LEGACY_M, id: "Custom_Thing" };
    seedLegacyEntry(keychain, weird);
    keychain.set("llm_api_key_Custom_Thing", "sk-weird");
    mockIpcWithKeychain(keychain);
    render(<SettingsModels />);
    await openEntry("settings-profile-item-Custom_Thing");
    await confirmDeleteCurrentEntry();
    expect(secretDeleteCalls()).toHaveLength(0);
    expect(useStore.getState().legacyChatProfiles).toHaveLength(1);
    expect(keychain.get("llm_api_key_Custom_Thing")).toBe("sk-weird");
  });

  it("迁移/保存持票期间:删除不竞争,可见失败,条目与 key 保留", async () => {
    const keychain = new Map<string, string>();
    seedLegacyEntry(keychain);
    mockIpcWithKeychain(keychain);
    const lease = acquireLegacyChatSource("m_aaaa0001");
    expect(lease).not.toBeNull();
    try {
      render(<SettingsModels />);
      await openEntry("settings-profile-item-m_aaaa0001");
      await confirmDeleteCurrentEntry();
      expect(secretDeleteCalls()).toHaveLength(0);
      expect(useStore.getState().legacyChatProfiles).toHaveLength(1);
      expect(keychain.get("llm_api_key_m_aaaa0001")).toBe("sk-own");
    } finally {
      releaseLegacyChatSource(lease);
    }
  });

  it("boot 迁移在途持票:显式删除不竞争;迁移完成消费条目后该源不再可删", async () => {
    const keychain = new Map<string, string>();
    seedLegacyEntry(keychain);
    mockIpcWithKeychain(keychain);
    // 迁移的 upsert 挂起 → 单飞票跨「读 key + 写库」全程持有
    let releaseUpsert!: (v: unknown) => void;
    const base = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((cmd: string, args?: unknown) =>
      cmd === "model_library_upsert"
        ? new Promise((resolve) => {
            releaseUpsert = resolve;
          })
        : base(cmd, args),
    );
    useStore.getState().setModelLibrarySynced(false);
    const migrating = migrateChatProfilesToLibrary();
    await vi.waitFor(() => {
      expect(
        invokeMock.mock.calls.some(([c]) => c === "model_library_upsert"),
      ).toBe(true);
    });
    render(<SettingsModels />);
    await openEntry("settings-profile-item-m_aaaa0001");
    await confirmDeleteCurrentEntry();
    // 忙:删除不得竞争 —— 零 keychain 写、条目保留
    expect(secretDeleteCalls()).toHaveLength(0);
    expect(useStore.getState().legacyChatProfiles).toHaveLength(1);
    expect(keychain.get("llm_api_key_m_aaaa0001")).toBe("sk-own");
    // 迁移完成:条目被上推消费(不是被删除)
    await act(async () => {
      releaseUpsert({ providers: [], warnings: [] });
    });
    await migrating;
    expect(useStore.getState().legacyChatProfiles).toEqual([]);
  });

  it("显式保存旧条目(上推)持旧 m_ 源单飞票:持票期间第三方拿不到票,完成后摘除旧源并释票", async () => {
    const keychain = new Map<string, string>();
    seedLegacyEntry(keychain);
    mockIpcWithKeychain(keychain);
    // 保存的 upsert 挂起 → 单飞票应跨「写库 + 摘除旧源」全程持有
    let releaseUpsert!: (v: unknown) => void;
    const base = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((cmd: string, args?: unknown) =>
      cmd === "model_library_upsert"
        ? new Promise((resolve) => {
            releaseUpsert = resolve;
          })
        : base(cmd, args),
    );
    render(<SettingsModels />);
    await openEntry("settings-profile-item-m_aaaa0001");
    fireEvent.change(screen.getByTestId("settings-profile-name"), {
      target: { value: "旧 DeepSeek renamed" },
    });
    await act(async () => {
      fireEvent.click(screen.getByTestId("settings-detail-save"));
    });
    await vi.waitFor(() => {
      expect(
        invokeMock.mock.calls.some(([c]) => c === "model_library_upsert"),
      ).toBe(true);
    });
    // 持票期间:boot 迁移 / 复制前移 / 删除都拿不到同一旧源的票
    expect(acquireLegacyChatSource("m_aaaa0001")).toBeNull();
    await act(async () => {
      releaseUpsert({ providers: [], warnings: [] });
    });
    // 保存完成:旧条目随上推摘除,票释放
    await waitFor(() => {
      expect(useStore.getState().legacyChatProfiles).toEqual([]);
    });
    const lease = acquireLegacyChatSource("m_aaaa0001");
    expect(lease).not.toBeNull();
    releaseLegacyChatSource(lease);
  });

  it("endpoint_unconfirmed 在读取和保存时均显示供应商名称而非内部 id", async () => {
    const toasts: Toast[] = [];
    const unsub = subscribeToasts((next) => {
      toasts.splice(0, toasts.length, ...next);
    });
    try {
      const base = invokeMock.getMockImplementation()!;
      invokeMock.mockImplementation((cmd: string, args?: unknown) => {
        if (cmd === "secret_get") {
          return Promise.reject(
            new Error(`model_provider_endpoint_unconfirmed:${PROVIDER_DS.id}`),
          );
        }
        if (cmd === "model_library_upsert") {
          return Promise.reject(
            `model_provider_endpoint_unconfirmed:${PROVIDER_DS.id}`,
          );
        }
        return base(cmd, args);
      });

      render(<SettingsModels />);
      await openEntry("settings-profile-item-p_aaaa0001");
      await waitFor(() => {
        expect(
          toasts.some(
            (item) =>
              item.text.includes("DeepSeek 官方") &&
              !item.text.includes(PROVIDER_DS.id),
          ),
        ).toBe(true);
      });

      clearAllToasts();
      fireEvent.change(screen.getByTestId("settings-base-url"), {
        target: { value: "https://api.deepseek.com/v2" },
      });
      await act(async () => {
        fireEvent.click(screen.getByTestId("settings-detail-save"));
      });
      await waitFor(() => {
        expect(
          toasts.some(
            (item) =>
              item.text.includes("DeepSeek 官方") &&
              !item.text.includes(PROVIDER_DS.id),
          ),
        ).toBe(true);
      });
    } finally {
      unsub();
    }
  });
});

describe("SettingsModels 错误提示本地化与回退", () => {
  it("非 sentinel Error 对象在保存和删除失败时均回退到统一库写失败文案", async () => {
    const toasts: Toast[] = [];
    const unsub = subscribeToasts((next) => {
      toasts.splice(0, toasts.length, ...next);
    });
    try {
      const base = invokeMock.getMockImplementation()!;
      invokeMock.mockImplementation((cmd: string, args?: unknown) => {
        if (cmd === "model_library_upsert") {
          return Promise.reject(new Error("disk full"));
        }
        if (cmd === "model_library_delete") {
          return Promise.reject(new Error("keychain locked"));
        }
        return base(cmd, args);
      });

      render(<SettingsModels />);
      await openEntry("settings-profile-item-p_aaaa0001");
      clearAllToasts();

      await act(async () => {
        fireEvent.click(screen.getByTestId("settings-detail-save"));
      });
      await waitFor(() => {
        expect(
          toasts.some((item) => item.text === "未能写入统一模型库,本次更改未生效;请重试"),
        ).toBe(true);
      });
      expect(toasts.some((item) => item.text.includes("disk full"))).toBe(false);

      clearAllToasts();
      fireEvent.click(screen.getByTestId("settings-detail-delete"));
      await act(async () => {
        resolveConfirm(true);
      });
      await waitFor(() => {
        expect(
          toasts.some((item) => item.text === "未能写入统一模型库,本次更改未生效;请重试"),
        ).toBe(true);
      });
      expect(toasts.some((item) => item.text.includes("keychain locked"))).toBe(false);
    } finally {
      clearAllToasts();
      unsub();
    }
  });

  it("Error 包装的 endpoint_unconfirmed 在保存时仍显示供应商名称而非内部 id", async () => {
    const toasts: Toast[] = [];
    const unsub = subscribeToasts((next) => {
      toasts.splice(0, toasts.length, ...next);
    });
    try {
      const base = invokeMock.getMockImplementation()!;
      invokeMock.mockImplementation((cmd: string, args?: unknown) => {
        if (cmd === "model_library_upsert") {
          return Promise.reject(
            new Error(`model_provider_endpoint_unconfirmed:${PROVIDER_DS.id}`),
          );
        }
        return base(cmd, args);
      });

      render(<SettingsModels />);
      await openEntry("settings-profile-item-p_aaaa0001");
      clearAllToasts();

      await act(async () => {
        fireEvent.click(screen.getByTestId("settings-detail-save"));
      });
      await waitFor(() => {
        expect(
          toasts.some(
            (item) =>
              item.text.includes("DeepSeek 官方") &&
              !item.text.includes(PROVIDER_DS.id),
          ),
        ).toBe(true);
      });
    } finally {
      clearAllToasts();
      unsub();
    }
  });

  it("warnings 中其他供应商的 endpoint_unconfirmed 优先按 pid 查 store 名称，不误用当前编辑名称", async () => {
    const toasts: Toast[] = [];
    const unsub = subscribeToasts((next) => {
      toasts.splice(0, toasts.length, ...next);
    });
    try {
      const moonshot: ModelProvider = {
        ...PROVIDER_DS,
        id: "p_bbbb0002",
        name: "Moonshot",
      };
      useStore.setState({ modelLibraryProviders: [PROVIDER_DS, moonshot] });
      mockIpc([PROVIDER_DS, moonshot]);
      const base = invokeMock.getMockImplementation()!;
      invokeMock.mockImplementation(async (cmd: string, args?: unknown) => {
        if (cmd === "model_library_upsert") {
          const res = (await base(cmd, args)) as { providers: ModelProvider[]; warnings: string[] };
          return {
            ...res,
            warnings: [
              "model_provider_endpoint_unconfirmed:p_bbbb0002",
              "model_provider_endpoint_unconfirmed:p_missing9",
            ],
          };
        }
        return base(cmd, args);
      });

      render(<SettingsModels />);
      await openEntry("settings-profile-item-p_aaaa0001");
      clearAllToasts();

      await act(async () => {
        fireEvent.click(screen.getByTestId("settings-detail-save"));
      });
      await waitFor(() => {
        expect(
          toasts.some(
            (item) =>
              item.text.includes("Moonshot") &&
              !item.text.includes("DeepSeek 官方"),
          ),
        ).toBe(true);
        expect(
          toasts.some(
            (item) =>
              item.text.includes("p_missing9") &&
              !item.text.includes("DeepSeek 官方"),
          ),
        ).toBe(true);
      });
    } finally {
      clearAllToasts();
      unsub();
    }
  });
});
