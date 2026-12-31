// UpdateDialog —— 系统菜单  →「检查更新…」的独立更新弹窗
// (2026-08-09,由 AboutDialog 拆出:关于 = 关于,更新 = 更新;
//  2026-11-26 扩展:Stable / Beta / Alpha 通道切换、阶段展示、不自动降级、候选变更防竞态)。

import { describe, it, expect, beforeEach, afterEach, vi } from "vitest";
import { render, waitFor, fireEvent, act } from "@testing-library/react";
import { UpdateDialog } from "../UpdateDialog";
import { useStore } from "../../lib/store";
import {
  invokeMock,
  listenMock,
  openUrlMock,
  setTestLocale,
} from "../../test/setup";
import { stubHostPlatformEach } from "../../test/stubHostPlatform";

const UPDATE = {
  current_version: "1.2.3",
  latest_version: "1.2.4",
  release_url: "https://www.yunhouai.com/download/kaya-1.2.4-universal.dmg",
  has_update: true,
  channel: "stable" as const,
  current_stage: "stable" as const,
  latest_stage: "stable" as const,
  waiting_for_channel: false,
};

const BETA_RC_UPDATE = {
  current_version: "3.3.6",
  latest_version: "3.4.0-rc.1",
  release_url:
    "https://www.yunhouai.com/downloads/kaya/v3.4.0-rc.1/kaya-v3.4.0-rc.1-macos-universal.dmg",
  has_update: true,
  channel: "beta" as const,
  current_stage: "stable" as const,
  latest_stage: "rc" as const,
  waiting_for_channel: false,
};

const WAITING_FOR_CHANNEL = {
  current_version: "3.5.0-alpha.1",
  latest_version: "3.4.0",
  release_url:
    "https://www.yunhouai.com/downloads/kaya/v3.4.0/kaya-v3.4.0-macos-universal.dmg",
  has_update: false,
  channel: "stable" as const,
  current_stage: "alpha" as const,
  latest_stage: "stable" as const,
  waiting_for_channel: true,
};

function renderDialog(props?: { onClose?: () => void }) {
  return render(<UpdateDialog open onClose={props?.onClose ?? (() => {})} />);
}

beforeEach(() => {
  useStore.setState(useStore.getInitialState());
  invokeMock.mockReset();
  listenMock.mockReset();
  listenMock.mockImplementation(async () => () => {});
  openUrlMock.mockReset();
  openUrlMock.mockResolvedValue(undefined);
});

afterEach(() => {
  setTestLocale("zh-CN");
});

describe("UpdateDialog — 打开即按当前通道检查", () => {
  it("open → 显示 checking,使用 store 当前通道(默认 stable)调 check_app_update", async () => {
    invokeMock.mockImplementation(() => new Promise(() => {}));
    const { getByTestId } = renderDialog();
    expect(getByTestId("update-checking").textContent).toContain("正在检查更新");
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("check_app_update", {
        channel: "stable",
      });
    });
  });

  it("store 持久化通道为 beta 时,打开即按 beta 通道检查", async () => {
    useStore.getState().setUpdateChannel("beta");
    invokeMock.mockResolvedValueOnce(BETA_RC_UPDATE);
    const { findByTestId, getByTestId } = renderDialog();
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("check_app_update", {
        channel: "beta",
      });
    });
    expect(
      (getByTestId("update-channel-select") as HTMLSelectElement).value,
    ).toBe("beta");
    const available = await findByTestId("update-available");
    expect(available.textContent).toContain("v3.4.0-rc.1");
    expect(available.textContent).toContain("RC 候选版");
    expect(available.textContent).toContain("Beta");
  });

  it("open=false → 不渲染,也不发起检查", () => {
    const { queryByTestId } = render(
      <UpdateDialog open={false} onClose={() => {}} />,
    );
    expect(queryByTestId("update-dialog")).toBeNull();
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("关闭重开 → 重新发起一次检查", async () => {
    invokeMock.mockResolvedValue(UPDATE);
    const { rerender } = renderDialog();
    await waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    rerender(<UpdateDialog open={false} onClose={() => {}} />);
    rerender(<UpdateDialog open onClose={() => {}} />);
    await waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(2));
  });
});

