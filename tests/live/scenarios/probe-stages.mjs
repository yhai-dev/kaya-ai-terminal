// Task 6I fix round 5:只读原生探测的**固定阶段码**闭集(controller run
// 714ea563c775 的教训:A 的 permission 探测有 Rust 标记、identity 窗超,
// C 的 permission 探测无 Rust 标记、88ms 快速失败,两者 outward 都只剩
// read_only_failed —— 报告分不出失败落在哪个桥边界)。
//
// 每个码对应探测链上的一个固定边界,只记码与形状,零正文:
// - `instance_get` —— 读实例代号(agent_runtime_instance_get)失败;
// - `ipc_invoke` —— 探测 IPC invoke 抛异常(残余基础设施故障路径);
// - `dto_error` —— DTO 失败臂(预期失败,固定错误码原样带出);
// - `dto_validate` —— DTO 形状非法(两臂皆空 / 皆非空 / 缺键 / 类型错);
// - `page_catch` —— 页面内 `__verifyReadOnly` 抛出/拒绝(readBridge 的
//   页面 catch);
// - `webdriver_return` —— Node 侧 wdio 返回异常 / 结果缺 stage 或 stage
//   闭集外(兜底边界)。
//
// 页面侧(verify-scope.mjs,经 Vite 注入)与 Node 侧(webdriver-page.mjs /
// codex.mjs / dev-verify.mjs)共用这一份定义:两侧各自校验,不依赖对方
// 自觉。零依赖模块,浏览器与 Node 都可加载。
export const PROBE_STAGES = Object.freeze([
  "instance_get",
  "ipc_invoke",
  "dto_error",
  "dto_validate",
  "page_catch",
  "webdriver_return",
]);

/** 阶段码闭集校验:闭集内原样返回,其余一律 null(不臆造、不外泄)。 */
export function probeStageOf(value) {
  return typeof value === "string" && PROBE_STAGES.includes(value) ? value : null;
}
