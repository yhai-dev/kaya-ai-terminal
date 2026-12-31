// 应用级网络代理(2026-10-29 Task 5)黄金路径。
//
// 覆盖:
// - General 摘要行 → 下钻详情(HTTP / HTTPS / SOCKS5 保存 + 脱敏摘要);
// - 密码只作为 proxy_config_set 的一次性入参,成功后输入框清空;
// - localStorage / sessionStorage 都不含密码值或 proxy_password;
// - reload 后 proxy_config_get 返回已保存的非敏感配置;
// - 开启代理前后,Terminal 的按键与 write_to_shell payload 逐字一致
//   (Shell 完全不受应用代理设置影响)。
import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

const PASSWORD = "s3cret-e2e-password";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  await page.addInitScript(() => {
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: {
            provider: "openai-compatible",
            baseUrl: "https://api.deepseek.com/v1",
            apiKey: "sk-test",
            model: "deepseek-v4-flash",
            reasoningModel: "deepseek-reasoner",
            thinking: false,
            maxContextMessages: 50,
          },
          shell: {
            sessionId: "e2e-session",
            shell: "/bin/zsh",
            cwd: "~/.kaya",
          },
        },
        version: 16,
      }),
    );
  });
});

async function openProxyDetail(page: Page) {
  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-proxy").click();
  await expect(page.getByTestId("settings-proxy-enabled")).toBeVisible();
}

async function saveProxy(
  page: Page,
  opts: {
    protocol?: "http" | "https" | "socks5";
    host: string;
    port: string;
    auth?: boolean;
    username?: string;
    password?: string;
  },
) {
  const enabled = page.getByTestId("settings-proxy-enabled");
  if (!(await enabled.isChecked())) await enabled.check();
  if (opts.protocol) {
    await page.getByTestId("settings-proxy-protocol").selectOption(opts.protocol);
  }
  await page.getByTestId("settings-proxy-host").fill(opts.host);
  await page.getByTestId("settings-proxy-port").fill(opts.port);
  if (opts.auth) {
    const auth = page.getByTestId("settings-proxy-auth-enabled");
    if (!(await auth.isChecked())) await auth.check();
    await page.getByTestId("settings-proxy-username").fill(opts.username ?? "");
    await page.getByTestId("settings-proxy-password").fill(opts.password ?? "");
  }
  await page.getByTestId("settings-proxy-save").click();
  await expect(page.getByTestId("settings-proxy-notice")).toBeVisible();
}

async function proxySetCalls(page: Page) {
  return page.evaluate(() =>
    window.__YH_E2E__.getInvokeLog().filter((c) => c.cmd === "proxy_config_set"),
  );
}

async function terminalWriteData(page: Page): Promise<string> {
  const log = await page.evaluate(() => window.__YH_E2E__.getInvokeLog());
  return log
    .filter((c) => c.cmd === "write_to_shell")
    .map(
      (c) =>
        (c.args as { args: { data?: string } }).args.data ?? "",
    )
    .join("");
}

test("saves HTTP / HTTPS / SOCKS5 with a sanitized summary and no password leakage", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page);

  await openProxyDetail(page);
  // 固定说明常驻:Terminal / Shell 不受影响,需自行 export。
  await expect(page.getByTestId("settings-proxy-shell-isolation")).toContainText(
    "Terminal",
  );
  await expect(page.getByTestId("settings-proxy-loopback")).toContainText(
    "127.0.0.1",
  );

  await saveProxy(page, { protocol: "http", host: "proxy.example", port: "7890" });
  await expect(page.getByTestId("settings-proxy-summary")).toContainText(
    "HTTP · proxy.example:7890",
  );

  await saveProxy(page, {
    protocol: "https",
    host: "secure.example",
    port: "8443",
  });
  await expect(page.getByTestId("settings-proxy-summary")).toContainText(
    "HTTPS · secure.example:8443",
  );

  await saveProxy(page, {
    protocol: "socks5",
    host: "socks.example",
    port: "1080",
  });
  await expect(page.getByTestId("settings-proxy-summary")).toContainText(
    "SOCKS5 · socks.example:1080",
  );

  // 认证:密码只经 proxy_config_set 一次性入参,保存成功后输入框清空。
  await saveProxy(page, {
    host: "socks.example",
    port: "1080",
    auth: true,
    username: "alice",
    password: PASSWORD,
  });
  await expect(page.getByTestId("settings-proxy-summary")).toContainText(
    "认证:开",
  );
  await expect(page.getByTestId("settings-proxy-password")).toHaveValue("");

  const calls = await proxySetCalls(page);
  expect(calls.length).toBe(4);
  const last = calls[3]!.args as {
    args: {
      config: { protocol: string; host: string; port: number; auth_enabled: boolean };
      password: string | null;
      clear_password: boolean;
      expected_revision: string;
    };
  };
  expect(last.args.config).toMatchObject({
    protocol: "socks5",
    host: "socks.example",
    port: 1080,
    auth_enabled: true,
  });
  expect(last.args.password).toBe(PASSWORD);
  expect(last.args.clear_password).toBe(false);
  const revisions = calls.map((call) => (call.args as { args: { expected_revision: string } }).args.expected_revision);
  expect(revisions.every((revision) => typeof revision === "string" && revision.length > 0)).toBe(true);
  expect(new Set(revisions).size).toBe(4);

  // 公开配置 / 持久化都不得包含密码或 `proxy_password`。
  const storage = await page.evaluate(() => ({
    local: JSON.stringify(localStorage),
    session: JSON.stringify(sessionStorage),
  }));
  expect(storage.local).not.toContain(PASSWORD);
  expect(storage.local).not.toContain("proxy_password");
  expect(storage.session).not.toContain(PASSWORD);
  expect(storage.session).not.toContain("proxy_password");
  // 页面文本同样不回显密码。
  await expect(page.locator("body")).not.toContainText(PASSWORD);
});

