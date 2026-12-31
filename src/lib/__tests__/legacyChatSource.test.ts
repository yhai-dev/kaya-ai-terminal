// 2026-11-23 PR #203 终审修复:未上推旧 Chat 条目(legacy `m_` 源)的
// 逐 ID 内存单飞领用(src/lib/secrets.ts)。三方共用 —— 显式删除
// (SettingsModels.deleteProfile)、显式旧条目保存(save 上推)、boot 迁移
// (migrateChatProfilesToLibrary)—— 保证清理专属 key 时迁移 / 保存不在
// 同槽读写;复制前移(switchActiveModel / initSecretsFromKeychain 的
// legacy 回落)也只在该旧源仍在且拿得到票时写同一槽,删除后到达的迟到
// 回包不得复写专属 key。纯内存、同一 renderer,无跨进程语义。
import { describe, it, expect, beforeEach } from "vitest";
import { useStore, builtinModelProfile, type ModelProfile } from "../store";
import {
  acquireLegacyChatSource,
  copyIntoLegacySlot,
  isLegacyChatEntryId,
  llmApiKeyName,
  releaseLegacyChatSource,
} from "../secrets";
import { invokeMock } from "../../test/setup";

const legacyProfile: ModelProfile = {
  id: "m_aaaa0001",
  kind: "byok",
  name: "DeepSeek 官方",
  baseUrl: "https://api.deepseek.com/v1",
  model: "deepseek-chat",
  reasoningModel: "deepseek-chat",
  thinking: false,
  maxContextMessages: 50,
  legacyKeyFallback: true,
};

/** 用 Map 模拟 keychain。 */
function mockKeychain(initial: Record<string, string> = {}) {
  const keychain = new Map<string, string>(Object.entries(initial));
  invokeMock.mockImplementation(async (cmd, args) => {
    const a = (args ?? {}) as { key?: string; value?: string };
    if (cmd === "secret_get") return keychain.get(a.key!) ?? null;
    if (cmd === "secret_set") {
      keychain.set(a.key!, a.value!);
      return undefined;
    }
    if (cmd === "secret_delete") {
      keychain.delete(a.key!);
      return undefined;
    }
    return undefined;
  });
  return keychain;
}

beforeEach(() => {
  localStorage.clear();
  invokeMock.mockReset();
  useStore.setState({
    modelProfiles: [builtinModelProfile()],
    activeModelId: "builtin",
    legacyChatProfiles: [],
  });
});

describe("isLegacyChatEntryId(旧 m_ 源的精准形态)", () => {
  it("只接受 m_ + 8 位小写 hex;其余一律拒绝", () => {
    expect(isLegacyChatEntryId("m_aaaa0001")).toBe(true);
    expect(isLegacyChatEntryId("m_1234abcd")).toBe(true);
    // 历史 v1 entry id 之外的形态都不是「旧 m_ 源」—— 不得当作可清理对象
    expect(isLegacyChatEntryId("m_aaaa000")).toBe(false); // 7 位
    expect(isLegacyChatEntryId("m_aaaa00012")).toBe(false); // 9 位
    expect(isLegacyChatEntryId("m_AAAA0001")).toBe(false); // 大写
    expect(isLegacyChatEntryId("m_otherbyok")).toBe(false); // 非 hex
    expect(isLegacyChatEntryId("p_aaaa0001")).toBe(false); // 新 provider id
    expect(isLegacyChatEntryId("")).toBe(false);
    expect(isLegacyChatEntryId("m_aaaa0001:x")).toBe(false);
    // 拒绝清理不等于拒绝运行:不因此放宽其它 key 的既有行为
  });
});

