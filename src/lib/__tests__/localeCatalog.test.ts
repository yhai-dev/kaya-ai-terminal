// localeCatalog(2026-09-07,review round-1 F2/F6/F7/F8)—— 直接读
// public/locales/*.json 断言目录完整性。
//
// 为什么不能走 i18n.t:测试 stub(setup.ts)与生产 i18next 一样,en 缺失
// 的 key 静默回落 zh,双缺失回落 key 名 —— 单测层面「key 不存在」不可
// 观测。本文件是 10 个 *Display / 7 个 deny / 9 个 finishBanner key 的
// 唯一存在性防线:key 被删/拼错时,host banner 会上屏裸 key 名
// (zh)或静默中文(en),这里第一时间红。
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";

const CATALOG_DIR = resolve(__dirname, "../../../public/locales");
const LOCALES = ["zh-CN", "en"] as const;

type Json = Record<string, unknown>;

function load(locale: string, ns: string): Json {
  return JSON.parse(
    readFileSync(resolve(CATALOG_DIR, locale, `${ns}.json`), "utf8"),
  ) as Json;
}

function walk(obj: Json, key: string): unknown {
  return key.split(".").reduce<unknown>((acc, seg) => {
    if (acc && typeof acc === "object" && seg in (acc as Json)) {
      return (acc as Json)[seg];
    }
    return undefined;
  }, obj);
}

function placeholders(s: string): string[] {
  return [...s.matchAll(/\{\{(\w+)\}\}/g)].map((m) => m[1]!).sort();
}

describe("产品定位文案", () => {
  it.each([
    ["zh-CN", "为 AI 开发者打造的 AI 终端"],
    ["en", "The AI terminal built for AI developers"],
  ])("%s 欢迎页使用开发者 AI 终端定位", (locale, slogan) => {
    expect(walk(load(locale, "chat"), "empty.slogan")).toBe(slogan);
  });
});

/** 10 条 host 回合 wire key —— 每条都必须有对应 `${key}Display` 展示 key。
 *  与 controlGrants.ts / configEditGrants.ts /
 *  scheduleRequests.ts fireHostTurn 的取 key 约定(wire key + "Display"
 *  后缀)一一对应;新增 host 文案时同步加行。 */
const HOST_WIRE_KEYS = [
  "codingMode.hostWaiting",
  "codingMode.hostIdle",
  "codingMode.hostBusy",
  "codingMode.hostExited",
  "codingMode.hostExitedStillBound",
  "codingMode.hostAppeared",
  "grants.hostGranted",
  "grants.configEditHostGranted",
  "grants.scheduleHostGranted",
  "grants.scheduleHostTargetGone",
] as const;

/** 展示层文案不得出现的 LLM 指令标记(出现 = wire/display 写反或泄漏)。 */
const INSTRUCTION_MARKERS = [
  "terminal_read",
  "terminal_write",
  "schedule_manage",
  "不要擅自",
  "代为批准",
  "Do not approve",
  "[host]",
];

describe("host *Display i18n keys(review F2)", () => {
  it("10 条 Display key 在 zh-CN + en 都存在,且占位符两 locale 一致", () => {
    for (const locale of LOCALES) {
      const chat = load(locale, "chat");
      for (const wireKey of HOST_WIRE_KEYS) {
        const displayKey = `${wireKey}Display`;
        const v = walk(chat, displayKey);
        expect(
          typeof v,
          `${locale} chat.json 缺 ${displayKey}`,
        ).toBe("string");
      }
    }
    // 占位符一致性:同一 Display key 在 zh/en 的 {{...}} 集合必须相同,
    // 否则某一 locale 渲染出裸占位符。
    const zh = load("zh-CN", "chat");
    const en = load("en", "chat");
    for (const wireKey of HOST_WIRE_KEYS) {
      const displayKey = `${wireKey}Display`;
      expect(
        placeholders(walk(en, displayKey) as string),
        `${displayKey} 占位符 zh/en 不一致`,
      ).toEqual(placeholders(walk(zh, displayKey) as string));
    }
  });

  it("Display 文案不含 LLM 指令标记(wire/display 不串层)", () => {
    for (const locale of LOCALES) {
      const chat = load(locale, "chat");
      for (const wireKey of HOST_WIRE_KEYS) {
        const v = walk(chat, `${wireKey}Display`) as string;
        for (const marker of INSTRUCTION_MARKERS) {
          expect(v, `${locale} ${wireKey}Display 含 ${marker}`).not.toContain(
            marker,
          );
        }
      }
    }
  });
});

