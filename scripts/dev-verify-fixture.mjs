// Task 4: 回环模型 fixture —— 本次验收唯一允许的模型供应商。
//
// 只绑 127.0.0.1:0(动态端口,由调用方从实际 address 读取);提供 live-a /
// live-b,声明 capabilities ["tool_use","thinking"];四协议(Chat Completions
// 流式/非流式、Responses、Anthropic Messages)只回固定 synthetic 文本。
//
// 观测日志固定键集合 {seq, protocol, path, alias, auth_matched, request_bytes,
// outcome},**不记录请求正文**;请求体 > 1 MiB 或并发 > 8 → 固定错误
// fixture_budget_exceeded 并置 exhausted=true(exhausted 后所有请求 429,
// reset() 恢复)。
import { createServer } from "node:http";
import { randomBytes } from "node:crypto";

const MAX_BODY = 1024 * 1024; // 1 MiB
const MAX_CONCURRENCY = 8;
const MODELS = [
  { id: "live-a", capabilities: ["tool_use", "thinking"] },
  { id: "live-b", capabilities: ["tool_use", "thinking"] },
];
const SYNTHETIC_TEXT = "kaya verify fixture synthetic response";

function protocolForPath(path) {
  if (path === "/v1/models") return "models";
  if (path === "/v1/chat/completions") return "chat_completions";
  if (path === "/v1/responses") return "responses";
  if (path === "/v1/messages") return "messages";
  return "unknown";
}

// 等待场景只接受固定协议 / 工具与固定无副作用参数；从不复用请求参数。
const WAIT_TOOLS = Object.freeze({
  'permission-wait': Object.freeze({messages:['Bash'],responses:['shell_command'],chat_completions:['bash','Shell']}),
  'input-wait': Object.freeze({messages:['AskUserQuestion'],responses:['request_user_input'],chat_completions:['AskUserQuestion','question']}),
});
function fixtureInput(toolName, toolCase, marker, protocol) {
  const nonce=typeof marker==='string' ? `g2w-${marker.slice(3,19)}` : '';
  if (toolCase==='safe-shell' || toolCase==='permission-wait') return {command:toolCase==='permission-wait'?`printf kaya_fixture_${nonce}`:'printf kaya_fixture',...(toolName==='bash'?{description:'fixture'}:{})};
  if (toolCase==='input-wait') {
    const question={...(toolName==='request_user_input'?{id:'choice'}:{}),header:'Choice',question:`Choose ${nonce}?`,options:[{label:'First',description:'First option'},{label:'Second',description:'Second option'}],...(toolName==='AskUserQuestion' ? (protocol==='chat_completions'?{multi_select:false}:{multiSelect:false}) : {})};
    return {questions:[question]};
  }
  return {};
}

const DRAFT7_SCHEMA = 'http://json-schema.org/draft-07/schema#';
const SCHEMA_KEYWORDS = new Set([
  'type','properties','required','additionalProperties','items','minItems','maxItems',
  'minLength','maxLength','enum','const','description','title','default','examples','$comment',
]);
const SCHEMA_KEYWORD_REASONS = {
  '$schema':'keyword_schema','$defs':'keyword_defs','$ref':'keyword_ref',
  anyOf:'keyword_any_of',pattern:'keyword_pattern',
};

function unsupportedSchemaKeyword(schema, allowDraft7) {
  const key = Object.keys(schema).find((key) => !SCHEMA_KEYWORDS.has(key) &&
    !(allowDraft7 && key === '$schema' && schema.$schema === DRAFT7_SCHEMA));
  if (key === undefined) return null;
  return Object.hasOwn(SCHEMA_KEYWORD_REASONS,key) ? SCHEMA_KEYWORD_REASONS[key] : 'keyword_other';
}

