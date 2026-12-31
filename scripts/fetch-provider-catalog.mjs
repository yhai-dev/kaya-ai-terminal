#!/usr/bin/env node
/**
 * fetch-provider-catalog.mjs — 从 models.dev 蒸馏「供应商目录」快照,
 * 产物 crates/kaya-core/data/provider_catalog.json 提交进 git(与
 * src/lib/data/litellmVision.json 快照先例一致),供模型管理重构的
 * Rust / TS 两侧按固定形状解析(Task 2 起消费)。
 *
 * 用法:
 *   node scripts/fetch-provider-catalog.mjs   # 抓取 + 蒸馏 + 原子写盘
 *
 * 数据源:https://models.dev/api.json(全量供应商目录)。
 *
 * 蒸馏规则:
 *   - 只收协议兼容的供应商:npm 为 @ai-sdk/openai-compatible / @ai-sdk/openai
 *     → family "openai";npm 为 @ai-sdk/anthropic → family "anthropic";
 *     其余一律跳过。
 *   - api 为空(null / 空串 / 缺失)的供应商跳过(无接入端点,留着无用)。
 *   - 模型只保留 id 与能力字段;modalities.input 含 "image" 时附加
 *     vision: true,不含则省略该键(下游缺省即「不支持/未知」)。
 *   - 输入模态(2026-10-23):modalities.input 过滤到固定词表
 *     text / image / audio / video / pdf(固定顺序、去重)后附加
 *     input_modalities;缺失 / 非法一律省略该键(未知 ≠ 空集)。
 *   - 工具调用(2026-10-23):tool_call === true 时附加 tool_use: true,
 *     其余(缺失 / false / 非布尔)一律省略 —— 与 vision / thinking 同款
 *     「只收正向声明」口径。
 *   - 思考能力:models.dev 的 reasoning === true **或** 带 effort 档位时
 *     附加 thinking: true,其余(缺失 / false / 非布尔)一律省略
 *     (2026-10-22:Thinking Effort 可见性 —— 目录行「思考」徽标与配置
 *     优化的事实底座都从这里来)。
 *   - 思考档位(2026-10-23):reasoning_options 里 type === "effort" 的
 *     values 过滤到固定词表 minimal / low / medium / high / xhigh / max / ultra
 *     (固定顺序、去重)后附加 thinking_efforts;none(关闭)/ default
 *     (沿用默认)是开关语义不是档位,丢弃;全空则省略该键(未知)。
 *     kimi 的 support_efforts / codex 的 model_reasoning_effort / claude 的
 *     effortLevel 都从这里取事实。
 *   - 上下文窗口:models.dev 的 limit.context(正整数)蒸馏成
 *     context_window;缺失 / 非正数 / 非数字则省略该键(未知 ≠ 0)。
 *   - 输出上限:models.dev 的 limit.output(正整数)蒸馏成
 *     max_output_tokens;缺失 / 非正数 / 非数字则省略该键(2026-10-21
 *     review 阻塞修复:opencode 的 limit.output 必填,没有数据源时
 *     下游只能写 0 —— 会被当 max_tokens clamp 用)。
 *   - providers 按 id 升序、models 按 id 升序 —— 产物是提交进 git 的快照,
 *     确定性排序保证 diff 可读。
 *
 * 产物形状:
 *   { "version": 3, "generated_at": "<ISO>",
 *     "providers": [ { "id", "name", "api", "family", "models": [...] } ] }
 *   models 条目(键序固定,方便 diff):
 *     { "id", "vision"?, "thinking"?, "thinking_efforts"?, "input_modalities"?,
 *       "tool_use"?, "context_window"?, "max_output_tokens"? }
 *
 * 网络:全局 fetch 直连,不做代理兜底(开发期脚本,失败重跑即可)。
 * 仅使用 Node 18+ 内置模块,无 npm 依赖。本脚本仅开发期使用,不进应用运行时。
 */

import { writeFile, rename, mkdir } from "node:fs/promises";
import path from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const OUT_FILE = path.join(REPO_ROOT, "crates", "kaya-core", "data", "provider_catalog.json");
const SOURCE_URL = "https://models.dev/api.json";

const UA = { "User-Agent": "kaya-fetch-provider-catalog (provider catalog snapshot tool)" };

// npm 包 → 协议族;不在表内的一律不收。
const FAMILY_BY_NPM = {
  "@ai-sdk/openai-compatible": "openai",
  "@ai-sdk/openai": "openai",
  "@ai-sdk/anthropic": "anthropic",
};

// 输入模态词表(2026-10-23):modalities.input 只收这五种,输出按此固定
// 顺序 —— 快照要提交进 git,顺序稳定才 diff 可读。
const INPUT_MODALITIES = ["text", "image", "audio", "video", "pdf"];

