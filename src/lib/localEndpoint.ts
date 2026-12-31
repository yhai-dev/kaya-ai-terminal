// 本地端点判定(2026-10-17,Phase 3 Task 4 从 llm.ts 拆出为叶子模块)。
//
// 拆分理由与 builtinProvider.ts 同款(叶子层让消费方依赖它而不互依):
// 凭据闸 `hasUsableChatCredential` 在 modelStatus.ts,判「本地端点免 key」
// 要用本函数;若留在 llm.ts,modelStatus → llm 与 llm → modelStatus(judge
// 可用性用凭据谓词)会成静态环。llm.ts 仍 re-export 本函数,既有消费方
// (`llm.ts` 的 `isLocalBaseUrl` 导出、gate 站点的动态 import、测试 mock)
// 全部不变。

/**
 * TS mirror of `crates/kaya-core/src/llm/openai_compatible.rs::is_local_base_url`
 * (2026-08-04 review):本地端点(localhost / 环回 IPv4 / ::1 / 主机名含
 * "ollama" 的 Docker 容器别名)不需要 api_key —— 桌面端 Chat.tsx 的发送
 * gate 用它放行 keyless 的 Ollama/LM Studio/vLLM,与 CLI(chat_driver.rs)
 * 的行为对齐。误判只可能把远端 "ollama"-named 主机当本地(免 key 发请求,
 * 失败而已,无泄漏)—— 与 Rust 侧一致,刻意保留。
 */
export function isLocalBaseUrl(baseUrl: string): boolean {
  const u = baseUrl.trim().toLowerCase();
  const afterScheme = u.split("://")[1] ?? u;
  const authority = afterScheme.split("/")[0] ?? "";
  const hostport = authority.split("@").at(-1) ?? "";
  const host = hostport.startsWith("[")
    ? (hostport.slice(1).split("]")[0] ?? "")
    : (hostport.split(":")[0] ?? "");
  if (
    host === "localhost" ||
    host.endsWith(".localhost") ||
    host === "::1" ||
    host.includes("ollama")
  ) {
    return true;
  }
  // IPv4 环回(127.0.0.0/8)。
  const parts = host.split(".").map(Number);
  return (
    parts.length === 4 &&
    parts.every((p) => Number.isInteger(p) && p >= 0 && p <= 255) &&
    parts[0] === 127
  );
}
