import { createHash } from "node:crypto";
import {
  closeSync, constants, fchmodSync, fstatSync, lstatSync, mkdirSync, mkdtempSync, openSync, readdirSync,
  readSync, renameSync, rmSync, symlinkSync, writeSync, writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, isAbsolute, join, parse, resolve, sep } from "node:path";
import { setImmediate as yieldToSignals } from "node:timers/promises";
import { fileURLToPath, pathToFileURL } from "node:url";

const VERSION = "codex-cli 0.169.0";
const LOCK_ROOT = fileURLToPath(new URL("../tests/fixtures/codex-app-server/v0.169.0", import.meta.url));
const CAPTURE_PARENT = join(process.platform === "darwin" ? "/private/tmp" : tmpdir(), "kaya-codex-app-server-integrate", "phase0");
const APPROVED_BINARY_SHA256 = "739cda86e15d30a6e2b40cf8dcbbfb988aaf48b305b27065573bb8e9fd41d002";
// 固定版发行材料的独立审查摘要，来源见 docs/superpowers/reviews/2026-11-17-codex-agent-runtime-p0.md。
const APPROVED_NOTICE_SHA256 = "9d71575ecfd9a843fc1677b0efb08053c6ba9fd686a0de1a6f5382fd3c220915";
const RECLAMATION_UNCONFIRMED = "capture_reclamation_unconfirmed";
const DARWIN_O_NOFOLLOW_ANY = 0x20000000; // Darwin sys/fcntl.h
const MAX_BINARY = 512 * 1024 * 1024;
const MANIFEST_FIELDS = ["version", "source_revision", "source_status", "distribution", "license", "license_sha256",
  "notice_status", "artifacts", "schema_sha256", "files"];
const PROTOCOL = {
  client_requests: { type: "ClientRequest", required: ["initialize", "thread/start", "thread/resume", "turn/start", "turn/interrupt", "config/read", "modelProvider/list"],
    optional: ["thread/compact/start", "thread/memory/read"] },
  client_notifications: { type: "ClientNotification", required: ["initialized"], optional: [] },
  server_requests: { type: "ServerRequest", required: ["item/tool/call"], optional: [] },
  // P0 真实链路与 live 闭集：7 条核心必选通知（required）+ 2 条按需投影通知
  // （optional：`error`、`thread/tokenUsage/updated`），均经冻结 schema 严格
  // 验形后投影为有界事件。`ignored` 登记 10 条严格验形后零内容忽略的官方通知
  // （不生成事件、不记录内容），每条绑定固定 reason_code。`configWarning`、
  // `guardianWarning`、shell/commandExecution、MCP 与一切未知通知保持
  // method_not_allowlisted（与 Rust `transport.rs` 漂移 tripwire 双向锁定）。
  server_notifications: {
    type: "ServerNotification",
    required: ["thread/started", "thread/status/changed", "turn/started", "item/started", "item/completed", "item/agentMessage/delta", "turn/completed"],
    optional: ["error", "thread/tokenUsage/updated"],
    ignored: {
      "remoteControl/status/changed": "ignored_remote_control_status",
      "warning": "ignored_warning",
      "account/rateLimits/updated": "ignored_account_rate_limits",
      "thread/readState/changed": "ignored_thread_read_state_changed",
      "thread/goal/cleared": "ignored_thread_goal_cleared",
      "deprecationNotice": "ignored_deprecation_notice",
      "thread/settings/updated": "ignored_thread_settings_updated",
      "item/reasoning/summaryPartAdded": "ignored_reasoning_summary_part_added",
      "item/reasoning/summaryTextDelta": "ignored_reasoning_summary_text_delta",
      "item/reasoning/textDelta": "ignored_reasoning_text_delta",
    },
  },
};
const DIRECTIONS = Object.keys(PROTOCOL);
const BUNDLE_PROJECTIONS = new Map([
  ["codex_app_server_protocol.schemas.json", ["ClientRequest", "ClientNotification", "ServerRequest", "ServerNotification"]],
  ["codex_app_server_protocol.v2.schemas.json", ["ClientRequest", "ServerNotification"]],
]);
const DRAFT_07 = "http://json-schema.org/draft-07/schema#";
const ENTRY_FIELDS = ["method", "schema_ref", "allowed", "reason_code"];
const MAX_FILES = 4096;
const MAX_SCHEMA_BYTES = 128 * 1024 * 1024;
const MAX_JSON = 32 * 1024 * 1024;
const MAX_METADATA = 1024 * 1024;
const HASH = /^[a-f0-9]{64}$/;
const REVISION = /^[a-f0-9]{40}$/;
const SEGMENT = /^[A-Za-z0-9_-][A-Za-z0-9_.-]{0,127}$/;
const RESERVED = /^(?:con|prn|aux|nul|com[0-9]|lpt[0-9])(?:\.|$)/i;
const utf8 = new TextDecoder("utf-8", { fatal: true });
const ok = () => ({ ok: true, codes: [] });
const fail = (code) => ({ ok: false, codes: [code] });
const isObject = (obj) => obj !== null && typeof obj === "object" && !Array.isArray(obj);
const hasFields = (obj, keys) => isObject(obj) && Object.keys(obj).length === keys.length
  && keys.every((key) => Object.hasOwn(obj, key));
