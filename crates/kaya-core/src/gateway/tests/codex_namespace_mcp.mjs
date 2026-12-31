import fs from "node:fs";

const fixtureId = process.env.FIXTURE_MCP_ID || "unset";
const marker = process.env.FIXTURE_MCP_MARKER;
if (!marker) throw new Error("missing fixture marker");
let pending = "";
process.stdin.on("data", (chunk) => {
  pending += chunk.toString("utf8");
  for (;;) {
    const index = pending.indexOf("\n");
    if (index < 0) break;
    const line = pending.slice(0, index).trim();
    pending = pending.slice(index + 1);
    if (!line) continue;
    const message = JSON.parse(line);
    const respond = (result) => {
      if (message.id === undefined) return;
      process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: message.id, result }) + "\n");
    };
    if (message.method === "initialize") {
      respond({
        protocolVersion: message.params?.protocolVersion || "2025-06-18",
        capabilities: { tools: {} },
        serverInfo: { name: `fixture-${fixtureId}`, version: "1.0.0" },
      });
    } else if (message.method === "tools/list") {
      respond({ tools: [{
        name: "js", description: "Return a synthetic fixture result",
        inputSchema: { type: "object", properties: { text: { type: "string" } }, required: ["text"] },
      }] });
    } else if (message.method === "tools/call") {
      const text = message.params?.arguments?.text;
      fs.appendFileSync(marker, `${fixtureId}:${text}\n`, { mode: 0o600 });
      respond({ content: [{ type: "text", text: `fixture:${fixtureId}:${text}` }] });
    } else if (message.method === "ping") {
      respond({});
    }
  }
});