describe("deny* i18n keys(review F6 联动)", () => {
  const DENY_KEYS = [
    "denyDangerous",
    "denyRepl",
    "denyOperation",
    "denyBlacklist",
    "denyAllowlistMiss",
    "denyTrustedReadMiss",
    "denyTrustedDownloadMiss",
  ] as const;

  it("7 条 deny key 在 zh-CN + en 都存在", () => {
    for (const locale of LOCALES) {
      const chat = load(locale, "chat");
      for (const k of DENY_KEYS) {
        expect(
          typeof walk(chat, `message.tool.${k}`),
          `${locale} chat.json 缺 message.tool.${k}`,
        ).toBe("string");
      }
    }
  });
});

describe("finishBanner i18n keys(review F7:超时/工具上限 banner 迁 i18n)", () => {
  // 2026-09-07(review round-2 E2)再扩 5 条:generic(默认 provider 错误,
  // 最高频错误 banner)/ loginExpired(401 sentinel)/ keychainTransient
  // 双平台 / startFailed(invoke rejection)—— 此前全部硬编码中文。
  // 2026-09-07(review round-3 F-5)再扩 1 条:noDetail(generic 分支无
  // error 字段时的回落文案)。
  const BANNER_KEYS = [
    "toolLimit",
    "idleTimeout",
    "handshakeTimeout",
    "generic",
    "loginExpired",
    "keychainTransient",
    "keychainTransientWindows",
    "startFailed",
    "noDetail",
  ] as const;

  it("9 条 banner key 在 zh-CN + en 都存在", () => {
    for (const locale of LOCALES) {
      const chat = load(locale, "chat");
      for (const k of BANNER_KEYS) {
        const v = walk(chat, `finishBanner.${k}`);
        expect(
          typeof v,
          `${locale} chat.json 缺 finishBanner.${k}`,
        ).toBe("string");
      }
    }
    // idle/handshake 两条必须保留「30s」信息(commit 决策:这是用户可
    // 行动的排查信息);toolLimit 不带时长,不强制。
    for (const locale of LOCALES) {
      const chat = load(locale, "chat");
      expect(walk(chat, "finishBanner.idleTimeout") as string).toContain("30s");
      expect(walk(chat, "finishBanner.handshakeTimeout") as string).toContain(
        "30s",
      );
    }
  });

  it("generic / startFailed 带 {{error}} 插值(错误细节保留在屏,F4 契约)", () => {
    for (const locale of LOCALES) {
      const chat = load(locale, "chat");
      expect(placeholders(walk(chat, "finishBanner.generic") as string)).toEqual(["error"]);
      expect(placeholders(walk(chat, "finishBanner.startFailed") as string)).toEqual(["error"]);
    }
  });

  it("toolLimit 不带「右侧」布局假设(chat-focused 视图终端不可见),zh 用「终端」", () => {
    // 2026-09-07(review round-2 E6):旧文案「可在右侧 terminal 手动执行」
    // 在 chat-focused viewMode(终端面板隐藏)下指引落空;zh 措辞与周边
    // 文案统一为「终端」(composer.hintOffline「右侧终端」是另一处既有
    // 文案,不在本轮范围)。
    const zh = walk(load("zh-CN", "chat"), "finishBanner.toolLimit") as string;
    expect(zh).not.toContain("右侧");
    expect(zh).not.toContain("terminal");
    const en = walk(load("en", "chat"), "finishBanner.toolLimit") as string;
    expect(en).not.toContain("on the right");
  });

  it("zh 三条迁移 banner 与迁移前硬编码逐字节一致(review round-5 T-1 字节锁)", () => {
    // round-2 E2 迁移时承诺「zh 逐字节保留」但无锁:loginExpired 与
    // keychainTransient 的全角 ,;被偷换成半角,;(round-5 review 字节级
    // 实证;startFailed 与 keychainTransientWindows 经核验未漂移)。
    // 此处锁死三条原文,再漂移立即 fail。(期望串经脚本按 code point
    // 写入,防编辑器/工具链把全角标点再偷换成半角。)
    const zh = load("zh-CN", "chat");
    expect(walk(zh, "finishBanner.loginExpired") as string).toBe(
      "登录已过期，已清理旧会话缓存 — 重试即可；若仍失败请到设置重新登录",
    );
    expect(walk(zh, "finishBanner.keychainTransient") as string).toBe(
      "无法访问钥匙串，请在系统弹窗中允许访问后再试",
    );
    expect(walk(zh, "finishBanner.startFailed") as string).toBe(
      "启动失败: {{error}}",
    );
  });
});

