// 应用级代理下钻表单(2026-10-29 Task 5)组件测试。
//
// 覆盖:
// - 打开时的加载 / 失败重试 / 固定 Shell 隔离说明;
// - 协议切换、host/port 校验;
// - 认证开关下用户名必填、密码留空保留旧密码、新密码只进一次入参;
// - 清除密码发送 clear_password=true 且 UI 不保留密码;
// - 保存成功脱敏摘要 / 失败保留草稿;
// - 关闭代理仍可保存不完整草稿;
// - bypass 逗号解析(拒绝空条目)。
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import {
  emptyProxyEndpoint,
  type AdvancedProxyPasswordPresence,
  type AppProxyConfig,
  type ProxyConfigSnapshot,
} from "../../lib/proxy";

vi.mock("../../lib/proxy", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../lib/proxy")>();
  return {
    ...actual,
    getProxyConfig: vi.fn(),
    saveProxyConfig: vi.fn(),
  };
});

import { getProxyConfig, saveProxyConfig } from "../../lib/proxy";
import { SettingsProxy } from "../SettingsProxy";
import { setTestLocale } from "../../test/setup";
import { SettingsNavigationHarness } from "../../test/SettingsNavigationHarness";
import { getDraftLeave, resolveDraftLeave } from "../../lib/navigationDrafts";

const getMock = vi.mocked(getProxyConfig);
const saveMock = vi.mocked(saveProxyConfig);

const ADVANCED_UNKNOWN: AdvancedProxyPasswordPresence = {
  http: null,
  https: null,
  socks5: null,
};

const BASE: AppProxyConfig = {
  enabled: true,
  protocol: "http",
  host: "proxy.example",
  port: 7890,
  auth_enabled: false,
  username: "",
  bypass: [],
  direct_scopes: [],
  per_protocol: false,
  http: emptyProxyEndpoint(),
  https: emptyProxyEndpoint(),
  socks5: emptyProxyEndpoint(),
};

const AUTHED: AppProxyConfig = {
  ...BASE,
  auth_enabled: true,
  username: "alice",
};

const DISABLED: AppProxyConfig = {
  enabled: false,
  protocol: "http",
  host: "",
  port: 0,
  auth_enabled: false,
  username: "",
  bypass: [],
  direct_scopes: [],
  per_protocol: false,
  http: emptyProxyEndpoint(),
  https: emptyProxyEndpoint(),
  socks5: emptyProxyEndpoint(),
};

const ADVANCED_BASE: AppProxyConfig = {
  ...BASE,
  per_protocol: true,
  http: {
    enabled: true,
    host: "http.example",
    port: 8080,
    auth_enabled: false,
    username: "",
  },
  https: {
    enabled: true,
    host: "https.example",
    port: 8443,
    auth_enabled: false,
    username: "",
  },
  socks5: emptyProxyEndpoint(),
};

beforeEach(() => {
  getMock.mockReset();
  saveMock.mockReset();
  let savedRevision = 0;
  saveMock.mockImplementation(async (config, password, clearPassword, _revision, advanced) => ({
    config,
    has_password: clearPassword ? false : password !== null || (config.enabled && config.auth_enabled) ? true : null,
    advanced_has_password: {
      http: advanced?.clearPasswords.includes("http") ? false : advanced?.passwords.http != null ? true : null,
      https: advanced?.clearPasswords.includes("https") ? false : advanced?.passwords.https != null ? true : null,
      socks5: advanced?.clearPasswords.includes("socks5") ? false : advanced?.passwords.socks5 != null ? true : null,
    },
    unavailable: null,
    revision: `rev-saved-${++savedRevision}`,
    needs_apply: false, legacy_bypass_ignored: 0,
  }));
});

afterEach(() => {
  cleanup();
  resolveDraftLeave("continue");
});

describe("代理草稿离开检查", () => {
  it.each(["port", "bypass", "password", "clear-password", "https-port", "https-password", "https-clear-password"])(
    "%s 的原始输入计入草稿，失败时保留，放弃才离开",
    async (field) => {
      const advanced = field.startsWith("https-");
      const config = advanced ? {
        ...ADVANCED_BASE, https: { ...ADVANCED_BASE.https, auth_enabled: true, username: "alice" },
      } : AUTHED;
      getMock.mockResolvedValue({
        config, has_password: true,
        advanced_has_password: { http: false, https: true, socks5: false },
        unavailable: null, revision: "rev-A", needs_apply: false, legacy_bypass_ignored: 0,
      });
      saveMock.mockRejectedValue(new Error("proxy_credential_revision_mismatch"));
      render(<SettingsNavigationHarness><SettingsProxy /></SettingsNavigationHarness>);
      const input = await screen.findByTestId(`settings-proxy-${field}`);
      if (field.endsWith("clear-password")) fireEvent.click(input);
      else fireEvent.change(input, { target: { value: field.endsWith("port") ? "" : "synthetic-value" } });
      fireEvent.click(screen.getByText("Leave editor"));
      expect(getDraftLeave()).not.toBeNull();
      await act(async () => resolveDraftLeave("save"));
      expect(screen.queryByText("Destination reached")).toBeNull();
      expect(input).toBeInTheDocument();
      fireEvent.click(screen.getByText("Leave editor"));
      await act(async () => resolveDraftLeave("discard"));
      expect(screen.getByText("Destination reached")).toBeVisible();
    },
  );
});