test("reload: proxy_config_get returns the saved config and the summary persists", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page);
  await openProxyDetail(page);
  await saveProxy(page, {
    protocol: "http",
    host: "reload.example",
    port: "8888",
  });
  await expect(page.getByTestId("settings-proxy-summary")).toContainText(
    "HTTP · reload.example:8888",
  );

  await page.reload();
  await waitForBoot(page);

  await page.getByRole("button", { name: "设置" }).click();
  await page.getByTestId("settings-nav-proxy").click();
  await expect(page.getByTestId("settings-proxy-summary")).toContainText(
    "HTTP · reload.example:8888",
  );

  await expect(page.getByTestId("settings-proxy-host")).toHaveValue(
    "reload.example",
  );
  await expect(page.getByTestId("settings-proxy-port")).toHaveValue("8888");
  await expect(page.getByTestId("settings-proxy-protocol")).toHaveValue("http");
});

test("scope selection keeps gateway proxied while usage reporting is direct across reload", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page);
  await openProxyDetail(page);
  await saveProxy(page, { host: "proxy.example", port: "7890" });

  await expect(page.getByTestId("settings-proxy-scope-usage")).toBeChecked();
  await page.getByTestId("settings-proxy-scope-usage").uncheck();
  await page.getByTestId("settings-proxy-save").click();
  await expect(page.getByTestId("settings-proxy-scope-summary")).toContainText("1 个环节");
  await expect(page.getByTestId("settings-proxy-scope-gateway")).toBeChecked();

  const calls = await proxySetCalls(page);
  const last = calls.at(-1)!.args as { args: { config: { direct_scopes: string[] } } };
  expect(last.args.config.direct_scopes).toEqual(["usage"]);

  await page.reload();
  await waitForBoot(page);
  await openProxyDetail(page);
  await expect(page.getByTestId("settings-proxy-scope-usage")).not.toBeChecked();
  await expect(page.getByTestId("settings-proxy-scope-gateway")).toBeChecked();
  await expect(page.getByTestId("settings-proxy-scope-summary")).toContainText("1 个环节");
});

test("advanced mode saves three endpoints with independent credentials across reload", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page);
  await openProxyDetail(page);
  await page.getByTestId("settings-proxy-enabled").check();
  await page.getByTestId("settings-proxy-per-protocol").check();

  await page.getByTestId("settings-proxy-http-host").fill("http.example");
  await page.getByTestId("settings-proxy-http-port").fill("8080");
  await page.getByTestId("settings-proxy-http-auth-enabled").check();
  await page.getByTestId("settings-proxy-http-username").fill("alice");
  await page.getByTestId("settings-proxy-http-password").fill("http-e2e-secret");

  await page.getByTestId("settings-proxy-https-enabled").check();
  await page.getByTestId("settings-proxy-https-host").fill("https.example");
  await page.getByTestId("settings-proxy-https-port").fill("8443");
  await page.getByTestId("settings-proxy-https-auth-enabled").check();
  await page.getByTestId("settings-proxy-https-username").fill("bob");
  await page.getByTestId("settings-proxy-https-password").fill("https-e2e-secret");

  await page.getByTestId("settings-proxy-socks5-enabled").check();
  await page.getByTestId("settings-proxy-socks5-host").fill("socks.example");
  await page.getByTestId("settings-proxy-socks5-port").fill("1080");
  await page.getByTestId("settings-proxy-save").click();
  await expect(page.getByTestId("settings-proxy-notice")).toContainText("已保存并应用");
  const summary = page.getByTestId("settings-proxy-summary");
  await expect(summary).toContainText("HTTP · http.example:8080");
  await expect(summary).toContainText("HTTPS · https.example:8443");
  await expect(summary).toContainText("SOCKS5 · socks.example:1080");

  const calls = await proxySetCalls(page);
  const last = calls.at(-1)!.args as {
    args: {
      config: {
        per_protocol: boolean;
        http: { host: string; auth_enabled: boolean };
        https: { host: string; auth_enabled: boolean };
        socks5: { host: string };
      };
      password: string | null;
      advanced_passwords: Record<string, string | null>;
    };
  };
  expect(last.args.config).toMatchObject({
    per_protocol: true,
    http: { host: "http.example", auth_enabled: true },
    https: { host: "https.example", auth_enabled: true },
    socks5: { host: "socks.example" },
  });
  expect(last.args.password).toBeNull();
  expect(last.args.advanced_passwords).toEqual({
    http: "http-e2e-secret",
    https: "https-e2e-secret",
    socks5: null,
  });
  const storage = await page.evaluate(() => ({
    local: JSON.stringify(localStorage),
    session: JSON.stringify(sessionStorage),
  }));
  for (const secret of ["http-e2e-secret", "https-e2e-secret"]) {
    expect(storage.local).not.toContain(secret);
    expect(storage.session).not.toContain(secret);
    await expect(page.locator("body")).not.toContainText(secret);
  }

  await page.reload();
  await waitForBoot(page);
  await openProxyDetail(page);
  await expect(page.getByTestId("settings-proxy-per-protocol")).toBeChecked();
  await expect(page.getByTestId("settings-proxy-http-host")).toHaveValue("http.example");
  await expect(page.getByTestId("settings-proxy-https-host")).toHaveValue("https.example");
  await expect(page.getByTestId("settings-proxy-socks5-host")).toHaveValue("socks.example");
  await expect(page.getByTestId("settings-proxy-http-password")).toHaveValue("");
  await expect(page.getByTestId("settings-proxy-https-password")).toHaveValue("");
});

