import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import {
  useStore,
  notifyPersistQuotaFailure,
  notifyPersistQuotaRecovered,
  flushPersistedState,
} from "../store";

// v2.1.14:localStorage 配额写爆的用户告知从节流 toast 改为 chat 内的
// system warning banner。episode 语义:一段连续故障只推一条,写盘成功
// 恢复后(notifyPersistQuotaRecovered)重置,再次故障再推。
describe("persist quota notice (chat banner)", () => {
  beforeEach(() => {
    useStore.setState({ messages: [] });
    notifyPersistQuotaRecovered();
  });

  afterEach(() => {
    useStore.setState({ messages: [] });
    notifyPersistQuotaRecovered();
    flushPersistedState();
  });

  it("first failure pushes a system warning banner with actionable text", () => {
    notifyPersistQuotaFailure();
    const messages = useStore.getState().messages;
    expect(messages).toHaveLength(1);
    expect(messages[0]!.role).toBe("system");
    expect(messages[0]!.kind).toBe("warning");
    // 文案走 i18n(common:persistQuotaExceeded),zh-CN 默认 locale。
    expect(messages[0]!.content).toContain("本地存储已满");
    expect(messages[0]!.content).toContain("新会话");
  });

  it("repeat failures within one episode do not stack banners", () => {
    notifyPersistQuotaFailure();
    notifyPersistQuotaFailure();
    notifyPersistQuotaFailure();
    expect(useStore.getState().messages).toHaveLength(1);
  });

  it("after recovery, a new failure episode pushes a fresh banner", () => {
    notifyPersistQuotaFailure();
    expect(useStore.getState().messages).toHaveLength(1);

    notifyPersistQuotaRecovered();
    // 恢复标志重置本身不推消息。
    expect(useStore.getState().messages).toHaveLength(1);

    notifyPersistQuotaFailure();
    expect(useStore.getState().messages).toHaveLength(2);
  });

  it("en locale renders the english banner text", async () => {
    const { setTestLocale } = await import("../../test/setup");
    setTestLocale("en");
    notifyPersistQuotaFailure();
    const messages = useStore.getState().messages;
    expect(messages).toHaveLength(1);
    expect(messages[0]!.content).toContain("Local storage is full");
  });
});

// v2.1.14 review R1(Important-1):接线集成测试。两端各自有单测
// (debouncedStorage 钩子语义 / notifyPersistQuotaFailure episode 逻辑),
// 但「store 的 persist storage 工厂真的把 hooks 传进去了」这一环此前无
// 覆盖——删掉工厂里的 `{ onPersistFailure, onPersistSuccess }` 字面量,
// 全部单测仍绿而用户静默回到 console.warn-only。本测试走真实链路:
// localStorage.setItem 抛 QuotaExceededError → zustand persist →
// flushPersistedState → onPersistFailure → chat banner。
describe("persist quota notice (wiring integration)", () => {
  let setItemSpy: ReturnType<typeof vi.spyOn> | null = null;

  const throwQuota = () => {
    setItemSpy = vi
      .spyOn(Storage.prototype, "setItem")
      .mockImplementation(() => {
        throw new DOMException("quota exceeded", "QuotaExceededError");
      });
  };
  const restoreSetItem = () => {
    setItemSpy?.mockRestore();
    setItemSpy = null;
  };

  beforeEach(() => {
    useStore.setState({ messages: [] });
    notifyPersistQuotaRecovered();
    // 先把 beforeEach 的 setState 产生的 pending 写排掉,保证每个用例
    // 从「无 pending、无故障」的干净状态开始。
    flushPersistedState();
  });

  afterEach(() => {
    restoreSetItem();
    useStore.setState({ messages: [] });
    notifyPersistQuotaRecovered();
    flushPersistedState();
  });

  it("quota failure on the real persist path pushes exactly one banner, recovery re-arms", () => {
    throwQuota();
    useStore.setState({ lastUpdateCheckAt: Date.now() });
    flushPersistedState();
    expect(useStore.getState().messages).toHaveLength(1);
    expect(useStore.getState().messages[0]!.kind).toBe("warning");

    // 同一 episode 内第二次失败:不叠加。
    useStore.setState({ lastUpdateCheckAt: Date.now() });
    flushPersistedState();
    expect(useStore.getState().messages).toHaveLength(1);

    // 写盘恢复成功:episode 重置。
    restoreSetItem();
    useStore.setState({ lastUpdateCheckAt: Date.now() });
    flushPersistedState();
    expect(useStore.getState().messages).toHaveLength(1);

    // 新的故障 episode:重新推一条。
    throwQuota();
    useStore.setState({ lastUpdateCheckAt: Date.now() });
    flushPersistedState();
    expect(useStore.getState().messages).toHaveLength(2);
  });
});
