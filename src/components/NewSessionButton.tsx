// 顶栏右侧 + 新对话 按钮(icon-only,文字在 title/aria-label)。
//
// 行为:点击 → stopAgent (清 in-flight turn) + startNewChatSession
// (新 audit session id + 清 messages + 重置 currentConversationId)。
// 200ms debounce 防止双击创建两个空 session。
//
// 设计:streaming 时不 disable 按钮 —— 跟 ChatGPT/Claude.ai 一致,
// 点新对话隐式 stop 当前 turn。⏹ 按钮已存在用来显式 stop turn。

import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { newChatSession } from "../lib/newChatSession";

const DEBOUNCE_MS = 200;

export function NewSessionButton({ disabled = false }: { disabled?: boolean } = {}) {
  const { t } = useTranslation("common");
  const [busy, setBusy] = useState(false);
  const blocked = busy || disabled;
  // Store the timer handle so we can clear it on unmount.
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  // Clear any pending timer if the component unmounts.
  useEffect(() => {
    return () => {
      if (timerRef.current !== null) {
        clearTimeout(timerRef.current);
        timerRef.current = null;
      }
    };
  }, []);

  return (
    <button
      className="ghost-btn new-session-btn"
      data-testid="new-session-btn"
      disabled={blocked}
      title={t("newSession")}
      aria-label={t("newSession")}
      onClick={() => {
        if (blocked) return;
        // 200ms debounce: busy 状态 + disabled prop 共同保证双击只
        // 创建 1 个 session。disabled 已经阻止 onClick 在 busy=true
        // 时触发,这里不再需要 `if (busy) return` 防御。
        setBusy(true);
        timerRef.current = setTimeout(() => {
          setBusy(false);
          timerRef.current = null;
        }, DEBOUNCE_MS);
        // 顺序很重要:先 stopAgent 清掉 in-flight turn,再开新 session
        // (逻辑在 newChatSession helper,与 AppMenu「新对话」共用)。
        newChatSession();
      }}
    >
      <span aria-hidden="true">+</span>
    </button>
  );
}
