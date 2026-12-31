import type { ReactNode } from "react";
import "./AgentWorkspace.css";

/** 恒定父链保留聊天草稿；待处理由应用级抽屉统一呈现。 */
export function AgentWorkspace({ children }: { children: ReactNode }) {
  return <div className="agent-workspace" data-testid="agent-workspace">
    <main className="agent-workspace-main">{children}</main>
  </div>;
}