const matches = (value, pattern) => typeof value === "string" && pattern.test(value);
const safeSegment = (s) => SEGMENT.test(s) && !s.endsWith(".") && !RESERVED.test(s);
const safePath = (path) => typeof path === "string" && path.length <= 512 && path.endsWith(".json")
  && path.split("/").every(safeSegment);
const targetSupported = (platform, arch) => (platform === "darwin" && ["arm64", "x64"].includes(arch))
  || (platform === "win32" && arch === "x64");
const validArtifact = (x) => hasFields(x, ["platform", "arch", "sha256"])
  && targetSupported(x.platform, x.arch) && matches(x.sha256, HASH);
const sha256 = (bytes) => createHash("sha256").update(bytes).digest("hex");
const totalDigest = (files) => sha256(JSON.stringify(files.map(({ path, sha256: digest }) => [path, digest])));

export function validateManifest(value) {
  if (!hasFields(value, MANIFEST_FIELDS)) return fail("manifest_fields");
  if (value.version !== VERSION) return fail("manifest_version");
  if (["source_status", "distribution", "license", "notice_status"].some((k) => value[k] === "pending")) {
    return fail("manifest_provenance_pending");
  }
  if (value.source_status !== "verified" || value.notice_status !== "verified"
      || !["github_release", "npm"].includes(value.distribution) || value.license !== "Apache-2.0"
      || !matches(value.source_revision, REVISION) || !matches(value.license_sha256, HASH)) return fail("manifest_provenance");
  if (!Array.isArray(value.artifacts) || !value.artifacts.length || value.artifacts.length > 3
      || !Array.from(value.artifacts).every(validArtifact)
      || new Set(value.artifacts.map(({ platform, arch }) => `${platform}/${arch}`)).size !== value.artifacts.length) {
    return fail("manifest_artifacts");
  }
  if (!matches(value.schema_sha256, HASH) || !Array.isArray(value.files) || !value.files.length || value.files.length > MAX_FILES
      || !Array.from(value.files).every((file) => hasFields(file, ["path", "sha256"]) && matches(file.sha256, HASH))) return fail("manifest_schema");
  if (!value.files.every(({ path }) => safePath(path))) return fail("manifest_schema_path");
  const seen = new Map();
  for (const { path } of value.files) {
    const parts = path.split("/");
    for (let i = 1; i <= parts.length; i += 1) {
      const prefix = parts.slice(0, i).join("/");
      const key = prefix.toLowerCase();
      const existing = seen.get(key);
      const directory = i < parts.length;
      if (existing && (!directory || !existing.directory || existing.prefix !== prefix)) return fail("manifest_schema_duplicate");
      seen.set(key, { prefix, directory });
    }
  }
  if (value.files.some(({ path }, index, files) => index > 0 && files[index - 1].path >= path)) return fail("manifest_schema_order");
  return ok();
}

class FixedError extends Error {}
const requireThat = (condition, code) => { if (!condition) throw new FixedError(code); };
const fixedFailure = (error, fallback) => fail(error instanceof FixedError ? error.message : fallback);

function requireDirectoryChain(path, code) {
  const root = parse(path).root;
  let cursor = root;
  for (const part of path.slice(root.length).split(sep).filter(Boolean)) {
    cursor = join(cursor, part);
    requireThat(lstatSync(cursor).isDirectory(), code);
  }
}

const READ_FLAGS = constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0) | (constants.O_NONBLOCK ?? 0);
const ATOMIC_READ_FLAGS = constants.O_RDONLY | (constants.O_NONBLOCK ?? 0) | DARWIN_O_NOFOLLOW_ANY;

function withFile(path, code, fn, { flags = READ_FLAGS, singleLink = false } = {}) {
  if (flags === READ_FLAGS) requireThat(lstatSync(path).isFile(), code);
  const fd = openSync(path, flags);
  try {
    const stat = fstatSync(fd);
    requireThat(stat.isFile() && (!singleLink || stat.nlink === 1), code);
    return fn(fd, stat.size);
  } finally {
    closeSync(fd);
  }
}

function streamBinary(fd, size, consume) {
  requireThat(size <= MAX_BINARY, "capture_binary_read");
  const chunk = Buffer.alloc(1024 * 1024);
  let offset = 0;
  while (offset < size) {
    const n = readSync(fd, chunk, 0, Math.min(chunk.length, size - offset), offset);
    requireThat(n > 0, "capture_binary_read");
    consume(chunk.subarray(0, n));
    offset += n;
  }
  requireThat(readSync(fd, chunk, 0, 1, size) === 0, "capture_binary_read");
}

