// 回合身份透传 e2e(2026-10-25,PR #131 Task 4):
//
// 生产链是「前端铸造 turnId → ChatArgs.turn_id 上行 → Rust
// IdentifiedLlmEventSink 在出口把 turn_id / turn_origin /
// inline_optimize_attempt_id 补到本回合全部回合类事件 → 前端按身份路由 /
// 归属」。e2e 的 mock 必须走同一条身份路径,否则所有手工 emit 的事件都是
// 无身份旧 wire —— 身份路由与 finish 归属闸在 e2e 里根本得不到覆盖。
//
// 这里断言的是 wire(经 `getEmittedLlmEvents()` 取自 shim 统一出口),不是
// 仅 UI 渲染:"事件带身份"与"无身份旧 wire 恰好也走通"在 UI 上不可区分。
import { test, expect } from "./helpers/coverage";
import type { Page } from "@playwright/test";
import { installTauriShim } from "./helpers/tauri-shim";
import { waitForBoot } from "./helpers/boot";
import { seedStore } from "./helpers/hotkey";

const LLM_SEED = {
  provider: "openai-compatible",
  baseUrl: "https://api.deepseek.com/v1",
  apiKey: "sk-test",
  model: "deepseek-v4-flash",
  reasoningModel: "deepseek-reasoner",
  thinking: false,
  maxContextMessages: 50,
};

async function seedPage(page: Page): Promise<void> {
  await installTauriShim(page);
  await seedStore(page, {
    llm: LLM_SEED,
    shell: { sessionId: "e2e-session", shell: "/bin/zsh", cwd: "~/.kaya" },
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
    messages: [],
  });
  await page.goto("/");
  await waitForBoot(page);
  await page.evaluate(() => window.__YH_E2E__.setConversationId("c_e2e"));
}

/** 发一条消息并返回前端随 `llm_chat` 上行的回合身份。 */
async function sendTurn(page: Page, text: string): Promise<{
  turnId: string;
  inlineAttemptId: string | null;
}> {
  const before = await page.evaluate(
    () => window.__YH_E2E__.getLlmChatCalls().length,
  );
  await page.getByPlaceholder("有什么需要帮忙的吗？").fill(text);
  await page.getByRole("button", { name: "发送" }).click();
  await expect
    .poll(() =>
      page.evaluate(() => window.__YH_E2E__.getLlmChatCalls().length),
    )
    .toBeGreaterThan(before);
  const wire = await page.evaluate(() => {
    const calls = window.__YH_E2E__.getLlmChatCalls();
    const last = calls[calls.length - 1] as {
      args?: {
        args?: {
          turn_id?: string;
          inline_optimize_attempt_id?: string;
        };
      };
    };
    return {
      turnId: last?.args?.args?.turn_id ?? "",
      inlineAttemptId: last?.args?.args?.inline_optimize_attempt_id ?? null,
    };
  });
  expect(wire.turnId, "前端必须随 llm_chat 上行 turn_id").toBeTruthy();
  return wire;
}

