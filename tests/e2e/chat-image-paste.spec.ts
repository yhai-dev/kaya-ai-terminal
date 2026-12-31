// E2E for chat 粘贴图片(2026-10-02,P1,spec
// docs/superpowers/specs/2026-10-02-chat-image-paste-design.md §2.3):
// - 粘贴 1 张图 → chip + 「N 张图片将发送给 <模型>」提示条(yes 态)
//   → 发送 → llm_chat wire 顶层 args.images(data_base64 无 data: 前缀)
// - 图文同发:user_text 与 images 同时上 wire
// - 不支持看图的模型(deepseek-v4-pro,LiteLLM 快照 false):提示条变警告 + 发送硬阻断
//   (按钮 disabled + Enter 不发送,toast 明示,图片保留)
// - 能力未知(unknown)模型:提示条「未确认」+ warning 样式,但不阻断发送
// - 一次粘贴 5 张:第 5 张超 MAX_IMAGES_PER_MESSAGE(4)被拒,toast 明示
// - 发送后 reload:persist 剥离 images 只留 imageCount,消息保留、图片
//   位置渲染「[N 张图片 · 已随会话清除]」占位(图片不跨会话存活)
//
// 粘贴注入:page.evaluate 构造 File(1×1 PNG base64 → bytes)+ DataTransfer
// + ClipboardEvent("paste") 派发到 composer textarea —— Playwright chromium
// 的 createImageBitmap/canvas 是真实管线,图片走真解码 + 重编码。
//
// 时序纪律:全部用 expect.poll / waitForFunction / 自动重试断言等落定,
// 不写绝对墙钟(AGENTS.md 三反模式);本 spec 改过时序相关链路,跑法
// 必须包含 `npm run test:e2e:throttled -- chat-image-paste`。

import { test, expect, type Page } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

// 1×1 PNG(透明像素)。canvas 重编码对含透明通道的 png 源保持 image/png
// 输出(见 imagePaste.ts canvasReencode 的 alpha 扫描),wire mime 断言
// 仍按白名单口径写,不锁死单一值。
const PNG_1PX_B64 =
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

/** 向 composer textarea 派发一次携带 count 个图片文件的 paste 事件。 */
async function pasteImages(page: Page, count: number): Promise<void> {
  // 先等 composer 挂载:「○ 就绪」只证明 boot 完成,Chat 面板可能晚一拍
  // 渲染(直接 page.evaluate querySelector 曾在这个窗口拿到 null)。
  await page.getByTestId("composer-input").waitFor({ state: "attached" });
  await page.evaluate(
    ({ b64, n }) => {
      const bytes = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
      const dt = new DataTransfer();
      for (let i = 0; i < n; i++) {
        dt.items.add(
          new File([bytes], `pasted-${i}.png`, { type: "image/png" }),
        );
      }
      const ev = new ClipboardEvent("paste", {
        clipboardData: dt,
        bubbles: true,
        cancelable: true,
      });
      const el = document.querySelector('[data-testid="composer-input"]');
      if (!el) throw new Error("composer-input not found");
      el.dispatchEvent(ev);
    },
    { b64: PNG_1PX_B64, n: count },
  );
}

/** llm_chat wire payload 内层(args.args)的图片相关子集。 */
type LlmChatInnerArgs = {
  user_text?: string;
  images?: Array<{ mime: string; data_base64: string }>;
};

async function llmChatCallCount(page: Page): Promise<number> {
  return page.evaluate(() => window.__YH_E2E__.getLlmChatCalls().length);
}

async function lastLlmChatArgs(page: Page): Promise<LlmChatInnerArgs> {
  const calls = await page.evaluate(() => window.__YH_E2E__.getLlmChatCalls());
  const last = calls[calls.length - 1];
  if (!last) throw new Error("no llm_chat call recorded");
  return (last.args as { args: LlmChatInnerArgs }).args;
}