function binaryDigest(fd, size) {
  const hash = createHash("sha256");
  streamBinary(fd, size, (chunk) => hash.update(chunk));
  return hash.digest("hex");
}

function readBytes(path, limit, singleLink = false) {
  return withFile(path, "schema_unsafe_file", (fd, size) => {
    requireThat(size <= limit, "schema_size");
    const bytes = Buffer.alloc(size + 1);
    let length = 0;
    while (length < bytes.length) {
      const n = readSync(fd, bytes, length, bytes.length - length);
      if (!n) break;
      length += n;
    }
    requireThat(length === size, "schema_read");
    return bytes.subarray(0, length);
  }, { singleLink });
}

function decodeJson(bytes, code) {
  try {
    const text = utf8.decode(bytes);
    const value = JSON.parse(text);
    // JSON.parse collapses duplicate keys; compare lexical keys against the parsed document.
    let keys = 0;
    for (const [, colon] of text.matchAll(/"(?:[^"\\]|\\.)*"[ \t\r\n]*(:)?/g)) if (colon) keys += 1;
    const objects = [value];
    while (objects.length) {
      const object = objects.pop();
      if (object === null || typeof object !== "object") continue;
      if (isObject(object)) keys -= Object.keys(object).length;
      for (const child of Object.values(object)) if (child !== null && typeof child === "object") objects.push(child);
    }
    requireThat(keys === 0, code);
    return value;
  } catch {
    throw new FixedError(code);
  }
}

function schemaInventory(root) {
  requireDirectoryChain(root, "schema_unsafe_file");
  const files = [];
  const directories = [""];
  const seen = new Set();
  while (directories.length) {
    const dir = directories.pop();
    for (const name of readdirSync(join(root, dir))) {
      const path = dir ? `${dir}/${name}` : name;
      const stat = lstatSync(join(root, path));
      requireThat(stat.isDirectory() || stat.isFile(), "schema_unsafe_file");
      requireThat(safeSegment(name) && path.length <= 512 && !seen.has(path.toLowerCase()), "schema_inventory");
      seen.add(path.toLowerCase());
      requireThat(seen.size <= 2 * MAX_FILES, "schema_size");
      if (stat.isDirectory()) directories.push(path);
      else {
        requireThat(safePath(path), "schema_inventory");
        files.push(path);
      }
    }
  }
  requireThat(files.length <= MAX_FILES, "schema_size");
  return files.sort();
}

function loadSchemas(root, { manifest, singleLink = false } = {}) {
  let paths;
  try {
    paths = schemaInventory(root);
  } catch (error) {
    if (error.code === "ENOENT") throw new FixedError("schema_inventory");
    throw error;
  }
  requireThat(paths.length > 0 && (!manifest || (manifest.files.length === paths.length
    && paths.every((path, index) => path === manifest.files[index].path))), "schema_inventory");
  const files = [];
  const schemas = new Map();
  let remaining = MAX_SCHEMA_BYTES;
  for (const [index, path] of paths.entries()) {
    const bytes = readBytes(join(root, path), Math.min(MAX_JSON, remaining), singleLink);
    remaining -= bytes.length;
    const digest = sha256(bytes);
    requireThat(!manifest || digest === manifest.files[index].sha256, "schema_file_digest");
    files.push({ path, sha256: digest });
    schemas.set(path, decodeJson(bytes, "schema_json"));
  }
  const digest = totalDigest(files);
  requireThat(!manifest || digest === manifest.schema_sha256, "schema_digest");
  return { files, digest, schemas };
}

const encodePointer = (s) => encodeURIComponent(String(s).replaceAll("~", "~0").replaceAll("/", "~1"));
const at = (location, ...parts) => ({ path: location.path, pointer: `${location.pointer}/${parts.map(encodePointer).join("/")}` });
const asRef = ({ path, pointer }) => `${path}#${pointer}`;
const isSchema = (value) => isObject(value) || typeof value === "boolean";

function lookup(schemas, location, invalidShapeCode = "schema_reference") {
  let value = schemas.get(location.path);
  if (location.pointer) {
    const pointer = decodeURIComponent(location.pointer);
    requireThat(pointer.startsWith("/"), "schema_reference");
    for (const token of pointer.slice(1).split("/")) {
      requireThat(!/~(?:[^01]|$)/.test(token), "schema_reference");
      const key = token.replaceAll("~1", "/").replaceAll("~0", "~");
      requireThat(value !== null && typeof value === "object" && Object.hasOwn(value, key)
        && (!Array.isArray(value) || /^(0|[1-9][0-9]*)$/.test(key)), "schema_reference");
      value = value[key];
    }
  }
  requireThat(isSchema(value), invalidShapeCode);
  return value;
}

