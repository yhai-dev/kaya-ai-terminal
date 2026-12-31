// Agent 优化配置(tune)的「还原」可用性判据(2026-10-22 从
// ConfigOptimizeCard.tsx 抽出:纯函数、无 React 依赖,便于单独测试)。
//
// 内置还原不处理压缩开关或阈值。当前后端只通过该入口还原 kaya 状态行；
// 以下 hooks / notify / plugin 分支保留对旧状态的兼容。
//
// 判据逐条对齐 `crates/kaya-core/src/agents/tune.rs` 的 unapply 分支。
// 「还原」按钮的可见性**不再**挂在「有没有 Applied 项」上(那会把
// 「只摘了一半」的用户挡在出口外 —— 用户手里还留着 kaya 的 hook 脚本,
// 却没有任何 UI 能清掉)。

import type { TuneItem, TuneStatus } from "./agents";

export function tuneRevertableItems(tune: TuneStatus | null): TuneItem[] {
  if (!tune) return [];
  return tune.items.filter((it) => {
    switch (it.key) {
      // statusline(claude-code / codex):unapply 只在状态为 applied 时
      // 摘除 —— 用户自定义的命令(claude)与被改写的数组(codex)都不动。
      case "statusline":
        return it.status === "applied";
      // hooks(claude-code / kimi-code):unapply **无条件**摘除含 kaya
      // 标记的条目 —— 部分应用(missing + detail="partial")同样留有痕迹。
      case "hooks":
        return (
          it.status === "applied" ||
          (it.status === "missing" && it.detail === "partial")
        );
      // notify(codex):只在 applied 时摘。
      case "notify":
        return it.status === "applied";
      // plugin(opencode):文件存在 + 含 kaya 标记即删 —— user_modified
      // 的 Conflict 态也删;foreign_file(用户自己的文件)不动。
      case "plugin":
        return (
          it.status === "applied" ||
          (it.status === "conflict" && it.detail === "user_modified")
        );
      // fill-missing 类(autocompact / compaction / context_limit):
      // unapply **不动** —— 即便是 applied 也没有可撤的东西。
      default:
        return false;
    }
  });
}
