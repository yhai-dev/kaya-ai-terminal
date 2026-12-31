// tests/e2e/helpers/foregroundAgent.ts
//
// resize/font 回归需要真实就绪的 PTY/xterm 和前台 agent 事实；
// 通过尺寸收敛与注册表条件等待，避免固定延迟在慢机器上提前放行。

import { expect, type Page } from "./coverage";
import { waitForBoot } from "./boot";

export async function waitForForegroundTerminalReady(page: Page) {
  await waitForBoot(page);
  await expect.poll(() => page.evaluate(() => {
    const state = window.__zustandStore__.getState();
    const tab = state.terminal.tabs.find(t => t.id === state.terminal.activeTabId);
    const pane = tab?.panes[tab.activePaneId];
    const terminal = pane && window.__YH_XTERMS__?.get(pane.id);
    if (!pane?.sessionId || pane.status !== "alive" || !terminal) return false;
    const resize = window.__YH_E2E__.getInvokeLog().filter(c => {
      const args = (c.args as { args?: { session_id: string } })?.args;
      return c.cmd === "resize_shell" && args?.session_id === pane.sessionId;
    }).at(-1);
    const size = (resize?.args as { args?: { cols: number; rows: number } })?.args;
    return terminal.cols >= 10 && terminal.rows >= 5
      && size?.cols === terminal.cols && size.rows === terminal.rows;
  })).toBe(true);
}

/** 播种「前台 coding agent 在跑」:向当前 active tab 的 activePane 发
 *  agent_appeared 交互事件,写进 runningAgents 注册表。 */
export async function seedForegroundAgent(page: Page, agentId = "claude-code") {
  await waitForForegroundTerminalReady(page);
  const paneId = await page.evaluate((agent) => {
    const w = window as unknown as {
      __zustandStore__: {
        getState: () => {
          terminal: {
            tabs: { id: string; activePaneId: string }[];
            activeTabId: string;
          };
        };
      };
      __YH_E2E__: { emitInteractionEvent: (p: unknown) => void };
    };
    const term = w.__zustandStore__.getState().terminal;
    const tab = term.tabs.find((t) => t.id === term.activeTabId)!;
    w.__YH_E2E__.emitInteractionEvent({
      kind: "agent_appeared",
      tab_id: tab.activePaneId,
      agent_id: agent,
      excerpt: "",
    });
    return tab.activePaneId;
  }, agentId);
  await expect.poll(() => page.evaluate(async ({ pane, agent }) => {
    const { getRunningAgent } = await import("/src/lib/runningAgents.ts");
    return getRunningAgent(pane)?.agentId === agent;
  }, { pane: paneId, agent: agentId })).toBe(true);
}
