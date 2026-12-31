import { describe, it, expect, vi } from "vitest";
import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { SettingsAbout } from "../SettingsAbout";
import { AppNavigationContext, useAppNavigationController } from "../AppNavigation";
import { useStore } from "../../lib/store";

function Harness({ onCheckUpdate }: { onCheckUpdate: () => void }) {
  const navigation = useAppNavigationController({ kind: "settings", page: "about" });
  return <AppNavigationContext.Provider value={navigation}>
    <SettingsAbout onCheckUpdate={onCheckUpdate} />
    <output>{JSON.stringify(navigation.location)}</output>
  </AppNavigationContext.Provider>;
}

describe("SettingsAbout", () => {
  it("复用真实构建信息，不自动检查更新，日志打开唯一工具页", async () => {
    useStore.setState({ appInfo: {
      product_name: "kaya", version: "3.3.1", git_commit: "abc1234", bundle_id: "com.kaya.dev",
      build_time: "2026-11-14T00:00:00Z", build_mode: "debug",
    } });
    const update = vi.fn();
    const { container } = render(<Harness onCheckUpdate={update} />);
    expect(screen.getByTestId("about-version")).toHaveTextContent("3.3.1");
    expect(container.querySelector(".modal-mask")).toBeNull();
    expect(update).not.toHaveBeenCalled();
    fireEvent.click(screen.getByTestId("about-check-update"));
    expect(update).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByTestId("about-open-logs"));
    await waitFor(() => expect(screen.getByRole("status")).toHaveTextContent('"kind":"tool","page":"logs"'));
  });
});