async function renderReady(
  config: AppProxyConfig = BASE,
  hasPassword: boolean | null = config.enabled && config.auth_enabled,
  unavailable: string | null = null,
  revision = "rev-A",
  needsApply = false,
  advancedHasPassword: AdvancedProxyPasswordPresence = ADVANCED_UNKNOWN,
) {
  getMock.mockResolvedValueOnce({
    config,
    has_password: hasPassword,
    advanced_has_password: advancedHasPassword,
    unavailable,
    revision,
    needs_apply: needsApply,
    legacy_bypass_ignored: 0,
  });
  const onBack = vi.fn();
  render(<SettingsProxy onBack={onBack} />);
  await screen.findByTestId(
    config.per_protocol ? "settings-proxy-advanced" : "settings-proxy-host",
  );
  return { onBack };
}

function clickSave() {
  fireEvent.click(screen.getByTestId("settings-proxy-save"));
}

describe("SettingsProxy — 加载与固定说明", () => {
  it("加载配置并回显字段 / 脱敏摘要,固定展示 Shell 隔离与回环直连说明", async () => {
    await renderReady();

    expect(screen.getByTestId("settings-proxy-host")).toHaveValue(
      "proxy.example",
    );
    expect(screen.getByTestId("settings-proxy-port")).toHaveValue(7890);
    expect(screen.getByTestId("settings-proxy-protocol")).toHaveValue("http");
    expect(screen.getByTestId("settings-proxy-enabled")).toBeChecked();
    expect(screen.getByTestId("settings-proxy-summary")).toHaveTextContent(
      "HTTP · proxy.example:7890",
    );
    // 固定说明不可关闭:Shell 不受影响,用户需自行 export。
    expect(
      screen.getByTestId("settings-proxy-shell-isolation"),
    ).toHaveTextContent(/Terminal/);
    expect(
      screen.getByTestId("settings-proxy-shell-isolation"),
    ).toHaveTextContent(/export/);
    expect(screen.getByTestId("settings-proxy-loopback")).toHaveTextContent(
      "127.0.0.1",
    );
    expect(screen.getByTestId("settings-proxy-loopback")).toHaveTextContent(
      "::1",
    );
  });

  it("读取失败显示错误态,固定说明仍在;重试成功后回到表单", async () => {
    getMock.mockRejectedValueOnce("proxy unavailable");
    render(<SettingsProxy onBack={() => {}} />);

    const error = await screen.findByTestId("settings-proxy-load-error");
    expect(error).toHaveTextContent("proxy unavailable");
    expect(
      screen.getByTestId("settings-proxy-shell-isolation"),
    ).toBeInTheDocument();
    expect(screen.queryByTestId("settings-proxy-host")).toBeNull();

    getMock.mockResolvedValueOnce({
      config: BASE,
      has_password: false,
      advanced_has_password: ADVANCED_UNKNOWN,
      unavailable: null,
      revision: "rev-retry",
      needs_apply: false, legacy_bypass_ignored: 0,
    });
    fireEvent.click(screen.getByTestId("settings-proxy-retry"));
    expect(await screen.findByTestId("settings-proxy-host")).toBeInTheDocument();
  });

  it("运行时不可用时仍展示可编辑草稿与警告,保存后即可修复", async () => {
    // 规格:代理故障不能锁住设置页,用户必须能修改后保存或关闭代理。
    await renderReady(BASE, false, "proxy.json is corrupt");
    expect(
      screen.getByTestId("settings-proxy-unavailable"),
    ).toHaveTextContent("proxy.json is corrupt");
    expect(screen.getByTestId("settings-proxy-host")).toBeInTheDocument();

    fireEvent.click(screen.getByTestId("settings-proxy-enabled"));
    clickSave();
    await waitFor(() => {
      expect(saveMock).toHaveBeenCalledWith(
        expect.objectContaining({ enabled: false }),
        null,
        false,
        "rev-A",
      );
    });
    await waitFor(() => {
      expect(
        screen.queryByTestId("settings-proxy-unavailable"),
      ).toBeNull();
    });
  });

  it("返回按钮回到 General(onBack)", async () => {
    const { onBack } = await renderReady();
    fireEvent.click(screen.getByTestId("settings-detail-back"));
    await waitFor(() => expect(onBack).toHaveBeenCalledTimes(1));
  });
});