// 思考档位词表(2026-10-23):reasoning_options 的 effort 值只收这七档。
// `none`(关闭思考)/ `default`(沿用模型默认)是开关语义不是档位,丢弃。
const THINKING_EFFORTS = ["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

// ---------------------------------------------------------------------------
// 蒸馏(纯函数,node --test 直接测;见 scripts/fetch-provider-catalog.test.mjs)
// ---------------------------------------------------------------------------

/**
 * 蒸馏:models.dev api.json(顶层 { <provider_id>: <entry> })→ 目录快照。
 * 过滤(协议族 + api 非空)→ 裁剪(模型只留 id 与能力 / 窗口字段)→
 * providers 与 models 均按 id 升序。
 */
export function distill(apiJson) {
  const providers = [];
  for (const [id, entry] of Object.entries(apiJson ?? {})) {
    if (entry === null || typeof entry !== "object") continue;
    const family = FAMILY_BY_NPM[entry.npm];
    if (!family) continue;
    if (typeof entry.api !== "string" || entry.api.trim() === "") continue;
    const models = Object.entries(entry.models ?? {})
      .filter(([, m]) => m !== null && typeof m === "object")
      .map(([modelId, m]) => {
        const modalities = distillInputModalities(m.modalities?.input);
        const vision = modalities.includes("image");
        const efforts = distillThinkingEfforts(m.reasoning_options);
        // reasoning 是 models.dev 的思考能力声明:严格 === true 才收;
        // 带 effort 档位同样证明该模型会思考(reasoning 缺失但 options
        // 在场时不能漏标)。其余(缺失 / false / 其它类型)视为「未知」。
        const thinking = m.reasoning === true || efforts.length > 0;
        const context = distillPositiveInt(m.limit?.context);
        const output = distillPositiveInt(m.limit?.output);
        return {
          id: modelId,
          ...(vision ? { vision: true } : {}),
          ...(thinking ? { thinking: true } : {}),
          ...(efforts.length > 0 ? { thinking_efforts: efforts } : {}),
          ...(modalities.length > 0 ? { input_modalities: modalities } : {}),
          ...(m.tool_call === true ? { tool_use: true } : {}),
          ...(context != null ? { context_window: context } : {}),
          ...(output != null ? { max_output_tokens: output } : {}),
        };
      })
      .sort((a, b) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0));
    providers.push({
      id,
      name: typeof entry.name === "string" && entry.name !== "" ? entry.name : id,
      api: entry.api,
      family,
      models,
    });
  }
  providers.sort((a, b) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0));
  return { version: 3, generated_at: new Date().toISOString(), providers };
}

/**
 * 输入模态蒸馏:只保留词表内的值,固定顺序、去重。
 * 非数组 / 全是不认识的词 → 空数组(调用方据此省略该键:未知 ≠ 空集)。
 */
function distillInputModalities(raw) {
  if (!Array.isArray(raw)) return [];
  const seen = new Set(
    raw.filter((v) => typeof v === "string").map((v) => v.trim().toLowerCase()),
  );
  return INPUT_MODALITIES.filter((v) => seen.has(v));
}

/**
 * 思考档位蒸馏:reasoning_options 里 type === "effort" 的 values,
 * 只保留词表内的值,固定顺序、去重。`budget_tokens` / `toggle` 类选项
 * 不产出档位(它们不是离散档位),空数组 = 未知。
 */
function distillThinkingEfforts(options) {
  if (!Array.isArray(options)) return [];
  const seen = new Set();
  for (const opt of options) {
    if (opt === null || typeof opt !== "object" || opt.type !== "effort") continue;
    if (!Array.isArray(opt.values)) continue;
    for (const v of opt.values) {
      if (typeof v === "string") seen.add(v.trim().toLowerCase());
    }
  }
  return THINKING_EFFORTS.filter((v) => seen.has(v));
}

/**
 * 正整数蒸馏(limit.context / limit.output 共用):models.dev 的 limit.*。
 * 只收**正整数**(上游偶发 0 / 负数 / 字符串 —— 视为未知,省略该键:
 * 「未知」与「0」语义完全不同 —— 0 窗口会让 agent 侧算出 0% 占比,
 * 0 输出上限会被 opencode 当 max_tokens clamp 掐死生成)。
 */
function distillPositiveInt(raw) {
  if (typeof raw !== "number" || !Number.isFinite(raw)) return null;
  if (!Number.isInteger(raw) || raw <= 0) return null;
  return raw;
}

// ---------------------------------------------------------------------------
// 主流程
// ---------------------------------------------------------------------------