test("desktop 回合:七类回合事件都带上行身份,来源为 desktop", async ({
  page,
}) => {
  await seedPage(page);
  const { turnId, inlineAttemptId } = await sendTurn(page, "身份透传");

  await page.evaluate(() => {
    const convId = "c_e2e";
    const astId = "ast_identity_1";
    const emit = window.__YH_E2E__.emitLlmEvent;
    emit({
      kind: "user_message_committed",
      conversation_id: convId,
      message_id: "u_identity_1",
      content: "身份透传",
      ts: 1,
    });
    emit({
      kind: "text_delta",
      conversation_id: convId,
      message_id: astId,
      delta: "带身份的回答",
      ts: 2,
    });
    emit({
      kind: "reasoning_delta",
      conversation_id: convId,
      message_id: astId,
      delta: "想一想",
      ts: 3,
    });
    emit({
      kind: "tool_call_started",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_identity_1",
      name: "list_dir",
      args: { path: "~/.kaya" },
      ts: 4,
    });
    emit({
      kind: "tool_call_completed",
      conversation_id: convId,
      message_id: astId,
      tool_call_id: "tc_identity_1",
      result: { output: "memory" },
      error: null,
      stage: "exec",
      ts: 5,
    });
    emit({
      kind: "assistant_finished",
      conversation_id: convId,
      message_id: astId,
      finish_reason: "stop",
      ts: 6,
    });
    emit({
      kind: "chat_finished",
      conversation_id: convId,
      message_id: astId,
      finish_reason: "stop",
      error: null,
      ts: 7,
    });
  });

  // UI 面:事件照常上屏(身份不能把正常回合打成 stale)。
  await expect(page.locator(".message-assistant").last()).toContainText(
    "带身份的回答",
  );

  const events = await page.evaluate(() =>
    window.__YH_E2E__.getEmittedLlmEvents(),
  );
  const turnKinds = [
    "user_message_committed",
    "text_delta",
    "reasoning_delta",
    "tool_call_started",
    "tool_call_completed",
    "assistant_finished",
    "chat_finished",
  ];
  for (const kind of turnKinds) {
    const hit = events.filter((e) => e.kind === kind);
    expect(hit.length, `${kind} 必须至少发出一条`).toBeGreaterThan(0);
    for (const evt of hit) {
      expect(evt.turn_id, `${kind} 必须带上行 turn_id`).toBe(turnId);
      expect(evt.turn_origin, `${kind} 来源必须是 desktop`).toBe("desktop");
      expect(evt.inline_optimize_attempt_id ?? null).toBe(inlineAttemptId);
    }
  }
});

test("换轮后事件携带新回合身份(身份不是全局常量)", async ({ page }) => {
  await seedPage(page);
  const first = await sendTurn(page, "第一轮");
  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: "c_e2e",
      message_id: "ast_turn_1",
      delta: "第一轮回答",
      ts: 1,
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "chat_finished",
      conversation_id: "c_e2e",
      message_id: "ast_turn_1",
      finish_reason: "stop",
      error: null,
      ts: 2,
    });
  });
  await expect(page.locator(".message-assistant").last()).toContainText(
    "第一轮回答",
  );

  const second = await sendTurn(page, "第二轮");
  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: "c_e2e",
      message_id: "ast_turn_2",
      delta: "第二轮回答",
      ts: 3,
    });
  });
  await expect(page.locator(".message-assistant").last()).toContainText(
    "第二轮回答",
  );

  expect(second.turnId).not.toBe(first.turnId);
  const events = await page.evaluate(() =>
    window.__YH_E2E__.getEmittedLlmEvents(),
  );
  const deltas = events.filter((e) => e.kind === "text_delta");
  expect(deltas.map((e) => e.turn_id)).toEqual([
    first.turnId,
    second.turnId,
  ]);
});

// legacy 兼容路径(明确标注):没有经 `llm_chat` 打开任何回合时,手工事件
// 就是旧 wire(无身份)—— 生产侧对无身份事件仍走旧归属路径,这条不能被
// 身份化改造顺手删掉,否则重载前残留 / 老 client 的兼容面失去覆盖。
test("legacy:无 llm_chat 回合的手工事件不带身份,仍按旧路径上屏", async ({
  page,
}) => {
  await seedPage(page);

  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "text_delta",
      conversation_id: "c_e2e",
      message_id: "ast_legacy_1",
      delta: "无身份旧 wire 回答",
      ts: 1,
    });
    window.__YH_E2E__.emitLlmEvent({
      kind: "chat_finished",
      conversation_id: "c_e2e",
      message_id: "ast_legacy_1",
      finish_reason: "stop",
      error: null,
      ts: 2,
    });
  });

  await expect(page.locator(".message-assistant").last()).toContainText(
    "无身份旧 wire 回答",
  );
  const events = await page.evaluate(() =>
    window.__YH_E2E__.getEmittedLlmEvents(),
  );
  expect(events.length).toBeGreaterThan(0);
  for (const evt of events) {
    expect(evt.turn_id, "legacy 事件不得被补 turn_id").toBeUndefined();
    expect(evt.turn_origin, "legacy 事件不得被补 turn_origin").toBeUndefined();
    expect(
      evt.inline_optimize_attempt_id,
      "legacy 事件不得被补 inline_optimize_attempt_id",
    ).toBeUndefined();
  }
});