describe("SettingsProxy — 校验", () => {
  it("协议切换后保存携带新协议", async () => {
    await renderReady();
    fireEvent.change(screen.getByTestId("settings-proxy-protocol"), {
      target: { value: "socks5" },
    });
    clickSave();
    await waitFor(() => {
      expect(saveMock).toHaveBeenCalledWith(
        expect.objectContaining({ protocol: "socks5" }),
        null,
        false,
        "rev-A",
      );
    });
    await waitFor(() => {
      expect(screen.getByTestId("settings-proxy-summary")).toHaveTextContent(
        "SOCKS5 · proxy.example:7890",
      );
    });
  });

  it("范围默认全部走代理，可单独让用量上报直连并恢复", async () => {
    await renderReady();
    expect(screen.getByTestId("settings-proxy-scope-usage")).toBeChecked();
    expect(screen.getByTestId("settings-proxy-scope-gateway")).toBeChecked();

    fireEvent.click(screen.getByTestId("settings-proxy-scope-usage"));
    expect(screen.getByTestId("settings-proxy-scope-usage")).not.toBeChecked();
    expect(screen.getByTestId("settings-proxy-scope-gateway")).toBeChecked();
    clickSave();
    await waitFor(() => {
      expect(saveMock).toHaveBeenCalledWith(
        expect.objectContaining({ direct_scopes: ["usage"] }),
        null,
        false,
        "rev-A",
      );
    });
    expect(await screen.findByTestId("settings-proxy-scope-summary")).toHaveTextContent(
      "1 个环节已设为直连",
    );

    fireEvent.click(screen.getByTestId("settings-proxy-scope-usage"));
    clickSave();
    await waitFor(() => {
      expect(saveMock).toHaveBeenLastCalledWith(
        expect.objectContaining({ direct_scopes: [] }),
        null,
        false,
        "rev-saved-1",
      );
    });
    await waitFor(() => {
      expect(screen.queryByTestId("settings-proxy-scope-summary")).toBeNull();
    });
  });

  it("en: direct-scope summary uses singular and plural forms", async () => {
    setTestLocale("en");
    await renderReady({ ...BASE, direct_scopes: ["usage", "gateway"] });
    expect(screen.getByTestId("settings-proxy-scope-summary")).toHaveTextContent(
      "2 scopes set to connect directly",
    );

    fireEvent.click(screen.getByTestId("settings-proxy-scope-usage"));
    clickSave();
    await waitFor(() => {
      expect(screen.getByTestId("settings-proxy-scope-summary")).toHaveTextContent(
        "1 scope set to connect directly",
      );
    });
    expect(screen.getByTestId("settings-proxy-scope-summary")).not.toHaveTextContent(
      "1 scopes",
    );
  });

  it("启用时代理主机必填,不触发保存", async () => {
    await renderReady();
    fireEvent.change(screen.getByTestId("settings-proxy-host"), {
      target: { value: "" },
    });
    clickSave();
    expect(await screen.findByTestId("settings-proxy-error")).toHaveTextContent(
      "主机",
    );
    expect(saveMock).not.toHaveBeenCalled();
  });

  it("启用时端口必须在 1-65535", async () => {
    await renderReady();
    fireEvent.change(screen.getByTestId("settings-proxy-port"), {
      target: { value: "70000" },
    });
    clickSave();
    expect(await screen.findByTestId("settings-proxy-error")).toHaveTextContent(
      "端口",
    );
    expect(saveMock).not.toHaveBeenCalled();

    fireEvent.change(screen.getByTestId("settings-proxy-port"), {
      target: { value: "0" },
    });
    clickSave();
    expect(await screen.findByTestId("settings-proxy-error")).toHaveTextContent(
      "端口",
    );
    expect(saveMock).not.toHaveBeenCalled();
  });

  it("主机不能包含协议 / 路径 / 用户信息", async () => {
    await renderReady();
    fireEvent.change(screen.getByTestId("settings-proxy-host"), {
      target: { value: "http://proxy.example" },
    });
    clickSave();
    expect(await screen.findByTestId("settings-proxy-error")).toHaveTextContent(
      "主机",
    );
    expect(saveMock).not.toHaveBeenCalled();
  });

  it("开启认证时用户名必填", async () => {
    await renderReady();
    fireEvent.click(screen.getByTestId("settings-proxy-auth-enabled"));
    clickSave();
    expect(await screen.findByTestId("settings-proxy-error")).toHaveTextContent(
      "用户名",
    );
    expect(saveMock).not.toHaveBeenCalled();
  });

  it("bypass 空条目不静默丢弃,保存被拒绝", async () => {
    await renderReady();
    fireEvent.change(screen.getByTestId("settings-proxy-bypass"), {
      target: { value: "a.example,,b.example" },
    });
    clickSave();
    expect(await screen.findByTestId("settings-proxy-error")).toHaveTextContent(
      "逗号",
    );
    expect(saveMock).not.toHaveBeenCalled();
  });

  it("bypass 合法输入 trim 后以数组发送", async () => {
    await renderReady();
    fireEvent.change(screen.getByTestId("settings-proxy-bypass"), {
      target: { value: " a.example , 10.0.0.0/8 , b.example " },
    });
    clickSave();
    await waitFor(() => {
      expect(saveMock).toHaveBeenCalledWith(
        expect.objectContaining({
          bypass: ["a.example", "10.0.0.0/8", "b.example"],
        }),
        null,
        false,
        "rev-A",
      );
    });
  });
});

