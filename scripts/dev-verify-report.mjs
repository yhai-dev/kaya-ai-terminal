// Task 4: 验收报告骨架 —— 五段结构、四值结果枚举、证据 schema 校验。
// 本任务只实现 buildReport 依赖的 schema 与常量,完整退出码在 Task 8 收尾。
//
// 证据 schema 是控制面 /result 的唯一证据准入闸:禁止键(prompt/command/
// env/token/transcript/raw_output,任意深度)、值深度 ≤ 8、字符串 ≤ 4096。
// 占位 token 与任何凭据形态都过不了这道闸,报告因此天然不含 secret。
export const SECTIONS = ["run", "isolation", "gateway", "agents", "cleanup"];
export const RESULT_CODES = ["proven", "not_proven", "unsupported", "not_run"];

const BANNED_KEYS = new Set(["prompt", "command", "env", "token", "transcript", "raw_output"]);
const MAX_DEPTH = 8;
const MAX_STRING = 4096;

export function assertEvidenceSchema(obj) {
  const fail = (why) => {
    const e = new Error(`verify_evidence_schema: ${why}`);
    e.code = "verify_evidence_schema";
    throw e;
  };
  const visit = (value, depth, path) => {
    if (depth > MAX_DEPTH) fail(`depth > ${MAX_DEPTH} at ${path}`);
    if (typeof value === "string") {
      if (value.length > MAX_STRING) fail(`string > ${MAX_STRING} at ${path}`);
      return;
    }
    if (typeof value === "number" || typeof value === "boolean" || value === null) return;
    if (Array.isArray(value)) {
      value.forEach((v, i) => visit(v, depth + 1, `${path}[${i}]`));
      return;
    }
    if (typeof value === "object") {
      for (const [k, v] of Object.entries(value)) {
        if (BANNED_KEYS.has(k)) fail(`banned key "${k}" at ${path}`);
        visit(v, depth + 1, `${path}.${k}`);
      }
      return;
    }
    fail(`unsupported value at ${path}`);
  };
  if (typeof obj !== "object" || obj === null || Array.isArray(obj)) {
    fail("evidence must be a plain object");
  }
  visit(obj, 1, "$");
}
