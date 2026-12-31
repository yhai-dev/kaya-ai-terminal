import { act, fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { AppNavigationContext, useAppNavigationController } from "../AppNavigation";
import { Settings } from "../Settings";

function NavigationHarness() {
  const navigation = useAppNavigationController();
  return <AppNavigationContext.Provider value={navigation}>
    <button onClick={() => void navigation.navigate({ kind: "settings", page: "shortcuts" })}>Open shortcuts</button>
    {navigation.location.kind === "settings" && <Settings location={navigation.location} />}
  </AppNavigationContext.Provider>;
}

describe("full-window settings", () => {
  it("opens a content surface, with a guarded return, not a modal", async () => {
    render(<NavigationHarness />);
    await act(async () => fireEvent.click(screen.getByText("Open shortcuts")));
    const surface = document.querySelector('[data-app-surface="settings"]');
    expect(surface).not.toBeNull();
    expect(surface?.closest(".modal-mask")).toBeNull();
    expect(screen.queryByRole("dialog")).toBeNull();
    await act(async () => fireEvent.click(screen.getByTestId("settings-close")));
    expect(document.querySelector('[data-app-surface="settings"]')).toBeNull();
  });
});
