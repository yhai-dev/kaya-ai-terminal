// 2026-11-21 #242-244:useOverlayOpening 共享 hook 的行为回归。
// 锁实例号语义:单调(允许跳号,不写死编号)、同一外层 act 批内
// close→open 换代、dismissOpening 只关同实例,且「迟到 dismiss」
// 用 log 证明微任务真的执行了对应实例(不是没跑碰巧通过)。
// 生产组件的调度交错回归见 AppMenu / TabStrip / App.hotkeys 测试。
import { describe, it, expect } from "vitest";
import { StrictMode, useRef } from "react";
import { render, screen, fireEvent, act } from "@testing-library/react";
import { useOverlayOpening } from "../useOverlayOpening";

function Harness({ log }: { log: number[] }) {
  const { opening, setOpening, toggleOpening, dismissOpening } = useOverlayOpening();
  const capturedRef = useRef<number | null>(null);
  return (
    <div>
      <output data-testid="state">{opening === null ? "closed" : `open:${opening}`}</output>
      <button data-testid="open" onClick={() => setOpening(true)}>open</button>
      <button data-testid="close" onClick={() => setOpening(false)}>close</button>
      <button data-testid="toggle" onClick={toggleOpening}>toggle</button>
      <button data-testid="capture-dismiss" onClick={() => {
        // 模拟导航 effect:捕获当前实例,异步之后只按实例关闭。
        if (opening !== null) {
          capturedRef.current = opening;
          const captured = opening;
          queueMicrotask(() => {
            dismissOpening(captured);
            log.push(captured);
          });
        }
      }}>capture+dismiss</button>
      <button data-testid="dismiss-captured" onClick={() => {
        if (capturedRef.current !== null) dismissOpening(capturedRef.current);
      }}>dismiss captured</button>
    </div>
  );
}

/** 从 state 输出解析当前实例号;关闭态返回 null。 */
function currentId(): number | null {
  const text = screen.getByTestId("state").textContent ?? "";
  const m = /^open:(\d+)$/.exec(text);
  return m ? Number(m[1]) : null;
}

describe("useOverlayOpening", () => {
  it("初始关闭;打开分配首个实例号,关闭回 null", () => {
    render(<Harness log={[]} />);
    expect(screen.getByTestId("state").textContent).toBe("closed");
    fireEvent.click(screen.getByTestId("open"));
    expect(currentId()).not.toBeNull();
    fireEvent.click(screen.getByTestId("close"));
    expect(currentId()).toBeNull();
  });

  // StrictMode 下 React 开发模式会重放 state updater:updater 必须是纯
  // 函数(实例号在回调内预取),重放不会重复消耗号码;断言只要求新号
  // 严格大于旧号(允许跳号),不写死具体编号。
  it("同一外层 act 批内 toggle→toggle 换代:新实例号严格大于旧实例号", () => {
    render(<StrictMode><Harness log={[]} /></StrictMode>);
    act(() => {
      fireEvent.click(screen.getByTestId("open"));
    });
    const first = currentId();
    expect(first).not.toBeNull();
    // 两次 toggle 在同一个外层 act 作用域内触发(而不是两次独立 act)。
    act(() => {
      fireEvent.click(screen.getByTestId("toggle")); // 关
      fireEvent.click(screen.getByTestId("toggle")); // 开
    });
    const second = currentId();
    expect(second).not.toBeNull();
    expect(second!).toBeGreaterThan(first!);
  });

  // log 在微任务内追加:既证明「迟到 dismiss」确实执行了对应 captured
  // 实例(不是 effect 没跑碰巧通过),也证明旧 captured 不影响换代后的
  // 新实例、新实例按新 captured 正常能关。
  it("旧 captured 的迟到 dismiss 不影响换代后的新实例;新实例可正常关闭", async () => {
    const log: number[] = [];
    render(<StrictMode><Harness log={log} /></StrictMode>);
    act(() => {
      fireEvent.click(screen.getByTestId("open"));
    });
    const first = currentId()!;
    // 捕获 first 并调度一次「迟到」的 microtask dismiss。
    fireEvent.click(screen.getByTestId("capture-dismiss"));
    expect(log).toHaveLength(0); // 微任务尚未落地
    // 同批换代:关 first 开新实例。
    act(() => {
      fireEvent.click(screen.getByTestId("toggle"));
      fireEvent.click(screen.getByTestId("toggle"));
    });
    const second = currentId()!;
    expect(second).toBeGreaterThan(first);
    // 微任务落地:对应 captured 的 dismiss 真的执行了。
    await act(async () => {});
    expect(log).toEqual([first]);
    // 迟到的 dismiss(first) 没关掉新实例。
    expect(currentId()).toBe(second);
    // 新实例按新 captured 正常能关。
    fireEvent.click(screen.getByTestId("capture-dismiss"));
    await act(async () => {});
    expect(log).toEqual([first, second]);
    expect(currentId()).toBeNull();
  });

  it("dismissOpening 对当前实例正常关闭;对已关闭状态是 no-op", () => {
    render(<Harness log={[]} />);
    fireEvent.click(screen.getByTestId("open")); // 首个实例
    fireEvent.click(screen.getByTestId("dismiss-captured")); // captured null → no-op
    expect(currentId()).not.toBeNull();
    fireEvent.click(screen.getByTestId("capture-dismiss"));
    fireEvent.click(screen.getByTestId("dismiss-captured")); // 关同实例
    expect(currentId()).toBeNull();
    fireEvent.click(screen.getByTestId("dismiss-captured")); // 再关 = no-op,不抛错
    expect(currentId()).toBeNull();
  });

  it("已打开时重复调用 setOpening(true) 幂等保留原实例号", async () => {
    const log: number[] = [];
    render(<StrictMode><Harness log={log} /></StrictMode>);
    act(() => {
      fireEvent.click(screen.getByTestId("open"));
    });
    const first = currentId()!;
    expect(first).not.toBeNull();
    // 同一批内重复 open,以及跨渲染再次 open,均保留同一实例号。
    act(() => {
      fireEvent.click(screen.getByTestId("open"));
      fireEvent.click(screen.getByTestId("open"));
    });
    expect(currentId()).toBe(first);
    act(() => {
      fireEvent.click(screen.getByTestId("open"));
    });
    expect(currentId()).toBe(first);
    // 捕获该实例的 dismiss 仍能正常关闭(证明实例号未换代)。
    fireEvent.click(screen.getByTestId("capture-dismiss"));
    await act(async () => {});
    expect(log).toEqual([first]);
    expect(currentId()).toBeNull();
  });

  it("同一外层 act 批内 setOpening(false)→setOpening(true) 分配新实例号;迟到 dismiss 不误关", async () => {
    const log: number[] = [];
    render(<StrictMode><Harness log={log} /></StrictMode>);
    act(() => {
      fireEvent.click(screen.getByTestId("open"));
    });
    const first = currentId()!;
    fireEvent.click(screen.getByTestId("capture-dismiss"));
    act(() => {
      fireEvent.click(screen.getByTestId("close"));
      fireEvent.click(screen.getByTestId("open"));
    });
    const second = currentId()!;
    expect(second).toBeGreaterThan(first);
    await act(async () => {});
    expect(log).toEqual([first]);
    expect(currentId()).toBe(second);
    fireEvent.click(screen.getByTestId("capture-dismiss"));
    await act(async () => {});
    expect(log).toEqual([first, second]);
    expect(currentId()).toBeNull();
  });
});
