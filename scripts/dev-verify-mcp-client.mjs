// Task 4 集成:supervisor 侧 MCP stdio client —— 真正 spawn server 子进程并
// 发送 initialize / tools/list / tools/call(automation 与 evidence 两个
// server 共用)。连接文件只经 KAYA_VERIFY_MCP_CONNECTION 传给子进程,
// client 自身不读 token。
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";
import { fileURLToPath } from "node:url";

export const VERIFY_AUTOMATION_SERVER = fileURLToPath(new URL("./dev-verify-mcp.mjs", import.meta.url));
export const VERIFY_EVIDENCE_SERVER = fileURLToPath(new URL("./dev-verify-evidence-mcp.mjs", import.meta.url));

/**
 * 启动一个 verify MCP stdio client。
 * @param {{serverPath: string, connectionPath: string, env?: object}} opts
 * @returns {Promise<{call: (name, args) => Promise<any>, tools: string[], close: () => Promise<void>}>}
 */
export async function startVerifyMcpClient({ serverPath, connectionPath, env = {} } = {}) {
  if (typeof serverPath !== "string" || serverPath.length === 0) throw new TypeError("serverPath required");
  if (typeof connectionPath !== "string" || connectionPath.length === 0) throw new TypeError("connectionPath required");
  const childEnv = {
    ...process.env,
    ...env,
    KAYA_VERIFY_MCP_CONNECTION: connectionPath,
  };
  delete childEnv.TAURI_APP_PATH;
  const transport = new StdioClientTransport({
    command: process.execPath,
    args: [serverPath],
    env: childEnv,
  });
  const client = new Client({ name: "kaya-verify-supervisor", version: "0.0.0" });
  await client.connect(transport); // 真正完成 initialize 握手
  const listed = await client.listTools();
  let closed = false;
  return {
    tools: listed.tools.map((t) => t.name),
    call: (name, args) => client.callTool({ name, arguments: args }),
    async close() {
      if (closed) return;
      closed = true;
      await client.close().catch(() => {});
    },
  };
}
