// Task 4: 回环模型 fixture 契约测试。
// fixture 只绑 127.0.0.1:0;四协议最小响应;观测日志不含请求正文;
// 预算超限置 exhausted。
import { test } from "node:test";
import assert from "node:assert/strict";
import { startFixture } from "./dev-verify-fixture.mjs";

const KEY = "sk-verify-synthetic-key-not-real";

test("models 目录只含 live-a/live-b 且声明 thinking;四协议最小请求成功", async () => {
  const fx = await startFixture({ apiKey: KEY });
  try {
    const models = await (await fetch(`${fx.origin}/v1/models`)).json();
    assert.deepEqual(models.data.map((m) => m.id).sort(), ["live-a", "live-b"]);
    assert.ok(models.data[0].capabilities.includes("thinking"));
    const chat = await fetch(`${fx.origin}/v1/chat/completions`, {
      method: "POST",
      headers: { "content-type": "application/json", authorization: `Bearer ${KEY}` },
      body: JSON.stringify({ model: "live-a", messages: [{ role: "user", content: "hi" }] }),
    });
    assert.equal(chat.status, 200);
    assert.equal((await chat.json()).choices[0].message.role, "assistant");
    for (const path of ["/v1/responses", "/v1/messages"]) {
      const res = await fetch(`${fx.origin}${path}`, {
        method: "POST",
        headers: { "content-type": "application/json", "x-api-key": KEY, authorization: `Bearer ${KEY}` },
        body: JSON.stringify({ model: "live-a" }),
      });
      assert.equal(res.status, 200, path);
    }
  } finally { await fx.close(); }
});

test("chat completions SSE 流式逐 chunk 且 [DONE] 收尾", async () => {
  const fx = await startFixture({ apiKey: KEY });
  try {
    const res = await fetch(`${fx.origin}/v1/chat/completions`, {
      method: "POST",
      headers: { "content-type": "application/json", authorization: `Bearer ${KEY}` },
      body: JSON.stringify({ model: "live-a", messages: [], stream: true }),
    });
    assert.equal(res.status, 200);
    assert.match(res.headers.get("content-type") ?? "", /text\/event-stream/);
    const text = await res.text();
    assert.match(text, /^data: /m);
    assert.ok(text.includes('"delta"'));
    assert.ok(text.trimEnd().endsWith("data: [DONE]"), "SSE 必须以 [DONE] 收尾");
  } finally { await fx.close(); }
});

test("Responses SSE includes a completed synthetic message", async () => {
  const fx = await startFixture({ apiKey: KEY });
  try {
    const res = await fetch(`${fx.origin}/v1/responses`, {
      method: "POST", headers: { "content-type": "application/json", authorization: `Bearer ${KEY}` },
      body: JSON.stringify({ model: "live-a", input: "hi", stream: true }),
    });
    assert.match(res.headers.get("content-type") ?? "", /text\/event-stream/);
    const text = await res.text();
    assert.match(text, /event: response.output_text.delta\n/);
    assert.match(text, /event: response.completed\n/);
    assert.equal(fx.observations().length, 1);
  } finally { await fx.close(); }
});

test("鉴权不匹配 401;观测日志无请求正文;超预算置 exhausted", async () => {
  const fx = await startFixture({ apiKey: KEY });
  try {
    const res = await fetch(`${fx.origin}/v1/chat/completions`, {
      method: "POST",
      headers: { "content-type": "application/json", authorization: "Bearer wrong" },
      body: JSON.stringify({ model: "live-a", messages: [] }),
    });
    assert.equal(res.status, 401);
    await fetch(`${fx.origin}/v1/models`);
    const obs = fx.observations();
    assert.ok(obs.length >= 1);
    for (const o of obs) {
      assert.ok(!("body" in o) && !("prompt" in o), "observation must not carry request body");
      assert.deepEqual(Object.keys(o).sort(), ["alias", "auth_matched", "outcome", "path", "protocol", "request_bytes", "seq"]);
    }
    // seq 单调递增;401 观测 outcome 为 rejected
    const seqs = obs.map((o) => o.seq);
    assert.deepEqual([...seqs].sort((a, b) => a - b), seqs);
    assert.ok(obs.some((o) => o.outcome === "rejected" && o.auth_matched === false));
    assert.ok(obs.some((o) => o.path === "/v1/models" && o.outcome === "ok"));
  } finally { await fx.close(); }
});

test("请求体 > 1 MiB → 429 fixture_budget_exceeded 且后续全部 429;reset() 恢复", async () => {
  const fx = await startFixture({ apiKey: KEY });
  try {
    const big = await fetch(`${fx.origin}/v1/chat/completions`, {
      method: "POST",
      headers: { "content-type": "application/json", authorization: `Bearer ${KEY}` },
      body: JSON.stringify({ model: "live-a", messages: [{ role: "user", content: "x".repeat(1024 * 1024 + 1) }] }),
    });
    assert.equal(big.status, 429);
    assert.equal((await big.json()).error.code, "fixture_budget_exceeded");
    const after = await fetch(`${fx.origin}/v1/models`);
    assert.equal(after.status, 429);
    fx.reset();
    const models = await fetch(`${fx.origin}/v1/models`);
    assert.equal(models.status, 200);
  } finally { await fx.close(); }
});