describe("UpdateDialog — 通道切换与竞态隔离", () => {
  it("从 Stable 切到 Beta 立即发新检查,晚到的旧 Stable 结果不得覆盖 Beta 与 store", async () => {
    let resolveStable: (v: typeof UPDATE) => void = () => {};
    invokeMock.mockImplementationOnce(
      () =>
        new Promise<typeof UPDATE>((res) => {
          resolveStable = res;
        }),
    );
    const { getByTestId, findByTestId } = renderDialog();
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("check_app_update", {
        channel: "stable",
      }),
    );

    invokeMock.mockResolvedValueOnce(BETA_RC_UPDATE);
    fireEvent.change(getByTestId("update-channel-select"), {
      target: { value: "beta" },
    });

    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("check_app_update", {
        channel: "beta",
      }),
    );
    const available = await findByTestId("update-available");
    expect(available.textContent).toContain("v3.4.0-rc.1");
    expect(useStore.getState().updateChannel).toBe("beta");
    expect(useStore.getState().updateInfo).toEqual(BETA_RC_UPDATE);

    // 旧 Stable 检查晚到 → 界面与 store 均不得被覆盖
    resolveStable(UPDATE);
    await new Promise((r) => setTimeout(r, 10));
    expect(getByTestId("update-available").textContent).toContain("v3.4.0-rc.1");
    expect(getByTestId("update-available").textContent).not.toContain("v1.2.4");
    expect(useStore.getState().updateInfo).toEqual(BETA_RC_UPDATE);
  });

  it("通道在外部切换后,旧通道检查 reject 不得把错误态写回 phase", async () => {
    let rejectStable: (e: unknown) => void = () => {};
    invokeMock.mockImplementationOnce(
      () =>
        new Promise<never>((_res, rej) => {
          rejectStable = rej;
        }),
    );
    const { queryByTestId, getByTestId } = renderDialog();
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("check_app_update", {
        channel: "stable",
      }),
    );

    // 模拟弹窗外直接修改 store.updateChannel（不递增 runIdRef）
    act(() => {
      useStore.getState().setUpdateChannel("beta");
    });
    expect(
      (getByTestId("update-channel-select") as HTMLSelectElement).value,
    ).toBe("beta");

    rejectStable(new Error("stable network error"));
    await new Promise((r) => setTimeout(r, 10));

    expect(queryByTestId("update-error")).toBeNull();
    expect(getByTestId("update-checking")).toBeTruthy();
    expect(useStore.getState().updateChannel).toBe("beta");
  });

  it("通道风险说明随所选通道在中英文下正确切换", async () => {
    invokeMock.mockResolvedValue(BETA_RC_UPDATE);
    useStore.getState().setUpdateChannel("beta");
    const { findByTestId, getByTestId, rerender } = renderDialog();
    await findByTestId("update-available");
    expect(getByTestId("update-channel-risk").textContent).toContain("RC");
    expect(getByTestId("update-channel-risk").textContent).toContain(
      "不会自动降级",
    );

    setTestLocale("en");
    rerender(<UpdateDialog open onClose={() => {}} />);
    expect(getByTestId("update-available").textContent).toContain("RC");
    expect(getByTestId("update-available").textContent).toContain("Beta");
    expect(getByTestId("update-channel-risk").textContent).toContain(
      "will not downgrade automatically",
    );
  });
});