describe("SettingsProxy — 高级分协议端点", () => {
  it("从当前单端点生成高级草稿，覆盖不完整时拒绝保存", async () => {
    await renderReady();
    fireEvent.click(screen.getByTestId("settings-proxy-per-protocol"));

    expect(screen.getByTestId("settings-proxy-http-enabled")).toBeChecked();
    expect(screen.getByTestId("settings-proxy-http-host")).toHaveValue("proxy.example");
    expect(screen.getByTestId("settings-proxy-https-enabled")).not.toBeChecked();
    expect(screen.getByTestId("settings-proxy-socks5-enabled")).not.toBeChecked();

    // 全部端点关闭时没有出口，必须拒绝保存。
    fireEvent.click(screen.getByTestId("settings-proxy-http-enabled"));
    clickSave();
    expect(await screen.findByTestId("settings-proxy-error")).toHaveTextContent(
      "至少需要",
    );
    expect(saveMock).not.toHaveBeenCalled();

    fireEvent.click(screen.getByTestId("settings-proxy-https-enabled"));
    fireEvent.change(screen.getByTestId("settings-proxy-https-host"), {
      target: { value: "secure.example" },
    });
    fireEvent.change(screen.getByTestId("settings-proxy-https-port"), {
      target: { value: "8443" },
    });
    // 仅 HTTPS 端点也可保存：HTTP 目标最后回退到 HTTPS 代理。
    clickSave();
    await waitFor(() => {
      expect(saveMock).toHaveBeenCalledWith(
        expect.objectContaining({
          per_protocol: true,
          http: expect.objectContaining({ enabled: false }),
          https: expect.objectContaining({
            enabled: true,
            host: "secure.example",
            port: 8443,
          }),
        }),
        null,
        false,
        "rev-A",
        {
          passwords: { http: null, https: null, socks5: null },
          clearPasswords: [],
        },
      );
    });
    expect(await screen.findByTestId("settings-proxy-summary")).toHaveTextContent(
      "HTTPS · secure.example:8443",
    );

    fireEvent.click(screen.getByTestId("settings-proxy-http-enabled"));
    clickSave();
    await waitFor(() => {
      expect(saveMock).toHaveBeenLastCalledWith(
        expect.objectContaining({
          per_protocol: true,
          http: expect.objectContaining({ enabled: true, host: "proxy.example" }),
          https: expect.objectContaining({ enabled: true }),
        }),
        null,
        false,
        "rev-saved-1",
        expect.any(Object),
      );
    });
    expect(await screen.findByTestId("settings-proxy-summary")).toHaveTextContent(
      "HTTP · proxy.example:7890 + HTTPS · secure.example:8443",
    );
  });

  it("切换高级模式保留尚未保存的单端点端口草稿", async () => {
    await renderReady();
    fireEvent.change(screen.getByTestId("settings-proxy-port"), {
      target: { value: "9090" },
    });
    fireEvent.click(screen.getByTestId("settings-proxy-per-protocol"));

    expect(screen.getByTestId("settings-proxy-http-port")).toHaveValue(9090);
    clickSave();
    await waitFor(() => {
      expect(saveMock).toHaveBeenCalledWith(
        expect.objectContaining({
          per_protocol: true,
          http: expect.objectContaining({ port: 9090 }),
        }),
        null,
        false,
        "rev-A",
        expect.any(Object),
      );
    });
  });

  it("高级端点分别保留或更新密码，秘密不进入配置或页面", async () => {
    const authed: AppProxyConfig = {
      ...ADVANCED_BASE,
      http: { ...ADVANCED_BASE.http, auth_enabled: true, username: "alice" },
      https: { ...ADVANCED_BASE.https, auth_enabled: true, username: "bob" },
    };
    await renderReady(authed, null, null, "rev-A", false, {
      http: true,
      https: false,
      socks5: null,
    });
    fireEvent.change(screen.getByTestId("settings-proxy-https-password"), {
      target: { value: "https-only-secret" },
    });
    clickSave();

    await waitFor(() => {
      expect(saveMock).toHaveBeenCalledWith(
        expect.objectContaining({ per_protocol: true }),
        null,
        false,
        "rev-A",
        {
          passwords: { http: null, https: "https-only-secret", socks5: null },
          clearPasswords: [],
        },
      );
    });
    const sent = saveMock.mock.calls[0]![0];
    expect(JSON.stringify(sent)).not.toContain("https-only-secret");
    expect(document.body.textContent).not.toContain("https-only-secret");
    await waitFor(() => {
      expect(screen.getByTestId("settings-proxy-https-password")).toHaveValue("");
    });
  });

  it("活跃高级端点不能清除密码，停用端点可显式清除", async () => {
    const authed: AppProxyConfig = {
      ...ADVANCED_BASE,
      http: { ...ADVANCED_BASE.http, auth_enabled: true, username: "alice" },
    };
    await renderReady(authed, null, null, "rev-A", false, {
      http: true,
      https: null,
      socks5: true,
    });
    fireEvent.click(screen.getByTestId("settings-proxy-http-clear-password"));
    clickSave();
    expect(await screen.findByTestId("settings-proxy-error")).toHaveTextContent("HTTP");
    expect(saveMock).not.toHaveBeenCalled();

    fireEvent.click(screen.getByTestId("settings-proxy-http-cancel-clear-password"));
    fireEvent.click(screen.getByTestId("settings-proxy-socks5-clear-password"));
    clickSave();
    await waitFor(() => {
      expect(saveMock).toHaveBeenCalledWith(
        expect.objectContaining({ per_protocol: true }),
        null,
        false,
        "rev-A",
        expect.objectContaining({ clearPasswords: ["socks5"] }),
      );
    });
  });
});