// 仅支持已知的简单 JSON Schema 子集；不认识的约束一律拒绝，绝不当作通过。
function schemaAccepts(schema,value,state={nodes:0},depth=0) {
  const reject=(reason)=>{state.reason ??= reason;return false;};
  if (!schema || typeof schema!=='object' || Array.isArray(schema)) return reject('schema_invalid');
  if (++state.nodes>256 || depth>12) return reject('schema_budget');
  const unsupported=unsupportedSchemaKeyword(schema, depth===0 && state.allowDraft7===true);
  if (unsupported) return reject(unsupported);
  if (schema.enum!==undefined && (!Array.isArray(schema.enum) || !schema.enum.some((x)=>JSON.stringify(x)===JSON.stringify(value)))) return reject('parameter_mismatch');
  if (Object.hasOwn(schema,'const') && JSON.stringify(schema.const)!==JSON.stringify(value)) return reject('parameter_mismatch');
  if (schema.type==='object') {
    if (!value || typeof value!=='object' || Array.isArray(value)) return reject('parameter_mismatch');
    if (!schema.properties || typeof schema.properties!=='object' || Array.isArray(schema.properties) || !Array.isArray(schema.required??[])) return reject('schema_invalid');
    if ((schema.required??[]).some((key)=>typeof key!=='string'||!Object.hasOwn(value,key))) return reject('parameter_mismatch');
    if (schema.additionalProperties!==undefined && typeof schema.additionalProperties!=='boolean') return reject('schema_invalid');
    for (const [key,item] of Object.entries(value)) {
      if (Object.hasOwn(schema.properties,key)) {if (!schemaAccepts(schema.properties[key],item,state,depth+1)) return false;}
      else if (schema.additionalProperties===false) return reject('parameter_mismatch');
    }
    return true;
  }
  if (schema.type==='array') {
    if (!Array.isArray(value)) return reject('parameter_mismatch');
    if (!schema.items || (schema.minItems!==undefined && !Number.isSafeInteger(schema.minItems)) || (schema.maxItems!==undefined && !Number.isSafeInteger(schema.maxItems))) return reject('schema_invalid');
    if ((schema.minItems!==undefined && value.length<schema.minItems) || (schema.maxItems!==undefined && value.length>schema.maxItems)) return reject('parameter_mismatch');
    return value.every((item)=>schemaAccepts(schema.items,item,state,depth+1));
  }
  if (schema.type==='string') return (typeof value==='string' && (schema.minLength===undefined||(Number.isSafeInteger(schema.minLength)&&value.length>=schema.minLength)) && (schema.maxLength===undefined||(Number.isSafeInteger(schema.maxLength)&&value.length<=schema.maxLength))) || reject('parameter_mismatch');
  if (schema.type==='boolean') return typeof value==='boolean' || reject('parameter_mismatch');
  return reject('schema_type_unsupported');
}
// Kimi schema 全树有界预审，未使用属性上的未知约束也拒绝。
function kimiSchemaTreeReason(schema,state={nodes:0},depth=0) {
  if(!schema||typeof schema!=='object'||Array.isArray(schema))return 'schema_invalid';
  if(++state.nodes>256||depth>12)return 'schema_budget';
  const unsupported=unsupportedSchemaKeyword(schema, depth===0);
  if(unsupported)return unsupported;
  if(schema.additionalProperties!==undefined&&typeof schema.additionalProperties!=='boolean')return 'schema_invalid';
  if(Object.hasOwn(schema,'properties')) {
    if(!schema.properties||typeof schema.properties!=='object'||Array.isArray(schema.properties))return 'schema_invalid';
    for(const child of Object.values(schema.properties)) {const reason=kimiSchemaTreeReason(child,state,depth+1);if(reason)return reason;}
  }
  if(Object.hasOwn(schema,'items')) {const reason=kimiSchemaTreeReason(schema.items,state,depth+1);if(reason)return reason;}
  return null;
}
function acceptsWaitTool(body,protocol,control) {
  if (!Array.isArray(body?.tools)) return {allowed:false,reason:'definitions_missing'};
  const definitions=body.tools.map((tool)=>protocol==='messages'?{name:tool?.name,schema:tool?.input_schema}:protocol==='responses'?{name:tool?.type==='function'?tool.name:null,schema:tool?.parameters}:{name:tool?.type==='function'?tool.function?.name:null,schema:tool?.function?.parameters}).filter((tool)=>tool.name===control.toolName);
  if(definitions.length===0)return {allowed:false,reason:'definitions_missing'};
  if(definitions.length!==1)return {allowed:false,reason:'definitions_duplicate'};
  const state={nodes:0,allowDraft7:protocol==='chat_completions'&&control.toolCase==='input-wait'&&control.toolName==='AskUserQuestion'};
  if(state.allowDraft7) {const reason=kimiSchemaTreeReason(definitions[0].schema);if(reason)return {allowed:false,reason};}
  const allowed=schemaAccepts(definitions[0].schema,fixtureInput(control.toolName,control.toolCase,control.marker,protocol),state);
  const schema_dialect=allowed && state.allowDraft7 && Object.hasOwn(definitions[0].schema,'$schema') && definitions[0].schema.$schema===DRAFT7_SCHEMA ? 'draft7_root' : null;
  return {allowed,reason:allowed?null:state.reason??'schema_invalid',schema_dialect};
}

