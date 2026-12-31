// 设置页下钻重构(2026-10-13,阶段 1):共享原语组件测试。
import { describe, it, expect, vi } from "vitest";
import { render, screen, fireEvent } from "@testing-library/react";
import { SettingsItemRow } from "../SettingsItemRow";
import { SettingsDetailPage } from "../SettingsDetailPage";

describe("SettingsItemRow", () => {
  it("渲染状态点/名称/副行/trailing,点击触发 onClick,带 chevron", () => {
    const onClick = vi.fn();
    render(
      <SettingsItemRow
        statusTone="ok"
        statusTitle="可用"
        statusTestId="row-1-dot"
        title="DeepSeek"
        subtitle={<span>余额 ¥77</span>}
        trailing={<span className="agent-chip">Chat</span>}
        onClick={onClick}
        testId="row-1"
      />,
    );
    const row = screen.getByTestId("row-1");
    expect(row.textContent).toContain("DeepSeek");
    expect(row.textContent).toContain("余额 ¥77");
    expect(row.textContent).toContain("Chat");
    expect(row.textContent).toContain("›");
    expect(screen.getByTestId("row-1-dot").className).toContain("status-dot--ok");
    fireEvent.click(row);
    expect(onClick).toHaveBeenCalledTimes(1);
  });

  it("disabled 行不触发 onClick、无 chevron", () => {
    const onClick = vi.fn();
    render(<SettingsItemRow title="企微" onClick={onClick} disabled testId="row-2" />);
    const row = screen.getByTestId("row-2");
    expect(row.textContent).not.toContain("›");
    fireEvent.click(row);
    expect(onClick).not.toHaveBeenCalled();
  });

  it("无 statusTone 时不渲染状态点", () => {
    render(<SettingsItemRow title="x" testId="row-3" />);
    expect(screen.getByTestId("row-3").querySelector(".status-dot")).toBeNull();
  });

  it("可点击行有 role=button 与 tabIndex,Enter/Space 触发 onClick", () => {
    const onClick = vi.fn();
    render(<SettingsItemRow title="x" onClick={onClick} testId="row-kb" />);
    const row = screen.getByTestId("row-kb");
    expect(row.getAttribute("role")).toBe("button");
    expect(row.getAttribute("tabindex")).toBe("0");
    fireEvent.keyDown(row, { key: "Enter" });
    fireEvent.keyDown(row, { key: " " });
    expect(onClick).toHaveBeenCalledTimes(2);
  });

  it("焦点在行内嵌套按钮上时 Enter/Space 不触发行点击(2026-10-16 round-3 M2)", () => {
    // 嵌套按钮有自己的键盘语义(Enter 触发自身 click);行级 keydown 此前
    // 不区分 target,一次按键两个动作(或按钮动作被 preventDefault 吞掉)。
    const onClick = vi.fn();
    const onInner = vi.fn();
    render(
      <SettingsItemRow
        title="x"
        onClick={onClick}
        trailing={
          <button type="button" data-testid="inner-btn" onClick={onInner}>
            重试
          </button>
        }
        testId="row-nested"
      />,
    );
    const inner = screen.getByTestId("inner-btn");
    fireEvent.keyDown(inner, { key: "Enter" });
    fireEvent.keyDown(inner, { key: " " });
    expect(onClick).not.toHaveBeenCalled();
    // 行容器自身仍是键盘目标时照常触发
    fireEvent.keyDown(screen.getByTestId("row-nested"), { key: "Enter" });
    expect(onClick).toHaveBeenCalledTimes(1);
  });

  it("不可点击行(无 onClick)无 role/tabIndex,无 --clickable 类", () => {
    render(<SettingsItemRow title="x" testId="row-static" />);
    const row = screen.getByTestId("row-static");
    expect(row.getAttribute("role")).toBeNull();
    expect(row.className).not.toContain("settings-item-row--clickable");
  });
});

describe("SettingsDetailPage", () => {
  it("渲染标题/内容/操作条,返回按钮触发 onBack", () => {
    const onBack = vi.fn();
    render(
      <SettingsDetailPage title="Kimi" onBack={onBack} actions={<button>保存</button>}>
        <div>表单内容</div>
      </SettingsDetailPage>,
    );
    expect(screen.getByText("表单内容")).toBeTruthy();
    expect(screen.getByText("保存")).toBeTruthy();
    fireEvent.click(screen.getByTestId("settings-detail-back"));
    expect(onBack).toHaveBeenCalledTimes(1);
  });

  it("无 actions 时不渲染操作条容器", () => {
    render(
      <SettingsDetailPage title="x" onBack={() => {}}>
        <div>c</div>
      </SettingsDetailPage>,
    );
    expect(screen.queryByTestId("settings-detail-actions")).toBeNull();
  });

  it("有 actions 时操作条容器可见", () => {
    render(
      <SettingsDetailPage title="x" onBack={() => {}} actions={<button>删除</button>}>
        <div>c</div>
      </SettingsDetailPage>,
    );
    expect(screen.getByTestId("settings-detail-actions")).toBeTruthy();
  });
});