describe("SettingsProxy — 密码语义", () => {
  it("密码框 type=password / autoComplete=new-password", async () => {
    await renderReady(AUTHED);
    const input = screen.getByTestId("settings-proxy-password");
    expect(input).toHaveAttribute("type", "password");
    expect(input).toHaveAttribute("autocomplete", "new-password");
  });

  it("留空保存 = 保留旧密码(password null / clear_password false)", async () => {
    await renderReady(AUTHED);
    clickSave();
    await waitFor(() => {
      expect(saveMock).toHaveBeenCalledWith(
        expect.objectContaining({ auth_enabled: true, username: "alice" }),
        null,
        false,
        "rev-A",
      );
    });
  });

  it("关闭代理但保留认证时,重新启用后留空密码仍可保存", async () => {
    // 回归:has_password 曾由 enabled && auth_enabled 推断,关闭态加载会
    // 误判为「没有密码」,重新启用后被前端密码必填挡住(而 Rust Keep 会接受)。
    await renderReady(
      { ...BASE, enabled: false, auth_enabled: true, username: "alice" },
      true,
    );
    fireEvent.click(screen.getByTestId("settings-proxy-enabled"));
    clickSave();
    await waitFor(() => {
      expect(saveMock).toHaveBeenCalledWith(
        expect.objectContaining({ enabled: true, auth_enabled: true }),
        null,
        false,
        "rev-A",
      );
    });
    expect(screen.queryByTestId("settings-proxy-error")).toBeNull();
  });

  it("密码存在性未知(读取失败)时不误拒,留空交给 Rust 判定", async () => {
    await renderReady(AUTHED, null);
    clickSave();
    await waitFor(() => {
      expect(saveMock).toHaveBeenCalledWith(
        expect.objectContaining({ auth_enabled: true, username: "alice" }),
        null,
        false,
        "rev-A",
      );
    });
  });

  it("输入新密码后保存一次,成功后输入框清空", async () => {
    await renderReady(AUTHED);
    fireEvent.change(screen.getByTestId("settings-proxy-password"), {
      target: { value: "s3cret" },
    });
    clickSave();
    await waitFor(() => {
      expect(saveMock).toHaveBeenCalledWith(
        expect.objectContaining({ auth_enabled: true }),
        "s3cret",
        false,
        "rev-A",
      );
    });
    await waitFor(() => {
      expect(screen.getByTestId("settings-proxy-password")).toHaveValue("");
    });
  });

  it("首次开启认证且没有已保存密码时必须填写密码", async () => {
    await renderReady({ ...BASE, enabled: false, auth_enabled: false });
    fireEvent.click(screen.getByTestId("settings-proxy-enabled"));
    fireEvent.click(screen.getByTestId("settings-proxy-auth-enabled"));
    fireEvent.change(screen.getByTestId("settings-proxy-username"), {
      target: { value: "alice" },
    });
    clickSave();
    expect(await screen.findByTestId("settings-proxy-error")).toHaveTextContent(
      "密码",
    );
    expect(saveMock).not.toHaveBeenCalled();
  });

  it("清除密码发送 clear_password=true,且 UI 不保留密码值", async () => {
    // 代理关闭时允许 clear_password(启用且认证开启时 Rust 会拒绝)。
    await renderReady(
      { ...DISABLED, auth_enabled: true, username: "alice" },
      true,
    );
    fireEvent.change(screen.getByTestId("settings-proxy-password"), {
      target: { value: "old-password" },
    });
    fireEvent.click(screen.getByTestId("settings-proxy-clear-password"));
    expect(screen.getByTestId("settings-proxy-password")).toHaveValue("");
    clickSave();
    await waitFor(() => {
      expect(saveMock).toHaveBeenCalledWith(
        expect.objectContaining({ enabled: false }),
        null,
        true,
        "rev-A",
      );
    });
  });

  it("代理启用且认证开启时拒绝清除密码(Rust 同样会拒绝)", async () => {
    await renderReady(AUTHED);
    fireEvent.click(screen.getByTestId("settings-proxy-clear-password"));
    clickSave();
    expect(await screen.findByTestId("settings-proxy-error")).toHaveTextContent(
      "清除密码",
    );
    expect(saveMock).not.toHaveBeenCalled();
  });

  it("没有已保存密码时清除按钮禁用", async () => {
    await renderReady(AUTHED, false);
    expect(screen.getByTestId("settings-proxy-clear-password")).toBeDisabled();
  });

  it("点清除后出现取消控件,取消恢复清除按钮且不改密码状态", async () => {
    await renderReady(AUTHED, true);
    const clearButton = screen.getByTestId("settings-proxy-clear-password");
    expect(clearButton).not.toBeDisabled();

    fireEvent.click(clearButton);
    expect(clearButton).toBeDisabled();
    expect(screen.getByTestId("settings-proxy-notice")).toHaveTextContent(
      "清除",
    );
    const cancel = screen.getByTestId(
      "settings-proxy-cancel-clear-password",
    );
    expect(cancel).toHaveTextContent("取消清除");

    fireEvent.click(cancel);
    expect(
      screen.queryByTestId("settings-proxy-cancel-clear-password"),
    ).toBeNull();
    expect(screen.getByTestId("settings-proxy-clear-password")).not.toBeDisabled();
    // 取消也清掉「保存后将清除」提示,不留下误导状态。
    expect(screen.queryByTestId("settings-proxy-notice")).toBeNull();
    expect(saveMock).not.toHaveBeenCalled();
  });

  it("密码存在性未知时占位提示交给应用判断", async () => {
    await renderReady(AUTHED, null);
    expect(screen.getByTestId("settings-proxy-password")).toHaveAttribute(
      "placeholder",
      "留空则由应用判断是否需要密码",
    );
  });
});

