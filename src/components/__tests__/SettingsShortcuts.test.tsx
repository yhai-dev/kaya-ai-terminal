// Settings → 快捷键 tab(2026-08-09,由「帮助」tab 改造,链接区迁到系统菜单)。
// t() mock 读真实 zh-CN catalog(见 src/test/setup.ts),可直接断言中文文案。
import { describe, it, expect } from "vitest";
import { render } from "@testing-library/react";
import { SettingsShortcuts } from "../SettingsShortcuts";
import { stubHostPlatformEach } from "../../test/stubHostPlatform";

// 快捷键面板的符号文案按平台出(⌘ vs Ctrl+Shift),本文件断言 macOS 形态;
// CI test-ts 在 ubuntu 上 process.platform 不是 darwin,不 stub 会落空。
stubHostPlatformEach("darwin");

describe("SettingsShortcuts", () => {
  it("渲染全部 12 条快捷键(符号 + 中文说明)", () => {
    const { getAllByTestId, getByText } = render(<SettingsShortcuts />);
    expect(getAllByTestId("settings-shortcut-row")).toHaveLength(12);
    expect(getByText("⌘T")).toBeTruthy();
    expect(getByText("新建标签页")).toBeTruthy();
    expect(getByText("⌘⇧[ / ⌘⇧]")).toBeTruthy();
    expect(getByText("上一个 / 下一个标签页")).toBeTruthy();
    expect(getByText("⌘⇧F")).toBeTruthy();
    expect(getByText("聚焦 / 退出聚焦(折叠到单窗格)")).toBeTruthy();
    // Task 8: 分屏快捷键三行 + ⌘W pane 级措辞
    expect(getByText("⌘D")).toBeTruthy();
    expect(getByText("⌘⇧D")).toBeTruthy();
    expect(getByText("⌘⌥←→↑↓")).toBeTruthy();
    expect(getByText("垂直分屏(当前窗格左右拆分)")).toBeTruthy();
    expect(getByText("水平分屏(当前窗格上下拆分)")).toBeTruthy();
    expect(getByText("在窗格间移动焦点")).toBeTruthy();
    expect(
      getByText("关闭当前窗格(最后一格 = 关闭标签页)/ 关闭应用(焦点不在终端时)"),
    ).toBeTruthy();
  });

  it("不再渲染文档链接区(已迁到系统 Help 菜单)", () => {
    const { queryByTestId } = render(<SettingsShortcuts />);
    expect(queryByTestId("settings-help-link")).toBeNull();
  });
});

describe("SettingsShortcuts — Windows 形态", () => {
  // 内层 stub 覆盖外层 darwin(helper 嵌套语义,见 stubHostPlatform.ts)。
  stubHostPlatformEach("win32");

  it("渲染 12 条 Ctrl+Shift 系快捷键,含 Ctrl+Shift+S 水平分屏(2026-08-26)", () => {
    const { getAllByTestId, getByText } = render(<SettingsShortcuts />);
    expect(getAllByTestId("settings-shortcut-row")).toHaveLength(12);
    expect(getByText("Ctrl+Shift+D")).toBeTruthy();
    expect(getByText("垂直分屏(当前窗格左右拆分)")).toBeTruthy();
    // 横切键位:Windows chord 自带 Shift,⌘⇧D 形态不可达,S = Stack。
    expect(getByText("Ctrl+Shift+S")).toBeTruthy();
    expect(getByText("水平分屏(当前窗格上下拆分)")).toBeTruthy();
    expect(getByText("Ctrl+Alt+←→↑↓")).toBeTruthy();
  });
});