// IM / peer 手工 fixture 自带来源:出口不得把它改写成 desktop(生产里
// IM / peer 的身份由 Rust 侧钉死,前端只消费)。
test("IM 手工 fixture 的自带身份不被改写成 desktop", async ({ page }) => {
  await seedPage(page);
  // 同会话里同时有一个在途桌面回合 —— 出口必须按「事件自描述」放行。
  await sendTurn(page, "桌面回合在途");

  await page.evaluate(() => {
    window.__YH_E2E__.emitLlmEvent({
      kind: "user_message_committed",
      conversation_id: "c_e2e",
      message_id: "u_im_1",
      content: "IM 渠道消息",
      turn_id: "channel-turn-7",
      turn_origin: "im",
      ts: 1,
    });
  });

  const events = await page.evaluate(() =>
    window.__YH_E2E__.getEmittedLlmEvents(),
  );
  const commit = events.find((e) => e.kind === "user_message_committed");
  expect(commit?.turn_id).toBe("channel-turn-7");
  expect(commit?.turn_origin).toBe("im");
});

test("desktop partial identity 按字段补缺且不覆盖已有值", async ({ page }) => {
  await seedPage(page);
  const identity = { turnId: "turn-partial-e2e", attemptId: "attempt-partial-e2e" };
  await page.evaluate(
    ({ turnId, attemptId }) =>
      (
        window as unknown as {
          __TAURI_INTERNALS__: {
            invoke: (cmd: string, args?: unknown) => Promise<unknown>;
          };
        }
      ).__TAURI_INTERNALS__.invoke("llm_chat", {
        args: {
          conversation_id: "c_e2e",
          user_text: "partial identity",
          options: {},
          turn_id: turnId,
          inline_optimize_attempt_id: attemptId,
        },
      }),
    identity,
  );

  await page.evaluate(({ turnId, attemptId }) => {
    const emit = window.__YH_E2E__.emitLlmEvent;
    emit({
      kind: "text_delta",
      conversation_id: "c_e2e",
      message_id: "ast_partial_turn_id",
      delta: "只带 turn id",
      turn_id: turnId,
      ts: 1,
    });
    emit({
      kind: "text_delta",
      conversation_id: "c_e2e",
      message_id: "ast_partial_origin",
      delta: "只带来源",
      turn_origin: "desktop",
      ts: 2,
    });
    emit({
      kind: "text_delta",
      conversation_id: "c_e2e",
      message_id: "ast_partial_attempt",
      delta: "只带 inline attempt",
      inline_optimize_attempt_id: attemptId,
      ts: 3,
    });
    emit({
      kind: "text_delta",
      conversation_id: "c_e2e",
      message_id: "ast_partial_peer",
      delta: "peer 来源保持不动",
      turn_id: "channel-turn-peer-1",
      turn_origin: "peer",
      ts: 4,
    });
  }, identity);

  const events = await page.evaluate(() =>
    window.__YH_E2E__.getEmittedLlmEvents(),
  );
  const byMessageId = (messageId: string) =>
    events.find((event) => event.message_id === messageId);
  for (const messageId of [
    "ast_partial_turn_id",
    "ast_partial_origin",
    "ast_partial_attempt",
  ]) {
    const event = byMessageId(messageId);
    expect(event?.turn_id, `${messageId} 应补/保留 turn_id`).toBe(identity.turnId);
    expect(event?.turn_origin, `${messageId} 应补 desktop 来源`).toBe("desktop");
    expect(event?.inline_optimize_attempt_id, `${messageId} 应补 inline id`).toBe(
      identity.attemptId,
    );
  }
  expect(byMessageId("ast_partial_peer")).toMatchObject({
    turn_id: "channel-turn-peer-1",
    turn_origin: "peer",
  });
  expect(byMessageId("ast_partial_peer")?.inline_optimize_attempt_id).toBeUndefined();
});

