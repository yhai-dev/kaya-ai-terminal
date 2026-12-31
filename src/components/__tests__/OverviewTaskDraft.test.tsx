import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { useStore, type TerminalPane, type TerminalTab } from "../../lib/store";
import { keepTaskDraft } from "../../lib/overviewTaskDraft";
import { OverviewTaskDraft } from "../OverviewTaskDraft";

const text = "    Review the locale changes\n\tand add a test\n";
const pane: TerminalPane = { id:"pane", sessionId:"", status:"pending", cwd:"/work", title:"shell", createdAt:1, hasForeground:false };
const tab: TerminalTab = { id:"tab", layout:{kind:"leaf",paneId:pane.id}, panes:{pane}, activePaneId:pane.id, createdAt:1 };
const update = (status:TerminalPane["status"], sessionId:string) =>
  act(() => useStore.getState().setTerminalTabs([{ ...tab, panes:{pane:{...pane,status,sessionId}} }]));
const copy = vi.fn();
beforeEach(() => {
  useStore.getState().setTerminalTabs([tab]);
  vi.stubGlobal("navigator", {clipboard:{writeText:copy}});
});
afterEach(() => {
  cleanup();
  useStore.getState().setTerminalTabs([]);
  copy.mockReset();
  vi.unstubAllGlobals();
});
it("retains a draft for the new pane only, through first session assignment, copies only on request", async () => {
  keepTaskDraft(tab, text);
  const { rerender } = render(<OverviewTaskDraft paneId="other"/>);
  expect(screen.queryByRole("textbox")).toBeNull();
  rerender(<OverviewTaskDraft paneId="pane"/>);
  update("alive","one");
  expect(screen.getByRole("textbox")).toHaveValue(text);
  expect(copy).not.toHaveBeenCalled();
  expect(JSON.stringify(useStore.getState().terminal)).not.toContain("locale changes");
  fireEvent.click(screen.getByTestId("copy-initial-task"));
  await waitFor(()=>expect(copy).toHaveBeenCalledWith(text));
  expect(screen.getByRole("textbox")).toHaveValue(text);
  fireEvent.click(screen.getByTestId("clear-initial-task"));
  expect(screen.queryByRole("textbox")).toBeNull();
});
it.each([["pending",""],["alive","replacement"],["dead","one"]] as const)(
  "drops the draft at %s/%s even if a pane returns later", (status,id) => {
    keepTaskDraft(tab,text);
    update("alive","one");
    render(<OverviewTaskDraft paneId="pane"/>);
    expect(screen.getByRole("textbox")).toHaveValue(text);
    update(status,id);
    update("alive","one");
    expect(screen.queryByRole("textbox")).toBeNull();
  });
it("ignores blank text, missing panes, and clears on close", () => {
  keepTaskDraft(tab,"  ");
  keepTaskDraft({...tab,id:"missing"},text);
  const { container }=render(<OverviewTaskDraft paneId="pane"/>);
  expect(container).toBeEmptyDOMElement();
  act(()=>keepTaskDraft(tab,text));
  expect(screen.getByRole("textbox")).toHaveValue(text);
  act(()=>useStore.getState().setTerminalTabs([]));
  expect(container).toBeEmptyDOMElement();
});
it("keeps the text selectable if the clipboard fails", async () => {
  copy.mockRejectedValue(new Error("unavailable"));
  keepTaskDraft(tab,text);
  render(<OverviewTaskDraft paneId="pane"/>);
  fireEvent.click(screen.getByTestId("copy-initial-task"));
  await screen.findByRole("alert");
  expect(screen.getByRole("textbox")).toHaveValue(text);
});

it("replaces a draft and releases it on session death", () => {
  update("alive","first");
  keepTaskDraft(tab,text);
  render(<OverviewTaskDraft paneId="pane"/>);
  act(()=>keepTaskDraft(tab,"next"));
  expect(screen.getByRole("textbox")).toHaveValue("next");
  update("dead","");
  keepTaskDraft(tab,"cannot attach");
  expect(screen.queryByRole("textbox")).toBeNull();
});