describe("UpdateDialog — 结果状态", () => {
  it("有更新 → 新版本号 + 当前版本 + 「前往下载」打开下载地址", async () => {
    invokeMock.mockResolvedValueOnce(UPDATE);
    const { findByTestId, getByTestId } = renderDialog();
    const available = await findByTestId("update-available");
    expect(available.textContent).toContain("v1.2.4");
    expect(available.textContent).toContain("v1.2.3");
    fireEvent.click(getByTestId("update-download"));
    await waitFor(() => {
      expect(openUrlMock).toHaveBeenCalledWith(UPDATE.release_url);
    });
    expect(useStore.getState().updateInfo).toEqual(UPDATE);
    expect(useStore.getState().lastUpdateCheckAt).not.toBeNull();
  });

  it("已是最新 → 显示「已是最新」及当前阶段/通道", async () => {
    invokeMock.mockResolvedValueOnce({
      ...UPDATE,
      latest_version: "1.2.3",
      has_update: false,
    });
    const { findByTestId } = renderDialog();
    const el = await findByTestId("update-uptodate");
    expect(el.textContent).toContain("已是最新");
    expect(el.textContent).toContain("正式版");
  });

  it("waiting_for_channel=true → 显示不自动降级说明与下载页,不提供安装按钮(中英文)", async () => {
    invokeMock.mockResolvedValueOnce(WAITING_FOR_CHANNEL);
    const { findByTestId, queryByTestId, getByTestId, rerender } = renderDialog();
    const waiting = await findByTestId("update-waiting");
    expect(waiting.textContent).toContain(
      "当前版本高于该通道最新版本，不会自动降级",
    );
    expect(waiting.textContent).toContain("v3.5.0-alpha.1");
    expect(waiting.textContent).toContain("v3.4.0");
    expect(queryByTestId("update-install")).toBeNull();
    expect(queryByTestId("update-available")).toBeNull();
    fireEvent.click(getByTestId("update-download"));
    await waitFor(() => {
      expect(openUrlMock).toHaveBeenCalledWith(WAITING_FOR_CHANNEL.release_url);
    });

    setTestLocale("en");
    rerender(<UpdateDialog open onClose={() => {}} />);
    expect(getByTestId("update-waiting").textContent).toContain(
      "will not downgrade automatically",
    );
  });

  it("检查失败 → 错误 + 「重试」,不写 updateInfo", async () => {
    invokeMock.mockRejectedValueOnce(new Error("boom"));
    const { findByTestId } = renderDialog();
    const err = await findByTestId("update-error");
    expect(err.textContent).toContain("boom");
    expect(useStore.getState().updateInfo).toBeNull();
  });

  it("失败后点「重试」→ 重新发起检查并展示新结果", async () => {
    invokeMock.mockRejectedValueOnce(new Error("boom"));
    const { findByTestId, getByTestId } = renderDialog();
    await findByTestId("update-error");
    invokeMock.mockResolvedValueOnce(UPDATE);
    fireEvent.click(getByTestId("update-retry"));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(2));
    expect((await findByTestId("update-available")).textContent).toContain(
      "v1.2.4",
    );
  });

  it("check_app_update 返回缺字段或通道不匹配 payload → 显示错误态而非渲染崩溃", async () => {
    invokeMock.mockResolvedValueOnce({ has_update: true });
    const { findByTestId, getByTestId } = renderDialog();
    const err = await findByTestId("update-error");
    expect(err.textContent).toContain("异常数据");
    expect(useStore.getState().updateInfo).toBeNull();

    // 通道不匹配也按异常数据拒绝
    invokeMock.mockResolvedValueOnce(BETA_RC_UPDATE);
    fireEvent.click(getByTestId("update-retry"));
    const err2 = await findByTestId("update-error");
    expect(err2.textContent).toContain("异常数据");

    // has_update 与 waiting_for_channel 同时为 true 的矛盾 payload 也按异常数据拒绝
    invokeMock.mockResolvedValueOnce({
      ...UPDATE,
      has_update: true,
      waiting_for_channel: true,
    });
    fireEvent.click(getByTestId("update-retry"));
    const err3 = await findByTestId("update-error");
    expect(err3.textContent).toContain("异常数据");
  });

  it("切换通道后新检查失败时,store.updateInfo 不残留旧通道结果", async () => {
    invokeMock.mockResolvedValueOnce(UPDATE);
    const { findByTestId, getByTestId } = renderDialog();
    await findByTestId("update-available");
    expect(useStore.getState().updateInfo).toEqual(UPDATE);

    invokeMock.mockRejectedValueOnce(new Error("beta down"));
    fireEvent.change(getByTestId("update-channel-select"), {
      target: { value: "beta" },
    });
    await findByTestId("update-error");
    expect(useStore.getState().updateChannel).toBe("beta");
    expect(useStore.getState().updateInfo).toBeNull();
  });

  it("check_app_update 返回 undefined → 显示错误态而非渲染崩溃", async () => {
    invokeMock.mockResolvedValueOnce(undefined);
    const { findByTestId } = renderDialog();
    expect((await findByTestId("update-error")).textContent).toContain(
      "异常数据",
    );
  });

  it("https 校验失败的英文技术串 → 映射为 invalidResult 文案(review 修复)", async () => {
    invokeMock.mockRejectedValueOnce("download_url must use https scheme");
    const { findByTestId } = renderDialog();
    const err = await findByTestId("update-error");
    expect(err.textContent).toContain("异常数据");
    expect(err.textContent).not.toContain("download_url");
    expect(useStore.getState().updateInfo).toBeNull();
  });

  it("旧请求晚到时不得覆盖新请求的结果(竞态守卫)", async () => {
    let resolveOld: (v: typeof UPDATE) => void = () => {};
    invokeMock.mockReturnValueOnce(
      new Promise<typeof UPDATE>((res) => {
        resolveOld = res;
      }),
    );
    const { rerender } = renderDialog();
    await waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    rerender(<UpdateDialog open={false} onClose={() => {}} />);
    invokeMock.mockResolvedValueOnce({
      ...UPDATE,
      latest_version: "1.2.3",
      has_update: false,
    });
    rerender(<UpdateDialog open onClose={() => {}} />);
    const uptodate = await waitFor(() => {
      const el = document.querySelector('[data-testid="update-uptodate"]');
      expect(el).toBeTruthy();
      return el as HTMLElement;
    });
    expect(uptodate.textContent).toContain("已是最新");
    resolveOld(UPDATE);
    await new Promise((r) => setTimeout(r, 10));
    expect(document.querySelector('[data-testid="update-available"]')).toBeNull();
    expect(document.querySelector('[data-testid="update-uptodate"]')).toBeTruthy();
  });

  it("旧请求晚到且结果无效 → 不得覆盖新请求(invalid 分支的竞态守卫)", async () => {
    let resolveOld: (v: unknown) => void = () => {};
    invokeMock.mockReturnValueOnce(
      new Promise<unknown>((res) => {
        resolveOld = res;
      }),
    );
    const { rerender } = renderDialog();
    await waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    rerender(<UpdateDialog open={false} onClose={() => {}} />);
    invokeMock.mockResolvedValueOnce({
      ...UPDATE,
      latest_version: "1.2.3",
      has_update: false,
    });
    rerender(<UpdateDialog open onClose={() => {}} />);
    await waitFor(() =>
      expect(
        document.querySelector('[data-testid="update-uptodate"]'),
      ).toBeTruthy(),
    );
    resolveOld({ has_update: true });
    await new Promise((r) => setTimeout(r, 10));
    expect(document.querySelector('[data-testid="update-error"]')).toBeNull();
    expect(
      document.querySelector('[data-testid="update-uptodate"]'),
    ).toBeTruthy();
  });

  it("旧请求晚到且 reject → 不得覆盖新请求(error 分支的竞态守卫)", async () => {
    let rejectOld: (e: unknown) => void = () => {};
    invokeMock.mockReturnValueOnce(
      new Promise<never>((_res, rej) => {
        rejectOld = rej;
      }),
    );
    const { rerender } = renderDialog();
    await waitFor(() => expect(invokeMock).toHaveBeenCalledTimes(1));
    rerender(<UpdateDialog open={false} onClose={() => {}} />);
    invokeMock.mockResolvedValueOnce({
      ...UPDATE,
      latest_version: "1.2.3",
      has_update: false,
    });
    rerender(<UpdateDialog open onClose={() => {}} />);
    await waitFor(() =>
      expect(
        document.querySelector('[data-testid="update-uptodate"]'),
      ).toBeTruthy(),
    );
    rejectOld(new Error("old boom"));
    await new Promise((r) => setTimeout(r, 10));
    expect(document.querySelector('[data-testid="update-error"]')).toBeNull();
    expect(
      document.querySelector('[data-testid="update-uptodate"]'),
    ).toBeTruthy();
  });
});

