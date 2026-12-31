import { invoke } from "@tauri-apps/api/core";

interface JudgeResponse {
  status: number;
  content_type: string;
  body: string;
}

const abortError = () => new DOMException("Audit judge cancelled", "AbortError");
const ERROR_CODES = new Set([
  "audit_judge_busy", "audit_judge_cancelled", "audit_judge_invalid_request",
  "audit_judge_invalid_response", "audit_judge_proxy_unavailable",
  "audit_judge_response_too_large", "audit_judge_timeout",
  "audit_judge_transport_failed", "audit_judge_upstream_error",
]);

/** 只允许已知类别；任意错误消息可能夹带请求正文或凭据。 */
export function judgeErrorCode(error: unknown): string | undefined {
  const message = error instanceof Error ? error.message : error;
  return typeof message === "string" && ERROR_CODES.has(message) ? message : undefined;
}

/** 审计专用 transport；SDK 仍解析 SSE，网络只由 Rust 应用代理层发起。 */
export function createJudgeFetch(api_key: string): typeof fetch {
  return async (input, init) => {
    const signal = init?.signal;
    if (signal?.aborted) throw abortError();
    // SDK 只生成 URL + POST JSON；不要扩成允许任意 headers/method 的 HTTP IPC。
    if (
      !(typeof input === "string" || input instanceof URL) ||
      init?.method !== "POST" || typeof init.body !== "string"
    ) throw new Error("audit_judge_invalid_request");

    let requestId: string | undefined;
    let cancelSent = false;
    const cancel = () => {
      if (!requestId || cancelSent) return;
      cancelSent = true;
      void invoke("audit_judge_cancel", { requestId }).catch(() => {});
    };
    let rejectAbort: ((error: DOMException) => void) | undefined;
    const aborted = new Promise<never>((_, reject) => { rejectAbort = reject; });
    const onAbort = () => { cancel(); rejectAbort!(abortError()); };
    // reserve 先由 Rust 生成 id，之后取消或 fetch 都只消费这份既有记录。
    // 取消先于 reserve 回包时，下方拿到 id 后补 cancel，绝不发送 fetch。
    signal?.addEventListener("abort", onAbort, { once: true });
    const operation = (async () => {
      requestId = await invoke<string>("audit_judge_reserve");
      if (signal?.aborted) { cancel(); throw abortError(); }
      const result = await invoke<JudgeResponse>("audit_judge_fetch", {
        requestId,
        args: { url: input.toString(), api_key, body: init.body },
      });
      if (signal?.aborted) throw abortError();
      return new Response([204, 205, 304].includes(result.status) ? null : result.body, {
        status: result.status,
        headers: { "content-type": result.content_type },
      });
    })();
    try {
      return await Promise.race([operation, aborted]);
    } catch (error) {
      if (signal?.aborted) throw abortError();
      // IPC / HTTP 错误不把 URL、key 或请求正文带入审计 finding。
      throw new Error(judgeErrorCode(error) ?? "audit_judge_transport_failed");
    } finally {
      signal?.removeEventListener("abort", onAbort);
    }
  };
}
