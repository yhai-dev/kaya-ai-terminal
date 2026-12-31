// agentInstallNotices 单测(2026-08-21,agent_manage 配套):
// - 同时监听 agents-install / agents-update 两个事件名;
// - Log 事件不 toast(只有 Done 才是终态);
// - Done 成功/失败分别走 info / error toast,i18n 插值完整(zh + en 双份,
//   走 setup.ts 的 i18next catalog mock —— key 拼错会拿到裸 key 而红);
// - 返回的 unlisten 真正解绑两个事件。
import { describe, it, expect, vi, beforeEach } from "vitest";

type Handler = (e: { payload: unknown }) => void;
const handlers = new Map<string, Handler>();
const unlistens: ReturnType<typeof vi.fn>[] = [];

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (event: string, handler: Handler) => {
    handlers.set(event, handler);
    const u = vi.fn();
    unlistens.push(u);
    return u;
  }),
}));

vi.mock("../toast", () => ({
  toast: {
    info: vi.fn(),
    error: vi.fn(),
    warning: vi.fn(),
    // 2026-10-21:装完 agent 的「要分析一下配置吗?」引导走带行动按钮的
    // toast(toast.action)—— mock 必须带上,否则生产代码在测试里报
    // "toast.action is not a function"。
    action: vi.fn(),
  },
  showToast: vi.fn(),
  showToastWithAction: vi.fn(),
}));

import { listen } from "@tauri-apps/api/event";
import { toast } from "../toast";
import { setTestLocale } from "../../test/setup";
import { installAgentInstallNotices } from "../agentInstallNotices";

function doneEvt(success: boolean) {
  return {
    kind: "done",
    agent_id: "claude-code",
    // 2026-10-06(P1-3):Rust Done 事件携带显示名,toast 用名不用 id。
    display_name: "Claude Code",
    success,
    code: success ? 0 : 1,
    error: success ? null : "exit code: 1",
    output_tail: ["npm ERR! boom"],
    warning: null,
    attempts: [],
  };
}

beforeEach(() => {
  handlers.clear();
  unlistens.length = 0;
  setTestLocale("zh-CN");
  vi.clearAllMocks();
});

describe("installAgentInstallNotices", () => {
  it("registers listeners for agents-install / agents-update / agents-uninstall", async () => {
    await installAgentInstallNotices();
    expect(listen).toHaveBeenCalledTimes(3);
    expect(handlers.has("agents-install")).toBe(true);
    expect(handlers.has("agents-update")).toBe(true);
    expect(handlers.has("agents-uninstall")).toBe(true);
  });

  it("uninstall done events use the uninstall-specific copy (2026-08-27)", async () => {
    await installAgentInstallNotices();
    handlers.get("agents-uninstall")!({ payload: doneEvt(true) });
    expect(vi.mocked(toast.info).mock.calls[0][0]).toContain("已卸载");
    handlers.get("agents-uninstall")!({ payload: doneEvt(false) });
    const failText = vi.mocked(toast.error).mock.calls[0][0];
    expect(failText).toContain("卸载失败");
    expect(failText).toContain("Agents");
  });

  it("log events never toast; done success toasts info with interpolated display name", async () => {
    await installAgentInstallNotices();
    const h = handlers.get("agents-install")!;
    // Log 行不 toast(刷屏)
    h({ payload: { kind: "log", agent_id: "claude-code", line: "added 1 package" } });
    expect(toast.info).not.toHaveBeenCalled();
    h({ payload: doneEvt(true) });
    expect(toast.info).toHaveBeenCalledTimes(1);
    const text = vi.mocked(toast.info).mock.calls[0][0];
    expect(text).toContain("Claude Code");
    expect(text).not.toContain("{{agent}}");
  });

  it("done failure toasts error pointing at the Agents panel", async () => {
    await installAgentInstallNotices();
    handlers.get("agents-update")!({ payload: doneEvt(false) });
    expect(toast.error).toHaveBeenCalledTimes(1);
    const text = vi.mocked(toast.error).mock.calls[0][0];
    expect(text).toContain("Claude Code");
    expect(text).toContain("Agents");
  });

  it("resolves en catalog keys when locale is en", async () => {
    setTestLocale("en");
    await installAgentInstallNotices();
    handlers.get("agents-install")!({ payload: doneEvt(true) });
    const text = vi.mocked(toast.info).mock.calls[0][0];
    expect(text).toContain("Claude Code");
    expect(text).toMatch(/installed|updated/i);
    expect(text).not.toContain("{{agent}}");
  });

  it("done success with warning also toasts a PATH warning (W3.4, 2026-08-28)", async () => {
    // 装完 detect 不到(npm prefix 不在 PATH)时 Done 带 warning ——
    // 全局路径(面板关闭 / chat 发起的安装)同样必须警告,否则该路径
    // 静默回到「只显示安装完成」的事故体验。
    await installAgentInstallNotices();
    const h = handlers.get("agents-install")!;
    h({ payload: { ...doneEvt(true), warning: "C:\\Tools\\npm-global" } });
    expect(toast.warning).toHaveBeenCalledTimes(1);
    expect(vi.mocked(toast.warning).mock.calls[0][0]).toContain("C:\\Tools\\npm-global");
    // 空串 prefix(prefix 也没查到)→ 通用文案,不带路径插值
    h({ payload: { ...doneEvt(true), warning: "" } });
    expect(toast.warning).toHaveBeenCalledTimes(2);
    expect(vi.mocked(toast.warning).mock.calls[1][0]).not.toContain("{{prefix}}");
    // 无警告的成功 done 不 toast 警告
    h({ payload: doneEvt(true) });
    expect(toast.warning).toHaveBeenCalledTimes(2);
  });

  it("done without display_name falls back to agent_id", async () => {
    // 兼容旧 payload / 测试构造:display_name 缺失时回退 agent_id,不出 undefined。
    await installAgentInstallNotices();
    const payload = doneEvt(true) as Record<string, unknown>;
    delete payload.display_name;
    handlers.get("agents-install")!({ payload });
    expect(vi.mocked(toast.info).mock.calls[0][0]).toContain("claude-code");
  });

  it("reports a Codex Chat verification error after a successful terminal update", async () => {
    await installAgentInstallNotices();
    handlers.get("agents-update")!({
      payload: {
        ...doneEvt(true),
        agent_id: "codex",
        display_name: "Codex",
        codex_chat_error: "sidecar_hash_mismatch",
      },
    });
    expect(toast.info).toHaveBeenCalledWith(expect.stringContaining("Codex"));
    expect(toast.warning).toHaveBeenCalledWith(expect.stringContaining("Kaya Chat 兼容性验证"));
    expect(toast.error).not.toHaveBeenCalled();
  });

  it("returned unlisten detaches all events", async () => {
    const unlisten = await installAgentInstallNotices();
    expect(unlistens.length).toBe(3);
    unlisten();
    expect(unlistens.every((u) => u.mock.calls.length === 1)).toBe(true);
  });
});