describe("scheduleRequest 摘要引号形态锁(review round-3 F-4)", () => {
  // 引号由 i18n key 携带:zh 用全角「」、en 用 ASCII 双引号;label 本身
  // 是裸文本(scheduleRequests.ts labelOf,焊死括号会把 CJK 括号带进
  // en UI —— round-2 E1 初版教训,提交前自查抓到)。本测试锁 key 侧形态。
  const LABEL_KEYS = [
    "scheduleRequest.summaryRemove",
    "scheduleRequest.summaryEnable",
    "scheduleRequest.summaryDisable",
    "scheduleRequest.summaryEnableReset",
  ] as const;

  it("zh 摘要 key 用「{{label}}」,en 用 \"{{label}}\"", () => {
    const zh = load("zh-CN", "chat");
    const en = load("en", "chat");
    for (const k of LABEL_KEYS) {
      expect(walk(zh, k) as string, `zh ${k} 缺「{{label}}」`).toContain(
        "「{{label}}」",
      );
      expect(walk(en, k) as string, `en ${k} 缺 "{{label}}"`).toContain(
        '"{{label}}"',
      );
    }
  });
});

describe("授权卡片与角色标签(review F8 联动锁)", () => {
  it("controlGrant.message 两个 locale 都不含 {{pid}} 占位符", () => {
    for (const locale of LOCALES) {
      const common = load(locale, "common");
      const v = walk(common, "controlGrant.message") as string;
      expect(v).not.toContain("{{pid}}");
      // agent / tab 占位符仍在(MessageItem 调用点传这两个)。
      expect(placeholders(v)).toEqual(["agent", "tab"]);
    }
  });

  it("commands.forwarded 是纯 UI 卡片,不带 [host] wire 前缀", () => {
    for (const locale of LOCALES) {
      const chat = load(locale, "chat");
      const v = walk(chat, "commands.forwarded") as string;
      expect(v.startsWith("[host]")).toBe(false);
    }
  });

  it("zh-CN message.role.system 已中文化", () => {
    const chat = load("zh-CN", "chat");
    expect(walk(chat, "message.role.system")).toBe("系统");
  });
});

describe("agentsSidebar.perm i18n keys(2026-09-23 opencode 状态行)", () => {
  // AgentsSidebar PaneStatusLine 走动态 key `agentsSidebar.perm.<值>`
  // (空格转下划线)+ defaultValue 兜底:键缺失时 zh 侧裸 key、en 侧静默
  // 回落 zh,均不可观测 —— 这里锁两 locale key 集合相等且覆盖已知值。
  it("perm key 集合 zh-CN / en 一致,且含四家实测值", () => {
    const perms = LOCALES.map(
      (locale) =>
        Object.keys(walk(load(locale, "common"), "agentsSidebar.perm") as Json).sort(),
    );
    expect(perms[0]).toEqual(perms[1]);
    for (const key of ["build", "plan", "auto", "never_ask", "manual"]) {
      expect(perms[0]).toContain(key);
    }
  });
});