function reference(schemas, from, ref) {
  requireThat(typeof ref === "string", "schema_reference");
  const index = ref.indexOf("#");
  const file = index === -1 ? ref : ref.slice(0, index);
  const pointer = index === -1 ? "" : ref.slice(index + 1);
  let path = from.path;
  if (file) {
    const segments = file.split("/");
    requireThat(![".", ".."].includes(segments.at(-1)), "schema_reference");
    const parts = path.split("/").slice(0, -1);
    for (const part of segments) {
      if (part === ".") continue;
      if (part === "..") {
        requireThat(parts.length > 0, "schema_reference");
        parts.pop();
      } else {
        requireThat(safeSegment(part), "schema_reference");
        parts.push(part);
      }
    }
    path = parts.join("/");
    requireThat(safePath(path), "schema_reference");
  }
  const location = { path, pointer };
  try {
    lookup(schemas, location);
  } catch {
    throw new FixedError("schema_reference");
  }
  return location;
}

function checkDialects(schemas) {
  const pending = [...schemas];
  const ordinaryRoots = new Set();
  const envelopes = new Set(Object.values(PROTOCOL).map(({ type }) => type));
  for (const [path, root] of schemas) {
    const full = path === "codex_app_server_protocol.schemas.json";
    const title = full ? "CodexAppServerProtocol"
      : path === "codex_app_server_protocol.v2.schemas.json" ? "CodexAppServerProtocolV2" : null;
    if (!title || !isObject(root) || root.title !== title || root.type !== "object"
        || root.$schema !== DRAFT_07 || !isObject(root.definitions)) continue;
    const namespace = full && isObject(root.definitions.v2) ? root.definitions.v2 : null;
    // 只标记直属定义节点；v2 表本身仍由普通 definitions 遍历检查。
    for (const table of namespace ? [root.definitions, namespace] : [root.definitions]) {
      for (const [name, value] of Object.entries(table)) {
        if (!isObject(value)) continue;
        if (/^[A-Z][A-Za-z0-9_]*$/.test(name) && !envelopes.has(name)) ordinaryRoots.add(value);
        if (table === namespace) pending.push([path, value]);
      }
    }
  }
  const seen = new Set();
  while (pending.length) {
    const [path, value] = pending.pop();
    if (!isObject(value) || seen.has(value)) continue;
    seen.add(value);
    if (Object.hasOwn(value, "$schema")) {
      const root = schemas.get(path);
      requireThat(value.$schema === DRAFT_07 && (value === root
        || ordinaryRoots.has(value)
        || BUNDLE_PROJECTIONS.get(path)?.some((type) => root.definitions?.[type] === value)), "protocol_schema");
    }
    if (Object.hasOwn(value, "$ref")) {
      const target = reference(schemas, { path }, value.$ref);
      pending.push([target.path, lookup(schemas, target)]);
    }
    // 只沿 draft-07 的子 schema 位置及既有的 $defs 兼容位置遍历，不解释注解或实例数据。
    const add = (child) => { if (isObject(child)) pending.push([path, child]); };
    for (const key of ["definitions", "$defs", "properties", "patternProperties", "dependencies"]) {
      if (isObject(value[key])) for (const child of Object.values(value[key])) add(child);
    }
    for (const key of ["items", "allOf", "anyOf", "oneOf"]) {
      const children = value[key];
      if (Array.isArray(children)) for (const child of children) add(child);
    }
    for (const key of ["items", "additionalItems", "contains", "additionalProperties", "propertyNames", "if", "then", "else", "not"]) {
      add(value[key]);
    }
  }
}

function checkClosure(schemas) {
  for (const [path, schema] of schemas) {
    requireThat(isSchema(schema), "schema_json");
    const pending = [schema];
    while (pending.length) {
      const value = pending.pop();
      if (isObject(value)) {
        requireThat(!["$id", "$anchor", "$dynamicAnchor", "$recursiveAnchor", "$dynamicRef", "$recursiveRef"]
          .some((name) => Object.hasOwn(value, name)), "schema_reference");
        if (Object.hasOwn(value, "$ref")) reference(schemas, { path }, value.$ref);
      }
      if (value !== null && typeof value === "object") {
        for (const child of Object.values(value)) if (child !== null && typeof child === "object") pending.push(child);
      }
    }
  }
  checkDialects(schemas);
}

function follow(schemas, initial, invalidShapeCode) {
  let location = initial;
  const seen = new Set();
  while (true) {
    const value = lookup(schemas, location, invalidShapeCode);
    if (!isObject(value) || !Object.hasOwn(value, "$ref")) return { location, value };
    const key = asRef(location);
    requireThat(!seen.has(key) && Object.keys(value).every((k) => ["$ref", "title", "description"].includes(k)), "protocol_schema");
    seen.add(key);
    location = reference(schemas, location, value.$ref);
  }
}

