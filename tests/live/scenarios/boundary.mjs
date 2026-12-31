// 页面 scenario(Node 侧 WDIO 驱动代码)的**架构边界**检查。
//
// 这里是**非 test 模块**:检查实现与它的契约用例分家。原因(2026-11-14
// #185):实现曾住在 `evidence.test.mjs` 里,而 claude/codex/opencode 三个
// 契约测试文件都需要它 —— 它们 import 一个 `.test.mjs`,等于把该文件里
// 注册的所有 `node:test` 用例在各自进程里再跑一遍(`npm test` 实测同一边界
// 用例执行 4 次)。实现搬到这里后,import 方只拿到函数,不再注册任何用例。
//
// 边界内容本身不变:
//
// - 可以读仓库内的静态资源(如 locale 文案)—— 机械禁止 `node:fs` 是错的;
// - **不得**读本次运行的 HOME(那是验收现场,读了就把现场当输入);
// - **不得**做 Node-only 的证据裁决(哈希树 / diff / 白名单 / verdict);
// - **不得**起子进程(与生产同一条路径)。
const SCENARIO_BOUNDARY_BANNED = [
  // 读运行现场(清单 / HOME 状态)
  "readRuntimeManifest", "process.env.HOME",
  // Node-only 证据裁决
  "fieldVerdict", "hashTree", "diffTrees", "allowlistViolations", "defaultWrites",
  "CONFIG_ALLOWLISTS", "evidence.mjs",
  // 起子进程
  "node:child_process", "execFile", "spawnSync",
];

// **对运行 HOME 做文件系统访问**:把 runHome 当路径值比较(例如断言 cwd
// 等于期望 HOME)是允许的;拿它去读现场文件才是违规。
const SCENARIO_FS_ON_RUN_HOME = [
  /(readFileSync|readdirSync|existsSync|statSync|lstatSync|opendir|readFile)\s*\([^)]*runHome/,
  /existsSync\s*\([^)]*runHome/,
];

export function scenarioBoundaryViolations(src) {
  const tokens = SCENARIO_BOUNDARY_BANNED.filter((token) => src.includes(token));
  const fsHits = SCENARIO_FS_ON_RUN_HOME.some((pattern) => pattern.test(src))
    ? ["fs-read-of-run-home"]
    : [];
  return [...tokens, ...fsHits];
}
