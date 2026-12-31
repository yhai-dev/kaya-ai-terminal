import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  // 预置 API key,跳过"请先配 API key"提示(同 chat.spec.ts)。
  await page.addInitScript(() => {
    if (localStorage.getItem("kaya")) return;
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
          terminal: {
            tabs: [
              {
                id: "tab_seed_1",
                layout: { kind: "leaf", paneId: "tab_seed_1" },
                panes: {
                  tab_seed_1: {
                    id: "tab_seed_1",
                    sessionId: "",
                    title: "shell",
                    cwd: "~/.kaya",
                    hasForeground: false,
                    status: "alive",
                    createdAt: 1,
                  },
                },
                activePaneId: "tab_seed_1",
                createdAt: 1,
              },
            ],
            activeTabId: "tab_seed_1",
          },
          activeModelId: "p_c0de0001:deepseek-v4-flash",
          modelLibrarySynced: true,
          shellAlive: true,
          viewMode: "split",
          lastActivePane: "terminal",
        },
        version: 69,
      }),
    );
  });
});

test("项目记忆请求固定到已授权工作目录，刷新后保留原始授权版本",async({page})=>{
  await page.goto("/");
  await waitForBoot(page);
  const first={project_id:"repo",revision:"7",grant_revision:"1",directory_id:"10:123",canonical_root:"/tmp/a-repo"};
  await page.evaluate((p) => {
    window.__YH_E2E__.setInvokeResult("codex_chat_projects", [p]);
    window.dispatchEvent(new Event("kaya:project-access-changed"));
  }, first);
  const select=page.getByTestId("chat-workspace");
  await select.focus();
  await select.selectOption({label:first.canonical_root});
  await page.waitForFunction(()=>JSON.parse(localStorage.getItem("kaya")??"{}").state?.chatWorkspace?.revision==="7");
  await page.reload();
  await waitForBoot(page);
  await expect(select).toHaveAttribute("title", first.canonical_root);
  await page.evaluate((p)=>window.__YH_E2E__.setInvokeResult("codex_chat_projects",[{...p,directory_id:"10:456"}]),first);
  await select.focus();
  await expect(select.locator("option:checked")).toContainText("项目授权已变更");
  await page.evaluate(()=>window.__YH_E2E__.setLlmChatError("codex_runtime:workspace_unavailable"));
  const input=page.getByTestId("composer-input");
  await input.fill("记住:本项目:提交前跑测试");
  await input.press("Enter");
  await expect(page.getByText(/工作目录不可用或项目授权已变更/)).toBeVisible();
  await expect(input).toHaveValue("记住:本项目:提交前跑测试");
  await page.evaluate(()=>window.__YH_E2E__.clearLlmChatError());
  await select.selectOption({label:"默认工作区"});
  await input.press("Enter");
  await expect(input).toHaveValue("");
  const calls=await page.evaluate(()=>window.__YH_E2E__.getLlmChatCalls());
  expect(calls).toHaveLength(1);
  expect((calls[0].args as {args:Record<string,unknown>}).args.chat_workspace).toBeUndefined();
});