describe("settings.agents.observation.reason 协议升级文案(hook v2)", () => {
  // `observation_protocol_upgrade_required` 由 Rust 安装层在 v1 安装上返回；
  // 键缺失时 UI 回落 repairHint，用户看不到“需显式修复迁移”的语义。
  // `observation_version_changed` 仍保留给 Task 7 清理，不得提前删除。
  it("两 locale 都存在协议升级原因，且保留旧 version_changed 键", () => {
    for (const locale of LOCALES) {
      const settings = load(locale, "settings");
      const upgrade = walk(
        settings,
        "agents.observation.reason.observation_protocol_upgrade_required",
      );
      expect(
        typeof upgrade,
        `${locale} settings.json 缺 observation_protocol_upgrade_required`,
      ).toBe("string");
      expect((upgrade as string).trim().length).toBeGreaterThan(0);
      expect(
        typeof walk(
          settings,
          "agents.observation.reason.observation_version_changed",
        ),
        `${locale} settings.json 缺 observation_version_changed`,
      ).toBe("string");
    }
  });
});

describe("settings.agents.observation.patternHealth.reason 固定短码", () => {
  // Rust `PatternHealthReason` 是闭集短码;键缺失时面板回落裸短码(可见
  // 但不友好)。2026-11-26 新增 idle 输入区未证明为空 / 可见正文两码,
  // 用于区分「光标形态不符」与「用户草稿」,两 locale 必须同步。
  it("两 locale 都存在全部原因短码,且 key 集合一致", () => {
    const sets = LOCALES.map((locale) => {
      const node = walk(
        load(locale, "settings"),
        "agents.observation.patternHealth.reason",
      );
      expect(node, `${locale} settings.json 缺 patternHealth.reason`).toBeTruthy();
      return Object.keys(node as Json).sort();
    });
    expect(sets[0]).toEqual(sets[1]);
    for (const locale of LOCALES) {
      const settings = load(locale, "settings");
      for (const code of [
        "static_unattributed",
        "dialog_without_pattern",
        "idle_input_unconfirmed",
        "idle_input_not_empty",
      ]) {
        const text = walk(
          settings,
          `agents.observation.patternHealth.reason.${code}`,
        );
        expect(
          typeof text,
          `${locale} settings.json 缺 patternHealth.reason.${code}`,
        ).toBe("string");
        expect((text as string).trim().length).toBeGreaterThan(0);
      }
    }
  });
});

describe("settings.agents.observation.reason 校验可用性文案", () => {
  // `observation_config_validator_unavailable` / `observation_config_validation_failed`
  // 由 Rust 安装层返回；键缺失时 UI 回落 repairHint，用户看不到「未找到官方校验入口」
  // 与「校验失败已回滚」的区别。
  it("两 locale 都存在校验不可用与校验失败的原因", () => {
    for (const locale of LOCALES) {
      const settings = load(locale, "settings");
      for (const key of [
        "observation_config_validator_unavailable",
        "observation_config_validation_failed",
      ]) {
        const text = walk(settings, `agents.observation.reason.${key}`);
        expect(typeof text, `${locale} settings.json 缺 ${key}`).toBe("string");
        expect((text as string).trim().length).toBeGreaterThan(0);
      }
    }
  });
});

