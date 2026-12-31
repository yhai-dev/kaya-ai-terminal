// StatusPill 渲染隔离回归测试 —— 锁住 thinking 阶段不重渲染。
//
// 根因:StatusPill 直接 `useStore((s) => s.messages)`,appendReasoning
// 60Hz 期间 messages 数组引用每帧都换 → StatusPill 60Hz 重渲染 → 函数体内
// IIFE 扫所有 toolCalls 找 running。乘以 60 帧后变成主线程可见的卡顿。
//
// 修复:useEffect + useStore.subscribe 手动监听,callback 里用
// useStore.getState() 算当前 runningCmd,setState React 自动 bail 当新值
// 等于旧值(reasoning 阶段 runningCmd 一直是 null → 60 次 setState 都
// bail → 0 重渲染)。
//
// 测点:用 React.Profiler 数 StatusPill 真正被调用的次数。
// 修复前 = 60 次,修复后 = 0 次(初始 1 次之后,reasoning 阶段无新增渲染)。

import { describe, it, expect, beforeEach } from "vitest";
import React, { Profiler } from "react";
import { render, act } from "@testing-library/react";
import { useStore } from "../../lib/store";
import { StatusPill } from "../StatusPill";

beforeEach(() => {
  useStore.setState({ messages: [], llmStreaming: false });
});

interface ProfiledProps {
  children: React.ReactNode;
  onRender: () => void;
}

function Profiled({ children, onRender }: ProfiledProps) {
  return (
    <Profiler id="test" onRender={() => onRender()}>
      {children}
    </Profiler>
  );
}

