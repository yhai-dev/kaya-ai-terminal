import { beforeEach, describe, expect, it, vi } from "vitest";
import { useStore } from "../store";
import { handleTaskIntent } from "../taskChat";
import { detectTaskIntent } from "../taskIntent";

vi.mock("../taskClient", () => ({
  llmExtractTasks: vi.fn(),
}));

import { llmExtractTasks } from "../taskClient";

describe("handleTaskIntent", () => {
  beforeEach(() => {
    useStore.setState({ tasks: [], taskFolders: [], messages: [] });
    vi.mocked(llmExtractTasks).mockReset();
  });

  it("list renders empty message when no tasks", async () => {
    const ok = await handleTaskIntent({ kind: "list" });
    expect(ok).toBe(true);
    expect(useStore.getState().messages.at(-1)?.content).toContain("当前没有任务");
  });

  it("add appends a task and replies", async () => {
    const ok = await handleTaskIntent({ kind: "add", title: "写周报" });
    expect(ok).toBe(true);
    expect(useStore.getState().tasks.map((t) => t.title)).toEqual(["写周报"]);
  });

  it("extract pushes a pending confirmation card on success", async () => {
    vi.mocked(llmExtractTasks).mockResolvedValue([{ title: "a" }, { title: "b" }]);
    const ok = await handleTaskIntent(detectTaskIntent("提炼任务：写周报 联系法务"));
    expect(ok).toBe(true);
    const msg = useStore.getState().messages.find((m) => m.taskDraft);
    expect(msg?.taskDraft?.status).toBe("pending");
    expect(msg?.taskDraft?.tasks).toEqual([{ title: "a" }, { title: "b" }]);
  });

  it("update resolves task by index and patches", async () => {
    useStore.getState().addTasks(["a"]);
    const ok = await handleTaskIntent({ kind: "update", ref: { by: "index", index: 1 }, newTitle: "b" });
    expect(ok).toBe(true);
    expect(useStore.getState().tasks[0]!.title).toBe("b");
  });

  it("delete removes task and replies", async () => {
    useStore.getState().addTasks(["a", "b"]);
    const ok = await handleTaskIntent({ kind: "delete", ref: { by: "title", title: "a" } });
    expect(ok).toBe(true);
    expect(useStore.getState().tasks.map((t) => t.title)).toEqual(["b"]);
  });

  it("list with tasks renders a numbered list", async () => {
    useStore.getState().addTasks(["a", "b"]);
    const ok = await handleTaskIntent({ kind: "list" });
    expect(ok).toBe(true);
    const content = useStore.getState().messages.at(-1)?.content ?? "";
    expect(content).toContain("1. a");
    expect(content).toContain("2. b");
  });

  it("list renders three status icons: ✅ done / 🔄 in progress / ⬜ pending (v36)", async () => {
    useStore.getState().addTasks(["待办", "进行中", "已完成"]);
    const ids = useStore.getState().tasks.map((t) => t.id);
    useStore.getState().toggleTaskInProgress(ids[1]!);
    useStore.getState().toggleTask(ids[2]!);
    const ok = await handleTaskIntent({ kind: "list" });
    expect(ok).toBe(true);
    const content = useStore.getState().messages.at(-1)?.content ?? "";
    expect(content).toContain("⬜ 1. 待办");
    expect(content).toContain("🔄 2. 进行中");
    expect(content).toContain("✅ 3. 已完成");
  });

  it("list groups tasks by folder, keeping global numbering", async () => {
    useStore.getState().addFolder("工作");
    const folderId = useStore.getState().taskFolders[0]!.id;
    useStore.getState().addTasks(["a"]);
    useStore.getState().addTasks(["b"], folderId);
    const ok = await handleTaskIntent({ kind: "list" });
    expect(ok).toBe(true);
    const content = useStore.getState().messages.at(-1)?.content ?? "";
    // 未分组在前(组头无 📁,与文件夹区分),文件夹按 createdAt 序;
    // 序号仍是扁平 tasks 的全局序号;组间空行分隔。
    expect(content).toContain("未分组\n");
    expect(content).not.toContain("📁 未分组");
    expect(content).toContain("📁 工作");
    expect(content).toContain("\n\n📁 工作");
    expect(content).toContain("1. a");
    expect(content).toContain("2. b");
    expect(content.indexOf("未分组")).toBeLessThan(content.indexOf("工作"));
  });

  it("extract empty result turns placeholder into a warning", async () => {
    vi.mocked(llmExtractTasks).mockResolvedValue([]);
    const ok = await handleTaskIntent(detectTaskIntent("提炼任务：x"));
    expect(ok).toBe(true);
    expect(useStore.getState().messages.at(-1)?.kind).toBe("warning");
  });

  it("extract error turns placeholder into an error", async () => {
    vi.mocked(llmExtractTasks).mockRejectedValue(new Error("boom"));
    const ok = await handleTaskIntent(detectTaskIntent("提炼任务：x"));
    expect(ok).toBe(true);
    expect(useStore.getState().messages.at(-1)?.kind).toBe("error");
  });

  it("extract entitlement error → 友好门禁文案(与 chat 主路径共用映射,内部格式不上屏)", async () => {
    // 2026-09-06 review R2:提炼失败的 entitlement 错误走
    // auth.ts::entitlementFriendlyText 同一映射 —— 订阅过期给 BYOK
    // 引导(不只推续费),feature=builtin_chat 同样给双路径。
    vi.mocked(llmExtractTasks).mockRejectedValue(
      new Error("entitlement: subscription expired (plan=Monthly, status=Expired)"),
    );
    const ok = await handleTaskIntent(detectTaskIntent("提炼任务：x"));
    expect(ok).toBe(true);
    const last = useStore.getState().messages.at(-1);
    expect(last?.kind).toBe("error");
    expect(last?.content).toContain("订阅已过期");
    expect(last?.content).not.toContain("entitlement:");

    vi.mocked(llmExtractTasks).mockRejectedValue(
      new Error(
        "entitlement: subscription required (feature=builtin_chat, plan=Trial, status=Expired)",
      ),
    );
    await handleTaskIntent(detectTaskIntent("提炼任务：x"));
    const last2 = useStore.getState().messages.at(-1);
    expect(last2?.content).toContain("内置模型需要有效订阅");
    expect(last2?.content).not.toContain("entitlement:");
  });

  it("extract 网关错误哨兵 → 经 localizeChatError 本地化，不暴露裸哨兵", async () => {
    const cases = [
      { raw: "gateway_unavailable", hint: "本地模型网关已停止或不可用" },
      { raw: "gateway_owner_blocked:com.kaya.dev", hint: "com.kaya.dev" },
      { raw: "API error: gateway_route_revoked", hint: "网关路由或凭据已变更或失效" },
      { raw: "chatgpt_subscription_unqualified", hint: "ChatGPT 订阅模型" },
    ];
    for (const c of cases) {
      vi.mocked(llmExtractTasks).mockRejectedValue(new Error(c.raw));
      const ok = await handleTaskIntent(detectTaskIntent("提炼任务：x"));
      expect(ok).toBe(true);
      const last = useStore.getState().messages.at(-1);
      expect(last?.kind).toBe("error");
      expect(last?.content).toContain("任务提炼失败");
      expect(last?.content).toContain(c.hint);
      expect(last?.content).not.toContain("gateway_unavailable");
      expect(last?.content).not.toContain("gateway_owner_blocked");
      expect(last?.content).not.toContain("gateway_route_revoked");
      expect(last?.content).not.toContain("chatgpt_subscription_unqualified");
    }
  });

  it("update notFound leaves the task untouched", async () => {
    useStore.getState().addTasks(["a"]);
    const ok = await handleTaskIntent({ kind: "update", ref: { by: "index", index: 99 }, newTitle: "x" });
    expect(ok).toBe(true);
    expect(useStore.getState().tasks[0]!.title).toBe("a");
  });

  it("update emptyTitle leaves the task untouched", async () => {
    useStore.getState().addTasks(["a"]);
    const ok = await handleTaskIntent({ kind: "update", ref: { by: "index", index: 1 }, newTitle: "   " });
    expect(ok).toBe(true);
    expect(useStore.getState().tasks[0]!.title).toBe("a");
  });

  it("delete notFound returns true without crashing", async () => {
    const ok = await handleTaskIntent({ kind: "delete", ref: { by: "title", title: "nope" } });
    expect(ok).toBe(true);
  });

  it("clear empties the whole list and replies", async () => {
    useStore.getState().addTasks(["a", "b"]);
    const ok = await handleTaskIntent({ kind: "clear" });
    expect(ok).toBe(true);
    expect(useStore.getState().tasks).toEqual([]);
    expect(useStore.getState().messages.at(-1)?.content).toContain("已清空");
  });

  it("clear on empty list replies the empty message", async () => {
    const ok = await handleTaskIntent({ kind: "clear" });
    expect(ok).toBe(true);
    expect(useStore.getState().messages.at(-1)?.content).toContain("当前没有任务");
  });

  it("list 不含归档任务,剩余序号连续不重编(v46)", async () => {
    useStore.getState().addTasks(["a", "b", "c", "d"]);
    const ids = useStore.getState().tasks.map((t) => t.id);
    // 归档中间两条:剩余任务重编为 1..2,归档不占序号、不输出。
    useStore.getState().toggleTaskArchived(ids[1]!);
    useStore.getState().toggleTaskArchived(ids[2]!);
    const ok = await handleTaskIntent({ kind: "list" });
    expect(ok).toBe(true);
    const content = useStore.getState().messages.at(-1)?.content ?? "";
    expect(content).toContain("1. a");
    expect(content).toContain("2. d");
    expect(content).not.toContain("b");
    expect(content).not.toContain("c");
    // 无跳号:不存在 3./4. 行。
    expect(content).not.toMatch(/[34]\. /);
  });

  it("list 分组输出同样跳过归档,序号按可见任务重编(v46)", async () => {
    useStore.getState().addFolder("工作");
    const folderId = useStore.getState().taskFolders[0]!.id;
    useStore.getState().addTasks(["未分组任务"]);
    useStore.getState().addTasks(["组内归档", "组内活跃"], folderId);
    useStore
      .getState()
      .toggleTaskArchived(useStore.getState().tasks[1]!.id);
    const ok = await handleTaskIntent({ kind: "list" });
    expect(ok).toBe(true);
    const content = useStore.getState().messages.at(-1)?.content ?? "";
    expect(content).toContain("📁 工作");
    expect(content).toContain("1. 未分组任务");
    expect(content).toContain("2. 组内活跃");
    expect(content).not.toContain("组内归档");
  });

  it("list 全部归档 → 空列表文案(v46)", async () => {
    useStore.getState().addTasks(["a", "b"]);
    for (const t of useStore.getState().tasks) {
      useStore.getState().toggleTaskArchived(t.id);
    }
    const ok = await handleTaskIntent({ kind: "list" });
    expect(ok).toBe(true);
    expect(useStore.getState().messages.at(-1)?.content).toContain("当前没有任务");
  });

  it("归档中间一条后按可见序号 delete 命中正确任务(v2.3.4 review B)", async () => {
    useStore.getState().addTasks(["a", "b", "c"]);
    const ids = useStore.getState().tasks.map((t) => t.id);
    useStore.getState().toggleTaskArchived(ids[1]!); // 归档 b,可见变为 a(1) c(2)
    const ok = await handleTaskIntent({ kind: "delete", ref: { by: "index", index: 2 } });
    expect(ok).toBe(true);
    // 可见序号 2 = c;修复前按未过滤数组解析会删掉已归档的 b。
    const left = useStore.getState().tasks.map((t) => t.title);
    expect(left).toEqual(["a", "b"]);
    expect(useStore.getState().tasks[1]!.archived).toBe(true); // b 仍在(归档中)
  });

  it("归档中间一条后按可见序号 update 命中正确任务(v2.3.4 review B)", async () => {
    useStore.getState().addTasks(["a", "b", "c"]);
    const ids = useStore.getState().tasks.map((t) => t.id);
    useStore.getState().toggleTaskArchived(ids[1]!);
    const ok = await handleTaskIntent({ kind: "update", ref: { by: "index", index: 2 }, newTitle: "c2" });
    expect(ok).toBe(true);
    expect(useStore.getState().tasks.map((t) => t.title)).toEqual(["a", "b", "c2"]);
  });

  it("title 分支仍按全量查找(归档任务可按标题命中)", async () => {
    useStore.getState().addTasks(["a", "b"]);
    useStore.getState().toggleTaskArchived(useStore.getState().tasks[0]!.id);
    const ok = await handleTaskIntent({ kind: "delete", ref: { by: "title", title: "a" } });
    expect(ok).toBe(true);
    expect(useStore.getState().tasks.map((t) => t.title)).toEqual(["b"]);
  });

  it("e2e: 删除任务清单 clears the whole list via detectTaskIntent", async () => {
    useStore.getState().addTasks(["写周报", "联系法务"]);
    const ok = await handleTaskIntent(detectTaskIntent("删除任务清单"));
    expect(ok).toBe(true);
    expect(useStore.getState().tasks).toEqual([]);
    expect(useStore.getState().messages.at(-1)?.content).toContain("已清空");
  });

  it("e2e: 删除任务清单 写周报 removes only the named task", async () => {
    useStore.getState().addTasks(["写周报", "联系法务"]);
    const ok = await handleTaskIntent(detectTaskIntent("删除任务清单 写周报"));
    expect(ok).toBe(true);
    expect(useStore.getState().tasks.map((t) => t.title)).toEqual(["联系法务"]);
  });
});

// 标题优先精确匹配(2026-09-21,1b7e8224):v49 时代的硬伤 #12 修复,
// 与 todos/tasks 实体拆分正交,还原 folder 时保留。
describe("taskChat 标题优先匹配", () => {
  beforeEach(() => {
    useStore.setState({ tasks: [], taskFolders: [], messages: [] });
  });

  it("纯数字标题优先按标题命中,不落序号兜底", async () => {
    const st = useStore.getState();
    st.addTasks(["买牛奶", "3"]); // 「3」是第 2 条的标题
    // 「删除待办 3」:标题「3」命中第 2 条,而不是序号 3(不存在)。
    await handleTaskIntent({ kind: "delete", ref: { by: "index", index: 3 } });
    const titles = useStore.getState().tasks.map((t) => t.title);
    expect(titles).toEqual(["买牛奶"]);
  });

  it("标题与序号都不可解析时回 notFound", async () => {
    useStore.getState().addTasks(["买牛奶"]);
    await handleTaskIntent({ kind: "delete", ref: { by: "index", index: 9 } });
    const last = useStore.getState().messages.at(-1);
    expect(last?.content).toContain("没有找到对应的任务");
  });
});
