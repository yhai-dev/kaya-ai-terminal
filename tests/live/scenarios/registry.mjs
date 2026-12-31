// Task 4: 页面内固定场景闭集(值为 `async (ctx) => evidence`)。
// Task 5 追加 kimi-model / kimi-thinking / kimi-permission 与闭集内条目
// fresh-default-kimi(C 实例,supervisor 内部驱动,不出现在用户可选
// --scenario 矩阵的默认集里)。后续任务(Task 6–7)只向 Map 追加
// codex/claude/opencode 条目,不改动既有键。
//
// Task 6H:追加 codex 的**双向** model 场景(codex-model / codex-model-return)
// 与 setup 相 codex-instances、fresh-default-codex(真实 C)。
// Task 6J:追加 claude 的 model 双向(claude-model / claude-model-return)
// 与 setup 相 claude-instances、fresh-default-claude(真实 C)。
// Task 6L:追加 opencode 的 model 双向(opencode-model /
// opencode-model-return)与 setup 相 opencode-instances、
// fresh-default-opencode(真实 C)。
// Task 6M:追加 opencode 的 thinking / Permission 双向
// (opencode-thinking / opencode-thinking-return / opencode-permission /
// opencode-permission-return)。
import { boot } from "./boot.mjs";
import { gateway } from "./gateway.mjs";
import { verifyLaunchRequests } from "./runtime-field.mjs";
import { runKimiField, runKimiInstances } from "./kimi.mjs";
import { runCodexField, runCodexInstances } from "./codex.mjs";
import { runClaudeField, runClaudeInstances } from "./claude.mjs";
import { runOpencodeField, runOpencodeInstances } from "./opencode.mjs";
import { freshDefaultClaude, freshDefaultCodex, freshDefaultKimi, freshDefaultOpencode } from "./fresh-default.mjs";
import { runG2Setup } from "./g2-setup.mjs";
import { runG2NativeSetup } from "./g2-native-setup.mjs";
import { runG2NativeWaitProbe } from "./g2-native-wait-probe.mjs";
import { runG2InjectedGapProbe, runG2InjectedConflictProbe } from "./g2-injected-gap-probe.mjs";
import { runG2FixtureProbe } from "./g2-probe.mjs";
import { runG2Sample } from "./g2-sample.mjs";
import { runG2DraftDiagnostic } from "./g2-draft-diagnostic.mjs";
import { runG2InputEdit } from "./g2-input-edit.mjs";
import { runG2ColdStart } from "./g2-cold-start.mjs";
import { runG2SlowStart } from "./g2-slow-start.mjs";
import { runG2WaitProbe } from "./g2-wait-probe.mjs";
import { runG2FailureRetry } from "./g2-failure-retry.mjs";
import { runG2InterruptProbe } from "./g2-interrupt.mjs";

