// 顶栏右上的"● LLM 工作中 / ○ 就绪"状态药丸。
//
// Render-isolation 设计:不要直接 `useStore((s) => s.messages)`,那样
// appendReasoning 60Hz 期间每帧 messages 数组引用都换 → StatusPill
// 60Hz 重渲染 → 函数体里的 IIFE 重跑扫所有 toolCalls。乘以 60 帧后变成
// 主线程可见的卡顿,thinking 阶段"整个 UI 卡死"的剩余尾巴之一。
//
// 正确做法:useEffect + useStore.subscribe 手动监听 store 变化,callback
// 里用 getState() 算当前 streaming + runningCmd,setState 时 React 自动
// bail 当新值等于旧值(reasoning 阶段 runningCmd 一直是 null → 60 次
// setState 都 bail → 0 重渲染)。
//
// 类似的 Chat 路径见 Chat.tsx 注释。
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { useStore } from "../lib/store";
import { firstLine } from "../lib/text";

export function StatusPill() {
  const { t } = useTranslation("chat");
  const [streaming, setStreaming] = useState(false);
  const [runningCmd, setRunningCmd] = useState<string | null>(null);

  useEffect(() => {
    const update = () => {
      const s = useStore.getState();
      setStreaming(s.llmStreaming);
      if (!s.llmStreaming) {
        setRunningCmd(null);
        return;
      }
      // 反向扫描找最近一条 status="running" 的 tool call
      for (let i = s.messages.length - 1; i >= 0; i--) {
        const m = s.messages[i];
        if (!m.toolCalls) continue;
        for (let j = m.toolCalls.length - 1; j >= 0; j--) {
          const tc = m.toolCalls[j];
          if (tc.status === "running") {
            setRunningCmd(
              (tc.args as { command?: string })?.command ?? tc.name,
            );
            return;
          }
        }
      }
      setRunningCmd(null);
    };
    update();
    return useStore.subscribe(update);
  }, []);

  return (
    <span
      className={`status-pill ${streaming ? "status-pill--busy" : "status-pill--idle"}`}
      data-testid="status-pill"
      title={runningCmd ?? undefined}
    >
      {streaming
        ? `● ${
            runningCmd
              ? t("status.running", { command: firstLine(runningCmd, 30).text })
              : t("status.busy")
          }`
        : t("status.idle")}
    </span>
  );
}
