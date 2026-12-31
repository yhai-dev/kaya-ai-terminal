// 2026-11-16(#187 review):写域忙错误码的**唯一**声明处。
//
// 同一个 `write_domain_busy` 码既被 wire 包装(`userInputDelivery.ts`,
// 把 Rust 的可选 `quarantine` 位翻成恢复路径后缀)使用,也被呈现层
// (`writeFailureLog.ts`)使用。两处各自写一份字面量迟早漂移成「两套码」:
// 一处改了、另一处匹配不上 → 用户看到的提示静默失效。
//
// 零依赖叶子模块(不 import 任何东西),因此两个使用方都能安全导入而
// 不引入环。基础码与 Rust `USER_WRITE_DOMAIN_BUSY_CODE` 逐字一致
// (tripwire 见 `__tests__/writeFailureLog.test.ts`)。

/** 写域竞争的稳定错误码(与 Rust `USER_WRITE_DOMAIN_BUSY_CODE` 同字面量)。 */
export const WRITE_DOMAIN_BUSY_CODE = "write_domain_busy";

/**
 * 恢复路径后缀(机器可读,不含人类文案):`quarantine === false`
 * = 回包时域未隔离(干净拒绝,可直接重试);`quarantine === true`
 * = 回包时域处于隔离态(需要独立人工 Ctrl+C)。缺字段 = 裸码(旧端)。
 */
export const WRITE_DOMAIN_BUSY_RETRY_CODE = `${WRITE_DOMAIN_BUSY_CODE}:retry`;
export const WRITE_DOMAIN_BUSY_ISOLATED_CODE = `${WRITE_DOMAIN_BUSY_CODE}:isolated`;
