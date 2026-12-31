// 绑定前缀 TS 镜像 ↔ Rust agent_binding.rs 的 golden 镜像测试
// (2026-09-15,远程访问 Phase 0-C)。
//
// 前缀组装已下沉 Rust(kaya-core/llm/agent_binding.rs),这里用与 Rust
// 单测同值的 golden 常量锁「TS 镜像(buildAgentTargetPrefix)== Rust
// 输出」逐字节一致(镜像先例:id_cn_entropy_mirror.rs ↔ scrubber.test.ts
// 的 round-2 mirror parity 块)。golden 常量改动必须双侧同 PR。
//
// i18n 走 setup.ts 的 mock(读真实 public/locales JSON),setTestLocale
// 切换 zh-CN / en;Rust 侧模板由 kaya-core/build.rs 从同一份 JSON 内嵌,
// 两侧天然同源。
import { describe, it, expect, beforeEach } from "vitest";
import i18n from "i18next";
import { setTestLocale } from "../../test/setup";
import { buildAgentTargetPrefix } from "../agentBindingPrefix";
import type { AgentTargetArg } from "../llmClient";

// 与 Rust 单测同一基准时间戳(kaya-core agent_binding.rs tests::NOW)。
const NOW = 1_758_000_000_000;

// ─── golden 镜像向量(与 Rust agent_binding.rs tests 同值常量)─────
const GOLDEN_ZH =
  "[host 上下文] 本会话已绑定 coding agent Kimi Code(agent_id: kimi-code),在终端 tab「kimi pane」(tab_id: p1)。用户对它所在 tab 的意图(切模式/换模型/权限/执行它的命令)默认转译给该 agent:优先转译为它的原生斜杠命令/按键经 terminal_write 发送;命令参考见 ~/.kaya/docs/agents/kimi-code/INDEX.md。";
const GOLDEN_EN =
  '[host context] This session is bound to coding agent Kimi Code (agent_id: kimi-code) in terminal tab "kimi pane" (tab_id: p1). User intents about that tab (mode/model/permission changes, running its commands) are relayed to this agent by default: prefer translating them into the agent\'s native slash commands/keys via terminal_write; command reference: ~/.kaya/docs/agents/kimi-code/INDEX.md.';
const GOLDEN_ZH_WAITING_5MIN = "该 agent 最近状态:正在等待用户确认(5 分钟前)。";
const GOLDEN_EN_WAITING_5MIN =
  "Latest observed state of this agent: waiting for user confirmation (5 min ago).";

function binding(): AgentTargetArg {
  return {
    tab_id: "p1",
    agent_id: "kimi-code",
    display_name: "Kimi Code",
    label: "kimi pane",
  };
}

function withActivity(kind: string, ageMs: number): AgentTargetArg {
  return { ...binding(), recent_activity: { kind, at_ms: NOW - ageMs } };
}

beforeEach(() => {
  setTestLocale("zh-CN");
});

describe("buildAgentTargetPrefix ↔ Rust agent_binding golden 镜像", () => {
  it("zh 前缀逐字节命中 golden", () => {
    expect(buildAgentTargetPrefix(binding(), NOW)).toBe(GOLDEN_ZH);
  });

  it("en 前缀逐字节命中 golden", () => {
    setTestLocale("en");
    expect(buildAgentTargetPrefix(binding(), NOW)).toBe(GOLDEN_EN);
  });

  it("附最近状态锚点:zh/en 状态句逐字节命中 golden", () => {
    const b = withActivity("waiting", 5 * 60_000);
    expect(buildAgentTargetPrefix(b, NOW)).toBe(`${GOLDEN_ZH} ${GOLDEN_ZH_WAITING_5MIN}`);
    setTestLocale("en");
    expect(buildAgentTargetPrefix(b, NOW)).toBe(`${GOLDEN_EN} ${GOLDEN_EN_WAITING_5MIN}`);
  });

  it("全部已知 kind 渲染各自短标签", () => {
    const cases: [string, string, string][] = [
      ["waiting", "正在等待用户确认", "waiting for user confirmation"],
      ["idle", "已完成当前任务(画面空闲)", "finished its current task (screen idle)"],
      ["busy", "画面活动(可能在处理中)", "screen active (possibly working)"],
      ["agent_appeared", "刚启动", "just started"],
      ["agent_exited", "已退出", "exited"],
    ];
    for (const [kind, zh, en] of cases) {
      const b = withActivity(kind, 60_000);
      expect(buildAgentTargetPrefix(b, NOW)).toContain(zh);
      setTestLocale("en");
      expect(buildAgentTargetPrefix(b, NOW)).toContain(en);
      setTestLocale("zh-CN");
    }
  });

  it("未知 kind 不附状态句", () => {
    expect(buildAgentTargetPrefix(withActivity("resolved", 60_000), NOW)).toBe(GOLDEN_ZH);
    setTestLocale("en");
    expect(buildAgentTargetPrefix(withActivity("some_future_kind", 60_000), NOW)).toBe(GOLDEN_EN);
  });

  it("分钟取整与 Rust 同口径(1.5 → 2;未来时间戳钳制 0)", () => {
    expect(buildAgentTargetPrefix(withActivity("idle", 90_000), NOW)).toContain("(2 分钟前)");
    expect(buildAgentTargetPrefix(withActivity("idle", 89_999), NOW)).toContain("(1 分钟前)");
    expect(buildAgentTargetPrefix(withActivity("idle", -60_000), NOW)).toContain("(0 分钟前)");
  });
});

// ─── 换绑便签标记(2026-11-11,#172 终审)──────────────────────────
//
// 换绑便签是壳层注入的第三个机器前缀(前端 bindAgentTarget 写一次性便签,
// runAgent prepend 到出站 user_text)。Rust 侧从同一份 locale JSON 构建期
// 派生「首个占位符之前的固定文本」(agent_binding::target_switched_note_marker),
// reply_language 按它把便签从用户正文里剥掉 —— 免得换绑后的首条跨语言
// 消息把回答语言带偏。
//
// 这里用与 Rust 单测同值的 golden 常量锁「TS 渲染的便签以该标记开头」。
// 文案改了标记跟着改,两侧一起改(镜像先例同本文件其余用例)。
const SWITCH_NOTE_MARKER_ZH = "[上下文提示] 用户已将目标 agent 从「";
const SWITCH_NOTE_MARKER_EN = '[Context note] The user switched the target agent from "';

describe("换绑便签标记 ↔ Rust agent_binding 镜像", () => {
  const note = () =>
    i18n.t("chat:commands.targetSwitchedNote", {
      fromTab: "kimi pane",
      fromAgent: "Kimi Code",
      toTab: "claude pane",
      toAgent: "Claude Code",
    });

  it("zh 便签以 golden 标记开头", () => {
    expect(note().startsWith(SWITCH_NOTE_MARKER_ZH)).toBe(true);
  });

  it("en 便签以 golden 标记开头", () => {
    setTestLocale("en");
    expect(note().startsWith(SWITCH_NOTE_MARKER_EN)).toBe(true);
  });
});