function findEnvelope(schemas, type) {
  const candidates = [];
  const projections = [];
  for (const [path, doc] of schemas) {
    if (!isObject(doc)) continue;
    const root = { path, pointer: "" };
    if (path.split("/").at(-1) === `${type}.json`) candidates.push(root);
    for (const key of ["definitions", "$defs"]) {
      if (!isObject(doc[key]) || !Object.hasOwn(doc[key], type)) continue;
      if (key === "definitions" && BUNDLE_PROJECTIONS.get(path)?.includes(type)) projections.push(at(root, key, type));
      else candidates.push(at(root, key, type));
    }
  }
  if (projections.length) {
    const [location] = candidates;
    requireThat(candidates.length === 1 && location.path === `${type}.json` && location.pointer === "", "protocol_schema");
    // 有发行版投影时，根和投影都直接校验，不经 $ref 去重或替代。
    return { canonical: { location, value: lookup(schemas, location) }, projections };
  }
  const found = new Map();
  for (const location of candidates) {
    const resolved = follow(schemas, location);
    found.set(asRef(resolved.location), resolved);
  }
  requireThat(found.size > 0, "protocol_required");
  requireThat(found.size === 1, "protocol_schema");
  return { canonical: found.values().next().value, projections };
}

// Only interpret the method envelope, not the satisfiability of payload schemas.
// $schema 的值与位置已由 checkClosure 校验。
const SCHEMA_METADATA = ["title", "description", "$comment", "definitions", "$defs", "$schema"];
function supportedShape(value, keys) {
  return isObject(value) && Object.keys(value).every((key) => keys.includes(key) || SCHEMA_METADATA.includes(key));
}

function branchMethod(schemas, branch, invalidShapeCode) {
  const { location, value } = follow(schemas, branch, invalidShapeCode);
  requireThat(supportedShape(value, ["type", "required", "properties"]) && value.type === "object"
    && Array.isArray(value.required) && value.required.includes("method")
    && value.required.every((key) => typeof key === "string") && new Set(value.required).size === value.required.length
    && isObject(value.properties) && Object.hasOwn(value.properties, "method"), "protocol_schema");
  const { value: tag } = follow(schemas, at(location, "properties", "method"), invalidShapeCode);
  requireThat(supportedShape(tag, ["type", "const", "enum"])
    && (!Object.hasOwn(tag, "type") || tag.type === "string"), "protocol_schema");
  const method = Object.hasOwn(tag, "const") ? tag.const : (Array.isArray(tag.enum) && tag.enum.length === 1 ? tag.enum[0] : null);
  requireThat(matches(method, /^[A-Za-z0-9_][A-Za-z0-9_./-]{0,191}$/)
    && (!Object.hasOwn(tag, "enum") || (Array.isArray(tag.enum) && tag.enum.includes(method))), "protocol_schema");
  return method;
}

function envelopeMethods(schemas, { location, value }, type, projection = false) {
  requireThat(isObject(value) && !Object.hasOwn(value, "$ref")
    && !(Object.hasOwn(value, "oneOf") && Object.hasOwn(value, "anyOf")), "protocol_schema");
  const key = ["oneOf", "anyOf"].find((k) => Object.hasOwn(value, k));
  requireThat(!projection || key, "protocol_schema");
  if (key) {
    const keys = [key];
    if (type === "ServerNotification" && Object.hasOwn(value, "properties")) {
      const { properties } = value;
      const timestamp = properties?.emittedAtMs;
      requireThat(hasFields(properties, ["emittedAtMs"]) && isObject(timestamp)
        && timestamp.type === "integer" && timestamp.format === "int64"
        && Object.keys(timestamp).every((k) => k === "type" || k === "format"
          || (k === "description" && typeof timestamp.description === "string")), "protocol_schema");
      keys.push("properties");
    }
    requireThat(supportedShape(value, keys) && Array.isArray(value[key]), "protocol_schema");
  }
  const branches = key ? Array.from(value[key], (_, i) => at(location, key, i)) : [location];
  const methods = new Map();
  for (const branch of branches) {
    const method = branchMethod(schemas, branch, projection ? "protocol_schema" : undefined);
    requireThat(!methods.has(method), "protocol_schema");
    methods.set(method, branch);
  }
  return methods;
}

function deriveProtocolMap(schemas) {
  const map = {};
  const denied = [];
  for (const direction of DIRECTIONS) {
    const { type, required, optional } = PROTOCOL[direction];
    const { canonical, projections } = findEnvelope(schemas, type);
    const methods = envelopeMethods(schemas, canonical, type);
    for (const location of projections) {
      const value = lookup(schemas, location, "protocol_schema");
      const projected = envelopeMethods(schemas, { location, value }, type, true);
      requireThat(projected.size === methods.size && [...projected.keys()].every((method) => methods.has(method)), "protocol_schema");
    }
    const entries = Array.from(methods, ([method, branch]) => {
      const shell = /shell/i.test(method) || method === "command/exec" || method.startsWith("command/exec/");
      // 「严格校验后零内容忽略」的官方通知（不生成事件、不记录内容），
      // 仅 PROTOCOL[direction].ignored 闭集中的条目获得 ignored_* 理由，
      // 其它通知的 allowlist 语义不变。
      const ignoredReason = PROTOCOL[direction].ignored?.[method];
      const allowed = !shell && (required.includes(method) || optional.includes(method) || Boolean(ignoredReason));
      const reason_code = shell ? "shell_denied"
        : ignoredReason ? ignoredReason
        : allowed ? "p0_allowed"
        : direction === "server_requests" ? "unknown_server_request" : "method_not_allowlisted";
      return { method, schema_ref: asRef(branch), allowed, reason_code };
    }).sort((a, b) => a.method < b.method ? -1 : Number(a.method > b.method));
    requireThat(required.every((method) => methods.has(method)), "protocol_required");
    map[direction] = entries;
    for (const entry of entries) if (!entry.allowed) denied.push({ direction, ...entry });
  }
  return { ...map, denied_methods: denied };
}

