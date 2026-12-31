import {test} from 'node:test';import assert from 'node:assert/strict';import {readFileSync} from 'node:fs';
function bridgeWith({invoke,tabs}) {
 const source=readFileSync(new URL('./verify-scope.mjs',import.meta.url),'utf8').replace(/^import .*;\n/gm,'');
 globalThis.window={};
 const findPaneById=(items,id)=>{for(const tab of items)if(tab.panes[id])return {tab,pane:tab.panes[id]};};
 return new Function('invoke','useStore','findPaneById',`${source}\nreturn window.__verifyReadOnly;`)(invoke,{getState:()=>({terminal:{tabs}})},findPaneById);
}
test('watcher 档位桥只返回受限实时形状并拒绝参数和多余字段',async()=>{
 let reply={mode:'slow',no_agent_rounds:31,in_progress:false,tick_age_ms:5,scan_seq:'31'};let calls=0;
 const bridge=bridgeWith({tabs:[],invoke:async(name)=>{assert.equal(name,'verify_watcher_gear');calls++;return reply;}});
 try {assert.deepEqual(await bridge({operation:'watcher_gear'}),{ok:true,value:reply});assert.equal(calls,1);
  assert.deepEqual(await bridge({operation:'watcher_gear',pane_id:'p'}),{ok:false,code:'read_only_rejected'});
  reply={...reply,text:'private'};assert.notEqual((await bridge({operation:'watcher_gear'})).ok,true);
 }finally{delete globalThis.window;}
});
test('shell 空闲需以同 session 执行系统空闲探针并复核换代',async()=>{
 const pane={sessionId:'s1'};const tabs=[{panes:{p:pane}}];let changed=false;
 const bridge=bridgeWith({tabs,invoke:async(name,args)=>{assert.equal(name,'shell_input_idle');assert.deepEqual(args,{args:{tab_id:'p',session_id:'s1'}});if(changed)pane.sessionId='s2';return true;}});
 try {assert.deepEqual(await bridge({operation:'workspace_shell_idle',pane_id:'p'}),{ok:true,value:{session_id:'s1'}});
  changed=true;assert.deepEqual(await bridge({operation:'workspace_shell_idle',pane_id:'p'}),{ok:true,value:null});
 }finally{delete globalThis.window;}
});
test('新 pane 比较使用完整状态中的所有 pane，包括未挂载面板',async()=>{
 const tabs=[{panes:{mounted:{sessionId:'s1'},unmounted:{sessionId:'s2'}}}];
 const bridge=bridgeWith({tabs,invoke:async()=>{throw new Error('unexpected');}});
 try {assert.deepEqual(await bridge({operation:'pane_ids'}),{ok:true,value:['mounted','unmounted']});assert.deepEqual(await bridge({operation:'pane_ids',pane_id:'mounted'}),{ok:false,code:'read_only_rejected'});}
 finally{delete globalThis.window;}
});
test('关闭目标 scope 使用 store 里的完整 tab pane 清单',async()=>{
 const tabs=[{id:'tab-a',panes:{p:{sessionId:'s1'},second:{sessionId:'s2'}}}];
 const bridge=bridgeWith({tabs,invoke:async()=>{throw new Error('unexpected');}});
 try {assert.deepEqual(await bridge({operation:'pane_tab_scope',pane_id:'p'}),{ok:true,value:{tab_id:'tab-a',pane_ids:['p','second']}});}
 finally{delete globalThis.window;}
});
test('冷档来源证明只接受精确 pane/session/世代及不可变 epoch/revision',async()=>{
 let reply={baseline_epoch:'e',baseline_revision:'10',epoch:'e',revision:'14',scan_seq:'32',mode_at_scan:'slow'};const calls=[];
 const bridge=bridgeWith({tabs:[],invoke:async(name,args)=>{calls.push({name,args});return reply;}});
 const req={operation:'slow_discovery_proof',pane_id:'p',agent:'codex',generation:'1:2',session_id:'s',epoch:'e',revision:'14',baseline_epoch:'e',baseline_revision:'10'};
 try {assert.deepEqual(await bridge(req),{ok:true,value:reply});assert.deepEqual(calls,[{name:'verify_slow_discovery',args:{tabId:'p',agentId:'codex',expectedGeneration:'1:2',expectedSession:'s',epoch:'e',revision:'14',baselineEpoch:'e',baselineRevision:'10'}}]);
  assert.deepEqual(await bridge({...req,revision:'01'}),{ok:false,code:'read_only_rejected'});
  reply={...reply,writer:'private'};assert.notEqual((await bridge(req)).ok,true);
 }finally{delete globalThis.window;}
});
test('启动回执必须由后端按当前 pane/session/attempt 查证同一 OS 世代',async()=>{
 let reply={state:'observed',generation:'1:2'};const calls=[];
 const bridge=bridgeWith({tabs:[],invoke:async(name,args)=>{calls.push({name,args});return reply;}});
 const req={operation:'launch_receipt',pane_id:'p',agent:'codex',generation:'1:2',session_id:'s',attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'};
 try {assert.deepEqual(await bridge(req),{ok:true,value:true});assert.equal(calls[0].name,'agent_launch_observation');
  reply={state:'observed',generation:'other'};assert.deepEqual(await bridge(req),{ok:true,value:false});
  assert.deepEqual(await bridge({...req,attempt_id:'bad'}),{ok:false,code:'read_only_rejected'});
 }finally{delete globalThis.window;}
});

test('慢档诊断同一 DTO 成功携带原证明，失败仅允许固定码无正文',async()=>{
 let reply={reason:'candidate_unstaged',proof:null};const calls=[];
 const bridge=bridgeWith({tabs:[],invoke:async(name,args)=>{calls.push({name,args});return reply;}});
 const req={operation:'slow_discovery_diagnostic',pane_id:'p',agent:'codex',generation:'1:2',session_id:'s',epoch:'e',revision:'14',baseline_epoch:'e',baseline_revision:'10'};
 try {
  assert.deepEqual(await bridge(req),{ok:true,value:reply});assert.equal(calls[0].name,'verify_slow_discovery_diagnostic');
  reply={reason:'matched',proof:{baseline_epoch:'e',baseline_revision:'10',epoch:'e',revision:'14',scan_seq:'32',mode_at_scan:'slow'}};
  assert.deepEqual(await bridge(req),{ok:true,value:reply});
  for(const bad of [{reason:'private',proof:null},{reason:'candidate_unstaged',proof:{text:'x'}},{reason:'matched',proof:null},{reason:'first_gap',proof:null,raw:'x'}]) {reply=bad;assert.notEqual((await bridge(req)).ok,true);}
  assert.deepEqual(await bridge({...req,revision:'01'}),{ok:false,code:'read_only_rejected'});
 }finally{delete globalThis.window;}
});

test('仅慢档 feed 显式报告同一行的 projection 与 PTY 存在，不泄露附加字段',async()=>{
 const base={pane_id:'p',agent_id:'codex',generation:'1:2',session_id:'s'};
 let rows=[{...base,projection:null},{...base,pane_id:'q',projection:{activity:{effective_value:'unknown'},secret:'x'}}];
 const bridge=bridgeWith({tabs:[],invoke:async()=>({epoch:'e',revision:'1',gap:false,value:{initialized:true,instances:rows}})});
 try {
  const result=await bridge({operation:'slow_observation_feed'});assert.equal(result.ok,true);assert.equal(result.value.instances[0].anchored,false);assert.equal(result.value.instances[1].anchored,true);assert.equal(JSON.stringify(result).includes('secret'),false);
  const ordinary=await bridge({operation:'observation_feed'});assert.equal(Object.hasOwn(ordinary.value.instances[0],'anchored'),false);
  rows=[{...base,session_id:null,projection:{}}];assert.equal((await bridge({operation:'slow_observation_feed'})).value.instances[0].anchored,false);
 }finally{delete globalThis.window;}
});

test('负例 truth 和证明只接受精确实例闭集，换代或畸形来源 fail closed',async()=>{
 const pane={sessionId:'s'};const tabs=[{panes:{p:pane}}];
 let reply={session_id:'s',generation:'101:22'};const calls=[];
 const bridge=bridgeWith({tabs,invoke:async(name,args)=>{calls.push({name,args});return reply;}});
 const truth={operation:'cold_shell_truth',pane_id:'p',session_id:'s'};
 const req={operation:'cold_negative_proof',pane_id:'p',agent:'codex',generation:'101:22',session_id:'s',baseline_epoch:'e',baseline_revision:'4',fence_seq:'31'};
 try {
  assert.deepEqual(await bridge(truth),{ok:true,value:reply});assert.equal(calls[0].name,'verify_cold_shell_truth');
  for(const bad of [{session_id:'s',generation:'0:22'},{session_id:'s',generation:'01:22'},{session_id:'s',generation:'101:0'},{session_id:'s',generation:'101:22',raw:'x'}]){reply=bad;assert.notEqual((await bridge(truth)).ok,true);}
  reply={epoch:'e',revision:'4',baseline_revision:'4',scan_seq:'32',fence_seq:'31',source_revision:'7',sampled_source_revision:'7',mode_at_scan:'slow',observed:'absent'};
  assert.deepEqual(await bridge(req),{ok:true,value:reply});assert.equal(calls.at(-1).name,'verify_cold_negative');
  for(const bad of [{...reply,scan_seq:'31'},{...reply,sampled_source_revision:'6'},{...reply,revision:'3'},{...reply,epoch:'z'},{...reply,extra:'secret'},{...reply,observed:'other'}]){const good=reply;reply=bad;assert.notEqual((await bridge(req)).ok,true);reply=good;}
  assert.deepEqual(await bridge({...req,fence_seq:'01'}),{ok:false,code:'read_only_rejected'});
  pane.sessionId='new';assert.deepEqual(await bridge(req),{ok:true,value:null});
 }finally{delete globalThis.window;}
});

test('冷档原始候选固定细分拒因经只读桥返回，未知和附加正文均拒绝',async()=>{
 let reply;const bridge=bridgeWith({tabs:[],invoke:async()=>reply});
 const req={operation:'slow_discovery_diagnostic',pane_id:'p',agent:'codex',generation:'1:2',session_id:'s',epoch:'e',revision:'14',baseline_epoch:'e',baseline_revision:'10'};
 try{
  for(const reason of ['candidate_raw_unavailable','candidate_identity_unavailable','candidate_capture_unavailable','candidate_screen_unavailable','candidate_registry_unavailable','candidate_pty_unavailable','candidate_pty_state_unavailable','candidate_pty_session_missing','candidate_pty_session_ambiguous','candidate_pty_session_dead','candidate_pty_store_unavailable','candidate_pty_store_different','candidate_pty_writer_changed','candidate_pty_session_empty']){
   reply={reason,proof:null};assert.deepEqual(await bridge(req),{ok:true,value:reply});
   reply={reason,proof:{secret:'secret'}};assert.notEqual((await bridge(req)).ok,true);
  }
  reply={reason:'candidate_private_secret',proof:null};assert.notEqual((await bridge(req)).ok,true);
 }finally{delete globalThis.window;}
});

test('无 feed 启动清理候选严格匹配本次 pane 进程 attempt 且不携带正文',async()=>{
 const attempt='01234567-89ab-4cde-8f01-23456789abcd';
 const request={operation:'launch_cleanup_binding',pane_id:'p',agent:'codex',generation:'1:2',attempt_id:attempt};
 const good={pane_id:'p',agent_id:'codex',generation:'1:2',session_id:'s',writer:'w',attempt_id:attempt};
 let reply=good;let calls=[];
 const bridge=bridgeWith({tabs:[],invoke:async(name,args)=>{calls.push({name,args});return reply;}});
 try {
  assert.deepEqual(await bridge(request),{ok:true,value:good});
  assert.deepEqual(calls,[{name:'verify_launch_cleanup_binding',args:{paneId:'p',agentId:'codex',expectedGeneration:'1:2',attemptId:attempt}}]);
  for(const bad of [{...good,pane_id:'q'},{...good,agent_id:'opencode'},{...good,generation:'1:3'},{...good,attempt_id:'11111111-1111-1111-1111-111111111111'},{...good,session_id:''},{...good,writer:'bad space'},{...good,body:'secret'}]){reply=bad;assert.notEqual((await bridge(request)).ok,true);}
  reply=null;assert.deepEqual(await bridge(request),{ok:true,value:null});
  assert.deepEqual(await bridge({...request,session_id:'untrusted'}),{ok:false,code:'read_only_rejected'});
  assert.deepEqual(await bridge({...request,agent:'invalid'}),{ok:false,code:'read_only_rejected'});
  assert.deepEqual(await bridge({...request,attempt_id:'bad'}),{ok:false,code:'read_only_rejected'});
 } finally {delete globalThis.window;}
});
