// 文本片段 helper —— 给 status pill、tc header、settings 等地方共用同一套截断规则。

/** 时间戳 → "M-D H:mm" 短格式(2026-08-18 从 chatCommands / MessageItem /
 *  SettingsAudit 三处重复实现收敛到这里,统一口径;ts 为 0/undefined 显示
 *  "—",与 SettingsAudit 旧行为一致)。 */
export function formatMonthDayTime(ts: number): string {
  if (!ts) return "—";
  const d = new Date(ts);
  return `${d.getMonth() + 1}-${d.getDate()} ${d.getHours()}:${String(d.getMinutes()).padStart(2, "0")}`;
}

export interface FirstLine {
  /** 截到第一行,按 max 截断,可能带省略号 */
  text: string;
  /** 实际是否被截断(行截断或长度截断任一即 true) */
  truncated: boolean;
}

/**
 * 取字符串的第一行(按 `\n` 切),截到 max 字符。多行字符串通常只有第一行
 * 是"标题"信息(命令、状态摘要),后面的是输出或内容。
 *
 *  - 第一行超过 max:截到 max 并加 "…"
 *  - 没换行:整段算一行
 *  - 多行:取第一行,如果后面还有行,truncated=true(给 UI 一个 "..." 提示)
 */
export function firstLine(s: string | undefined | null, max: number): FirstLine {
  if (!s) return { text: "", truncated: false };
  const nl = s.indexOf("\n");
  const head = nl >= 0 ? s.slice(0, nl) : s;
  if (head.length > max) {
    // review 修复:截断点落在 surrogate pair(emoji / CJK 扩展 B)
    // 中间时,`slice(0, max)` 会切出 lone surrogate,status pill /
    // 标题显示 �。回退到完整 code point:若第 max 个 code unit 是
    // 高半区(即 pair 开头),多取一位凑完整。
    let end = max;
    const c = head.charCodeAt(end - 1);
    if (c >= 0xd800 && c <= 0xdbff) {
      end += 1;
    }
    return { text: head.slice(0, end) + "…", truncated: true };
  }
  return { text: head, truncated: nl >= 0 };
}

/**
 * OSC 0/2 终端标题清洗(2026-09-06,飞书渠道标题泄露修复第一道防线)。
 *
 * 背景:coding agent(kimi-code 等)把会话摘要写进终端标题,摘要里可能带
 * 控制字符残渣(BEL/ESC/ST)、超长占位符串(粘贴图片的 `[image]`);标题经
 * pane.title → store.paneLabel 会拼进 host 回合文本 —— 既进 LLM 上下文
 * (agent 可控文本 = 轻量 prompt-injection 面),镜像开启时又经 UserEcho
 * 原样推到 IM(乱码直接怼到用户脸上)。源头接入点是
 * Terminal.tsx::oscTitleTabsUpdate;host 回合组文本处另有 scrub 防线。
 *
 * 规则:剥控制字符(C0 中除 \t\n\r 外全部、DEL、C1 —— 含 OSC 残渣的
 * ESC/BEL/ST)→ 连续空白折叠为单个空格 → trim → 超 max 截断加 "…"
 * (截断点避开 surrogate pair,同 firstLine 的切法)。空输入返回空串,
 * 是否回填兜底标题(如 "shell")由调用方决定。
 */
export function sanitizeTerminalTitle(
  raw: string | undefined | null,
  max: number = 60,
): string {
  if (!raw) return "";
  const cleaned = raw
    // \x09=\t / \x0a=\n / \x0d=\r 留下,交给下面的 \s+ 折叠(语义上是分隔符,
    // 不是乱码);其余 C0、DEL(\x7f)、C1(\x80-\x9f,含 ST \x9c)全剥。
    .replace(/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f]/g, "")
    .replace(/\s+/g, " ")
    .trim();
  if (cleaned.length <= max) return cleaned;
  let end = max;
  const c = cleaned.charCodeAt(end - 1);
  if (c >= 0xd800 && c <= 0xdbff) {
    end += 1; // 不切半个 surrogate pair(emoji / CJK 扩展 B)
  }
  return cleaned.slice(0, end) + "…";
}