/** 直写 store 切 BYOK 模型(imageCapability 读 s.llm.model,实时重算)。 */
async function setByokModel(page: Page, model: string): Promise<void> {
  await page.evaluate((m) => {
    const store = (
      window as unknown as {
        __zustandStore__: {
          getState: () => { setLLMConfig: (patch: { model: string }) => void };
        };
      }
    ).__zustandStore__;
    store.getState().setLLMConfig({ model: m });
  }, model);
}

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // 种子形态参照 chat-session.spec.ts:12-70(含 reload 不覆盖守卫 ——
  // 持久化用例需要 reload 后读到测试期间写入的 messages)。
  // 与 chat.spec.ts 的差异:model 预置 gpt-4o(看图能力 yes),baseUrl
  // 指 OpenAI —— BYOK 链路,能力判定走 imageCapability 的 LiteLLM
  // 快照查表(2026-10-03 设计修订;条目 vision 声明缺省 auto)。
  await page.addInitScript(() => {
    if (localStorage.getItem("kaya")) return;
    localStorage.setItem(
      "kaya",
      JSON.stringify({
        state: {
          llm: {
            provider: "openai-compatible",
            baseUrl: "https://api.openai.com/v1",
            apiKey: "sk-test",
            model: "gpt-4o",
            reasoningModel: "gpt-4o",
            thinking: false,
            maxContextMessages: 50,
          },
          shell: {
            sessionId: "e2e-session",
            shell: "/bin/zsh",
            cwd: "~/.kaya",
          },
          terminal: {
            tabs: [
              {
                id: "tab_seed_1",
                sessionId: "",
                title: "shell",
                cwd: "~/.kaya",
                hasForeground: false,
                status: "alive",
                createdAt: 1,
              },
            ],
            activeTabId: "tab_seed_1",
          },
          shellAlive: true,
          viewMode: "split",
          lastActivePane: "terminal",
        },
        version: 22,
      }),
    );
  });
});

test("粘贴图片 → chip + yes 提示条(含模型名)→ 发送 → wire 顶层 images", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await pasteImages(page, 1);

  // chip 出现(canvas 重编码是异步管线,自动重试等落定)
  await expect(page.getByTestId("composer-image-chip")).toHaveCount(1);

  // yes 提示条:含当前模型名 + 上下文/费用提示,无 warning 样式
  const target = page.getByTestId("composer-image-target");
  await expect(target).toBeVisible();
  await expect(target).toContainText("1 张图片将发送给 gpt-4o");
  await expect(target).toContainText("图片会增加上下文与费用");
  await expect(target).not.toHaveClass(/warning/);

  // 纯图消息(空文本)可发
  await page.getByRole("button", { name: "发送" }).click();
  await expect.poll(() => llmChatCallCount(page)).toBe(1);

  const args = await lastLlmChatArgs(page);
  expect(args.user_text).toBe("");
  expect(args.images).toHaveLength(1);
  const img = args.images![0]!;
  // wire 契约:mime 白名单 + data_base64 纯 base64(无 data: 前缀)
  expect(["image/png", "image/jpeg"]).toContain(img.mime);
  expect(img.data_base64.startsWith("data:")).toBe(false);
  expect(img.data_base64).not.toContain(",");
  expect(img.data_base64.length).toBeGreaterThan(0);

  // 发送后待发 chips 清空;用户消息渲染图片缩略图
  await expect(page.getByTestId("composer-image-chip")).toHaveCount(0);
  await expect(page.getByTestId("composer-image-target")).toHaveCount(0);
  await expect(page.getByTestId("message-image")).toHaveCount(1);
});

test("图文同发:user_text 与 images 同时上 wire", async ({ page }) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.getByTestId("composer-input").fill("看这张图");
  await pasteImages(page, 1);
  await expect(page.getByTestId("composer-image-chip")).toHaveCount(1);

  await page.getByRole("button", { name: "发送" }).click();
  await expect.poll(() => llmChatCallCount(page)).toBe(1);

  const args = await lastLlmChatArgs(page);
  expect(args.user_text).toBe("看这张图");
  expect(args.images).toHaveLength(1);
});

