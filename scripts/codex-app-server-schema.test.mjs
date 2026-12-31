import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import { linkSync, lstatSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, renameSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { captureKernel, checkLock, inspectNativeBinary, prepareCapture, stageBinary, validateManifest } from "./codex-app-server-schema.mjs";
import * as schemaApi from "./codex-app-server-schema.mjs";
import { runMetadataCommand } from "./codex-schema-isolation.mjs";

const script = fileURLToPath(new URL("./codex-app-server-schema.mjs", import.meta.url));
const parent = join(process.platform === "darwin" ? "/private/tmp" : tmpdir(), "kaya-codex-app-server-integrate", "phase0");
const sha = (bytes) => createHash("sha256").update(bytes).digest("hex");
const encode = JSON.stringify;
const artifact = { platform: "darwin", arch: "arm64", sha256: "a".repeat(64) };
const verdict = (code) => ({ ok: false, codes: [code] });
const pass = { ok: true, codes: [] };
const nestedSchema = '{"definitions":{"Thing":{"type":"string"}}}';
const unixOnly = { skip: process.platform === "win32" };
const darwinOnly = { skip: process.platform !== "darwin" || process.arch !== "arm64" };
const unreclaimed = verdict("capture_reclamation_unconfirmed");
// The pre-R18 replay still imports; the old verdict fails the identity assertion.
const checkLockWithIdentity = schemaApi.checkLockWithIdentity ?? checkLock;

async function withFsOverride(method, wrap, callback) {
  const original = fs[method];
  fs[method] = wrap(original);
  syncBuiltinESMExports();
  try { return await callback(); }
  finally {
    fs[method] = original;
    syncBuiltinESMExports();
  }
}

function fixtureManifest() {
  return {
    version: "codex-cli 0.169.0", source_revision: "d".repeat(40), source_status: "verified",
    distribution: "github_release", license: "Apache-2.0", license_sha256: "e".repeat(64), notice_status: "verified",
    artifacts: [{ ...artifact }], schema_sha256: "f".repeat(64),
    files: [{ path: "A.json", sha256: "b".repeat(64) }, { path: "nested/Z.json", sha256: "c".repeat(64) }],
  };
}

function fixtureSchema() {
  const method = (name) => ({ type: "object", required: ["method"], properties: { method: { const: name } } });
  const union = (...oneOf) => ({ oneOf });
  return { definitions: {
    ClientRequest: union({ $ref: "#/definitions/Init" }, method("thread/start"), method("thread/resume"),
      method("turn/start"), method("turn/interrupt"), method("thread/shellCommand"),
      method("config/read"), method("modelProvider/list")),
    ClientNotification: union(method("initialized")),
    ServerRequest: union(method("item/tool/call"), method("vendor/unknown")),
    ServerNotification: union(method("thread/started"), method("turn/started"), method("item/started"),
      method("item/completed"), method("item/agentMessage/delta"), method("turn/completed"),
      method("thread/status/changed")),
    Init: method("initialize"),
    "a/b~c": { $ref: "nested/Z.json#/definitions/Thing" },
    Outer: { $ref: "#/definitions/a~1b~0c" },
  } };
}

function fixtureProtocol(refFor = (type, index) => `A.json#/definitions/${type}/oneOf/${index}`) {
  const entry = (name, type, index, reason_code = "p0_allowed") => ({
    method: name, schema_ref: refFor(type, index),
    allowed: reason_code === "p0_allowed", reason_code,
  });
  return {
    client_requests: [
      entry("config/read", "ClientRequest", 6), entry("initialize", "ClientRequest", 0),
      entry("modelProvider/list", "ClientRequest", 7),
      entry("thread/resume", "ClientRequest", 2),
      entry("thread/shellCommand", "ClientRequest", 5, "shell_denied"),
      entry("thread/start", "ClientRequest", 1), entry("turn/interrupt", "ClientRequest", 4),
      entry("turn/start", "ClientRequest", 3),
    ],
    client_notifications: [entry("initialized", "ClientNotification", 0)],
    server_requests: [
      entry("item/tool/call", "ServerRequest", 0), entry("vendor/unknown", "ServerRequest", 1, "unknown_server_request"),
    ],
    // 与 deriveProtocolMap 一致：按 method 排序，schema_ref 指向 union 分支下标。
    server_notifications: [
      entry("item/agentMessage/delta", "ServerNotification", 4),
      entry("item/completed", "ServerNotification", 3),
      entry("item/started", "ServerNotification", 2),
      entry("thread/started", "ServerNotification", 0),
      entry("thread/status/changed", "ServerNotification", 6),
      entry("turn/completed", "ServerNotification", 5),
      entry("turn/started", "ServerNotification", 1),
    ],
    denied_methods: [
      { direction: "client_requests", ...entry("thread/shellCommand", "ClientRequest", 5, "shell_denied") },
      { direction: "server_requests", ...entry("vendor/unknown", "ServerRequest", 1, "unknown_server_request") },
    ],
  };
}

function temporary(t) {
  mkdirSync(parent, { recursive: true });
  const root = mkdtempSync(join(parent, "schema-test-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  return root;
}

function fixtureLock(t, editSchema = () => {}, editProtocol = () => {}) {
  const root = temporary(t);
  const schema = fixtureSchema();
  const protocol = fixtureProtocol();
  editSchema(schema);
  editProtocol(protocol);
  const a = encode(schema);
  const z = nestedSchema;
  mkdirSync(join(root, "schema", "nested"), { recursive: true });
  writeFileSync(join(root, "schema", "nested", "Z.json"), z);
  writeFileSync(join(root, "schema", "A.json"), a);
  const manifest = fixtureManifest();
  manifest.files[0].sha256 = sha(a);
  manifest.files[1].sha256 = sha(z);
  manifest.schema_sha256 = sha(`[["A.json","${sha(a)}"],["nested/Z.json","${sha(z)}"]]`);
  writeFileSync(join(root, "manifest.json"), encode(manifest));
  writeFileSync(join(root, "protocol-map.json"), encode(protocol));
  return root;
}

const releaseBundle = "codex_app_server_protocol.schemas.json";
const releaseV2Bundle = "codex_app_server_protocol.v2.schemas.json";
const draft07 = "http://json-schema.org/draft-07/schema#";

function fixtureReleaseLock(t, editSchemas = () => {}) {
  const root = temporary(t);
  const { definitions: { Init, ClientRequest, ClientNotification, ServerRequest, ServerNotification } } = fixtureSchema();
  ClientRequest.oneOf.push({ type: "object", required: ["method"], properties: { method: { const: "command/exec" } } });
  ServerNotification.oneOf.push({ type: "object", required: ["method"], properties: { method: { enum: ["vendor/event"] } } });
  ServerNotification.properties = { emittedAtMs: { type: "integer", format: "int64", description: "Synthetic timestamp" } };
  const project = (envelope) => ({ $schema: draft07, ...structuredClone(envelope) });
  const v2 = { Init, ClientRequest: project(ClientRequest), ServerNotification: project(ServerNotification) };
  v2.ClientRequest.oneOf.reverse();
  v2.ServerNotification.oneOf.reverse();
  delete v2.ServerNotification.properties.emittedAtMs.description;
  const schemas = {
    "ClientRequest.json": { ...ClientRequest, $schema: draft07, definitions: { Init } },
    "ClientNotification.json": { ...ClientNotification, $schema: draft07 },
    "ServerRequest.json": { ...ServerRequest, $schema: draft07 },
    "ServerNotification.json": { ...ServerNotification, $schema: draft07 },
    [releaseBundle]: { definitions: {
      Init, ClientRequest: project(ClientRequest), ClientNotification: project(ClientNotification),
      ServerRequest: project(ServerRequest), ServerNotification: project(ServerNotification),
    } },
    [releaseV2Bundle]: { definitions: v2 },
  };
  editSchemas(schemas);
  const files = Object.keys(schemas).sort().map((path) => {
    const bytes = encode(schemas[path]);
    const target = join(root, "schema", path);
    mkdirSync(dirname(target), { recursive: true });
    writeFileSync(target, bytes);
    return { path, sha256: sha(bytes) };
  });
  const manifest = { ...fixtureManifest(), files, schema_sha256: sha(encode(files.map((file) => [file.path, file.sha256]))) };
  const protocol = fixtureProtocol((type, index) => `${type}.json#/oneOf/${index}`);
  const command = {
    method: "command/exec", schema_ref: "ClientRequest.json#/oneOf/8", allowed: false, reason_code: "shell_denied",
  };
  const event = {
    method: "vendor/event", schema_ref: "ServerNotification.json#/oneOf/7", allowed: false, reason_code: "method_not_allowlisted",
  };
  protocol.client_requests.unshift(command);
  protocol.server_notifications.push(event);
  protocol.denied_methods.unshift({ direction: "client_requests", ...command });
  protocol.denied_methods.push({ direction: "server_notifications", ...event });
  writeFileSync(join(root, "manifest.json"), encode(manifest));
  writeFileSync(join(root, "protocol-map.json"), encode(protocol));
  return { root, manifest, protocol };
}

test("real-link server notifications are allowlisted in the pinned protocol map", () => {
  const protocol = JSON.parse(readFileSync(
    fileURLToPath(new URL("../tests/fixtures/codex-app-server/v0.169.0/protocol-map.json", import.meta.url)), "utf8"));
  // P0 真实链路与 live 闭集：9 条严格验形并投影为事件的官方通知。
  const projected = [
    "thread/started",
    "thread/status/changed",
    "turn/started",
    "item/started",
    "item/completed",
    "item/agentMessage/delta",
    "turn/completed",
    "error",
    "thread/tokenUsage/updated",
  ];
  for (const method of projected) {
    const row = protocol.server_notifications.find((entry) => entry.method === method);
    assert.ok(row, `${method} must be registered in the pinned map`);
    assert.equal(row.allowed, true, `${method} must be allowlisted`);
    assert.equal(row.reason_code, "p0_allowed", `${method} must carry the fixed allowed reason`);
    assert.equal(protocol.denied_methods.some((entry) => entry.method === method), false,
      `${method} must not stay on the denied list`);
  }
  // 10 条严格验形后零内容忽略的官方通知（不生成事件、不记录内容）。
  const ignored = [
    ["remoteControl/status/changed", "ignored_remote_control_status"],
    ["warning", "ignored_warning"],
    ["account/rateLimits/updated", "ignored_account_rate_limits"],
    ["thread/readState/changed", "ignored_thread_read_state_changed"],
    ["thread/goal/cleared", "ignored_thread_goal_cleared"],
    ["deprecationNotice", "ignored_deprecation_notice"],
    ["thread/settings/updated", "ignored_thread_settings_updated"],
    ["item/reasoning/summaryPartAdded", "ignored_reasoning_summary_part_added"],
    ["item/reasoning/summaryTextDelta", "ignored_reasoning_summary_text_delta"],
    ["item/reasoning/textDelta", "ignored_reasoning_text_delta"],
  ];
  for (const [method, reason] of ignored) {
    const row = protocol.server_notifications.find((entry) => entry.method === method);
    assert.ok(row, `${method} must be registered in the pinned map`);
    assert.equal(row.allowed, true, `${method} must be registered as validated-then-ignored`);
    assert.equal(row.reason_code, reason, `${method} must carry fixed reason ${reason}`);
    assert.equal(protocol.denied_methods.some((entry) => entry.method === method), false,
      `${method} must not stay on the denied list`);
  }
  // 精确闭集：除上述 9 + 10 条外，不得多放行任何 server notification。
  const allowedMethods = protocol.server_notifications
    .filter((entry) => entry.allowed)
    .map((entry) => entry.method)
    .sort();
  assert.deepEqual(
    allowedMethods,
    [...projected, ...ignored.map(([method]) => method)].sort(),
  );
  // configWarning、guardianWarning、turn/diff/updated、shell/commandExecution 等保持拒绝。
  for (const method of ["configWarning", "guardianWarning", "turn/diff/updated", "item/commandExecution/outputDelta"]) {
    const row = protocol.server_notifications.find((entry) => entry.method === method);
    assert.ok(row, `${method} must stay registered as denied`);
    assert.equal(row.allowed, false, `${method} must remain denied`);
    assert.equal(row.reason_code, "method_not_allowlisted");
  }
});

test("config probe methods are allowlisted in the pinned protocol map", () => {
  const protocol = JSON.parse(readFileSync(
    fileURLToPath(new URL("../tests/fixtures/codex-app-server/v0.169.0/protocol-map.json", import.meta.url)), "utf8"));
  const read = protocol.client_requests.find((row) => row.method === "config/read");
  const list = protocol.client_requests.find((row) => row.method === "modelProvider/list");
  assert.equal(read.allowed, true);
  assert.equal(list.allowed, true);
  assert.equal(protocol.denied_methods.some((row) => row.method === "config/read"), false);
  assert.equal(protocol.denied_methods.some((row) => row.method === "modelProvider/list"), false);
});

test("ignored server notification registers allowed with a fixed ignored reason", (t) => {
  const pushRemoteControl = (envelope) => {
    envelope.oneOf.push({
      type: "object",
      required: ["method"],
      properties: { method: { const: "remoteControl/status/changed" } },
    });
  };
  const { root } = fixtureReleaseLock(t, (schemas) => {
    pushRemoteControl(schemas["ServerNotification.json"]);
    pushRemoteControl(schemas[releaseBundle].definitions.ServerNotification);
    pushRemoteControl(schemas[releaseV2Bundle].definitions.ServerNotification);
  });
  const captured = prepareCapture(join(root, "schema"), artifact);
  assert.deepEqual({ ok: captured.ok, codes: captured.codes }, pass);
  const entry = captured.protocolMap.server_notifications
    .find(({ method }) => method === "remoteControl/status/changed");
  assert.equal(entry.allowed, true, "the only ignored notification is registered as allowed");
  assert.equal(entry.reason_code, "ignored_remote_control_status");
  assert.equal(
    captured.protocolMap.denied_methods.some(({ method }) => method === "remoteControl/status/changed"),
    false,
    "an ignored notification must not stay on the denied list",
  );
  const turn = captured.protocolMap.server_notifications.find(({ method }) => method === "turn/completed");
  assert.equal(turn.reason_code, "p0_allowed", "allowlisted semantics of turn/completed are unchanged");
});

test("release shape: prepareCapture binds standalone refs despite reordered bundle projections", (t) => {
  const { root, manifest, protocol } = fixtureReleaseLock(t);
  const candidate = prepareCapture(join(root, "schema"), artifact);
  assert.deepEqual({ ok: candidate.ok, codes: candidate.codes }, pass);
  assert.deepEqual(candidate.protocolMap, protocol);
  assert.deepEqual(candidate.manifest.files, manifest.files);
  assert.equal(candidate.manifest.schema_sha256, manifest.schema_sha256);
});

test("release shape: checkLock accepts canonical bindings and rejects valid but forged bundle refs", (t) => {
  const { root, protocol } = fixtureReleaseLock(t);
  assert.deepEqual(checkLock(root), pass);
  const path = join(root, "protocol-map.json");
  for (const ref of [
    `${releaseBundle}#/definitions/ClientRequest/oneOf/0`,
    `${releaseV2Bundle}#/definitions/ClientRequest/oneOf/6`,
  ]) {
    protocol.client_requests.find(({ method }) => method === "initialize").schema_ref = ref;
    writeFileSync(path, encode(protocol));
    assert.deepEqual(checkLock(root), verdict("protocol_map"));
  }
});

function qualifyReleaseBundles(schemas) {
  Object.assign(schemas[releaseBundle], { title: "CodexAppServerProtocol", type: "object", $schema: draft07 });
  Object.assign(schemas[releaseV2Bundle], { title: "CodexAppServerProtocolV2", type: "object", $schema: draft07 });
}

for (const [entry, run] of [
  ["prepareCapture", (root) => prepareCapture(join(root, "schema"), artifact)],
  ["checkLock", checkLock],
]) {
  for (const [name, edit] of [
    ["full ordinary definition", (s) => {
      const { definitions } = s[releaseBundle];
      definitions.Init = { ...definitions.Init, $schema: draft07, title: "DifferentTitle" };
    }],
    ["full v2 unreferenced ordinary definition", (s) => {
      s[releaseBundle].definitions.v2 = { Unreferenced_V2: { $schema: draft07, type: "string" } };
    }],
    ["v2 ordinary definition", (s) => {
      s[releaseV2Bundle].definitions.ExtraType = { $schema: draft07, type: "string" };
    }],
  ]) {
    test(`R2 bundle ${entry} accepts ${name}`, (t) => {
      const { root, manifest, protocol } = fixtureReleaseLock(t, (s) => {
        qualifyReleaseBundles(s);
        edit(s);
      });
      const result = run(root);
      assert.deepEqual({ ok: result.ok, codes: result.codes }, pass);
      if (entry === "prepareCapture") {
        assert.deepEqual(result.protocolMap, protocol);
        assert.deepEqual(result.manifest.files, manifest.files);
        assert.equal(result.manifest.schema_sha256, manifest.schema_sha256);
      }
    });
  }

  for (const [name, edit, code = "protocol_schema"] of [
    ["a deep $defs dialect", (s) => {
      s[releaseBundle].definitions.ExtraType = { $schema: draft07, $defs: { Nested: { $schema: draft07 } } };
    }],
    ["an unreferenced v2 descendant dialect", (s) => {
      s[releaseBundle].definitions.v2 = { ExtraType: { properties: { value: { $schema: draft07 } } } };
    }],
    ["an ordinary definition with the wrong dialect", (s) => {
      s[releaseBundle].definitions.ExtraType = { $schema: "urn:synthetic" };
    }],
    ["an unreferenced v2 definition with the wrong dialect", (s) => {
      s[releaseBundle].definitions.v2 = { ExtraType: { $schema: "urn:synthetic" } };
    }],
    ["a matching basename under a subdirectory", (s) => {
      const { title, type, $schema } = s[releaseBundle];
      s[`nested/${releaseBundle}`] = { title, type, $schema, definitions: { ExtraType: { $schema: draft07 } } };
    }],
    ["a forged root title", (s) => {
      s[releaseV2Bundle].definitions.ExtraType = { $schema: draft07 };
      s[releaseV2Bundle].title = "CodexAppServerProtocol";
    }],
    ["a non-object root type", (s) => {
      s[releaseBundle].definitions.ExtraType = { $schema: draft07 };
      s[releaseBundle].type = "string";
    }],
    ["a root without its own dialect", (s) => {
      s[releaseBundle].definitions.ExtraType = { $schema: draft07 };
      delete s[releaseBundle].$schema;
    }],
    ["the full v2 namespace's own dialect", (s) => {
      s[releaseBundle].definitions.v2 = { $schema: draft07, ExtraType: { type: "string" } };
    }],
    ["a non-generated name in the full v2 namespace", (s) => {
      s[releaseBundle].definitions.v2 = { lowerCase: { $schema: draft07 } };
    }],
    ["a v2-only bundle namespace definition reached by $ref", (s) => {
      s[releaseV2Bundle].definitions.v2 = { ExtraType: { $schema: draft07 } };
      s[releaseV2Bundle].definitions.Alias = { $ref: "#/definitions/v2/ExtraType" };
    }],
    ...["ClientRequest", "ClientNotification", "ServerRequest", "ServerNotification"].map((type) =>
      [`a full v2 namespace ${type} dialect`, (s) => {
        s[releaseBundle].definitions.v2 = { [type]: { $schema: draft07, oneOf: s[`${type}.json`].oneOf } };
      }]),
    ["a dangling full v2 namespace reference", (s) => {
      s[releaseBundle].definitions.v2 = { ExtraType: { $schema: draft07, $ref: "#/definitions/v2/Missing" } };
    }, "schema_reference"],
    ...[true, false].map((withDialect) =>
      [`a v2 ServerRequest projection ${withDialect ? "with" : "without"} a dialect`, (s) => {
        s[releaseV2Bundle].definitions.ServerRequest = {
          ...(withDialect && { $schema: draft07 }), oneOf: s["ServerRequest.json"].oneOf,
        };
      }]),
  ]) {
    test(`R2 bundle ${entry} rejects ${name}`, (t) => {
      const { root } = fixtureReleaseLock(t, (s) => {
        qualifyReleaseBundles(s);
        edit(s);
      });
      assert.deepEqual(run(root), verdict(code));
    });
  }
}

test("legacy envelope aliases resolving to the same address still deduplicate without projections", (t) => {
  const root = fixtureLock(t, (schema) => {
    schema.$defs = { ClientRequest: { $ref: "#/definitions/ClientRequest" } };
  });
  assert.deepEqual(checkLock(root), pass);
  assert.deepEqual(prepareCapture(join(root, "schema"), artifact).protocolMap, fixtureProtocol());
});

test("legacy envelopes at different addresses still conflict without projections", (t) => {
  const root = fixtureLock(t, (schema) => {
    schema.$defs = { ClientRequest: schema.definitions.ClientRequest };
  });
  assert.deepEqual(prepareCapture(join(root, "schema"), artifact), verdict("protocol_schema"));
  assert.deepEqual(checkLock(root), verdict("protocol_schema"));
});

test("release shape: notification timestamp wrapper is optional and works without a projection", (t) => {
  const root = fixtureLock(t, ({ definitions }) => {
    definitions.ServerNotification.properties = { emittedAtMs: { type: "integer", format: "int64" } };
  });
  assert.deepEqual(checkLock(root), pass);
  assert.deepEqual(prepareCapture(join(root, "schema"), artifact).protocolMap, fixtureProtocol());
});

test("release shape rejects a nested payload dialect even without projections", (t) => {
  const root = fixtureLock(t, ({ definitions }) => {
    definitions.Init.properties.params = { $schema: draft07, type: "object" };
  });
  assert.deepEqual(prepareCapture(join(root, "schema"), artifact), verdict("protocol_schema"));
  assert.deepEqual(checkLock(root), verdict("protocol_schema"));
});

for (const [name, payload] of [
  ["properties", { type: "object", properties: { $schema: { type: "string" } } }],
  ["definitions", { definitions: { $schema: { type: "string" } } }],
  ["$defs", { $defs: { $schema: { type: "string" } } }],
  ["patternProperties", { patternProperties: { $schema: { type: "string" } } }],
  ["dependencies", { dependencies: { $schema: ["peer"], peer: { dependencies: { $schema: { type: "object" } } } } }],
  ["annotations and instance data", {
    default: { $schema: "urn:synthetic", properties: { value: { $schema: draft07 } } },
    examples: [{ $schema: draft07, $ref: "#/definitions/Init/properties/params/default" }],
    const: { $schema: null },
    enum: [{ $schema: null }],
  }],
]) {
  for (const [entry, check] of [
    ["prepareCapture", (root) => {
      const candidate = prepareCapture(join(root, "schema"), artifact);
      assert.deepEqual({ ok: candidate.ok, codes: candidate.codes }, pass);
      assert.deepEqual(candidate.protocolMap, fixtureProtocol());
    }],
    ["checkLock", (root) => assert.deepEqual(checkLock(root), pass)],
  ]) {
    test(`${entry} accepts $schema keys in ${name} that are not dialects`, (t) => {
      const root = fixtureLock(t, ({ definitions }) => { definitions.Init.properties.params = payload; });
      check(root);
    });
  }
}

const nestedDialect = { $schema: draft07, type: "object" };
for (const [name, payload] of [
  ...["properties", "definitions", "$defs", "patternProperties", "dependencies"]
    .map((keyword) => [`${keyword} entry named $schema`, { [keyword]: { $schema: nestedDialect } }]),
  ...["items", "allOf", "anyOf", "oneOf"]
    .map((keyword) => [`${keyword} array entry`, { [keyword]: [nestedDialect] }]),
  ...["items", "additionalItems", "contains", "additionalProperties", "propertyNames", "if", "then", "else", "not"]
    .map((keyword) => [`${keyword} subschema`, { [keyword]: nestedDialect }]),
  ["target of a schema $ref", {
    default: nestedDialect,
    allOf: [{ $ref: "#/definitions/Init/properties/params/default" }],
  }],
]) {
  test(`dialect scope rejects $schema declarations: ${name}`, (t) => {
    const root = fixtureLock(t, ({ definitions }) => { definitions.Init.properties.params = payload; });
    assert.deepEqual(prepareCapture(join(root, "schema"), artifact), verdict("protocol_schema"));
    assert.deepEqual(checkLock(root), verdict("protocol_schema"));
  });
}

test("dialect scope still scans instance data for $ref and reserved keywords", (t) => {
  for (const defaultValue of [{ $ref: "#/definitions/Missing" }, { $id: "urn:synthetic" }]) {
    const root = fixtureLock(t, ({ definitions }) => {
      definitions.Init.properties.params = { default: { $schema: draft07, ...defaultValue } };
    });
    assert.deepEqual(prepareCapture(join(root, "schema"), artifact), verdict("schema_reference"));
    assert.deepEqual(checkLock(root), verdict("schema_reference"));
  }
});

for (const [name, edit] of [
  ["missing standalone", (s) => { delete s["ClientNotification.json"]; }],
  ["nested standalone", (s) => {
    s["nested/ClientNotification.json"] = s["ClientNotification.json"];
    delete s["ClientNotification.json"];
  }],
  ["redirected standalone", (s) => {
    s["ClientNotification.json"] = { $ref: `${releaseBundle}#/definitions/ClientNotification` };
  }],
  ["projection in another file", (s) => {
    s["other.json"] = { definitions: { ClientNotification: { oneOf: s["ClientNotification.json"].oneOf } } };
  }],
  ["projection at matching basename under a subdirectory", (s) => {
    s[`nested/${releaseBundle}`] = { definitions: { ClientNotification: { oneOf: s["ClientNotification.json"].oneOf } } };
  }],
  ["projection in $defs", (s) => {
    s[releaseBundle].$defs = { ClientNotification: { oneOf: s["ClientNotification.json"].oneOf } };
  }],
  ["same-address extra alias", (s) => {
    s["other.json"] = { definitions: { ClientNotification: { $ref: "ClientNotification.json" } } };
  }],
  ["redirected projection", (s) => {
    s[releaseBundle].definitions.ClientNotification = { $ref: "ClientNotification.json" };
  }],
  ["non-union projection", (s) => {
    s[releaseBundle].definitions.ClientNotification = s["ClientNotification.json"].oneOf[0];
  }],
  ["null projection", (s) => { s[releaseBundle].definitions.ClientNotification = null; }],
  ["null projection branch", (s) => { s[releaseBundle].definitions.ClientNotification.oneOf[0] = null; }],
  ["null projection tag", (s) => {
    s[releaseBundle].definitions.ClientNotification.oneOf[0].properties.method = null;
  }],
  ["changed denied projection method", (s) => {
    s[releaseV2Bundle].definitions.ClientRequest.oneOf[0].properties.method.const = "vendor/unknown";
  }],
  ["duplicate projection method with unchanged set", (s) => {
    const branches = s[releaseV2Bundle].definitions.ServerNotification.oneOf;
    branches.push(branches[0]);
  }],
  ["unsupported projection assertion", (s) => { s[releaseBundle].definitions.ClientNotification.not = {}; }],
  ["unsupported projection branch assertion", (s) => {
    s[releaseBundle].definitions.ClientNotification.oneOf[0].additionalProperties = false;
  }],
  ["unsupported projection tag assertion", (s) => {
    s[releaseBundle].definitions.ClientNotification.oneOf[0].properties.method.not = {};
  }],
  ["wrong projection dialect", (s) => { s[releaseBundle].definitions.ClientNotification.$schema = "urn:synthetic"; }],
  ["wrong standalone dialect", (s) => { s["ServerNotification.json"].$schema = "urn:synthetic"; }],
  ["draft-07 on a projection branch", (s) => {
    s[releaseBundle].definitions.ClientNotification.oneOf[0].$schema = draft07;
  }],
  ["draft-07 on a projection tag", (s) => {
    s[releaseBundle].definitions.ClientNotification.oneOf[0].properties.method.$schema = draft07;
  }],
  ["draft-07 in a payload", (s) => {
    s["ServerNotification.json"].oneOf[0].properties.params = { $schema: draft07, type: "object" };
  }],
]) {
  test(`release shape rejects ${name}`, (t) => {
    const { root } = fixtureReleaseLock(t, edit);
    assert.deepEqual(prepareCapture(join(root, "schema"), artifact), verdict("protocol_schema"));
    assert.deepEqual(checkLock(root), verdict("protocol_schema"));
  });
}

test("release shape still checks $ref closure through projection payloads", (t) => {
  const { root } = fixtureReleaseLock(t, (s) => {
    s[releaseBundle].definitions.ClientNotification.oneOf[0].properties.params = { $ref: "#/definitions/Missing" };
  });
  assert.deepEqual(prepareCapture(join(root, "schema"), artifact), verdict("schema_reference"));
  assert.deepEqual(checkLock(root), verdict("schema_reference"));
});

for (const [name, edit] of [
  ["wrong name", (s) => { s.properties = { timestamp: s.properties.emittedAtMs }; }],
  ["additional property", (s) => { s.properties.extra = { type: "string" }; }],
  ["wrong type", (s) => { s.properties.emittedAtMs.type = "number"; }],
  ["wrong format", (s) => { s.properties.emittedAtMs.format = "int32"; }],
  ["non-string description", (s) => { s.properties.emittedAtMs.description = 1; }],
  ["required field", (s) => { s.required = ["emittedAtMs"]; }],
  ["extra constraint", (s) => { s.properties.emittedAtMs.minimum = 0; }],
  ["reference", (s) => { s.properties.emittedAtMs.$ref = "#/definitions/Init"; }],
]) {
  test(`release shape rejects a notification timestamp with ${name}`, (t) => {
    const { root } = fixtureReleaseLock(t, (s) => edit(s[releaseBundle].definitions.ServerNotification));
    assert.deepEqual(prepareCapture(join(root, "schema"), artifact), verdict("protocol_schema"));
    assert.deepEqual(checkLock(root), verdict("protocol_schema"));
  });
}

test("release shape rejects a timestamp wrapper on another direction", (t) => {
  const { root } = fixtureReleaseLock(t, (s) => {
    s[releaseBundle].definitions.ClientNotification.properties = s["ServerNotification.json"].properties;
  });
  assert.deepEqual(prepareCapture(join(root, "schema"), artifact), verdict("protocol_schema"));
  assert.deepEqual(checkLock(root), verdict("protocol_schema"));
});

test("manifest accepts a fully specified release lock", () => {
  assert.deepEqual(validateManifest(fixtureManifest()), pass);
});

test("manifest rejects version drift", () => {
  assert.deepEqual(validateManifest({ ...fixtureManifest(), version: "codex-cli 0.168.0" }), verdict("manifest_version"));
});

test("manifest rejects pending source, distribution, license or NOTICE", () => {
  for (const key of ["source_status", "distribution", "license", "notice_status"]) {
    assert.deepEqual(validateManifest({ ...fixtureManifest(), [key]: "pending" }), verdict("manifest_provenance_pending"));
  }
});

test("manifest rejects invalid provenance hashes and unknown or missing fields", () => {
  assert.deepEqual(validateManifest({ ...fixtureManifest(), license_sha256: null }), verdict("manifest_provenance"));
  assert.deepEqual(validateManifest({ ...fixtureManifest(), source_revision: "main" }), verdict("manifest_provenance"));
  assert.deepEqual(validateManifest({ ...fixtureManifest(), payload: "synthetic" }), verdict("manifest_fields"));
  const value = fixtureManifest();
  delete value.source_revision;
  assert.deepEqual(validateManifest(value), verdict("manifest_fields"));
});

test("manifest rejects unsupported or duplicated artifact targets", () => {
  const candidate = fixtureManifest();
  candidate.artifacts[0].platform = "win32";
  assert.deepEqual(validateManifest(candidate), verdict("manifest_artifacts"));
  const duplicate = fixtureManifest();
  duplicate.artifacts.push({ ...duplicate.artifacts[0] });
  assert.deepEqual(validateManifest(duplicate), verdict("manifest_artifacts"));
});

test("manifest rejects sparse file and artifact arrays", () => {
  assert.deepEqual(validateManifest({ ...fixtureManifest(), files: new Array(1) }), verdict("manifest_schema"));
  assert.deepEqual(validateManifest({ ...fixtureManifest(), artifacts: new Array(1) }), verdict("manifest_artifacts"));
});

test("manifest rejects unsafe, duplicate, case-colliding and unsorted schema paths", () => {
  for (const path of ["../A.json", "nested/../A.json", "/A.json", "C:/A.json", "nested\\A.json", "%2e%2e/A.json", "con.json"]) {
    const value = fixtureManifest();
    value.files[0].path = path;
    assert.deepEqual(validateManifest(value), verdict("manifest_schema_path"));
  }
  const value = fixtureManifest();
  value.files[1].path = "A.json";
  assert.deepEqual(validateManifest(value), verdict("manifest_schema_duplicate"));
  value.files[1].path = "a.json";
  assert.deepEqual(validateManifest(value), verdict("manifest_schema_duplicate"));
  value.files.reverse();
  value.files[0].path = "nested/Z.json";
  assert.deepEqual(validateManifest(value), verdict("manifest_schema_order"));
});

test("offline lock checks schema bytes, relative references and the four method directions without writing", (t) => {
  const root = fixtureLock(t);
  const before = readFileSync(join(root, "manifest.json"));
  assert.deepEqual(checkLock(root), pass);
  assert.equal(readFileSync(join(root, "manifest.json")).equals(before), true);
});

test("R18 identity hashes the manifest bytes used for validation without reopening it", async (t) => {
  const root = fixtureLock(t);
  const path = join(root, "manifest.json");
  const replacement = join(root, "replacement.json");
  const original = readFileSync(path);
  writeFileSync(replacement, Buffer.concat([original, Buffer.from("\n")]));
  const { version, source_revision, license_sha256, schema_sha256, artifacts } = JSON.parse(original);
  let opens = 0;
  await withFsOverride("openSync", (open) => (file, ...args) => {
    if (file === path) opens += 1;
    if (file === join(root, "protocol-map.json")) renameSync(replacement, path);
    return open(file, ...args);
  }, () => {
    assert.deepEqual(checkLockWithIdentity(root), {
      ...pass, identity: { version, source_revision, manifest_sha256: sha(original), license_sha256, schema_sha256, artifacts,
        notice_sha256: "9d71575ecfd9a843fc1677b0efb08053c6ba9fd686a0de1a6f5382fd3c220915" },
    });
  });
  assert.equal(opens, 1);
  const changed = readFileSync(path);
  assert.notEqual(sha(changed), sha(original));
  assert.deepEqual(checkLock(root), pass);
  assert.equal(checkLockWithIdentity(root).identity.manifest_sha256, sha(changed));
});

test("R18 identity never projects a failed manifest, schema closure or protocol map", (t) => {
  const root = fixtureLock(t, (schema) => { schema.definitions.Outer.$ref = "#/definitions/Missing"; });
  assert.deepEqual(checkLockWithIdentity(root), verdict("schema_reference"));
  const valid = fixtureLock(t, undefined, (map) => { map.denied_methods = []; });
  assert.deepEqual(checkLockWithIdentity(valid), verdict("protocol_map"));
  const path = join(valid, "manifest.json");
  const manifest = JSON.parse(readFileSync(path));
  writeFileSync(path, encode({ ...manifest, notice_status: "pending" }));
  assert.deepEqual(checkLockWithIdentity(valid), verdict("manifest_provenance_pending"));
  assert.deepEqual(checkLockWithIdentity(join(valid, "absent")), verdict("schema_lock_missing"));
});

test("offline lock accepts a hard-linked schema only while its bytes match", (t) => {
  const root = fixtureLock(t);
  assert.deepEqual(checkLock(root), pass);
  const alias = join(root, "schema-alias");
  linkSync(join(root, "schema", "A.json"), alias);
  assert.deepEqual(checkLock(root), pass);
  writeFileSync(alias, "{}");
  assert.deepEqual(checkLock(root), verdict("schema_file_digest"));
});

test("offline lock rejects lexical and fragment reference escapes", (t) => {
  for (const ref of ["../outside.json", "/A.json", "https://invalid.example/A.json", "nested/%2e%2e/A.json",
    "#/definitions/Missing", "#/definitions/toString", "#/definitions/ClientRequest/oneOf/00", "#/definitions/ClientRequest/oneOf/length",
    "#/definitions/a~2b", "nested/Z.json#/definitions/Missing", "#/definitions/Init/type"]) {
    const root = fixtureLock(t, (schema) => { schema.definitions.Outer.$ref = ref; });
    assert.deepEqual(checkLock(root), verdict("schema_reference"));
  }
});

for (const [suffix, ref] of [
  ["/.", "A.json/."],
  ["/..", "A.json/nested/..#/definitions/Init"],
]) {
  test(`offline lock rejects a reference ending in ${suffix} instead of treating it as a file`, (t) => {
    const root = fixtureLock(t, ({ definitions }) => { definitions.Outer.$ref = ref; });
    assert.deepEqual(checkLock(root), verdict("schema_reference"));
  });
}

test("offline lock accepts interior relative dot segments in a file reference", (t) => {
  const root = fixtureLock(t, ({ definitions }) => {
    definitions.Outer.$ref = "nested/.././A.json#/definitions/Init";
  });
  assert.deepEqual(checkLock(root), pass);
});

test("offline lock rejects schema reference scopes outside its supported closed form", (t) => {
  for (const keyword of ["$id", "$dynamicRef", "$recursiveRef"]) {
    const root = fixtureLock(t, (schema) => { schema.definitions.Outer[keyword] = "synthetic"; });
    assert.deepEqual(checkLock(root), verdict("schema_reference"));
  }
});

test("offline lock rejects schema directory, component and file symlinks", { skip: process.platform === "win32" }, (t) => {
  for (const path of ["schema", "schema/nested", "schema/nested/Z.json", "manifest.json", "protocol-map.json"]) {
    const root = fixtureLock(t);
    const target = join(root, path);
    renameSync(target, `${target}.target`);
    symlinkSync(`${target}.target`, target);
    assert.deepEqual(checkLock(root), verdict("schema_unsafe_file"));
  }
});

test("offline lock rejects unlisted or missing schema files", (t) => {
  const root = fixtureLock(t);
  writeFileSync(join(root, "schema", "extra.json"), "{}");
  assert.deepEqual(checkLock(root), verdict("schema_inventory"));
  rmSync(join(root, "schema", "extra.json"));
  rmSync(join(root, "schema", "nested", "Z.json"));
  assert.deepEqual(checkLock(root), verdict("schema_inventory"));
});

test("offline lock distinguishes file and overall hash drift", (t) => {
  const root = fixtureLock(t);
  const manifestPath = join(root, "manifest.json");
  const manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
  manifest.schema_sha256 = "0".repeat(64);
  writeFileSync(manifestPath, encode(manifest));
  assert.deepEqual(checkLock(root), verdict("schema_digest"));
  writeFileSync(join(root, "schema", "nested", "Z.json"), "{}");
  assert.deepEqual(checkLock(root), verdict("schema_file_digest"));
});

test("offline lock rejects duplicate provenance and protocol keys", (t) => {
  for (const [file, start, code] of [
    ["manifest.json", '{"source_status":"pending",', "manifest_json"],
    ["protocol-map.json", '{"server_requests":null,', "protocol_json"],
  ]) {
    const root = fixtureLock(t);
    const path = join(root, file);
    writeFileSync(path, start + readFileSync(path, "utf8").slice(1));
    assert.deepEqual(checkLock(root), verdict(code));
  }
});

test("offline lock rejects an allow flip for shell, unknown requests or mismatched direction references", (t) => {
  for (const edit of [
    (map) => { map.client_requests[4].allowed = true; },
    (map) => { map.server_requests[1].allowed = true; },
    (map) => { map.client_notifications[0].schema_ref = map.client_requests[0].schema_ref; },
    (map) => { map.denied_methods.pop(); },
    (map) => { map.server_requests[0].extra = "synthetic"; },
  ]) assert.deepEqual(checkLock(fixtureLock(t, undefined, edit)), verdict("protocol_map"));
});

test("offline lock rejects missing required methods before admitting a map", (t) => {
  const root = fixtureLock(t, (schema) => { schema.definitions.ServerNotification.oneOf[0].properties.method.const = "vendor/event"; });
  assert.deepEqual(checkLock(root), verdict("protocol_required"));
});

for (const [layer, select] of [
  ["union envelope", ({ ClientRequest }) => ClientRequest],
  ["referenced branch", ({ Init }) => Init],
  ["method tag", ({ Init }) => Init.properties.method],
]) {
  test(`offline lock rejects an unsupported assertion on the ${layer}`, (t) => {
    const root = fixtureLock(t, ({ definitions }) => { select(definitions).not = {}; });
    assert.deepEqual(checkLock(root), verdict("protocol_schema"));
  });
}

test("offline lock rejects a method tag type that contradicts the string method", (t) => {
  const root = fixtureLock(t, ({ definitions }) => { definitions.Init.properties.method.type = "number"; });
  assert.deepEqual(checkLock(root), verdict("protocol_schema"));
});

test("offline lock accepts annotated envelopes and branches with compatible string method tags", (t) => {
  const root = fixtureLock(t, ({ definitions }) => {
    definitions.ClientRequest.title = "Synthetic request";
    definitions.Init.description = "Synthetic branch";
    definitions.Init.properties.method = { type: "string", const: "initialize", enum: ["initialize"] };
  });
  assert.deepEqual(checkLock(root), pass);
});

test("candidate capture retains proven schema and explicitly pending provenance", (t) => {
  const root = fixtureLock(t, (schema) => {
    schema.definitions.ClientRequest.oneOf.push({
      type: "object", required: ["method"], properties: { method: { enum: ["thread/compact/start"] } },
    });
  });
  const candidate = prepareCapture(join(root, "schema"), artifact);
  assert.equal(candidate.ok, true);
  assert.equal(candidate.manifest.source_revision === null && candidate.manifest.license_sha256 === null, true);
  assert.deepEqual(validateManifest(candidate.manifest), verdict("manifest_provenance_pending"));
  assert.equal(candidate.protocolMap.client_requests.some((entry) => entry.method === "thread/compact/start" && entry.allowed), true);
  assert.equal(candidate.protocolMap.client_requests.some((entry) => entry.method === "thread/memory/read"), false);
  const expected = JSON.parse(readFileSync(join(root, "manifest.json"), "utf8"));
  assert.equal(candidate.manifest.schema_sha256 === expected.schema_sha256, true);
});

test("native inspection hashes matching Mach-O and PE headers and rejects wrong targets and shims", (t) => {
  const input = join(temporary(t), "native-fixture");
  const mach = Buffer.alloc(32);
  mach.writeUInt32LE(0xfeedfacf, 0);
  mach.writeUInt32LE(0x0100000c, 4);
  mach.writeUInt32LE(2, 12);
  writeFileSync(input, mach);
  assert.deepEqual(inspectNativeBinary(input, "darwin", "arm64"), { ok: true, codes: [], artifact: { ...artifact, sha256: sha(mach) } });
  assert.deepEqual(inspectNativeBinary(input, "darwin", "x64"), verdict("capture_binary_target"));
  const pe = Buffer.alloc(512);
  pe.write("MZ", 0);
  pe.writeUInt32LE(64, 60);
  pe.writeUInt32LE(0x4550, 64);
  pe.writeUInt16LE(0x8664, 68);
  pe.writeUInt16LE(240, 84);
  pe.writeUInt16LE(2, 86);
  pe.writeUInt16LE(0x20b, 88);
  writeFileSync(input, pe);
  assert.deepEqual(inspectNativeBinary(input, "win32", "x64"), { ok: true, codes: [], artifact: { platform: "win32", arch: "x64", sha256: sha(pe) } });
  assert.deepEqual(inspectNativeBinary(input, "darwin", "arm64"), verdict("capture_binary_target"));
  writeFileSync(input, "#!/synthetic\n");
  assert.deepEqual(inspectNativeBinary(input, "darwin", "arm64"), verdict("capture_binary_target"));
});

test("metadata subprocess is bounded on both output streams and timeout", async (t) => {
  const root = temporary(t);
  const run = (source, overrides) => runMetadataCommand(process.execPath, ["-e", source], {
    cwd: root, env: {}, maxBuffer: 1024, timeout: 2000, ...overrides,
  });
  const ok = await run("process.stdout.write('metadata')");
  assert.equal(ok.ok && ok.stdout === "metadata", true);
  for (const stream of ["stdout", "stderr"]) {
    assert.deepEqual(await run(`process.${stream}.write('x'.repeat(4096))`), verdict("capture_output_limit"));
  }
  assert.deepEqual(await run("setInterval(() => {}, 1000)", { timeout: 100 }), verdict("capture_timeout"));
  assert.deepEqual(await run("process.exit(2)"), verdict("capture_command_failed"));
});

test("capture CLI rejects missing opt-in, path mismatches and non-native executables before spawning", (t) => {
  const binary = join(temporary(t), "native-fixture");
  writeFileSync(binary, "#!/synthetic\n", { mode: 0o700 });
  const env = { ...process.env, KAYA_CODEX_P0_BINARY: "0", CODEX_P0_BIN: binary };
  function check(path, patch, code) {
    const child = spawnSync(process.execPath, [script, "--capture", "--binary", path], { env: { ...env, ...patch }, encoding: "utf8" });
    assert.equal(child.status, 1);
    assert.equal(child.stdout === `${encode(verdict(code))}\n` && child.stderr === "", true);
  }
  check(binary, {}, "capture_authorization_missing");
  check(binary, { KAYA_CODEX_P0_BINARY: "1", CODEX_P0_BIN: "" }, "capture_binary_path");
  check("relative", { KAYA_CODEX_P0_BINARY: "1", CODEX_P0_BIN: "relative" }, "capture_binary_path");
  const targetCode = process.platform === "darwin" && process.arch === "arm64" ? "capture_binary_target" : "capture_platform_unsupported";
  check(binary, { KAYA_CODEX_P0_BINARY: "1" }, targetCode);
});

function syntheticCapture(t, { proof = pass, generate, signal, version, help, admit, beforeCleanup } = {}) {
  const parent = temporary(t);
  const original = join(parent, "original");
  const events = [];
  const work = new Set();
  const output = captureKernel({
    binary: original, parent, signal,
    platform: "darwin", arch: "arm64",
    admit: admit ?? ((_original, copy) => {
      assert.equal(_original === original, true);
      writeFileSync(copy, "synthetic program", { flag: "wx", mode: 0o500 });
      events.push("stage");
      return { ...pass, artifact };
    }),
    prove: async () => { events.push("prove"); return typeof proof === "function" ? proof() : proof; },
    launch: async (copy, args, cwd, timeout, launchSignal) => {
      assert.equal(copy !== original && readFileSync(copy, "utf8") === "synthetic program", true);
      assert.equal((lstatSync(copy).mode & 0o777) === 0o500, true);
      assert.equal(args[0] === "--version" ? timeout === 5000 : timeout === (args[1] === "--help" ? 5000 : 30000), true);
      assert.equal(!work.has(cwd), true);
      if (signal) assert.equal(launchSignal === signal, true);
      work.add(cwd);
      writeFileSync(join(cwd, "extra-work.txt"), "synthetic");
      events.push(args[0] === "--version" ? "version" : args[1]);
      if (events.at(-1) === "version") {
        assert.deepEqual(args, ["--version"]);
        return typeof version === "function" ? version() : version ?? { ...pass, stdout: "codex-cli 0.169.0\n" };
      }
      if (args[1] === "--help") {
        assert.deepEqual(args, ["app-server", "--help"]);
        return typeof help === "function" ? help() : help ?? { ...pass, stdout: "Commands:\n  generate-json-schema  Synthetic\n" };
      }
      assert.deepEqual(args.slice(0, -1), ["app-server", "generate-json-schema", "--experimental", "--out"]);
      const schema = args.at(-1);
      assert.equal(schema === join(cwd, "schema"), true);
      if (generate) return generate(schema);
      writeFileSync(join(schema, "A.json"), encode(fixtureSchema()));
      mkdirSync(join(schema, "nested"));
      writeFileSync(join(schema, "nested", "Z.json"), nestedSchema);
      mkdirSync(join(schema, "empty"));
      beforeCleanup?.(cwd);
      return pass;
    },
  });
  return { output, parent, events };
}

test("capture rejects a non-approved native digest and symlink chain without probing or launching", {
  ...darwinOnly,
}, async (t) => {
  const root = temporary(t);
  const dir = join(root, "native");
  const binary = join(dir, "binary");
  mkdirSync(dir);
  const mach = Buffer.alloc(32);
  mach.writeUInt32LE(0xfeedfacf, 0);
  mach.writeUInt32LE(0x0100000c, 4);
  mach.writeUInt32LE(2, 12);
  writeFileSync(binary, mach);
  const link = join(root, "link");
  symlinkSync(dir, link, "dir");
  const leaf = join(root, "leaf");
  symlinkSync(binary, leaf);
  const run = (path) => captureKernel({
    binary: path, parent: root,
    // 本地合成头只用于固定平台下的准入，不会被执行。
    admit: undefined, platform: "darwin", arch: "arm64",
    prove: () => assert.fail("unexpected_proof"),
    launch: () => assert.fail("unexpected_launch"),
  });
  assert.deepEqual(await run(binary), verdict("capture_binary_digest"));
  assert.deepEqual(await run(join(link, "binary")), verdict("capture_binary_path"));
  assert.deepEqual(await run(leaf), verdict("capture_binary_path"));
  assert.deepEqual(await run(`${dir}/./binary`), verdict("capture_binary_path"));
  assert.deepEqual(readdirSync(root).sort(), ["leaf", "link", "native"]);

  const moved = join(root, "moved");
  await withFsOverride("openSync", (open) => (path, ...args) => {
    if (path === binary) {
      renameSync(dir, moved);
      symlinkSync(moved, dir, "dir");
    }
    return open(path, ...args);
  }, async () => {
    assert.deepEqual(await run(binary), verdict("capture_binary_path"));
  });
  assert.equal(lstatSync(dir).isSymbolicLink(), true);

  await withFsOverride("openSync", (open) => (path, flags, ...args) =>
    open(path, typeof flags === "number" ? flags & ~0x20000000 : flags, ...args), async () => {
    assert.deepEqual(await run(join(moved, "binary")), verdict("capture_atomic_open_unsupported"));
  });
});

test("native staging inspects, hashes and copies from one accepted descriptor", darwinOnly, async (t) => {
  const root = temporary(t);
  const input = join(root, "original");
  const copy = join(root, "copy");
  const mach = Buffer.alloc(33);
  mach.writeUInt32LE(0xfeedfacf, 0);
  mach.writeUInt32LE(0x0100000c, 4);
  mach.writeUInt32LE(2, 12);
  writeFileSync(input, mach);
  let readOpens = 0;
  await withFsOverride("openSync", (open) => (path, ...args) => {
    const fd = open(path, ...args);
    if (path === input && readOpens++ === 0) {
      renameSync(input, join(root, "opened"));
      writeFileSync(input, "decoy");
    }
    return fd;
  }, async () => {
    const digest = sha(mach);
    assert.deepEqual(stageBinary(input, copy, "darwin", "arm64", digest),
      { ...pass, artifact: { platform: "darwin", arch: "arm64", sha256: digest } });
  });
  assert.equal(readOpens, 1);
  assert.equal((lstatSync(copy).mode & 0o777) === 0o500 && readFileSync(copy).equals(mach), true);
});

test("failed proof prevents all metadata commands and leaves no execution or candidate artifacts", unixOnly, async (t) => {
  const { output, parent, events } = syntheticCapture(t, { proof: verdict("capture_probe_files") });
  assert.deepEqual(await output, verdict("capture_isolation_unproven"));
  assert.deepEqual(events, ["stage", "prove"]);
  assert.deepEqual(readdirSync(parent), []);
});

test("interruption does not mask a proof cleanup failure", unixOnly, async (t) => {
  const controller = new AbortController();
  const { output, parent, events } = syntheticCapture(t, {
    signal: controller.signal,
    proof: () => {
      controller.abort();
      return verdict("capture_cleanup");
    },
  });
  assert.deepEqual(await output, verdict("capture_cleanup"));
  assert.deepEqual(events, ["stage", "prove"]);
  assert.deepEqual(readdirSync(parent), []);
});

for (const phase of ["prove", "version", "--help", "generate-json-schema"]) {
  test(`capture retains only its execution root on unconfirmed reclamation from ${phase}`, unixOnly, async (t) => {
    const controller = new AbortController();
    const stop = () => {
      controller.abort();
      return unreclaimed;
    };
    const capture = syntheticCapture(t, {
      signal: controller.signal,
      ...(phase === "prove" && { proof: stop }),
      ...(phase === "version" && { version: stop }),
      ...(phase === "--help" && { help: stop }),
      ...(phase === "generate-json-schema" && { generate: (schema) => {
        writeFileSync(join(schema, "A.json"), "{");
        return stop();
      } }),
    });
    const unrelated = join(capture.parent, "capture-unrelated");
    mkdirSync(unrelated);
    assert.deepEqual(await capture.output, unreclaimed);
    const order = ["stage", "prove", "version", "--help", "generate-json-schema"];
    assert.deepEqual(capture.events, order.slice(0, order.indexOf(phase) + 1));
    const entries = readdirSync(capture.parent).filter((name) => name !== "capture-unrelated");
    assert.equal(entries.length === 1 && entries[0].startsWith("capture-"), true);
    assert.deepEqual(readdirSync(unrelated), []);
  });
}

test("successful capture proves isolation first and retains only validated candidate bytes", unixOnly, async (t) => {
  let capture;
  let published = false;
  await withFsOverride("renameSync", (rename) => (draft, candidate) => {
    const entries = readdirSync(capture.parent);
    published = entries.length === 1 && entries[0].startsWith("draft-")
      && (lstatSync(draft).mode & 0o777) === 0o700
      && readdirSync(draft).sort().join(",") === "manifest.json,protocol-map.json,schema"
      && candidate.startsWith(join(capture.parent, "candidate-"));
    return rename(draft, candidate);
  }, async () => {
    capture = syntheticCapture(t);
    assert.deepEqual(await capture.output, verdict("manifest_provenance_pending"));
  });
  assert.equal(published, true);
  const { parent, events } = capture;
  assert.deepEqual(events, ["stage", "prove", "version", "--help", "generate-json-schema"]);
  const [candidate, ...extra] = readdirSync(parent);
  assert.equal(Boolean(candidate?.startsWith("candidate-")) && extra.length === 0, true);
  const root = join(parent, candidate);
  assert.equal(lstatSync(root).mode & 0o777, 0o700);
  assert.deepEqual(readdirSync(root).sort(), ["manifest.json", "protocol-map.json", "schema"]);
  assert.deepEqual(readdirSync(join(root, "schema")).sort(), ["A.json", "nested"]);
  const manifest = JSON.parse(readFileSync(join(root, "manifest.json")));
  assert.deepEqual(validateManifest(manifest), verdict("manifest_provenance_pending"));
  assert.deepEqual(manifest.files, [
    { path: "A.json", sha256: sha(encode(fixtureSchema())) },
    { path: "nested/Z.json", sha256: sha(nestedSchema) },
  ]);
  for (const file of manifest.files) assert.equal(sha(readFileSync(join(root, "schema", file.path))) === file.sha256, true);
  assert.deepEqual(JSON.parse(readFileSync(join(root, "protocol-map.json"))), fixtureProtocol());
});

for (const [name, options, code, events] of [
  ["version drift", { version: { ...pass, stdout: "wrong" } }, "capture_version", ["version"]],
  ["version non-zero", { version: verdict("capture_command_failed") }, "capture_command_failed", ["version"]],
  ["help unsupported", { help: { ...pass, stdout: "no commands" } }, "capture_generator_unavailable", ["version", "--help"]],
  ["help output limit", { help: verdict("capture_output_limit") }, "capture_output_limit", ["version", "--help"]],
  ["generator timeout", { generate: () => verdict("capture_timeout") }, "capture_timeout", ["version", "--help", "generate-json-schema"]],
  ["generator invalid JSON", { generate: (dir) => { writeFileSync(join(dir, "A.json"), "{"); return pass; } },
    "schema_json", ["version", "--help", "generate-json-schema"]],
  ["generator illegal file", { generate: (dir) => { writeFileSync(join(dir, "unexpected.txt"), "{}"); return pass; } },
    "schema_inventory", ["version", "--help", "generate-json-schema"]],
  ["generator symlink", { generate: (dir) => { writeFileSync(join(dir, "B.json"), "{}"); symlinkSync("B.json", join(dir, "A.json")); return pass; } },
    "schema_unsafe_file", ["version", "--help", "generate-json-schema"]],
]) {
  test(`capture stops on ${name} without retaining anything`, unixOnly, async (t) => {
    const capture = syntheticCapture(t, options);
    assert.deepEqual(await capture.output, verdict(code));
    assert.deepEqual(capture.events, ["stage", "prove", ...events]);
    assert.deepEqual(readdirSync(capture.parent), []);
  });
}

test("capture rejects malformed hard-linked schema before its first content read", unixOnly, async (t) => {
  const capture = syntheticCapture(t, { generate: (dir) => {
    writeFileSync(join(dir, "A.json"), encode(fixtureSchema()));
    mkdirSync(join(dir, "nested"));
    writeFileSync(join(dir, "..", "outside-schema"), "{");
    linkSync(join(dir, "..", "outside-schema"), join(dir, "nested", "Z.json"));
    return pass;
  } });
  assert.deepEqual(await capture.output, verdict("schema_unsafe_file"));
  assert.deepEqual(readdirSync(capture.parent), []);
});

test("capture checks the copy fd for a hard link introduced after initial validation", unixOnly, async (t) => {
  let opens = 0;
  await withFsOverride("openSync", (open) => (path, ...args) => {
    if (typeof path === "string" && path.endsWith("/schema/nested/Z.json")
        && ++opens === 2) {
      linkSync(path, join(path, "../../..", "outside-schema"));
    }
    return open(path, ...args);
  }, async () => {
    const capture = syntheticCapture(t);
    assert.deepEqual(await capture.output, verdict("schema_unsafe_file"));
    assert.deepEqual(readdirSync(capture.parent), []);
  });
});

for (const mode of ["final cancellation", "execution cleanup failure", "partial write"]) {
  test(`capture never exposes an unpublished candidate on ${mode}`, unixOnly, async (t) => {
    const controller = new AbortController();
    const check = () => { visible = readdirSync(capture.parent).some((name) => name.startsWith("candidate-")); };
    let visible;
    let capture;
    if (mode === "partial write") {
      await withFsOverride("writeFileSync", (write) => (path, data, options) => {
        if (typeof path === "string" && path.endsWith("/protocol-map.json")) {
          write(path, "{", options);
          check();
          throw new Error("synthetic_partial_write");
        }
        return write(path, data, options);
      }, async () => {
        capture = syntheticCapture(t);
        assert.deepEqual(await capture.output, verdict("capture_staging"));
      });
    } else {
      await withFsOverride("rmSync", (remove) => (path, ...args) => {
        if (typeof path === "string" && path.startsWith(join(capture.parent, "capture-"))) {
          if (mode === "execution cleanup failure") {
            check();
            throw new Error("synthetic_cleanup_failure");
          }
          remove(path, ...args);
          setImmediate(() => { check(); controller.abort(); });
          return;
        }
        return remove(path, ...args);
      }, async () => {
        capture = syntheticCapture(t, { signal: controller.signal });
        assert.deepEqual(await capture.output,
          verdict(mode === "final cancellation" ? "capture_interrupted" : "capture_cleanup"));
      });
    }
    assert.equal(visible, false);
    assert.equal(readdirSync(capture.parent).some((name) => /^(candidate|draft)-/.test(name)), false);
  });
}

test("capture cancellation after the generator completes removes its work and retains no candidate", unixOnly, async (t) => {
  const controller = new AbortController();
  const capture = syntheticCapture(t, { signal: controller.signal, beforeCleanup: () => controller.abort() });
  assert.deepEqual(await capture.output, verdict("capture_interrupted"));
  assert.deepEqual(readdirSync(capture.parent), []);
});

test("metadata subprocess does not launch on pre-abort", async (t) => {
  const root = temporary(t);
  const controller = new AbortController();
  controller.abort();
  const result = await runMetadataCommand(process.execPath, ["-e", "process.stdout.write('synthetic');"], {
    cwd: root, env: {}, signal: controller.signal,
  });
  assert.deepEqual(result, verdict("capture_interrupted"));
});

for (const signal of ["SIGINT", "SIGTERM"]) {
  test(`capture ${signal} kills an in-flight metadata child before reporting`, unixOnly, async (t) => {
    const cwd = temporary(t);
    const app = new URL("./codex-app-server-schema.mjs", import.meta.url).href;
    const isolation = new URL("./codex-schema-isolation.mjs", import.meta.url).href;
    const driver = `
      import { existsSync, readFileSync } from "node:fs";
      import { withCaptureSignals } from ${encode(app)};
      import { runMetadataCommand } from ${encode(isolation)};
      const result = await withCaptureSignals(async (signal) => {
        const pending = runMetadataCommand(process.execPath, ["-e",
          'require("node:fs").writeFileSync("child-pid", String(process.pid)); setInterval(() => {}, 1000);'],
          { cwd: process.cwd(), env: {}, signal, timeout: 2000 });
        const ready = setInterval(() => {
          if (!existsSync("child-pid") || readFileSync("child-pid", "utf8") === "") return;
          clearInterval(ready);
          process.stdout.write("ready\\n");
        }, 10);
        try { return await pending; } finally { clearInterval(ready); }
      });
      process.stdout.write(JSON.stringify(result) + "\\n");
    `;
    const parent = spawn(process.execPath, ["--input-type=module", "-e", driver], {
      cwd, env: {}, stdio: ["ignore", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = 0;
    let sent = false;
    const guard = setTimeout(() => parent.kill("SIGTERM"), 5000);
    parent.stdout.on("data", (chunk) => {
      stdout += chunk;
      if (!sent && stdout.startsWith("ready\n")) {
        sent = true;
        parent.kill(signal);
      }
    });
    parent.stderr.on("data", (chunk) => { stderr += chunk.length; });
    const status = await new Promise((resolve, reject) => {
      parent.once("error", reject);
      parent.once("close", resolve);
    }).finally(() => clearTimeout(guard));
    assert.equal(status, 0);
    assert.equal(sent && stderr === 0, true);
    const pid = Number(readFileSync(join(cwd, "child-pid"), "utf8"));
    assert.equal(Number.isSafeInteger(pid) && pid > 0, true);
    assert.throws(() => process.kill(pid, 0), { code: "ESRCH" });
    assert.deepEqual(JSON.parse(stdout.split("\n")[1]), verdict("capture_interrupted"));
  });
}

test("schema CLI checks a checkout-relative lock while ignoring capture variables", (t) => {
  const root = temporary(t);
  const cli = join(root, "scripts", "codex-app-server-schema.mjs");
  const fixtures = join(root, "tests", "fixtures", "codex-app-server");
  mkdirSync(join(root, "scripts"));
  mkdirSync(fixtures, { recursive: true });
  writeFileSync(cli, readFileSync(script));
  const lock = join(fixtures, "v0.169.0");
  const invoke = () => spawnSync(process.execPath, [cli, "--check"], {
    cwd: parent, encoding: "utf8", env: { ...process.env, KAYA_CODEX_P0_BINARY: "1", CODEX_P0_BIN: "ignored" },
  });
  const missing = invoke();
  assert.equal(missing.status, 1);
  assert.equal(missing.stdout === `${encode(verdict("schema_lock_missing"))}\n` && missing.stderr === "", true);
  renameSync(fixtureLock(t), lock);
  const before = lstatSync(join(lock, "manifest.json")).mtimeMs;
  const found = invoke();
  assert.equal(found.status, 0);
  assert.equal(found.stdout === `${encode(pass)}\n` && found.stderr === "", true);
  assert.equal(lstatSync(join(lock, "manifest.json")).mtimeMs === before, true);
});

test("captureKernel supports custom expectedVersion and subcommandPrefix while preserving stock defaults", unixOnly, async (t) => {
  const runCase = async ({ expectedVersion, subcommandPrefix, versionStdout, helpStdout }) => {
    const parent = temporary(t);
    const original = join(parent, "private-bin");
    const calls = [];
    const result = await captureKernel({
      binary: original,
      parent,
      platform: "darwin",
      arch: "arm64",
      expectedVersion,
      subcommandPrefix,
      admit: (_orig, copy) => {
        writeFileSync(copy, "synthetic program", { flag: "wx", mode: 0o500 });
        return { ...pass, artifact };
      },
      prove: async () => pass,
      launch: async (_copy, args, cwd) => {
        calls.push(args);
        if (args.length === 1 && args[0] === "--version") {
          return { ...pass, stdout: versionStdout };
        }
        if (args.at(-1) === "--help") {
          return { ...pass, stdout: helpStdout };
        }
        const schema = args.at(-1);
        assert.equal(schema, join(cwd, "schema"));
        writeFileSync(join(schema, "A.json"), encode(fixtureSchema()));
        mkdirSync(join(schema, "nested"));
        writeFileSync(join(schema, "nested", "Z.json"), nestedSchema);
        return pass;
      },
    });
    return { result, calls, parent };
  };

  // Custom private version list + empty subcommandPrefix: direct argv without "app-server"
  const okRun = await runCase({
    expectedVersion: ["codex-app-server 0.169.0", "codex-app-server 0.169.0+kaya.p0.1"],
    subcommandPrefix: [],
    versionStdout: "codex-app-server 0.169.0\n",
    helpStdout: "Commands:\n  generate-json-schema  Generate schemas\n",
  });
  assert.deepEqual(okRun.result, verdict("manifest_provenance_pending"));
  assert.equal(okRun.calls.length, 3);
  assert.deepEqual(okRun.calls[0], ["--version"]);
  assert.deepEqual(okRun.calls[1], ["--help"]);
  assert.deepEqual(okRun.calls[2].slice(0, -1), ["generate-json-schema", "--experimental", "--out"]);
  assert.equal(okRun.calls.some((args) => args.includes("app-server")), false);

  // Stock version is rejected when custom private expectedVersion is set
  const stockRejected = await runCase({
    expectedVersion: ["codex-app-server 0.169.0"],
    subcommandPrefix: [],
    versionStdout: "codex-cli 0.169.0\n",
    helpStdout: "Commands:\n  generate-json-schema  Generate schemas\n",
  });
  assert.deepEqual(stockRejected.result, verdict("capture_version"));
  assert.deepEqual(stockRejected.calls, [["--version"]]);
  assert.deepEqual(readdirSync(stockRejected.parent), []);

  // Missing generate-json-schema in direct --help fails closed
  const noGen = await runCase({
    expectedVersion: "codex-app-server 0.169.0",
    subcommandPrefix: [],
    versionStdout: "codex-app-server 0.169.0\n",
    helpStdout: "Usage: codex-app-server [OPTIONS]\n\nOptions:\n  -h, --help\n",
  });
  assert.deepEqual(noGen.result, verdict("capture_generator_unavailable"));
  assert.deepEqual(noGen.calls, [["--version"], ["--help"]]);
  assert.deepEqual(readdirSync(noGen.parent), []);
});
