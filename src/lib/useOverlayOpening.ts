// 2026-11-21 #242-244:导航浮层(AppMenu / 待处理抽屉 / Agent 启动菜单)
// 共用的「打开实例」hook。
//
// 背景:导航提交帧渲染时浮层若打开,其 location 被动 effect 的执行可能
// 晚于「用户手动关闭并重新打开」(被动 effect 按调度器任务排队,离散事件
// 触发的同步渲染不等待它)。旧实现按调度该 effect 的那次渲染的 boolean
// 快照判据,会把重开的新实例误关。本 hook 把 boolean 换成单调递增的
// 打开实例号:
//
//   - setOpening(true) 在已打开时幂等保留当前实例号(prev === null ? candidate : prev),
//     避免重复调用「确保打开」时误换代;显式换代请走同批
//     setOpening(false); setOpening(true);
//   - dismissOpening(captured) 用纯函数式 updater 比较「当前」实例,
//     只关闭仍等于 captured 的那次打开 —— 迟到的旧 effect 因此天然
//     no-op,而正常 committed navigation 仍关闭自己那一帧打开的实例;
//   - 开关本身不进任何 effect 的 deps,导航 effect 只由 location 驱动。
//
// 约束:state updater 必须纯函数(React 开发模式可能重放 updater,副作用
// 会重复执行)——实例号在回调体内预取,updater 只做 `prev === null ?
// candidate : prev` / `prev === null ? candidate : null` 的纯比较;
// 因此允许跳号(身份只要求单调、不要求连续)。
// 不在 render 写 ref。直接的用户关闭入口(Escape / backdrop / 顶栏
// 互斥等)仍用 setOpening(false) 无条件关闭,只有「可能迟到的导航
// effect」才走 dismissOpening 的按实例 guard。
import { useCallback, useRef, useState } from "react";

export interface OverlayOpening {
  /** 当前打开实例号;null = 关闭。渲染期只用它派生 boolean。 */
  opening: number | null;
  /** 确保打开(true:关闭态分配新实例号,已打开则幂等保留当前号)/ 无条件关闭(false)。 */
  setOpening: (open: boolean) => void;
  /** 翻转开合(等价 setOpening(!open))。 */
  toggleOpening: () => void;
  /** 只关闭仍等于 captured 的实例;已关闭或已换代则 no-op。 */
  dismissOpening: (captured: number) => void;
}

export function useOverlayOpening(): OverlayOpening {
  const [opening, setOpeningState] = useState<number | null>(null);
  const nextInstance = useRef(1);
  const setOpening = useCallback((open: boolean) => {
    if (!open) {
      setOpeningState(null);
      return;
    }
    // 候选号在回调内预取一次;updater 纯函数保持 StrictMode 重放安全,
    // 已打开时幂等保留原实例号,同批 setOpening(false); setOpening(true)
    // 经队列依次执行时仍会看到 prev === null 并分配新实例号。
    const candidate = nextInstance.current++;
    setOpeningState((prev) => (prev === null ? candidate : prev));
  }, []);
  const toggleOpening = useCallback(() => {
    // 候选号在回调内预取一次;updater 本身纯函数,React 重放 updater
    // 不会重复消耗号码(未选中时允许跳号)。
    const candidate = nextInstance.current++;
    setOpeningState((prev) => (prev === null ? candidate : null));
  }, []);
  const dismissOpening = useCallback((captured: number) => {
    setOpeningState((current) => (current === captured ? null : current));
  }, []);
  return { opening, setOpening, toggleOpening, dismissOpening };
}