test("受控阻塞仅释放指定请求，失败和截断后正常请求可恢复", async () => {
  const fx = await startFixture({ apiKey: KEY });
  const post = () => fetch(`${fx.origin}/v1/chat/completions`, {
    method: "POST", headers: {"content-type": "application/json", authorization: `Bearer ${KEY}`},
    body: JSON.stringify({model: "live-a", stream: true}),
  });
  try {
    fx.queueControl({protocol: "chat_completions", mode: "hold"});
    const heldResponse = post();
    for (let i = 0; i < 100 && fx.held().length === 0; i++) await new Promise((r) => setTimeout(r, 10));
    const [held] = fx.held();
    assert.ok(held?.id);
    assert.equal(fx.releaseHeld("unknown"), false);
    assert.equal(fx.releaseHeld(held.id), true);
    assert.match(await (await heldResponse).text(), /\[DONE\]/);
    fx.queueControl({protocol: "chat_completions", mode: "failure"});
    assert.equal((await post()).status, 503);
    fx.queueControl({protocol: "chat_completions", mode: "truncate"});
    const truncated = await (await post()).text();
    assert.match(truncated, /data:/);
    assert.doesNotMatch(truncated, /\[DONE\]/);
    assert.match(await (await post()).text(), /\[DONE\]/);
  } finally { await fx.close(); }
});

test("三个协议的受控工具响应携带工具调用且正常终局，非法控制拒绝", async () => {
  const fx = await startFixture({ apiKey: KEY });
  try {
    assert.throws(() => fx.queueControl({protocol: "unknown", mode: "tool"}), /control/);
    assert.throws(() => fx.queueControl({protocol: "chat_completions", mode: "tool", toolName: "bad name"}), /control/);
    assert.throws(() => fx.queueControl({protocol: "chat_completions", mode: "tool", toolName: "arbitrary_tool"}), /control/);
    for (const [protocol, path, marker] of [
      ["chat_completions", "/v1/chat/completions", /tool_calls/],
      ["responses", "/v1/responses", /function_call/],
      ["messages", "/v1/messages", /tool_use/],
    ]) {
      fx.queueControl({protocol, mode: "tool", toolName: "fixture_tool"});
      const response = await fetch(`${fx.origin}${path}`, {
        method: "POST", headers: {"content-type": "application/json", authorization: `Bearer ${KEY}`},
        body: JSON.stringify({model: "live-a", stream: true}),
      });
      assert.equal(response.status, 200);
      const text = await response.text();
      assert.match(text, marker);
      assert.match(text, /fixture_tool/);
      if (protocol === "chat_completions") assert.match(text, /\[DONE\]/);
      else if (protocol === "responses") assert.match(text, /response.completed/);
      else assert.match(text, /message_stop/);
    }
  } finally { await fx.close(); }
});

test("受控 shell 工具参数来自固定无副作用样例，不能自定义命令", async () => {
  const fx = await startFixture({ apiKey: KEY });
  try {
    assert.throws(() => fx.queueControl({protocol: "messages", mode: "tool", toolName: "Bash", toolCase: "rm -rf"}), /control/);
    assert.throws(() => fx.queueControl({protocol: "messages", mode: "tool", toolName: "Unknown", toolCase: "safe-shell"}), /control/);
    fx.queueControl({protocol: "messages", mode: "tool", toolName: "Bash", toolCase: "safe-shell"});
    const res = await fetch(`${fx.origin}/v1/messages`, {method: "POST", headers: {"content-type": "application/json", authorization: `Bearer ${KEY}`}, body: JSON.stringify({model: "live-a"})});
    const data = await res.json();
    assert.deepEqual(data.content[0].input, {command: "printf kaya_fixture"});
  } finally { await fx.close(); }
});

test("清理控制票会终止未释放阻塞并防止旧票污染后续请求", async () => {
  const fx = await startFixture({ apiKey: KEY });
  const post = () => fetch(`${fx.origin}/v1/chat/completions`, {method:"POST", headers:{"content-type":"application/json",authorization:`Bearer ${KEY}`}, body:JSON.stringify({model:"live-a"})});
  try {
    fx.queueControl({protocol:'chat_completions',mode:'hold'});
    const pending = post().catch(() => null);
    for (let i=0; i<100 && fx.held().length===0; i++) await new Promise((r)=>setTimeout(r,10));
    assert.equal(fx.held().length, 1);
    fx.queueControl({protocol:'chat_completions',mode:'failure'});
    fx.clearControls();
    assert.equal(await pending, null);
    assert.equal(fx.held().length, 0);
    assert.equal((await post()).status, 200);
  } finally { await fx.close(); }
});