test("IM finish 与失配 turn_id 都不得关闭 desktop mock 登记", async ({ page }) => {
  await seedPage(page);
  const { turnId } = await sendTurn(page, "desktop openTurn 保持");

  await page.evaluate(() => {
    const emit = window.__YH_E2E__.emitLlmEvent;
    emit({
      kind: "chat_finished",
      conversation_id: "c_e2e",
      message_id: "ast_im_without_turn_id",
      finish_reason: "stop",
      turn_origin: "im",
      error: null,
      ts: 1,
    });
    emit({
      kind: "chat_finished",
      conversation_id: "c_e2e",
      message_id: "ast_mismatched_turn_id",
      finish_reason: "stop",
      turn_id: "turn-not-the-desktop-owner",
      turn_origin: "desktop",
      error: null,
      ts: 2,
    });
    emit({
      kind: "text_delta",
      conversation_id: "c_e2e",
      message_id: "ast_desktop_still_open",
      delta: "desktop 仍在途",
      ts: 3,
    });
  });

  const events = await page.evaluate(() =>
    window.__YH_E2E__.getEmittedLlmEvents(),
  );
  const desktopDelta = events.find(
    (event) => event.message_id === "ast_desktop_still_open",
  );
  expect(desktopDelta?.turn_id).toBe(turnId);
  expect(desktopDelta?.turn_origin).toBe("desktop");
});

test("identified finish 后的手工事件回到无身份 legacy wire", async ({ page }) => {
  await seedPage(page);
  const { turnId } = await sendTurn(page, "identified finish close");

  await page.evaluate(() => {
    const emit = window.__YH_E2E__.emitLlmEvent;
    emit({
      kind: "chat_finished",
      conversation_id: "c_e2e",
      message_id: "ast_identified_finish",
      finish_reason: "stop",
      error: null,
      ts: 1,
    });
    emit({
      kind: "text_delta",
      conversation_id: "c_e2e",
      message_id: "ast_legacy_after_identified_finish",
      delta: "finish 后的 legacy 事件",
      ts: 2,
    });
  });

  const events = await page.evaluate(() =>
    window.__YH_E2E__.getEmittedLlmEvents(),
  );
  const identifiedFinish = events.find(
    (event) => event.message_id === "ast_identified_finish",
  );
  expect(identifiedFinish?.turn_id).toBe(turnId);
  expect(identifiedFinish?.turn_origin).toBe("desktop");
  const legacy = events.find(
    (event) => event.message_id === "ast_legacy_after_identified_finish",
  );
  expect(legacy).toBeDefined();
  expect(legacy?.turn_id).toBeUndefined();
  expect(legacy?.turn_origin).toBeUndefined();
  expect(legacy?.inline_optimize_attempt_id).toBeUndefined();
});

test("Git 读取与推送分别确认，默认拒绝且不会重放许可", async ({ page }) => {
  await seedPage(page);
  const { turnId } = await sendTurn(page, "查看远端分支，再推送 main");
  await page.evaluate(() => window.__YH_E2E__.emitGitRequest("read", { action: "ls_remote" }, false));
  const dialog = page.getByRole("dialog");
  await expect(dialog).toContainText("https://example.test/team/project.git");
  await expect(dialog.getByRole("button", { name: "拒绝" })).toBeFocused();
  await dialog.getByRole("button", { name: "允许本次读取" }).click();
  await expect(dialog).not.toBeVisible();
  await page.evaluate(() => window.__YH_E2E__.emitGitRequest("write", {
    action: "push", source: "HEAD", branch: "main",
  }, true));
  await expect(dialog).toContainText("远端写入");
  await expect(dialog).toContainText("ab".repeat(20));
  await page.keyboard.press("Escape");
  await expect(dialog).not.toBeVisible();
  await expect.poll(() => page.evaluate(() => window.__YH_E2E__.getInvokeLog()
    .filter(({ cmd }) => cmd === "codex_git_decide").map(({ args }) => {
      const { id, identity, allow } = args as { id: string; identity: { turn_id: string }; allow: boolean };
      return [id, identity.turn_id, allow];
    }))).toEqual([["read", turnId, true], ["write", turnId, false]]);
});