function matchesProtocol(value, expected) {
  return hasFields(value, [...DIRECTIONS, "denied_methods"]) && Object.entries(expected).every(([key, entries]) => {
    const fields = key === "denied_methods" ? ["direction", ...ENTRY_FIELDS] : ENTRY_FIELDS;
    return Array.isArray(value[key]) && value[key].length === entries.length && entries.every((entry, i) =>
      hasFields(value[key][i], fields) && fields.every((field) => value[key][i][field] === entry[field]));
  });
}

export function checkLock(root = LOCK_ROOT) {
  return checkLockSnapshot(root, false);
}

export function checkLockWithIdentity(root = LOCK_ROOT) {
  return checkLockSnapshot(root, true);
}

function checkLockSnapshot(root, includeIdentity) {
  try {
    root = resolve(root);
    requireDirectoryChain(root, "schema_unsafe_file");
    const manifestBytes = readBytes(join(root, "manifest.json"), MAX_METADATA);
    const manifest = decodeJson(manifestBytes, "manifest_json");
    const verdict = validateManifest(manifest);
    if (!verdict.ok) return verdict;
    const { schemas } = loadSchemas(join(root, "schema"), { manifest });
    checkClosure(schemas);
    const expected = deriveProtocolMap(schemas);
    const protocol = decodeJson(readBytes(join(root, "protocol-map.json"), MAX_METADATA), "protocol_json");
    requireThat(matchesProtocol(protocol, expected), "protocol_map");
    if (!includeIdentity) return ok();
    const { version, source_revision, license_sha256, schema_sha256, artifacts } = manifest;
    return {
      ...ok(),
      identity: {
        version, source_revision, manifest_sha256: sha256(manifestBytes), license_sha256, schema_sha256,
        notice_sha256: APPROVED_NOTICE_SHA256,
        artifacts: artifacts.map(({ platform, arch, sha256: digest }) => ({ platform, arch, sha256: digest })),
      },
    };
  } catch (error) {
    return fixedFailure(error, error.code === "ENOENT" ? "schema_lock_missing" : "schema_read");
  }
}

export function prepareCapture(schemaRoot, artifact) {
  if (!validArtifact(artifact)) return fail("manifest_artifacts");
  try {
    const { files, digest, schemas } = loadSchemas(resolve(schemaRoot), { singleLink: true });
    checkClosure(schemas);
    const protocolMap = deriveProtocolMap(schemas);
    const manifest = {
      version: VERSION, source_revision: null, source_status: "pending", distribution: "pending",
      license: "pending", license_sha256: null, notice_status: "pending",
      artifacts: [{ ...artifact }], schema_sha256: digest, files,
    };
    return { ...ok(), manifest, protocolMap };
  } catch (error) {
    return fixedFailure(error, "schema_read");
  }
}

function nativeHeader(fd, size, platform, arch) {
  const readAt = (length, offset) => {
    requireThat(offset + length <= size, "capture_binary_target");
    const bytes = Buffer.alloc(length);
    requireThat(readSync(fd, bytes, 0, length, offset) === length, "capture_binary_target");
    return bytes;
  };
  if (platform === "darwin") {
    const mach = readAt(32, 0);
    return mach.readUInt32LE(0) === 0xfeedfacf && mach.readUInt32LE(4) === (arch === "arm64" ? 0x0100000c : 0x01000007)
      && mach.readUInt32LE(12) === 2;
  }
  const dos = readAt(64, 0);
  if (dos.readUInt16LE(0) !== 0x5a4d || dos.readUInt32LE(60) < 64) return false;
  const pe = readAt(26, dos.readUInt32LE(60));
  return pe.readUInt32LE(0) === 0x4550 && pe.readUInt16LE(4) === 0x8664
    && pe.readUInt16LE(20) >= 2 && (pe.readUInt16LE(22) & 0x2002) === 2 && pe.readUInt16LE(24) === 0x20b;
}

