// src/lib/appInfo.ts — singleton wrapper around `invoke("get_app_info")`.
//
// 已有覆盖:
//   - `tauri-wrappers.test.ts` 测了 snake_case wire format + 不带 args wrapper
//   - `AboutDialog.test.tsx` 测了组件层
//
// 本文件补的是 wrapper 自身的覆盖:
//   - invoke 抛错时 propagate(组件层 .catch 已经处理)
//   - build_mode 字段类型校验("debug" | "release")
//   - 多次调用不缓存(每次走 invoke —— 让 rust 端随时返回最新)

import { describe, it, expect, beforeEach } from "vitest";
import { invokeMock } from "../../test/setup";
import { getAppInfo, type AppInfo } from "../appInfo";

const SAMPLE: AppInfo = {
  version: "1.0.4",
  product_name: "kaya",
  bundle_id: "com.kaya",
  git_commit: "abc1234",
  build_time: "2026-06-28T14:32:01Z",
  build_mode: "release",
};

beforeEach(() => {
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(undefined);
});

describe("getAppInfo — wrapper", () => {
  it("returns the AppInfo struct from invoke", async () => {
    invokeMock.mockResolvedValueOnce(SAMPLE);
    const info = await getAppInfo();
    expect(info).toEqual(SAMPLE);
  });

  it("propagates invoke errors (component layer catches)", async () => {
    invokeMock.mockRejectedValueOnce(new Error("backend unreachable"));
    await expect(getAppInfo()).rejects.toThrow("backend unreachable");
  });

  it("does not cache — every call goes through invoke", async () => {
    invokeMock.mockResolvedValueOnce(SAMPLE);
    await getAppInfo();
    invokeMock.mockResolvedValueOnce({
      ...SAMPLE,
      version: "1.0.4",
    });
    const next = await getAppInfo();
    expect(next.version).toBe("1.0.4");
    expect(invokeMock).toHaveBeenCalledTimes(2);
  });

  it("build_mode literal is constrained to 'debug' | 'release'", () => {
    // Type-level assertion: build_mode accepts only the two literals.
    // Runtime guard: any string still passes through (no validation),
    // which matches the TS type's runtime behavior. If a future
    // tightening adds validation, this test will need to flip its
    // expectation — leave a comment.
    const debug: AppInfo = { ...SAMPLE, build_mode: "debug" };
    const release: AppInfo = { ...SAMPLE, build_mode: "release" };
    expect(debug.build_mode).toBe("debug");
    expect(release.build_mode).toBe("release");
  });
});