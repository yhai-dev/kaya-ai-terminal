// 只读原生探测的**固定错误码闭集**:唯一来源。
//
// 这条闭集原本在页面桥(tests/live/scenarios/verify-scope.mjs)与场景侧
// (tests/live/scenarios/codex.mjs)各维护一份 —— 两处漂移会让真机失败被
// 静默降级成 `read_only_failed`(页面桥放行的码场景侧不认,或反之),而
// 报告只会显示「读失败」,定位不到边界。收敛成一份后,漂移由
// `codex.test.mjs` 的对账断言继续锁定。
//
// 约束:本模块**无任何 import**,浏览器(验收 Vite 实例直接服务
// verify-scope.mjs)与 Node(场景 / 测试)都能原样加载。

/** 页面桥认可的探测固定码(后端 isolated-test 探测的错误臂闭集)。 */
export const PROBE_ERROR_CODES = Object.freeze([
  "agent_runtime_verify_failed",
  "agent_runtime_unsupported",
  "agent_runtime_invalid_value",
  "agent_runtime_instance_changed",
  "agent_runtime_not_idle",
  "agent_runtime_waiting",
  "agent_runtime_busy",
]);

/** 桥**自身**的兜底码(协议 / 形状失败,不是后端探测码)。 */
export const BRIDGE_FALLBACK_ERROR_CODES = Object.freeze([
  "read_only_failed",
  "read_only_rejected",
]);

/** 场景侧证据闭集 = 后端探测码 + 桥兜底码(报告里两档都要能原样带出)。 */
export const PROBE_ERROR_CODES_WITH_BRIDGE = Object.freeze([
  ...PROBE_ERROR_CODES,
  ...BRIDGE_FALLBACK_ERROR_CODES,
]);