test("不透明标识只在内存中匹配对应请求，旁路请求不能抢票且收据带单调时间", async () => {
  const fx = await startFixture({apiKey:KEY});
  const post = (text) => fetch(`${fx.origin}/v1/chat/completions`, {method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a',messages:[{role:'user',content:text}]})});
  const marker = 'g2-0123456789abcdef0123456789abcdef';
  try {
    fx.queueControl({protocol:'chat_completions',mode:'hold',marker});
    assert.equal((await post('another request')).status, 200);
    assert.equal(fx.held().length, 0);
    const pending = post(`controlled ${marker}`);
    for (let i=0; i<100 && fx.held().length===0; i++) await new Promise((r)=>setTimeout(r,10));
    const held=fx.held()[0];
    assert.ok(Number.isSafeInteger(held.truth_ms) && held.truth_ms >= 0);
    assert.ok(!JSON.stringify(fx.observations()).includes(marker));
    assert.equal(fx.releaseHeld(held.id), true);
    assert.equal((await pending).status, 200);
  } finally { await fx.close(); }
});

test('按 marker 发出的失败回执和下一次重试阻塞可独立关联且不暴露正文', async () => {
  const fx = await startFixture({apiKey:KEY});
  const marker='g2-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa';
  const post=(text)=>fetch(`${fx.origin}/v1/chat/completions`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a',messages:[{role:'user',content:text}]})});
  try {
    const failed=fx.queueControl({protocol:'chat_completions',mode:'failure',marker});
    const retry=fx.queueControl({protocol:'chat_completions',mode:'hold',marker});
    assert.equal((await post('unrelated')).status,200);
    assert.equal(fx.receipts().length,0);
    assert.equal((await post(marker)).status,503);
    const receipt=fx.receipts().find((x)=>x.id===failed);
    assert.equal(receipt.mode,'failure'); assert.equal(receipt.protocol,'chat_completions');
    assert.ok(Number.isSafeInteger(receipt.truth_ms));
    const pending=post(marker);
    for(let i=0;i<100 && !fx.held().length;i++) await new Promise((r)=>setTimeout(r,10));
    const held=fx.held()[0]; assert.equal(held.control_id,retry); assert.ok(held.truth_ms>=receipt.truth_ms);
    assert.ok(!JSON.stringify({observations:fx.observations(),receipts:fx.receipts(),held:fx.held()}).includes(marker));
    assert.equal(fx.releaseHeld(held.id),true); assert.equal((await pending).status,200);
  } finally {await fx.close();}
});
test('反例控制面必须同时确认没有排队票或阻塞请求',async()=>{
 const fx=await startFixture({apiKey:KEY});
 try {
  assert.equal(fx.controlsIdle(),true);
  fx.queueControl({protocol:'responses',mode:'failure',marker:'g2-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'});
  assert.equal(fx.controlsIdle(),false);
  fx.clearControls();assert.equal(fx.controlsIdle(),true);
 } finally {await fx.close();}
});

test('等待场景只对本次显式声明且 schema 接纳的闭集安全工具发固定响应',async()=>{
 const fx=await startFixture({apiKey:KEY});
 const marker='g2-dddddddddddddddddddddddddddddddd';
 const path='/v1/chat/completions';
 const schema={type:'object',properties:{command:{type:'string'},description:{type:'string'}},required:['command','description'],additionalProperties:false};
 const post=(tools,match=marker)=>fetch(`${fx.origin}${path}`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a',messages:[{role:'user',content:match}],tools})});
 try {
  const id=fx.queueControl({protocol:'chat_completions',mode:'tool',toolCase:'permission-wait',toolName:'bash',marker});
  assert.equal((await post([], 'unrelated')).status,200);assert.equal(fx.receipts().length,0);
  const response=await post([{type:'function',function:{name:'bash',parameters:schema}}]);assert.equal(response.status,200);
  const result=await response.json();const call=result.choices[0].message.tool_calls[0];
  assert.equal(call.function.name,'bash');assert.deepEqual(JSON.parse(call.function.arguments),{command:'printf kaya_fixture_g2w-dddddddddddddddd',description:'fixture'});
  assert.equal(fx.receipts().find((r)=>r.id===id)?.outcome,'sent');
  assert.ok(!JSON.stringify({receipts:fx.receipts(),observations:fx.observations()}).includes(marker));
  const bad=fx.queueControl({protocol:'chat_completions',mode:'tool',toolCase:'permission-wait',toolName:'bash',marker});
  assert.equal((await post([{type:'function',function:{name:'bash',parameters:{...schema,required:['command','unprovided']}}}])).status,422);
  assert.equal(fx.receipts().find((r)=>r.id===bad)?.outcome,'schema_rejected');
  assert.throws(()=>fx.queueControl({protocol:'chat_completions',mode:'tool',toolCase:'permission-wait',toolName:'bash',marker,command:'rm -rf /'}),/fixture_control_invalid/);
 } finally {await fx.close();}
});

test('input-wait 闭集响应走 Responses 与 Anthropic 协议，工具名和参数无自定义入口',async()=>{
 const fx=await startFixture({apiKey:KEY});const marker='g2-eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee';
 const option={type:'object',properties:{label:{type:'string'},description:{type:'string'}},required:['label','description'],additionalProperties:false};
 const q=(props,required)=>({type:'object',properties:{questions:{type:'array',items:{type:'object',properties:{...props,options:{type:'array',items:option,minItems:2}},required},minItems:1,maxItems:1}},required:['questions'],additionalProperties:false});
 const cases=[
  {protocol:'responses',path:'/v1/responses',name:'request_user_input',schema:q({id:{type:'string'},header:{type:'string'},question:{type:'string'}},['id','header','question','options'])},
  {protocol:'messages',path:'/v1/messages',name:'AskUserQuestion',schema:q({header:{type:'string'},question:{type:'string'},multiSelect:{type:'boolean'}},['header','question','options','multiSelect'])},
 ];
 try {for(const c of cases){
  const id=fx.queueControl({protocol:c.protocol,mode:'tool',toolCase:'input-wait',toolName:c.name,marker});
  const tool=c.protocol==='responses'?{type:'function',name:c.name,parameters:c.schema}:{name:c.name,input_schema:c.schema};
  const response=await fetch(`${fx.origin}${c.path}`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a',input:marker,tools:[tool]})});
  assert.equal(response.status,200);const body=await response.json();const call=c.protocol==='responses'?body.output[0]:body.content[0];assert.equal(call.name,c.name);
  const args=c.protocol==='responses'?JSON.parse(call.arguments):call.input;assert.ok(args.questions[0].question.includes('g2w-eeeeeeeeeeeeeeee'));
  assert.equal(fx.receipts().find((r)=>r.id===id)?.outcome,'sent');
 }
 assert.throws(()=>fx.queueControl({protocol:'responses',mode:'tool',toolCase:'input-wait',toolName:'shell_command',marker}),/fixture_control_invalid/);
 } finally {await fx.close();}
});
test('streaming 工具响应包含实际参数增量及协议终局',async()=>{
 const fx=await startFixture({apiKey:KEY});
 try {for(const [protocol,path,name,delta] of [['responses','/v1/responses','shell_command','response.function_call_arguments.delta'],['messages','/v1/messages','Bash','input_json_delta']]){
  fx.queueControl({protocol,mode:'tool',toolCase:'safe-shell',toolName:name});
  const response=await fetch(`${fx.origin}${path}`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a',stream:true})});
  const text=await response.text();assert.ok(text.includes(delta));assert.ok(text.includes('printf kaya_fixture'));assert.ok(text.includes(protocol==='responses'?'response.completed':'message_stop'));
 }}finally {await fx.close();}
});
test('原生问答工具不能绕过 input-wait 的 marker 和协议闭集',async()=>{
 const fx=await startFixture({apiKey:KEY});
 try {for(const ticket of [
  {protocol:'responses',mode:'tool',toolName:'request_user_input'},
  {protocol:'messages',mode:'tool',toolCase:'input-wait',toolName:'AskUserQuestion'},
  {protocol:'responses',mode:'tool',toolCase:'input-wait',toolName:'AskUserQuestion',marker:'g2-ffffffffffffffffffffffffffffffff'},
 ]) assert.throws(()=>fx.queueControl(ticket),/fixture_control_invalid/);
 } finally {await fx.close();}
});
test('等待工具对重复声明或未知 schema 约束 fail-closed，拒绝结果不泄露 schema',async()=>{
 const fx=await startFixture({apiKey:KEY});const marker='g2-99999999999999999999999999999999';
 const tool={type:'function',name:'shell_command',parameters:{type:'object',properties:{command:{type:'string'}},required:['command'],additionalProperties:false}};
 const send=(tools)=>fetch(`${fx.origin}/v1/responses`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a',input:marker,tools})});
 try {for(const tools of [[tool,tool],[{...tool,parameters:{$ref:'#/definitions/private_schema'}}]]){
  const id=fx.queueControl({protocol:'responses',mode:'tool',toolName:'shell_command',toolCase:'permission-wait',marker});
  const res=await send(tools);assert.equal(res.status,422);const body=await res.text();assert.ok(!body.includes('private_schema'));assert.equal(fx.receipts().find((r)=>r.id===id).outcome,'schema_rejected');
 }} finally {await fx.close();}
});
test('同票 schema 拒因是闭集且不改变真实工具发送门',async()=>{
 const fx=await startFixture({apiKey:KEY}),marker='g2-77777777777777777777777777777777',privateName='private_schema_do_not_log';
 const base={type:'object',properties:{command:{type:'string'}},required:['command'],additionalProperties:false};
 const definition=(schema)=>({type:'function',name:'shell_command',parameters:schema});
 const tests=[
  {tools:[],reason:'definitions_missing'},
  {tools:[definition(base),definition(base)],reason:'definitions_duplicate'},
  {tools:[definition({...base,required:['command',privateName]})],reason:'parameter_mismatch'},
  ...[['$schema','keyword_schema'],['$defs','keyword_defs'],['$ref','keyword_ref'],['anyOf','keyword_any_of'],['pattern','keyword_pattern'],[privateName,'keyword_other'],['toString','keyword_other'],['__proto__','keyword_other']].map(([key,reason])=>({tools:[definition({...base,[key]:privateName})],reason})),
  {tools:[definition({...base,properties:{command:{type:'string',pattern:privateName}}})],reason:'keyword_pattern'},
  {tools:[definition({...base,properties:{command:{type:'integer'}}})],reason:'schema_type_unsupported'},
  {tools:[definition(null)],reason:'schema_invalid'},
 ];
 try {for(const t of tests){
  const id=fx.queueControl({protocol:'responses',mode:'tool',toolName:'shell_command',toolCase:'permission-wait',marker});
  const res=await fetch(`${fx.origin}/v1/responses`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a',input:marker,tools:t.tools})});
  assert.equal(res.status,422);const body=await res.text(),receipt=fx.receipts().find(v=>v.id===id);
  assert.equal(receipt.outcome,'schema_rejected');assert.equal(receipt.schema_reason,t.reason);
  assert.ok(!JSON.stringify({body,receipt}).includes(privateName));assert.ok(!JSON.stringify(receipt).includes(marker));
 }
 const allowed=fx.queueControl({protocol:'responses',mode:'tool',toolName:'shell_command',toolCase:'permission-wait',marker});
 const ok=await fetch(`${fx.origin}/v1/responses`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a',input:marker,tools:[definition(base)]})});
 assert.equal(ok.status,200);assert.equal(fx.receipts().find(v=>v.id===allowed)?.outcome,'sent');assert.equal(Object.hasOwn(fx.receipts().find(v=>v.id===allowed),'schema_reason'),false);
 } finally {await fx.close();}
});
test('反例请求空闲包含普通请求的半包阶段和连接关闭',async()=>{
 const {request}=await import('node:http');const fx=await startFixture({apiKey:KEY});
 try {
  assert.equal(fx.requestsIdle(),true);
  const req=request(`${fx.origin}/v1/chat/completions`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`,'transfer-encoding':'chunked'}});
  req.on('error',()=>{});req.write('{"model":');
  for(let i=0;i<100&&fx.requestsIdle();i++)await new Promise((r)=>setTimeout(r,5));
  assert.equal(fx.controlsIdle(),true);assert.equal(fx.requestsIdle(),false);
  req.destroy();
  for(let i=0;i<100&&!fx.requestsIdle();i++)await new Promise((r)=>setTimeout(r,5));
  assert.equal(fx.requestsIdle(),true);
 } finally {await fx.close();}
});

test("marker-bound held client disconnect is distinct from fixture release and cleanup", async () => {
  const fixture = await startFixture({ apiKey: KEY });
  const call = async (marker, abort) => fetch(`${fixture.origin}/v1/responses`, {
    method: "POST", signal: abort.signal,
    headers: { "content-type": "application/json", authorization: `Bearer ${KEY}` },
    body: JSON.stringify({ model: "live-a", input: marker }),
  }).catch(() => null);
  const eventually = async (sample) => {
    for (let i = 0; i < 100; i++) {
      const result = sample();
      if (result) return result;
      await new Promise((resolve) => setTimeout(resolve, 5));
    }
    throw new Error("loopback deadline");
  };
  try {
    const marker = `g2-${"a".repeat(32)}`;
    const first = fixture.queueControl({ protocol: "responses", mode: "hold", marker });
    const firstAbort = new AbortController();
    const request = call(marker, firstAbort);
    const held = await eventually(() => fixture.held()[0]);
    assert.equal(held.control_id, first);
    firstAbort.abort();
    await request;
    const receipt = await eventually(() => fixture.receipts()[0]);
    assert.equal(receipt.id, first);
    assert.equal(receipt.held_id, held.id);
    assert.equal(receipt.outcome, "client_closed");
    assert.equal(fixture.completedHolds().some((item)=>item.id===first),false);
    assert.ok(receipt.truth_ms >= held.truth_ms);

    const second = fixture.queueControl({ protocol: "responses", mode: "hold", marker });
    const releaseRequest = call(marker, new AbortController());
    const releaseId = await eventually(() => fixture.held().find((item) => item.control_id === second));
    assert.ok(fixture.releaseHeld(releaseId.id));
    assert.equal((await releaseRequest).status, 200);
    assert.equal(fixture.receipts().some((item) => item.id === second), false);

    fixture.queueControl({ protocol: "responses", mode: "hold", marker });
    const cleanupRequest = call(marker, new AbortController());
    await eventually(() => fixture.held()[0]);
    fixture.clearControls();
    await cleanupRequest;
    assert.deepEqual(fixture.receipts(), []);
    assert.deepEqual(fixture.completedHolds(), []);
  } finally {
    await fixture.close();
  }
});
test('可精确只读确认单张控制票尚未消费，其他票和无效 id 不冒充',async()=>{
 const fx=await startFixture({apiKey:KEY});const marker='g2-77777777777777777777777777777777';
 try {const id=fx.queueControl({protocol:'responses',mode:'hold',marker});assert.equal(fx.controlPending(id),true);assert.equal(fx.controlPending('control-999999'),false);assert.equal(fx.controlPending({}),false);
  const request=fetch(`${fx.origin}/v1/responses`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a',input:marker})});
  for(let i=0;i<100&&!fx.held().length;i++)await new Promise((r)=>setTimeout(r,5));
  assert.equal(fx.controlPending(id),false);assert.equal(fx.releaseHeld(fx.held()[0].id),true);assert.equal((await request).status,200);
 }finally{await fx.close();}
});

test("discardControl aborts only its own held ticket and is idempotent after release", async () => {
  const fixture = await startFixture({ apiKey: KEY });
  const send = (marker) => fetch(`${fixture.origin}/v1/responses`, {
    method: "POST",
    headers: { "content-type": "application/json", authorization: `Bearer ${KEY}` },
    body: JSON.stringify({ model: "live-a", input: marker }),
  }).catch(() => null);
  try {
    const firstMarker = `g2-${"b".repeat(32)}`;
    const secondMarker = `g2-${"c".repeat(32)}`;
    const first = fixture.queueControl({ protocol: "responses", mode: "hold", marker: firstMarker });
    const second = fixture.queueControl({ protocol: "responses", mode: "hold", marker: secondMarker });
    const firstCall = send(firstMarker);
    const secondCall = send(secondMarker);
    for (let i = 0; i < 100 && fixture.held().length !== 2; i++) {
      await new Promise((resolve) => setTimeout(resolve, 5));
    }
    assert.equal(fixture.held().length, 2);
    assert.equal(fixture.discardControl("control-999"), false);
    assert.ok(fixture.discardControl(first));
    assert.equal(await firstCall, null);
    assert.ok(fixture.discardControl(first));
    assert.deepEqual(fixture.held().map((row) => row.control_id), [second]);
    assert.deepEqual(fixture.receipts(), []);
    assert.ok(fixture.releaseHeld(fixture.held()[0].id));
    assert.equal((await secondCall).status, 200);
    assert.ok(fixture.discardControl(second));
  } finally {
    await fixture.close();
  }
});
test('marker-bound released hold records only its own finished response; discard clears and cannot fabricate it',async()=>{
 const fx=await startFixture({apiKey:KEY}),marker=`g2-${'b'.repeat(32)}`;
 try {
  const id=fx.queueControl({protocol:'responses',mode:'hold',marker});
  const request=fetch(`${fx.origin}/v1/responses`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a',input:marker})});
  let held;for(let i=0;i<200 && !held;i++){held=fx.held().find(x=>x.control_id===id);if(!held)await new Promise(r=>setTimeout(r,5));}
  assert.ok(held);assert.deepEqual(fx.completedHolds(),[]);assert.equal(fx.releaseHeld(held.id),true);await (await request).text();
  const receipt=fx.completedHolds().find(x=>x.id===id);assert.deepEqual(Object.keys(receipt).sort(),['held_id','id','outcome','protocol','truth_ms']);
  assert.equal(receipt.held_id,held.id);assert.equal(receipt.protocol,'responses');assert.equal(receipt.outcome,'response_finished');assert.ok(receipt.truth_ms>=held.truth_ms);
  assert.ok(!JSON.stringify(receipt).includes(marker));assert.equal(fx.discardControl(id),true);assert.deepEqual(fx.completedHolds(),[]);
 } finally {await fx.close();}
});

test('each tool control has a unique private call identity, stable across protocol frames and revoked on cleanup', async () => {
  const fx = await startFixture({apiKey:KEY});
  const ids=[];
  try {
    for (const [protocol,path] of [['chat_completions','/v1/chat/completions'],['responses','/v1/responses'],['messages','/v1/messages']]) {
      for (const stream of [false,true]) {
        const control=fx.queueControl({protocol,mode:'tool',toolName:'fixture_tool'});
        assert.equal(fx.toolCallMatches(control,'call-fixture'),false);
        const response=await fetch(`${fx.origin}${path}`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a',stream})});
        const raw=await response.text();
        const frames=stream ? raw.split('\n').filter((line)=>line.startsWith('data: {')).map((line)=>JSON.parse(line.slice(6))) : [JSON.parse(raw)];
        const seen=[];
        for(const frame of frames) {
          const candidate=protocol==='chat_completions' ? (frame.choices?.[0]?.message?.tool_calls?.[0]?.id ?? frame.choices?.[0]?.delta?.tool_calls?.[0]?.id) : protocol==='responses' ? (frame.output?.[0]?.call_id ?? frame.item?.call_id ?? frame.response?.output?.[0]?.call_id) : (frame.content?.[0]?.id ?? frame.content_block?.id ?? frame.message?.content?.[0]?.id);
          if(candidate)seen.push(candidate);
        }
        assert.ok(seen.length>0); assert.ok(seen.every((v)=>v===seen[0]));
        assert.match(seen[0],/^call-[a-f0-9]{32}-[1-9]\d*$/);
        assert.equal(fx.toolCallMatches(control,seen[0]),true);
        assert.equal(fx.toolCallMatches('control-999999',seen[0]),false);
        assert.equal(fx.toolCallMatches(control,'call-fixture'),false);
        ids.push(seen[0]);
        assert.equal(fx.discardControl(control),true);
        assert.equal(fx.toolCallMatches(control,seen[0]),false);
      }
    }
    assert.equal(new Set(ids).size,ids.length);
    assert.ok(!JSON.stringify(fx.observations()).includes(ids[0]));
    assert.ok(!JSON.stringify(fx.receipts()).includes(ids[0]));
  } finally {await fx.close();}
});

test('call identity cannot join a different ticket or survive global cleanup', async () => {
  const fx=await startFixture({apiKey:KEY});
  try {
    const first=fx.queueControl({protocol:'chat_completions',mode:'tool',toolName:'fixture_tool'});
    const second=fx.queueControl({protocol:'chat_completions',mode:'tool',toolName:'fixture_tool'});
    const post=async()=>fetch(`${fx.origin}/v1/chat/completions`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a'})});
    const firstId=(await (await post()).json()).choices[0].message.tool_calls[0].id;
    assert.equal(fx.toolCallMatches(second,firstId),false);
    const secondId=(await (await post()).json()).choices[0].message.tool_calls[0].id;
    assert.notEqual(firstId,secondId);
    assert.equal(fx.toolCallMatches(first,secondId),false);
    assert.equal(fx.toolCallMatches(second,secondId),true);
    fx.clearControls();
    assert.equal(fx.toolCallMatches(first,firstId),false);
    assert.equal(fx.toolCallMatches(second,secondId),false);
  } finally {await fx.close();}
});

test('Kimi cancellation response is exact, post-window, unique, same-call and private',async()=>{
 const fx=await startFixture({apiKey:KEY});const marker='g2-11111111111111111111111111111111';
 const schema={type:'object',properties:{questions:{type:'array',items:{type:'object',properties:{header:{type:'string'},question:{type:'string'},options:{type:'array',items:{type:'object',properties:{label:{type:'string'},description:{type:'string'}},required:['label','description'],additionalProperties:false}},multi_select:{type:'boolean'}},required:['header','question','options','multi_select'],additionalProperties:false}}},required:['questions'],additionalProperties:false};
 const send=(messages,tools)=>fetch(`${fx.origin}/v1/chat/completions`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a',messages,...(tools?{tools}:{} )})});
 try {
  const ticket=fx.queueControl({protocol:'chat_completions',mode:'tool',toolCase:'input-wait',toolName:'AskUserQuestion',marker});
  const res=await send([{role:'user',content:marker}],[{type:'function',function:{name:'AskUserQuestion',parameters:schema}}]);
  const call=(await res.json()).choices[0].message.tool_calls[0];
  assert.deepEqual(fx.cancellationResponse(ticket),{state:'pending'});
  assert.equal(fx.beginCancellationWindow(ticket),true);
  const history=(id,content)=>[{role:'user',content:marker},{role:'assistant',content:null,tool_calls:[call]},{role:'tool',tool_call_id:id,content}];
  const payload=JSON.stringify({answers:{},note:'User dismissed the question without answering.'});
  await (await send(history('other-id',payload))).text();
  assert.deepEqual(fx.cancellationResponse(ticket),{state:'pending'});
  await (await send(history(call.id,payload))).text();
  const receipt=fx.cancellationResponse(ticket);assert.equal(receipt.state,'received');assert.ok(Number.isSafeInteger(receipt.truth_ms));
  assert.ok(!JSON.stringify({receipt,logs:fx.observations(),receipts:fx.receipts()}).includes(call.id));
  assert.ok(!JSON.stringify({receipt,logs:fx.observations(),receipts:fx.receipts()}).includes(marker));
  await (await send(history(call.id,payload))).text();
  assert.deepEqual(fx.cancellationResponse(ticket),{state:'invalid'});
  fx.discardControl(ticket);assert.deepEqual(fx.cancellationResponse(ticket),{state:'unavailable'});
 } finally {await fx.close();}
});

test('Kimi cancellation rejects pre-window, wrong content, and mismatched conversation',async()=>{
 const marker='g2-22222222222222222222222222222222';
 const schema={type:'object',properties:{questions:{type:'array',items:{type:'object',properties:{header:{type:'string'},question:{type:'string'},options:{type:'array',items:{type:'object',properties:{label:{type:'string'},description:{type:'string'}},required:['label','description'],additionalProperties:false}},multi_select:{type:'boolean'}},required:['header','question','options','multi_select'],additionalProperties:false}}},required:['questions'],additionalProperties:false};
 for(const variant of ['early','content','marker','duplicate','args']) {
  const fx=await startFixture({apiKey:KEY});
  const send=(messages,tools)=>fetch(`${fx.origin}/v1/chat/completions`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a',messages,...(tools?{tools}:{})})});
  try {
   const id=fx.queueControl({protocol:'chat_completions',mode:'tool',toolCase:'input-wait',toolName:'AskUserQuestion',marker});
   const call=(await (await send([{role:'user',content:marker}],[{type:'function',function:{name:'AskUserQuestion',parameters:schema}}])).json()).choices[0].message.tool_calls[0];
   if(variant!=='early')assert.equal(fx.beginCancellationWindow(id),true);
   const payload=JSON.stringify({answers:{},note:variant==='content'?'other':'User dismissed the question without answering.'});
   const assistant=variant==='args'?{...call,function:{...call.function,arguments:'{}'}}:call;
   const tool={role:'tool',tool_call_id:call.id,content:payload};
   const messages=[{role:'user',content:variant==='marker'?'wrong':marker},{role:'assistant',content:null,tool_calls:[assistant]},...(variant==='duplicate'?[tool,tool]:[tool])];
   await (await send(messages)).text();assert.deepEqual(fx.cancellationResponse(id),{state:'invalid'},variant);
   assert.equal(fx.beginCancellationWindow(id),false);
  } finally {await fx.close();}
 }
});

test('Kimi chat question obeys installed snake_case multi_select schema',async()=>{
 const fx=await startFixture({apiKey:KEY}),marker='g2-33333333333333333333333333333333';
 const schema={type:'object',properties:{questions:{type:'array',items:{type:'object',properties:{header:{type:'string'},question:{type:'string'},options:{type:'array',items:{type:'object',properties:{label:{type:'string'},description:{type:'string'}},required:['label','description'],additionalProperties:false}},multi_select:{type:'boolean'}},required:['header','question','options','multi_select'],additionalProperties:false}}},required:['questions'],additionalProperties:false};
 try {
  const id=fx.queueControl({protocol:'chat_completions',mode:'tool',toolCase:'input-wait',toolName:'AskUserQuestion',marker});
  const response=await fetch(`${fx.origin}/v1/chat/completions`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a',messages:[{role:'user',content:marker}],tools:[{type:'function',function:{name:'AskUserQuestion',parameters:schema}}]})});
  assert.equal(response.status,200);assert.equal(fx.receipts().find(r=>r.id===id)?.outcome,'sent');assert.equal(Object.hasOwn(fx.receipts().find(r=>r.id===id),'schema_dialect'),false);
  const args=JSON.parse((await response.json()).choices[0].message.tool_calls[0].function.arguments);assert.equal(args.questions[0].multi_select,false);assert.equal(Object.hasOwn(args.questions[0],'multiSelect'),false);
 } finally {await fx.close();}
});
test('仅 Kimi chat 输入问答的根部精确 draft-07 metadata 可通过，其余 schema 仍封闭',async()=>{
 const fx=await startFixture({apiKey:KEY}),marker='g2-44444444444444444444444444444444',draft='http://json-schema.org/draft-07/schema#';
 const option={type:'object',properties:{label:{type:'string'},description:{type:'string'}},required:['label','description'],additionalProperties:false};
 const q={type:'object',properties:{header:{type:'string'},question:{type:'string'},options:{type:'array',items:option,minItems:2,maxItems:4},multi_select:{type:'boolean'}},required:['header','question','options'],additionalProperties:false};
 const base={type:'object',properties:{questions:{type:'array',items:q,minItems:1,maxItems:4}},required:['questions'],additionalProperties:false};
 const cases=[
  {schema:{$schema:draft,...base},expected:200},
  {schema:{$schema:'https://json-schema.org/draft/2020-12/schema',...base},expected:422,reason:'keyword_schema'},
  {schema:{$schema:draft,...base,properties:{...base.properties,unused:{$schema:draft,type:'string'}}},expected:422,reason:'keyword_schema'},
  ...[['$defs','keyword_defs'],['$ref','keyword_ref'],['anyOf','keyword_any_of'],['pattern','keyword_pattern'],['unknown_private_keyword','keyword_other']].map(([key,reason])=>({schema:{$schema:draft,...base,properties:{...base.properties,unused:{type:'string',[key]:'private'}}},expected:422,reason})),
  {schema:{$schema:draft,...base,properties:{...base.properties,unused:{type:'object',properties:{},additionalProperties:{$ref:'private'}}}},expected:422,reason:'schema_invalid'},
  {schema:{$schema:draft,...base,required:['questions','private_required']},expected:422,reason:'parameter_mismatch'},
 ];
 try {for(const item of cases){
  const id=fx.queueControl({protocol:'chat_completions',mode:'tool',toolCase:'input-wait',toolName:'AskUserQuestion',marker});
  if(item.expected===200){const unrelated=await fetch(`${fx.origin}/v1/chat/completions`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a',messages:[{role:'user',content:'unrelated'}],tools:[{type:'function',function:{name:'AskUserQuestion',parameters:item.schema}}]})});assert.equal(unrelated.status,200);await unrelated.text();assert.equal(fx.receipts().some(v=>v.id===id),false);assert.equal(fx.controlPending(id),true);}
  const res=await fetch(`${fx.origin}/v1/chat/completions`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a',messages:[{role:'user',content:marker}],tools:[{type:'function',function:{name:'AskUserQuestion',parameters:item.schema}}]})});
  assert.equal(res.status,item.expected);const body=await res.text(),receipt=fx.receipts().find(v=>v.id===id);
  if(item.expected===200){assert.equal(receipt.outcome,'sent');assert.equal(receipt.schema_dialect,'draft7_root');assert.ok(body.includes('AskUserQuestion'));}else{assert.equal(receipt.outcome,'schema_rejected');assert.equal(receipt.schema_reason,item.reason);assert.equal(Object.hasOwn(receipt,'schema_dialect'),false);assert.ok(!body.includes('private'));}
  assert.ok(!JSON.stringify(receipt).includes(marker));assert.ok(!JSON.stringify(receipt).includes('private_required'));
 }
 const id=fx.queueControl({protocol:'responses',mode:'tool',toolCase:'permission-wait',toolName:'shell_command',marker});
 const other=await fetch(`${fx.origin}/v1/responses`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${KEY}`},body:JSON.stringify({model:'live-a',input:marker,tools:[{type:'function',name:'shell_command',parameters:{$schema:draft,type:'object',properties:{command:{type:'string'}},required:['command']}}]})});
 assert.equal(other.status,422);assert.equal(fx.receipts().find(v=>v.id===id)?.schema_reason,'keyword_schema');assert.equal(Object.hasOwn(fx.receipts().find(v=>v.id===id),'schema_dialect'),false);
 } finally {await fx.close();}
});

test('G2-4: fixture.close() 主动关闭空闲 HTTP keep-alive 连接，不等待 keep-alive 超时', async () => {
  const { Agent, request } = await import('node:http');
  const fx = await startFixture({ apiKey: KEY });
  const agent = new Agent({ keepAlive: true });
  let clientSocket = null;
  let socketAlreadyClosed = false;
  let closeTimer = null;
  let resolveSocketClosed;
  let rejectSocketClosed;
  const socketClosed = new Promise((resolve, reject) => {
    resolveSocketClosed = resolve;
    rejectSocketClosed = reject;
  });
  try {
    await new Promise((resolve, reject) => {
      const req = request(`${fx.origin}/v1/models`, { agent }, (res) => {
        res.resume();
        res.on('end', resolve);
      });
      req.on('socket', (socket) => {
        clientSocket = socket;
        socket.once('close', () => {
          socketAlreadyClosed = true;
          if (closeTimer) clearTimeout(closeTimer);
          resolveSocketClosed();
        });
      });
      req.on('error', reject);
      req.end();
    });
    // http.Agent 会对空闲 keep-alive socket 调用 unref()；server 关闭后保留活跃引用与
    // 有界超时，避免事件循环在内核 FIN 抵达客户端 socket 前耗尽退出（Linux CI 实测）。
    if (!socketAlreadyClosed) {
      clientSocket?.ref?.();
      closeTimer = setTimeout(() => {
        rejectSocketClosed(new Error('idle keep-alive socket did not close promptly'));
      }, 2000);
    }
    await Promise.all([fx.close(), socketClosed]);
    await assert.rejects(fetch(`${fx.origin}/v1/models`, { signal: AbortSignal.timeout(500) }));
  } finally {
    if (closeTimer) clearTimeout(closeTimer);
    agent.destroy();
    await fx.close();
  }
});
