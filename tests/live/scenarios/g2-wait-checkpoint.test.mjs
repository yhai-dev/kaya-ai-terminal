import {test} from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {interpretWaitCheckpoint} from './g2-wait-checkpoint.mjs';
const valid={epoch:'epoch',revision:'7',screen_age_ms:2,screen_activity:'waiting',effective_activity:'waiting_input',effective_source:'screen',effective_health:'fresh',raw_prompt:true};
test('waiting checkpoint accepts only a post-truth screen source, native remains unknown',()=>{
 const input={value:valid,truthMs:100,requestStartMs:104,requestEndMs:110};
 assert.deepEqual(interpretWaitCheckpoint(input),{raw_wait:true,screen_waiting_input:'waiting_input',screen_capture_lower_bound_ms:102,observed_by_ms:110,epoch:'epoch',revision:'7'});
 for(const value of [{...valid,effective_source:'native_hook'},{...valid,effective_health:'stale'},{...valid,screen_activity:'unknown'},{...valid,effective_activity:'conflict'}])assert.equal(interpretWaitCheckpoint({...input,value}).screen_waiting_input,'unknown');
 for(const x of [{requestStartMs:102},{requestEndMs:103},{truthMs:104},{value:{...valid,screen_age_ms:30001}},{value:null}])assert.equal(interpretWaitCheckpoint({...input,...x}),null);
});
test('wait checkpoint bridge rejects wrong identity, nonce, extra fields and leaking DTOs',async()=>{
 const source=readFileSync(new URL('./verify-scope.mjs',import.meta.url),'utf8').replace(/^import .*;\n/gm,'');globalThis.window={};let result=valid;const calls=[];
 const read=new Function('invoke',`${source}\nreturn window.__verifyReadOnly;`)(async(name,args)=>{calls.push({name,args});return result;});
 const req={operation:'wait_checkpoint',pane_id:'p',agent:'kimi-code',generation:'1:2',session_id:'s',marker:'g2w-0123456789abcdef'};
 try {
  assert.deepEqual(await read(req),{ok:true,value:valid});
  assert.deepEqual(calls,[{name:'verify_wait_checkpoint',args:{tabId:'p',agentId:'kimi-code',expectedGeneration:'1:2',expectedSession:'s',nonce:req.marker}}]);
  for(const bad of [{...req,marker:'wrong'},{...req,agent:'codex'},{...req,pane_id:'../p'},{...req,field:'input'},{...req,session_id:undefined}])assert.deepEqual(await read(bad),{ok:false,code:'read_only_rejected'});
  for(const bad of [{...valid,content:'secret'},{...valid,screen_age_ms:30001},{...valid,revision:'18446744073709551616'},{...valid,raw_prompt:false}]){result=bad;assert.equal((await read(req)).ok,false);}
  result=null;assert.deepEqual(await read(req),{ok:true,value:null});
 } finally {delete globalThis.window;}
});
