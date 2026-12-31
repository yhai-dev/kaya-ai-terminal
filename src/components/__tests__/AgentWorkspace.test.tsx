import { Profiler, useEffect } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { AgentWorkspace } from "../AgentWorkspace";
import { useStore } from "../../lib/store";
import { applyInteractionEvent, __resetRunningAgentsForTests } from "../../lib/runningAgents";

describe("AgentWorkspace stable surface", () => {
  beforeEach(() => {
    __resetRunningAgentsForTests();
    useStore.setState(useStore.getInitialState());
  });

  it("retains its child and draft across re-renders while decisions appear", () => {
    const mounted = vi.fn();
    function Draft() {
      useEffect(() => { mounted(); }, []);
      return <textarea aria-label="draft" />;
    }
    const { rerender } = render(<AgentWorkspace><Draft /></AgentWorkspace>);
    const input = screen.getByRole("textbox");
    fireEvent.change(input, { target: { value: "unfinished" } });
    act(() => applyInteractionEvent({ kind: "waiting", tab_id: "p", agent_id: "kimi-code",
      excerpt: "Approve?", options: [{ key: "1", label: "Allow" }] }));
    rerender(<AgentWorkspace><Draft /></AgentWorkspace>);
    expect(screen.getByRole("textbox")).toBe(input);
    expect(input).toHaveValue("unfinished");
    expect(mounted).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("complementary")).toBeNull();
    expect(screen.queryByRole("button", { name: "Allow" })).toBeNull();
  });

  it("does not render a second decision surface or subscribe to streaming messages", () => {
    const commits = vi.fn();
    render(<Profiler id="workspace" onRender={commits}>
      <AgentWorkspace><textarea aria-label="draft" /></AgentWorkspace>
    </Profiler>);
    commits.mockClear();
    act(() => useStore.setState({ messages: [{ id: "text", role: "assistant", content: "stream", createdAt: 1 }] }));
    expect(commits).not.toHaveBeenCalled();
    expect(screen.queryByRole("complementary")).toBeNull();
  });
});