describe("configOptimize i18n keys(2026-10-21 通用 Agent 配置优化)", () => {
  // 建议卡的文案 / 分级徽标 / 拒绝哨兵 / 错误哨兵全是**动态 key**
  // (`configOptimize.reject.<哨兵>` / `configOptimize.error.<哨词>`):
  // 键缺失时 zh 侧裸 key、en 侧静默回落 zh,均不可观测 —— 这里锁两
  // locale 的 key 集合相等,且覆盖 Rust 侧的全部固定哨兵。
  function keySet(locale: string, ns: string, path: string): string[] {
    const node = walk(load(locale, ns), path);
    expect(node).toBeTruthy();
    return Object.keys(node as Json).sort();
  }

  it("chat.configOptimize 顶层 key 集合 zh-CN / en 一致", () => {
    const sets = LOCALES.map((locale) => keySet(locale, "chat", "configOptimize"));
    expect(sets[0]).toEqual(sets[1]);
    for (const key of [
      "title",
      "path",
      "count",
      "source",
      "groupManual",
      "manualHint",
      "groupRejected",
      "selectAll",
      "clearAll",
      "apply",
      "applying",
      "applyFailed",
      "applyFailedUnverified",
      "nothingSelected",
      "dismiss",
      "dismissed",
      "expired",
      "verified",
      "rolledBack",
      "rolled_back",
      "applied",
      "apply_failed",
      "mismatchDetail",
      "undo",
      "undoing",
      "undoFailed",
      "undoUnavailable",
      "undone",
      "confirmed",
      "awaitingConfirmation",
      "unconfirmed",
      "analyzePrompt",
    ]) {
      expect(sets[0]).toContain(key);
    }
  });

  it("chat.configOptimize.grade 三档徽标两 locale 一致", () => {
    const sets = LOCALES.map((locale) => keySet(locale, "chat", "configOptimize.grade"));
    expect(sets[0]).toEqual(sets[1]);
    expect(sets[0]).toEqual(["doc", "fix", "kaya"]);
  });

  it("chat.configOptimize.reject 覆盖 Rust 侧全部拒绝哨兵", () => {
    const sets = LOCALES.map((locale) => keySet(locale, "chat", "configOptimize.reject"));
    expect(sets[0]).toEqual(sets[1]);
    // 与 crates/kaya-core/src/agents/config_optimize.rs 的 REJECT_* 一一对应
    for (const key of [
      "unknown_agent",
      "agent_mismatch",
      "key_path_too_long",
      "invalid_key_path",
      "value_too_large",
      "reason_too_long",
      "denied_key",
      "not_writable",
      "read_only_threshold",
      "builtin_equivalent",
      "user_value_protected",
      "stale_current",
      "grade_mismatch",
      "value_domain",
      "missing_source",
      "fabricated_doc_ref",
      "metadata_unavailable",
      "metadata_mismatch",
      "unknown_tune_key",
      "sensitive_key",
      "noop",
      "duplicate_key",
      "not_a_fix",
      "unknown",
    ]) {
      expect(sets[0]).toContain(key);
    }
  });

  it("chat.configOptimize.error 覆盖壳层哨兵两 locale 一致", () => {
    const sets = LOCALES.map((locale) => keySet(locale, "chat", "configOptimize.error"));
    expect(sets[0]).toEqual(sets[1]);
    for (const key of [
      "config_optimize_unknown_proposal",
      "config_optimize_not_authorized",
      "config_optimize_invalid_selection",
      "config_optimize_empty_selection",
      "config_optimize_stale_proposal",
      "config_optimize_nothing_to_apply",
      "config_optimize_backup_missing",
      "config_optimize_backup_overwritten",
      "config_optimize_undo_unavailable",
      "config_optimize_stale_undo",
      "config_optimize_current_changed",
      "config_optimize_current_unreadable",
    ]) {
      expect(sets[0]).toContain(key);
    }
  });

  it("settings.agents.configOptimize key 集合 zh-CN / en 一致", () => {
    const sets = LOCALES.map((locale) => keySet(locale, "settings", "agents.configOptimize"));
    expect(sets[0]).toEqual(sets[1]);
    for (const key of [
      "sectionTitle",
      "sectionDesc",
      "analyze",
      "analyzing",
      "analyzeFailed",
      "analyzeNeedsPaid",
      "analyzeCooldown",
      "promptAfterInstall",
      "promptDismiss",
    ]) {
      expect(sets[0]).toContain(key);
    }
  });
});

describe("settings.remote 分离 SPA 入口与共享中继状态键 (#25)", () => {
  const REMOTE_STATUS_KEYS = [
    "spaStatusRunning",
    "spaStatusEnabledStopped",
    "spaStatusStopped",
    "relayStatusRunning",
    "relayStatusPeerOnly",
    "relayStatusShared",
    "relayStatusStopped",
  ] as const;

  it("zh-CN 与 en 同步包含全部 SPA / 共享中继状态键且非空", () => {
    for (const locale of LOCALES) {
      const settings = load(locale, "settings");
      for (const key of REMOTE_STATUS_KEYS) {
        const value = walk(settings, `remote.${key}`);
        expect(typeof value, `${locale} settings.json 缺 remote.${key}`).toBe("string");
        expect((value as string).trim().length).toBeGreaterThan(0);
      }
    }
  });
});