// 本地对象私有窗口：只证明此 fixture 已解析请求/控制票在有界期间未变化。
// 不导出水位；空对象按引用绑定单个窗口，过期、失效或溢出均保守失败。
export function createFixtureRequestWindow({now,isIdle}) {
  const max=18446744073709551615n;let sequence=0n,overflow=false,active=null,closed=false;
  const clock=()=>{try {const at=now();return Number.isSafeInteger(at)&&at>=0?at:null;} catch {return null;}};
  const idle=()=>{try {return isIdle()===true;} catch {return false;}};
  const current=(token)=>{
    if(closed||!active||token!==active.token||active.invalid)return false;
    const at=clock();
    if(overflow||sequence!==active.sequence||!idle()||at===null||at<active.last||at-active.started>8000){active.invalid=true;return false;}
    active.last=at;return true;
  };
  return Object.freeze({
    begin(){
      if(closed||overflow||active||!idle())return null;
      const started=clock();if(started===null)return null;
      const token=Object.freeze(Object.create(null));active={token,sequence,started,last:started,invalid:false};return token;
    },
    current,
    end(token){if(!active||token!==active.token)return false;const valid=current(token);active=null;return valid;},
    noteActivity(){if(sequence===max)overflow=true;else sequence++;},
    invalidate(){active=null;},
    close(){closed=true;active=null;},
  });
}

