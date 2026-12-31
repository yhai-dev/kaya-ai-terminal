import { act, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";
import { UnsavedChangesDialog } from "../UnsavedChangesDialog";
import { confirmDraftLeave, resolveDraftLeave } from "../../lib/navigationDrafts";

afterEach(() => resolveDraftLeave("continue"));

it("offers scoped choices, traps focus, preserves IME Escape and restores the editor", async () => {
  render(<><input aria-label="Provider name" /><UnsavedChangesDialog /></>);
  const input = screen.getByRole("textbox");
  input.focus();
  let pending!: Promise<boolean>;
  act(() => {
    pending = confirmDraftLeave({
      id: "p", label: "Provider A", isDirty: () => true, isSaving: () => false,
      discard() {}, save: async () => true,
    });
  });
  expect(screen.getByRole("alertdialog")).toHaveTextContent("Provider A");
  const stay = screen.getByRole("button", { name: "继续编辑" });
  const save = screen.getByRole("button", { name: "保存后继续" });
  expect(stay).toHaveFocus();
  fireEvent.keyDown(window, { key: "Tab", shiftKey: true });
  expect(save).toHaveFocus();
  fireEvent.keyDown(window, { key: "Escape", isComposing: true });
  expect(screen.getByRole("alertdialog")).toBeInTheDocument();
  await act(async () => {
    fireEvent.keyDown(window, { key: "Escape" });
    expect(await pending).toBe(false);
  });
  expect(input).toHaveFocus();
});

it("does not present save for a command draft", () => {
  render(<UnsavedChangesDialog />);
  act(() => {
    void confirmDraftLeave({
      id: "import", label: "Import", isDirty: () => true, isSaving: () => false, discard() {},
    });
  });
  expect(screen.queryByRole("button", { name: "保存后继续" })).not.toBeInTheDocument();
  expect(screen.getByRole("button", { name: "放弃更改" })).toBeInTheDocument();
});
