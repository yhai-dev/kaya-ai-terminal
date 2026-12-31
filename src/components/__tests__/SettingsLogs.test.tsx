// Settings →「日志与调试」合并 tab(2026-10-12 设置页重设计 Task 1)。
//
// 本文件前身是 SettingsAppLog.test.tsx —— round-126 review C-1/F-8
// (2026-07-20) 的回归锁随组件内容一并迁来(SettingsAppLog.tsx 已并入
// SettingsLogs.tsx 后删除):
//
// C-1: 修复前 handleOpenFolder 用 `process.env.HOME` 探测 (Tauri WebView
// 里恒 undefined, vite 无 process shim) → 全体 prod 用户落到字面量
// 路径 `/Users/$USER/.kaya/logs/` (NSWorkspace 不展开 $USER) → 按钮
// 100% 失败。修复走现成的 `get_home_dir` Tauri 命令。vitest 跑在
// Node 上天然有 process.env.HOME, 所以这里 mock `get_home_dir` 而
// 不依赖测试运行器环境 —— 锁的是生产行为, 不是 Node 行为。
//
// F-8: 同时覆盖 rotate 成功/失败两条 UI 分支 (i18n 用真实 zh-CN 目录,
// 顺带锁 `appLog.pruned` key 存在 + {{count}} 插值)。

import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { SettingsLogs } from "../SettingsLogs";
import { invokeMock, openUrlMock } from "../../test/setup";

// i18n: test/setup.ts 全局 mock 了 react-i18next, makeT 从真实
// public/locales/zh-CN 目录加载并做 {{count}} 插值 —— key 缺失时
// t() 返回 raw key, 断言立刻 fail (key 存在锁仍然成立)。

// DEV 段引用的 SettingsDebug 在本文件打桩 —— 它自己的面板行为由
// SettingsDebug.test.tsx 覆盖,这里只锁「合并 tab 的构成」(DEV 下
// App 日志 + 调试 section 同 tab 渲染)。
vi.mock("../SettingsDebug", () => ({
  SettingsDebug: () => <div data-testid="settings-debug-stub" />,
}));

beforeEach(() => {
  invokeMock.mockReset();
  openUrlMock.mockReset();
  openUrlMock.mockResolvedValue(undefined);
});

describe("SettingsLogs — 合并 tab 构成(Task 1)", () => {
  it("渲染 App 日志内容(打开日志目录按钮)", () => {
    render(<SettingsLogs />);
    // SettingsAppLog 现有内容原样搬入,断言其标志性按钮存在。
    // 注:正文 body2 也含「打开日志目录」字样,getByText 会多命中报错,
    // 故用 getAllByText 断言至少一处 + testid 锁定按钮本体。
    expect(screen.getAllByText(/日志目录|log dir/i).length).toBeGreaterThan(0);
    expect(screen.getByTestId("settings-app-log-open-folder")).toBeTruthy();
  });

  it("DEV 构建在 App 日志之下追加调试 section(vitest 恒 DEV)", () => {
    const { getByTestId } = render(<SettingsLogs />);
    expect(getByTestId("settings-debug-stub")).toBeTruthy();
  });
});

describe("SettingsLogs — open log folder (C-1 regression lock)", () => {
  it("resolves HOME via get_home_dir and opens file://<home>/.kaya/logs/", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "get_home_dir") return "/Users/foo";
      throw new Error(`unexpected command ${cmd}`);
    });
    const { getByTestId } = render(<SettingsLogs />);
    fireEvent.click(getByTestId("settings-app-log-open-folder"));
    await waitFor(() => expect(openUrlMock).toHaveBeenCalledTimes(1));
    const url = openUrlMock.mock.calls[0][0] as string;
    expect(url).toBe("file:///Users/foo/.kaya/logs/");
    // 修复前的两个坏形态都不能出现
    expect(url).not.toContain("$USER");
    expect(url).not.toContain("undefined");
  });

  it("surfaces an error when get_home_dir rejects", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "get_home_dir") throw new Error("home dir unavailable");
      throw new Error(`unexpected command ${cmd}`);
    });
    const { getByTestId } = render(<SettingsLogs />);
    fireEvent.click(getByTestId("settings-app-log-open-folder"));
    await waitFor(() =>
      expect(getByTestId("settings-app-log-error").textContent).toContain(
        "home dir unavailable",
      ),
    );
    expect(openUrlMock).not.toHaveBeenCalled();
  });
});

describe("SettingsLogs — rotate (prune) logs", () => {
  it("shows the removed count with i18n interpolation on success", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "app_log_rotate") return 3;
      throw new Error(`unexpected command ${cmd}`);
    });
    const { getByTestId } = render(<SettingsLogs />);
    fireEvent.click(getByTestId("settings-app-log-rotate"));
    await waitFor(() => {
      const status = getByTestId("settings-app-log-status");
      expect(status.textContent).toContain("已清理");
      expect(status.textContent).toContain("3");
    });
    // wire shape: { args: { keep_days: 7 } }
    expect(invokeMock).toHaveBeenCalledWith("app_log_rotate", {
      args: { keep_days: 7 },
    });
  });

  it("surfaces an error when app_log_rotate rejects", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "app_log_rotate") throw new Error("rotate failed");
      throw new Error(`unexpected command ${cmd}`);
    });
    const { getByTestId, queryByTestId } = render(<SettingsLogs />);
    fireEvent.click(getByTestId("settings-app-log-rotate"));
    await waitFor(() =>
      expect(getByTestId("settings-app-log-error").textContent).toContain(
        "rotate failed",
      ),
    );
    expect(queryByTestId("settings-app-log-status")).toBeNull();
  });
});
