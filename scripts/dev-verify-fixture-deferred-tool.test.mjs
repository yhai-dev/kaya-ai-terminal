import { test } from 'node:test';
import assert from 'node:assert/strict';
import { request } from 'node:http';
import { startFixture } from './dev-verify-fixture.mjs';

const key = 'sk-local-synthetic';
const marker = 'g2-11111111111111111111111111111111';
const control = { protocol:'chat_completions', mode:'tool', toolCase:'input-wait', toolName:'AskUserQuestion', marker, deferTool:true };
const schema = {type:'object',properties:{questions:{type:'array',items:{type:'object',properties:{header:{type:'string'},question:{type:'string'},options:{type:'array',items:{type:'object',properties:{label:{type:'string'},description:{type:'string'}},required:['label','description'],additionalProperties:false}},multi_select:{type:'boolean'}},required:['header','question','options','multi_select'],additionalProperties:false}}},required:['questions'],additionalProperties:false};
const pause = () => new Promise(r => setTimeout(r, 5));
async function until(predicate) { for (let i=0; i<200 && !predicate(); i++) await pause(); assert.ok(predicate(), 'timed out waiting for fixture'); }
function send(fx, parameters=schema) {
  let bytes = ''; let status;
  const req = request(`${fx.origin}/v1/chat/completions`, {method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${key}`}}, res => { status=res.statusCode; res.on('data', chunk => { bytes += chunk; }); });
  req.on('error', () => {});
  req.end(JSON.stringify({model:'live-a',messages:[{role:'user',content:marker}],tools:[{type:'function',function:{name:'AskUserQuestion',parameters}}]}));
  return {req, get bytes(){return bytes;}, get status(){return status;}};
}

test('deferred Kimi tool sends no response before release and records same ticket after release', async () => {
  const fx = await startFixture({apiKey:key,quietWindow:true}); let client;
  try {
    const window = fx.beginNoRequestWindow();
    const id = fx.queueControl(control); client = send(fx);
    await until(() => fx.held().length === 1);
    const held = fx.held()[0];
    assert.equal(held.control_id,id); assert.match(held.id,/^held-/);
    await pause(); assert.equal(client.status,undefined); assert.equal(client.bytes,'');
    assert.deepEqual(fx.receipts(),[]); assert.equal(fx.beginCancellationWindow(id),false);
    assert.equal(fx.noRequestWindowCurrent(window),false);
    assert.equal(fx.releaseHeld(held.id),true); assert.equal(fx.releaseHeld(held.id),false);
    await until(() => client.bytes.length > 0 && fx.receipts().some(r => r.id === id));
    const call = JSON.parse(client.bytes).choices[0].message.tool_calls[0];
    assert.equal(call.function.name,'AskUserQuestion');
    assert.deepEqual(JSON.parse(call.function.arguments),{questions:[{header:'Choice',question:'Choose g2w-1111111111111111?',options:[{label:'First',description:'First option'},{label:'Second',description:'Second option'}],multi_select:false}]});
    assert.equal(fx.toolCallMatches(id,call.id),true);
    const receipt = fx.receipts().find(r => r.id === id);
    assert.equal(receipt.outcome,'sent'); assert.ok(receipt.truth_ms >= held.truth_ms);
    assert.equal(fx.beginCancellationWindow(id),true);
    assert.equal(JSON.stringify({observations:fx.observations(),held:fx.held(),receipts:fx.receipts()}).includes(marker),false);
    assert.equal(JSON.stringify(fx.observations()).includes('g2w-'),false);
  } finally { client?.req.destroy(); await fx.close(); }
});

test('deferred schema rejection retains its own raw receipt after release', async () => {
  const fx=await startFixture({apiKey:key}); let client;
  try {
    const id=fx.queueControl(control); client=send(fx,{type:'object',properties:{},additionalProperties:false});
    await until(()=>fx.held().length===1); const held=fx.held()[0];
    assert.equal(client.status,undefined); assert.deepEqual(fx.receipts(),[]);
    assert.equal(fx.releaseHeld(held.id),true);
    await until(()=>client.bytes.length>0 && fx.receipts().some(r=>r.id===id));
    assert.equal(client.status,422); assert.equal(JSON.parse(client.bytes).error.code,'fixture_tool_schema_rejected');
    const receipt=fx.receipts().find(r=>r.id===id);
    assert.equal(receipt.outcome,'schema_rejected'); assert.ok(receipt.truth_ms>=held.truth_ms);
    assert.equal(fx.beginCancellationWindow(id),false); assert.deepEqual(fx.completedHolds(),[]);
  } finally { client?.req.destroy(); await fx.close(); }
});

test('discard and client abort remove the exact deferred request and forbid stale release', async () => {
  for (const action of ['discard','abort']) {
    const fx = await startFixture({apiKey:key}); let client;
    try {
      const id=fx.queueControl(control); client=send(fx); await until(()=>fx.held().length===1);
      const held=fx.held()[0];
      if(action==='discard') assert.equal(fx.discardControl(id),true); else client.req.destroy();
      await until(()=>fx.held().length===0);
      assert.equal(fx.releaseHeld(held.id),false); assert.equal(client.bytes,'');
      assert.equal(fx.receipts().some(r=>r.id===id),false); assert.equal(fx.beginCancellationWindow(id),false);
    } finally { client?.req.destroy(); await fx.close(); }
  }
});

test('deferTool accepts only true on the exact Kimi question control', async () => {
  const fx=await startFixture({apiKey:key});
  try {
    for (const patch of [{deferTool:false},{deferTool:'true'},{protocol:'messages'},{toolName:'question'},{toolCase:'permission-wait'},{mode:'hold',toolName:undefined,toolCase:undefined},{marker:undefined}]) {
      assert.throws(()=>fx.queueControl({...control,...patch}),/fixture_control_invalid/);
    }
  } finally { await fx.close(); }
});
