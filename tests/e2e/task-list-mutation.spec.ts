// 任务清单受控写 e2e(2026-10-04):
// ① task_list 的 task_mutation_requested 事件(回合进行中到达)→ 前端
//    taskMutations 校验后落 store.tasks(含 folder 名字解析),debounced
//    persist 落定后 localStorage 可见。
// ② 本地意图门:Chat 输入「创建待办:买牛奶」不经 LLM 本地落库
//   (taskIntent ADD_RE 扩宽后的新句式)。
// 时序断言一律 expect.poll(AGENTS.md 时序三反模式;persist 是 debounced
// 的,读 localStorage 必须等落定)。
import { test, expect } from "./helpers/coverage";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";

// persist 形状锁在 v51 截面(tasks/taskFolders + todoList;当前 persist
// version 是 v60,v51→v60 的 migrate 全是顶层 `?? default` 新增或
// item-level 天然缺省/终态清理,不碰这三个字段):播一个文件夹「生活」供
// folder 名字解析用例。
// activeModelId 指到 shim 模型库 p_c0de0001 的模型(compound id)(缺省 "builtin" 时 keychain 回填
// 跳过,seeded apiKey 被迁移清空后 Chat 停在「请先配 API key」);
// modelLibrarySynced: true 防 boot 上推幻影。
function seedStore() {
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
        tasks: [],
        taskFolders: [{ id: "f_life", name: "生活", createdAt: 1, collapsed: false }],
        todoList: [],
        activeModelId: "p_c0de0001:deepseek-v4-flash", // v2(2026-10-16):compound `<provider_id>:<model_id>`
        modelLibrarySynced: true,
        shellAlive: true,
        viewMode: "split",
        lastActivePane: "terminal",
      },
      version: 51,
    }),
  );
}

interface StoreTask {
  id: string;
  title: string;
  completed: boolean;
  folderId: string | null;
}

function readTasks(page: import("@playwright/test").Page): Promise<StoreTask[]> {
  return page.evaluate(() => {
    const w = window as unknown as Record<string, unknown>;
    const store = w.__zustandStore__ as {
      getState: () => { tasks: StoreTask[] };
    };
    return store.getState().tasks;
  });
}

function llmChatCallCount(page: import("@playwright/test").Page): Promise<number> {
  return page.evaluate(
    () =>
      window.__YH_E2E__.getInvokeLog().filter((c) => c.cmd === "llm_chat")
        .length,
  );
}

// debounced persist 落定后 localStorage 里的 tasks 投影。
async function readPersistedTasks(
  page: import("@playwright/test").Page,
): Promise<StoreTask[]> {
  const raw = await page.evaluate(() => localStorage.getItem("kaya"));
  if (!raw) return [];
  const parsed = JSON.parse(raw) as { state?: { tasks?: StoreTask[] } };
  return parsed.state?.tasks ?? [];
}

test.beforeEach(async ({ page }) => {
  await installTauriShim(page);
  await page.addInitScript(seedStore);
  await page.goto("/");
  await waitForBoot(page, { timeout: 15_000 });
  // 等 keychain 回填落定(apiKey 进 llm 快照)再驱动回合(照
  // agent-task-queue.spec.ts 的落定纪律,防与 boot 竞速)。
  await expect
    .poll(
      () =>
        page.evaluate(() => {
          const w = window as unknown as Record<string, unknown>;
          const store = w.__zustandStore__ as
            | { getState: () => { llm: { apiKey: string } } }
            | undefined;
          return (store?.getState().llm.apiKey ?? "") !== "";
        }),
      { timeout: 15_000 },
    )
    .toBe(true);
  await page.evaluate(() => window.__YH_E2E__.clearInvokeLog());
});

test("task_mutation_requested 事件:回合进行中到达 → 校验落库 + persist", async ({
  page,
}) => {
  // 起一个真实回合(llm_chat 被 shim 记录,turn context 置位,
  // conversation_id = c_e2e);mutation 事件必须在回合进行中到达
  // (handleTaskMutation 校验 conversation_id === 当前回合)。
  await page.getByPlaceholder("有什么需要帮忙的吗？").fill("帮我总结一下这周的工作");
  await page.getByRole("button", { name: "发送" }).click();
  await expect.poll(() => llmChatCallCount(page)).toBe(1);

  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "task_mutation_requested",
      mutation_id: "tm_e2e_1",
      conversation_id: "c_e2e",
      action: "create",
      title: "买牛奶",
      folder: "生活",
    });
  });

  // store 落定:folder 名字「生活」解析为 f_life。
  await expect
    .poll(async () => (await readTasks(page)).map((t) => `${t.title}@${t.folderId}`).join(","))
    .toBe("买牛奶@f_life");
  // toast 反馈(info:AI 已添加任务)。
  await expect(page.locator(".toast-container")).toContainText("买牛奶");
  // debounced persist 落定:localStorage 里出现该任务。
  await expect
    .poll(async () => (await readPersistedTasks(page)).map((t) => t.title).join(","))
    .toBe("买牛奶");

  // 未知 folder 名字 fail-closed:不落库。
  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "task_mutation_requested",
      mutation_id: "tm_e2e_2",
      conversation_id: "c_e2e",
      action: "create",
      title: "写周报",
      folder: "不存在",
    });
  });
  // 观察窗:语义断言「窗口内清单不变」(同 agent-task-queue 负向断言范式)。
  await page.waitForTimeout(1_000);
  expect((await readTasks(page)).map((t) => t.title)).toEqual(["买牛奶"]);
});

test("本地意图门:「创建待办:买牛奶」不经 LLM 落库", async ({ page }) => {
  await page.getByPlaceholder("有什么需要帮忙的吗？").fill("创建待办:买牛奶");
  await page.getByRole("button", { name: "发送" }).click();

  // 本地落库 + 助理回执消息(不经 LLM)。
  await expect
    .poll(async () => (await readTasks(page)).map((t) => t.title).join(","))
    .toBe("买牛奶");
  await expect(page.locator(".message-assistant").last()).toContainText(
    "已添加任务",
  );
  // persist 落定。
  await expect
    .poll(async () => (await readPersistedTasks(page)).map((t) => t.title).join(","))
    .toBe("买牛奶");
  // 意图门本地接管:零 llm_chat 调用。
  expect(await llmChatCallCount(page)).toBe(0);
});