describe("SettingsProxy — 保存结果", () => {
  it("保存成功显示脱敏摘要且绝不显示密码", async () => {
    saveMock.mockResolvedValueOnce({
      config: {
        ...BASE,
        enabled: true, protocol: "https", host: "secure.example", port: 8443,
        auth_enabled: true, username: "alice", bypass: [], direct_scopes: [],
      },
      has_password: true, advanced_has_password: ADVANCED_UNKNOWN, unavailable: null, revision: "rev-secure", needs_apply: false, legacy_bypass_ignored: 0,
    });
    await renderReady(AUTHED);
    fireEvent.change(screen.getByTestId("settings-proxy-password"), {
      target: { value: "topsecret" },
    });
    fireEvent.change(screen.getByTestId("settings-proxy-protocol"), {
      target: { value: "https" },
    });
    fireEvent.change(screen.getByTestId("settings-proxy-host"), {
      target: { value: "secure.example" },
    });
    fireEvent.change(screen.getByTestId("settings-proxy-port"), {
      target: { value: "8443" },
    });
    clickSave();
    const summary = await screen.findByTestId("settings-proxy-summary");
    await waitFor(() => {
      expect(summary).toHaveTextContent("HTTPS · secure.example:8443");
    });
    expect(summary.textContent).not.toContain("topsecret");
    // 认证状态是摘要的一部分,但密码不会出现在任何 UI 文本里。
    expect(summary).toHaveTextContent("认证");
    expect(document.body.textContent).not.toContain("topsecret");
    // textContent 看不到 <input value>,逐个检查输入框值(密码框保存后
    // 已被清空;任何输入框残留密码都算泄露)。
    for (const input of Array.from(document.querySelectorAll("input"))) {
      expect((input as HTMLInputElement).value).not.toContain("topsecret");
    }
  });

  it("保存失败保留草稿并显示 Rust 错误", async () => {
    saveMock.mockRejectedValueOnce(
      "proxy reqwest 0.12 preflight failed: invalid proxy",
    );
    await renderReady();
    fireEvent.change(screen.getByTestId("settings-proxy-host"), {
      target: { value: "draft.example" },
    });
    clickSave();
    expect(await screen.findByTestId("settings-proxy-error")).toHaveTextContent(
      "preflight failed",
    );
    expect(screen.getByTestId("settings-proxy-host")).toHaveValue(
      "draft.example",
    );
  });

  it("关闭代理时允许保存不完整草稿(host 空 / port 0)", async () => {
    await renderReady();
    fireEvent.click(screen.getByTestId("settings-proxy-enabled"));
    fireEvent.change(screen.getByTestId("settings-proxy-host"), {
      target: { value: "" },
    });
    fireEvent.change(screen.getByTestId("settings-proxy-port"), {
      target: { value: "0" },
    });
    clickSave();
    await waitFor(() => {
      expect(saveMock).toHaveBeenCalledWith(
        expect.objectContaining({ enabled: false, host: "", port: 0 }),
        null,
        false,
        "rev-A",
      );
    });
    await waitFor(() => {
      expect(screen.getByTestId("settings-proxy-summary")).toHaveTextContent(
        "已关闭",
      );
    });
  });
});

