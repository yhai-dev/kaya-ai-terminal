// Task 4 集成:受控 connection 文件的读写与校验(automation MCP 与
// evidence MCP 共用同一文件形态;supervisor 用 writeConnection 落盘)。
//
// 形态(0600,原子写):
//   {format_version:1, run_id, checkout_id,
//    proxy:{port, token}, report:<最终报告绝对路径>, run_root:<证据根绝对路径>}
// token 只在持有方进程内存与本文件内;任何校验错误消息不回显原值。
import { lstatSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { isAbsolute } from "node:path";

export const CONNECTION_FORMAT_VERSION = 1;
export const HEX12 = /^[0-9a-f]{12}$/;
// 18-byte base64url 无填充:24 字符,可逆编码逐字回环(与 dev-verify-mcp.mjs 同口径)。
export const CONNECTION_TOKEN_RE = /^[A-Za-z0-9_-]{24}$/;
export const MAX_CONNECTION_BYTES = 16 * 1024;

export function validateConnectionToken(raw) {
  if (typeof raw !== "string" || !CONNECTION_TOKEN_RE.test(raw)) return false;
  const decoded = Buffer.from(raw, "base64url");
  return decoded.length === 18 && decoded.toString("base64url") === raw;
}

function fail(message) {
  const e = new Error(`verify_connection_rejected: ${message}`);
  e.code = "verify_connection_rejected";
  return e;
}

function validateAbsolutePath(value, field) {
  if (typeof value !== "string" || !isAbsolute(value) || value.includes("\0")) fail(`${field} must be an absolute path`);
}

/** 与 scripts/dev-verify-mcp.mjs loadConnection 同一校验口径(失败抛错,不回显原值)。 */
export function parseConnection(json) {
  if (json === null || typeof json !== "object" || Array.isArray(json)) fail("connection must be a JSON object");
  if (json.format_version !== CONNECTION_FORMAT_VERSION) {
    fail(`unsupported format_version: expected ${CONNECTION_FORMAT_VERSION}, got type ${typeof json.format_version}`);
  }
  if (typeof json.run_id !== "string" || !HEX12.test(json.run_id)) fail("run_id must be 12 lowercase hex chars");
  if (typeof json.checkout_id !== "string" || !HEX12.test(json.checkout_id)) fail("checkout_id must be 12 lowercase hex chars");
  const proxy = json.proxy;
  if (proxy === null || typeof proxy !== "object" || Array.isArray(proxy)) fail("proxy must be an object");
  if (!Number.isInteger(proxy.port) || proxy.port < 1 || proxy.port > 65535) fail("proxy.port must be an integer from 1 to 65535");
  if (!validateConnectionToken(proxy.token)) fail("proxy.token must be strict 18-byte base64url");
  validateAbsolutePath(json.report, "report");
  validateAbsolutePath(json.run_root, "run_root");
  return {
    format_version: CONNECTION_FORMAT_VERSION,
    run_id: json.run_id,
    checkout_id: json.checkout_id,
    proxy: { port: proxy.port, token: proxy.token },
    report: json.report,
    run_root: json.run_root,
  };
}

/** 读取并校验受控 connection 文件(非 symlink、常规文件、≤16KiB、macOS 上 0600)。 */
export function loadConnectionFile(path) {
  if (typeof path !== "string" || path.length === 0) throw new TypeError("connection path required");
  let st;
  try { st = lstatSync(path); } catch { fail("connection file not found"); }
  if (st.isSymbolicLink()) fail("connection file must not be a symlink");
  if (!st.isFile()) fail("connection file is not a regular file");
  if (st.size > MAX_CONNECTION_BYTES) fail("connection file exceeds the size bound");
  if (process.platform === "darwin" && (st.mode & 0o777) !== 0o600) fail("connection file mode must be 0600");
  let json;
  try { json = JSON.parse(readFileSync(path, "utf8")); } catch { fail("connection file is not valid JSON"); }
  return parseConnection(json);
}

/** 原子写 connection 文件(0600);写前经同一校验,写后可读回。 */
export function writeConnectionFile(path, data) {
  const validated = parseConnection(data);
  const tmp = `${path}.tmp-${process.pid}`;
  writeFileSync(tmp, JSON.stringify(validated), { mode: 0o600 });
  renameSync(tmp, path);
  return validated;
}
