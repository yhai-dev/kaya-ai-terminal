// 对端设备展示名的结构清洗(2026-11-16 修正,2026-11-17 提取共享)。
//
// `device_name` 是显式共享的标识元数据 —— Rust 出站 hello 本来就原样发送
// 它,接收端跑通用内容 scrub 不提供任何出站隐私保护,只会把高熵 hostname
// 涂成 `[REDACTED:entropy-string]`。因此只做结构清洗:清 C0 / DEL / C1
// 控制字符(与 SettingsRemote.tsx / Rust `validate_device_name` 同口径)、
// 清不可见的 Unicode 双向 / 零宽格式字符(沿用 Rust
// `is_forbidden_command_char` 的展示欺骗纪律,设备名只取其中的双向 / 零宽
// 族:ALM、U+200B–200F、U+202A–202E、U+2060–206F、U+FEFF ——
// 它们不渲染却能让一段名字在列表里看起来是另一台设备;tag 字符等其余项不在
// 此处扩展)、trim、最多 128 个 code point。自由正文仍走 Balanced scrub,
// 边界不变。
//
// 写入侧(peerSync / 远端状态投影)与持久化台账的读出口
// (store.ts 的 restore)共用这一个实现,不得各写一份。本模块**零 import**:
// store.ts 是启动早期就求值的核心模块,不能为了一个纯函数把它和 Tauri
// 命令包装(peer.ts)绑在一起 —— 那样 `@tauri-apps/api/event` 会在测试
// setup 的全局 mock 阶段就被锁定,覆盖不了测试文件自己的 vi.mock。
export function sanitizePeerDeviceName(name: unknown): string {
  const raw = typeof name === "string" ? name : "";
  // 对端可发超长 name:先按 code point 有界预截断(256)。`for ... of`
  // 按 code point 迭代且不切 surrogate pair,集满即 break,不扫描长尾。
  let pre = "";
  let count = 0;
  for (const ch of raw) {
    if (count >= 256) break;
    pre += ch;
    count += 1;
  }
  const stripped = pre
    // eslint-disable-next-line no-control-regex
    .replace(/[\u0000-\u001F\u007F-\u009F]/g, "")
    .replace(/[\u061C\u200B-\u200F\u202A-\u202E\u2060-\u206F\uFEFF]/g, "");
  return Array.from(stripped.trim()).slice(0, 128).join("");
}

/** 展示名归一(2026-11-21):清洗后为空(纯控制 / 零宽 / 空白名)回落
 *  device ID。设备列表缓存(upsertDevice)与渲染出口(SettingsPeer 设备
 *  行 / MessageItem 跨机徽标)共用,不各写一份;不改动持久化内容。 */
export function peerDeviceDisplayName(name: unknown, deviceId: string): string {
  return sanitizePeerDeviceName(name) || deviceId;
}