describe("SettingsProxy — 摘要只反映已保存配置", () => {
  it("未保存的草稿不会被标成「当前」,保存成功后才更新摘要", async () => {
    await renderReady({ ...BASE, host: "old.example", port: 7890 });

    fireEvent.change(screen.getByTestId("settings-proxy-host"), {
      target: { value: "new.example" },
    });
    const summary = screen.getByTestId("settings-proxy-summary");
    // 草稿已变但尚未保存:摘要仍必须是已应用的 old.example。
    expect(screen.getByTestId("settings-proxy-host")).toHaveValue("new.example");
    expect(summary).toHaveTextContent("old.example");
    expect(summary).not.toHaveTextContent("new.example");

    clickSave();
    await waitFor(() => {
      expect(screen.getByTestId("settings-proxy-summary")).toHaveTextContent(
        "HTTP · new.example:7890",
      );
    });
  });

  it("保存失败后失败的草稿不会被标成「当前」", async () => {
    saveMock.mockRejectedValueOnce("preflight failed");
    await renderReady({ ...BASE, host: "old.example", port: 7890 });

    fireEvent.change(screen.getByTestId("settings-proxy-host"), {
      target: { value: "new.example" },
    });
    clickSave();
    await screen.findByTestId("settings-proxy-error");

    const summary = screen.getByTestId("settings-proxy-summary");
    expect(summary).toHaveTextContent("old.example");
    expect(summary).not.toHaveTextContent("new.example");
    expect(summary).toHaveTextContent("上次加载");
    expect(summary).not.toHaveTextContent("当前");
    fireEvent.change(screen.getByTestId("settings-proxy-host"), { target: { value: "edited-after-error.example" } });
    expect(summary).not.toHaveTextContent("当前");
  });
});

describe("SettingsProxy — 来源版本与待应用状态", () => {
  it("save沿用加载版本并直接采用Set新快照，连续保存使用新版本", async () => {
    await renderReady(AUTHED, true, null, "rev-A");
    const response: ProxyConfigSnapshot = {
      config: { ...AUTHED, host: "saved-B.example" }, has_password: null,
      advanced_has_password: ADVANCED_UNKNOWN,
      unavailable: null, revision: "rev-B", needs_apply: false, legacy_bypass_ignored: 0,
    };
    saveMock.mockResolvedValueOnce(response);
    clickSave();
    await waitFor(() => expect(screen.getByTestId("settings-proxy-host")).toHaveValue("saved-B.example"));
    expect(saveMock).toHaveBeenNthCalledWith(1, AUTHED, null, false, "rev-A");
    expect(getMock).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId("settings-proxy-password")).toHaveAttribute("placeholder", "留空则由应用判断是否需要密码");
    clickSave();
    await waitFor(() => expect(saveMock).toHaveBeenNthCalledWith(2, response.config, null, false, "rev-B"));
  });

  it("磁盘B待应用明确标示，保存可将该版本应用于本进程", async () => {
    await renderReady({ ...BASE, host: "disk-B.example" }, false, null, "rev-B", true);
    expect(screen.getByTestId("settings-proxy-needs-apply")).toBeVisible();
    expect(screen.getByTestId("settings-proxy-summary")).toHaveTextContent("待应用");
    expect(screen.getByTestId("settings-proxy-summary")).not.toHaveTextContent("当前");
    clickSave();
    await waitFor(() => expect(screen.queryByTestId("settings-proxy-needs-apply")).toBeNull());
    expect(screen.getByTestId("settings-proxy-summary")).toHaveTextContent("当前");
    expect(saveMock).toHaveBeenCalledWith(expect.objectContaining({ host: "disk-B.example" }), null, false, "rev-B");
  });

  it("旧来源Keep被拒后保留草稿，不冒充成功，可重载新来源", async () => {
    await renderReady(AUTHED, true, null, "rev-A");
    saveMock.mockRejectedValueOnce("proxy_credential_revision_mismatch");
    fireEvent.change(screen.getByTestId("settings-proxy-host"), { target: { value: "draft-A.example" } });
    clickSave();
    expect(await screen.findByTestId("settings-proxy-error")).toHaveTextContent("配置已更新");
    expect(screen.getByTestId("settings-proxy-host")).toHaveValue("draft-A.example");
    expect(screen.queryByTestId("settings-proxy-notice")).toBeNull();
    getMock.mockResolvedValueOnce({ config: { ...AUTHED, host: "disk-B.example" }, has_password: true,
      advanced_has_password: ADVANCED_UNKNOWN,
      unavailable: null, revision: "rev-B", needs_apply: true, legacy_bypass_ignored: 0 });
    fireEvent.click(screen.getByTestId("settings-proxy-reload"));
    expect(getDraftLeave()).not.toBeNull();
    await act(async () => resolveDraftLeave("discard"));
    await waitFor(() => expect(screen.getByTestId("settings-proxy-host")).toHaveValue("disk-B.example"));
    clickSave();
    await waitFor(() => expect(saveMock).toHaveBeenLastCalledWith(expect.objectContaining({ host: "disk-B.example" }), null, false, "rev-B"));
  });
});

