import test from 'node:test';import assert from 'node:assert/strict';import {readFileSync} from 'node:fs';
test('gap bridge admits only exact opaque four-agent read shape and boolean output',async()=>{
 const source=readFileSync(new URL('./verify-scope.mjs',import.meta.url),'utf8').replace(/^import .*;\n/gm,'');globalThis.window={};const calls=[];let reply=true;
 const read=new Function('invoke',`${source}\nreturn window.__verifyReadOnly;`)(async(name,args)=>{calls.push({name,args});return reply;});
 try {
  const req={operation:'g2_injected_subscriber_gap',pane_id:'p',agent:'codex',generation:'1:2',session_id:'s',writer:'w'};
  for(const agent of ['codex','kimi-code','opencode','claude-code'])assert.deepEqual(await read({...req,agent}),{ok:true,value:true});
  assert.deepEqual(calls[0],{name:'verify_g2_injected_subscriber_gap',args:{tabId:'p',agentId:'codex',expectedGeneration:'1:2',expectedSession:'s',expectedWriter:'w'}});
  for(const bad of [{...req,writer:undefined},{...req,writer:'../bad'},{...req,agent:'other'},{...req,marker:'secret'},{...req,field:'permission'},{...req,session_id:''},{...req,unexpected:1}])assert.deepEqual(await read(bad),{ok:false,code:'read_only_rejected'});
  assert.deepEqual(await read({operation:'observation_feed',writer:'w'}),{ok:false,code:'read_only_rejected'});
  reply=null;assert.deepEqual(await read(req),{ok:true,value:null});
  reply={malicious:'secret'};const result=await read(req);assert.equal(result.ok,false);assert.ok(!JSON.stringify(result).includes('secret'));
 } finally {delete globalThis.window;}
});
