import {test} from 'node:test';import assert from 'node:assert/strict';import {readFileSync} from 'node:fs';
test('仅闭集 nonce 和实例身份可查询独立原生提示布尔证明',async()=>{
 const source=readFileSync(new URL('./verify-scope.mjs',import.meta.url),'utf8').replace(/^import .*;\n/gm,'');globalThis.window={};const calls=[];
 const read=new Function('invoke',`${source}\nreturn window.__verifyReadOnly;`)(async(name,args)=>{calls.push({name,args});return true;});
 const req={operation:'wait_prompt',pane_id:'p',agent:'kimi-code',generation:'1:2',session_id:'s',field:'input',marker:'g2w-0123456789abcdef'};
 try {assert.deepEqual(await read(req),{ok:true,value:true});assert.deepEqual(calls,[{name:'verify_wait_prompt',args:{tabId:'p',agentId:'kimi-code',expectedGeneration:'1:2',expectedSession:'s',kind:'input',nonce:'g2w-0123456789abcdef'}}]);
 for(const bad of [{...req,marker:'g2w-secret'}, {...req,agent:'codex'},{...req,field:'execute'},{...req,session_id:undefined}])assert.deepEqual(await read(bad),{ok:false,code:'read_only_rejected'});
 }finally{delete globalThis.window;}
});

test('提示诊断和原布尔入口共用同一核对，回传仅固定原因',async()=>{
 const source=readFileSync(new URL('./verify-scope.mjs',import.meta.url),'utf8').replace(/^import .*;\n/gm,'');
 globalThis.window={};
 const calls=[];
 let reply='caret_unproven';
 const read=new Function('invoke','PROBE_ERROR_CODES',`${source}\nreturn window.__verifyReadOnly;`)(async(name,args)=>{calls.push({name,args});return reply;},[]);
 const req={operation:'wait_prompt_diagnostic',pane_id:'p',agent:'kimi-code',generation:'1:2',session_id:'s',field:'input',marker:'g2w-0123456789abcdef'};
 try {
  assert.deepEqual(await read(req),{ok:true,value:'caret_unproven'});
  assert.deepEqual(calls,[{name:'verify_wait_prompt',args:{tabId:'p',agentId:'kimi-code',expectedGeneration:'1:2',expectedSession:'s',kind:'input',nonce:req.marker,diagnostic:true}}]);
  assert.deepEqual(await read({...req,session_id:'invalid session'}),{ok:false,code:'read_only_rejected'});
  reply='private output';
  assert.deepEqual(await read(req),{ok:false,code:'read_only_failed'});
 } finally {delete globalThis.window;}
});

test('尺寸诊断只允许同帧行列配对和闭集原因',async()=>{
 const source=readFileSync(new URL('./verify-scope.mjs',import.meta.url),'utf8').replace(/^import .*;\n/gm,'');
 globalThis.window={};const calls=[];let reply={reason:'hidden_bottom_missing',rows:24,cols:96,focus:null};
 const read=new Function('invoke','PROBE_ERROR_CODES',`${source}\nreturn window.__verifyReadOnly;`)(async(name,args)=>{calls.push({name,args});return reply;},[]);
 const req={operation:'wait_prompt_geometry',pane_id:'p',agent:'kimi-code',generation:'1:2',session_id:'s',field:'input',marker:'g2w-0123456789abcdef'};
 try {
  assert.deepEqual(await read(req),{ok:true,value:reply});
  assert.deepEqual(calls,[{name:'verify_wait_prompt',args:{tabId:'p',agentId:'kimi-code',expectedGeneration:'1:2',expectedSession:'s',kind:'input',nonce:req.marker,diagnostic:true,geometry:true}}]);
  assert.deepEqual(await read({...req,pane_id:'another pane'}),{ok:false,code:'read_only_rejected'});
  for (const wrong of [{...reply,cols:null},{...reply,rows:0},{...reply,cols:65536},{...reply,text:'private'},{...reply,reason:'freeform'}]) {
   const old=reply;reply=wrong;assert.deepEqual(await read(req),{ok:false,code:'read_only_failed'});reply=old;
  }
  reply={reason:'binding_changed',rows:null,cols:null,focus:null};
  assert.deepEqual(await read(req),{ok:true,value:reply});
  reply={reason:'matched_hidden_panel',rows:24,cols:96,focus:'second'};
  assert.deepEqual(await read(req),{ok:true,value:reply});
  for (const wrong of [{...reply,focus:'other'},{...reply,focus:null},{...reply,reason:'focus_unproven'}, {...reply,rows:null,cols:null}]) {
   const old=reply;reply=wrong;assert.deepEqual(await read(req),{ok:false,code:'read_only_failed'});reply=old;
  }
 }finally{delete globalThis.window;}
});

test('隔离问答按键只派发闭集动作，不经只读证据桥',async()=>{
 const source=readFileSync(new URL('./verify-scope.mjs',import.meta.url),'utf8').replace(/^import .*;\n/gm,'');
 globalThis.window={};const calls=[];
 const lease='12345678-abcd-4e11-8000-000000000123';
 const act=new Function('invoke',`${source}\nreturn window.__verifyKimiWaitAction;`)(async(name,args)=>{calls.push({name,args});return name==='verify_kimi_wait_begin'?lease:true;});
 const req={tabId:'p',expectedGeneration:'1:2',expectedSession:'s',expectedWriter:'w',nonce:'g2w-0123456789abcdef'};
 const target={tab_id:'p',expected_generation:'1:2',expected_session:'s',expected_writer:'w',nonce:req.nonce};
 try {
  assert.equal(await act({...req,action:'begin'}),lease);
  assert.equal(await act({...req,action:'down',lease}),true);
  assert.equal(await act({action:'finish',lease}),true);
  assert.deepEqual(calls,[{name:'verify_kimi_wait_begin',args:target},
   {name:'verify_kimi_wait_key',args:{...target,action:'down',lease}},
   {name:'verify_kimi_wait_finish',args:{lease}}]);
  for (const value of [{...req,action:'enter',lease},{...req,action:'down',data:'private',lease},{...req,action:'down'},
    {...req,action:'begin',expectedWriter:''},{...req,action:'begin',nonce:'unexpected'},
    {action:'finish',lease,extra:'private'},{action:'finish',lease:'invalid'}])assert.equal(await act(value),false);
  assert.equal(calls.length,3);
 }finally{delete globalThis.window;}
});