export async function startFixture({ apiKey, quietWindow = false }) {
  if (typeof apiKey !== "string" || apiKey.length === 0) {
    throw new Error("fixture_failed: apiKey required");
  }
  const observations = [];
  const pending = new Set();
  let seq = 0;
  let exhausted = false;
  const controls = [];
  const held = new Map();
  let heldSeq = 0;
  let controlSeq = 0;
  const callNamespace = randomBytes(16).toString("hex");
  let controlEpoch = 0;
  // 本地诊断票仅绑定同一 response/socket；不证明远端 CLI 仍在工作。
  let heldScope = null;
  const heldScopeCurrent = (scope) => {
    const { item, socket, heldId, controlId, epoch } = scope;
    return epoch === controlEpoch && held.get(heldId) === item && item.control_id === controlId &&
      !!socket && item.res.socket === socket && !item.res.destroyed && !item.res.writableEnded &&
      !socket.destroyed && socket.readable && socket.writable;
  };
  const receipts = [];
  const completedHolds = [];
  const pendingReceipts = new Set();
  // 本地 owner 的逐票关联表；只通过布尔比较暴露，不记入收据或日志。
  const toolCalls = new Map();
  if(typeof quietWindow!=='boolean')throw new TypeError('fixture_window_invalid');
  const requestWindow=quietWindow?createFixtureRequestWindow({
    now:()=>Number(process.hrtime.bigint()/1_000_000n),
    isIdle:()=>controls.length===0&&held.size===0&&pending.size===0,
  }):null;
  // 只看已鉴权回环请求，原始消息仅在本函数栈中存在。
  function observeCancellationResponse(protocol, body) {
    if (!body || typeof body !== "object") return;
    for (const ticket of toolCalls.values()) {
      if (!ticket.cancellation || ticket.cancellation.state === "invalid") continue;
      const messages = protocol === "chat_completions" && Array.isArray(body.messages) ? body.messages : [];
      const hits = messages.filter((m) => m && m.role === "tool" && m.tool_call_id === ticket.callId);
      if (hits.length === 0) continue;
      const assistants = messages.filter((m) => m && m.role === "assistant" && Array.isArray(m.tool_calls) && m.tool_calls.some((c) => c?.id === ticket.callId));
      const calls = assistants.flatMap((m) => m.tool_calls.filter((c) => c?.id === ticket.callId));
      const users = messages.filter((m) => m?.role === "user" && typeof m.content === "string" && m.content.includes(ticket.marker));
      let output, args;
      try { output = JSON.parse(hits[0].content); args = JSON.parse(calls[0].function.arguments); } catch { /* 格式缺证 */ }
      const valid = ticket.sent && ticket.cancellation.open && ticket.cancellation.state === "pending" &&
        hits.length === 1 && messages.at(-1) === hits[0] && assistants.length === 1 && calls.length === 1 && users.length === 1 &&
        calls[0]?.type === "function" && calls[0]?.function?.name === "AskUserQuestion" &&
        JSON.stringify(args) === JSON.stringify(fixtureInput("AskUserQuestion", "input-wait", ticket.marker, protocol)) &&
        output && typeof output === "object" && !Array.isArray(output) && Object.keys(output).sort().join(",") === "answers,note" &&
        output.answers && typeof output.answers === "object" && !Array.isArray(output.answers) && Object.keys(output.answers).length === 0 &&
        output.note === "User dismissed the question without answering.";
      ticket.cancellation = valid ? {open:true,state:"received",truth_ms:Number(process.hrtime.bigint()/1_000_000n)} : {open:false,state:"invalid"};
    }
  }


  const authMatched = (req) => {
    const bearer = req.headers.authorization ?? "";
    const xapi = req.headers["x-api-key"] ?? "";
    return bearer === `Bearer ${apiKey}` || xapi === apiKey;
  };

  const server = createServer((req, res) => {
    const url = new URL(req.url, "http://127.0.0.1");
    const protocol = protocolForPath(url.pathname);
    const observe = (alias, authMatchedFlag, requestBytes, outcome) => {
      observations.push({ seq: ++seq, protocol, path: url.pathname, alias, auth_matched: authMatchedFlag, request_bytes: requestBytes, outcome });
    };

    if (exhausted) {
      res.writeHead(429, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: { code: "fixture_budget_exceeded", message: "fixture budget exceeded" } }));
      return;
    }
    if (pending.size >= MAX_CONCURRENCY) {
      exhausted = true;
      res.writeHead(429, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: { code: "fixture_budget_exceeded", message: "concurrency budget exceeded" } }));
      return;
    }

    const chunks = [];
    let size = 0;
    let tooBig = false;
    req.on("data", (c) => {
      size += c.length;
      if (!tooBig && size > MAX_BODY) {
        // 先回 429 再排空连接:destroy 不发响应,客户端只会看到连接重置。
        tooBig = true;
        exhausted = true;
        observe(null, authMatched(req), size, "rejected");
        res.writeHead(429, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: { code: "fixture_budget_exceeded", message: "request body budget exceeded" } }));
        req.resume();
        return;
      }
      if (!tooBig) chunks.push(c);
    });
    req.on("error", () => { try { res.end(); } catch {} });
    req.on("end", () => {
      if (tooBig) return; // 响应已在 data 阶段发出
      const requestBytes = Buffer.concat(chunks).length;
      const matched = authMatched(req);
      // /v1/models 是目录发现端点,不鉴权(brief 契约:裸 GET 返回目录)。
      if (url.pathname === "/v1/models" && req.method === "GET") {
        observe(null, matched, requestBytes, "ok");
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ object: "list", data: MODELS }));
        return;
      }
      if (!matched) {
        observe(null, false, requestBytes, "rejected");
        res.writeHead(401, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: { code: "fixture_auth_mismatch", message: "unauthorized" } }));
        return;
      }
      let body = {};
      try { body = requestBytes ? JSON.parse(Buffer.concat(chunks).toString("utf8")) : {}; }
      catch { body = {}; }
      const alias = typeof body.model === "string" ? body.model : null;
      if (req.method === "POST") observeCancellationResponse(protocol, body);

      // 控制面只存在于调用方持有的本地对象，不接受来自 HTTP 的指令。
      // 鉴权、路径和方法校验之后才消费本协议的下一条控制票。
      if (req.method === "POST" && ["chat_completions", "responses", "messages"].includes(protocol)) {
        const index = controls.findIndex((control) => control.protocol === protocol &&
          (control.marker === undefined || Buffer.concat(chunks).includes(control.marker)));
        const control = index < 0 ? null : controls.splice(index, 1)[0];
        if (control) {
          const waitingCase = control.mode === "tool" && ["permission-wait", "input-wait"].includes(control.toolCase);
          const decision = waitingCase ? acceptsWaitTool(body, protocol, control) : {allowed:true,reason:null};
          const allowedTool = decision.allowed;
          const stream = body.stream === true;
          const run = () => {
            if (res.destroyed || res.writableEnded) return;
            if (!allowedTool) {
              res.writeHead(422, { "content-type": "application/json" });
              res.end(JSON.stringify({error:{code:"fixture_tool_schema_rejected",message:"fixture tool unavailable"}}));
            } else if (control.mode === "hold") {
              // 放行后沿用普通响应，且不再次消费控制票。
              sendControlled(res, protocol, "normal", control.toolName, control.toolCase, alias, stream, control.marker);
            } else {
              if (control.mode === "tool") res.once("finish", () => {
                const ticket = toolCalls.get(control.id);
                if (ticket) ticket.sent = true;
              });
              sendControlled(res, protocol, control.mode, control.toolName, control.toolCase, alias, stream, control.marker, control.callId);
            }
          };
          observe(alias, true, requestBytes, allowedTool ? control.mode : "tool_schema_rejected");
          if ((control.mode === "failure" && control.marker !== undefined) || waitingCase) {
            const epoch = controlEpoch;
            pendingReceipts.add(control.id);
            res.once("finish", () => {
              if (!pendingReceipts.delete(control.id) || epoch !== controlEpoch) return;
              if (receipts.length === 128) receipts.shift();
              receipts.push({id:control.id, protocol, mode:control.mode, ...(waitingCase?{outcome:allowedTool?"sent":"schema_rejected",...(!allowedTool?{schema_reason:decision.reason}:decision.schema_dialect?{schema_dialect:decision.schema_dialect}:{})}:{}), truth_ms:Number(process.hrtime.bigint() / 1_000_000n)});
            });
            res.once("close", () => pendingReceipts.delete(control.id));
          }
          if (control.mode === "hold") {
            const id = `held-${++heldSeq}`;
            const epoch = controlEpoch;
            held.set(id, { protocol, control_id:control.id, run, res, truth_ms: Number(process.hrtime.bigint() / 1_000_000n) });
            res.once("finish", () => {
              if (!pendingReceipts.delete(control.id) || epoch !== controlEpoch || control.marker === undefined) return;
              if (completedHolds.length === 128) completedHolds.shift();
              completedHolds.push({id:control.id,held_id:id,protocol,outcome:"response_finished",truth_ms:Number(process.hrtime.bigint() / 1_000_000n)});
            });
            res.once("close", () => {
              pendingReceipts.delete(control.id);
              const wasHeld = held.delete(id);
              if (!wasHeld || epoch !== controlEpoch || control.marker === undefined || res.writableEnded) return;
              if (receipts.length === 128) receipts.shift();
              receipts.push({
                id: control.id,
                held_id: id,
                protocol,
                mode: "hold",
                outcome: "client_closed",
                truth_ms: Number(process.hrtime.bigint() / 1_000_000n),
              });
            });
          } else if (control.deferTool === true) {
            const id = `held-${++heldSeq}`;
            const item = { protocol, control_id:control.id, run, res, deferredTool:true, truth_ms:Number(process.hrtime.bigint() / 1_000_000n) };
            held.set(id, item);
            res.once("close", () => {
              if (held.get(id) !== item) return;
              held.delete(id);
              pendingReceipts.delete(control.id);
              toolCalls.delete(control.id);
            });
          } else run();
          return;
        }
      }

      if (url.pathname === "/v1/chat/completions" && req.method === "POST") {
        if (body.stream === true) {
          observe(alias, true, requestBytes, "ok");
          res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
          res.write(`data: ${JSON.stringify({ id: "chatcmpl-fixture", choices: [{ index: 0, delta: { role: "assistant", content: SYNTHETIC_TEXT } }] })}\n\n`);
          res.write(`data: ${JSON.stringify({ id: "chatcmpl-fixture", choices: [{ index: 0, delta: {}, finish_reason: "stop" }] })}\n\n`);
          res.end("data: [DONE]\n\n");
        } else {
          observe(alias, true, requestBytes, "ok");
          res.writeHead(200, { "content-type": "application/json" });
          res.end(JSON.stringify({
            id: "chatcmpl-fixture", object: "chat.completion",
            choices: [{ index: 0, message: { role: "assistant", content: SYNTHETIC_TEXT }, finish_reason: "stop" }],
          }));
        }
        return;
      }
      if (url.pathname === "/v1/responses" && req.method === "POST") {
        observe(alias, true, requestBytes, "ok");
        const output = { id: "msg-fixture", type: "message", status: "completed", role: "assistant",
          content: [{ type: "output_text", text: SYNTHETIC_TEXT, annotations: [] }] };
        const response = { id: "resp-fixture", object: "response", status: "completed", model: alias,
          output: [output], usage: { input_tokens: 1, output_tokens: 1, total_tokens: 2 } };
        if (body.stream === true) {
          res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
          const events = [
            ["response.created", { response: { ...response, status: "in_progress", output: [], usage: null } }],
            ["response.output_item.added", { output_index: 0, item: { ...output, status: "in_progress", content: [] } }],
            ["response.output_text.delta", { item_id: output.id, output_index: 0, content_index: 0, delta: SYNTHETIC_TEXT }],
            ["response.output_item.done", { output_index: 0, item: output }],
            ["response.completed", { response }],
          ];
          events.forEach(([type, data], sequence_number) => res.write(`event: ${type}\ndata: ${JSON.stringify({ type, sequence_number, ...data })}\n\n`));
          res.end();
        } else {
          res.writeHead(200, { "content-type": "application/json" });
          res.end(JSON.stringify(response));
        }
        return;
      }
      if (url.pathname === "/v1/messages" && req.method === "POST") {
        observe(alias, true, requestBytes, "ok");
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({
          id: "msg-fixture", type: "message", role: "assistant", model: alias,
          content: [{ type: "text", text: SYNTHETIC_TEXT }], stop_reason: "end_turn",
        }));
        return;
      }
      observe(alias, true, requestBytes, "rejected");
      res.writeHead(404, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: { code: "fixture_unknown_path", message: "unknown path" } }));
    });
  });

  // 并发计数(挂起请求占额,end 释放)
  const track = (req, res) => { requestWindow?.noteActivity(); pending.add(req); res.on("close", () => pending.delete(req)); };
  server.on("request", track);

  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  const address = server.address();
  if (!address || typeof address === "string") throw new Error("fixture_failed: no address");

  return {
    port: address.port,
    origin: `http://127.0.0.1:${address.port}`,
    observations: () => observations.slice(),
    ...(requestWindow?{
      beginNoRequestWindow:()=>requestWindow.begin(),
      noRequestWindowCurrent:(token)=>requestWindow.current(token),
      endNoRequestWindow:(token)=>requestWindow.end(token),
    }:{}),
    queueControl(control) {
      const protocols = ["chat_completions", "responses", "messages"];
      const modes = ["hold", "failure", "truncate", "tool"];
      if (!control || typeof control !== "object" || Array.isArray(control) ||
          !Object.keys(control).every((key) => ["protocol", "mode", "toolName", "toolCase", "marker", "deferTool"].includes(key)) ||
          !protocols.includes(control.protocol) || !modes.includes(control.mode) ||
          (control.mode === "tool" ? !["fixture_tool", "Bash", "shell_command", "bash", "Shell", "request_user_input", "AskUserQuestion", "question"].includes(control.toolName) : control.toolName !== undefined) ||
          (control.toolCase !== undefined && (control.mode !== "tool" || !(control.toolCase === "safe-shell" && ["Bash", "shell_command", "bash", "Shell"].includes(control.toolName)) && !(WAIT_TOOLS[control.toolCase]?.[control.protocol]?.includes(control.toolName)))) ||
          (["request_user_input", "AskUserQuestion", "question"].includes(control.toolName) && control.toolCase !== "input-wait") ||
          (["permission-wait", "input-wait"].includes(control.toolCase) && control.marker === undefined) ||
          (Object.hasOwn(control, "deferTool") && (control.deferTool !== true || control.mode !== "tool" || control.protocol !== "chat_completions" || control.toolCase !== "input-wait" || control.toolName !== "AskUserQuestion")) ||
          (control.marker !== undefined && (!(control.mode === "hold" || control.mode === "failure" || (control.mode === "tool" && ["permission-wait", "input-wait"].includes(control.toolCase))) || typeof control.marker !== "string" || !/^g2-[a-f0-9]{32}$/.test(control.marker))) ||
          controls.length >= 64 || controlSeq >= Number.MAX_SAFE_INTEGER || (control.mode === "tool" && toolCalls.size >= 64)) throw new TypeError("fixture_control_invalid");
      const id = `control-${++controlSeq}`;
      const callId = control.mode === "tool" ? `call-${callNamespace}-${controlSeq}` : undefined;
      if (callId) toolCalls.set(id, { callId, sent: false, marker:control.marker,
        cancellation: control.protocol === "chat_completions" && control.toolCase === "input-wait" && control.toolName === "AskUserQuestion" ? {open:false,state:"pending"} : null });
      requestWindow?.noteActivity();
      controls.push({ ...control, id, callId });
      return id;
    },
    beginCancellationWindow(id) {
      const ticket = toolCalls.get(id);
      if (!ticket?.sent || !ticket.cancellation || ticket.cancellation.open || ticket.cancellation.state !== "pending" || pending.size !== 0 || controls.length !== 0 || held.size !== 0) return false;
      ticket.cancellation.open = true;
      return true;
    },
    cancellationResponse(id) {
      const c = toolCalls.get(id)?.cancellation;
      if (!c) return {state:"unavailable"};
      return c.state === "received" ? {state:c.state, truth_ms:c.truth_ms} : {state:c.state};
    },
    toolCallMatches: (id, callId) => {
      const ticket = toolCalls.get(id);
      return !!ticket && ticket.sent && typeof callId === "string" && ticket.callId === callId;
    },
    held: () => [...held.entries()].map(([id, item]) => ({ id, protocol: item.protocol, control_id:item.control_id, truth_ms: item.truth_ms })),
    beginHeldScope(controlId, heldId) {
      // 释放、关闭或丢失 socket 的旧票不能阻挡后续独立窗口。
      if (heldScope && !heldScopeCurrent(heldScope)) heldScope = null;
      if (heldScope) return null;
      const item = held.get(heldId);
      if (!item || item.control_id !== controlId) return null;
      const begin = Number(process.hrtime.bigint() / 1_000_000n);
      const token = Object.freeze(Object.create(null));
      const scope = { item, socket: item.res.socket, heldId, controlId, epoch: controlEpoch, begin, token };
      if (!Number.isSafeInteger(begin) || begin < item.truth_ms || !heldScopeCurrent(scope)) return null;
      heldScope = scope;
      return token;
    },
    endHeldScope(token) {
      if (!heldScope || heldScope.token !== token) return null;
      const scope = heldScope;
      heldScope = null;
      const end = Number(process.hrtime.bigint() / 1_000_000n);
      if (!Number.isSafeInteger(end) || end < scope.begin || !heldScopeCurrent(scope)) return null;
      return { control_id: scope.controlId, held_id: scope.heldId, begin_ms: scope.begin, end_ms: end };
    },
    receipts: () => receipts.map((item) => ({...item})),
    completedHolds: () => completedHolds.map((item) => ({...item})),
    controlsIdle: () => controls.length === 0 && held.size === 0,
    controlPending: (id) => typeof id === "string" && /^control-[1-9]\d*$/.test(id) && controls.some((control) => control.id === id),
    requestsIdle: () => pending.size === 0,
    releaseHeld(id) {
      const item = held.get(id);
      if (!item) return false;
      if (item.deferredTool && (item.res.destroyed || item.res.writableEnded || !item.res.socket || item.res.socket.destroyed)) {
        held.delete(id);
        pendingReceipts.delete(item.control_id);
        toolCalls.delete(item.control_id);
        return false;
      }
      held.delete(id);
      pendingReceipts.add(item.control_id);
      item.run();
      return true;
    },
    discardControl(id) {
      const match = typeof id === "string" ? /^control-([1-9]\d*)$/.exec(id) : null;
      const number = Number(match?.[1]);
      if (!Number.isSafeInteger(number) || number > controlSeq) return false;
      const queued = controls.findIndex((control) => control.id === id);
      if (queued >= 0) controls.splice(queued, 1);
      pendingReceipts.delete(id);
      toolCalls.delete(id);
      for (const [heldId, item] of held) {
        if (item.control_id === id) {
          held.delete(heldId);
          item.res.destroy();
        }
      }
      for (let index = completedHolds.length - 1; index >= 0; index--) {
        if (completedHolds[index].id === id) completedHolds.splice(index, 1);
      }
      for (let index = receipts.length - 1; index >= 0; index--) {
        if (receipts[index].id === id) receipts.splice(index, 1);
      }
      return true;
    },
    clearControls() {
      heldScope = null;
      requestWindow?.invalidate();
      controlEpoch++;
      pendingReceipts.clear();
      toolCalls.clear();
      receipts.length = 0;
      completedHolds.length = 0;
      controls.length = 0;
      for (const item of held.values()) item.res.destroy();
      held.clear();
    },
    reset() { heldScope = null; requestWindow?.invalidate(); exhausted = false; },
    exhausted: () => exhausted,
    close() {
      heldScope = null;
      requestWindow?.close();
      controlEpoch++;
      pendingReceipts.clear();
      toolCalls.clear();
      for (const item of held.values()) item.res.destroy();
      held.clear();
      const closed = new Promise((resolve) => server.close(() => resolve()));
      server.closeAllConnections?.();
      return closed;
    },
  };
}

