import {test} from 'node:test';import assert from 'node:assert/strict';
import {measureColdShellNegative,certifyColdShellNegative} from './g2-cold-negative.mjs';
const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
const baseline={epoch:'e',revision:'4',gap:false,initialized:true,instances:[]};
const gear={mode:'slow',no_agent_rounds:31,in_progress:false,tick_age_ms:1,scan_seq:'31'};
const truth={session_id:'s',generation:'101:22'};
const proof={epoch:'e',revision:'4',baseline_revision:'4',scan_seq:'32',fence_seq:'31',source_revision:'7',sampled_source_revision:'7',mode_at_scan:'slow',observed:'absent'};
function inputs(){let t=100;return {id:'n1',instance:'i',group,pane:'p',read:async()=>baseline,shell:async()=>({session_id:'s'}),truth:async()=>truth,gear:async()=>gear,sourceProof:async()=>proof,now:()=>++t,sleep:async()=>{t+=100;},timeoutMs:15000};}
test('负例保持真实同一进程，baseline → truth → fence → raw scan → 最终真值',async()=>{
 const x=await measureColdShellNegative(inputs());assert.equal(x.attempt.expected,'absent');assert.equal(x.attempt.observed,'absent');assert.ok(certifyColdShellNegative(x.certification));assert.equal(x.attempt.safety,null);
 const present=await measureColdShellNegative({...inputs(),sourceProof:async()=>({...proof,observed:'present'})});assert.equal(present.attempt.observed,'present');assert.ok(certifyColdShellNegative(present.certification));
});
test('missing/gap/source 未消费均未知，进程换代不能取得负例',async()=>{
 for(const overrides of [
  {read:async()=>({...baseline,gap:true})},
  {truth:async()=>null},
  {sourceProof:async()=>({...proof,scan_seq:'31'})},
  {sourceProof:async()=>({...proof,sampled_source_revision:'6'})},
  {sourceProof:async()=>({...proof,epoch:'other'})},
  {sourceProof:async()=>null,timeoutMs:2},
  {truth:(()=>{let n=0;return async()=>++n===1?truth:{...truth,generation:'102:22'};})()},
 ]){const result=await measureColdShellNegative({...inputs(),...overrides});assert.equal(result.attempt.observed,'unknown');assert.equal(result.certification,null);}
});
test('时间倒流、超预算或来源附带自由字段均拒绝',async()=>{
 for(const overrides of [
  {now:(()=>{let i=100;return ()=>i--;})()},
  {sourceProof:async()=>({...proof,content:'private'})},
  {now:(()=>{let i=0;return ()=>{i+=5000;return i;};})()},
 ]){const result=await measureColdShellNegative({...inputs(),...overrides});assert.equal(result.attempt.observed,'unknown');}
});

test('证明未消费时有界重试；shell 已关闭时终局不得成功',async()=>{
 let calls=0;const retried=await measureColdShellNegative({...inputs(),sourceProof:async()=>++calls===1?null:proof});assert.equal(retried.attempt.observed,'absent');assert.equal(calls,2);
 const closed=await measureColdShellNegative({...inputs(),truth:(()=>{let n=0;return async()=>++n===1?truth:null;})()});assert.equal(closed.attempt.expected,'absent');assert.equal(closed.attempt.observed,'unknown');assert.equal(closed.certification,null);
});
test('未完成的来源调用有界超时且不制造扫描证明',async()=>{
 const result=await measureColdShellNegative({...inputs(),sourceProof:()=>new Promise(()=>{}),timeoutMs:10});assert.equal(result.attempt.observed,'unknown');assert.equal(result.reason,'read_timeout');
});

test('取消发生于来源调用期间不认证负例也不再发起最终 truth',async()=>{
 const abort=new AbortController();let truths=0;
 const result=await measureColdShellNegative({...inputs(),signal:abort.signal,truth:async()=>{truths++;return truth;},sourceProof:async()=>{abort.abort();return proof;}});
 assert.equal(result.attempt.observed,'unknown');assert.equal(result.certification,null);assert.equal(truths,1);
});