test("不支持看图的模型:提示条警告 + 发送硬阻断(按钮 disabled + Enter 不发送)", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // 切到 deepseek-v4-pro(2026-10-03 设计修订:no 判定来自 LiteLLM
  // 快照,deepseek-v4-pro 全 provider 一致 supports_vision=false;
  // deepseek-v4-flash 在上游数据里是 true,别再用它当 no 用例)
  await setByokModel(page, "deepseek-v4-pro");
  await pasteImages(page, 1);
  await expect(page.getByTestId("composer-image-chip")).toHaveCount(1);

  const target = page.getByTestId("composer-image-target");
  await expect(target).toContainText("deepseek-v4-pro 不支持看图");
  await expect(target).toHaveClass(/warning/);

  // 按钮 disabled(与 submit 早退同一条规则)
  await expect(page.getByRole("button", { name: "发送" })).toBeDisabled();

  // Enter 路径同样被拦:toast 明示 + 不产生 llm_chat 调用 + 图片保留
  await page.getByTestId("composer-input").fill("试图带图发送");
  await page.getByTestId("composer-input").press("Enter");
  await expect(page.locator(".toast")).toContainText(
    "deepseek-v4-pro 不支持看图",
  );
  // toast 出现 = submit 已跑完阻断分支(同步路径),此后不会再有 invoke
  expect(await llmChatCallCount(page)).toBe(0);
  await expect(page.getByTestId("composer-image-chip")).toHaveCount(1);
});

test("能力未知(unknown)模型:提示条「未确认」+ warning 样式,发送不阻断", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await setByokModel(page, "acme-frobnicator-9000");
  await pasteImages(page, 1);
  await expect(page.getByTestId("composer-image-chip")).toHaveCount(1);

  const target = page.getByTestId("composer-image-target");
  await expect(target).toContainText(
    "1 张图片将发送给 acme-frobnicator-9000",
  );
  await expect(target).toContainText("未确认该模型支持看图");
  await expect(target).toHaveClass(/warning/);

  // unknown 不硬阻断:发送照常,images 上 wire
  await page.getByRole("button", { name: "发送" }).click();
  await expect.poll(() => llmChatCallCount(page)).toBe(1);
  const args = await lastLlmChatArgs(page);
  expect(args.images).toHaveLength(1);
});

test("一次粘贴 5 张:第 5 张超上限被拒(toast),只留 4 张 chip", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  // 单次 paste 事件携带 5 个文件(MAX_IMAGES_PER_MESSAGE = 4)
  await pasteImages(page, 5);

  await expect(page.getByTestId("composer-image-chip")).toHaveCount(4);
  // 第 5 张的 too_many toast(onPaste 的 async 循环顺序处理,toast 是
  // 最后一个 settle 点)
  await expect(page.locator(".toast")).toContainText("一条消息最多 4 张图片");

  // 提示条计数随实际张数(4)
  await expect(page.getByTestId("composer-image-target")).toContainText(
    "4 张图片将发送给 gpt-4o",
  );
});

test("发送后 reload:消息保留,图片渲染「已随会话清除」占位(不跨会话存活)", async ({
  page,
}) => {
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });

  await page.getByTestId("composer-input").fill("带图消息");
  await pasteImages(page, 1);
  await expect(page.getByTestId("composer-image-chip")).toHaveCount(1);
  await page.getByRole("button", { name: "发送" }).click();
  await expect.poll(() => llmChatCallCount(page)).toBe(1);
  // 发送后内存态:缩略图在
  await expect(page.getByTestId("message-image")).toHaveCount(1);

  // 等 debounced persist(trailing-edge ≤500ms)把剥离后的 messages
  // (images → imageCount)落进 localStorage,再 reload —— 不落成墙钟
  // sleep,直接观测量(localStorage 内容)。
  await page.waitForFunction(
    () => (localStorage.getItem("kaya") ?? "").includes('"imageCount":1'),
    { timeout: 10_000 },
  );

  await page.reload();
  await waitForBoot(page, { timeout: 15_000 });

  // 消息本体保留;图片位置渲染占位小字,不再渲染缩略图
  await expect(page.locator(".message-user").last()).toContainText("带图消息");
  const cleared = page.getByTestId("message-images-cleared");
  await expect(cleared).toBeVisible();
  await expect(cleared).toContainText("[1 张图片 · 已随会话清除]");
  await expect(page.getByTestId("message-image")).toHaveCount(0);
});