it("disabled Keep采用后端未知密码存在性，随后仍可启用或显式修复", async () => {
  await renderReady(AUTHED, true);
  saveMock.mockResolvedValueOnce({ config: { ...AUTHED, enabled: false }, has_password: null,
    advanced_has_password: ADVANCED_UNKNOWN,
    unavailable: null, revision: "rev-disabled", needs_apply: false, legacy_bypass_ignored: 0 });
  fireEvent.click(screen.getByTestId("settings-proxy-enabled"));
  clickSave();
  await waitFor(() => expect(screen.getByTestId("settings-proxy-password")).toHaveAttribute("placeholder", "留空则由应用判断是否需要密码"));
  expect(screen.getByTestId("settings-proxy-clear-password")).not.toBeDisabled();
  fireEvent.click(screen.getByTestId("settings-proxy-enabled"));
  clickSave();
  await waitFor(() => expect(saveMock).toHaveBeenLastCalledWith(expect.objectContaining({ enabled: true }), null, false, "rev-disabled"));
});

it("unknown metadata与待应用/不可用状态仍允许关闭代理", async () => {
  await renderReady(AUTHED, null, "proxy unavailable", "rev-repair", true);
  fireEvent.click(screen.getByTestId("settings-proxy-enabled"));
  clickSave();
  await waitFor(() => expect(saveMock).toHaveBeenCalledWith(expect.objectContaining({ enabled: false }), null, false, "rev-repair"));
});

it("en: pending与stale来源提示可读，可明确重载", async () => {
  setTestLocale("en");
  await renderReady(AUTHED, true, null, "rev-A", true);
  expect(screen.getByTestId("settings-proxy-summary")).toHaveTextContent("Not applied");
  expect(screen.getByTestId("settings-proxy-needs-apply")).toHaveTextContent("not yet applied");
  saveMock.mockRejectedValueOnce("proxy_credential_revision_mismatch");
  clickSave();
  expect(await screen.findByTestId("settings-proxy-error")).toHaveTextContent("configuration has changed");
  expect(screen.getByTestId("settings-proxy-reload")).toHaveTextContent("Reload configuration");
  expect(screen.getByTestId("settings-proxy-summary")).toHaveTextContent("Last loaded");
  expect(screen.getByTestId("settings-proxy-summary")).not.toHaveTextContent("Current");
});

it("显式新密码修复stale来源，保存后不进持久化或页面文本", async () => {
  await renderReady(AUTHED, true, null, "rev-A");
  saveMock.mockRejectedValueOnce("proxy_credential_revision_mismatch");
  clickSave();
  await screen.findByTestId("settings-proxy-reload");
  fireEvent.change(screen.getByTestId("settings-proxy-password"), { target: { value: "fresh-repair-secret" } });
  clickSave();
  await screen.findByTestId("settings-proxy-notice");
  expect(saveMock).toHaveBeenLastCalledWith(AUTHED, "fresh-repair-secret", false, "rev-A");
  expect(screen.getByTestId("settings-proxy-password")).toHaveValue("");
  expect(screen.getByTestId("settings-proxy-summary")).toHaveTextContent("当前");
  expect(document.body.textContent).not.toContain("fresh-repair-secret");
  expect(JSON.stringify(localStorage)).not.toContain("fresh-repair-secret");
  expect(JSON.stringify(sessionStorage)).not.toContain("fresh-repair-secret");
});
