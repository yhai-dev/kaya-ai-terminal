import { useLayoutEffect, useRef } from "react";
import type { TerminalPane } from "../lib/store";
import { bindThumbnail } from "../lib/terminalThumbnail";

export function TerminalThumbnail({ pane }: { pane: TerminalPane }) {
  const ref = useRef<HTMLCanvasElement>(null);
  useLayoutEffect(() => {
    if (ref.current && pane.status === "alive" && pane.sessionId) {
      return bindThumbnail(ref.current, pane.id, pane.sessionId);
    }
  }, [pane.id, pane.sessionId, pane.status]);
  return <canvas ref={ref} className="terminal-thumbnail" aria-hidden="true" />;
}