function sendControlled(res, protocol, mode, toolName, toolCase, alias, stream, marker, callId) {
  if (mode === "failure") {
    res.writeHead(503, { "content-type": "application/json" });
    res.end(JSON.stringify({ error: { code: "fixture_injected_failure", message: "fixture injected failure" } }));
    return;
  }
  if (mode === "truncate") {
    res.writeHead(200, { "content-type": "text/event-stream" });
    res.end('data: {"fixture":"truncated"}\n\n');
    return;
  }
  const tool = mode === "tool";
  const input = fixtureInput(toolName, toolCase, marker, protocol);
  const argumentsJson = JSON.stringify(input);
  const call = { id: callId, type: "function", function: { name: toolName, arguments: argumentsJson } };
  if (protocol === "chat_completions") {
    const message = tool ? { role: "assistant", content: null, tool_calls: [call] } : { role: "assistant", content: SYNTHETIC_TEXT };
    const finish = tool ? "tool_calls" : "stop";
    if (!stream) {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ id: "chatcmpl-fixture", object: "chat.completion", choices: [{ index: 0, message, finish_reason: finish }] }));
    } else {
      res.writeHead(200, { "content-type": "text/event-stream" });
      const delta = tool ? { role: "assistant", tool_calls: [{ index: 0, ...call }] } : message;
      res.end(`data: ${JSON.stringify({ id: "chatcmpl-fixture", choices: [{ index: 0, delta, finish_reason: null }] })}\n\ndata: ${JSON.stringify({ id: "chatcmpl-fixture", choices: [{ index: 0, delta: {}, finish_reason: finish }] })}\n\ndata: [DONE]\n\n`);
    }
    return;
  }
  if (protocol === "responses") {
    const output = tool ? { id: "fc-fixture", type: "function_call", call_id: callId, name: toolName, arguments: argumentsJson, status: "completed" } : { id: "msg-fixture", type: "message", status: "completed", role: "assistant", content: [{ type: "output_text", text: SYNTHETIC_TEXT, annotations: [] }] };
    const response = { id: "resp-fixture", object: "response", status: "completed", model: alias, output: [output], usage: { input_tokens: 1, output_tokens: 1, total_tokens: 2 } };
    if (!stream) { res.writeHead(200, { "content-type": "application/json" }); res.end(JSON.stringify(response)); return; }
    res.writeHead(200, { "content-type": "text/event-stream" });
    const events = [["response.created", { response: { ...response, status: "in_progress", output: [], usage: null } }],
      ["response.output_item.added", { output_index: 0, item: tool ? {...output,status:"in_progress",arguments:""} : output }],
      ...(tool ? [["response.function_call_arguments.delta", {item_id:output.id,output_index:0,delta:argumentsJson}],["response.function_call_arguments.done", {item_id:output.id,output_index:0,arguments:argumentsJson}]] : []),
      ["response.output_item.done", { output_index: 0, item: output }], ["response.completed", { response }]];
    res.end(events.map(([type, data], sequence_number) => `event: ${type}\ndata: ${JSON.stringify({ type, sequence_number, ...data })}\n\n`).join(""));
    return;
  }
  const content = tool ? { type: "tool_use", id: callId, name: toolName, input } : { type: "text", text: SYNTHETIC_TEXT };
  const stop = tool ? "tool_use" : "end_turn";
  const message = { id: "msg-fixture", type: "message", role: "assistant", model: alias, content: [content], stop_reason: stop, usage: { input_tokens: 1, output_tokens: 1 } };
  if (!stream) { res.writeHead(200, { "content-type": "application/json" }); res.end(JSON.stringify(message)); return; }
  res.writeHead(200, { "content-type": "text/event-stream" });
  const events = [["message_start", { message: { ...message, content: [], stop_reason: null } }], ["content_block_start", { index: 0, content_block: tool ? {...content,input:{}} : content }],
    ...(tool ? [["content_block_delta", {index:0,delta:{type:"input_json_delta",partial_json:argumentsJson}}]] : []),
    ["content_block_stop", { index: 0 }], ["message_delta", { delta: { stop_reason: stop, stop_sequence: null }, usage: { output_tokens: 1 } }], ["message_stop", {}]];
  res.end(events.map(([type, data]) => `event: ${type}\ndata: ${JSON.stringify({ type, ...data })}\n\n`).join(""));
}