describe("旧 m_ 源单飞领用(acquire/release)", () => {
  it("空闲拿票、持票期间二次领取失败、释放后可再领取", () => {
    const lease = acquireLegacyChatSource("m_aaaa0001");
    expect(lease).not.toBeNull();
    // 忙:同一旧源的第二方(删除/保存/迁移/复制前移)不得竞争
    expect(acquireLegacyChatSource("m_aaaa0001")).toBeNull();
    releaseLegacyChatSource(lease);
    const again = acquireLegacyChatSource("m_aaaa0001");
    expect(again).not.toBeNull();
    releaseLegacyChatSource(again);
  });

  it("不同旧源互不阻塞", () => {
    const a = acquireLegacyChatSource("m_aaaa0001");
    const b = acquireLegacyChatSource("m_bbbb0002");
    expect(a).not.toBeNull();
    expect(b).not.toBeNull();
    releaseLegacyChatSource(a);
    releaseLegacyChatSource(b);
  });

  it("非旧 m_ 形态拒绝发票(不能拿来当通用互斥锁)", () => {
    expect(acquireLegacyChatSource("p_aaaa0001")).toBeNull();
    expect(acquireLegacyChatSource("Custom_Thing")).toBeNull();
    expect(acquireLegacyChatSource("m_otherbyok")).toBeNull();
  });

  it("过期票释放不得摘掉较新的持有者", () => {
    const old = acquireLegacyChatSource("m_aaaa0001");
    releaseLegacyChatSource(old);
    const cur = acquireLegacyChatSource("m_aaaa0001");
    // 旧票(已释放)再 release 一次不得影响当前持有者
    releaseLegacyChatSource(old);
    expect(acquireLegacyChatSource("m_aaaa0001")).toBeNull();
    releaseLegacyChatSource(cur);
    const again = acquireLegacyChatSource("m_aaaa0001");
    expect(again).not.toBeNull();
    releaseLegacyChatSource(again);
  });
});

describe("copyIntoLegacySlot(复制前移的互斥写,PR #203)", () => {
  it("非旧 m_ 槽(新 p_ provider):维持既有行为,直接写", async () => {
    const keychain = mockKeychain();
    await copyIntoLegacySlot("p_aaaa0001", llmApiKeyName("p_aaaa0001"), "sk-x");
    expect(keychain.get(llmApiKeyName("p_aaaa0001"))).toBe("sk-x");
  });

  it("旧 m_ 槽:旧源仍在且空闲 → 持票写入", async () => {
    const keychain = mockKeychain();
    useStore.setState({ legacyChatProfiles: [legacyProfile] });
    await copyIntoLegacySlot("m_aaaa0001", llmApiKeyName("m_aaaa0001"), "sk-legacy");
    expect(keychain.get(llmApiKeyName("m_aaaa0001"))).toBe("sk-legacy");
  });

  it("旧 m_ 槽:旧源已被摘除(显式删除完成)→ 跳过,不写", async () => {
    const keychain = mockKeychain();
    // legacyChatProfiles 为空 = 删除已摘条目的迟到回包场景
    await copyIntoLegacySlot("m_aaaa0001", llmApiKeyName("m_aaaa0001"), "sk-legacy");
    expect(keychain.size).toBe(0);
    expect(
      invokeMock.mock.calls.filter(([c]) => c === "secret_set"),
    ).toHaveLength(0);
  });

  it("旧 m_ 槽:显式删除/迁移/保存持票期间 → 跳过本次复制,释放后可重试", async () => {
    const keychain = mockKeychain();
    useStore.setState({ legacyChatProfiles: [legacyProfile] });
    const lease = acquireLegacyChatSource("m_aaaa0001");
    await copyIntoLegacySlot("m_aaaa0001", llmApiKeyName("m_aaaa0001"), "sk-legacy");
    expect(keychain.size).toBe(0);
    releaseLegacyChatSource(lease);
    // 释放后下一切换/启动的重试照常写
    await copyIntoLegacySlot("m_aaaa0001", llmApiKeyName("m_aaaa0001"), "sk-legacy");
    expect(keychain.get(llmApiKeyName("m_aaaa0001"))).toBe("sk-legacy");
  });
});
