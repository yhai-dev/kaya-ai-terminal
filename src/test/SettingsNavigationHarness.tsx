import type { ReactNode } from "react";
import { AppNavigationContext, useAppNavigationController } from "../components/AppNavigation";
import { UnsavedChangesDialog } from "../components/UnsavedChangesDialog";

export function SettingsNavigationHarness({ children }: { children: ReactNode }) {
  const navigation = useAppNavigationController();
  return <AppNavigationContext.Provider value={navigation}>
    <button onClick={() => void navigation.navigate({ kind: "tool", page: "usage" })}>Leave editor</button>
    {navigation.location.kind === "workspace" ? children : <p>Destination reached</p>}
    <UnsavedChangesDialog />
  </AppNavigationContext.Provider>;
}
