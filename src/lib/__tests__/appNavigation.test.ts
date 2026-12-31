import { act, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";
import { normalizeLegacyDestination } from "../appNavigation";
import { useAppNavigationController } from "../../components/AppNavigation";
import { getDraftLeave, resolveDraftLeave, type ScopedDraft } from "../navigationDrafts";

afterEach(() => resolveDraftLeave("continue"));

describe("legacy navigation", () => {
  it.each([
    ["models", "settings", "models"],
    ["agents", "settings", "agents"],
    ["gateway", "settings", "gateway"],
    ["general", "settings", "appearance-terminal"],
    ["channel", "settings", "channel"],
    ["remote", "settings", "remote"],
    ["peer", "settings", "peer"],
    ["shortcuts", "settings", "shortcuts"],
    ["account", "settings", "account"],
    ["memory", "tool", "memory"],
    ["schedules", "tool", "schedules"],
    ["audit", "tool", "audit"],
    ["logs", "tool", "logs"],
    ["applog", "tool", "logs"],
    ["debug", "tool", "logs"],
    ["unknown", "settings", "models"],
  ])("%s reaches its current destination", (input, kind, page) => {
    expect(normalizeLegacyDestination(input)).toEqual({ kind, page });
  });
});

describe("app navigation", () => {
  it("confirms each dirty scope separately without saving the others", async () => {
    const saved: string[] = [];
    const { result } = renderHook(useAppNavigationController);
    for (const id of ["shell", "proxy"]) {
      result.current.registerDraft({
        id, label: id, isDirty: () => true, isSaving: () => false,
        discard() {}, save: async () => { saved.push(id); return true; },
      });
    }
    let pending!: Promise<boolean>;
    act(() => { pending = result.current.navigate({ kind: "settings", page: "models" }); });
    expect(getDraftLeave()?.label).toBe("shell");
    await act(async () => { resolveDraftLeave("save"); });
    expect(saved).toEqual(["shell"]);
    expect(getDraftLeave()?.label).toBe("proxy");
    await act(async () => { resolveDraftLeave("continue"); expect(await pending).toBe(false); });
    expect(result.current.location).toEqual({ kind: "workspace" });
  });

  it("does not start another leave check while a save is unresolved", async () => {
    let finish!: (ok: boolean) => void;
    const { result } = renderHook(useAppNavigationController);
    result.current.registerDraft({
      id: "provider", label: "Provider", isDirty: () => true, isSaving: () => false,
      discard() {}, save: () => new Promise<boolean>((resolve) => { finish = resolve; }),
    });
    let pending!: Promise<boolean>;
    act(() => { pending = result.current.confirmLeave(); });
    await act(async () => { resolveDraftLeave("save"); });
    // A second close must not reopen a confirmation or consume a second answer.
    const second = result.current.confirmLeave();
    expect(getDraftLeave()).toBeNull();
    await expect(second).resolves.toBe(false);
    await act(async () => { finish(true); expect(await pending).toBe(true); });
  });

  it("keeps the return chain and remembers the last settings destination only in memory", async () => {
    const { result } = renderHook(useAppNavigationController);
    await act(async () => {
      await result.current.navigate({ kind: "settings", page: "agents", agentId: "codex" });
    });
    await act(async () => {
      await result.current.navigate({ kind: "settings", page: "models", providerId: "p" },
        { location: result.current.location, focusId: "agent-model" });
    });
    await act(async () => { await result.current.back(); });
    expect(result.current.location).toEqual({ kind: "settings", page: "agents", agentId: "codex" });
    await act(async () => { await result.current.back(); });
    expect(result.current.location).toEqual({ kind: "workspace" });
    expect(result.current.lastSettings).toEqual({ kind: "settings", page: "agents", agentId: "codex" });
  });

  it("accepts only one navigation while a dirty save is unresolved", async () => {
    let finish!: (ok: boolean) => void;
    let dirty = true;
    const { result } = renderHook(useAppNavigationController);
    const draft: ScopedDraft = {
      id: "provider", label: "Provider", isDirty: () => dirty, isSaving: () => false,
      discard: () => { dirty = false; },
      save: () => new Promise<boolean>((resolve) => { finish = resolve; }),
    };
    act(() => { result.current.registerDraft(draft); });
    let first!: Promise<boolean>;
    act(() => { first = result.current.navigate({ kind: "settings", page: "models" }); });
    await act(async () => { resolveDraftLeave("save"); });
    await act(async () => {
      expect(await result.current.navigate({ kind: "tool", page: "logs" })).toBe(false);
    });
    await act(async () => { finish(false); expect(await first).toBe(false); });
    expect(result.current.location).toEqual({ kind: "workspace" });
  });

  it("an old unregister cannot remove a newer scope with the same id", async () => {
    const { result } = renderHook(useAppNavigationController);
    const draft = (dirty: boolean): ScopedDraft => ({
      id: "scope", label: "Scope", isDirty: () => dirty, isSaving: () => false, discard() {},
    });
    const removeOld = result.current.registerDraft(draft(false));
    result.current.registerDraft(draft(true));
    removeOld();
    let navigation!: Promise<boolean>;
    act(() => { navigation = result.current.navigate({ kind: "tool", page: "logs" }); });
    await act(async () => { resolveDraftLeave("continue"); expect(await navigation).toBe(false); });
    expect(result.current.location).toEqual({ kind: "workspace" });
  });

  it("does not navigate when a save completes after its scope was replaced", async () => {
    let finish!: (ok: boolean) => void;
    const { result } = renderHook(useAppNavigationController);
    const original: ScopedDraft = {
      id: "provider", label: "Provider", isDirty: () => true, isSaving: () => false,
      discard() {}, save: () => new Promise<boolean>((resolve) => { finish = resolve; }),
    };
    const remove = result.current.registerDraft(original);
    let navigation!: Promise<boolean>;
    act(() => { navigation = result.current.navigate({ kind: "tool", page: "logs" }); });
    await act(async () => { resolveDraftLeave("save"); });
    remove();
    result.current.registerDraft({ ...original, isDirty: () => false });
    await act(async () => { finish(true); expect(await navigation).toBe(false); });
    expect(result.current.location).toEqual({ kind: "workspace" });
  });
});
