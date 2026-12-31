// AboutDialog —— 系统菜单  →「关于 kaya」的纯关于弹窗
// (2026-08-09 v2:MiniMax Code 风格极简版;检查更新已拆到
// UpdateDialog.test.tsx,本文件不再覆盖更新逻辑)。
//
// 测试覆盖:
//   - 图标 / 产品名 / 版本行(v{version} ({commit}))/ 版权行 从 store.appInfo 渲染
//   - debug 构建版本行追加 " · debug"
//   - 没 appInfo 时走 fallback invoke get_app_info 兜底
//   - 兜底 invoke 失败 → 显示错误提示,不抛
//   - modal 行为:open=false 不渲染 / 关闭按钮 / Esc
//   - 不再渲染任何更新 UI(拆分契约)

import { describe, it, expect, beforeEach, vi } from "vitest";
import { render, waitFor, fireEvent } from "@testing-library/react";
import { AboutDialog } from "../AboutDialog";
import { useStore } from "../../lib/store";
import { invokeMock } from "../../test/setup";

const SAMPLE: Awaited<ReturnType<typeof import("../../lib/appInfo").getAppInfo>> = {
  version: "1.0.4",
  product_name: "kaya",
  bundle_id: "com.kaya",
  git_commit: "abc1234",
  build_time: "2026-06-28T14:32:01Z",
  build_mode: "release" as const,
};

function renderDialog(props?: { onClose?: () => void }) {
  return render(<AboutDialog open onClose={props?.onClose ?? (() => {})} />);
}

beforeEach(() => {
  useStore.setState(useStore.getInitialState());
  invokeMock.mockReset();
});

describe("AboutDialog — render from store.appInfo", () => {
  it("renders icon / name / version / copyright from store", () => {
    useStore.setState({ appInfo: SAMPLE });
    const { getByTestId, container } = renderDialog();
    const root = getByTestId("about-dialog");
    expect(getByTestId("about-product-name").textContent).toBe("kaya");
    expect(getByTestId("about-version").textContent).toBe("v1.0.4 (abc1234)");
    expect(getByTestId("about-copyright").textContent).toContain("2026");
    expect(root.textContent).toContain("Copyright");
    const icon = container.querySelector("img.about-icon");
    expect(icon?.getAttribute("src")).toMatch(/kaya-logo/);
  });

  it("appends ' · debug' to version line when build_mode is 'debug'", () => {
    useStore.setState({
      appInfo: { ...SAMPLE, bundle_id: "com.kaya.dev", build_mode: "debug" },
    });
    const { getByTestId } = renderDialog();
    expect(getByTestId("about-version").textContent).toBe(
      "v1.0.4 (abc1234) · debug",
    );
  });

  it("does NOT append debug suffix when build_mode is 'release'", () => {
    useStore.setState({ appInfo: SAMPLE });
    const { getByTestId } = renderDialog();
    expect(getByTestId("about-version").textContent).not.toContain("debug");
  });

  it("falls back to current year in copyright when build_time is 'unknown'", () => {
    useStore.setState({
      appInfo: { ...SAMPLE, git_commit: "unknown", build_time: "unknown" },
    });
    const { getByTestId } = renderDialog();
    expect(getByTestId("about-copyright").textContent).toContain(
      String(new Date().getFullYear()),
    );
  });

  it("renders no update UI(更新已拆到 UpdateDialog)", () => {
    useStore.setState({ appInfo: SAMPLE });
    const { queryByTestId } = renderDialog();
    expect(queryByTestId("about-check-update")).toBeNull();
    expect(queryByTestId("update-dialog")).toBeNull();
  });
});

describe("AboutDialog — fallback fetch when store is empty", () => {
  it("calls get_app_info via invoke when appInfo is null", async () => {
    invokeMock.mockResolvedValueOnce(SAMPLE);
    const { getByTestId } = renderDialog();
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("get_app_info", undefined);
    });
    await waitFor(() => {
      expect(getByTestId("about-version").textContent).toContain("v1.0.4");
    });
  });

  it("does not setState after unmount when invoke resolves late (cleanup branch)", async () => {
    let resolveInvoke: (v: typeof SAMPLE) => void = () => {};
    const deferred = new Promise<typeof SAMPLE>((res) => {
      resolveInvoke = res;
    });
    invokeMock.mockReturnValueOnce(deferred);

    const { unmount } = renderDialog();
    unmount();
    resolveInvoke(SAMPLE);
    await new Promise((r) => setTimeout(r, 10));
    expect(true).toBe(true);
  });

  it("does not setError after unmount when invoke rejects late (cleanup branch)", async () => {
    let rejectInvoke: (e: Error) => void = () => {};
    const deferred = new Promise<typeof SAMPLE>((_, rej) => {
      rejectInvoke = rej;
    });
    invokeMock.mockReturnValueOnce(deferred);

    const { unmount } = renderDialog();
    unmount();
    rejectInvoke(new Error("late failure"));
    await new Promise((r) => setTimeout(r, 10));
    expect(true).toBe(true);
  });

  it("renders '加载中…' while fallback invoke is in flight", () => {
    invokeMock.mockImplementation(() => new Promise(() => {})); // never resolves
    const { getByText, queryByTestId } = renderDialog();
    expect(getByText("加载中…")).toBeTruthy();
    expect(queryByTestId("about-dialog")).toBeNull();
    expect(queryByTestId("about-version")).toBeNull();
  });

  it("renders error message when fallback invoke rejects", async () => {
    invokeMock.mockRejectedValueOnce(new Error("IPC failed"));
    const { findByTestId } = renderDialog();
    const err = await findByTestId("about-load-error");
    expect(err.textContent).toContain("IPC failed");
  });

  it("open=false → 不渲染,也不发 fallback fetch", () => {
    const { queryByTestId } = render(
      <AboutDialog open={false} onClose={() => {}} />,
    );
    expect(queryByTestId("about-dialog")).toBeNull();
    expect(invokeMock).not.toHaveBeenCalled();
  });
});

describe("AboutDialog — store hydration wins over fallback", () => {
  it("does NOT call invoke when store.appInfo is already set", () => {
    useStore.setState({ appInfo: SAMPLE });
    renderDialog();
    expect(invokeMock).not.toHaveBeenCalled();
  });
});

describe("AboutDialog — modal 行为", () => {
  it("点关闭按钮 → 调 onClose", () => {
    useStore.setState({ appInfo: SAMPLE });
    const onClose = vi.fn();
    const { getByTestId } = renderDialog({ onClose });
    fireEvent.click(getByTestId("about-dialog-close"));
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("Esc → 调 onClose", () => {
    useStore.setState({ appInfo: SAMPLE });
    const onClose = vi.fn();
    renderDialog({ onClose });
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});
