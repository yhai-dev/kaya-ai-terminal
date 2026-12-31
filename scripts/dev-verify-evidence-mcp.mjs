#!/usr/bin/env node
// kaya verify evidence MCP(Task 4 集成):只读 stdio MCP,恰好暴露
// list_runs / get_trace / read_backend_log / get_scenario_evidence /
// get_report 五个工具,全部委托 scripts/dev-verify-evidence.mjs 的
// readEvidence(固定操作闭集 + 严格投影,无任意路径入口)。
//
// 连接文件与 automation MCP 同一份(KAYA_VERIFY_MCP_CONNECTION 或
// checkout 派生的 ~/.kaya-dev-home/runs/<checkoutId>/active.json):
// report 的 dirname 即 reportRoot,run_root 即证据根。token 只用于文件
// 形态校验,绝不进任何 tool 输出。
import { homedir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { realpathSync } from "node:fs";
import { McpServer } from "@modelcontextprotocol/sdk/server/mcp.js";
import { StdioServerTransport } from "@modelcontextprotocol/sdk/server/stdio.js";
import { z } from "zod";
import { checkoutIdForPath } from "./dev-profiles.mjs";
import { loadConnectionFile } from "./dev-verify-connection.mjs";

const RUN_ID_Z = z.string(); // 形态由 readEvidence 固定码校验(单一错误词汇)
const LIMIT = z.number().int().min(1).max(200).optional();
const CURSOR = z.string().regex(/^\d+$/).optional();

function resolveConnectionPath() {
  const override = process.env.KAYA_VERIFY_MCP_CONNECTION;
  if (typeof override === "string" && override.length > 0) return resolve(override);
  const projectRoot = fileURLToPath(new URL("..", import.meta.url));
  return join(homedir(), ".kaya-dev-home", "runs", checkoutIdForPath(projectRoot), "active.json");
}

async function main() {
  const connection = loadConnectionFile(resolveConnectionPath());
  const { readEvidence } = await import("./dev-verify-evidence.mjs");
  const reportRoot = dirname(connection.report);

  const query = async (operation, args) => {
    try {
      const result = await readEvidence({
        reportRoot,
        runRoot: connection.run_root,
        runId: args.run_id,
        operation,
        cursor: args.cursor,
        limit: args.limit,
        action_seq: args.action_seq,
        scenario_id: args.scenario_id,
      });
      return { structuredContent: result };
    } catch (error) {
      const code = error?.code ?? "verify_evidence_rejected";
      return { isError: true, content: [{ type: "text", text: `${code}: ${String(error?.message ?? error).slice(0, 160)}` }] };
    }
  };

  const server = new McpServer({ name: "kaya-verify-evidence", version: "0.0.0" });
  server.registerTool("list_runs", {
    description: "List verify runs under this checkout's report root (run_id + mtime only).",
    inputSchema: { limit: LIMIT, cursor: CURSOR },
  }, (args) => query("list_runs", args));
  server.registerTool("get_trace", {
    description: "Read this run's traced WebDriver actions (fixed projection; cursor-paginated).",
    inputSchema: {
      run_id: RUN_ID_Z,
      limit: LIMIT, cursor: CURSOR,
      action_seq: z.number().int().min(1).optional(),
    },
  }, (args) => query("get_trace", args));
  server.registerTool("read_backend_log", {
    description: "Read this run's mirrored backend app_log (fixed metadata and allowlisted diagnostics).",
    inputSchema: {
      run_id: RUN_ID_Z,
      limit: LIMIT, cursor: CURSOR,
      action_seq: z.number().int().min(1).optional(),
      scenario_id: z.string().optional(),
    },
  }, (args) => query("read_backend_log", args));
  server.registerTool("get_scenario_evidence", {
    description: "Read one scenario's evidence document for this run.",
    inputSchema: { run_id: RUN_ID_Z, scenario_id: z.string() },
  }, (args) => query("get_scenario_evidence", args));
  server.registerTool("get_report", {
    description: "Read this run's final report document.",
    inputSchema: { run_id: RUN_ID_Z },
  }, (args) => query("get_report", args));

  const transport = new StdioServerTransport();
  await server.connect(transport);
  console.error("kaya-verify-evidence-mcp: read-only evidence server running on stdio");
}

function invokedDirectly() {
  const entry = process.argv[1];
  if (!entry) return false;
  try {
    return realpathSync(fileURLToPath(import.meta.url)) === realpathSync(entry);
  } catch {
    return false;
  }
}

if (invokedDirectly()) {
  main().catch((error) => {
    console.error("kaya-verify-evidence-mcp: fatal:", error instanceof Error ? error.message : "unknown error");
    process.exit(1);
  });
}