export const SCENARIOS = new Map([
  ["boot", boot],
  ["gateway", gateway],
  ["launch-requests", verifyLaunchRequests],
  ["g2-setup", runG2Setup],
  ["g2-native-setup", runG2NativeSetup],
  ["g2-native-wait-probe", runG2NativeWaitProbe],
  ["g2-injected-gap-probe", runG2InjectedGapProbe],
  ["g2-injected-conflict-probe", runG2InjectedConflictProbe],
  ["g2-fixture-probe", runG2FixtureProbe],
  ["g2-sample", runG2Sample],
  ["g2-draft-diagnostic", runG2DraftDiagnostic],
  ["g2-input-edit", runG2InputEdit],
  ["g2-cold-start", runG2ColdStart],
  ["g2-slow-start", runG2SlowStart],
  ["g2-wait-probe", runG2WaitProbe],
  ["g2-failure-retry", runG2FailureRetry],
  ["g2-interrupt-probe", runG2InterruptProbe],
  // setup 相:supervisor 内部前置(不在用户可选矩阵默认集里),不判 diff。
  ["kimi-instances", runKimiInstances],
  ["kimi-model", (ctx) => runKimiField(ctx, { field: "model", target: "live-b" })],
  // 往返相:与前向同一个 app 实例、同一 A pane,把模型改回支持目标
  // (live-a = 默认绑定)。证据单独成条(报告键 model-return),不覆盖前向。
  ["kimi-model-return", (ctx) => runKimiField(ctx, { field: "model", target: "live-a" })],
  // Task 6G:思考档位的双向(前向 high → xhigh,返回 xhigh → high)。
  // 返回目标 = **它自己的前向**在当轮取到的真实基线(supervisor 传给
  // 页面);本轮没有前向时用场景声明的出厂默认目标。
  ["kimi-thinking", (ctx) => runKimiField(ctx, { field: "thinking", target: "xhigh", mode: "forward" })],
  ["kimi-thinking-return", (ctx) => runKimiField(ctx, { field: "thinking", target: "high", mode: "return" })],
  // Task 6G:Permission 的双向(前向 manual → ask when needed,返回回到
  // manual = 出厂默认)。
  ["kimi-permission", (ctx) => runKimiField(ctx, { field: "permission", target: "ask when needed", mode: "forward" })],
  ["kimi-permission-return", (ctx) => runKimiField(ctx, { field: "permission", target: "manual", mode: "return" })],
  ["fresh-default-kimi", freshDefaultKimi],
  // Task 6H:codex 的 model 双向(前向 live-a → live-b,返回 live-b →
  // live-a)。返回目标 = **它自己的前向**在当轮取到的真实基线别名
  // (supervisor 传给页面);场景声明的 live-a 只是「本轮没有前向」时的
  // 兜底,不参与有前向的判定。
  ["codex-instances", runCodexInstances],
  ["codex-model", (ctx) => runCodexField(ctx, { field: "model", target: "live-b", mode: "forward" })],
  ["codex-model-return", (ctx) => runCodexField(ctx, { field: "model", target: "live-a", mode: "return" })],
  // Task 6I:codex 的 thinking / permission 双向(前向 → 返回)。
  // 名义计划:thinking xhigh 往返、permission read only 往返。实际目标
  // 由当轮真实基线驱动:前向目标 = 声明档位(与基线相同时在候选集合内
  // 替换);返回目标 = **它自己的前向**在当轮探测到的真实基线(supervisor
  // 传给页面);本轮没有前向 → not_proven(不用历史默认)。
  ["codex-thinking", (ctx) => runCodexField(ctx, { field: "thinking", target: "xhigh", mode: "forward" })],
  ["codex-thinking-return", (ctx) => runCodexField(ctx, { field: "thinking", target: "xhigh", mode: "return" })],
  ["codex-permission", (ctx) => runCodexField(ctx, { field: "permission", target: "read only", mode: "forward" })],
  ["codex-permission-return", (ctx) => runCodexField(ctx, { field: "permission", target: "read only", mode: "return" })],
  ["fresh-default-codex", freshDefaultCodex],
  // Task 6J:claude 的 model 双向(前向 live-a → live-b,返回 live-b →
  // live-a)。返回目标 = **它自己的前向**在当轮探测到的真实基线别名
  // (supervisor 传给页面);场景声明的 live-a 只是「本轮没有前向」时的
  // 兜底,不参与有前向的判定。Claude 状态栏没有模型段 —— 基线与 fresh C
  // 只认当轮只读原生探测(✔ 行反查目录别名),不用绑定兜底冒充。
  ["claude-instances", runClaudeInstances],
  ["claude-model", (ctx) => runClaudeField(ctx, { field: "model", target: "live-b", mode: "forward" })],
  ["claude-model-return", (ctx) => runClaudeField(ctx, { field: "model", target: "live-a", mode: "return" })],
  // Task 6K:claude 的 thinking / permission 双向。thinking 走生产 `/effort`
  // slider(提交只用 `s`,session-only);Permission 走 Shift+Tab 有界循环
  // (当前模式读不到绝不盲按)。返回目标 = **它自己的前向**在当轮取到的
  // 真实基线(supervisor 传给页面);standalone return 缺前向 → 零提交
  // not_proven。两个字段依赖相互独立,互不牵连。
  ["claude-thinking", (ctx) => runClaudeField(ctx, { field: "thinking", target: "xhigh", mode: "forward" })],
  ["claude-thinking-return", (ctx) => runClaudeField(ctx, { field: "thinking", target: "high", mode: "return" })],
  ["claude-permission", (ctx) => runClaudeField(ctx, { field: "permission", target: "accept edits", mode: "forward" })],
  ["claude-permission-return", (ctx) => runClaudeField(ctx, { field: "permission", target: "auto", mode: "return" })],
  ["fresh-default-claude", freshDefaultClaude],
  // Task 6L:opencode 的 model 双向(前向 live-a → live-b,返回 live-b →
  // live-a)。返回目标 = **它自己的前向**在当轮取到的真实基线别名
  // (supervisor 传给页面);standalone return 缺前向 → 零提交
  // not_proven。OpenCode 状态栏**有**模型段(完整行锚点形态)—— 基线
  // 优先新鲜状态栏,`/models` 的 `●` 只读探测是兜底证据;绑定兜底
  // (裸模型 id)不是当轮真实证据,锚点形态映射天然拒收。
  ["opencode-instances", runOpencodeInstances],
  ["opencode-model", (ctx) => runOpencodeField(ctx, { field: "model", target: "live-b", mode: "forward" })],
  ["opencode-model-return", (ctx) => runOpencodeField(ctx, { field: "model", target: "live-a", mode: "return" })],
  // Task 6M:opencode 的 thinking / Permission 双向。thinking 走生产
  // `Ctrl+T` variant 循环(未选 variant 时首项按当前模型有效集合的生产
  // 默认首项预判并立即读回,绝不按共享词表猜);Permission 走生产
  // Tab/Shift+Tab 在 build/plan 间有界切换(当前模式未知不盲按)。名义
  // 计划:thinking 默认首项(当前 fixture 预计 high,须当轮计算)→ xhigh
  // 前向 / xhigh → 前向基线返回;Permission build → plan 前向 / plan →
  // build 返回。返回目标 = **它自己的前向**在当轮取到的真实基线
  // (supervisor 传给页面);standalone return 缺前向 → 零提交
  // not_proven。两个字段的依赖相互独立,参数顺序无关。
  ["opencode-thinking", (ctx) => runOpencodeField(ctx, { field: "thinking", target: "xhigh", mode: "forward" })],
  ["opencode-thinking-return", (ctx) => runOpencodeField(ctx, { field: "thinking", target: "high", mode: "return" })],
  ["opencode-permission", (ctx) => runOpencodeField(ctx, { field: "permission", target: "plan", mode: "forward" })],
  ["opencode-permission-return", (ctx) => runOpencodeField(ctx, { field: "permission", target: "build", mode: "return" })],
  ["fresh-default-opencode", freshDefaultOpencode],
]);
