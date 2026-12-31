import { render, screen, fireEvent, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it } from "vitest";
import { invokeMock } from "../../test/setup";
import { AgentControlRequestButton } from "../AgentControlRequestButton";

describe("standalone terminal control grant", () => {
  beforeEach(() => { invokeMock.mockReset(); invokeMock.mockResolvedValue("emitted"); });
  it("only requests a card for the exact pane; no task write or Chat", async () => {
    render(<AgentControlRequestButton paneId="pane-verified" />);
    expect(invokeMock).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "请求终端控制授权" }));
    await waitFor(() => expect(screen.getByRole("status")).toHaveTextContent("授权卡已打开"));
    expect(invokeMock.mock.calls).toEqual([["control_grant_request", { tab_id: "pane-verified" }]]);
  });
  it("does not echo native failure bodies", async () => {
    invokeMock.mockRejectedValue(new Error("private failure body"));
    render(<AgentControlRequestButton paneId="pane-verified" />);
    fireEvent.click(screen.getByRole("button", { name: "请求终端控制授权" }));
    await waitFor(() => expect(screen.getByRole("status")).toHaveTextContent("无法请求授权"));
    expect(screen.queryByText(/private failure/)).not.toBeInTheDocument();
  });
});