test("terminal write_to_shell payload is unchanged after enabling the proxy", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page);

  const typeCommand = async () => {
    await page.locator(".terminal-body").click();
    await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
    await page.keyboard.type("echo before");
    await page.keyboard.press("Enter");
    await page.waitForTimeout(200);
    return terminalWriteData(page);
  };

  const before = await typeCommand();
  expect(before).toContain("echo before");

  await openProxyDetail(page);
  await saveProxy(page, { protocol: "http", host: "proxy.example", port: "7890" });
  await expect(page.getByTestId("settings-proxy-summary")).toContainText(
    "HTTP · proxy.example:7890",
  );

  // 关闭设置弹窗(Settings 常驻挂载,open=false 后返回 null)。
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("settings-proxy-enabled")).toHaveCount(0);

  const after = await typeCommand();
  expect(after).toBe(before);
});

test("a changed disk revision rejects old Keep, reloads pending B, then applies B", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page);
  await openProxyDetail(page);
  await saveProxy(page, { host: "proxy-A.example", port: "7890", auth: true, username: "alice", password: PASSWORD });
  await page.evaluate(() => window.__YH_E2E__.setProxyDiskSnapshot({
    config: { enabled: true, protocol: "https", host: "proxy-B.example", port: 8443,
      auth_enabled: true, username: "bob", bypass: [], direct_scopes: [], per_protocol: false,
      http: { enabled: false, host: "", port: 8080, auth_enabled: false, username: "" },
      https: { enabled: false, host: "", port: 8080, auth_enabled: false, username: "" },
      socks5: { enabled: false, host: "", port: 8080, auth_enabled: false, username: "" } },
    has_password: true, revision: "other-instance-rev-B",
  }));
  // 本页仍持旧 A 来源，留空 Keep 必须被拒，不能显示成功或声称 A 已应用。
  await page.getByTestId("settings-proxy-save").click();
  await expect(page.getByTestId("settings-proxy-error")).toContainText("配置已更新");
  await expect(page.getByTestId("settings-proxy-host")).toHaveValue("proxy-A.example");
  await expect(page.getByTestId("settings-proxy-notice")).toHaveCount(0);
  await expect(page.getByTestId("settings-proxy-summary")).toContainText("上次加载");
  await page.getByTestId("settings-proxy-reload").click();
  await expect(page.getByTestId("settings-proxy-host")).toHaveValue("proxy-B.example");
  await expect(page.getByTestId("settings-proxy-needs-apply")).toBeVisible();
  await expect(page.getByTestId("settings-proxy-summary")).toContainText("待应用");
  await expect(page.getByTestId("settings-proxy-summary")).not.toContainText("当前");
  await page.getByTestId("settings-proxy-save").click();
  await expect(page.getByTestId("settings-proxy-notice")).toContainText("已保存并应用");
  await expect(page.getByTestId("settings-proxy-needs-apply")).toHaveCount(0);
  await expect(page.getByTestId("settings-proxy-summary")).toContainText("当前:HTTPS · proxy-B.example:8443");
  const calls = await proxySetCalls(page);
  expect(calls).toHaveLength(3);
  expect((calls[1]!.args as { args: { expected_revision: string } }).args.expected_revision).not.toBe("other-instance-rev-B");
  expect((calls[2]!.args as { args: { expected_revision: string } }).args.expected_revision).toBe("other-instance-rev-B");
});