export function inspectNativeBinary(path, platform = process.platform, arch = process.arch) {
  if (!targetSupported(platform, arch)) return fail("capture_platform_unsupported");
  if (typeof path !== "string" || !isAbsolute(path)) return fail("capture_binary_path");
  try {
    requireDirectoryChain(parse(resolve(path)).dir, "capture_binary_path");
    return withFile(path, "capture_binary_path", (fd, size) => {
      requireThat(nativeHeader(fd, size, platform, arch), "capture_binary_target");
      return { ...ok(), artifact: { platform, arch, sha256: binaryDigest(fd, size) } };
    });
  } catch (error) {
    return fixedFailure(error, "capture_binary_read");
  }
}

const canonicalPath = (path) => typeof path === "string" && isAbsolute(path) && resolve(path) === path;
const captureTarget = (platform, arch) => platform === "darwin" && arch === "arm64";

function requireAtomicOpen(root) {
  const code = "capture_atomic_open_unsupported";
  requireThat(process.platform === "darwin", code);
  const dir = mkdtempSync(join(root, "open-check-"));
  try {
    const direct = join(dir, "direct");
    const alias = join(dir, "alias");
    const leaf = join(dir, "leaf");
    writeFileSync(direct, "x", { flag: "wx", mode: 0o600 });
    symlinkSync(".", alias);
    symlinkSync("direct", leaf);
    withFile(direct, code, () => {}, { flags: ATOMIC_READ_FLAGS });
    // 验证 Node 和内核确实拒绝所有 symlink 分量；不回退到分离检查。
    for (const path of [join(alias, "direct"), leaf]) {
      try {
        closeSync(openSync(path, ATOMIC_READ_FLAGS));
      } catch (error) {
        if (error.code === "ELOOP") continue;
      }
      throw new FixedError(code);
    }
  } catch {
    throw new FixedError(code);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

// 自定义摘要只供导入测试，CLI 始终走固定默认值。
export function stageBinary(binary, copy, platform, arch, approvedDigest = APPROVED_BINARY_SHA256) {
  try {
    requireAtomicOpen(dirname(copy));
    withFile(binary, "capture_binary_path", (fd, size) => {
      requireThat(nativeHeader(fd, size, platform, arch), "capture_binary_target");
      requireThat(binaryDigest(fd, size) === approvedDigest, "capture_binary_digest");
      const dest = openSync(copy, "wx", 0o500);
      try {
        streamBinary(fd, size, (chunk) => {
          let offset = 0;
          while (offset < chunk.length) {
            const n = writeSync(dest, chunk, offset, chunk.length - offset);
            requireThat(n > 0, "capture_staging");
            offset += n;
          }
        });
        fchmodSync(dest, 0o500);
      } finally {
        closeSync(dest);
      }
    }, { flags: ATOMIC_READ_FLAGS });
    try {
      return withFile(copy, "capture_binary_changed", (fd, size) => {
        requireThat(nativeHeader(fd, size, platform, arch) && binaryDigest(fd, size) === approvedDigest, "capture_binary_changed");
        return { ...ok(), artifact: { platform, arch, sha256: approvedDigest } };
      }, { flags: ATOMIC_READ_FLAGS });
    } catch {
      return fail("capture_binary_changed");
    }
  } catch (error) {
    return fixedFailure(error, error.code === "ENOENT" || error.code === "ELOOP" ? "capture_binary_path" : "capture_binary_read");
  }
}

function retainCandidate(root, schema, { manifest, protocolMap }) {
  const dest = join(root, "schema");
  mkdirSync(dest, { mode: 0o700 });
  for (const file of manifest.files) {
    const source = join(schema, file.path);
    const target = join(dest, file.path);
    requireDirectoryChain(dirname(source), "schema_unsafe_file");
    const bytes = readBytes(source, MAX_JSON, true);
    requireThat(sha256(bytes) === file.sha256, "schema_file_digest");
    mkdirSync(dirname(target), { recursive: true, mode: 0o700 });
    writeFileSync(target, bytes, { flag: "wx", mode: 0o600 });
  }
  for (const [name, value] of [["manifest.json", manifest], ["protocol-map.json", protocolMap]]) {
    writeFileSync(join(root, name), `${JSON.stringify(value, null, 2)}\n`, { flag: "wx", mode: 0o600 });
  }
}

function clean(root) {
  if (!root) return true;
  try {
    rmSync(root, { recursive: true, force: true });
    return true;
  } catch {
    return false;
  }
}

// 依赖注入仅供 import 后的合成测试；CLI 从不解析或传入这些依赖。
export async function captureKernel({
  binary, parent, signal, admit = stageBinary, prove, launch, platform = process.platform, arch = process.arch,
  expectedVersion = VERSION, subcommandPrefix = ["app-server"],
}) {
  if (!canonicalPath(binary)) return fail("capture_binary_path");
  if (!captureTarget(platform, arch)) return fail("capture_platform_unsupported");
  const allowedVersions = Array.isArray(expectedVersion)
    ? expectedVersion
    : expectedVersion instanceof Set
      ? [...expectedVersion]
      : typeof expectedVersion === "string"
        ? [expectedVersion]
        : [];
  if (!allowedVersions.length || !allowedVersions.every((value) => typeof value === "string" && value.length > 0)) {
    return fail("capture_version");
  }
  if (!Array.isArray(subcommandPrefix) || !subcommandPrefix.every((arg) => typeof arg === "string" && arg.length > 0)) {
    return fail("capture_staging");
  }
  const prefix = [...subcommandPrefix];
  let root;
  let draft;
  let result;
  const checkSignal = async () => {
    await yieldToSignals();
    requireThat(!signal?.aborted, "capture_interrupted");
  };
  const perform = async () => {
    await checkSignal();
    requireDirectoryChain(parent, "capture_staging");
    const host = lstatSync(parent);
    requireThat(host.uid === process.getuid?.() && (host.mode & 0o022) === 0, "capture_staging");
    root = mkdtempSync(join(parent, "capture-"));
    const copy = join(root, "program");
    const admitted = admit(binary, copy, platform, arch);
    if (!admitted.ok) return admitted;
    await checkSignal();
    const proof = await prove(root, signal);
    if (!proof.ok && [RECLAMATION_UNCONFIRMED, "capture_cleanup"].includes(proof.codes[0])) return proof;
    await checkSignal();
    if (!proof.ok) return fail("capture_isolation_unproven");
    const run = async (args, timeout = 5_000) => {
      await checkSignal();
      const work = mkdtempSync(join(root, "work-"));
      const response = await launch(copy, args(work), work, timeout, signal);
      if (!response.ok && response.codes[0] === RECLAMATION_UNCONFIRMED) return response;
      await checkSignal();
      return response.ok ? response : fail(response.codes[0]);
    };
    const version = await run(() => ["--version"]);
    if (!version.ok) return version;
    if (!allowedVersions.includes(version.stdout.trim())) return fail("capture_version");
    const help = await run(() => [...prefix, "--help"]);
    if (!help.ok) return help;
    if (!/^[ \t]+generate-json-schema(?:[ \t]|\r?$)/m.test(help.stdout)) return fail("capture_generator_unavailable");
    let schema;
    const generated = await run((work) => {
      schema = join(work, "schema");
      mkdirSync(schema, { mode: 0o700 });
      return [...prefix, "generate-json-schema", "--experimental", "--out", schema];
    }, 30_000);
    if (!generated.ok) return generated;
    const candidate = prepareCapture(schema, admitted.artifact);
    if (!candidate.ok) return candidate;
    await checkSignal();
    draft = mkdtempSync(join(parent, "draft-"));
    retainCandidate(draft, schema, candidate);
    return fail("manifest_provenance_pending");
  };
  try {
    result = await perform();
  } catch (error) {
    result = fixedFailure(error, "capture_staging");
  }
  if (result.codes[0] === RECLAMATION_UNCONFIRMED) return result;
  const closed = clean(root);
  await yieldToSignals();
  if (closed && !signal?.aborted && result.codes[0] === "manifest_provenance_pending") {
    try {
      const candidate = join(parent, `candidate-${basename(draft).slice("draft-".length)}`);
      requireThat(!lstatSync(candidate, { throwIfNoEntry: false }), "capture_staging");
      renameSync(draft, candidate);
      return result;
    } catch {
      result = fail("capture_staging");
    }
  }
  const discarded = clean(draft);
  if (!closed || !discarded || result.codes[0] === "capture_cleanup") return fail("capture_cleanup");
  return signal?.aborted ? fail("capture_interrupted") : result;
}

export async function withCaptureSignals(run) {
  const controller = new AbortController();
  const abort = () => controller.abort();
  process.on("SIGINT", abort);
  process.on("SIGTERM", abort);
  try {
    return await run(controller.signal);
  } finally {
    process.off("SIGINT", abort);
    process.off("SIGTERM", abort);
  }
}

async function capture(binary) {
  if (process.env.KAYA_CODEX_P0_BINARY !== "1") return fail("capture_authorization_missing");
  if (!canonicalPath(binary) || binary !== process.env.CODEX_P0_BIN) return fail("capture_binary_path");
  if (!captureTarget(process.platform, process.arch)) return fail("capture_platform_unsupported");
  return withCaptureSignals(async (signal) => {
    const { proveIsolation, launchIsolated } = await import("./codex-schema-isolation.mjs");
    return await captureKernel({
      binary, parent: CAPTURE_PARENT, signal, prove: proveIsolation, launch: launchIsolated,
    });
  });
}

async function main(args) {
  if (args.length === 1 && args[0] === "--check") return checkLock();
  if (args.length === 3 && args[0] === "--capture" && args[1] === "--binary" && args[2]) return capture(args[2]);
  return fail("schema_usage");
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const result = await main(process.argv.slice(2)).catch(() => fail("capture_staging"));
  process.stdout.write(`${JSON.stringify(result)}\n`);
  process.exitCode = result.ok ? 0 : 1;
}