describe("StatusPill — render isolation during reasoning", () => {
  it("60 reasoning deltas do not cause 60 StatusPill re-renders (锁住 fix)", () => {
    // 把 LLM 拉起来 + 推一条 assistant 占位 —— 模拟 thinking 阶段
    useStore.setState({ llmStreaming: true });
    const id = useStore.getState().pushMessage({
      role: "assistant",
      content: "",
    });

    let renderCount = 0;
    render(
      <Profiled onRender={() => renderCount++}>
        <StatusPill />
      </Profiled>,
    );

    // 初始渲染 1 次
    const initial = renderCount;
    expect(initial).toBeGreaterThanOrEqual(1);

    // 模拟 60 帧 reasoning 增量(rAF 节流后就是 60Hz)
    for (let i = 0; i < 60; i++) {
      act(() => {
        useStore.getState().appendReasoning(id, "x");
      });
    }

    // 关键断言:reasoning 阶段 StatusPill 实际被调用的次数应该远小于 60。
    // 修复前 = ~60(每帧 messages 数组引用都换,StatusPill 都重渲染);
    // 修复后 ≤ 1(只有初始 1 次,后续 setState 都 bail)。
    // 留 2 次 slack 给 React 内部可能的调度(profiler 自身不计数)。
    expect(renderCount - initial).toBeLessThanOrEqual(2);
  });

  it("pill text correctly shows 'LLM 工作中' when streaming + no running tool call", () => {
    useStore.setState({ llmStreaming: true });
    useStore.getState().pushMessage({ role: "assistant", content: "" });

    const { getByTestId } = render(<StatusPill />);
    // 文本走 initial render 后 useEffect 里的同步 update() 写入 → 需要 act
    // 包一下等待 effect flush。useEffect 同步执行,render() 内部已 act 过。
    expect(getByTestId("status-pill")).toHaveTextContent("LLM 工作中");
  });

  it("pill text shows running command when a tool call is running", () => {
    useStore.setState({ llmStreaming: true });
    const id = useStore.getState().pushMessage({ role: "assistant", content: "" });
    act(() => {
      useStore.getState().setToolCall(id, {
        id: "tc-1",
        name: "run_shell",
        args: { command: "ls -la" },
        status: "running",
        startedAt: 0,
      });
    });

    const { getByTestId } = render(<StatusPill />);
    expect(getByTestId("status-pill")).toHaveTextContent("执行: ls -la");
  });

  it("pill text reverts to '○ 就绪' when llmStreaming flips to false", () => {
    useStore.setState({ llmStreaming: true });
    useStore.getState().pushMessage({ role: "assistant", content: "" });

    const { getByTestId } = render(<StatusPill />);
    expect(getByTestId("status-pill")).toHaveTextContent("LLM 工作中");

    act(() => {
      useStore.setState({ llmStreaming: false });
    });
    expect(getByTestId("status-pill")).toHaveTextContent("就绪");
  });

  it("pill text shows most recent running command (scans messages backward, skips done tool calls)", () => {
    // Lock branch coverage for the inner for-loop's "running" check.
    // Scenario: message A has a done tool call, message B has a running
    // tool call. The outer loop iterates B first → inner loop hits
    // `tc.status === "running"` → setRunningCmd picks the LATEST
    // running command. The "done" tool call in A is skipped.
    useStore.setState({ llmStreaming: true });
    const idA = useStore.getState().pushMessage({ role: "assistant", content: "" });
    useStore.getState().setToolCall(idA, {
      id: "tc-done",
      name: "run_shell",
      args: { command: "old-done-cmd" },
      status: "done",
      output: "ok",
      startedAt: 0,
      finishedAt: 100,
    });
    const idB = useStore.getState().pushMessage({ role: "assistant", content: "" });
    useStore.getState().setToolCall(idB, {
      id: "tc-run",
      name: "run_shell",
      args: { command: "newest-running" },
      status: "running",
      startedAt: 200,
    });

    const { getByTestId } = render(<StatusPill />);
    // Most recent running command wins.
    expect(getByTestId("status-pill")).toHaveTextContent("执行: newest-running");
  });

  // ─── branch coverage for line 37-38 (command fallback) ──────────────
  //
  // `setRunningCmd((tc.args as { command?: string })?.command ?? tc.name)`
  // has two branches:
  //   (a) args.command is defined → use command
  //   (b) args.command is undefined → fallback to tc.name (the ?? branch)
  //
  // Both are covered by other tests indirectly via run_shell, but the
  // explicit non-run_shell tool with no args.command (e.g. probe_env
  // running) is not. Lock the fallback to tc.name so the pill never
  // shows "执行: undefined" on a tool call with no command arg.
  it("falls back to tc.name when running tool has no command arg (line 38 ?? branch)", () => {
    useStore.setState({ llmStreaming: true });
    const id = useStore.getState().pushMessage({ role: "assistant", content: "" });
    act(() => {
      useStore.getState().setToolCall(id, {
        id: "tc-probe",
        name: "probe_env",
        args: {}, // no command field
        status: "running",
        startedAt: 0,
      });
    });

    const { getByTestId } = render(<StatusPill />);
    expect(getByTestId("status-pill")).toHaveTextContent("执行: probe_env");
  });

  // ─── branch coverage for line 36 (status === "running" false branch) ──
  //
  // When streaming=true but no tool call has status="running" (e.g. the
  // LLM is mid-text-delta but hasn't started any tool), the inner loop
  // scans everything and finds nothing → falls through to the final
  // `setRunningCmd(null)` at line 44. The pill shows "LLM 工作中" (the
  // streaming-without-runningCmd branch in the render). Lock this so a
  // future refactor can't silently miss this case.
  it("shows 'LLM 工作中' (not '执行:') when streaming but no tool call is running", () => {
    useStore.setState({ llmStreaming: true });
    // Push a tool call with status="done" — inner loop hits `status !==
    // "running"` (the false branch of line 36), skips it, and falls
    // through to setRunningCmd(null).
    const id = useStore.getState().pushMessage({ role: "assistant", content: "" });
    act(() => {
      useStore.getState().setToolCall(id, {
        id: "tc-done-only",
        name: "run_shell",
        args: { command: "done-cmd" },
        status: "done",
        output: "ok",
        startedAt: 0,
        finishedAt: 100,
      });
    });

    const { getByTestId } = render(<StatusPill />);
    expect(getByTestId("status-pill")).toHaveTextContent("LLM 工作中");
    expect(getByTestId("status-pill").textContent).not.toContain("执行:");
  });
});
