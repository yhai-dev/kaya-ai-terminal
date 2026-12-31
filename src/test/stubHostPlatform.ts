// src/test/stubHostPlatform.ts
//
// Windows 移植 Phase 3a(2026-08-24)把前端热键 / IME 判定收敛到
// src/lib/platform.ts::isMacPlatform()(底层 detectOsFlavor 现查
// process.platform)。主体用例是 macOS 语义(⌘ 热键、IME 1st Enter
// swallow)的测试文件,在非 macOS 宿主(CI test-ts 跑 ubuntu-latest)
// 上判定落空、整片失败 —— 用本 helper 把宿主平台 stub 成目标形态,
// 让测试与宿主机解耦。
//
// 用法(文件顶层或 describe 顶层调用一次):
//
//   import { stubHostPlatformEach } from "../../test/stubHostPlatform";
//   stubHostPlatformEach("darwin");
//
// 嵌套语义:内层 describe 的 beforeEach 后于外层执行,因此「Windows
// 形态」之类局部 describe 里再调 stubHostPlatformEach("win32") 会天然
// 覆盖外层 stub;afterEach 反序执行,逐层还原,不会串台。

import { afterEach, beforeEach } from "vitest";

export type HostPlatform = "darwin" | "win32" | "linux";

/**
 * 立即把 process.platform stub 成指定值,返回 restore 函数。
 * 直接调本函数的场景见 stubHostPlatformEach。
 */
export function stubHostPlatform(platform: HostPlatform): () => void {
  const orig = Object.getOwnPropertyDescriptor(process, "platform")!;
  Object.defineProperty(process, "platform", {
    value: platform,
    configurable: true,
  });
  return () => {
    Object.defineProperty(process, "platform", orig);
  };
}

/**
 * beforeEach stub + afterEach 还原的便捷 pair。在当前 describe(缺省即
 * 文件根)的每个用例生效。
 */
export function stubHostPlatformEach(platform: HostPlatform): void {
  let restore: () => void;
  beforeEach(() => {
    restore = stubHostPlatform(platform);
  });
  afterEach(() => {
    restore();
  });
}