describe("UpdateDialog — modal 行为", () => {
  it("点关闭按钮 → 调 onClose", () => {
    invokeMock.mockImplementation(() => new Promise(() => {}));
    const onClose = vi.fn();
    const { getByTestId } = renderDialog({ onClose });
    fireEvent.click(getByTestId("update-dialog-close"));
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("Esc → 调 onClose", () => {
    invokeMock.mockImplementation(() => new Promise(() => {}));
    const onClose = vi.fn();
    renderDialog({ onClose });
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("非 Escape 键不关闭弹窗", () => {
    invokeMock.mockImplementation(() => new Promise(() => {}));
    const onClose = vi.fn();
    renderDialog({ onClose });
    fireEvent.keyDown(window, { key: "a" });
    expect(onClose).not.toHaveBeenCalled();
  });

  it("IME 合成中的 Esc(keyCode 229)不关闭弹窗", () => {
    invokeMock.mockImplementation(() => new Promise(() => {}));
    const onClose = vi.fn();
    renderDialog({ onClose });
    fireEvent.keyDown(window, { key: "Escape", keyCode: 229 });
    expect(onClose).not.toHaveBeenCalled();
  });
});

describe("UpdateDialog — 一键安装(2026-10-01,tauri-plugin-updater)", () => {
  stubHostPlatformEach("darwin");

  it("macOS 有更新 → 「下载并安装」携带 channel + expectedVersion → installed → 「立即重启」", async () => {
    useStore.getState().setUpdateChannel("beta");
    invokeMock.mockImplementation((cmd) =>
      cmd === "check_app_update"
        ? Promise.resolve(BETA_RC_UPDATE)
        : cmd === "install_app_update"
          ? Promise.resolve({ status: "installed", version: "3.4.0-rc.1" })
          : Promise.resolve(undefined),
    );
    const { findByTestId, getByTestId } = renderDialog();
    await findByTestId("update-available");
    fireEvent.click(getByTestId("update-install"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("install_app_update", {
        channel: "beta",
        expectedVersion: "3.4.0-rc.1",
      }),
    );
    const installed = await findByTestId("update-installed");
    expect(installed.textContent).toContain("v3.4.0-rc.1");
    fireEvent.click(getByTestId("update-restart"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("restart_app", undefined),
    );
  });

  it("macOS waiting_for_channel=true 也不显示「下载并安装」", async () => {
    invokeMock.mockResolvedValueOnce(WAITING_FOR_CHANNEL);
    const { findByTestId, queryByTestId } = renderDialog();
    await findByTestId("update-waiting");
    expect(queryByTestId("update-install")).toBeNull();
    expect(queryByTestId("update-download")).toBeTruthy();
  });

  it("update_changed → 重查中与重查完成后区分提示文案,清除 downloading 并展示新候选(中英文)", async () => {
    useStore.getState().setUpdateChannel("beta");
    let checkCalls = 0;
    let resolveRecheck: (v: typeof BETA_RC_UPDATE) => void = () => {};
    const BETA_RC2 = {
      ...BETA_RC_UPDATE,
      latest_version: "3.4.0-rc.2",
      release_url:
        "https://www.yunhouai.com/downloads/kaya/v3.4.0-rc.2/kaya-v3.4.0-rc.2-macos-universal.dmg",
    };
    invokeMock.mockImplementation((cmd) => {
      if (cmd === "check_app_update") {
        checkCalls += 1;
        if (checkCalls === 1) return Promise.resolve(BETA_RC_UPDATE);
        return new Promise<typeof BETA_RC_UPDATE>((res) => {
          resolveRecheck = res;
        });
      }
      if (cmd === "install_app_update") {
        return Promise.resolve({
          status: "update_changed",
          latest_version: "3.4.0-rc.2",
        });
      }
      return Promise.resolve(undefined);
    });

    const { findByTestId, getByTestId, queryByTestId, rerender } = renderDialog();
    await findByTestId("update-available");
    fireEvent.click(getByTestId("update-install"));

    // 重查进行中:downloading 已清除,提示显示版本号与「正在重新检查…」
    await waitFor(() => expect(checkCalls).toBe(2));
    expect(queryByTestId("update-installing")).toBeNull();
    expect(getByTestId("update-checking")).toBeTruthy();
    const noticeCheckingZh = getByTestId("update-changed-notice").textContent ?? "";
    expect(noticeCheckingZh).toContain("v3.4.0-rc.2");
    expect(noticeCheckingZh).toContain("正在重新检查");

    setTestLocale("en");
    rerender(<UpdateDialog open onClose={() => {}} />);
    const noticeCheckingEn = getByTestId("update-changed-notice").textContent ?? "";
    expect(noticeCheckingEn).toContain("v3.4.0-rc.2");
    expect(noticeCheckingEn).toContain("Re-checking");

    // 切回中文再完成重查:完成后保留版本号,不再显示「正在重新检查…」
    setTestLocale("zh-CN");
    rerender(<UpdateDialog open onClose={() => {}} />);
    act(() => {
      resolveRecheck(BETA_RC2);
    });

    await waitFor(() =>
      expect(getByTestId("update-available").textContent).toContain(
        "v3.4.0-rc.2",
      ),
    );
    expect(queryByTestId("update-installing")).toBeNull();
    const noticeDoneZh = getByTestId("update-changed-notice").textContent ?? "";
    expect(noticeDoneZh).toContain("v3.4.0-rc.2");
    expect(noticeDoneZh).not.toContain("正在重新检查");
    expect(getByTestId("update-install")).toBeTruthy();

    setTestLocale("en");
    rerender(<UpdateDialog open onClose={() => {}} />);
    const noticeDoneEn = getByTestId("update-changed-notice").textContent ?? "";
    expect(noticeDoneEn).toContain("v3.4.0-rc.2");
    expect(noticeDoneEn).not.toContain("Re-checking");
  });

  it("update_changed → 重查失败进入 error 后不再显示「正在重新检查…」,点重试后清除提示", async () => {
    useStore.getState().setUpdateChannel("beta");
    let checkCalls = 0;
    let rejectRecheck: (e: unknown) => void = () => {};
    invokeMock.mockImplementation((cmd) => {
      if (cmd === "check_app_update") {
        checkCalls += 1;
        if (checkCalls === 1) return Promise.resolve(BETA_RC_UPDATE);
        if (checkCalls === 2) {
          return new Promise<never>((_res, rej) => {
            rejectRecheck = rej;
          });
        }
        return Promise.resolve(BETA_RC_UPDATE);
      }
      if (cmd === "install_app_update") {
        return Promise.resolve({
          status: "update_changed",
          latest_version: "3.4.0-rc.2",
        });
      }
      return Promise.resolve(undefined);
    });

    const { findByTestId, getByTestId, queryByTestId, rerender } = renderDialog();
    await findByTestId("update-available");
    fireEvent.click(getByTestId("update-install"));

    await waitFor(() => expect(checkCalls).toBe(2));
    expect(getByTestId("update-changed-notice").textContent).toContain(
      "正在重新检查",
    );

    act(() => {
      rejectRecheck(new Error("recheck down"));
    });

    await findByTestId("update-error");
    const noticeErrZh = getByTestId("update-changed-notice").textContent ?? "";
    expect(noticeErrZh).toContain("v3.4.0-rc.2");
    expect(noticeErrZh).not.toContain("正在重新检查");

    setTestLocale("en");
    rerender(<UpdateDialog open onClose={() => {}} />);
    const noticeErrEn = getByTestId("update-changed-notice").textContent ?? "";
    expect(noticeErrEn).toContain("v3.4.0-rc.2");
    expect(noticeErrEn).not.toContain("Re-checking");

    fireEvent.click(getByTestId("update-retry"));
    await findByTestId("update-available");
    expect(queryByTestId("update-changed-notice")).toBeNull();
  });

  it("update_changed 在安装中途外部切通道时重查新通道且不显示旧通道变更提示", async () => {
    useStore.getState().setUpdateChannel("beta");
    let resolveInstall: (v: unknown) => void = () => {};
    const ALPHA_UPDATE = {
      current_version: "3.3.6",
      latest_version: "3.5.0-alpha.1",
      release_url:
        "https://www.yunhouai.com/downloads/kaya/v3.5.0-alpha.1/kaya-v3.5.0-alpha.1-macos-universal.dmg",
      has_update: true,
      channel: "alpha" as const,
      current_stage: "stable" as const,
      latest_stage: "alpha" as const,
      waiting_for_channel: false,
    };
    invokeMock.mockImplementation((cmd, args) => {
      if (cmd === "check_app_update") {
        const ch = (args as { channel?: string } | undefined)?.channel;
        return Promise.resolve(ch === "alpha" ? ALPHA_UPDATE : BETA_RC_UPDATE);
      }
      if (cmd === "install_app_update") {
        return new Promise((res) => {
          resolveInstall = res;
        });
      }
      return Promise.resolve(undefined);
    });

    const { findByTestId, getByTestId, queryByTestId } = renderDialog();
    await findByTestId("update-available");
    fireEvent.click(getByTestId("update-install"));
    await findByTestId("update-installing");

    // 安装在途时外部切换 store.updateChannel 到 alpha
    act(() => {
      useStore.getState().setUpdateChannel("alpha");
    });

    act(() => {
      resolveInstall({ status: "update_changed", latest_version: "3.4.0-rc.2" });
    });

    await waitFor(() =>
      expect(getByTestId("update-available").textContent).toContain(
        "v3.5.0-alpha.1",
      ),
    );
    expect(invokeMock).toHaveBeenCalledWith("check_app_update", {
      channel: "alpha",
    });
    expect(queryByTestId("update-changed-notice")).toBeNull();
    expect(queryByTestId("update-installing")).toBeNull();
  });

  it("update_changed 提示展示后外部切通道时立即隐藏旧通道提示", async () => {
    useStore.getState().setUpdateChannel("beta");
    let checkCalls = 0;
    const BETA_RC2 = {
      ...BETA_RC_UPDATE,
      latest_version: "3.4.0-rc.2",
    };
    invokeMock.mockImplementation((cmd) => {
      if (cmd === "check_app_update") {
        checkCalls += 1;
        return Promise.resolve(checkCalls === 1 ? BETA_RC_UPDATE : BETA_RC2);
      }
      if (cmd === "install_app_update") {
        return Promise.resolve({
          status: "update_changed",
          latest_version: "3.4.0-rc.2",
        });
      }
      return Promise.resolve(undefined);
    });

    const { findByTestId, getByTestId, queryByTestId } = renderDialog();
    await findByTestId("update-available");
    fireEvent.click(getByTestId("update-install"));
    await waitFor(() =>
      expect(getByTestId("update-changed-notice").textContent).toContain(
        "v3.4.0-rc.2",
      ),
    );

    act(() => {
      useStore.getState().setUpdateChannel("stable");
    });
    expect(queryByTestId("update-changed-notice")).toBeNull();
  });

  it("update_changed 在弹窗关闭后到达时只清下载态,不触发后台重查也不在重开时残留提示", async () => {
    useStore.getState().setUpdateChannel("beta");
    let checkCalls = 0;
    let resolveInstall: (v: unknown) => void = () => {};
    invokeMock.mockImplementation((cmd) => {
      if (cmd === "check_app_update") {
        checkCalls += 1;
        return Promise.resolve(BETA_RC_UPDATE);
      }
      if (cmd === "install_app_update") {
        return new Promise((res) => {
          resolveInstall = res;
        });
      }
      return Promise.resolve(undefined);
    });

    const { findByTestId, getByTestId, queryByTestId, rerender } = renderDialog();
    await findByTestId("update-available");
    expect(checkCalls).toBe(1);
    fireEvent.click(getByTestId("update-install"));
    await findByTestId("update-installing");

    // 下载中关闭弹窗,随后收到 update_changed:不得在关窗期静默触发 check_app_update
    rerender(<UpdateDialog open={false} onClose={() => {}} />);
    await act(async () => {
      resolveInstall({ status: "update_changed", latest_version: "3.4.0-rc.2" });
    });
    await new Promise((r) => setTimeout(r, 10));
    expect(checkCalls).toBe(1);

    // 重新打开弹窗:发起正常检查,无旧 changedNotice 残留,且下载态已清零
    rerender(<UpdateDialog open onClose={() => {}} />);
    await waitFor(() => expect(checkCalls).toBe(2));
    await findByTestId("update-available");
    expect(queryByTestId("update-changed-notice")).toBeNull();
    expect(queryByTestId("update-installing")).toBeNull();
  });

  it("进度监听 await 期间通道切换使 installId 失效时不得继续调用 install_app_update", async () => {
    const unlistenStale = vi.fn();
    let resolveListen: (fn: () => void) => void = () => {};
    listenMock.mockImplementationOnce(
      () =>
        new Promise<() => void>((res) => {
          resolveListen = res;
        }),
    );

    let installCalls = 0;
    invokeMock.mockImplementation((cmd, args) => {
      if (cmd === "check_app_update") {
        const ch = (args as { channel?: string } | undefined)?.channel;
        return Promise.resolve(ch === "beta" ? BETA_RC_UPDATE : UPDATE);
      }
      if (cmd === "install_app_update") {
        installCalls += 1;
        return Promise.resolve({ status: "installed", version: "1.2.4" });
      }
      return Promise.resolve(undefined);
    });

    const { findByTestId, getByTestId } = renderDialog();
    await findByTestId("update-available");
    const btn = getByTestId("update-install");
    const select = getByTestId("update-channel-select") as HTMLSelectElement;
    // 同帧内点击安装后尚未 commit 即切通道:installId 递增且 listen 仍 pending
    act(() => {
      btn.dispatchEvent(new MouseEvent("click", { bubbles: true }));
      select.value = "beta";
      select.dispatchEvent(new Event("change", { bubbles: true }));
    });

    act(() => {
      resolveListen(unlistenStale);
    });
    await waitFor(() =>
      expect(getByTestId("update-available").textContent).toContain(
        "v3.4.0-rc.1",
      ),
    );
    expect(installCalls).toBe(0);
    expect(unlistenStale).toHaveBeenCalledTimes(1);
  });

  it("installed 后不显示「前往下载」(浏览器路径被重启流程取代)", async () => {
    invokeMock.mockImplementation((cmd) =>
      cmd === "check_app_update"
        ? Promise.resolve(UPDATE)
        : cmd === "install_app_update"
          ? Promise.resolve({ status: "installed", version: "1.2.4" })
          : Promise.resolve(undefined),
    );
    const { findByTestId, getByTestId, queryByTestId } = renderDialog();
    await findByTestId("update-available");
    fireEvent.click(getByTestId("update-install"));
    await findByTestId("update-installed");
    expect(queryByTestId("update-download")).toBeNull();
  });

  it("no_update → 提示无自动安装包 + 保留「前往下载」兜底", async () => {
    invokeMock.mockImplementation((cmd) =>
      cmd === "check_app_update"
        ? Promise.resolve(UPDATE)
        : cmd === "install_app_update"
          ? Promise.resolve({ status: "no_update" })
          : Promise.resolve(undefined),
    );
    const { findByTestId, getByTestId } = renderDialog();
    await findByTestId("update-available");
    fireEvent.click(getByTestId("update-install"));
    const unavailable = await findByTestId("update-install-unavailable");
    expect(unavailable.textContent).toContain("前往下载");
    fireEvent.click(getByTestId("update-download"));
    await waitFor(() =>
      expect(openUrlMock).toHaveBeenCalledWith(UPDATE.release_url),
    );
  });

  it("安装失败 → 错误文案 + 可重试 + 「前往下载」兜底", async () => {
    let installCalls = 0;
    invokeMock.mockImplementation((cmd) =>
      cmd === "check_app_update"
        ? Promise.resolve(UPDATE)
        : cmd === "install_app_update"
          ? (++installCalls, Promise.reject("download/install: network down"))
          : Promise.resolve(undefined),
    );
    const { findByTestId, getByTestId } = renderDialog();
    await findByTestId("update-available");
    fireEvent.click(getByTestId("update-install"));
    const err = await findByTestId("update-install-error");
    expect(err.textContent).toContain("network down");
    fireEvent.click(getByTestId("update-install"));
    await waitFor(() => expect(installCalls).toBe(2));
    await findByTestId("update-install-error");
  });

  it("下载中 → 进度事件驱动百分比显示,且锁定通道切换", async () => {
    let resolveInstall: (v: unknown) => void = () => {};
    invokeMock.mockImplementation((cmd) =>
      cmd === "check_app_update"
        ? Promise.resolve(UPDATE)
        : cmd === "install_app_update"
          ? new Promise((res) => {
              resolveInstall = res;
            })
          : Promise.resolve(undefined),
    );
    const { findByTestId, getByTestId } = renderDialog();
    await findByTestId("update-available");
    fireEvent.click(getByTestId("update-install"));
    const installing = await findByTestId("update-installing");
    expect(installing.textContent).toContain("正在下载并安装");
    expect(
      (getByTestId("update-channel-select") as HTMLSelectElement).disabled,
    ).toBe(true);
    const progressCall = listenMock.mock.calls.find(
      ([ev]) => ev === "update:download-progress",
    );
    expect(progressCall).toBeTruthy();
    const handler = progressCall![1];
    act(() => {
      handler({ payload: { downloaded: 50, total: 200 } });
    });
    await waitFor(() =>
      expect(getByTestId("update-installing").textContent).toContain("25%"),
    );
    act(() => {
      resolveInstall({ status: "installed", version: "1.2.4" });
    });
    await findByTestId("update-installed");
  });

  it("installed 后关窗再离线重开,仍保留「立即重启」入口与锁定通道态", async () => {
    let checkCalls = 0;
    invokeMock.mockImplementation((cmd) => {
      if (cmd === "check_app_update") {
        checkCalls += 1;
        return checkCalls === 1
          ? Promise.resolve(UPDATE)
          : Promise.reject(new Error("offline"));
      }
      if (cmd === "install_app_update") {
        return Promise.resolve({ status: "installed", version: "1.2.4" });
      }
      return Promise.resolve(undefined);
    });
    const { findByTestId, getByTestId, rerender } = renderDialog();
    await findByTestId("update-available");
    fireEvent.click(getByTestId("update-install"));
    await findByTestId("update-installed");

    rerender(<UpdateDialog open={false} onClose={() => {}} />);
    rerender(<UpdateDialog open onClose={() => {}} />);
    await findByTestId("update-error");
    expect(getByTestId("update-installed").textContent).toContain("v1.2.4");
    expect(getByTestId("update-restart")).toBeTruthy();
    expect(
      (getByTestId("update-channel-select") as HTMLSelectElement).disabled,
    ).toBe(true);
  });

  it("install_app_update 返回畸形 payload → 错误态而非渲染崩溃", async () => {
    invokeMock.mockImplementation((cmd) =>
      cmd === "check_app_update"
        ? Promise.resolve(UPDATE)
        : cmd === "install_app_update"
          ? Promise.resolve({ unexpected: true })
          : Promise.resolve(undefined),
    );
    const { findByTestId, getByTestId } = renderDialog();
    await findByTestId("update-available");
    fireEvent.click(getByTestId("update-install"));
    const err = await findByTestId("update-install-error");
    expect(err.textContent).toContain("异常数据");
  });
});

describe("UpdateDialog — Windows 宿主不暴露一键安装", () => {
  stubHostPlatformEach("win32");

  it("win32 有更新(含 Beta/RC)→ 只有「前往下载」,无「下载并安装」", async () => {
    useStore.getState().setUpdateChannel("beta");
    invokeMock.mockResolvedValueOnce(BETA_RC_UPDATE);
    const { findByTestId, queryByTestId } = renderDialog();
    await findByTestId("update-available");
    expect(queryByTestId("update-install")).toBeNull();
    expect(queryByTestId("update-download")).toBeTruthy();
  });
});
