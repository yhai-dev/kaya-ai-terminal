// 2026-09-17:resolveHome(模块级缓存)的 React 绑定 —— 侧栏 cwd 行 /
// @ 菜单等展示侧做 home 折叠(~/…)用。首渲染 home 未解析时返回空串,
// collapseHome 原样透传,解析完成后重渲一次为折叠形态(一次性闪烁,
// 可接受;resolveHome 在 boot 期间通常已填充缓存,多数情况同步可得)。
// active=false 时不发起解析:@ 菜单这类瞬态 UI 不该为没打开的菜单
// 白打一次 IPC(也会让 invoke 时序敏感的既有测试多一次调用)。
import { useEffect, useState } from "react";
import { resolveHome } from "./cwdUtil";

export function useResolvedHome(active = true): string {
  const [home, setHome] = useState("");
  useEffect(() => {
    if (!active) return;
    let alive = true;
    resolveHome().then((h) => {
      if (alive && h) setHome(h);
    });
    return () => {
      alive = false;
    };
  }, [active]);
  return home;
}