async function main() {
  console.log(`抓取 models.dev 供应商目录: ${SOURCE_URL}`);
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), 30_000);
  let raw;
  try {
    const res = await fetch(SOURCE_URL, { headers: UA, signal: ctrl.signal });
    if (!res.ok) {
      throw new Error(`HTTP ${res.status} for ${SOURCE_URL}`);
    }
    raw = await res.json();
  } catch (e) {
    throw new Error(`抓取/解析失败(上游结构可能已变化): ${e.message}`);
  } finally {
    clearTimeout(timer);
  }

  const catalog = distill(raw);
  const modelCount = catalog.providers.reduce((n, p) => n + p.models.length, 0);
  // 健康闸:蒸馏结果异常小说明上游字段结构变了,宁可失败也不写烂快照。
  if (catalog.providers.length < 10) {
    throw new Error(
      `蒸馏结果只有 ${catalog.providers.length} 家供应商(预期数十家),上游结构可能已变化,拒绝写盘`,
    );
  }
  // context_window / max_output_tokens 覆盖率闸(2026-10-21):上游把
  // limit.context / limit.output 改名 / 改结构时,供应商数闸不会响
  // (数量正常),但窗口 / 输出上限值会**静默全丢** —— 这两个数据源是
  // 本次修复的 headline,必须各有独立闸。
  const withContext = catalog.providers.reduce(
    (n, p) => n + p.models.filter((m) => m.context_window != null).length,
    0,
  );
  const contextShare = modelCount > 0 ? withContext / modelCount : 0;
  if (contextShare < 0.5) {
    throw new Error(
      `context_window 覆盖率只有 ${(contextShare * 100).toFixed(1)}%` +
        `(${withContext}/${modelCount},预期 ≥50%)—— 上游 limit.context 结构可能已变化,拒绝写盘`,
    );
  }
  const withOutput = catalog.providers.reduce(
    (n, p) => n + p.models.filter((m) => m.max_output_tokens != null).length,
    0,
  );
  const outputShare = modelCount > 0 ? withOutput / modelCount : 0;
  if (outputShare < 0.5) {
    throw new Error(
      `max_output_tokens 覆盖率只有 ${(outputShare * 100).toFixed(1)}%` +
        `(${withOutput}/${modelCount},预期 ≥50%)—— 上游 limit.output 结构可能已变化,拒绝写盘`,
    );
  }
  // 能力 / 档位覆盖率闸(2026-10-23):modalities.input 与
  // reasoning_options 是能力匹配与思考档位的唯一事实源。上游改名 /
  // 改结构时供应商数闸不会响,这两类字段会静默全丢 —— 必须各有独立闸。
  const withModalities = catalog.providers.reduce(
    (n, p) => n + p.models.filter((m) => (m.input_modalities ?? []).length > 0).length,
    0,
  );
  const modalityShare = modelCount > 0 ? withModalities / modelCount : 0;
  if (modalityShare < 0.8) {
    throw new Error(
      `input_modalities 覆盖率只有 ${(modalityShare * 100).toFixed(1)}%` +
        `(${withModalities}/${modelCount},预期 ≥80%)—— 上游 modalities.input 结构可能已变化,拒绝写盘`,
    );
  }
  const withEfforts = catalog.providers.reduce(
    (n, p) => n + p.models.filter((m) => (m.thinking_efforts ?? []).length > 0).length,
    0,
  );
  const effortShare = modelCount > 0 ? withEfforts / modelCount : 0;
  if (effortShare < 0.2) {
    throw new Error(
      `thinking_efforts 覆盖率只有 ${(effortShare * 100).toFixed(1)}%` +
        `(${withEfforts}/${modelCount},预期 ≥20%)—— 上游 reasoning_options 结构可能已变化,拒绝写盘`,
    );
  }
  const snapshot = JSON.stringify(catalog, null, 2) + "\n";
  console.log(
    `蒸馏 ${catalog.providers.length} 家供应商 / ${modelCount} 个模型` +
      `(context_window ${(contextShare * 100).toFixed(1)}%,` +
      ` max_output_tokens ${(outputShare * 100).toFixed(1)}%,` +
      ` input_modalities ${(modalityShare * 100).toFixed(1)}%,` +
      ` thinking_efforts ${(effortShare * 100).toFixed(1)}%),` +
      `体积 ${(Buffer.byteLength(snapshot, "utf8") / 1024).toFixed(1)} KB`,
  );

  // 原子写:先写临时文件再 rename,避免半截文件进 git。
  await mkdir(path.dirname(OUT_FILE), { recursive: true });
  const tmpFile = `${OUT_FILE}.tmp`;
  await writeFile(tmpFile, snapshot, "utf8");
  await rename(tmpFile, OUT_FILE);
  console.log(`写入 ${path.relative(REPO_ROOT, OUT_FILE)}`);
}

const isMain = process.argv[1] && fileURLToPath(import.meta.url) === path.resolve(process.argv[1]);
if (isMain) {
  main().catch((err) => {
    console.error(`抓取失败: ${err.message}`);
    process.exit(1);
  });
}
