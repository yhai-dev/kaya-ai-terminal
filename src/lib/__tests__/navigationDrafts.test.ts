import { afterEach, describe, expect, it } from "vitest";
import { confirmDraftLeave, getDraftLeave, resolveDraftLeave, type ScopedDraft } from "../navigationDrafts";

afterEach(() => resolveDraftLeave("continue"));

function editor(saveResult = true) {
  let value = "edited";
  let saves = 0;
  const draft: ScopedDraft = {
    id: "one", label: "Provider", isDirty: () => value !== "saved", isSaving: () => false,
    discard: () => { value = "saved"; },
    save: async () => { saves++; if (saveResult) value = "saved"; return saveResult; },
  };
  return { draft, value: () => value, saves: () => saves };
}

describe("scoped leave guard", () => {
  it.each(["continue", "discard", "save"] as const)("honors %s for only the selected scope", async (choice) => {
    const e = editor();
    const pending = confirmDraftLeave(e.draft);
    resolveDraftLeave(choice);
    expect(await pending).toBe(choice !== "continue");
    expect(e.value()).toBe(choice === "continue" ? "edited" : "saved");
    expect(e.saves()).toBe(choice === "save" ? 1 : 0);
  });

  it("preserves an unsuccessful save", async () => {
    const e = editor(false);
    const pending = confirmDraftLeave(e.draft);
    resolveDraftLeave("save");
    expect(await pending).toBe(false);
    expect(e.value()).toBe("edited");
  });

  it("fails closed when saving throws", async () => {
    const e = editor();
    e.draft.save = async () => { throw new Error("rejected"); };
    const pending = confirmDraftLeave(e.draft);
    resolveDraftLeave("save");
    expect(await pending).toBe(false);
  });

  it("does not leave an in-flight scope even if its dirty flag is false", async () => {
    const e = editor();
    e.draft.isDirty = () => false;
    e.draft.isSaving = () => true;
    expect(await confirmDraftLeave(e.draft)).toBe(false);
    expect(getDraftLeave()).toBeNull();
  });

  it("explicit command drafts never offer save or execute it", async () => {
    const e = editor();
    delete e.draft.save;
    const pending = confirmDraftLeave(e.draft);
    expect(getDraftLeave()?.canSave).toBe(false);
    resolveDraftLeave("save");
    expect(await pending).toBe(false);
    expect(e.value()).toBe("edited");
  });

  it("does not discard a replaced scope after the user answered an old dialog", async () => {
    const e = editor();
    let current = true;
    const pending = confirmDraftLeave(e.draft, () => current);
    current = false;
    resolveDraftLeave("discard");
    expect(await pending).toBe(false);
    expect(e.value()).toBe("edited");
  });
});
