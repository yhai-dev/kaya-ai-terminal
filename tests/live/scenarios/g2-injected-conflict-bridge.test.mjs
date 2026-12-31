import test from 'node:test';import assert from 'node:assert/strict';import {readFileSync} from 'node:fs';
test('conflict has an independent read-only command and exact identity-only bridge',async()=>{
 const source=readFileSync(new URL('./verify-scope.mjs',import.meta.url),'utf8').replace(/^import .*;\n/gm,'');globalThis.window={};const calls=[];let value=true;
 const read=new Function('invoke',`${source}\nreturn window.__verifyReadOnly;`)(async(name,args)=>{calls.push({name,args});return value;});
 try {
  const req={operation:'g2_injected_projection_conflict',pane_id:'p',agent:'codex',generation:'1:2',session_id:'s',writer:'w'};
  for(const agent of ['codex','kimi-code','opencode','claude-code'])assert.deepEqual(await read({...req,agent}),{ok:true,value:true});
  assert.deepEqual(calls[0],{name:'verify_g2_injected_projection_conflict',args:{tabId:'p',agentId:'codex',expectedGeneration:'1:2',expectedSession:'s',expectedWriter:'w'}});
  for(const bad of [{...req,writer:undefined},{...req,agent:'other'},{...req,marker:'secret'},{...req,field:'permission'},{...req,extra:'junk'}])assert.deepEqual(await read(bad),{ok:false,code:'read_only_rejected'});
  value=null;assert.deepEqual(await read(req),{ok:true,value:null});value={secret:'no'};assert.equal((await read(req)).ok,false);
 }finally{delete globalThis.window;}
});
